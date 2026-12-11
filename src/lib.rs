//! Atomic, versioned TOML configuration files.
//!
//! [`ConfigManager`] stores an authoritative integer `version` and a `config`
//! table in each file. [`ConfigManager::load`] requires the primary file to
//! exist, while [`ConfigManager::load_or_init`] and
//! [`ConfigManager::load_or_default`] provide explicit initialization.
//!
//! Public filesystem operations take an advisory exclusive lock on a separate
//! sidecar file whose name is the full config filename with `.lock` appended.
//! The lock is held for the complete filesystem transaction, including
//! migration callbacks and atomic replacement. Acquiring the lock can create
//! the parent directory and lock sidecar even when the primary is missing.
//! Advisory locks require other writers to cooperate, and are not re-entrant:
//! migration and initialization callbacks must not perform any operation using
//! the same sidecar path, including through another manager. A manager does
//! not cache values, so a previously loaded value can become stale after
//! another cooperating process writes the file. The lock does not make a
//! separate load and save an atomic read-modify-write transaction.
//!
//! Writes use same-directory temporary files, sync the temporary file, and
//! atomically replace the destination. Migration first serializes the migrated
//! value, then atomically replaces a `.bak` sidecar containing the exact
//! pre-migration bytes, and only then replaces the primary file. This provides
//! replacement atomicity, not a claim of stronger crash durability than the
//! operating system and filesystem provide. The backup is written before the
//! primary, so it can advance even if the later primary replacement fails. A
//! parent-directory sync error can therefore occur after a primary has changed.
//! Parent-directory syncing is only a Unix enhancement with no portable Windows
//! equivalent; API, format, and operation sequencing are otherwise comparable
//! on Windows and Unix.
//!
//! ```no_run
//! use atomic_config::{ConfigError, ConfigManager, VersionedConfig};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Default, Serialize, Deserialize)]
//! struct Settings {
//!     volume: u8,
//! }
//!
//! impl VersionedConfig for Settings {
//!     fn version() -> u32 {
//!         1
//!     }
//!
//!     fn migrate(_old_version: u32, _raw_content: &str) -> Result<Self, ConfigError> {
//!         Err(ConfigError::Migration("no older format is supported".into()))
//!     }
//! }
//!
//! let manager = ConfigManager::<Settings>::new(
//!     "com.example",
//!     "Example",
//!     "Bandmix",
//!     "settings.toml",
//! )?;
//! let settings = manager.load_or_default()?;
//! # let _ = settings;
//! # Ok::<(), ConfigError>(())
//! ```

use fd_lock::{RwLock, RwLockWriteGuard};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::marker::PhantomData;
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;
use thiserror::Error;

