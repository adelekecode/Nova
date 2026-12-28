# Nova from your language

Nova speaks the protocol of Redis, so you use the Redis client that your language already has:

| Language | Client | Guide |
| --- | --- | --- |
| Python | [redis-py](https://github.com/redis/redis-py) 8.2.0 | [python](python/README.md) |
| TypeScript and JavaScript | [node-redis](https://github.com/redis/node-redis) 6.4.0 | [typescript](typescript/README.md) |
| Go | [go-redis](https://github.com/redis/go-redis) 9.24.1 | [go](go/README.md) |
| Java | [Jedis](https://github.com/redis/jedis) 8.1.0 | [java](java/README.md) |

These are the versions that we test. [REDIS.md](../docs/REDIS.md) describes every command, and what is different
from Redis.

There are also packages of our own. They write points in batches, keep them while the server is away, and read the answers to
`QUERY`. They aren't published yet.

| Language | Package |
| --- | --- |
| TypeScript and JavaScript | [With words of its own](typescript/package/README.md), so you don't have to know any command of Nova or Redis |
| Python | [A small one](python/package/README.md) on top of redis-py |

Programs in Rust can use [`nova-client`](../crates/client/README.md), which speaks Nova's own protocol. You can also do
without a client:

- **[HTTP](../docs/HTTP.md)** fits a language without a good Redis client, a shell script, and a small device that sends
  something now and then. It needs an address of its own, `http_listen`.
- **[Lines over TCP](../docs/COMMANDS.md#how-a-connection-works)** need nothing but a connection: each command is one
  line, and so is each answer.
- **[Prometheus](../docs/PROMETHEUS.md)** can send what it collects to Nova, without a program of yours.

## Before the first program

[Start a server](../README.md#quick-start). If you start it with Docker, it has a password, which is in the file `.env`.
Give it to your client as you would for Redis, for example `redis.Redis(..., password=...)` in Python. The user is
`default`, which you don't have to name. A server that you start with `cargo run` has none.

If the client can't connect, [this guide](../docs/guides/not-connecting.md) says what each message means.

## What an error looks like

As in Redis, an error is a line of text that starts with a code, and your client makes of it what it makes of errors from
Redis. Each guide shows it at the end of its program.

| You send | Nova answers |
| --- | --- |
| Anything, without the password that the server has | `NOAUTH Authentication required. Send AUTH <password> first` |
| `TS.GET` for a series that doesn't exist | `ERR TSDB: the key does not exist` |
| `SET a 1` | `ERR unknown command 'SET'. Nova only stores time series, and docs/REDIS.md lists its commands` |
| `QUERY cpu 0 1 AVERAGE` | `INVALID_OPERATION expected FIRST <count>, LAST <count>, or MIN, MAX, …` |

Commands of Redis have the codes of Redis, mostly `ERR`. Nova's own commands have [codes of their
own](../docs/COMMANDS.md#formats-and-limits), which stay the same in later versions, unlike the text. Some clients don't show
every code: redis-py leaves out `ERR` and `NOAUTH`.

**`TS.MADD` is different.** If Nova refuses some of its points, it stores the others, and the answer is a list with an error in
the place of each refused one. redis-py, node-redis, and Jedis return this list without raising an error, so look at each
element.

## Replicas

Nova's replication and automatic failover are still being worked on, so don't rely on them yet. When they are in use, a
server refuses writes in three ways:

| Code | Means | Stored? |
| --- | --- | --- |
| `READ_ONLY` (`READONLY` in the Redis protocol) | This server is a replica, or hands over to one | No |
| `REPLACED` | Another server took over from this one | No |
| `NO_MAJORITY` | This primary can't reach a majority of the voters, so it can't be sure that it still is the primary | **Maybe** |

Each client takes one address, so give it one that always leads to the primary, such as a load balancer that asks the
servers' [`/ready?role=primary`](../docs/OPERATIONS.md#monitoring). Another one is usually the primary within 7 seconds.

- Our packages and `nova-client` keep the points of a write after these answers, and write them again on a new
  connection. After `NO_MAJORITY`, their error says that the points may have been stored. `nova-client` repeats such
  a write only with `repeat_writes(true)`.
- Of the Redis clients, go-redis repeats a command after `READONLY` and closes that connection. redis-py, node-redis, and
  Jedis report the error, and keep the connection, unless they use Redis Sentinel, which Nova doesn't have.

A write that is sent again can replace a newer value that another program wrote for the same series and time in
between. That can't happen if every series has one source, as with most measurements.

## How this is tested

[`checks.txt`](checks.txt) lists what has to work. Each language has one program that checks all of it, with
versions 2 and 3 of the protocol, against a real server that is restarted on the way. The program in each guide
is run too, and has to print exactly what the guide says. This happens in CI for every change to the clients, the
protocol, or the server.

Run it yourself from the root of the repository:

```bash
cargo build -p nova-server
python3 clients/check.py python python/package typescript/package
```

Before that, fetch what the language needs:

| Language | Needs | Fetches the client |
| --- | --- | --- |
| `python`, `python/package` | Python 3.11 | `pip install -r clients/python/requirements.txt` |
| `typescript` | Node.js 22.18 | `npm ci --prefix clients/typescript` |
| `typescript/package` | Node.js 22.18 | `npm ci --prefix clients/typescript/package` |
| `go` | Go 1.26 | nothing to do |
| `java` | Java 17 and Maven | `mvn -f clients/java dependency:build-classpath` |

To add a check, add its name to `checks.txt` and the check to all four programs. A program that lacks one fails. Our own
packages have their own lists, for [Python](python/package/checks.txt) and [Node.js](typescript/package/checks.txt), and tests that
need no server in `python/package/tests` and `typescript/package/tests`.
