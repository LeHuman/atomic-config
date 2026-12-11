# atomic-config

<!-- KEYWORDS: Rust, TOML, configuration, migration -->
<!-- LANGUAGES: Rust -->

## About

<!-- DESCRIPTION START -->
`atomic-config` stores versioned application configuration as human-readable
TOML. It serializes a value to a same-directory temporary file, syncs that
file, and atomically replaces the destination. This gives replacement
atomicity: a crash does not expose a partially written replacement. It does
not promise stronger durability than the operating system and filesystem
provide.
<!-- DESCRIPTION END -->

The crate is deliberately independent of any particular settings type. Your
type implements [`VersionedConfig`] to declare its current schema version and
to migrate older TOML into the current type.

## Guarantees and limitations

- A successful `save` writes the complete current envelope through an atomic
  replacement sequence.
- A migration receives the old version and the original TOML text. The old
  primary is backed up before the migrated primary is written.
- `load`, `load_or_init`, `load_or_default`, and `save` serialize cooperating
  processes with an advisory `<config>.lock` sidecar.
- The lock is advisory. Programs that read or write the same file without
  using this crate are not serialized by it.
- A manager does not cache a loaded value. Call `load()` again when fresh state
  is needed after another process may have written the file.
- The lock covers each operation, not a separate `load()` followed by `save()`.
  Concurrent read-modify-write sequences can overwrite one another unless the
  caller coordinates the full sequence.
- Migration and initialization callbacks run while the operation lock is
  held. They must not use the same sidecar path, including through another
  manager.
- Unix syncs the parent directory after replacement. If that sync fails, the
  operation returns an error even though the destination has changed. Windows
  has no portable equivalent; the file format and operation ordering are
  otherwise intended to be comparable on Linux and Windows.

## Installation

Add the crate and Serde with derive support to an existing Cargo project:

```sh
cargo add atomic-config
cargo add serde --features derive
```

Or add the dependencies directly:

```toml
[dependencies]
atomic-config = "1"
serde = { version = "1", features = ["derive"] }
# Add this when a migration parses a previous schema directly.
toml = "1.2"
```

## Quick start

This is a complete `src/main.rs` example. `load_or_default` initializes a
missing file with `Settings::default()`, and `save` persists later changes.

```rust
use atomic_config::{ConfigError, ConfigManager, VersionedConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct Settings {
    volume: u8,
    device: String,
}

impl VersionedConfig for Settings {
    fn version() -> u32 {
        1
    }

    fn migrate(old_version: u32, _raw_content: &str) -> Result<Self, ConfigError> {
        Err(ConfigError::Migration(format!(
            "no migration is defined for schema version {old_version}"
        )))
    }
}

fn main() -> Result<(), ConfigError> {
    let manager: ConfigManager<Settings> = ConfigManager::new(
        "com.example",
        "Example",
        "Player",
        "settings.toml",
    )?;

    let mut settings = manager.load_or_default()?;
    settings.volume = 75;
    settings.device = "default".to_owned();
    manager.save(&settings)?;

    println!("saved {}", manager.path().display());
    Ok(())
}
```

`VersionedConfig` requires `Serialize` and `DeserializeOwned`; it does not
require `Default`. The migration callback is only needed when an existing
file has a lower version than `version()`. A file with a higher version is
rejected instead of being passed to the callback.

## Choosing a path

`ConfigManager::new(qualifier, organization, application, filename)` passes
the first three arguments to `directories::ProjectDirs::from` and places the
file in that project's standard configuration directory. The constructor does
not create directories or files. `filename` must be a non-empty relative path
with exactly one normal component. An unavailable standard directory returns
`ConfigError::NoConfigDir`.

Use `ConfigManager::with_path(path)` when the application supplies an explicit
path, such as for a portable installation or a test:

```rust
let manager = ConfigManager::<Settings>::with_path("config/settings.toml");
```

`with_path` accepts the path as supplied and does not touch the filesystem at
construction time. The first filesystem operation creates the parent needed
for the lock sidecar or write. `path()` returns the manager's destination as a
`&Path`.

## API behavior

| API | Behavior |
| --- | --- |
| `ConfigManager::new(...)` | Selects the OS-standard configuration directory. Validates `filename`; does not create filesystem entries. |
| `ConfigManager::with_path(path)` | Targets an explicit path without constructor side effects. |
| `manager.path()` | Returns the configured destination path. |
| `manager.load()` | Requires the primary file. A missing primary is `ConfigError::Io` with source kind `NotFound`; an older file is migrated and rewritten. |
| `manager.load_or_default()` | Loads an existing file, or saves and returns `T::default()` when the primary is missing. |
| `manager.load_or_init(callback)` | Loads an existing file, or calls the callback and saves its result while the primary is still missing and the operation lock is held. |
| `manager.save(&value)` | Serializes and atomically replaces the primary using the operation lock. |
| `VersionedConfig::version()` | Returns the schema version written by the current program. |
| `VersionedConfig::migrate(old_version, raw_content)` | Converts an older file's version and original TOML text into the current type. |

