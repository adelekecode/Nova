# Contributing to Nova

Thank you for helping build Nova. The project is early, so clear problem statements and small,
well-tested changes are especially valuable.

## Where to start

- [README.md](README.md#quick-start) gets a server running in a few minutes. Reporting what was unclear or
  didn't work is a useful first contribution.
- [ARCHITECTURE.md](ARCHITECTURE.md) explains how a write and a read travel through the code, and where to begin reading.
- [Changing Nova](docs/DEVELOPMENT.md) lists what a new command, setting, metric, or file format has to touch, which kinds of
  tests there are, and what CI checks.
- [ROADMAP.md](ROADMAP.md) lists what is open. Ask in an issue before you start on an item, because it may be
  in progress.
- Tests that crash, fill, or damage a database, and benchmarks on other hardware, are always welcome.

## What you need

| For | You need |
| --- | --- |
| Building and testing | [Rust](https://rustup.rs). `rust-toolchain.toml` names the version, and `rustup` installs it at the first build |
| Encryption, and the server on Linux | A C compiler, such as from `build-essential` on Debian or `xcode-select --install` on macOS. On Linux also `make`, for the memory allocator |
| The scripts | Python 3.11 or newer |
| Following the guides | `redis-cli`, `curl`, and [Python packages](examples/README.md) |
| Fuzzing | A nightly Rust and `cargo-fuzz`, see [fuzz](fuzz/README.md#running) |

A first build of everything takes a few minutes, and `target/` grows to several gigabytes.

```bash
git clone https://github.com/adelekecode/Nova && cd Nova
cargo test -p nova-types           # The smallest crate, to see that it works
cargo run -p nova-server -- --help # The server
```

## Before coding

- Search existing issues.
- Open an issue before substantial API, storage-format, or architecture work. Accepted proposals
  should be captured through the process in [`docs/rfcs`](docs/rfcs/README.md), starting from the
  [template](docs/rfcs/template.md). Record smaller decisions that are hard to reverse in
  [`docs/adr`](docs/adr/README.md).
- Keep pull requests focused on one concern.
- Do not include generated build output or local database files.

## Branches

- `dev` is the only working branch. `main` only changes by merging `dev` into it.
- Open pull requests against `dev`, from a fork if you can't push here.
- The repository has at most two other branches at a time, for work that has to happen next to the work on
  `dev`. They are merged into `dev` soon, and deleted right after that.

## Local checks

Run these before opening a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
```

Add tests for bug fixes and observable behavior changes. Changes to durable formats must include
recovery and corruption tests and explain compatibility implications.

CI runs the tests on macOS with [cargo-nextest](https://nexte.st), which runs the test programs side by side.
If you have it, `cargo nextest run --workspace --all-features` does the same here, and `cargo test --doc` adds the
examples in the documentation. Tests that depend on how fast a background thread is are listed in
`.config/nextest.toml` and never run next to each other.

To work on one crate, name it: `cargo test -p nova-wal`. [ARCHITECTURE.md](ARCHITECTURE.md#crate-boundaries)
says what each crate is responsible for.

The test of a disk that is really full creates an image of 64 MB on macOS, and removes it afterwards. Elsewhere it only
runs if `NOVA_TEST_DISK` names a directory on a small disk that it can fill up, as [CI](.github/workflows/ci.yml) does.

CI also checks the
[minimum Rust version](docs/policies/rust-versions.md) and [dependencies](docs/policies/dependencies.md).
It reports coverage, and fails if tests run a smaller share of the log, storage, or checkpoint code than
before. [The limits](.github/workflows/ci.yml) are at the end of the coverage job.

Each week, CI runs the [fuzz targets](fuzz/README.md), Miri, ThreadSanitizer, and the long tests of crashes, power
loss, and random cases, and measures [slow disks](scripts/README.md#slow-disks). Other runs of those tests check one
state of each kind and fewer random cases; set `NOVA_LONG_TESTS=1` to run them all. To run them for a branch, start the
workflows "Scheduled checks" and "Slow disks" by hand. The tests of power loss print `NOVA_TEST_SEED`; set it to the
same number to get the same states again.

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
[changelog](CHANGELOG.md), and describe them in the documentation. [Changing Nova](docs/DEVELOPMENT.md#what-a-change-has-to-touch)
says where.

Contributions are accepted under the project's [MIT License](LICENSE).

[Maintainers and reviewers](docs/policies/maintainers.md) describes how changes are reviewed and merged, and
[Governance](GOVERNANCE.md) who decides, and what happens if the maintainer can't go on.

By participating, you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md).
