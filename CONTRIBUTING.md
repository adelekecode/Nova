# Contributing to Nova

Thank you for helping build Nova. The project is early, so clear problem statements and small,
well-tested changes are especially valuable.

## Before coding

- Search existing issues and discussions.
- Open an issue before substantial API, storage-format, or architecture work. Accepted proposals
  should be captured through the process in [`docs/rfcs`](docs/rfcs/README.md), starting from the
  [template](docs/rfcs/template.md). Record smaller decisions that are hard to reverse in
  [`docs/adr`](docs/adr/README.md).
- Keep pull requests focused on one concern.
- Do not include generated build output or local database files.

## Local checks

Run these before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

Add tests for bug fixes and observable behavior changes. Changes to durable formats must include
recovery and corruption tests and explain compatibility implications.

To work on one crate, name it: `cargo test -p nova-wal`. [ARCHITECTURE.md](ARCHITECTURE.md#crate-boundaries)
says what each crate is responsible for.

CI also runs the tests on macOS, and checks the
[minimum Rust version](docs/policies/rust-versions.md) and [dependencies](docs/policies/dependencies.md).
It reports coverage, and fails if tests run a smaller share of the log, storage, or checkpoint code than
before. [The limits](.github/workflows/ci.yml) are at the end of the coverage job.

Each week, CI runs the [fuzz targets](fuzz/README.md), Miri, and ThreadSanitizer. To run them for a branch,
start the workflow "Scheduled checks" by hand.

## Other tools

- **Performance.** Measure before and after with `nova-bench`, on the same quiet machine. See
  [`benchmarks`](benchmarks/README.md). `compare` exits with an error if the second result is worse:

  ```bash
  cargo run --release -p nova-bench -- --json before.json
  # Make the change, then:
  cargo run --release -p nova-bench -- --json after.json
  cargo run --release -p nova-bench -- compare before.json after.json --threshold 10
  ```

  Choose a threshold above the difference between repeated runs of the same build.
- **Profiling.** [`scripts`](scripts/README.md) has helpers that show where time and memory go.
- **Fuzzing.** Changes to code that reads requests or files should be run through its target in
  [`fuzz`](fuzz/README.md).

## Commits and pull requests

Use clear, imperative commit subjects. In the pull request, explain the problem, the chosen
approach, test evidence, and any performance or compatibility impact. Add user-visible changes to the
[changelog](CHANGELOG.md).

[Maintainers and reviewers](docs/policies/maintainers.md) describes how changes are reviewed and merged.

By participating, you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