/// Errors returned while reading, migrating, or atomically writing a config.
#[non_exhaustive]
#[derive(Debug, Error)]
pub enum ConfigError {
    /// An operating-system I/O operation failed.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Serializing the config envelope as TOML failed.
    #[error("TOML serialization error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    /// Parsing or deserializing TOML failed.
    #[error("TOML deserialization error: {0}")]
    TomlDe(#[from] toml::de::Error),
    /// Persisting a temporary file failed before the target was replaced.
    #[error("temporary-file persistence error: {0}")]
    Persist(#[from] tempfile::PersistError),
    /// The platform could not provide a standard configuration directory.
    #[error("no standard configuration directory is available")]
    NoConfigDir,
    /// The filename is empty, absolute, or is not exactly one path component.
    #[error("invalid config filename `{0}`; expected one relative filename component")]
    InvalidFilename(String),
    /// The top-level version field is absent.
    #[error("config file is missing its top-level version")]
    MissingVersion,
    /// The top-level version is not a non-negative integer representable as a `u32`.
    #[error("invalid config version: {0}")]
    InvalidVersion(String),
    /// The file was written by a newer schema than this type understands.
    #[error("config version {found} is newer than supported version {current}")]
    FutureVersion { found: u32, current: u32 },
    /// A migration declined or failed with the supplied explanation.
    #[error("config migration failed: {0}")]
    Migration(String),
}

/// A configuration type whose serialized representation has schema versions.
pub trait VersionedConfig: Serialize + DeserializeOwned {
    /// The schema version written by the current program.
    fn version() -> u32;

    /// Converts an older file, including its raw TOML contents, to the current type.
    ///
    /// The callback must not perform any operation using the same sidecar lock
    /// path because the advisory operation lock is held until the transaction ends.
    fn migrate(old_version: u32, raw_content: &str) -> Result<Self, ConfigError>;
}

#[derive(Serialize)]
struct ConfigEnvelope<'a, T: Serialize> {
    version: u32,
    config: &'a T,
}

#[derive(Deserialize)]
struct StoredConfig<T> {
    #[serde(rename = "version")]
    _version: u32,
    config: T,
}

/// Manages one versioned configuration file for `T`.
pub struct ConfigManager<T: VersionedConfig> {
    path: PathBuf,
    marker: PhantomData<T>,
}

impl<T: VersionedConfig> ConfigManager<T> {
    /// Creates a manager under the platform's standard config directory.
    ///
    /// `qualifier`, `organization`, and `application` are passed to
    /// [`directories::ProjectDirs::from`]. `filename` is kept separate from
    /// that identity and must be one non-empty relative filename component.
    /// This constructor does not create any directories.
    pub fn new(
        qualifier: &str,
        organization: &str,
        application: &str,
        filename: &str,
    ) -> Result<Self, ConfigError> {
        validate_filename(filename)?;

        let project_dirs = directories::ProjectDirs::from(qualifier, organization, application)
            .ok_or(ConfigError::NoConfigDir)?;

        Ok(Self {
            path: project_dirs.config_dir().join(filename),
            marker: PhantomData,
        })
    }

