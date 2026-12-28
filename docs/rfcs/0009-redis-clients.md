# RFC 0009: Redis clients

- Status: implemented in `crates/protocol`, `crates/storage`, `crates/engine`, and `crates/server`
- Roadmap: Milestone 9

## Problem

Nova's own protocol is easy to read, but no program speaks it. Everyone who wants to try Nova first has to write a
client. Almost every language has a good client for Redis, and many of them have helpers for the `TS.*` commands of its
time-series module.

## Goals

- The usual Redis clients connect to Nova without changes, and can send all of its commands.
- The most used commands of Redis for time series work as their users expect.
- A difference from Redis is an error or is documented. It never shows as a wrong answer.
- Clients that send many commands at once are fast.

## Non-goals

- Being a Redis server. There is no `GET` or `SET`, and nothing is copied between Redis and Nova.
- All of `TS.*`. Deleting (N-19), rollups (N-22), and passwords (N-18) are issues of their own.
- Replacing Nova's own protocol, which stays the main one and has every feature.

[REDIS.md](../REDIS.md) is the reference for users, with every command, option, and difference.

## Connections

**One port for both protocols.** Every request of a Redis client starts with `*`, and no command of Nova does, so the
first byte of a connection decides. A setting for a second port would be one more thing to get wrong.

**Versions 2 and 3.** A connection starts with version 2, and `HELLO 3` changes it, also between commands that arrive
together. The libraries for Python and Node ask for version 3 by default, and don't connect if that fails.

**Requests that are sent ahead.** A connection can send more requests without waiting for answers, in both protocols:

- Writes that arrive together wait for the disk together. Series that are created together do too.
- Any other command waits until the writes before it are visible. Answers have the order of the requests.
- Up to 16 MiB of answers wait in memory for a client that doesn't read them yet. Most libraries send a whole pipeline
  before they read, and would otherwise wait for a server that waits for them.
- All clients together can use 128 MiB for this. If that is used up, a connection waits until its client reads, until
  others make room, or until it is its turn to go on without room, which one connection has at a time. So clients that
  read late can't all wait for each other.

**Idle connections stay open.** Programs keep connections ready for later, and don't expect them to end. The idle
timeout now only says which connection can be closed when all places are taken and another client wants to connect.

A request that is cut off by the end of the connection isn't carried out, since a part of it may be missing.

## Keys, labels, and limits

**A key is a Nova series**, such as `cpu` or `cpu{host="a"}`. A point that is written with one protocol can be read
with the other. Keys with other characters are refused. The limits of a series, and of the labels of a description, are
those of [RFC 0016](0016-longer-names-and-labels.md): 12,288 bytes and 256 labels, with any text in names and values.

In Nova, labels are part of what a series is. In Redis, they are said once, when a key is created, and the key alone
names the series. So `TS.CREATE` and `TS.ADD` store a **description** for the key: its labels, and its limit for data
expiry.

- `FILTER` finds a series by the labels in its key and by those of its description. The names can't overlap.
- The limit of a description comes before all rules of `RETENTION`. `RETENTION 0` means forever.
- A description stays when all points have expired, as a key does in Redis.
- `QUERY` and `RETENTION SET` only see the labels in the key. Otherwise, the same selector could find more series after
  a client of Redis had connected.

Descriptions count towards a limit of their own, which is as high as the one for series, and use at most an eighth of
the memory limit.

### The file `DESCRIPTIONS`

