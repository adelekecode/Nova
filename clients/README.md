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

Programs in Rust can use [`nova-client`](../crates/client/README.md), which speaks Nova's own protocol.

## How this is tested

[`checks.txt`](checks.txt) lists what has to work. Each language has one program that checks all of it, with
versions 2 and 3 of the protocol, against a real server that is restarted on the way. The program in each guide
is run too, and has to print exactly what the guide says. This happens in CI for every change to the clients, the
protocol, or the server.

Run it yourself from the root of the repository:

```bash
cargo build -p nova-server
python3 clients/check.py python
```

Before that, fetch what the language needs:

| Language | Needs | Fetches the client |
| --- | --- | --- |
| `python` | Python 3.10 | `pip install -r clients/python/requirements.txt` |
| `typescript` | Node.js 22.18 | `npm ci --prefix clients/typescript` |
| `go` | Go 1.26 | nothing to do |
| `java` | Java 17 and Maven | `mvn -f clients/java dependency:build-classpath` |

To add a check, add its name to `checks.txt` and the check to all four programs. A program that lacks one fails.
