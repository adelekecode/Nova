# RFC 0010: Passwords and encryption

- Status: implemented. Part 2 was accepted on 14 December 2026. The [decisions](#decisions) were made by the owner
- Roadmap: Milestone 10 (issue N-18)

## Problem

Everyone who can connect to Nova can read, change, and expire everything. That is fine on one's own machine, but Nova
is meant to be used over a network. In a container it even has to listen on all addresses.

## Goals

The work has two parts, each with a pull request of its own.

**Part 1, for the first release:**

- Nova doesn't listen on an address that other machines can reach unless it has a password, or a setting says clearly
  that it shouldn't have one.
- With a password, a connection can do nothing before it has given it.
- Guessing is slow. It doesn't stop clients that are connected, or that connect from other addresses.
- Passwords don't end up in logs, errors, metrics, the command history, or the list of processes.

**Part 2:**

- Users with the right to read, to write, or to administer.
- Encrypted connections. Certificates and users can be replaced without a restart.
- The status address can ask for a password too.

## Non-goals

- Rights for some series only, such as those with a certain label. A user can be limited to some metrics since
  December 2026, which [OPERATIONS.md](../OPERATIONS.md#users) describes.
- Logging in with client certificates, or through another system such as LDAP.
- Encrypting files on disk.
- Protection from someone who can read the server's memory or its configuration.

## Part 1: One password

### Settings

| Setting | Environment | Meaning |
| --- | --- | --- |
| `password_file` | `NOVA_PASSWORD_FILE` | A file that holds the password, and nothing else but a line break at its end |
| none | `NOVA_PASSWORD` | The password itself, for platforms that only offer variables |
| `allow_without_password` | `NOVA_ALLOW_WITHOUT_PASSWORD` | Listen on any address without a password. `false` by default |

`--password-file` and `--allow-without-password` exist too, but **no option takes the password itself**, because other
users of the machine can see the command line. The configuration file can't hold it either, because such files end
up in Git. Giving both a file and the variable is an error.

A password has 16 to 128 bytes of UTF-8 without spaces or control characters. This command prints a good one, made
of 256 random bits:

```bash
nova-server password
```

The server reads the password once, when it starts. With part 1 only, changing it needed a restart. Now it
changes [without one](#changes-without-a-restart).

### Where Nova listens

Before it opens the database, the server looks up the addresses that `listen` stands for. If any of them isn't a
loopback address (`127.0.0.0/8` or `::1`), there is no password, and `allow_without_password` isn't set, it stops:

```text
Nova would accept connections from other machines at 0.0.0.0:7422, but has no password.
Do one of these:
  - Set a password with NOVA_PASSWORD_FILE or NOVA_PASSWORD. `nova-server password` makes one.
  - Listen on 127.0.0.1 only.
  - Set NOVA_ALLOW_WITHOUT_PASSWORD=true if everyone who can connect may read and change all data.
```

It then listens on exactly the address that it checked, so a name can't resolve to something else in between. With the
last option, it logs a warning at every start.

If a password is set, it is needed on every address, also on 127.0.0.1. Otherwise, a proxy or a container that forwards
connections would let everyone in.

`status_listen` only gets a warning in part 1, since it can't ask for a password yet. It shows no points and no names
of series.

### Logging in

| Protocol | Request | Success |
| --- | --- | --- |
| Nova's text | `AUTH <password>` or `AUTH <user> <password>` | `OK` |
| RESP | `AUTH [<user>] <password>` | `+OK` |
| RESP | `HELLO [2\|3] AUTH <user> <password>` | The usual answer to `HELLO` |

Without a user name, the user is `default`, as in Redis. Part 1 has no other.

Before that, a connection can only use `AUTH`, `HELLO`, `RESET`, and `QUIT`. Everything else, `PING` included, is refused
with `NOAUTH`, before its arguments are looked at.

| Code | Reason |
| --- | --- |
| `NOAUTH` | The command needs a login. Also for `HELLO` without `AUTH`, as in Redis |
| `WRONGPASS` | The user or the password is wrong. The answer doesn't say which |
| `NO_PASSWORD_SET` | The server has no password. A client that expects one should know that it isn't protected. `ERR` in RESP, as in Redis |
| `TOO_MANY_ATTEMPTS` | See [below](#wrong-passwords). The connection is closed |

In the text protocol these follow `ERR`, as all codes do. In RESP, `NOAUTH` and `WRONGPASS` are the first word, which is
what Redis clients look for.

Details that matter:

- **Requests that were sent ahead** take effect in order. Whether a request is allowed is decided when its turn to be
  read comes, with the login at that moment. After an `AUTH` or `HELLO`, nothing more is read until it is answered.
  So `AUTH` and a thousand writes can be sent at once, and none of them is carried out if the password is wrong.
- **A failed attempt changes nothing.** A connection that was logged in stays so, and `HELLO 3 AUTH` with a wrong
  password doesn't switch to version 3.
- `RESET` ends the login.

### How the password is kept

When it starts, the server creates a random key of 32 bytes. In memory, it keeps only `SHA-256(key, password)`. For each
attempt, it calculates the same and compares. The comparison can't leak anything through its duration, because nobody
else knows the key.

It is deliberately a fast hash. Slow ones such as Argon2 protect passwords that people choose, in a file that was
stolen. Here, the file holds the password itself, since Docker and Kubernetes provide it that way and clients need
it in that form too. A slow hash would protect nothing, and would let anyone who can connect keep the processor and
memory busy. Redis makes the same choice for the same reason. What protects against guessing is the length of the
password and the limit on attempts.

Checking takes less than a microsecond and happens on the task of the connection. It never uses the queue for writes or
a slot for queries.

**Dependencies:** `sha2` (0.11) for the hash and `getrandom` (0.4, already in `Cargo.lock`) for random bytes. Both are pure
Rust under MIT or Apache-2.0, and support the version of Rust that Nova uses.

### Wrong passwords

Each address has a budget of 10 wrong attempts, and gets one back every second. For IPv6, the first 64 bits count as
the address, because one machine usually has all of the rest.

| Attempt | What happens |
| --- | --- |
| Right password, budget left | Answered at once |
| Wrong password, budget left | Costs one. The answer comes after one second. The third on a connection closes it |
| Any, no budget left | Waits for its turn, without being checked. One is checked each second |
| Any, and 10 attempts of this address are waiting | `TOO_MANY_ATTEMPTS`, and the connection is closed |

An attempt costs the same if the client hangs up before the answer. So one address can try about 86,000 passwords per
day. Even with a million addresses, finding 128 random bits would take far longer than the age of the universe.

**What an attacker can't do:** lock anyone out who comes from another address, or disturb connections that are logged
in. There is no block that lasts, and no limit per user name, because either could be used against the real clients.

**What remains:** clients that share the attacker's address have to wait for their logins too, or are refused while the
attack lasts. Docker Desktop and most proxies make all clients look like one address.

**A client with an old password** is more common than an attack. It tries the same one again and again, and would
use up the budget for everything else on its machine. So Nova remembers the last 8 wrong passwords of each address,
as hashes with the random key. Trying one of them again costs nothing and waits for no budget, because nobody learns
anything from it. The answer still takes a second.

Nova keeps budgets for 10,000 addresses, and forgets one when its budget is full again. If there are more, new ones share
one budget.

### Before the login

An attacker doesn't need to guess. Opening connections and doing nothing can be enough. Until a connection is logged
in:

- It has 10 seconds in total, however many requests it sends. Waiting for the budget doesn't count.
- A request can have 1 KiB. A longer one is answered with `NOAUTH`, and the connection is closed.
- It is closed if the client doesn't read its answers and they reach 256 KiB.
- There are at most 128 such connections, and at most half of `max_connections`. If another one arrives, the
  address with the most of them loses its oldest. So one address can't push out others, and half of the places are
  always free for clients that are logged in.

None of this applies if the server has no password.

### `nova-cli`

In this order, it takes the password from:

1. `--password-file` or `NOVA_PASSWORD_FILE`.
2. `NOVA_PASSWORD`. It has the same names as for the server, so `nova-cli` inside the container needs no settings.
3. A question, if the server answers `NOAUTH` and a person is at the terminal. What is typed isn't shown. `rustyline`, which
   `nova-cli` already uses, can hide it, so this needs no dependency.

Without a password and a terminal, it ends with a message that names the first two.

- There is **no option that takes the password itself**. `nova-cli AUTH …` as a single command is refused with an
  explanation, since the shell has it in its history by then, and the login would end with the command.
- In a session, `AUTH` without arguments asks for the password. Lines that start with `AUTH` or `HELLO` are never saved in
  the history.
- It logs in again on each new connection. It never sends a refused password a second time by itself.
- After `NOAUTH`, it can send any command again, also a write, because nothing was carried out.
- `DOCTOR` says whether a password is needed, missing, or wrong. Missing counts as healthy, because the server does
  answer, so the health check of the container works however the password is set. Wrong doesn't.

`nova-bench` reads the same two variables for servers that it didn't start.

### Docker

The image listens on all addresses, so it doesn't start anymore without a password or `NOVA_ALLOW_WITHOUT_PASSWORD`. The
message above says what to do. The image for PostgreSQL works the same way.

`compose.yaml` takes the password from a file `.env`, which Compose reads by itself. `.gitignore` has to list
that file. The Docker build already leaves it out:

```bash
echo "NOVA_PASSWORD=$(openssl rand -hex 32)" > .env
docker compose up --detach --wait
docker compose exec nova nova-cli
```

Without that file, Compose stops and says which variable is missing (`${NOVA_PASSWORD:?…}`). It still opens the port
on 127.0.0.1 only, because `compose.yaml` sets up no certificate, so the password isn't encrypted on its way.

For servers, the documentation shows secrets as files. Two things about them have to be tested and explained:

- With Compose on Linux, a secret from a file keeps the owner and permissions that it has on the host. The image runs as
  user 65532, so it may not be able to read it. If reading fails, the error names the file and this user.
- Secrets are often readable for every user in a container. So Nova doesn't check the file's permissions, and the
  documentation recommends `chmod 600` elsewhere.

## Part 2: Users, encryption, and the status address

### Users

The setting `users_file` names a TOML file that the operator maintains:

```toml
[users.sensors]
rights = ["write"]
password_sha256 = ["<64 hex digits>", "<64 hex digits>"]

[users.grafana]
rights = ["read"]
password_sha256 = ["<64 hex digits>"]
```

`nova-server password --user grafana --rights read` prints a new password and the entry to add for it.

- **Only hashes are stored here.** A fast one is enough because `nova-server` made the passwords, and 256 random bits can't
  be guessed even with the hash. Anyone who puts in the hash of a password of their own loses that, and the
  documentation says so.
- **Two hashes** are allowed for each user, so that clients can change to a new password one after the other.
- Names have 1 to 64 letters, digits, `_`, `-`, or `.`. There can be 1,000 users.
- The password from part 1 belongs to the user `default`, who has all rights. If the file has a user of that name too,
  the server doesn't start. With only a `users_file`, there is no `default`, and `AUTH <password>` always fails.

There are no commands for managing users. A file needs no new format in the database, can be created by the tools that
set up the server, and can't be changed through a stolen login.

### Rights

| Right | Commands |
| --- | --- |
| Any | `PING`, `AUTH`, `HELLO`, `CLIENT SETINFO`, `SELECT 0`, `RESET`, `QUIT` |
| `read` | `RANGE`, `QUERY`, `EXPLAIN`, `INFO`, `RETENTION` without arguments, `LIST`, `TOP`, `MEMORY`, `TS.GET`, `TS.MGET`, `TS.RANGE`, `TS.MRANGE` |
| `write` | `WRITE`, `BATCH`, `TS.ADD`, `TS.MADD`, `TS.CREATE` |
| `admin` | `RETENTION SET`, `RETENTION REMOVE`, `DELETE` |

Each right stands alone. A sensor with only `write` can't read what others measure, and `admin` alone can't read points.
Anything else is refused with `NOPERM`, which names the missing right.

- **`RETENTION SET` needs `admin`** because a short limit deletes everything.
- **`DELETE` needs `admin`** too ([N-19]). Someone with `write` can already replace every value, but only for series and
  times that they know or guess, and one point at a time. `DELETE` removes everything with one command.
- `TS.CREATE` and `TS.ADD` can set how long a new key is kept. `write` is enough for that if the key has no points yet.
  Changing the limit of one that has some needs `admin`.

One function returns the right for each command, with a `match` that has no default case. A new command doesn't compile
until somebody has decided which right it needs.

### Encryption

| Setting | Meaning |
| --- | --- |
| `tls_listen` | A second address, on which every connection is encrypted |
| `tls_cert_file`, `tls_key_file` | The certificate with its chain, and its key, as PEM |

Both protocols work the same inside. `listen` stays as it is, and can be set to `"off"`. The usual setup is `listen` on
127.0.0.1 for local tools and `tls_listen` on all addresses. Clients can move over one by one.

- TLS 1.3 and 1.2, with the defaults of the library. There are no settings for ciphers.
- The handshake counts towards the 10 seconds and the 128 places of connections that aren't logged in.
- The rule for passwords applies to `tls_listen` too. Encryption hides what is sent, but doesn't say who sends it.
- If `listen` is reachable from other machines, has a password, and isn't encrypted, the server warns at each start but
  works, since the network may be private or encrypted by something else.

`nova-cli` gets `--tls`, which uses the certificates that the system trusts, and `--tls-ca <file>` for one's own. There is
no option to skip the check. Without `--tls`, it warns before it sends a password to another machine.

**Dependencies:** `rustls` (0.23) with `tokio-rustls`, and in `nova-cli` also `rustls-native-certs`. `rustls` needs a library for the
cryptography itself:

| | `aws-lc-rs` | `ring` |
| --- | --- | --- |
| Latest release (checked 2026-12-14) | 2026-12-12 | 2025-03-11 |
| Builds with | A C compiler, and CMake on some systems | A C compiler |
| Licenses that `deny.toml` doesn't allow yet | ISC, BSD-3-Clause | ISC, and BSD-3-Clause through `rustls` |

Recommendation: `aws-lc-rs`. It is what `rustls` uses by default, and it is maintained more actively. Nova needs no C
compiler today. So encryption is a feature, `tls`, that is on in released programs and can be left out when building
from source. The workflow for releases builds it for every system that releases support, and encrypts a connection there.

**What it costs,** measured on a laptop with an Apple processor on 14 December 2026. The client and the server were one small
program that has nothing of Nova:

| | Not encrypted | Encrypted |
| --- | --- | --- |
| Throughput of one connection | 776 MiB/s | 400 MiB/s |
| Time of a small request and its answer | 45 µs | 42 µs |
| A new connection, with the work of both sides | | 1.5 ms |
| Size of the program | 0.6 MB | 3.4 MB |
| Building the library, with 3 jobs | | 28 s |
| Packages that `nova-server` needs | 87 | 96 |

The two times of a small request are the same within what such a measurement can tell. CMake wasn't needed.

These numbers only show that nothing is far off. **What counts has to be measured on the dedicated Linux server,** with
Nova itself and a client on another machine, each with and without encryption:

- Points per second for writes in batches, and the 50th and 99th percentile of the time of a small query.
- Memory for each open connection, with 1,000 of them.
- New connections per second, and what they cost everyone else: how much slower writes of clients that stay connected
  get while others connect as fast as they can.
- The same as above without the right password, since the handshake comes before the login.
- The size of `nova-server` and how long a build takes, with the feature and without it.

### Changes without a restart

Every 10 seconds, the server reads the users, the password, the certificate, and its key again. If something changed and
is the same at the next look, it is used, so after 20 seconds at most. Waiting for the second look avoids files that
are only half written.

- If the new contents are invalid, a file is missing, or the certificate doesn't fit the key, everything stays as it was.
  The server logs an error, `/status` shows it, and `nova_failing{task="reload"}` is 1. The password can't be removed
  this way, only replaced.
- A connection is closed if its user was removed or the password that it logged in with isn't valid anymore. A command
  that is being carried out is finished first. Changed rights apply from the next command on.
- Encrypted connections keep the certificate with which they began.

This works without signals, which are awkward in containers and missing on Windows.

### The status address

If it can be reached from other machines and the server has a password, `/metrics` and `/status` need a login through
HTTP's `Authorization: Basic`, which Prometheus supports. The user needs the right `read`. Wrong attempts count as in part 1.
`/health` and `/ready` stay open, because load balancers and Kubernetes ask for them, and they only say yes or no.

`status_allow_without_password` turns this off. `status_tls = true` encrypts the address with the same certificate.

## Where a password could leak

| Place | What prevents it |
| --- | --- |
| Logs and panics | Passwords, and logins with their user names, have types of their own whose `Debug` output is always `[hidden]` |
| Errors to clients | No error repeats an argument. For a mistyped `AUHT secret`, at most the word `AUHT` is repeated. Redis also repeats the beginning of the arguments, so the RESP code must not copy that |
| Log of wrong attempts | Shows the address and a count, but never the user name that was tried, since people type passwords there by mistake. At most one line per address and minute |
| Errors about settings | The TOML library prints the line with the mistake. `password = "…"` in the configuration would be printed like that. So this key is recognized, and refused without its value. For `users_file`, only the number of the line is shown |
| Metrics | `AUTH` is a kind of request like others. User names are never labels |
| `/status` | Shows whether a password is needed, but nothing about it |
| Command line | No program takes it as an option |
| Environment | `docker inspect` shows it, as do `/proc` to the same user, and some crash reports. Nova can't remove it again, because that needs `unsafe` code. The documentation recommends the file |
| `nova-cli` history | `AUTH` and `HELLO` aren't saved |
| Core dumps | The password can be in memory, for example in the buffer of a request. Nova doesn't promise to erase it |
| The network | Readable on `listen`, and encrypted on `tls_listen`. The documentation says so next to each example |
| Backups | Neither file is in the data directory, so a backup has no passwords. Restoring a server needs them separately |

## Failure modes

| What happens | Result |
| --- | --- |
| The password file is missing, empty, too short, or can't be read | The server doesn't start, and says why without showing the contents. It never continues without a password |
| `password_file` is the password itself instead of a path | The same. The error only shows the part of a path that exists |
| `users_file` is invalid or has no users | The same |
| The system has no random bytes | The server doesn't start |
| The password is lost | Put a new one in the file. The data doesn't depend on it |
| Someone guesses passwords | One line per minute in the log, and the errors `WRONGPASS` and `TOO_MANY_ATTEMPTS` are counted |
| The certificate has expired | Clients refuse it. The server goes on and logs nothing by itself |

## Compatibility

| Who | What changes with part 1 |
| --- | --- |
| Nova on 127.0.0.1, the default | Nothing |
| Nova on another address | **It doesn't start** until it has a password or `allow_without_password`. Nothing happens to the data |
| The Docker image, or `compose.yaml` | The same. `.env` has to be created once |
| Programs that connect | Send `AUTH` first if there is a password. Nothing else changes |
| An older `nova-cli` | Can log in by typing `AUTH`, but saves it in its history |

**Going back:** Files on disk don't change. An earlier build refuses a configuration file with the new settings. But it
**ignores the new variables**, and is then open to everyone. Listen on 127.0.0.1 before going back.

Part 2 changes nothing unless its settings are used, with one exception: if there is a password, Prometheus needs one for a
status address that can be reached from other machines.

**For other issues:**

- N-15 (Redis clients): the rules above for `HELLO`, `RESET`, and requests that are sent ahead.
- N-19 (deleting): `DELETE` needs `admin`. With part 1 only, everyone who is logged in can use it.
- N-27 (HTTP): the same users, rights, and budgets.
- N-36 (record of administrative commands): the name of the user, never a password.
- N-41 (replication): a right of its own, since a replica reads everything.

## Observability

- The existing counter of errors, with the request `AUTH` and the codes above.
- `nova_connections_before_login`, a gauge.
- `/status` shows whether a password is set, how many users there are, and which addresses are encrypted.
- `nova_failing{task="reload"}` for files that couldn't be used.

## Testing

- **No command without a login:** every command is sent in both protocols before the login, after a wrong password, and
  after `RESET`. The list comes from the code, so a new command can't be forgotten. The database must be unchanged.
- `AUTH` with a wrong password, sent ahead of writes in one packet, and split at every byte.
- **Every right against every command,** compared with the table in this RFC.
- **Leaks:** the server runs with a known password and logs everything at the level `trace`. It gets wrong
  attempts, mistyped commands, broken settings, and a panic. The password must not appear in its output, in any answer,
  in the metrics, or in the history of `nova-cli`, nor in the list of processes.
- **Wrong passwords,** with a clock that the test controls: the budget, the delay, hanging up early, a wrong
  password that is repeated, and more than 10,000 addresses. Right passwords from another address are answered at once
  during all of it.
- **Attack on a real server:** 1,000 connections guess or do nothing, while others write and log in. The time that writes
  take must hardly change.
- **Addresses:** IPv4 and IPv6, all addresses, names, and IPv4 addresses written as IPv6.
- `redis-cli` and one client library log in with RESP2 and RESP3.
- The fuzz targets for both protocols cover `AUTH` and `HELLO`.
- Part 2: users and certificates are replaced while clients work, also with invalid and half-written files. Expired
  certificates, a wrong name, and an unknown issuer are refused by `nova-cli`.

## Rollout

1. `crates/server`: settings, the check of the address, and the password with its limits. `crates/protocol`: `AUTH`.
   `crates/cli`: giving a password. The image, `compose.yaml`, its workflow, and the documentation change in the same
   pull request, because the image doesn't start otherwise.
2. Users and rights, then encryption, then the status address. These are better as three pull requests.

`SECURITY.md` is changed in each, so that it always says what isn't protected yet. Nobody outside has reviewed this. The
plan asks for that before 1.0.

## Alternatives

**Argon2 or another slow hash.** It would be right if people chose the passwords in `users_file`. The usual settings need
about 20 MiB and some hundredths of a second for each attempt. Nova would need a queue for attempts that an attacker could
fill, and a memory of passwords that were right before, so that clients that reconnect often aren't slowed down. Making
the passwords itself avoids all of that.

**A challenge such as SCRAM,** in which the password is never sent. Redis clients can't do it. Encryption solves the same
problem for everything that is sent.

**Blocking an address, or a user, after some failures.** Anyone could block others on purpose, above all behind a proxy.

**Creating a password at the first start and printing it to the log.** Logs are often collected and kept, and it has to be
found there first.

**Refusing commands instead of not starting,** as Redis does on reachable addresses without a password. The server would look
healthy, and the reason would only be visible to clients. Not starting is noticed at once.

**Encryption on the same port,** recognized by the first byte. A client that forgot to turn it on would work and send its
password in clear. With two addresses, a firewall can tell them apart.

**Leaving encryption to a proxy.** This works today and stays possible. But it is one more program to run, and all clients
seem to have the same address then.

## Decisions

The owner decided these on 14 December 2026. Numbers 2 and 3 were accepted as they were built already:

1. **Nova doesn't start on a reachable address without a password,** also for those who used it like that before. The
   message says how to go on.
2. **Trying it with Docker takes one more step,** the `.env` file above. Removing `127.0.0.1` from `compose.yaml` is the
   first thing people do to connect from elsewhere, and everything would be open otherwise.
3. **`NOVA_PASSWORD` is accepted next to the file,** because many hosting platforms offer nothing else.
4. **Passwords for users are always made by Nova,** and the one of part 1 has at least 16 characters. That is why no
   slow hash is needed. The price is that nobody can pick something that is easy to remember.
5. **`DELETE` needs the right `admin`.**
6. **Encryption uses `rustls` with `aws-lc-rs`,** as a feature that can be left out. So the licenses ISC and
   BSD-3-Clause, and code in C, are accepted for it.

## Open questions

- Whether the numbers are right: a budget of 10, one second, 10 seconds for the login, and 128 places.
- Whether clients should also be able to log in with certificates later.

[N-19]: ../SECOND_HALF_PLAN.md#n-19-delete-points-and-series
