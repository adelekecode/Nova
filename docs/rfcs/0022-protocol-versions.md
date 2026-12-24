# RFC 0022: Protocol versions

- Status: accepted on 24 December 2026, with the owner's [answers](#questions-for-the-owner) at the end. Built: see
  [What was built](#what-was-built)
- Roadmap: Milestones 9 and 13 (issue N-37)

## Problem

A client can't ask a server what it supports. `INFO` gives the version of Nova, so a client would have to know which
version brought which command, and then be wrong about builds without some parts. It can try a command and look for
`UNKNOWN_COMMAND`, but not every command is safe to try.

There is also no promise about what stays the same. Somebody who writes a client today can't know what an update may
break.

## Goals

- One command tells what a server speaks and what it can do, in Nova's own protocol and for Redis clients.
- A client that doesn't ask always gets what it got before, for as long as that is supported.
- It is written down what may change within one version of the protocol, and a test notices most mistakes against it.
- CI runs the clients of the last release against the new server.

## Non-goals

- A binary protocol. Reading a write takes 82 ns and storing it about 5 ms, so the text isn't what limits Nova.
- Versions for single commands.
- Turning features on and off for a connection.

## Asking

`HELLO` is already the command for this in the protocol of Redis. Nova's own protocol gets the same word:

| Request | Answer |
| --- | --- |
| `HELLO` | What the server is, without changing anything |
| `HELLO <version>` | The same, and the connection speaks this version from then on |
| `HELLO <version>` that the server doesn't speak | `ERR PROTOCOL_VERSION this server speaks versions 1 to 1` |

```text
HELLO 1
HELLO server=nova version=0.2.0 protocol=1 protocols=1-1 features=batch,delete,describe,lists,query,retention
```

- **The form is that of `INFO`:** names and values, separated by spaces. More names can be added at the end.
- **`protocol` is what the connection speaks now,** and `protocols` is what the server could speak.
- **It needs a login** if there is a password, as in Redis. `AUTH` therefore never changes, in any version. A client
  first sends `AUTH` and then `HELLO`, both without waiting.
- **A connection that never sends `HELLO` speaks version 1.** It never gets a newer one by itself. So a client that was
  written before version 2 keeps working as long as the server supports version 1. After that, its first command is
  refused with `PROTOCOL_VERSION`, which says what is wrong. The alternative would be answers that it misunderstands.

**Redis clients** choose between versions 2 and 3 of their protocol with the number after `HELLO`, so it can't mean
anything else there. The answer to them has two more entries, `nova_protocol` and `nova_features`. They can send all of
Nova's commands too. Those have the meaning of version 1, and the answers of Nova's commands have the same text in both
protocols.

**HTTP** has its version in the path, `/v1/`. [RFC 0015](0015-http.md) promises already that its meaning doesn't change.
A new version is a new path, and both can exist at once.

## Features

A feature is a name for something that a server can do and that earlier ones couldn't. For the beginning:

| Feature | What it stands for |
| --- | --- |
| `batch` | `BATCH` |
| `query` | `QUERY` and `EXPLAIN QUERY`, with labels |
| `retention` | `RETENTION` and its two changes |
| `lists` | `LIST`, `TOP`, and `MEMORY` |
| `delete` | `DELETE` |
| `describe` | `TS.CREATE` and labels that aren't part of the name |

Later work adds names, such as `rollups`, `backup`, `replication`, and `http`.

- **A name never changes its meaning and is never used again.** If a feature changes in a way that old clients would
  notice, it gets a new name, or the protocol a new version.
- **A feature says what the server can do, not what this user may do.** A missing right is still `NOPERM`.
- **Not every new word gets a feature.** A new error code or a field of `INFO` doesn't. The rule: if a client would want
  to know before it sends something, it is a feature.
- Features that were left out of a build, such as `http`, are missing from the list.

In the code, the list is one table next to the commands. A test goes through all commands and fails if one belongs
neither to a feature nor to the basic ones (`PING`, `WRITE`, `RANGE`, `INFO`, `AUTH`, `HELLO`). So nobody can add a
command without deciding this.

## What may change within a version

This is the part that people rely on. [What stays the same](../COMPATIBILITY.md) is the policy, which can get more than
this.

| May be added at any time | Needs a new version |
| --- | --- |
| Commands | Removing a command, or a word of one |
| Answers where an error was before, such as for optional words | Another meaning of a request that worked |
| Error codes | Another code for the same mistake |
| Names in `HELLO`, `INFO`, `EXPLAIN`, and `MEMORY` | Removing or renaming one |
| Fields in JSON objects | Removing or renaming one, or another type |
| Series in more places, such as values of rollups | Another form or order of an answer to the same request |
| Higher limits | Lower limits that are on by default |
| Faster or slower answers | |

So clients have to follow four rules, and the packages of Nova do:

1. Ignore names and fields that they don't know.
2. Treat an unknown code as an error that can't be repeated, unless the request only reads.
3. Never read the text after a code. It is for people, and changes.
4. Ask for a feature with `HELLO` instead of comparing versions of Nova.

**A repaired mistake isn't a new version,** if the documentation said something else before. The changelog names it. If
programs could rely on the mistake, it is treated as a change.

## When there is a version 2

Nobody plans one. It is only worth it if something in version 1 is in the way, not to clean up. Then:

- The server speaks both, and translates at the edge: one place turns answers of today's form into those of version 1.
  The rest of the server only knows the newest.
- Version 1 stays for [as long as the policy says](#questions-for-the-owner), and the log warns once per hour while
  somebody uses it, with the address of the client.

## Clients

| Client | Change |
| --- | --- |
| `nova-client` | Sends `HELLO` with each new connection. If a server doesn't know a command, it says "this needs a server with rollups; this one has version 0.2.0" instead of passing on `UNKNOWN_COMMAND` |
| The packages for Python and Node.js | Say the same, but only ask with `HELLO` once a server doesn't know a command |
| `nova-cli` | The same as the packages. `DOCTOR` shows both versions, and says if one of them is too old for the other |
| All of them, with a server without `HELLO` | It answers `UNKNOWN_COMMAND`. The client then assumes version 1, and sends commands as before |

That last row only matters if the first release comes without `HELLO`. **So it should be in the first release.** It is
small, and otherwise every client has to handle servers that can't be asked.

## Testing

- `HELLO` in both protocols: before the login, with each version, with a wrong one, and in the middle of requests that
  were sent ahead.
- The list of features against the list of commands.
- **Answers that must not change:** a file holds about 60 requests and their exact answers in version 1, for a small
  fixed database. It can get longer, but a line in it can't change. Of the errors, only those are in it that stay errors
  in every version, or nothing could be added in their place. CI compares it with the last commit on `main`, and fails
  if a line is gone or different.
- **Clients of the last release:** CI takes the directory `clients` and the program `nova-cli` from the last tag, and
  runs `clients/check.py` with today's server. The packages are installed as published. Until there is a release, the
  job says so and does nothing.
- The other direction runs once per week: today's clients with the last server. A missing feature has to lead to a clear
  message.
- The fuzz targets for both protocols cover `HELLO` already or get it.

## Failure modes

| What happens | Result |
| --- | --- |
| A client asks for a version that is too new | `PROTOCOL_VERSION`, with those that work. The connection stays open and keeps its version |
| A client is too old | The same, as the answer to its first command |
| A proxy sends connections to servers with different versions | Each connection has its own `HELLO`, so the clients see the differences. Documented: ask again after each new connection |

## Compatibility

Nothing changes for clients that don't use it. Redis clients ignore the two additional entries, which are tested with
the four client libraries in CI.

## What was built

All of the above, with these differences:

- **More features than in the table:** `rollups`, `backup`, `replication`, and `http` exist now, and `timeseries` stands
  for the commands of Redis, such as `TS.ADD`, which belonged to nothing. A witness of automatic failover only names
  `replication`. `http` and `replication` say what the server can do, also if its settings turn it off.
- **Queries by the name of a rollup** have a feature of their own, `rollup-names`, because an older server finds no series
  for them and says nothing.
- **What was built at the same time** has names too: `previews` for `EXPLAIN` in front of what removes points, `audit` for
  the record of administrative commands, and `rules` for the rollups that clients of Redis make with `TS.CREATERULE`.
- **Who asks when:** `nova-client` sends `HELLO` when it connects. `nova-cli` and the packages for Python and Node.js ask
  when a server doesn't know a command, since their connections belong to a Redis library or to a person. What they say is
  the same.
- **Nothing is refused beforehand.** The clients send a command even if the server doesn't name the feature, and only
  explain the refusal. So a witness still answers that it is one.
- **The file** has 109 requests. Of an error, only the code is fixed, and of `INFO` and the like, only which names there are.
- **The jobs for the last release** use the programs for Python and Node.js, our packages, and `nova-cli`. Those for Go and
  Java contain nothing of ours that differs from release to release. The jobs do nothing until there is a release.
- **Translating answers and the warning in the log** are left for the time when there is a version 2.

## Alternatives

- **Only the version of Nova.** It is in `INFO` already. But clients would need a table of versions, and a build without
  HTTP has the same version as one with it.
- **`PROTOCOL` or `CAPABILITIES` as the command.** Clearer, but then there would be two commands for one thing,
  depending on the protocol.
- **The server announces itself when a connection opens,** as MySQL and SMTP do. Redis clients would take this for the
  answer to their first command.
- **Trying commands.** It can't be done for `DELETE`.

## Questions for the owner

The owner answered both on 24 December 2026, with yes to each recommendation.

**1. How long should an old program keep working after Nova changes its language?**

Say someone wrote a program for a weather station in 2027. In 2029, Nova changes how a command is answered.

- **Before version 1.0, I recommend:** the language of the version before still works. So after one update everything
  works, and there is time until the next.
- **From version 1.0 on, I recommend:** at least two years after the new one came out, and never less than the whole of
  "1.x". The weather station works until 2031 at least, and its owner sees a warning in the log before.

Longer promises are nice for users, but each old language has to be kept and tested.

**Answer:** the version before until 1.0. From then on at least two years, and the whole of 1.x.

**2. Should `HELLO` be in the first release?**

I recommend yes. It's small. Without it, programs could never be sure whether an old server is just old or something is
wrong.

**Answer:** yes.