It is in the data directory once there is a description. After a header with `NVDS` and a version come records: the
length of the body, its CRC32, and the body with one or more descriptions. Records are only added, and each is durable
before the next one is written. Descriptions that are stored together are one record, so a crash can only leave the
last one incomplete, and it was never confirmed. The next start removes it. Each record is added to the
[second copy](0001-segment-storage.md#second-copies) `DESCRIPTIONS.2` once it is durable in the first.

**Any other damage to both copies keeps the server from starting.** A missing limit could delete points that a client wants to keep, as
with `RULES` in [RFC 0008](0008-data-expiry.md#a-lost-file), and the server doesn't start either if the file is lost.
Descriptions are in memory as a whole, and can't be changed or removed yet, so the file never has to be rewritten.

## Differences that were chosen

| Choice | Why |
| --- | --- |
| The same time again replaces the value, and other policies are refused | It is what all of Nova does, and makes it safe to repeat a write |
| `TS.MADD` creates series | `TS.ADD` does, and the error in Redis only helps against typing mistakes |
| `TS.MADD` is stored in parts if it is too large for one batch | The limit of a batch is an internal one, and the answers say what became of each point |
| `RETENTION` counts back from the present time | It is one rule for all of Nova. Otherwise, one point in the far future would delete a series |
| `MULTI` is refused | Its promise is that all commands take effect or none. A batch can keep it for 16 KiB, but pipelines are larger |
| Options without a meaning in Nova are accepted if they can't change an answer, and refused otherwise | A wrong answer is worse than an error |

**The commands after a refused `MULTI` are carried out**, since a client sends them in one piece and the server can't
tell that they belong to it without remembering a state that Redis doesn't have. `EXEC` says so too.

## Alternatives

- **Every key has its own internal series and Nova's labels can't be used.** Simple, but there would be two
  databases in one.
- **Labels of `TS.CREATE` become labels of the Nova series.** Then `TS.ADD` would have to look up which series a key
  means, and a second key with the same labels would be the same series.
- **A library for the protocol.** Those that are maintained are for clients, or bring a server of their own. What is
  needed is 250 lines, and is fuzzed.
- **Storing descriptions in the log.** They would have to be copied with every checkpoint, forever.

## Failure modes

| What happens | Result |
| --- | --- |
| A description can't be stored | The command fails, and the series isn't created or written |
| The server crashes between description and point | The series exists without points. Nothing was confirmed. Sending it again works |
| Two clients create the same series | One of them does. `TS.ADD` of the other writes its point |
| A request is malformed | An error, and the connection ends, because nothing after it can be trusted |
| A client sends without ever reading | Its requests wait at 16 MiB of answers, and it is disconnected after the idle timeout |

## Compatibility

Programs that use Nova's own protocol don't notice a difference, except that requests can be 256 KiB instead of 8, and
idle connections stay open. With the first description, the manifest gets [version
2](0001-segment-storage.md#manifest), so earlier builds refuse to open the database. They would ignore `DESCRIPTIONS`, and
points that a rule covers could expire although the series has a longer limit.

## Security

Redis clients have the same users and rights as others, see [RFC 0010](0010-passwords-and-encryption.md). Without a
password, whoever reaches the port can read and write everything. Lengths are checked before memory is used for them,
and a request has at most 65,536 arguments. Requests that could hold up others run under the limits for queries.

## Observability

`TS.*` commands are counted as `write`, `batch`, `range`, `query`, and `create` in the metrics. `connection` counts what
clients ask about the connection itself.

## Testing

- Every byte of answers, for both versions, in `crates/server/tests/redis.rs`.
- `redis-cli`, redis-py, and node-redis against a real server, with 297 checks in all.
- The same list of 22 checks in Python, TypeScript, Go, and Java, in CI.
- Property tests for requests, and a fuzz target `resp`.

## Measurements

Release build on an Apple M4 with other programs running, with redis-py and the default durability. Python itself takes
much of the time with long pipelines.

| What | Result |
| --- | ---: |
| `TS.ADD` in pipelines of 100 | 4,500 points per second |
| `TS.ADD` in pipelines of 10,000 | 21,800 points per second |
| `TS.MADD` with 1,000 points | 91,900 points per second |
| New series with labels, in one pipeline | 10,900 series per second |
| `TS.RANGE` with 100,000 points in 100 buckets | 1.4 ms |
| `TS.MGET` of 2,000 series | 6.6 ms |

## Open questions

- Labels and limits of a series can't be changed. `TS.ALTER` would allow it, and needs a file that can be rewritten.
- Should `QUERY` be able to use labels of descriptions, with a form of its own?
- `TS.REVRANGE`, `TS.QUERYINDEX`, and `TS.DEL` are the next commands that users will miss. `TS.INFO` was among them, and
  is built.