All public load, initialization, and save operations use the same sidecar lock
for the manager's path. A call may therefore create the parent directory and
`<config>.lock` even when the primary is absent.

## On-disk format

The current representation is a TOML envelope with a top-level integer
`version` and a top-level `config` table:

```toml
version = 1

[config]
volume = 75
device = "default"
```

When the version equals `T::version()`, the `config` table is deserialized
directly into `T`. When the version is older, the original document is passed
as text to `T::migrate`; the migrated value is then serialized in the current
envelope. A missing, non-integer, negative, or out-of-range version is
rejected. A version newer than the implementation's version returns
`ConfigError::FutureVersion`.

### Migration example

Suppose version 1 stored fields at the top level and version 2 adds a default
`theme` field inside the current envelope. An old file might be:

```toml
version = 1
name = "legacy"
volume = 11
```

The current type can migrate that raw document as follows:

```rust
use atomic_config::{ConfigError, VersionedConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct Settings {
    name: String,
    volume: u8,
    theme: String,
}

#[derive(Deserialize)]
struct SettingsV1 {
    name: String,
    volume: u8,
}

impl VersionedConfig for Settings {
    fn version() -> u32 {
        2
    }

    fn migrate(old_version: u32, raw_content: &str) -> Result<Self, ConfigError> {
        match old_version {
            1 => {
                let old: SettingsV1 = toml::from_str(raw_content)?;
                Ok(Self {
                    name: old.name,
                    volume: old.volume,
                    theme: "system".to_owned(),
                })
            }
            other => Err(ConfigError::Migration(format!(
                "unsupported old schema version {other}"
            ))),
        }
    }
}
```

After a successful migration, the exact old bytes are atomically written to
`settings.toml.bak`, then the current representation replaces
`settings.toml`:

```toml
version = 2

[config]
name = "legacy"
volume = 11
theme = "system"
```

The backup is written before the primary. It can therefore advance even if a
later primary write fails. It contains one previous generation and is
overwritten by the next migration. Ordinary saves and loads at the current
version do not create a backup.

## Sidecars, locking, and operations

For a primary path such as `settings.toml`, the manager uses:

- `settings.toml.lock`: a read/write sidecar opened without truncation, so its
  inode remains stable. A held advisory lock is released by the operating
  system when the process exits, including after a crash. The sidecar itself
  may remain on disk.
- `settings.toml.bak`: the exact pre-migration bytes, written only when an
  older schema is migrated.

The lock is held for the complete filesystem transaction, including migration
or initialization callbacks and atomic replacement. Do not call `load`,
`load_or_init`, `load_or_default`, or `save` for the same sidecar path from a
callback. This includes calling through a second manager and can deadlock or
fail because the lock is not reentrant.

On Linux and other Unix platforms, the temporary file and parent-directory
sync are part of the write sequence. Windows uses the same public API,
envelope, sidecar naming, and operation ordering, but has no portable
equivalent to the Unix parent-directory sync. In every environment, advisory
locking coordinates only processes that cooperate with the sidecar protocol.

## Errors and operational guidance

- Use `load()` when absence is an error. Inspect the source of
  `ConfigError::Io` for `std::io::ErrorKind::NotFound`.
- Use `load_or_default()` or `load_or_init()` when the application owns first
  initialization. The initialization callback is invoked only while the
  primary is absent, after the operation lock is acquired.
- Treat `TomlDe`, `MissingVersion`, `InvalidVersion`, and `FutureVersion` as
  invalid or incompatible on-disk data. These failures do not rewrite the
  primary.
- Treat `Migration` as an application-defined migration failure. The primary
  is not replaced when migration or migrated-value serialization fails, and
  an existing backup is not changed in those cases.
- A serialization, temporary-file, lock, permission, or sync error is returned
  as an error. A parent-directory sync error can occur after the primary has
  changed.
- Keep callbacks short and free of same-sidecar filesystem operations. If a
  process updates the file outside the manager, call `load()` again before
  relying on the new state.

## Development

### MSRV

The minimum supported Rust version is **1.85**, as declared by
`rust-version` in `Cargo.toml`.

### Tests and checks

Run the same checks used by CI:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo package --locked --allow-dirty
```

The test suite covers initialization, current loads, malformed and future
versions, migration backups, callback and cross-process locking behavior, and
crash lock release. `cargo test --doc` also checks Rust documentation examples
when documentation-only changes are being validated.

Contributions should preserve the envelope and sidecar contracts above and
should add or update focused tests for behavior changes. Keep public API and
platform claims aligned with the implementation and the declared MSRV.

## License

Licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.
