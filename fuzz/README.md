# Fuzzing Nova

These targets feed generated input to the code that reads bytes from a client or a disk. They need a
nightly compiler, so they form their own workspace and the usual `cargo` commands don't build them.

| Target | Checks that |
| --- | --- |
| `protocol` | Parsing a request or a query result never panics, what was read can be written and read again, errors are short and harmless to a terminal, and those about a login say nothing of it |
| `resp` | Requests of Redis clients are read the same in whatever pieces they arrive, and what is incomplete is only kept as long as it can become a request |
| `arguments` | A command that arrives as separate arguments means the same as in one line, and no argument adds words to it |
| `timeseries` | Parsing a time series command of Redis never panics, the result keeps the rules that the server relies on, and it can be written and read again |
| `promql` | Reading a query of Prometheus never panics or exceeds its limits, and what was read can be written and read again |
| `http` | Lines, JSON, and other texts in HTTP requests never cause a panic, and all points that are accepted can be stored and mean the same in Nova's own protocol |
| `remote_write` | A message from Prometheus is read the same twice, nothing in it disappears without being counted, and every series that is accepted can be written as text and read again |
| `remote_write_body` | A compressed body never takes more memory than it announces, and is expanded or refused without panicking |
| `wal_replay` | Replay is repeatable, removes only an unfinished end, and never changes a damaged log |
| `wal_repair` | A repaired log replays, keeps every intact write, and the original is backed up. Records from a newer version are only dropped on request |
| `segment` | A segment returns the points that were put into it, every way of reading it agrees, merging keeps every point that isn't too old, and damage is named and never hidden. A copy in a backup has the same points and the same index, whatever happens to the file meanwhile |
| `manifest` | A store opens with exactly the state in its manifest or not at all, and the next commit follows from it |
| `rules` | Retention rules are read exactly as they were stored, or not at all |
| `backup` | The list of files in a backup is read exactly as it was stored, or not at all, and names no file outside of the backup |
| `backup_check` | A check of a backup with several files names every file that isn't as listed or can't be used, changes nothing, and never takes a damaged backup for an intact one |
| `index_copy` | A segment whose start or index is damaged opens from the copy of its index with exactly its points, or not at all, also if the copy has wrong lengths |
| `descriptions` | Descriptions of series are read exactly as they were stored, and only the last ones can be left out, if they were cut short |
| `deletions` | Deletions are read exactly as they were stored, or not at all |
| `values` | Every codec gives back the exact bits of any values, the smallest one is used, and other bytes are refused or decoded in full |
| `replication` | Messages between a primary and its replicas and between voters, and the files `REPLICATION` and `VOTES`, are read exactly as they would be written, or refused with a short message, and a newer file is told apart from damage |
| `position` | The file `POSITION` of a backup, where its logs begin, is read exactly as it was written, or counts as damaged |
| `gaps` | The notes of gaps are read exactly as they were stored, or not at all, and a file that can't be read is left as it is |
| `users_file` | A users file is read without panicking, its errors are short and never repeat a hash of a password, and a pattern of metrics matches exactly the names that it stands for |
| `requests` | A request in Nova's own protocol or in RESP is read without panicking, and a user who may use only some metrics may never send one that a user who may use all of them may not |
| `status_head` | The head of a request to the status address, which comes before the login, is read without panicking, and a login in it is read as it was written |
| `promql_evaluation` | Computing a query of Prometheus never panics, uses its data as promised, gives back all memory but that of its answer, and gives the same answer whether or not points that it no longer needs are left out |

## Running

```bash
rustup toolchain install nightly
cargo +nightly install cargo-fuzz --locked

# From the repository root. Stops after a minute, or at the first failure.
cargo +nightly fuzz run wal_replay -- -max_total_time=60
```

All targets except `protocol`, `resp`, `arguments`, `timeseries`, `promql`, `http`, `remote_write`, `remote_write_body`, `values`, and
`replication` write small files for every input. Set `TMPDIR` to a memory-backed directory, such as `/dev/shm` on Linux, to make them
much faster. On macOS, this creates one of 64 MB, and `hdiutil detach /Volumes/nova-fuzz` removes it again:

```bash
diskutil erasevolume HFS+ nova-fuzz $(hdiutil attach -nomount ram://131072)
```

`protocol` and `resp` find much more with a list of words that mean something to them:

```bash
cargo +nightly fuzz run protocol -- -max_total_time=60 -dict=fuzz/dictionaries/protocol.dict
```

CI runs every target for a few minutes each week and keeps any failing input as a build artifact. For
every change, it only checks that the targets still compile.

Some targets also have limits in `options/<name>.txt`, which CI passes on: the longest input, the largest single
allocation in MB, and the seconds that one input may take. With inputs of at most 64 KiB, an allocation of several MB
can only come from a length that the reader trusted. The allocation limit needs AddressSanitizer, which `cargo fuzz`
uses by default.

```bash
cargo +nightly fuzz run index_copy -- -max_total_time=60 $(cat fuzz/options/index_copy.txt)
```

Some targets also have inputs to begin with in `seeds/<name>/`, for paths that random changes rarely reach in minutes.
CI reads them as a second corpus, so every run tries them first. Add a seed for an input that once found a fault, and
give it a name that says what it does:

```bash
cargo +nightly fuzz run index_copy fuzz/corpus/index_copy fuzz/seeds/index_copy
```

## When a target fails

The failing input is saved in `fuzz/artifacts/<target>/`. Run it again with
`cargo +nightly fuzz run <target> <file>`, and shrink it with `cargo +nightly fuzz tmin <target> <file>`.
Then add a normal test that reproduces the problem, so it stays fixed without fuzzing.

## Adding a target

1. Write `fuzz_targets/<name>.rs`. Assert what must hold for any input, not only that nothing
   panics.
2. Add a `[[bin]]` section to `Cargo.toml`.
3. Add the name to the matrix in `.github/workflows/scheduled.yml` and to the table above.

Formats with checksums reject almost all random input at once. Give the input correct checksums, so the
decoder behind them is reached too. There are two ways to do it:

- `write_log` in `src/lib.rs` puts a correct frame header before parts of the input. Such a part has at most 255 bytes, so
  one kind of part describes a frame instead, with a series of 12,800 bytes or 256 labels. The seeds of `wal_replay` and
  `wal_repair` have such frames.
- `segment` builds a file that is mostly valid, changes a few bytes, and only then computes the checksums. This
  reaches much deeper. If nothing was changed, the target also knows what the file has to contain.

Text has a similar problem, since random text almost never spells a keyword. There are two ways to solve it:

- `words` in `src/lib.rs` chooses most words from a list. `arguments` and `timeseries` use it.
- `dictionaries/<name>.dict` has words that the fuzzer puts into the input. CI uses the file if there is one
  with the name of the target.

Before relying on a new target, remove a check from the code it tests, and see whether it notices.

These files build formats by hand, and have to change when the format does:

| Format | Built by |
| --- | --- |
| Log | `write_log` in `src/lib.rs` |
| Segments and the manifest | `crates/storage/tests/storage/layout.rs`, shared with the tests there |
| Retention rules | `fuzz_targets/rules.rs` |
| The list of files in a backup | `fuzz_targets/backup.rs` |
| Descriptions of series | `fuzz_targets/descriptions.rs` |
| Deletions | `fuzz_targets/deletions.rs` |
