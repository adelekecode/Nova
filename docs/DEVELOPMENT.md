# Changing Nova

For people who change Nova's code: what a change has to touch, which tests exist, and what CI checks. Read
[CONTRIBUTING.md](../CONTRIBUTING.md) first, which says how to propose a change, and look up in
[ARCHITECTURE.md](../ARCHITECTURE.md#crate-boundaries) where the code for it is.

- [What a change has to touch](#what-a-change-has-to-touch)
- [Kinds of tests](#kinds-of-tests)
- [What CI checks](#what-ci-checks)
- [When a check fails](#when-a-check-fails)

## What a change has to touch

Many tests compare the code with the documentation, so a forgotten place usually fails a test. The name of that test is
given, so that you can run it alone. Everything that users notice also needs a line in the [changelog](../CHANGELOG.md).

### A command

1. **Reading it:** [`crates/protocol/src`](../crates/protocol/src/lib.rs) has the type `Command`, and `TimeSeriesCommand` for
   the commands of Redis. Both protocols use these types. HTTP has paths of its own in `server/src/http/mod.rs`, which use the
   same functions for reading queries and points.
2. **Its feature:** `Command::feature` in [`hello.rs`](../crates/protocol/src/hello.rs) says what `HELLO` calls it. A new
   feature also needs a row in [COMMANDS.md](COMMANDS.md#asking-what-a-server-can-do)
   (`the_documentation_has_every_feature`).
3. **Who may send it:** `right_for` in [`server/src/users.rs`](../crates/server/src/users.rs). It names every command, so
   the compiler asks you to decide. Below it, `changes_data` decides whether a replica refuses it. Add the command to
   `every_command_needs_exactly_its_right` in `server/tests/rights.rs`.
4. **Carrying it out:** `server/src/commands.rs`, or `server/src/timeseries.rs` for the commands of Redis.
5. **The record of administrators' commands:** if it needs the right `admin`, `describe` in
   [`server/src/admin.rs`](../crates/server/src/admin.rs) says what is recorded about it.
6. **`nova-cli`:** the help, completion, and how the answer is shown, in [`crates/cli/src`](../crates/cli/src/main.rs).
7. **An example that stays:** add requests and answers to
   [`version-1.txt`](../crates/server/tests/protocol/version-1.txt). Lines there are never changed or removed, because
   [programs rely on them](COMPATIBILITY.md#what-may-change-within-a-version-of-the-protocol). A command that changes what is
   stored needs more than that, see [a file format](#a-file-format).
8. **Fuzzing:** the targets `protocol`, `arguments`, and `requests` cover it once it is parsed. Run them for a minute.
9. **Documents:** [COMMANDS.md](COMMANDS.md), and [REDIS.md](REDIS.md) or [HTTP.md](HTTP.md) if it can be used there.

### An error code

Add a row to the table of codes in [COMMANDS.md](COMMANDS.md), and its HTTP status to `STATUSES` in
[`server/src/http/mod.rs`](../crates/server/src/http/mod.rs) (`every_documented_code_has_a_status`). Programs decide by the
code and never by the text, so a mistake that a program should handle in another way needs a code of its own. An existing
code never gets another meaning.

### A setting

Declare it once, in `settings` in [`server/src/config.rs`](../crates/server/src/config.rs), with its name, its limits, and a
sentence about it. The file, the environment variable, the option, `--help`, and `check-config` follow from that. Then run
`cargo test -p nova-server the_documentation_has_every_setting`. It prints the table that
[OPERATIONS.md](OPERATIONS.md#configuration-file) needs. A setting needs a default that is right for
most people. If you can't say when somebody would change it, leave it out.

### A metric or a field of `/status`

Metrics are in [`server/src/monitor.rs`](../crates/server/src/monitor.rs) and `crates/engine/src/metrics.rs`. The test
`every_metric_is_documented` in `server/tests/status.rs` compares them with [METRICS.md](METRICS.md), which lists them
all, and names those that it lacks. Another test there checks that every rule is about metrics that exist. If somebody
should be woken because of it, add a rule to [`alerts.yml`](../deploy/grafana/README.md#alerts).

### A problem on `/status`

Add it to `Problem` in [`server/src/problems.rs`](../crates/server/src/problems.rs), and write its page in
[`docs/guides/problems`](guides/problems/README.md) with the parts "Is data at risk?", "What to do", and "When it is over"
(`every_problem_has_a_page_and_every_page_a_problem`).

### A file format

This is the change with the longest consequences, since every later version has to read what this one wrote.

1. **Write an [RFC](rfcs/README.md) first,** and describe the format there or at the top of its source file, byte by byte.
2. **Raise the version** of the format. It is in the first bytes of each file, and an older build refuses a newer one
   instead of guessing.
3. **Change `WRITTEN_FORMATS`** in [`storage/src/lib.rs`](../crates/storage/src/lib.rs) or
   [`wal/src/lib.rs`](../crates/wal/src/lib.rs). `the_formats_that_this_build_writes` in `engine/tests/needs.rs` fails until
   its copy is changed too, and its comment says when `needs::WRITTEN` has to rise.
4. **Keep reading the old one.** Files of earlier versions are in
   [`storage/tests/golden`](../crates/storage/tests/golden) and [`tests/databases`](../tests/databases), and tests open them.
   Never change those. Add new ones next to them.
5. **Let `nova-server migrate` know** if old files should be written again ([RFC 0023](rfcs/0023-upgrades.md)).
6. **Test damage:** cut the file short at each byte and flip bits. It is either read exactly as it was written or refused.
   Its fuzz target does the same with random changes.
7. **Test a crash between any two steps** of writing it, see [below](#kinds-of-tests).
8. **Say in [COMPATIBILITY.md](COMPATIBILITY.md) and the [guide to upgrades](guides/upgrades.md)** what users have to know.

A new **file** in a data directory also needs its name in `NAMES` in
[`engine/src/told.rs`](../crates/engine/src/told.rs) (`every_name_in_the_code_is_known`), a decision whether a
backup has it, and a row in the [table of files](../ARCHITECTURE.md#what-is-on-the-disk).

### A dependency

[Dependencies](policies/dependencies.md) says what to consider. After any change of `Cargo.lock`, write the list of licenses
again with `python3 scripts/licenses.py`. `fuzz` and `nova-console/server` have a `Cargo.lock` of their own, and use Nova's
crates, so they need the new dependency too: run `cargo check` with `--manifest-path fuzz/Cargo.toml`, and the same for
`nova-console/server/Cargo.toml`.

### A document

Commands in [the guides](guides/README.md) are typed by a script that compares the answers:
`python3 scripts/follow_guides.py target/debug`. [PROMETHEUS.md](PROMETHEUS.md) and [PROMQL.md](PROMQL.md) are
compared with the code by tests of `nova-prometheus` and `nova-promql`. New scripts need a place in [`scripts/README.md`](../scripts/README.md)
(`python3 scripts/check_versions.py`).

## Kinds of tests

Use the smallest kind that would have found the mistake. A fault in a calculation needs a unit test, and not a server.

| Kind | Where | Finds |
| --- | --- | --- |
| Unit tests | Next to the code, in `mod tests` or `<name>/tests.rs` | Wrong results of one part |
| Random cases | Tests with `proptest!` | What nobody thought of. A case that failed is kept in `proptest-regressions`, and belongs into the commit |
| A crash at each step | [`engine/tests/crash_matrix.rs`](../crates/engine/tests/crash_matrix.rs), with the steps of `Stage` in `checkpoint.rs` | Writes lost or doubled if the process ends between two steps. A new step of writing files needs a new `Stage` |
| Lost power | [`engine/src/power_loss.rs`](../crates/engine/src/power_loss.rs) | A missing synchronization: it keeps only what was synchronized, and starts again from every such state |
| Faults of a disk | `storage/src/read_faults.rs`, `engine/src/read_faults_tests.rs` | Damage and failed reads that nobody is told about |
| A full disk | [`server/tests/full_disk.rs`](../crates/server/tests/full_disk.rs) | What happens without space. On Linux it needs `NOVA_TEST_DISK`, see [CONTRIBUTING.md](../CONTRIBUTING.md#local-checks) |
| A running server | [`server/tests`](../crates/server/tests), one file for each topic, such as `http.rs` or `crash.rs` | Faults between the parts, seen as a client sees them |
| Earlier databases | [`server/tests/databases.rs`](../crates/server/tests/databases.rs) | Files of an earlier version that open with other answers |
| Replication and failover | `crates/replication`, `server/src/replication/`, `server/tests/failover.rs` | Two servers that accept writes at once, changes in another order. Without a network where possible |
| Fuzzing | [`fuzz`](../fuzz/README.md) | Bytes from a client or a disk that cause a panic, or are read wrongly |
| Hours and days | [`scripts`](../scripts/README.md#hours-and-days) | Memory or files that grow, faults that need a long time |
| Clients and examples | `clients/check.py`, `examples/run_all.py` | Answers that real clients read differently |

**A few habits:**

- A test for a mistake has to fail without the correction. Try it once.
- Wait for something to happen, with a limit of a minute, and never for a fixed time. The machines of CI are slow.
- Change the clock with the means of the tests, and don't sleep.
- To run one test: `cargo test -p nova-engine power_loss::` or any other part of its name. `NOVA_LONG_TESTS=1` runs every
  state and more random cases, which takes much longer.
- Tests of lost power write a lot of small files. They are many times faster if `TMPDIR` is a directory in memory, such as
  `/dev/shm` on Linux.

## What CI checks

[`ci.yml`](../.github/workflows/ci.yml) runs for each pull request. Before opening one, the commands in
[CONTRIBUTING.md](../CONTRIBUTING.md#local-checks) are enough. This table helps to repeat a job that failed:

| Job | What it does | Here |
| --- | --- | --- |
| Format, lint, and test | Formatting, Clippy, all tests on Linux | The three commands in CONTRIBUTING.md |
| The same | Builds without HTTP and without encryption | `cargo clippy -p nova-server --all-targets --no-default-features -- -D warnings`, and once more with `--features http` |
| The same | Versions, licenses, answers that stay the same | `python3 scripts/check_versions.py`, `scripts/licenses.py --check`, `scripts/check_protocol.py origin/main` |
| The same | Examples and guides, on a server that was just built | `python3 examples/run_all.py`, `python3 scripts/follow_guides.py target/debug`. They need the [Python packages](../examples/README.md) and `redis-cli` |
| The same | The fuzz targets still build | `cargo clippy --manifest-path fuzz/Cargo.toml --all-targets --locked -- -D warnings` |
| Test on macOS | All tests, side by side | `cargo nextest run --workspace --all-features` |
| Minimum supported Rust version | Builds with the oldest Rust that is supported | [Rust versions](policies/rust-versions.md) |
| Dependency advisories and licenses | Known vulnerabilities, licenses that aren't allowed | `cargo deny check` |
| Coverage report | Fails if tests run a smaller share of the code for logs, storage, and checkpoints | Add tests for the lines that the report names |
| Install as a service, replication between services | The unit of systemd and `install.sh`, on a real system | Needs Linux with systemd |
| nova-cli in a terminal | Uses it as a person would | `python3 scripts/cli_terminal.py target/debug` |
| Little memory | A server with 1 GiB, next to a program that takes more | Needs Linux and root, see [scripts](../scripts/README.md#little-memory) |
| The jobs of the console | The website in `nova-console` | `nova-console/README.md` |

Other workflows run only if their files changed: the [clients](../clients/README.md), Grafana, Kubernetes, Prometheus, the
container image, and releases. Every week, [`scheduled.yml`](../.github/workflows/scheduled.yml) runs what takes too long for
each change: fuzzing, Miri, ThreadSanitizer, the long tests, and failover with a failing network. A maintainer can start it
for a branch, also with a single job. A failure there opens an issue by itself.

## When a check fails

- **A test compares with a document:** its message has the text that the document needs, or the name that it lacks.
- **`check_protocol.py`:** an answer in `version-1.txt` was changed. If the old answer was wrong, talk about it in an issue
  first, because programs may rely on it.
- **`the_formats_that_this_build_writes`:** read the comment above it before changing the copy.
- **A crash or power loss test:** it prints the step or the state at which it failed. Look at what was on the disk then, not
  at what the code did afterwards.
- **A test that only fails sometimes** is a mistake in the test or in Nova. Say in the pull request which one it was. Running
  it again until it passes hides one of them.
- **Something unrelated to your change:** say so in the pull request, with a link to the run.