    /// Creates a manager targeting a specific file path.
    ///
    /// This does not create the path's parent directory. It is useful for
    /// portable installations and tests.
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            marker: PhantomData,
        }
    }

    /// Loads an existing primary without initializing an absent primary.
    ///
    /// Acquiring the operation lock can create the lock sidecar and its parent.
    /// A missing primary is returned as [`ConfigError::Io`] whose source has
    /// [`std::io::ErrorKind::NotFound`]. An existing older file can be migrated,
    /// which writes its backup and then the new primary.
    pub fn load(&self) -> Result<T, ConfigError> {
        self.with_lock(|| self.load_locked())
    }

    /// Loads the config, calling `init` only while the file is still absent.
    ///
    /// The initialization callback runs while the advisory operation lock is held
    /// and must not perform any operation using the same sidecar path. Its result
    /// is persisted before it is returned.
    pub fn load_or_init<F: FnOnce() -> T>(&self, init: F) -> Result<T, ConfigError> {
        self.with_lock(|| match self.read_primary()? {
            Some(content) => self.load_content_locked(&content),
            None => {
                let value = init();
                self.save_locked(&value)?;
                Ok(value)
            }
        })
    }

    /// Loads the config, persisting `T::default()` only if the primary is absent.
    pub fn load_or_default(&self) -> Result<T, ConfigError>
    where
        T: Default,
    {
        self.load_or_init(T::default)
    }

    /// Saves the config using the advisory operation lock and atomic replacement.
    pub fn save(&self, config: &T) -> Result<(), ConfigError> {
        self.with_lock(|| self.save_locked(config))
    }

    /// Returns the target path managed by this instance.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load_locked(&self) -> Result<T, ConfigError> {
        let content = self
            .read_primary()?
            .ok_or_else(|| ConfigError::Io(std::io::Error::from(std::io::ErrorKind::NotFound)))?;
        self.load_content_locked(&content)
    }

    fn load_content_locked(&self, content_bytes: &[u8]) -> Result<T, ConfigError> {
        let content = std::str::from_utf8(content_bytes)
            .map_err(|error| ConfigError::Io(io::Error::new(io::ErrorKind::InvalidData, error)))?;
        let document: toml::Value = toml::from_str(content)?;
        let version_value = document.get("version").ok_or(ConfigError::MissingVersion)?;
        let version = version_value
            .as_integer()
            .ok_or_else(|| ConfigError::InvalidVersion(version_value.to_string()))?;
        let version =
            u32::try_from(version).map_err(|_| ConfigError::InvalidVersion(version.to_string()))?;
        let current_version = T::version();

        if version > current_version {
            return Err(ConfigError::FutureVersion {
                found: version,
                current: current_version,
            });
        }

        if version == current_version {
            let stored: StoredConfig<T> = toml::from_str(content)?;
            return Ok(stored.config);
        }

        let migrated = T::migrate(version, content)?;
        let serialized = serialize_config(&migrated)?;
        self.write_migration_backup_and_primary(content_bytes, &serialized)?;
        Ok(migrated)
    }

    fn save_locked(&self, config: &T) -> Result<(), ConfigError> {
        let serialized = serialize_config(config)?;
        self.atomic_write(self.path.as_path(), &serialized)
    }

    fn read_primary(&self) -> Result<Option<Vec<u8>>, ConfigError> {
        match fs::read(&self.path) {
            Ok(content) => Ok(Some(content)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn write_migration_backup_and_primary(
        &self,
        original: &[u8],
        migrated: &[u8],
    ) -> Result<(), ConfigError> {
        let backup = backup_path(&self.path);
        self.atomic_write(&backup, original)?;
        self.atomic_write(&self.path, migrated)
    }

    fn with_lock<R>(
        &self,
        operation: impl FnOnce() -> Result<R, ConfigError>,
    ) -> Result<R, ConfigError> {
        let lock_path = lock_path(&self.path);
        let parent = parent_dir(&lock_path);
        fs::create_dir_all(parent)?;
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        let mut lock = RwLock::new(lock_file);
        let _guard: RwLockWriteGuard<'_, File> = lock.write()?;
        operation()
    }

    fn atomic_write(&self, destination: &Path, contents: &[u8]) -> Result<(), ConfigError> {
        let parent = parent_dir(destination);
        fs::create_dir_all(parent)?;

        let mut temp_file = NamedTempFile::new_in(parent)?;
        temp_file.write_all(contents)?;
        temp_file.flush()?;
        temp_file.as_file().sync_all()?;
        temp_file.persist(destination)?;
        sync_parent_dir(parent)?;
        Ok(())
    }
}

fn serialize_config<T: VersionedConfig>(config: &T) -> Result<Vec<u8>, ConfigError> {
    Ok(toml::to_string_pretty(&ConfigEnvelope {
        version: T::version(),
        config,
    })?
    .into_bytes())
}

fn lock_path(path: &Path) -> PathBuf {
    append_suffix(path, ".lock")
}

fn backup_path(path: &Path) -> PathBuf {
    append_suffix(path, ".bak")
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    value.into()
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn validate_filename(filename: &str) -> Result<(), ConfigError> {
    let path = Path::new(filename);
    let mut components = path.components();
    let valid = !filename.is_empty()
        && !path.is_absolute()
        && !filename.contains(['/', '\\'])
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();

    if valid {
        Ok(())
    } else {
        Err(ConfigError::InvalidFilename(filename.to_owned()))
    }
}

#[cfg(unix)]
fn sync_parent_dir(parent: &Path) -> Result<(), ConfigError> {
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent_dir(_parent: &Path) -> Result<(), ConfigError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    #[derive(Debug, Clone, Default, Deserialize, PartialEq, Serialize)]
    struct Settings {
        name: String,
        volume: u8,
    }

    impl VersionedConfig for Settings {
        fn version() -> u32 {
            2
        }

        fn migrate(old_version: u32, raw_content: &str) -> Result<Self, ConfigError> {
            if old_version != 1 {
                return Err(ConfigError::Migration(format!(
                    "unsupported old version {old_version}"
                )));
            }

            #[derive(Deserialize)]
            struct OldSettings {
                name: String,
                volume: u8,
            }

            let old: OldSettings = toml::from_str(raw_content)?;
            Ok(Settings {
                name: old.name,
                volume: old.volume,
            })
        }
    }

    fn manager(dir: &Path) -> ConfigManager<Settings> {
        ConfigManager::with_path(dir.join("settings.toml"))
    }

    #[test]
    fn load_missing_is_read_only() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());

        let error = manager.load().unwrap_err();

        assert!(
            matches!(error, ConfigError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
        );
        assert!(!manager.path().exists());
        // Lock-file creation is expected; the primary config remains untouched.
        assert!(lock_path(manager.path()).exists());
    }

    #[test]
    fn load_or_default_initializes_once() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());

        let loaded = manager.load_or_default().unwrap();

        assert_eq!(loaded, Settings::default());
        assert_eq!(manager.load_or_default().unwrap(), Settings::default());
        assert!(manager.path().exists());
        assert!(lock_path(manager.path()).exists());
    }

    #[test]
    fn load_or_init_uses_callback_only_when_missing() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());
        let expected = Settings {
            name: "initialized".into(),
            volume: 73,
        };

        assert_eq!(manager.load_or_init(|| expected.clone()).unwrap(), expected);
        assert_eq!(
            manager
                .load_or_init(|| panic!("must not initialize"))
                .unwrap(),
            expected
        );
    }

    #[test]
    fn save_and_load_round_trip_exactly() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());
        let settings = Settings {
            name: "main".into(),
            volume: 73,
        };

        manager.save(&settings).unwrap();

        assert_eq!(manager.load().unwrap(), settings);
        assert!(!backup_path(manager.path()).exists());
    }

    #[test]
    fn malformed_input_is_rejected_and_preserved() {
        for input in [
            b"not valid TOML [[".as_slice(),
            b"version = 2\n[config]\nvolume = \"not a number\"\n".as_slice(),
        ] {
            let dir = tempdir().unwrap();
            let manager = manager(dir.path());
            fs::write(manager.path(), input).unwrap();

            assert!(manager.load().is_err());
            assert_eq!(fs::read(manager.path()).unwrap(), input);
        }
    }

    #[test]
    fn invalid_and_future_versions_are_rejected_and_preserved() {
        for input in [
            b"config = {}\n".as_slice(),
            b"version = \"two\"\nconfig = {}\n".as_slice(),
            b"version = -1\nconfig = {}\n".as_slice(),
            b"version = 4294967296\nconfig = {}\n".as_slice(),
            b"version = 3\nconfig = {}\n".as_slice(),
        ] {
            let dir = tempdir().unwrap();
            let manager = manager(dir.path());
            fs::write(manager.path(), input).unwrap();

            assert!(manager.load().is_err());
            assert_eq!(fs::read(manager.path()).unwrap(), input);
        }
    }

    #[test]
    fn constructor_has_no_filesystem_side_effect() {
        let qualifier = format!("com.example.atomic-config-test-{}", std::process::id());
        let manager = ConfigManager::<Settings>::new(
            &qualifier,
            "Example",
            "Application",
            "constructor-check.toml",
        )
        .unwrap();

        assert!(!manager.path().exists());
        assert!(!lock_path(manager.path()).exists());
    }

    #[test]
    fn ordinary_serialization_failure_preserves_primary() {
        #[derive(Deserialize)]
        struct FailingSerialization;

        impl Serialize for FailingSerialization {
            fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("serialization failed"))
            }
        }

        impl VersionedConfig for FailingSerialization {
            fn version() -> u32 {
                1
            }
            fn migrate(_: u32, _: &str) -> Result<Self, ConfigError> {
                Ok(Self)
            }
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let original = b"version = 1\nconfig = {}\n";
        fs::write(&path, original).unwrap();
        let manager = ConfigManager::<FailingSerialization>::with_path(path);

        assert!(matches!(
            manager.save(&FailingSerialization),
            Err(ConfigError::TomlSer(_))
        ));
        assert_eq!(fs::read(manager.path()).unwrap(), original);
    }

    #[test]
    fn migration_writes_exact_overwritten_backup() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());
        let old = b"version = 1\nname = \"legacy\"\nvolume = 11\n";
        fs::write(manager.path(), old).unwrap();
        fs::write(backup_path(manager.path()), b"stale backup").unwrap();

        let loaded = manager.load().unwrap();

        assert_eq!(
            loaded,
            Settings {
                name: "legacy".into(),
                volume: 11,
            }
        );
        assert_eq!(fs::read(backup_path(manager.path())).unwrap(), old);
        let persisted: toml::Value =
            toml::from_str(&fs::read_to_string(manager.path()).unwrap()).unwrap();
        assert_eq!(
            persisted.get("version").and_then(toml::Value::as_integer),
            Some(2)
        );
        assert!(persisted
            .get("config")
            .and_then(toml::Value::as_table)
            .is_some());
    }

    #[test]
    fn migration_failure_preserves_primary_and_backup() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());
        let old = "version = 1\nname = \"legacy\"\nvolume = 11\n";
        fs::write(manager.path(), old).unwrap();
        fs::write(backup_path(manager.path()), b"existing backup").unwrap();

        #[derive(Serialize, Deserialize)]
        struct FailingMigration;
        impl VersionedConfig for FailingMigration {
            fn version() -> u32 {
                2
            }
            fn migrate(_: u32, _: &str) -> Result<Self, ConfigError> {
                Err(ConfigError::Migration("failed".into()))
            }
        }

        let failing = ConfigManager::<FailingMigration>::with_path(manager.path());
        assert!(failing.load().is_err());
        assert_eq!(fs::read_to_string(manager.path()).unwrap(), old);
        assert_eq!(
            fs::read(backup_path(manager.path())).unwrap(),
            b"existing backup"
        );
    }

    #[test]
    fn migration_serialization_failure_preserves_primary_and_backup() {
        #[derive(Deserialize)]
        struct FailingSerialization;

        impl Serialize for FailingSerialization {
            fn serialize<S>(&self, _: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                Err(serde::ser::Error::custom("serialization failed"))
            }
        }

        impl VersionedConfig for FailingSerialization {
            fn version() -> u32 {
                2
            }
            fn migrate(_: u32, _: &str) -> Result<Self, ConfigError> {
                Ok(Self)
            }
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        let original = b"version = 1\nconfig = {}\n";
        fs::write(&path, original).unwrap();
        fs::write(backup_path(&path), b"existing backup").unwrap();
        let manager = ConfigManager::<FailingSerialization>::with_path(path);

        assert!(matches!(manager.load(), Err(ConfigError::TomlSer(_))));
        assert_eq!(fs::read(manager.path()).unwrap(), original);
        assert_eq!(
            fs::read(backup_path(manager.path())).unwrap(),
            b"existing backup"
        );
    }

    #[test]
    fn current_load_and_default_init_do_not_create_backup() {
        let dir = tempdir().unwrap();
        let manager = manager(dir.path());
        manager.load_or_default().unwrap();
        assert!(!backup_path(manager.path()).exists());
        manager.load().unwrap();
        assert!(!backup_path(manager.path()).exists());
    }

    #[test]
    fn invalid_filenames_are_rejected() {
        for filename in ["", "/absolute.toml", "nested/settings.toml", ".", ".."] {
            let result = ConfigManager::<Settings>::new("com.example", "Example", "App", filename);
            assert!(
                matches!(result, Err(ConfigError::InvalidFilename(_))),
                "{filename:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_suffixes_preserve_non_utf8_unix_filenames() {
        use std::os::unix::ffi::OsStringExt;

        let dir = tempdir().unwrap();
        let name = std::ffi::OsString::from_vec(b"settings-\xff.toml".to_vec());
        let path = dir.path().join(&name);
        let manager = ConfigManager::<Settings>::with_path(&path);

        manager.save(&Settings::default()).unwrap();

        let expected_lock = dir.path().join(std::ffi::OsString::from_vec(
            b"settings-\xff.toml.lock".to_vec(),
        ));
        assert!(expected_lock.exists());
        assert_eq!(lock_path(&path), expected_lock);
        assert_eq!(
            backup_path(&path),
            dir.path().join(std::ffi::OsString::from_vec(
                b"settings-\xff.toml.bak".to_vec(),
            ))
        );
    }

    fn worker_env(
        path: &Path,
        mode: &str,
        ready: &Path,
        contended: &Path,
        release: &Path,
        done: &Path,
    ) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .arg("--exact")
            .arg("tests::cross_process_lock_worker")
            .arg("--nocapture")
            .env("ATOMIC_CONFIG_WORKER_MODE", mode)
            .env("ATOMIC_CONFIG_WORKER_PATH", path)
            .env("ATOMIC_CONFIG_WORKER_READY", ready)
            .env("ATOMIC_CONFIG_WORKER_CONTENDED", contended)
            .env("ATOMIC_CONFIG_WORKER_RELEASE", release)
            .env("ATOMIC_CONFIG_WORKER_DONE", done);
        command
    }

    struct ChildGuard(std::process::Child);

    impl ChildGuard {
        fn spawn(mut command: Command) -> Self {
            Self(command.spawn().unwrap())
        }

        fn child(&mut self) -> &mut std::process::Child {
            &mut self.0
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if self.0.try_wait().unwrap().is_none() {
                let _ = self.0.kill();
            }
            let _ = self.0.wait();
        }
    }

    fn wait_for_file(path: &Path, child: &mut std::process::Child) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return;
            }
            if let Some(status) = child.try_wait().unwrap() {
                panic!("worker exited before signaling readiness: {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        panic!("timed out waiting for worker file {}", path.display());
    }

    fn wait_for_child(child: &mut std::process::Child) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "worker failed: {status}");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        panic!("timed out waiting for worker completion");
    }

    #[test]
    fn cross_process_save_waits_for_lock_and_reads_complete_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cross-process.toml");
        let ready = dir.path().join("ready");
        let contended = dir.path().join("contended");
        let release = dir.path().join("release");
        let done = dir.path().join("done");
        let mut holder = ChildGuard::spawn(worker_env(
            &path,
            "holder-save",
            &ready,
            &contended,
            &release,
            &done,
        ));
        wait_for_file(&ready, holder.child());

        let mut saver = ChildGuard::spawn(worker_env(
            &path,
            "contender-save",
            &ready,
            &contended,
            &release,
            &done,
        ));
        wait_for_file(&contended, saver.child());
        assert!(!done.exists(), "save completed while lock was held");
        fs::write(&release, b"release").unwrap();
        wait_for_child(holder.child());
        wait_for_child(saver.child());

        assert_eq!(
            ConfigManager::<Settings>::with_path(path)
                .load()
                .unwrap()
                .name,
            "saved"
        );
    }

    #[test]
    fn cross_process_load_or_init_rechecks_after_waiting_for_lock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cross-process-init.toml");
        let ready = dir.path().join("ready");
        let contended = dir.path().join("contended");
        let winner = dir.path().join("winner");
        let release = dir.path().join("release");
        let done = dir.path().join("done");
        let marker = dir.path().join("initializer-called");
        let mut holder_command =
            worker_env(&path, "holder-init", &ready, &contended, &release, &done);
        holder_command.env("ATOMIC_CONFIG_WORKER_WINNER", &winner);
        let mut holder = ChildGuard::spawn(holder_command);
        wait_for_file(&ready, holder.child());

        let mut initializer =
            worker_env(&path, "contender-init", &ready, &contended, &release, &done);
        initializer
            .env("ATOMIC_CONFIG_WORKER_MARKER", &marker)
            .env("ATOMIC_CONFIG_WORKER_WINNER", &winner);
        let mut initializer = ChildGuard::spawn(initializer);
        wait_for_file(&contended, initializer.child());
        assert!(!done.exists(), "initializer completed while lock was held");
        wait_for_file(&winner, holder.child());
        fs::write(&release, b"release").unwrap();
        wait_for_child(holder.child());
        wait_for_child(initializer.child());

        assert!(!marker.exists(), "waiting initializer callback was invoked");
        assert_eq!(
            ConfigManager::<Settings>::with_path(path)
                .load()
                .unwrap()
                .name,
            "winner"
        );
    }

    #[test]
    fn cross_process_abrupt_exit_releases_lock() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cross-process-crash.toml");
        let ready = dir.path().join("ready");
        let contended = dir.path().join("contended");
        let release = dir.path().join("release");
        let done = dir.path().join("done");
        let mut holder = ChildGuard::spawn(worker_env(
            &path,
            "crash-holder",
            &ready,
            &contended,
            &release,
            &done,
        ));
        wait_for_file(&ready, holder.child());
        wait_for_non_success(holder.child());

        assert!(lock_path(&path).exists());
        let manager = ConfigManager::<Settings>::with_path(&path);
        manager
            .save(&Settings {
                name: "after-crash".into(),
                volume: 7,
            })
            .unwrap();
        assert_eq!(manager.load().unwrap().name, "after-crash");
    }

    fn wait_for_non_success(child: &mut std::process::Child) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(!status.success(), "crash worker exited successfully");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        panic!("timed out waiting for crash worker");
    }

    #[test]
    fn cross_process_lock_worker() -> Result<(), ConfigError> {
        let Ok(mode) = std::env::var("ATOMIC_CONFIG_WORKER_MODE") else {
            return Ok(());
        };
        let path = PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_PATH").unwrap());
        let ready = PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_READY").unwrap());
        let contended = PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_CONTENDED").unwrap());
        let release = PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_RELEASE").unwrap());
        let done = PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_DONE").unwrap());
        let manager = ConfigManager::<Settings>::with_path(&path);

        match mode.as_str() {
            "holder-save" => manager.with_lock(|| {
                fs::write(&ready, b"ready")?;
                wait_for_release(&release)?;
                Ok(())
            }),
            "holder-init" => manager.with_lock(|| {
                fs::write(&ready, b"ready")?;
                wait_for_release(&contended)?;
                manager.save_locked(&Settings {
                    name: "winner".into(),
                    volume: 99,
                })?;
                fs::write(
                    std::env::var_os("ATOMIC_CONFIG_WORKER_WINNER").unwrap(),
                    b"winner",
                )?;
                wait_for_release(&release)?;
                Ok(())
            }),
            "contender-save" => {
                contend_on_sidecar(&path, &contended)?;
                manager.save(&Settings {
                    name: "saved".into(),
                    volume: 42,
                })?;
                fs::write(done, b"saved")?;
                Ok(())
            }
            "contender-init" => {
                let marker =
                    PathBuf::from(std::env::var_os("ATOMIC_CONFIG_WORKER_MARKER").unwrap());
                contend_on_sidecar(&path, &contended)?;
                let value = manager.load_or_init(|| {
                    fs::write(&marker, b"called").unwrap();
                    Settings {
                        name: "loser".into(),
                        volume: 1,
                    }
                })?;
                fs::write(done, value.name)?;
                Ok(())
            }
            "crash-holder" => manager.with_lock(|| {
                fs::write(&ready, b"ready")?;
                std::process::exit(86);
            }),
            _ => Ok(()),
        }?;
        Ok(())
    }

    fn wait_for_release(path: &Path) -> Result<(), ConfigError> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < deadline {
            if path.exists() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        Err(ConfigError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for release",
        )))
    }

    fn contend_on_sidecar(path: &Path, contended: &Path) -> Result<(), ConfigError> {
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(path))?;
        let mut lock = RwLock::new(lock_file);
        let result = match lock.try_write() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                fs::write(contended, b"contended")?;
                Ok(())
            }
            Ok(_) => Err(ConfigError::Io(io::Error::other(
                "sidecar was not locked by holder",
            ))),
            Err(error) => Err(error.into()),
        };
        result
    }
}
