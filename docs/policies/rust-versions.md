# Supported Rust versions

- **Minimum version.** Nova builds with the version named by `rust-version` in `Cargo.toml`. CI
  checks it on every pull request. Trouble with a later stable version is a bug.
- **Development version.** `rust-toolchain.toml` pins the compiler used for formatting, lints, and tests,
  so that results don't depend on when they were run. It is never older than the minimum.
- **Nightly.** Only the weekly checks use it: fuzzing, Miri, and ThreadSanitizer. Nothing that Nova ships
  may need it.

## Raising the minimum

Raise it when a newer version offers something that makes Nova simpler, safer, or faster, or when a
dependency needs it for a fix. A new release of Rust is not a reason by itself.

Do it in a separate pull request that says what it is for and has a changelog entry. Until version 1.0,
raising the minimum is not treated as a breaking change.

When the minimum or the pinned version changes, update `Cargo.toml`, `rust-toolchain.toml`, and the
toolchain versions in `.github/workflows/`.
