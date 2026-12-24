# What stays the same

What you can rely on when Nova is updated: programs that you wrote, databases that you have, and what the numbers of
versions mean. Nova has not had a release yet. All of this holds from the first one on.

| | Before version 1.0 | From version 1.0 on |
| --- | --- | --- |
| **Your programs** | What worked in the version before still works. So one update at a time breaks nothing | It works for at least two years after there is something new for it, and for the whole of 1.x |
| **Your databases** | Every version opens the files of every release before it, without an end date | The same |
| **Going back after an update** | Restore the backup from before the update. What was written since is lost | Nothing is lost, if you go back by one version |

The [guide to upgrades](guides/upgrades.md) has the steps for databases, for going back, and for servers with replicas.

## What the numbers mean

**From 1.0 on,** a version such as 1.4.2 has three numbers:

- **The first** goes up when something is removed or changed that programs could rely on. Your program can need a change.
- **The second** goes up when something is added. Your program works as before.
- **The third** goes up when only mistakes were repaired.

**Before 1.0,** the second number goes up when something is removed or changed, and the third for everything else. So
0.3.1 can have more than 0.3.0, but 0.4.0 is the first that can lack something.

Nova's protocol has a number of its own, which is 1. It only changes if something in it has to, and not with every
version of Nova. `HELLO` [tells both](COMMANDS.md#asking-what-a-server-can-do).

## What it covers

- Commands, their answers, and the codes of errors, in Nova's own protocol and for Redis clients
- The paths of [HTTP](HTTP.md) that start with `/v1/`, and the fields of their answers
- Settings, options, and exit codes of `nova-server` and `nova-cli`, and what `nova-cli` prints with `--raw`, `--json`,
  and `--csv`
- Names of the metrics in `/metrics`, and the fields of `/status`
- What programs call in `nova-client` and in the packages for Python and Node.js

New fields, metrics, and settings may appear at any time, so programs should ignore what they don't know.

Not covered, because it is for people or for Nova itself:

- The text of errors. Only the code before it is covered
- What the log says, and how `nova-cli` shows something on a terminal
- What servers send each other. [Upgrade the replicas first](COMMANDS.md#replication), as the [guide to
  upgrades](guides/upgrades.md#3-upgrade-servers-with-replicas) explains
- The files in the data directory. Nova reads old ones, but other programs shouldn't
- `nova-bench`, and everything that the documentation says is still being worked on

What Nova takes from others follows them: the commands of [Redis](REDIS.md) for time series, [data from
Prometheus](PROMETHEUS.md), and [PromQL](PROMQL.md).

## What may change within a version of the protocol

| May be added at any time | Needs a new version of the protocol |
| --- | --- |
| Commands | Removing a command, or a word of one |
| Answers where an error was before, such as for new functions and optional words | Another meaning of a request that worked |
| Codes of errors | Another code for the same mistake |
| Names in `HELLO`, `INFO`, `EXPLAIN`, `MEMORY`, `REPLICA`, and `BACKUP STATUS` | Removing or renaming one |
| Words at the end of `BACKUP` | Another form or order of an answer to the same request |
| Fields in JSON objects | Removing or renaming one, or another type |
| Series in more places, such as the values of rollups | |
| Higher limits | Lower limits that are on by default |
| Faster or slower answers | |

**A repaired mistake isn't a new version** if the documentation said something else before. The changelog names it. If
programs could rely on the mistake, it is treated as a change.

A [file with requests and their exact answers](../crates/server/tests/protocol/version-1.txt) is checked for every change
to Nova. Lines can be added to it, but not changed. It also has the errors that stay errors, such as for a number that
isn't one. Any other error may become an answer.

## What your program has to do

Nova's own packages follow these four rules. Follow them too if you write a client yourself:

1. **Ignore names and fields that you don't know.** A later version can have more.
2. **Treat a code that you don't know as an error that can't be repeated,** unless the request only reads.
3. **Never read the text after a code.** It is for people, and changes.
4. **Ask for a feature with [`HELLO`](COMMANDS.md#asking-what-a-server-can-do)** instead of comparing versions of Nova. Ask
   again after each new connection, since it can lead to another server.

Update the server first and your programs afterwards, if you can. The other order works too, but a server that is older
than a program may lack something. Nova's packages then say what it is, such as "this needs a server with rollups; this
one has version 0.2.0".

## When something goes away

Nothing disappears without a notice. When there is something new in place of a command, a setting, or anything else on
the [list above](#what-it-covers):

1. The changelog says so under **Deprecated**: what goes away, what to use instead, and which version can be the first
   without it. The documentation says the same where it describes it.
2. **The old one goes on working:**
   - Before 1.0, in the version that brings the new one, with all of its repairs. If 0.4.0 replaces something, it still
     works in every 0.4 version, and 0.5.0 is the first that can lack it.
   - From 1.0 on, for at least two years after that release, and in any case until 2.0.
3. **Nova's log warns while somebody uses it.** For an old version of the protocol, it does so at most once per hour, with
   the address of the client. For a setting, it does so at every start. So a search in the log before an update shows
   whether you are affected.
4. The changelog of the version that removes it says so under **Removed**, with **Breaking**, and what to do.

An old version of the protocol works like this: the server speaks both, and `HELLO <version>` chooses. A connection that
doesn't ask speaks version 1 for as long as there is one. A program that is too old gets the error `PROTOCOL_VERSION`,
and not a wrong answer.

## Where this comes from

[RFC 0022](rfcs/0022-protocol-versions.md) has the design for programs, and [RFC 0023](rfcs/0023-upgrades.md) that for
files. [How releases are made](policies/releases.md) says who has to do what, so that these promises are kept.
