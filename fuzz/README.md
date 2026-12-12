# Fuzzing Nova

These targets feed generated input to the code that reads bytes from a client or a disk. They need a
nightly compiler, so they form their own workspace and the usual `cargo` commands don't build them.

| Target | Checks that |
| --- | --- |
| `protocol` | Parsing a request line never panics |
| `wal_replay` | Replay is repeatable, removes only an unfinished end, and never changes a damaged log |
| `wal_repair` | A repaired log replays, keeps every intact write, and the original is backed up |

## Running

```bash
rustup toolchain install nightly
cargo install cargo-fuzz --locked

# From the repository root. Stops after a minute, or at the first failure.
cargo +nightly fuzz run wal_replay -- -max_total_time=60
```

The WAL targets write a small file for every input. Set `TMPDIR` to a memory-backed directory, such
as `/dev/shm` on Linux, to make them much faster.

CI runs every target for a few minutes each week and keeps any failing input as a build artifact.

## When a target fails

The failing input is saved in `fuzz/artifacts/<target>/`. Run it again with
`cargo +nightly fuzz run <target> <file>`, and shrink it with `cargo +nightly fuzz tmin <target> <file>`.
Then add a normal test that reproduces the problem, so it stays fixed without fuzzing.

## Adding a target

1. Write `fuzz_targets/<name>.rs`. Assert what must hold for any input, not only that nothing
   panics.
2. Add a `[[bin]]` section to `Cargo.toml`.
3. Add the name to the matrix in `.github/workflows/scheduled.yml` and to the table above.

Formats with checksums reject almost all random input at once. Give the input correct checksums, as
`write_log` in `src/lib.rs` does, so the decoder behind them is reached too. `write_log` builds the
frame header itself and has to change when the log format does.

Segment files, the manifest, and snapshots don't have targets yet.
