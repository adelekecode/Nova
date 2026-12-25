# 0.1.0-dev-2026-12-24

**This database was not made by a release.** It was made by an unreleased development build of Nova 0.1.0, from the
branch `log-archive-3` on December 24, 2026, because there was no release yet. It stands in for the first release
until that release has a directory of its own here. It has a rule from one series into another (`TS.CREATERULE`), which
builds before that day can't read.

- `data/` is the data directory that the server left after a clean stop, without its lock file.
- `expected.json` lists the commands whose answers must stay the same, with the exact answer that this build gave. A
  command is text for Nova's own protocol, or a list of words for the protocol of Redis.
  Two answers were corrected since, for `TS.RANGE` and `TS.MGET` of `wind.speed.avg`: this build already showed the
  period of the newest point of `wind.speed` there, which Redis only shows with `LATEST`.
- `made-by.txt` has the version and commit of the build.

The test `every_earlier_database_opens_with_the_same_answers` in `crates/server/tests/databases.rs` opens a copy with
the current build, compares every answer, writes, restarts, runs `nova-server migrate --apply`, and compares again. `make_a_test_database` in the same file
made this directory. [RFC 0023](../../../docs/rfcs/0023-upgrades.md#testing) explains why.

Once a release is made, the files in its directory never change again. A newer build that can't open them, or answers
differently, has broken that release's databases, and has to be fixed instead of the files.
