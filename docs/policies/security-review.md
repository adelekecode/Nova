# Where a security review can start

Nova hasn't had a security review by somebody from outside yet. This page is what its developers looked at themselves, so
that a reviewer knows what was read, with which questions, and what is meant to be as it is. **It proves nothing:** most of
it comes from reading the code, and the people who wrote the code miss the same things twice.

The [security policy](../../SECURITY.md) lists what Nova doesn't protect against, and says how to report something privately.

## Text from others

The question was the same everywhere: what happens if a name or a value has a line break, a quote, a brace, a control
character, or 12,000 characters? It was asked in December 2026 of the server, `nova-cli`, the Rust client, and the packages
for Python and TypeScript.

| Where | What makes it safe | Code |
| --- | --- | --- |
| Names of series | Always one line. Quotes, backslashes, and control characters are written as escapes. At most 12,288 bytes and 256 labels can be written | `crates/types` |
| Errors to clients | One line, whatever they quote. They show at most 64 characters of what a command had in place of a name or number | `commands.rs`, `mistakes.rs` in `crates/protocol` |
| Logins | No error, log, or debug text shows a password, also if it was sent in the wrong place | `login.rs`, `redis.rs` |
| Answers over the Redis protocol | Texts have a length. Simple strings and errors can't have line breaks | `resp.rs` |
| HTTP, JSON, PromQL, and OpenMetrics | Each writes text by the rules of its format. Browsers are told not to guess the type | `http/`, `crates/prometheus-api`, `crates/metrics` |
| What other servers say | One line, and shortened, where it arrives: names of replicas, reasons, and addresses from voters | `replication/frames.rs`, `replication/failover.rs` |
| `/status` | Each line is one value, whatever is in it | `monitor.rs` |
| `nova-cli` | Control characters never reach the terminal. With `--raw` into a file or another program, answers stay as they are | `crates/cli` |
| Import and export | Fields are quoted, and a series is read by the same rules as in a command | `crates/cli/src/transfer` |
| Names of backups | Letters, digits, `-`, `_`, and `.`, and no dot at the start, so a name can't lead to another directory | `backup_writer.rs` |
| Names of users | Letters, digits, `-`, `_`, and `.` | `users.rs` |

Characters that change the direction of text, and invisible ones, are kept in names, since Arabic and Hebrew need them. A
name can therefore look like another one.

## Before a login

With a password, somebody who hasn't logged in can do this and nothing else:

- **Take a place.** At most 128 connections, or half of `max_connections` if that is less, can be without a login. The
  next one takes the place of the oldest from the address that has the most. A network of IPv6 (`/64`) counts as one
  address. Agreeing on encryption counts too.
- **Send little.** A request has at most 1,024 bytes, and a connection is closed if 256 KiB of answers aren't read. Over
  HTTP, the head of a request has at most 16 KiB, and its body isn't read before the login.
- **Stay for 10 seconds**, or for three wrong passwords.
- **Guess slowly.** An address has ten attempts at once and then one per second. A wrong password is answered after a
  second. Whether the user or the password was wrong isn't said, and the time doesn't say it either: what Nova looks
  for is a digest of both with a key that only the running server knows.
- **Learn nothing.** Not even the version. `/health` and `/ready` on the status address say yes or no.

Without a password, Nova refuses to listen on an address that other machines can reach, unless
`allow_without_password` is set. Requests over HTTP then need a host that no web page can choose.

The status address has 64 places. A new connection takes the place of the one that has waited the longest without a
complete request. Whoever opens connections much faster than Nova can answer can still get in the way, so only let
those reach it who need it.

## Replication

A message has at most 1 MiB, and its size is checked before it arrives. Counts are checked against the bytes that are
there before memory is reserved for them. A copy from the primary can only create new files below its own directory:
absolute paths and `..` are refused, and so is more than was announced or fits on the disk. Every file and message has a
checksum, which finds damage and not forgery. **Only encryption keeps others on the network from changing messages.**

These are meant to be so ([RFC 0026](../rfcs/0026-automatic-failover.md)):

- A user with the right `replicate` can read all data, since a replica needs it. They can also hold up writes that wait for
  replicas, and speak for any voter.
- A replica stores what its primary sends. If somebody else controls the primary, they control the data of its replicas.
- A server only follows an address from its own settings, or one that a user with the right `admin` names in `REPLICA OF`.
  No message from another server can send it, or its password, elsewhere.

## Meant to be so

- The rights of a user are for every metric, or for some with `metrics`, and not for series with certain labels.
- Errors of the disk in answers to reads and writes name the file, but not the directory it is in. The log says that,
  and so do the commands that only users with the right `admin` have.
- Everyone who can read can make Nova work hard. Each query has limits for memory and time, and only some run at once, but
  nobody is stopped from sending many.
- CSV files have names as they are. A program for tables can take one that begins with `=` for a formula.

## What nobody has looked at in this way

- Whether someone can learn something from how long answers take, apart from logins.
- The code of the dependencies, among them the one for encryption, which is partly written in C and assembly. Nova's own
  crates forbid unsafe code, and [cargo-deny](../../deny.toml) checks the dependencies for known advisories, yanked
  versions, licenses, and sources in every run of the checks and once a week.
- A server or voter that lies in ways that the protocol allows, over a long time.
- Files that somebody changed on purpose. Checksums find damage, but whoever can write files can also write checksums.
  [Fuzzing](../../fuzz) reads such files, and looks only for crashes and too much memory.

Whoever changes one of these rules changes this page too.
