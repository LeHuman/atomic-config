# Agent guidance for `atomic-config`

## Scope

This file governs work in this crate only. The implementation is intentionally
small and self-contained. Do not modify files outside the requested scope,
and do not change public behavior to make documentation examples easier.

## Sources of truth

- `src/lib.rs` is the source of truth for the public API, serialization,
  filesystem sequencing, locking, error variants, and tests.
- `Cargo.toml` is the source of truth for the crate version, MSRV (`1.85`),
  dependencies, package metadata, and license expression.
- `.github/workflows/ci.yml` is the source of truth for the CI checks and
  supported stable/MSRV validation matrix.
- `README.md` is user-facing documentation and must describe the current
  implementation without invented links or unsupported guarantees.

## Behavior invariants

- Every current file is a TOML envelope with an integer top-level `version`
  and a top-level `config` table. Current versions deserialize the envelope
  directly. Older versions pass the original TOML text to `migrate`; newer
  versions return `FutureVersion`.
- `ConfigManager::new` uses `directories::ProjectDirs::from` and validates a
  one-component relative filename. `with_path` accepts an explicit path and
  has no constructor filesystem side effects.
- Public `load`, initialization, and `save` operations use
  `<config>.lock`, opened read/write without truncation. The lock is advisory,
  exclusive for the operation, and held through callbacks and replacement.
- Migration writes the exact old primary bytes to `<config>.bak` before
  replacing the primary. The backup is one generation and is overwritten by
  the next migration. Current loads and ordinary saves do not create it.
- Migration and initialization callbacks must not perform an operation using
  the same sidecar path, including through another manager. The operation lock
  is not reentrant.
- Temporary-file replacement provides replacement atomicity, not a guarantee
  stronger than the OS and filesystem. Unix reports parent-directory sync errors
  after replacement; Windows has no portable equivalent. API, format, locking,
  and ordering are intended to be comparable on Linux and Windows.
- Advisory locking coordinates only cooperating processes, one operation at a
  time. A manager does not refresh a previously loaded value automatically or
  serialize a separate load and save as one transaction.

## Required checks

Use the repository's checks when implementation changes require validation:

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
cargo package --locked --allow-dirty
```

For documentation-only changes, at minimum run `cargo test --doc` when Rust
examples are affected and `git diff --check`. The parent task owns final
validation and may choose the complete CI-equivalent set.

## Change review checklist

- [ ] Scope is limited to this crate and the requested files.
- [ ] Public API, error behavior, envelope shape, and MSRV remain accurate.
- [ ] Primary, `.bak`, and `.lock` ordering and naming are unchanged unless
      the change explicitly requires a compatibility decision.
- [ ] Migration and initialization callbacks remain non-reentrant for the same
      sidecar path.
- [ ] Advisory-lock assumptions and Linux/Windows parity limitations are
      documented honestly.
- [ ] Failure paths preserve the documented primary and backup behavior.
- [ ] Tests cover changed behavior, including relevant cross-process or
      platform-specific behavior.
- [ ] README examples compile or are checked as documentation examples, and
      no repository URL or unsupported durability claim was added.
