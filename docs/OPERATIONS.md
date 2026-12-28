# Running Nova

How to start, configure, watch, and repair a server. [COMMANDS.md](COMMANDS.md) describes what clients can send, and the
[guides](guides/README.md) go through common tasks step by step. Words such as *segment*, *block*, *checkpoint*, and
*log* are explained in [ARCHITECTURE.md](../ARCHITECTURE.md#words), and so is [every
file](../ARCHITECTURE.md#what-is-on-the-disk) of the data directory.

The commands here are for an [installed](guides/installing.md) Nova. From a copy of the repository, write `cargo run
--release -p nova-server --` in place of `nova-server`, and the same with `nova-cli`. [With the service](#as-a-service)
and [with Docker](#with-docker), some need a little more, which stands there.

## Starting and stopping

Nova listens on `127.0.0.1:7422` and stores data under `./nova-data` by default. Use `--listen`
and `--data-dir` to change those server values. Pass `--no-banner` to `nova-server` to suppress
the startup banner.

Only one server can use a data directory at a time. Nova locks it through a `nova.lock` file, and a
second server pointed at the same directory exits with an error. The lock is released when the
process ends, even after a crash, so a leftover `nova.lock` is harmless and never needs deleting.

Ctrl-C and `SIGTERM` both shut the server down cleanly. It stops accepting connections, gives active
ones up to five seconds to finish, then performs a final flush and exits.

If the server doesn't start, [this guide](guides/not-starting.md) has the messages and what to do. Another one is for
[clients that can't connect](guides/not-connecting.md).

### As a service

On Linux with systemd, `scripts/install.sh` installs Nova as a service that starts with the machine. It is in the
packages of each release for Linux, next to the programs, and it downloads nothing itself:

```bash
tar -xzf nova-*-linux-amd64.tar.gz
cd nova-*-linux-amd64
sudo ./install.sh ./nova-server ./nova-cli
```

From the repository, give it what `cargo build --release` made: `sudo scripts/install.sh target/release/nova-server
target/release/nova-cli`. It does this, and waits until Nova answers:

- It adds the user `nova`, and copies the programs to `/usr/local/bin`.
- It writes `/etc/nova/nova.toml`, which listens on `127.0.0.1:7422` and keeps data in `/var/lib/nova`. That file is
  yours: the script never writes it again. The [settings below](#configuration-file) go there.
- It checks the settings as the user `nova`, puts the unit
  [`deploy/nova-server.service`](../deploy/nova-server.service) in `/etc/systemd/system`, and starts Nova.

**Run it again** for a newer version. It changes only what differs, and restarts Nova only if its program or its unit
changed. If the settings are wrong, it stops before the restart, so a Nova that runs keeps running. A server that votes
for [automatic failover](rfcs/0026-automatic-failover.md) is restarted only if `/ready?role=primary` on its
`status_listen` says that it isn't the primary, since the others would choose a new one. A primary that is starting,
stopping, or not healthy can't say so, and isn't restarted either. Then the script puts the new version in place,
leaves the old one running, and says what to do. Since the new program is already in place, a crash or a reboot also
starts it.

The unit lets Nova write only in `/var/lib/nova`, and hides or protects the rest of the system. Nova runs as `nova`,
without any privileges. If it stops because of a crash or
a kill, systemd starts it again after 5 seconds, and Nova [recovers by itself](#durability). If a start fails, such as
on a disk that doesn't answer for a while, systemd tries again every 5 seconds and never gives up, so Nova runs again
once the cause is gone. A mistake in the settings is retried too, and `journalctl` shows it. A stop with `systemctl
stop` waits until Nova has written what is in memory.

```bash
systemctl status nova-server        # whether it runs
journalctl -u nova-server -f        # what it writes
sudo systemctl restart nova-server  # after a change of /etc/nova/nova.toml
sudo systemctl edit nova-server     # changes of the unit, which a newer version keeps
```

The variable `RUST_LOG` sets how much Nova writes: `nova=info` is the default, `nova=warn` leaves out what is normal,
and `nova=debug` adds details for a report about a fault.

With `systemctl edit`, `MemoryMax=2G` gives Nova a limit, which it [follows by itself](#when-memory-gets-short). For a
`data_dir` elsewhere, add that directory as `ReadWritePaths=`, and let it belong to `nova`. Files that the settings name,
such as `password_file` or `tls_key_file`, have to be readable by the group `nova`: put them in `/etc/nova`, and let them
belong to `root:nova` with mode `0640`.

**Commands of `nova-server` that open the data directory**, such as `repair`, `migrate`, `restore`, `segments`, and
`changes`, belong to the user `nova`, like all files there. So write `sudo -u nova` in front, and the whole path, since
some systems don't look in `/usr/local/bin` for it:

```sh
sudo systemctl stop nova-server
sudo -u nova /usr/local/bin/nova-server repair --config /etc/nova/nova.toml
sudo systemctl start nova-server
```

As root, a repair leaves files that Nova can't write, and then it doesn't start. If that has happened, `sudo chown -R
nova:nova /var/lib/nova` helps.

To remove Nova, stop the service, and delete the unit and the programs. The data stays in `/var/lib/nova`:

```bash
sudo systemctl disable --now nova-server
sudo rm /etc/systemd/system/nova-server.service /usr/local/bin/nova-server /usr/local/bin/nova-cli
sudo systemctl daemon-reload
```

This also leaves the settings and passwords in `/etc/nova`, the user `nova`, changes that you made with `systemctl edit`
in `/etc/systemd/system/nova-server.service.d`, and the unit `nova-server@.service` if you made one for a
[witness](guides/pairs.md).

### With Docker

[Install Nova](guides/installing.md#with-docker) says how to start it. In the directory with `compose.yaml`:

- **`nova-cli`** is in the container that runs: `docker compose exec nova nova-cli`.
- **`nova-server`** with a command, such as `repair`, needs a container of its own while the server is stopped. It has
  the same settings and the same data:

  ```sh
  docker compose stop nova
  docker compose run --rm nova repair
  docker compose up --detach --wait
  ```

  `check-config` and `check-backup` don't need the stop.
- **Settings** are variables under `environment`: `NOVA_` and the name of the [setting](#configuration-file) in capital
  letters, such as `NOVA_RETENTION: 30d`. `docker compose up --detach --wait` uses them.
- **Files** that Nova reads have to be in a directory that `volumes` names, and the user 65532 has to be able to read
  them. The image has no shell.

### On Kubernetes

[`deploy/kubernetes`](../deploy/kubernetes/README.md) has manifests and a small Helm chart, for one server and for a
primary with replicas. Automatic failover is off in them. A test follows their guide on a cluster
of one machine.

## Durability

`--durability` selects when the server confirms a write. Killing the server never loses a confirmed write.
The modes differ in what happens when the machine loses power:

| Mode | Confirmed | After losing power |
| --- | --- | --- |
| `always` | after a disk sync for each write | Nothing is lost |
| `group` | after a disk sync that waiting writes share | Nothing is lost |
| `fast` (default) | before the disk sync, as Redis does | The writes of the last moments are lost |

With `fast`, confirmed writes that can be lost were all made within one second, or the period that
`--max-unsynced-ms` sets. If the disk is too slow for that, writes wait for it. If only Nova ends, nothing is lost. Use
`group` for data where even the last second matters. It makes the same promise as `always`, but writes that wait at the
same time share one sync, while with `always` each waits for a sync of its own, one after another. So `group` is the
better choice on a slow disk. `unsafe`, the old name of `fast`, still works, with a warning in
the log.

In every mode, the server starts by itself after losing power, and also with a [damaged log](#a-damaged-log).

How fast writes are depends on how long the disk takes for a sync, so measure it on yours. On an Apple M4 laptop, where
that is 4 to 5 ms, one client that waits for each answer stores about 220 points per second with `group` and 34,000 with
`fast`. With 64 clients, it is 7,800 and 167,000
([results](../benchmarks/results/2026-12-13-durability-modes/README.md)). Sending points in batches helps in every
mode. [RFC 0007](rfcs/0007-durability-modes.md) describes each guarantee.

## Data expiry

Nova keeps every point unless you set a limit, which counts from the timestamp of each point. **Older points in the data
directory are deleted** once the server has run with it for [10 minutes](guides/expiry.md#4-undo-a-mistake):

```bash
nova-server --retention 30d
```

The units are `ms`, `s`, `m`, `h`, `d`, `w`, and `y`. Clients can set other limits for some series with
[`RETENTION SET`](COMMANDS.md#retention), which are stored in the database and take precedence.

Points that are too old disappear from results at once, such as those of the
[quick start](../README.md#quick-start), which are from 2023. **Their files are deleted later and can't be restored
then.** To make a wrong limit or clock harmless, this only happens once neither was changed for 10 minutes, which
`--expiry-delay-ms` sets. It also counts from when the server starts. To undo a mistake in time, raise the limit
again.

- Disk space is freed within minutes if a large part of a file has expired, and after about a day otherwise.
- Rewriting a file needs free space for the new one. Files in which everything has expired don't need any.
- Expired points are only deleted if newer ones exist. If nothing is written anymore, the last files stay.
- Series without any points left no longer count towards the limits.
- The setting isn't stored. If you leave it out at the next start, points that still exist are visible again.

The file `RULES` in the data directory holds the limits that clients set, and `DESCRIPTIONS` those that [Redis
clients](REDIS.md) gave a series with `TS.CREATE` or `TS.ADD`, with its labels. They are a part of every
[backup](#backups): without them, only the setting applies, and points that should be kept for longer are deleted. So
once a database has one of these files, the server doesn't start without it (`MISSING_RULES` or `MISSING_DESCRIPTIONS`).
Nova keeps a second copy of each, whose name ends in `.2`, and writes a missing or damaged one again from the other. So
this only happens if both are gone or damaged. Earlier builds refuse to open such a database.

Restore the file from a backup. If there is none, you can give up what was in it:

1. If it is damaged, move both copies out of the data directory.
2. Run `nova-server repair --without RULES` with the settings of the server, or `--without DESCRIPTIONS` for the other
   file. This says what is lost and changes nothing. With `--apply`, it puts an empty file in the place of the missing one.
   `RULES` also has the [rollups](COMMANDS.md#rollups), which are lost with it. Their values stay, as ordinary series that
   nothing updates. To calculate new ones, set each rollup again with another name (`AS`).
3. Start the server with a `retention` that is long enough, and set the limits again. Labels of series that Redis clients
   had created are lost with `DESCRIPTIONS`, and series that have points can't get any again.

[RFC 0008](rfcs/0008-data-expiry.md) has the details.

## Deleted points

Points that clients delete with [`DELETE`](COMMANDS.md#deleting-points) can't be read anymore at once. A background
thread then writes the files that still have them again: within minutes if at least half of a file was deleted, and
otherwise after 23 hours, so that the values are gone within 24 hours. If deletions reach half of
[what can wait](rfcs/0013-deleting-points.md#limits), it writes all of these files again at once, to make room for
others. The values can stay longer if

- the server isn't running, or the disk is full or failing. `nova_failing` shows that.
- a file is damaged. [Repairing it](#repairing-damaged-segments) removes its deleted points too.
- logs are kept in `kept-logs/`, for replicas (`replication_log_bytes`) or [for restores to a chosen
  moment](#restoring-to-a-chosen-moment) (`log_archive_max_bytes`). They have the points as they were written, and go by
  size and not by age: the oldest go once newer ones take their room. If both are on, the larger limit counts. A smaller
  one lets them go sooner, and leaves less for a replica that was away and for restores. Once neither is on, the logs
  that are there stay until space runs short. `kept_log_file_bytes` in `/status` shows how much there is.

`nova_deletions_waiting` and `deletions_waiting` in `/status` count the deletions that aren't finished. Until then,
their points and series still count in `nova_points` and `nova_series`. Each deletion is logged with its series and range.

The file `DELETIONS` in the data directory holds those that wait, and is a part of every [backup](#backups). Once
there has been a deletion, the server doesn't start without it, since deleted points would be visible again. Nova keeps
a second copy, `DELETIONS.2`, and writes a missing or damaged one again from the other. If both are lost or damaged,
restore the data directory from a backup. Earlier builds refuse to open such a database.

Deleting doesn't reach copies: older backups, and the originals that [`repair`](#repairing-damaged-segments) keeps,
still have the points. Delete those yourself if you have to. [This
list](guides/deleting.md#if-somebody-asks-you-to-delete-their-data) has every place.
[RFC 0013](rfcs/0013-deleting-points.md) has the details.

## On a network that you don't control

On the internet, in a cloud, or in any network where others could read what is sent, Nova needs three things: a
password, encryption, and addresses that only open what clients need. This is all of it:

```toml
# nova.toml
listen = "127.0.0.1:7422"      # not encrypted, so only for this computer
tls_listen = "0.0.0.0:7425"    # encrypted, for all others
tls_cert_file = "/etc/nova/cert.pem"
tls_key_file = "/etc/nova/key.pem"
password_file = "/etc/nova/password"
# Only if clients write or query over HTTP:
# http_listen = "0.0.0.0:7424"
# http_tls = true
# Only for monitoring:
# status_listen = "0.0.0.0:7423"
# status_tls = true
```

1. **Make a password** with `nova-server password`, as [below](#passwords). Without one, Nova refuses to listen on an
   address that other machines can reach. Better still, give each program a [user](#users) with only the rights that it
   needs.
2. **Get a certificate.** If the server has a name on the internet, get one from an issuer such as Let's Encrypt. Clients
   then trust it without a file: `nova-cli --address nova.example:7425 --tls`. Otherwise, [make one](#encryption) and
   give its file to each client.
3. **Choose the addresses.** Only `tls_listen` should be reachable from other machines. Keep `listen` on `127.0.0.1`, or
   set it to `off`. A plain connection to it sends the password as it is, so anyone on the way can read it. Over HTTP,
   set `http_tls = true`, and for the [status address](#monitoring) `status_tls = true`. From other machines, it then
   needs a user with the right to read for `/metrics` and `/status`.
4. **Check the firewall.** Open only the port of `tls_listen`, and of `http_listen` if you use it. With Docker, write the
   address of a port that should stay private, as in `127.0.0.1:7422:7422`, because Docker opens ports past firewalls
   such as `ufw`.

**With Docker,** put `cert.pem` and `key.pem` into a directory that only the user of the container can read, and add
the rest to `compose.yaml`. The password stays as it is, in `.env`:

```sh
sudo install -d -o 65532 -g 65532 -m 700 /etc/nova-docker
sudo install -o 65532 -g 65532 -m 400 cert.pem key.pem /etc/nova-docker
```

```yaml
    environment:
      NOVA_TLS_LISTEN: 0.0.0.0:7425
      NOVA_TLS_CERT_FILE: /etc/nova/cert.pem
      NOVA_TLS_KEY_FILE: /etc/nova/key.pem
    ports:
      - "7425:7425"
    volumes:
      - /etc/nova-docker:/etc/nova:ro
```

Add these lines to the ones that are there, and leave `127.0.0.1:7422:7422` as it is. Name the directory under `volumes`
and not the two files, or Nova doesn't see new ones after you replace them.

At the start, the log names every address that Nova listens on. Check from another machine that only the ones you meant
answer. What this still doesn't protect against is listed in the [security policy](../SECURITY.md).

## Passwords

Nova only listens on an address that other machines can reach if it has a password. Make one and start the server
with it:

```bash
(umask 077; nova-server password > nova-password)
nova-server --listen 0.0.0.0:7422 --password-file nova-password
```

With `umask`, nobody else can read the file. A password has 16 to 128 bytes without spaces. The data doesn't depend on it,
so a lost password can simply be replaced, also [while the server runs](#changes-without-a-restart).

| Setting | Environment | |
| --- | --- | --- |
| `password_file` | `NOVA_PASSWORD_FILE` | **Recommended.** The file with the password |
| | `NOVA_PASSWORD` | The password itself. `docker inspect` and some crash reports show it |
| `users_file` | `NOVA_USERS_FILE` | A file with [several users](#users), each with a password and rights of their own |
| `allow_without_password` | `NOVA_ALLOW_WITHOUT_PASSWORD` | `true` lets everyone who can connect read and change all data |

There is no option for the password itself, because other users of the machine could see it. The configuration
file can't contain it either.

- If there is a password or a user, **everyone has to log in on every address**, also on 127.0.0.1.
- Programs log in with [`AUTH`](COMMANDS.md#logging-in) or the password setting of their Redis client, and over HTTP
  [with each request](HTTP.md#passwords).
- After 10 wrong passwords from one address, Nova checks only one per second from there. Others don't notice, but
  clients behind the same proxy count as one address. All addresses of a network, which are those with the same first
  24 bits, or 48 bits of IPv6, can try 100 together, and then ten per second. That doesn't hold up an address from which
  a user logged in during the last day, and private addresses, such as 10.0.0.1, have no such limit together. The log has
  a line about wrong passwords from an address at most once a minute, and
  `nova_errors_total` counts them with the codes `WRONGPASS` and `TOO_MANY_ATTEMPTS`.
- A client has 10 seconds to log in. At most 128 connections, and half of those that Nova allows (`max_connections`),
  can be waiting for that.

### Users

With `password_file` or `NOVA_PASSWORD`, there is one user, `default`, who may do everything. If several programs use
Nova, give each a user of its own that can only do what it needs. Then a stolen password of a sensor can't delete
anything, and you can replace one without touching the others:

```bash
(umask 077; nova-server password --user sensors --rights write >> nova-users.toml)
(umask 077; nova-server password --user grafana --rights read >> nova-users.toml)
nova-server --users-file nova-users.toml
```

Each command makes a password and prints it in a comment, with what the server needs to know:

```toml
# The password of this user is shown only now:
# 3f1c...
# Add the rest to the file in users_file. A running server uses it after 20 seconds.
[users.sensors]
rights = ["write"]
password_sha256 = ["9d2e..."]
```

Give the password to the program, and **then delete the comments from the file**. The hash is enough for the server, and
nobody can find the password with it.

| Right | Allows |
| --- | --- |
| `read` | `RANGE`, `QUERY`, `EXPLAIN QUERY`, `LIST`, `TOP`, `MEMORY`, `INFO`, `RETENTION`, `ROLLUP`, and the commands of Redis that read |
| `write` | `WRITE`, `BATCH`, `TS.ADD`, `TS.MADD`, and `TS.CREATE` |
| `admin` | `DELETE`, `RETENTION SET`, `RETENTION REMOVE`, `EXPLAIN` before one of these three, `EXPLAIN MERGE`, `ROLLUP SET`, `ROLLUP REMOVE`, `TS.CREATERULE`, `TS.DELETERULE`, `AUDIT`, `BACKUP`, and `REPLICA` |
| `replicate` | `REPLICATE` and `VOTE`, which servers that replicate send to each other |

- **No right includes another.** Someone with only `admin` can't read points, so give all three to whoever needs them, as
  in `--rights read,write,admin`. Everything else is refused with `NOPERM` and names the missing right.
- **Rights are for every metric**, unless `metrics` limits a user [to some of them](#users), as described below. They
  can't be limited to series with certain labels. Someone with `write` can also replace points that exist, and find out
  with `TS.CREATE` whether a series exists.
- **`replicate` is for servers of the same operator.** It reads every point, and it moves the role of the primary: a
  replica that takes over stops the writes of the primary, which then hands over. Should the replica not finish, a
  primary without `failover = "on"` accepts no writes until `REPLICA PROMOTE FORCE`, since only voters could tell whether
  the other one took over. Give it only to the users as which replicas and voters log in, `primary_user` and `voters_user`.
- **Only use passwords that `nova-server password` made.** The hash of one that people can remember is guessed quickly.
- A user can have two passwords. To change one without an interruption, add the new hash to the list, change the
  programs, and remove the old hash. A mistake in the file keeps the server from starting, and the error names the line.
- A file can have 1,000 users. Their names have 1 to 64 letters, digits, `_`, `-`, or `.`.

**Limits for a user.** A user can have limits of its own, so that one program, or one team, can't take what the others
need. Both are off unless they are set:

```toml
[users.dashboards]
rights = ["read"]
password_sha256 = ["9d2e..."]
max_connections = 50
max_waiting_bytes = "16 MiB"
```

- `max_connections` is how many connections may be logged in as the user at once, with every protocol, also HTTP.
  Another login as the user is refused with `USER_CONNECTION_LIMIT`, which names the user and the limit. The connection
  stays, and can log in as someone else. Connections that are there are never closed for a new one: otherwise, one
  program that opens too many would push out the healthy ones of the same user. This is what Redis does at
  `maxclients`, for all clients together.
- `max_waiting_bytes` is how much memory answers may take that the user's clients haven't read yet, counted as for all
  clients together, without the first 64 KiB of each connection. Past it, the user's connections stop reading requests
  until their clients have read answers, and queries of the user wait for room, as they do when the memory of all
  clients is full. One answer of the user at a time goes on without room, so that the user's clients can't wait for
  each other, but only where all clients have room too: however many users wait, at most one answer is over the limit
  of all clients, and at most one is over the limit of each user. A connection that logs in as another user while it
  waits counts for that user from then on, and keeps nothing of the one before.
  Redis has a limit of this kind for each client (`client-output-buffer-limit`), and closes the connection past it.
- Neither limits how many requests or points a user sends: a busy program is as fast as before.
- A refused login is counted in `/metrics`, and is in the [record](#who-did-what) with `LOGIN`. A
  lower limit, after the file was read again, closes no connection, and the counts go on.
- `/status` has a line for each user with a limit, such as `user_dashboards: 12 connections of 50, 0 refused, 2048
  bytes waiting of 16777216, 3 answers found no room, 0 given up`, and `/metrics` has the same by `user`:
  `nova_user_connections`, `nova_user_max_connections`, `nova_user_connections_refused_total`,
  `nova_user_waiting_bytes`, `nova_user_max_waiting_bytes`, `nova_user_answers_without_room_total`, and
  `nova_user_answers_refused_total`. Users without limits are left out, so that many users don't make them long.
- With only `users_file`, there is no `default`, and `AUTH` needs a name. With both settings, `default` keeps all rights.

**Users for some metrics only.** A user with `metrics` may only use the metrics whose names are in it, where `*`
stands for any text, also none. Several teams or customers can then share one server:

```toml
[users.team_a]
rights = ["read", "write"]
password_sha256 = ["9d2e..."]
metrics = ["team_a_*", "shared_uptime"]
```

- A command that names another metric is refused with `NOPERM`, which names only the metric that was sent: `your user
  may not use the metric cpu`. The answer is the same whether that metric exists, so it tells nothing about it. This
  holds for every protocol: `WRITE`, `BATCH`, `RANGE`, `QUERY`, `EXPLAIN QUERY`, `MEMORY <selector>`, `LIST` with a
  selector, `TS.ADD`, `TS.MADD`, `TS.CREATE`, `TS.GET`, `TS.RANGE`, `TS.INFO`, `/v1/write`, and `/v1/query`. A batch
  with one such metric is refused whole.
- What finds series by their labels finds only those of the user's metrics, as if there were no others, and counts
  only those for its limits: `TS.MGET`, `TS.MRANGE`, every selector of PromQL, also in `count()`, and
  `/prometheus/api/v1/series`, `labels`, and `label/<name>/values`. Lists and counts without a selector are of those
  metrics too: `LIST METRICS`, `LIST LABELS`, `LIST VALUES`, and `TOP`. Without a selector, `LIST LABELS`,
  `LIST VALUES`, `TOP LABELS`, and `TOP VALUES` go through every series of those metrics, which takes about as long as
  `LIST SERIES` of each.
- `INFO` shows only what is about the server, not about series: `version`, `git`, `rustc`, `profile`, `durability`,
  and `retention`. The section on replication has only the role. `RETENTION` and `ROLLUP` show only the rules and
  rollups of the user's metrics, and `TS.INFO` leaves out rules from or into series of other metrics.
- From Prometheus, the samples of other metrics are refused with the reason `not_allowed`, and the others are stored,
  as for other reasons.
- An error names only what the user sent. A write into the values of a rollup is refused with `ROLLUP_OUTPUT`
  without the name of the rollup, which can be outside the user's metrics.
- The values of a rollup are made of the points of the metric that it selects. If that is a metric that the user may
  not use, the name and the values of the rollup are refused with `NOPERM` as another metric is, also if the user's
  patterns fit that name, and lists leave them out. An empty answer would say that there are no points. So such a
  user can learn that the name exists, and a name outside its patterns avoids that. `ROLLUP SET` and `TS.CREATERULE`
  allow such a name, since that can be what is wanted. The log warns about each name once: at the start, after the
  users file was read again, and after the rule was made, in one line for each user with at most ten of the new names
  and their count. `/status` has a line such as `user_team_a_hidden: team_a_max: fit its metrics, but are calculated
  from others, ...`, with at most ten names, for those that may see `/status`.
- `ROLLUP REMOVE` and `TS.DELETERULE` keep the values as ordinary series. A user whose patterns fit their name can
  read them from then on, although they are made of the points of another metric. The log warns about that too.
- Numbers about the whole server are left out: `INFO` has none, and `ROLLUP` writes `-` for the segments that a
  rollup waits for. What such a user still learns of the server as a whole is what every client has to know: that it
  is full, when `SERIES_LIMIT`, `MEMORY_LIMIT`, or `DISK_FULL` refuses a write, with the limit that the settings name,
  and how fast it answers.
- `MEMORY` without a selector, `/metrics`, and `/status` are about all series, and are refused with `NOPERM`. On a
  status address that only this machine can reach, `/metrics` and `/status` need [no login](#monitoring) for anyone.
- Such a user can't have the right `admin` or `replicate`, which are about every series. A users file in which one has
  is refused, with the line.
- A refusal is in the [record](#who-did-what), with the user and the command. The limit is the one that the file has
  at the time of each request: after the file was read again, the next request of a connection that is there already
  has the new one, with the limits of the same reading. A request that runs keeps the metrics with which it started.
  A user that is removed is told so, and its connections end. One that is removed and added again before its
  connection sends anything again is a new user: the connection gets its metrics and limits, and counts for it.
- Redis limits keys in the same way, with patterns such as `~team_a:*` in its users' rules, but finds series by labels
  across all keys, so that `TS.MGET` and `TS.MRANGE` show others' series there. In Nova, they show only the user's
  own.

**Connections to `listen` aren't encrypted.** Others on the network can read the password, so use a network that you
trust, or [encrypt the connections](#encryption).

In a container, Nova runs as user 65532, who needs to be able to read the file. With Compose on Linux, a secret keeps the
owner and permissions that its file has on the host. If that is the problem, the server stops with an error that names
the file. If there is no such file, the error only shows the part of the path that exists, because the rest could be a
password in the wrong place. [RFC 0010](rfcs/0010-passwords-and-encryption.md) has the details, and what is planned.

## Who did what

[`AUDIT`](COMMANDS.md#who-did-what) shows who deleted points, changed rules, made a backup or changed the primary, and
which logins and commands were refused. Nova keeps this in two or three places:

- **In memory,** at most `audit_memory_bytes`. A quarter of it is for refusals, so that whoever guesses passwords can't
  push out the rest.
- **In its log,** where each entry is a line with the target `nova::audit`.
- **In a file,** if you set `audit_file`, such as to `/var/log/nova/audit.json`. It outlives a restart. The
  [service](#as-a-service) may only write in `/var/lib/nova`, so add `LogsDirectory=nova` below `[Service]` with `sudo
  systemctl edit nova-server` first: systemd then makes `/var/log/nova` for its user and allows it.

The file has one JSON object per line, for the commands and not for refusals:

```json
{"time":1766540000000,"number":8,"user":"anna","address":"10.0.0.7","command":"DELETE cpu.usage ALL","result":"OK"}
```

- **A line is on the disk before the client has its answer.** Only the client of that command waits for it. Points are
  written and read as before. Lines of several clients that wait at the same time share one synchronization.
- **It takes a limited amount of space.** Before it would grow beyond `audit_file_bytes`, it gets `.1` at the end of its
  name, in place of an earlier one. So keep room for twice as much, or let another program move it away earlier. Nova
  creates a new one by itself.
- **Commands go on if it can't be written,** or if its disk hasn't answered for 10 seconds, since deleting may be the way
  out of a full disk. `/status` then has [a problem](guides/problems/audit-file-failed.md), and
  `nova_failing{task="audit_file"}` is 1.
- When the server stops, it doesn't wait for the file. The last command may then only be in the log.
- Nova creates it so that only its own user can read it. Its directory has to exist and mustn't be the data directory.
  Only Nova's user should be able to write to that directory, as whoever can could replace the file. The file can't be a
  symbolic link, or have another name as well. Each server needs one of its own.
- `nova-server repair --apply` and `nova-server restore` also add a line. They have no user and the number 0, and the
  result `FAILED` if they didn't succeed.

Whoever controls the machine can change the file. To protect it from them, send the log to another machine.
[RFC 0027](rfcs/0027-previews-and-record.md) has the details.

## Encryption

Nova can encrypt connections on an address of their own. It needs a certificate, which says who the server is, and the
key that belongs to it:

```toml
# nova.toml
listen = "127.0.0.1:7422"      # for programs on this computer
tls_listen = "0.0.0.0:7425"    # for all others
tls_cert_file = "/etc/nova/cert.pem"
tls_key_file = "/etc/nova/key.pem"
password_file = "/etc/nova/password"
```

- **On `tls_listen`, every connection is encrypted.** Nova's own protocol and that of Redis work as they do without.
- **On `listen`, none is.** Set it to `off` if there should only be encrypted ones.
- [HTTP](HTTP.md) is encrypted with `http_tls = true`, and the [status address](#monitoring) with `status_tls = true`. Both
  use the same certificate.
- Encryption doesn't replace the password. It hides what is sent, but doesn't say who sends it.

**Where the certificate comes from.** If the server has a name on the internet, programs such as Certbot get one for
free. `tls_cert_file` is then the file that usually is called `fullchain.pem`. In a network of your own, make one, with the
name or the address that clients use:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 -keyout key.pem -out cert.pem -subj /CN=nova \
  -addext "subjectAltName=DNS:nova.example,IP:192.168.0.10" -addext "basicConstraints=critical,CA:FALSE"
```

Nobody knows that certificate, so each client needs the file `cert.pem` as one that it trusts. For `redis-cli`, that is
`redis-cli --tls --cacert cert.pem -h nova.example -p 7425`. Keep `key.pem` on the server, and only let its user read it.

- Nova uses TLS 1.3 and 1.2, with what the library `rustls` regards as safe. There are no settings for that.
- The server warns if the certificate has expired or will in the next 14 days. `/status` and the metric
  `nova_certificate_expiry_timestamp_seconds` show until when it is valid.
- A client has 10 seconds to agree on the encryption and to log in.
- A client that doesn't encrypt its connection to `tls_listen` gets the error `TLS_NEEDED`. If a connection can't be
  encrypted for another reason, the log says why, at most once a minute, and `nova_errors_total` counts it with the code
  `TLS_FAILED`.

Building Nova with encryption needs a C compiler, which Rust needs on most systems anyway. Without one, build with
`--no-default-features --features http`.

### With Certbot

Certbot's files can only be read by root, so the user `nova` needs a copy, also after each renewal. Certbot runs every
program in this directory after a renewal. Save this as `/etc/letsencrypt/renewal-hooks/deploy/nova`, with your name in
place of `nova.example`:

```sh
#!/bin/sh
set -eu
from=/etc/letsencrypt/live/nova.example
install -o root -g nova -m 640 "$from/privkey.pem" /etc/nova/key.pem.new
install -o root -g nova -m 640 "$from/fullchain.pem" /etc/nova/cert.pem.new
mv /etc/nova/key.pem.new /etc/nova/key.pem
mv /etc/nova/cert.pem.new /etc/nova/cert.pem
```

Make it executable with `sudo chmod 755`, and run it once by hand. Nova uses the new files [within 20
seconds](#changes-without-a-restart).

## Changes without a restart

The server looks every 10 seconds at the files in `password_file`, `users_file`, `tls_cert_file`, and `tls_key_file`. If
one changed and is still the same at the next look, it is used, so after 20 seconds at most. The log says so.

- **A connection is closed if its user was removed or the password that it logged in with isn't valid anymore.** Changed
  rights apply from the next command on.
- A new certificate is used for new connections.
- **If something can't be used, everything stays as it was,** such as when a file is missing or the key doesn't belong to
  the certificate. The log and `/status` say why, and `nova_failing{task="reload"}` is 1.
- Only a restart can add the first password or remove the last one. `NOVA_PASSWORD` and all other settings also need one.

## Monitoring

Nova can answer HTTP requests about itself on a separate address. This is off by default, and has nothing to do with
[writing and querying over HTTP](HTTP.md):

```bash
nova-server --status-listen 127.0.0.1:7423
```

| Path | Answer |
| --- | --- |
| `/health` | 200, or 503 if the server has to be restarted |
| `/ready` | 200 while the server accepts commands, or 503 while it starts or stops. A replica also answers 503 until it has the data of its primary, and while it is further behind than `max_replica_lag_ms` |
| `/ready?role=primary` | Like `/ready`, and 503 unless the server accepts writes: the primary in [replication](rfcs/0021-replication.md), with a lease from the voters once `failover` is on. For a load balancer that sends writes only there |
| `/metrics` | Metrics for Prometheus and other systems that read OpenMetrics |
| `/status` | A summary, and what is wrong at the moment, with the [page](guides/problems/README.md) that says what to do |

If Nova has a password and other machines can reach this address, `/metrics` and `/status` need a login with the right
`read`. Give Prometheus a [user of its own](#users):

```yaml
scrape_configs:
  - job_name: nova
    static_configs:
      - targets: ["nova.example:7423"]
    basic_auth:
      username: prometheus
      password_file: /etc/prometheus/nova-password
```

With `status_tls = true`, add `scheme: https` to this job.

By hand, `curl` asks for the password of the user `default`, or of any other with the right `read`:

```sh
curl -u default http://127.0.0.1:7423/status
```

**With Docker,** the address isn't open until you add it to `compose.yaml`. `127.0.0.1` in front of the port keeps it on
this computer, but Nova can't see that, so the login is needed:

```yaml
    environment:
      NOVA_STATUS_LISTEN: 0.0.0.0:7423
    ports:
      - "127.0.0.1:7423:7423"
```

`/health` and `/ready` stay open for load balancers. At most 64 connections to this address are open at a time. If
another comes, Nova closes the one that has waited the longest without a complete request, so clients that send nothing
can't keep a load balancer from its answer. With `status_tls = true`, every request has to use `https://`. With
`status_allow_without_password = true`, no login is needed, for example if only Prometheus can reach the address.

If only this machine can reach the address, `/metrics` and `/status` need no login, but requests have to use `localhost`
or an IP address, and not another name. Otherwise, a web page could read them through the browser of somebody who works on
this machine. **A proxy on the same machine** that passes on the name that its own clients use gets the status 403. Let it
send `localhost` in the header `Host`, or allow any name with `status_allow_without_password = true`.

A full disk doesn't change the first two, because reads still work. To find out about it, alert on
`nova_failing`. With many series, also alert on `nova_memory_short` and `nova_series_nearly_full`, which are 1 before
or while writes are refused for that reason. `nova_memory_level` is above 0 while [memory is short on the
machine](#when-memory-gets-short). [METRICS.md](METRICS.md) lists every metric, and
[deploy/grafana](../deploy/grafana/README.md#alerts) has these alerts as rules for Prometheus.

### Clients held up by a limit

All clients share five limits: how many connections can be open, how many queries run at once, how much memory answers
may take that clients haven't read, how much requests may take that have only partly arrived, and how much memory
requests over HTTP may take. If a client can't connect or waits
for its answers, these metrics tell whether one of the limits is the reason. Those that count only grow, so look at how
fast they do:

| Metric | What it tells if it is high or grows |
| --- | --- |
| `nova_connections` of `nova_max_connections` | How close clients are to the limit. It is lower than `max_connections` if the system allows [fewer open files](#open-files) |
| `nova_connections_refused_total` | Clients can't connect, because every connection is in use. Raise `max_connections`, or let programs share connections |
| `nova_connections_evicted_total` with `limit="max_connections"` | There are as many connections as there may be, and new ones only fit because others were idle for `client_idle_timeout_ms` |
| `nova_connections_evicted_total` with `limit="before_login"` | Many connections don't log in: a program without a password, or somebody who tries to take all places |
| `nova_queries_running` of `nova_max_concurrent_queries` | How close queries are to [the most that run at once](#queries-at-once), which is less while memory is short. `nova_query_wait_seconds` tells how long others wait |
| `nova_waiting_query_bytes` of `nova_waiting_query_limit_bytes` | How much memory the requests take whose queries, deletions, or changes of rules wait for others. Past the limit, `nova_waiting_queries_refused_total` grows and they get `MEMORY_LIMIT`. Send fewer at once, or shorter ones |
| `nova_waiting_bytes` of `nova_max_waiting_bytes` | How much clients still have to read. The limit is [a sixteenth of the memory](#queries-at-once), at most 128 MiB, and less while memory is short |
| `nova_answers_without_room_total` | Answers wait for other clients, so queries take longer. Clients read too slowly, or ask for too much at once |
| `nova_answers_refused_total` | Answers waited for as long as `client_idle_timeout_ms`, or less while memory is short, and were given up: the query got `MEMORY_LIMIT`, or the connection was closed |
| `nova_request_buffer_bytes` of `nova_request_buffer_limit_bytes` | How much memory is reserved for requests that have only partly arrived, and for those that wait to be stored. Past the limit, connections with a request of more than 8 KiB wait for others before Nova reads the rest. Send smaller requests, or fewer at once |
| `nova_request_buffers_closed_total` | Clients began a long request and didn't send the rest for as long as `client_idle_timeout_ms`, or less while memory is short, although others needed the memory. They got `MEMORY_LIMIT`, and their connection was closed. The same happens without an answer to a client that has sent many requests at once and takes less than 16 MiB of their answers within `client_idle_timeout_ms` |
| `nova_http_body_bytes` of `nova_http_body_limit_bytes` | How much memory [requests over HTTP](HTTP.md#memory-for-requests) hold, for the `part` `bodies` and for the `points` in them. Each has its own limit, which is less while memory is short |
| `nova_http_bodies_without_room_total` | Requests over HTTP wait for others. Send fewer at once, or smaller ones, and always with `Content-Length` |
| `nova_http_bodies_refused_total` | Requests over HTTP waited longer than `query_timeout_ms` and got the status 503. Prometheus sends them again, and other programs should too |
| `nova_http_bodies_too_slow_total` | Bodies of requests over HTTP held their memory for as long as `client_idle_timeout_ms`, or less while memory is short, and hadn't arrived completely although other requests waited for room. They got the status 503 with the code `MEMORY_LIMIT` |

`/status` has the same in the lines `connections`, `connections_over_limit`, `answers_waiting`,
`request_buffers`, and `http_bodies`. For [users](#users) with limits of their own, there is the same by `user`.

### Replicas and load balancers

A load balancer can send reads to replicas and take out those that `/ready` calls not ready. With `max_replica_lag_ms`,
that includes a replica that is further behind its primary than this many milliseconds.

**Set it to 1000 or more.** While nothing is written, a replica that is up to date is still up to a second behind,
because its primary says where it is once a second. With a lower number, `/ready` answers 503 for part of each second,
and the load balancer takes the replica out and puts it back again and again. `check-config` warns about such a number.

A replica that is ready can still lack the latest writes. [What a client sees on a
replica](COMMANDS.md#what-a-client-sees-on-a-replica) says what to expect, and how to read a write of your own.

### An old primary after a takeover

With `failover = "on"`, an old primary that comes back follows the new one by itself. After a crash or a cut network,
it almost always had writes that the new primary lacks, since with the fast durability a primary confirms before a
replica has a write. It then:

- writes them to a file in `replaced/` of its data directory, such as `replaced/3-20261216T104500Z.changes`.
  `nova-server changes <file>` prints them as commands. Nova never sends them again, and never deletes the file: only
  you do, once you have decided which to send again.
- gets a **full copy** of the new primary's data, puts it in place, and starts again by itself.

**The copy needs room for a second copy of the data**, beside the first, which goes only once the copy is in place.
Its check restores it next to the data, with segments that are second names (hard links) of the copy's own files, so
that only its small files take room once more. A file system without hard links needs room for the copy twice, and
so does the copy after one that failed its check because the disk was full. If the check of that copy fails for the same
reason, the replica waits a minute before the next one, doubling up to an hour, and then asks again.
Without that room, nothing is written: `REPLICA` shows `copy_needs_bytes` and `copy_free_bytes`, `/status` shows
`copy_waits_for_room`, and the server asks again after a minute, then after two, up to once an hour, or as soon as the
disk has the room. Until then the stream has one server with data fewer. A server whose disk is more than about half
full can't follow by itself after such a takeover.

**`replica-copies/` in the data directory belongs to Nova.** A primary makes the copies for its replicas there, and
deletes those that it doesn't need anymore. Don't keep anything of your own in it.

**A copy is checked before it takes the place of the data**, at the start that puts it in place. One that fails the
check, for example because the replica's disk damaged it after it arrived, is deleted, and the replica keeps its data
and its place in the stream, answers reads, and gets a new copy from its primary. It waits a minute before it joins
again, then two, up to an hour for each copy in a row that failed. Meanwhile `REPLICA` shows `copy_failed_checks` and
`copy_next_try_ms`, `/status` shows `copy_failed_check` with the reason and the time of the next try, the metric
`nova_replication_failed_copies` counts them, and after a minute the replica's problem says that it doesn't follow and
why. Its lag isn't known while it doesn't hear from its primary, and its votes go by the age of its data, as for any
replica that doesn't follow. A copy that is put in place ends the count. A copy that can't be checked only because the
disk is full isn't counted: the replica asks for the next one as soon as the disk has room for it.

If its logs no longer have all of its own writes, it can't keep them, and it stays replaced: `REPLICA` shows
`rejoin_failing=CHANGES_LOST`, and `/status` says why. Keep its data directory if the writes matter, and start a
replica with an empty one. `/status` counts the files in `replaced/` as `replaced_changes`; `replaced_restored` counts
files whose changes are part of the data again, which nobody needs to send.

Without automatic failover, a primary that stopped while a replica took over comes back refusing writes, with
`handover=waiting` in `REPLICA`, since it can't know whether the replica did. It goes on as the primary once that
replica follows it again, and steps aside once the replica, as the new primary, calls it, which a new primary does with
pauses that grow from a second to a minute. A primary that stopped before it began to hand over comes back as the
primary and refuses that call. If the replica was forced meanwhile, both accept writes until a person sends `REPLICA OF
<new primary>` to the old one; the new primary shows that as the problem [two servers accept
writes](guides/problems/two-primaries.md). If neither can happen, `/status` says what a person can do: `REPLICA OF <new
primary>`, or `REPLICA PROMOTE FORCE` if no other server took over. It never accepts writes only because time has
passed.

### Disk space

Nova looks at the free space of its disk every second. Alert on `nova_disk_low`, which is 1 below a limit:

| Setting | Default | Below it | `nova_disk_low` |
| --- | --- | --- | --- |
| `warn_free_disk_bytes` | 5 GiB, but at most 15% of the disk | A warning in the log and in `/status` | `{limit="warning"}` |
| `min_free_disk_bytes` | 512 MiB, but at most 5% of the disk | **Writes are refused** with `DISK_FULL` | `{limit="minimum"}` |

Both end once there is a quarter more space than the limit. Set one to 0 to turn it off.

**While writes are refused, reads go on and nothing is lost that was confirmed.** Expired data is still deleted, so a
server with a [retention](#data-expiry) can recover by itself, as long as clients keep trying to write. Nova uses the
rest of the space for that. Once the disk fills up, it also keeps a file `RESERVE` of up to 64 MiB, which it deletes
when there is no space left at all.

To make room:

- Set a shorter [retention](#data-expiry), or [delete points](COMMANDS.md#deleting-points). Both work on a full disk.
- Delete files that don't belong to Nova. **Don't delete files from the data directory.**

A file of Nova's is removed at once if none of its points is needed anymore. If some are, it has to be written again
without the others, which takes as much space as it has now, for a while. That can use half of what is left below
`min_free_disk_bytes`, so up to 256 MiB by default. With less, deleted points are hidden but still take up space. If
less than half of a file was deleted, it can also take a day. Merging needs up to 4 GiB above the limit, and otherwise
waits. `/status` says if something waits for room. A merge that waits tries again a minute later, or within a second
once there is room.

**On macOS, the last 2 to 40 MB of a disk can't be used**, although the system reports them as free. This was measured on
APFS disks of 67 MB to 429 GB. `RESERVE` is larger than that: 5% of the disk, at most 64 MiB. Once the disk is full, all
of these then work: storing the list of files, moving points from memory to disk, removing expired or deleted files, and
starting the server again. This can't be promised if another program takes the space before Nova does.

### Open files

Each connection needs a file handle, and each query at once up to 17, for the files that it reads. Nova keeps 256 more
for everything else, such as its log, merges, and copies for replicas. With the default 10,000 connections and 15 queries
at once, that is 10,511.

At startup, Nova raises its limit for open files to that number. If the system doesn't allow it (`ulimit -n`, or
`LimitNOFILE` for systemd), Nova allows fewer connections, and the log says how many. There are two ways to get more:
raise the system's limit, or lower `max_concurrent_queries`. Nova starts with any limit, but if it is too low for even one
connection next to the queries and Nova's own files, many queries at once can fail with `Too many open files`.

## Backups

A server can copy its database while it is in use. Name a directory for this, if possible on **another disk**, since a
backup on the same one is lost with it:

```bash
mkdir -p /backups/nova
nova-server --backup-dir /backups/nova
nova-cli BACKUP START
```

The directory has to exist, so that nothing is written to the wrong disk when the right one is away. The server starts
without it as well, with a warning. Each database needs a directory of its own.

**As a [service](#as-a-service),** Nova may only write in `/var/lib/nova`, so the directory needs three things. It has
to belong to the user `nova`:

```sh
sudo install -d -o nova -g nova -m 700 /backups/nova
sudo systemctl edit nova-server
```

The editor that opens gets these lines. The `-` lets Nova start while the directory is away:

```ini
[Service]
ReadWritePaths=-/backups/nova
```

And `/etc/nova/nova.toml` gets `backup_dir = "/backups/nova"`. Then run `sudo systemctl restart nova-server`, and make a
first backup, since `check-config` doesn't notice if one of the three is missing. A directory under `/home` doesn't
work, because the service can't see it.

[`BACKUP START`](COMMANDS.md#backups) answers once the backup is complete, which can take hours for a large database.
Writes and queries go on meanwhile. Nova only starts a backup if there is enough space, and gives it up rather than let a
disk run full. A backup that isn't complete has a name that ends with `.partial`, and the next one removes it.

**While a primary makes a copy for a replica, the backup waits for it,** and starts once the copy is made. If you give
no name, the backup is named after the time of your command, not after its start. It has everything that was confirmed
before it started, so after a wait it has more than its name says. Nova refuses a name that is taken, or a backup that
can't fit, before the wait, and checks both again after it.

**A backup goes on when its client goes away, also one that still waits.** So a lost connection or `Ctrl+C` in
`nova-cli` doesn't end it, and until it has ended, another `BACKUP START` is refused with `BACKUP_RUNNING`. `BACKUP
STATUS` shows whether it waits or runs, and how it ended. No command cancels it, but stopping the server gives it up.

**A backup doesn't have your settings, passwords, and certificates.** Save these separately. It isn't encrypted
either, so protect it like the database.

### Every night

With this script, `cron` makes a backup every night and keeps those of the last 7 days. Nova itself never deletes a
backup. Save it as `nova-backup`:

```bash
#!/bin/sh
set -eu
backups=/backups/nova
# This ends the script unless the backup is complete and without damage. So the last good one is never deleted.
/usr/local/bin/nova-cli BACKUP START > /dev/null
find "$backups" -mindepth 1 -maxdepth 1 -type d -name '20*T*Z' -mtime +7 -exec rm -r {} +
```

Put it in place, and open the timetable of the user that the backups belong to, which is `nova` for a service:

```sh
sudo install -m 755 nova-backup /usr/local/bin/nova-backup
sudo crontab -u nova -e
```

This line runs it every night at 2:15. Leave out the variable if Nova has no password:

```text
15 2 * * * NOVA_PASSWORD_FILE=/etc/nova/password /usr/local/bin/nova-backup
```

The user has to be able to read that file. Run it once by hand to see whether it works: `sudo -u nova
NOVA_PASSWORD_FILE=/etc/nova/password /usr/local/bin/nova-backup`. `cron` doesn't look in `/usr/local/bin` by itself,
hence the whole paths.

| Exit status | Meaning |
| --- | --- |
| 0 | The backup is complete and has no damage |
| 3 | It is complete, and [something is damaged](#damage-in-a-backup), or it lacks points that the server couldn't read |
| 1 | There is no backup, or the connection was lost. Then `BACKUP STATUS` shows how it ended |

Backups that stop working are rarely noticed. So **alert on `nova_backup_last_success_timestamp_seconds`**, the time
of the newest complete backup, for example if it is more than 36 hours ago. `/status` shows it too, and why the last
one failed.

With [Docker](../README.md#with-docker), make a directory that the user 65532 can write to, such as with
`sudo install -d -o 65532 -g 65532 -m 700 /backups/nova`. Add these entries to
`compose.yaml`:

```yaml
    environment:
      NOVA_BACKUP_DIR: /backups
    volumes:
      - /backups/nova:/backups
```

In the script, the command is then `docker compose exec -T nova nova-cli BACKUP START`, after a `cd` to where
`compose.yaml` is. Put its line into the timetable of root, with `sudo crontab -e`. It needs no password, since the
container has it.

### Restoring a backup

A backup is only good if it can be restored, so check one from time to time, above all after copying it elsewhere:

```bash
nova-server check-backup /backups/nova/2026-12-14T021500Z
```

This reads every byte, and shows when the backup was made and what is in it. If it has no limits although you set
some, or no points, something was wrong with the database before.

To restore it, stop the server and choose a data directory that is empty or doesn't exist. Use the settings of the
server:

```bash
nova-server restore /backups/nova/2026-12-14T021500Z --data-dir ./nova-data-restored
nova-server --data-dir ./nova-data-restored
```

**As a service,** put the old data directory aside, and restore as the user `nova` into its place:

```sh
sudo systemctl stop nova-server
sudo mv /var/lib/nova /var/lib/nova-old
sudo install -d -o nova -g nova -m 700 /var/lib/nova
sudo -u nova /usr/local/bin/nova-server restore /backups/nova/2026-12-14T021500Z \
  --config /etc/nova/nova.toml --data-dir /var/lib/nova
sudo systemctl start nova-server
```

**With Docker,** restore into a new volume, so that the old one stays. In `compose.yaml`, write `data-restored:/data` in
place of `data:/data`, and add `data-restored:` below `data:` at the end of the file. Then, where the backup is
`/backups/nova/2026-12-14T021500Z` outside of the container:

```sh
docker compose down
docker compose run --rm nova restore /backups/2026-12-14T021500Z
docker compose up --detach --wait
```

**With replicas,** a restored database begins a history of its own, so the others can't go on with their data.
[Two servers that take over from each other](guides/pairs.md#restore-a-backup) start again together. Without automatic
failover, restore on the primary, and start each replica with an empty data directory: it gets a copy.
[Kubernetes](../deploy/kubernetes/README.md#restore-one) has steps of its own.

This checks the backup first, and never changes it. Keep the old data directory until you know that everything is
there. If the restore is interrupted, the server refuses the new directory. Delete it, and start again.

**Everything that was changed after the backup is as before,** unless you [restore to a chosen
moment](#restoring-to-a-chosen-moment) with an archive of logs. Writes since then are missing. Points that were
[deleted](COMMANDS.md#deleting-points) are back, and limits that were shortened have their old length. If a law
demands that some data is deleted:

- write down each deletion outside of the database,
- repeat them before clients can connect to a restored server,
- and don't keep backups for longer than you need, because the points also stay in those.

**Points that have expired aren't restored,** and the command says how many that were. The [default
limit](#data-expiry) is the one that the server had when the backup was made, unless you set `retention`. To get back
points that expired because of a limit that was too short, use `restore --keep-expired`. They stay hidden, and the
server deletes them 10 minutes after its start, so follow what the command prints: set a longer `retention` before the
start, or other rules right after it.

### Damage in a backup

While Nova copies a block of points, it compares the checksum. A block that is damaged in the database is copied as it
is, so that a failing disk never leaves you without any backup. `nova-cli` then exits with 3 and warns.

1. **Keep your older backups.** They may have the damaged blocks intact.
2. Find out why the disk damaged them, before it goes on.
3. Either restore an older backup, or stop the server and [repair](#repairing-damaged-segments) the database, which
   shows what is lost.

If the index of a segment is damaged, Nova uses [its copy](#repairing-damaged-segments). If that is damaged too, the points in
the segment can't be read anymore once the server has stopped, although everything still works. `nova-cli` and `/status`
say so. The backup has the index intact, because the server has it in memory. **Don't stop the server before you have
checked this backup.** Then restore it.

A file that the server can't read at all, not even from memory, can't be in a backup either. The backup has notes
instead that say which series and times it held. `nova-cli` says how many segments the backup lacks, and exits with 3,
as `/status` warns. **Keep your older backups** then too, since they may have these points. `check-backup` and
`restore` show how many notes there are, and exit with 3 if any note says that whole segments or series are missing,
also one that the database brought along from an earlier restore. Queries of the restored database say which points
they lack, as those of the server did. A replica that gets its copy from such a server says the same. Earlier versions
of Nova refuse such a backup as one of a newer version.

If a backup was damaged later, it isn't restored, and nothing is written. The message names the files. Try another one.
If it is the only one, `nova-server restore --allow-damage` restores what is left:

- A segment with damaged blocks is copied as it is. Run `nova-server repair` before you start the server: it says
  which series and times are affected, and leaves them out.
- A segment that can't be opened is left out. Nothing says which series it had, so queries of every series say that
  they may lack points.
- If `RULES` or `DESCRIPTIONS` is damaged, add `--without RULES` or `--without DESCRIPTIONS` to restore without the
  limits in it, and without the rollups if it is `RULES`. Rules from one series into another (`TS.CREATERULE`) are in
  `RULES` too: their values stay as series, but nothing calculates them anymore, and the default limit applies to them.
  No point is left out then because it has expired. Set the limits again before the server deletes points by the
  default limit.
- If `DELETIONS` is damaged, the backup is still refused, since deleted points would be visible again.

It exits with 3. The [record of commands](#who-did-what) gets a line with the options, and what the restored database
lacks, such as `restore /backups/nova/2026-12-14T021500Z --allow-damage --without RULES: lacks 1 segment copied with
damage, RULES`.

### Restoring to a chosen moment

A backup alone brings back the database of the night before. With an **archive of logs**, a restore can go on from
there to any moment since, such as the second before a mistake. Set it before you need it:

```toml
# nova.toml
log_archive_max_bytes = "20GiB"
```

The server then keeps its logs in `kept-logs/` in the data directory once their points are in segments, up to this many
bytes, and deletes the oldest beyond it. Choose enough for the time between two backups and some more: a database that
writes 1 GiB of logs a day needs 2 GiB for backups every night. `/status` shows how much they take
(`kept_log_file_bytes`). When the disk runs short, kept logs go first, the oldest first, before writes are refused. Only
backups made after the archive was turned on can be restored with it.

**Archived logs never change** once they are there, so any tool, such as `rsync`, can copy them elsewhere while the
server runs. **An archive on the same disk doesn't help when the disk dies.** Copy it away as you copy backups.

**Turning the archive off** (`0`) keeps the logs that are there, since a setting can be lost by accident, and backups of
their time can still be restored with them. The server says at its start how much they take, and `/status` shows it as
`kept_log_file_bytes`. They go when space runs short, the oldest first, or once a new archive reaches its limit.

#### A DELETE by mistake

Someone deleted `cpu.usage` on 14 December at about 14:00, and the nightly backup is from 02:15 that day.

1. **Find the moment in the record of commands.** `AUDIT` shows each `DELETE` with its time:

   ```text
   nova-cli AUDIT
   ```

   ```text
   time                         user  address   result  command
   2026-12-14 13:59:12.408 UTC  anna  10.0.0.7  OK      DELETE cpu.usage ALL
   ```

   With [`audit_file`](#who-did-what), the record outlives a restart, and `grep DELETE /var/log/nova/audit.json` finds it
   too. Take a moment a little before it, here 13:59:11.

2. **Stop the server.** The restore reads the old data directory and takes its lock, so it refuses while the server runs
   there. It never changes anything in it. A copy that can't be written, such as a mounted snapshot, is read without a
   lock if it has no lock file. If the lock file is there but this user can't read it, the restore refuses and names
   the user who can.

3. **Restore the backup and the logs after it, up to that moment,** into a new directory, with the settings of the
   server:

   ```bash
   nova-server restore /backups/nova/2026-12-14T021500Z --logs ./nova-data --until 2026-12-14T13:59:11Z \
     --data-dir ./nova-data-restored
   ```

   ```text
   Carried out     41,736,012 changes from the logs, as a replica would
   Stopped at      12:81234, which --until-position 12:81234 reaches again
   Between marks   2026-12-14 13:59:11 UTC and 2026-12-14 13:59:12 UTC, 1000 ms apart. Writes between them may be from
                   either side of the moment
   To be sure      that nothing after 2026-12-14 13:59:11 UTC is in it, restore with --until-position 12:80770, in front
                   of that mark
   ```

   The restore carries out every change after the backup, in order, as a replica would: writes, and also deletions and
   changed limits. That takes about as long as a replica that catches up.

   **Compare the second time of "Between marks" with the time of the mistake.** The restore has every write up to the
   first mark after the moment, so if that time is later than the mistake, the mistake may be in it: with marks at
   13:59:11 and 13:59:14 on a slow disk that was still synchronizing other writes, `--until 13:59:11` can bring back the
   `DELETE` of 13:59:12. Then restore again into
   an empty directory, with the `--until-position` of the line "To be sure", or with a moment at or before the first of
   the two times.

4. **Check it, then start the server there.** Queries show `cpu.usage` as it was. Writes after the moment are missing: everything after
   13:59:11 isn't in the restored database. To keep them, [export](COMMANDS.md#import-and-export) them from the old
   database first, or copy only `cpu.usage` back from the restored one.

Keep the old data directory until you know that everything is there.

#### How exact it is

Logs have **marks** with the time, written after the log was synchronized, in front of the next writes. A restore with
`--until` stops in front of the first mark that is later than the moment, and never in the middle of a write. Writes
between the last mark before the moment and the first one after it may be from either side of it.

**Marks are usually a second apart, but that is no promise.** While writes come, the log is synchronized at least once in
`max_unsynced_ms` with `durability = fast`, and after every commit with the other modes. On a slow or failing disk they
can be further apart, and so are the places where a restore can stop. That is why it always prints the distance.

- **Without `--until`,** the restore goes to the end of the logs, the last intact write. This is what to use after the
  loss of the disk with the segments, if the logs are elsewhere.
- **A moment after the last mark** is the end of the logs, if the live log of the old directory is there and intact. The
  restore then says when the last write was.
- **`--until-position LOG:BYTE`** stops at an exact place that an earlier restore printed, such as to restore once more
  to the same place.
- **What it restores reaches up to the first mark after the moment,** so it can have writes from a little after it, as
  far as the distance of the marks. The line "To be sure" names the place in front of the last mark before the moment:
  `--until-position` there has nothing from after it.
- **A new log begins with a mark,** written before any change goes into it, so a restore tells on which side of a
  moment its first change is. A log that begins after a failed synchronization of the one before has none: its first
  change has no mark in front of it, and a restore can't tell on which side of a moment it is until the next mark.
- **If the clock went back or jumped,** the first mark later than the moment still ends it, but that can be well before
  the moment, so it may restore less. The restore warns when marks after the place where it stopped went back or jumped
  by more than a minute.

It refuses, and writes nothing, if the backup was made without the archive, if a log that it needs was deleted to make
room or belongs to another database, or if a log is damaged before the moment. The message names the last moment that
can be reached. A restored database has a history of its own: replicas of the old server get a copy from it.

### Other ways to copy a database

| Way | Is it safe? |
| --- | --- |
| Stop the server and copy the whole data directory | Yes |
| A snapshot of the file system, of the whole data directory at one moment | Yes. It is the same as after a loss of power |
| `cp`, `tar`, or `rsync` while the server runs | **No.** Files are replaced meanwhile, so the copy can miss points, or not open at all |
| [`EXPORT`](COMMANDS.md#import-and-export) | For a part of the data. It has only points, and no limits or deletions |

If a backup fails with `BACKUP_FAILED`, the server can't move points from memory to the disk. The database is then only
complete together with its logs, so stop the server and copy the whole directory. If that is a full disk, [make
room](#disk-space) first.

[RFC 0020](rfcs/0020-backup-and-restore.md) has the details.

## A damaged log

Nova always starts by itself. Before it confirms a write, the write is in a log, and the log notes from time to time how
much of it is on the disk. At the start, Nova reads every log that isn't in segments yet:

- **Damage after the last synchronization**, as a loss of power leaves it: these writes were never on the disk. Nova cuts
  them off and goes on. With `group` and `always`, none of them was confirmed. The log has a warning about it, and
  `nova_log_cut_bytes_total` counts the bytes.
- **Damage in a part that was on the disk**, or a log that a later one replaced and that isn't complete: writes can be
  missing. Nova reads every intact write, also those after the damage, keeps the log as it is, and goes on with a new
  one. If a damaged write had replaced an earlier value, the earlier value is visible again.
- **A missing log**, while later ones are there: the writes in it are lost. Nova goes on with the others.

In the last two cases, the log of Nova has an error, `/status` lists the log with what is missing among its problems,
and `nova_damaged_logs` is 1 or more, so alert on it. Nova keeps a damaged log next to a note with the same name and
`.damage` at the end. Once its points are in segments, the log itself is renamed to `.damaged-1`. `nova_damaged_log_file_bytes`
is the size of these files. Delete the note and the files when nobody needs them anymore. If the disk gets so full that
writes are refused, Nova deletes the oldest of them by itself, with a warning in its log.

A log that a newer version of Nova wrote is the one exception: Nova doesn't start with it, and changes nothing. Start
that newer version instead.

### Looking at a log

`repair` shows what is damaged in the logs, and what can be recovered. Nova does all of this by itself at the start, so
nobody needs to run it. Stop the server first:

```bash
nova-server repair --data-dir ./nova-data
```

This changes nothing. `--apply` writes a new log with every intact write, including those after the damage. The
original log is kept next to it as `nova.wal.damaged-1`, so a repair needs enough free space for a second copy of the
log. The command exits with 0 if the log is intact or was repaired, 2 if it found damage or records from a newer version
and left them in place, and 1 on errors.

**Records from a newer version.** The check also lists records that only a newer version of Nova can read. `--apply` then
changes no log and exits with 1. If a newer version has used this database, repair it with that one. To leave these
records out as well, read the list first, which shows everything that would be dropped:

```bash
nova-server repair --data-dir ./nova-data --apply --drop-unknown-records
```

This also keeps the original log, so nothing is lost for good. Nova never does this by itself.

**A damaged start.** A log begins with what Nova needs to read the rest, twice. If one of the two is damaged, the repair loses
nothing. If both are, nothing in this log can be read, and you need a backup.

Logs of earlier versions have no such start, but the first start of this version replaces them. If the beginning is so damaged that it's unclear which kind of log it is,
`--apply` changes nothing either. If an earlier version of Nova wrote this log, look at what it has like this:

```bash
nova-server repair --data-dir ./nova-data --assume-log-format earlier
```

For any other log, use `current` and not `earlier`. Then add `--apply`. With the wrong format, the result would be wrong too,
but the original is kept in any case.

## Repairing damaged segments

The commands here are for the user that runs Nova. [As a service](#as-a-service), write `sudo -u nova` in front, and
[with Docker](#with-docker) `docker compose run --rm nova` in place of `nova-server`.

**Each segment, one of the compressed files that points move to from memory, has a copy of its index next to it:**
`<number>.index`, which is much smaller. If the start or the index of a segment is damaged, or the file was cut short,
Nova reads the index from the copy and goes on. The log says so. Only blocks that are damaged themselves are lost then.
The copy is removed together with its segment. After each start, Nova compares every copy with its segment in the
background. One that is missing, as with segments of earlier versions, damaged, or of another segment is written again;
the log names the damaged ones, and `nova_index_copies_repaired_total` counts them. While the disk is short of space,
none are written; Nova tries again every hour. If the index in the segment itself is damaged, nothing touches the copy.

**A segment that is missing, or can't be read even with the copy of its index, doesn't stop the start.** It keeps its
place, and the log names it. Reads that may need its points go on without them: if the copy of its index can still be
read, only those of the series and times it holds lack something. Otherwise nothing says which series the segment had,
so every answer about its time may lack something, also of series that Nova doesn't know anymore. Nova knows that time
from the small file `TIMES`. If that is lost too, it is every answer. Answers [say so](COMMANDS.md#queries). Writes go
on. Nova tries the file again after 10 seconds, after a minute, and then every hour, so a disk that comes late after a
restart costs nothing. Until then, everything goes on around it: only expired points that may be newer values of points
in the segment stay on disk, and so do the points of rollups' sources in later segments. Once all points of the segment
would have expired, Nova stops looking for it. `/status` shows `segments_unusable` and a
[problem](guides/problems/segments-missing.md), and `/metrics` has `nova_unusable_segments`. If the file is gone for
good, restore it from a backup.

**A damaged block of points doesn't stop reads either.** A read that finds one reads it again at once, after asking the
system to forget its cached copy, because the damage may have been in memory or in the cache. If it is still damaged,
the read goes on without its points, and the log names the series, the times and the file. Nova reads the block again
after a second and after ten more. If it is still damaged then, Nova writes a note about it to the file `GAPS` in the
data directory, and from then on the database needs that file to open. Notes are checked again at each start and once a
day, and the note of a block that can be read again goes. A restored database can also have notes about segments that
its backup lacked. Such a note ends once its points would have expired, or `DELETE` covers all of its time, and the log
says so. One that doesn't say when its points were [never ends by
itself](rfcs/0020-backup-and-restore.md#when-notes-end). `/status` shows `gaps` and `points_missing`, and `/metrics`
has `nova_gaps`, `nova_points_missing`, and `nova_reads_repeated_total`, which counts blocks that were read again. A
block that reads well the second time points to memory or a disk that isn't reliable.

The same command finds and repairs damaged blocks for good. Stop the server first:

```bash
nova-server repair --data-dir ./nova-data
```

A segment is made of blocks, each with up to 4,096 points of one series. The command reads every block and lists the
damaged ones, with the series, the number of points, and the time from the first to the last of them:

```text
Segments        2, of which 1 damaged
Intact          9999 points

Segment         ./nova-data/segments/00000000000000000002.seg
Intact          4999 points in 4 of 5 blocks
Damaged         1 block. This is lost:
  cpu{host="web-01"}
    3 points from 1700000000000 to 1700000020000 (bytes 12 to 55: checksum mismatch)
    Older segments have 1 value from 1700000010000 to 1700000010000. What the lost points had
    replaced becomes visible again:
      1700000010000 41.5
```

This changes no data. Add `--apply` to write a new segment without the damaged blocks. **The points in those blocks
are lost**, so restore a backup instead if you have a recent one. What else to know before using it:

- **Some blocks only have a wrong description.** If the points of a block are intact, but the index is wrong about
  them, such as about their number or the largest value, the report calls the block `Misdescribed`. Reads can refuse it
  like a damaged one. `--apply` keeps its points and describes them again, so nothing is lost. Only a mistake in Nova
  can cause this, so please report it.
- **Earlier values can come back.** If a point was written twice, an older segment may still hold the first value. It
  becomes visible again if the second one is lost. The report counts these values and shows the first ten for each
  block. It can't tell which of them had really been replaced, and it doesn't look into the logs. A newer value in a
  log stays in use. After the repair, `RANGE` shows every value in that time.
- **Expired points don't count as lost**, since reads don't return them anyway. This uses the stored limits and the
  setting `retention`, so run the command with the same settings as the server. Check the system's clock too: if it is
  ahead, points look expired. If a limit is raised after the repair, earlier values can come back for expired points
  as well.
- **Deleted points stay deleted.** They don't count as lost, and the new segment doesn't have them. The original still
  does.
- **Answers go on saying what was lost.** Before the new segment takes the place of the damaged one, `--apply` writes
  into `GAPS` which series lack points, from when to when, and how many at most. Queries then still say that they are
  incomplete there, and `/status` counts the points in `points_missing`, after restarts, merges, and a backup and its
  restore too. A note goes once all of its points would have expired or clients deleted them, or once you
  [accept the loss](#accepting-a-loss) under the number of the damaged segment. If the repair stops before the new
  segment is in place, the notes of the damaged blocks still count, and the next start forgets the new ones, so
  nothing counts twice. Repeat the repair then.
- **A query that works doesn't show that a block is intact.** Queries such as `SUM` or `MAX` can often use what the file
  says about a block without reading it. Only this command reads every block.
- **There is no way back to an earlier version of Nova after a repair.** `--apply` writes the newest format of segments,
  which earlier versions refuse to open. If you may want to go back, copy the data directory first.
- **Originals are kept** next to the new segments, with `.damaged-1` added to their names. Nova never reads or deletes
  them. Delete them once you don't need them anymore. A repair needs enough free space for a second copy of each
  damaged segment.
- **A damaged index is repaired from its copy.** If the start, the index, or the end of a segment is damaged, or the
  file was cut short, the report says that the copy of the index was read. `--apply` writes the segment again, so that
  it has an intact index of its own.
- **Some damage can't be repaired.** If the copy of the index can't be read either, or the file is missing, nothing
  shows reliably what the segment held. `repair` names the file and changes no segment. Restore it from a backup, or
  [accept the loss](#accepting-a-loss).
- **Not every segment that can't be used is damaged.** `Unreadable` means that the system refused to read the file,
  for example because of missing permissions, and `Newer version` that this version of Nova doesn't know the format.
  In both cases the file may be intact, so **don't replace it with an older backup** before you know the reason.
  `repair` changes no segment then, and exits with 1.
- **Blocks that the disk can't read** count as damaged, with the reason `the disk can't read it`. Such a disk is
  usually failing. If you can, copy the data directory to another one before you repair it.
- **An interrupted repair** can be repeated. Each segment is replaced in one step, after the new one was read back
  as a check. The command names each segment as soon as it is repaired.

Logs and segments are repaired independently, and the exit codes are the same for both. The command locks the data
directory, so it needs permission to write there, and creates the file `nova.lock` if it is missing. The files `RULES`,
`DESCRIPTIONS`, and `DELETIONS` are never changed. If one of them is damaged or missing, the command names it and checks
only the logs, see
[Data expiry](#data-expiry) and [Deleted points](#deleted-points).

### Accepting a loss

Nova waits for a segment that can't be read, and answers say that they may lack its points. A database that was
restored with `--allow-damage` says the same about the segments that the backup lacked, and so does one about the
blocks that [`repair --apply`](#repairing-damaged-segments) left out, under the number of the segment they were in.
All of these end by themselves once the points would have expired, but with the limit `forever` that is never. If no
backup has the points, you can give them up. Stop the server, and let `repair` list what is lost:

```text
Lost segment    17
Reason          segment ./nova-data/segments/00000000000000000017.seg is listed in the manifest but missing
Points          At most:
  cpu{host="web-01"}
    3000 points from 1700000000000 to 1700030000000
```

Then name the segment:

```bash
nova-server repair --data-dir ./nova-data --accept-loss 17
```

This only says what would be given up. With `--apply`, answers no longer say that these points may be missing. What to
know before:

- **Look for the points first.** A backup may have them, and so may the primary, if this server is a replica: a new
  copy from there brings them back. `repair` says so and names the primary.
- **It is for one segment at a time.** The option can be repeated, but there is no word for all of them.
- **Only what is lost can be given up:** the file is missing, or it and the copy of its index are damaged. If the
  system doesn't let Nova read a file, if the disk reports an error, or if a newer version wrote it, the points may be
  intact, and the command refuses.
- **Earlier values can come back,** where the lost points had replaced them, as they already do while Nova waits.
- **What is left of the files is kept,** with `.lost-1` added to their names. Nova never reads or deletes them. If the
  file of the segment turns up later, don't put it back into the directory `segments`, since Nova deletes files there
  that it doesn't use. Keep it elsewhere.
- **There is a record** in the output, and in [`audit_file`](#who-did-what) if it is set.
- An interrupted command can be repeated. Until then, answers go on to say what they may lack.
- Each replica that got the same notes with its copy needs the same step.

A running server takes out a segment whose file stays missing or damaged by itself after
[`give_up_lost_files_days`](#configuration-file), 7 by default, of failed tries, and keeps its files the same way. Its
notes stay then, so answers still say what they lack until you accept the loss as above. A replica holds off, since its
primary may still have the points. See
[segments that can't be read](guides/problems/segments-missing.md#after-a-week).

## Listing segments

With the server stopped, this lists every segment in use, oldest first, with its size, its number of series and
points, and its first and last time. `--series` adds the points, times, and bytes of each series:

```bash
nova-server segments --series --data-dir ./nova-data
```

Where two segments have a point for the same series and time, the one that is listed later is used. The command only
reads the index of each segment, so it is fast but finds only damage to that. It exits with 0, with 2 if a segment
can't be opened, and with 1 on errors.

## Configuration file

Every setting can be in a TOML file, in an environment variable, or in an option:

```toml
# nova.toml
listen = "127.0.0.1:7422"
data_dir = "/var/lib/nova"
retention = "30d"
max_series = 2_000_000
max_memory_bytes = "4GiB"
```

Start the server with `--config nova.toml`, or set `NOVA_CONFIG` to the path. The server creates the directory in
`data_dir` if it is missing, so its user needs to be allowed to do that or to write there.

The names of environment variables and options follow from those in the file: `max_series` is `NOVA_MAX_SERIES` and
`--max-series`. **Options win over environment variables, which win over the file.** In environment variables, `true`
and `false` can also be `1` and `0`, `yes` and `no`, or `on` and `off`. As options, they have no value: `--no-banner`
turns the setting on.

Settings that count bytes can have a unit, in upper or lower case. In a file, they need quotes then. Numbers without a
unit are bytes:

| Unit | Bytes | Unit | Bytes |
| --- | --- | --- | --- |
| `KiB` | 1024 | `KB` | 1000 |
| `MiB` | 1024² = 1,048,576 | `MB` | 1000² = 1,000,000 |
| `GiB` | 1024³ = 1,073,741,824 | `GB` | 1000³ = 1,000,000,000 |

In the configuration of Redis, `1gb` is what Nova calls `1GiB`, and `1g` is what Nova calls `1GB`. Nova doesn't accept a
single letter.

`~/` at the start of a path stands for the home directory of the user that runs the server. Other names after `~`, as in
`~nova/data`, have no special meaning. Nova didn't know `~` before and created a directory with that name in the
directory it was started in. If it finds one, it doesn't start, so that nobody uses an empty database by mistake. Rename
the directory, or write `./~/` to use it.

| Setting | Default | Values | Meaning |
| --- | --- | --- | --- |
| `listen` | `127.0.0.1:7422` | a host and a port, such as 127.0.0.1:7422 | Address on which Nova accepts connections that aren't encrypted, or off if there is only tls_listen |
| `data_dir` | `./nova-data` | a path | Directory containing durable Nova data |
| `backup_dir` | not set | a path | Directory in which `BACKUP START` makes backups. It must exist, and should be on another disk than the data. Off by default |
| `audit_memory_bytes` | `1MiB` | a whole number of at least 65536, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Memory for the record of administrative commands and refused logins that `AUDIT` shows, in bytes. The oldest entries make room for new ones |
| `audit_file` | not set | a path | File that also gets a line for each administrative command, before its client has the answer. It can't be in the data directory. Off by default |
| `audit_file_bytes` | `64MiB` | a whole number of at least 65536, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Maximum size of the file in audit_file, in bytes. It is then renamed to end with `.1`, in place of an earlier one, and a new one begun |
| `status_listen` | not set | a host and a port, such as 127.0.0.1:7422 | Address on which Nova answers HTTP requests for /health, /ready, /metrics, and /status. Off by default. If there is a password and other machines can reach it, the last two need a user with the right to read |
| `http_listen` | not set | a host and a port, such as 127.0.0.1:7422 | Address on which Nova accepts points and queries over HTTP, such as 127.0.0.1:7424. Off by default |
| `http_max_body_bytes` | `4MiB` | a whole number of at least 1024, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Maximum size of one HTTP request that writes points, in bytes |
| `password_file` | not set | a path | File that contains the password which clients need. Without one, Nova only accepts connections from this machine. It can also be in the environment variable `NOVA_PASSWORD`, but not in an option, since other users of the machine can see those |
| `users_file` | not set | a path | File with users that have passwords of their own, and each of the rights read, write, admin, and replicate only if they need it. `nova-server password --user <name> --rights <rights>` prints what belongs there |
| `allow_without_password` | `false` | true or false | Let everyone who can connect read and change all data |
| `tls_listen` | not set | a host and a port, such as 127.0.0.1:7422 | Address on which Nova accepts encrypted connections, such as 0.0.0.0:7425. Off by default. It needs a certificate |
| `tls_cert_file` | not set | a path | File with the certificate of this server and those that it was issued with, as PEM |
| `tls_key_file` | not set | a path | File with the key that belongs to the certificate, as PEM without a passphrase |
| `http_tls` | `false` | true or false | Only accept encrypted connections on the address in http_listen, with the same certificate |
| `status_tls` | `false` | true or false | Only accept encrypted connections on the address in status_listen, with the same certificate |
| `status_allow_without_password` | `false` | true or false | Let everyone who can connect to the address in status_listen read /metrics and /status, although there is a password |
| `durability` | `fast` | always, group, or fast | When writes are acknowledged: after a disk synchronization each (always), after one that they share (group), or before (fast, the default). With fast, losing power loses the acknowledged writes of the last moments, as with Redis; if only Nova ends, none are lost |
| `max_unsynced_ms` | `1000` | a whole number of at least 1 | How far back the writes can go that are lost with the power if the durability is fast, in milliseconds |
| `retention` | `forever` | forever, or a positive whole number with a unit: ms, s, m, h, d, w, or y | How long points are kept, counted from their timestamps, such as 12h, 30d, or 1y. The units are ms, s, m, h, d, w, and y. The default is forever, or in a restored database the limit that it had before. The command RETENTION sets other limits for some series |
| `expiry_delay_ms` | `600000` | a whole number | Expired points are never returned, but only deleted once the clock and the limits haven't been changed for this long, in milliseconds. Until then, a mistake can be undone |
| `warn_free_disk_bytes` | `automatic` | a whole number, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Free bytes on the disk below which Nova warns, or 0 for no warning. The default is 5 GiB, but at most 15% of the disk |
| `min_free_disk_bytes` | `automatic` | a whole number, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Free bytes on the disk below which writes are refused with DISK_FULL, or 0 for no limit. The default is 512 MiB, but at most 5% of the disk |
| `max_connections` | `10000` | a whole number of at least 1 | Maximum number of concurrently active TCP connections. Each needs an open file, so Nova raises its limit for open files if it is lower, or allows fewer connections if the system doesn't let it |
| `max_request_bytes` | `256KiB` | a whole number of at least 5, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Maximum accepted request line length, in bytes |
| `client_idle_timeout_ms` | `60000` | a whole number | How long a client can be idle before its connection can be closed to make room for another, and how long it can take no response data, in milliseconds |
| `max_series` | `1000000` | a whole number of at least 1 | Maximum number of series. Writes that would create more are refused |
| `max_series_per_metric` | `100000` | a whole number of at least 1 | Maximum number of series with the same metric name |
| `max_values_per_label` | `100000` | a whole number of at least 1 | Maximum number of distinct values of one label name |
| `max_memory_bytes` | `2GiB` | a whole number of at least 1, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Approximate bytes of memory for points and series. Writes wait for points to move to disk when it is reached. If it isn't set, Nova uses less on Linux if a quarter of the memory is less |
| `max_segment_points` | `1000000` | a whole number of at least 1 | Points after which a memory segment moves to disk |
| `max_segment_bytes` | `64MiB` | a whole number of at least 1, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Bytes after which a memory segment moves to disk |
| `max_segment_age_ms` | `10000` | a whole number | How long the first point of a memory segment can wait before the segment moves to disk, in milliseconds. With 0, it waits until the segment is full |
| `max_concurrent_queries` | `automatic` | a whole number of at least 1 | Maximum number of queries that run at once. Others wait. The default is one less than the number of cores, but at least 4, and not more than can share an eighth of the memory |
| `max_query_series` | `10000` | a whole number of at least 1 | Maximum number of series one query can select |
| `max_query_scanned_points` | `50000000` | a whole number of at least 1 | Maximum number of points one query can read |
| `max_query_result_points` | `1000000` | a whole number of at least 1 | Maximum number of points one query can return |
| `max_query_memory_bytes` | `256MiB` | a whole number of at least 1, also with a unit: KiB, MiB, GiB, KB, MB, or GB | Approximate bytes of memory one query can use. If it isn't set, Nova uses less on Linux if a thirty-second of the memory is less |
| `query_timeout_ms` | `30000` | a whole number of at least 1 | Maximum time one query can run, and the maximum time it can wait to start, in milliseconds |
| `incomplete_answers` | `answer` | answer or refuse | What a query answers if points that it needs can't be read: what there is, and what is missing (answer, the default), or the error INCOMPLETE (refuse) |
| `give_up_lost_files_days` | `7` | a whole number | After how many days of failed tries Nova gives up a segment whose file is missing or damaged, as nova-server repair --accept-loss would, while answers go on saying which points they lack. Only the hours in which the server ran and tried count, also across restarts. 0 never gives up. See docs/guides/problems/segments-missing.md |
| `replication` | `false` | true or false | Give changes positions, keep logs for replicas, and let them connect with REPLICATE. Off by default. See docs/rfcs/0021-replication.md |
| `replication_log_bytes` | `automatic` | a whole number, also with a unit: KiB, MiB, GiB, KB, MB, or GB | How many bytes of logs to keep for replicas that were away, once their points are in segments. The default is 4 GiB, but at most a tenth of the disk. With 0, replicas that were away need a new copy |
| `log_archive_max_bytes` | `0` | a whole number, also with a unit: KiB, MiB, GiB, KB, MB, or GB | How many bytes of logs to keep for restores to a chosen moment, once their points are in segments, in kept-logs in the data directory. When space runs short, the oldest go first, before writes are refused. 0, the default, archives none, and leaves those of an earlier archive until space runs short |
| `replica_of` | not set | a host and a port, such as 127.0.0.1:7422 | Address of the primary that this server follows, such as 10.0.0.5:7422. Its host is a name, an IPv4 address, or an IPv6 address in brackets, without white space, control characters, or =. It only counts for an empty data directory: after the first start, the stored role counts |
| `replica_name` | not set | a name, such as db-2 | How the primary shows this replica. The name of the machine by default |
| `max_replica_lag_ms` | `0` | a whole number | How far behind its primary a replica can be, in milliseconds, and still count as ready on /ready. 0, the default, sets no limit. Queries are answered either way |
| `primary_user` | not set | a user name, such as replica | The user as which a replica logs in to its primary. It needs the right replicate |
| `primary_password_file` | not set | a path | A file with the password with which a replica logs in to its primary |
| `primary_tls` | `false` | true or false | Whether a replica encrypts its connection to the primary |
| `primary_tls_ca` | not set | a path | Certificates that a replica trusts for its primary, in PEM. Those of the system by default |
| `primary_allow_unencrypted` | `false` | true or false | Whether a replica may connect without encryption to a primary on another machine. Off by default |
| `failover` | `off` | off, observe, or on | Automatic failover: off, the default; observe, which votes and logs what it would do; or on, which promotes a replica when the primary is gone, and has the old primary follow the new one when it comes back. See docs/rfcs/0026-automatic-failover.md |
| `voters` | not set | a list of hosts and ports, such as ["10.0.0.5:7422", "10.0.0.6:7422", "10.0.0.7:7422"], or with commas between them in an option | The address of every voter for automatic failover, this server included, in the same order on all of them. At least three, such as two servers with data and a witness |
| `failover_lease_ms` | `4000` | a whole number of at least 500 | How long the primary's lease lasts, in milliseconds. Without one, it confirms no writes once failover is on, and the other voters wait a second longer before they choose another primary |
| `max_failover_lag_ms` | `10000` | a whole number of at least 1 | How old a replica's data may be, in milliseconds, and the replica still take over by itself: how far behind its primary it was at its last contact, and how long the primary went on after that, by what the other voters heard, less the second in which a replica hears from its primary. Set on the replica; the voters use the value that it sends. With the fast durability, a replica that keeps up is up to about half of max_unsynced_ms behind, plus one synchronization, so keep it well above that |
| `failover_stall_ms` | `30000` | a whole number of at least 1000 | How long writes may wait for a disk that hangs, in milliseconds, before this server gives up the lease of a primary and stops standing for one. A disk that is full doesn't count |
| `witness` | `false` | true or false | This server only votes for automatic failover, and has no data. It needs a data directory of its own |
| `voters_user` | not set | a user name, such as replica | The user as which a voter logs in to the others. It needs the right replicate |
| `voters_password_file` | not set | a path | A file with the password with which a voter logs in to the others |
| `voters_tls` | `false` | true or false | Whether a voter encrypts its connections to the others |
| `voters_tls_ca` | not set | a path | Certificates that a voter trusts for the others, in PEM. Those of the system by default |
| `voters_allow_unencrypted` | `false` | true or false | Whether a voter may connect without encryption to others on another machine. Off by default |
| `no_banner` | `false` | true or false | Suppress the startup banner |

`NOVA_PASSWORD` can hold the [password](#passwords) itself. It has no setting in the file and no option.

### Queries at once

Every query runs on one core. If `max_concurrent_queries` isn't set, Nova chooses how many run at once:

- One less than the number of cores, so that writes always have one. A limit on the cores of a container counts too.
- But not more than can share an eighth of the memory, if each uses as much as `max_query_memory_bytes` allows. This is the
  memory of the machine, or less if its container or service has a lower limit.
- Never fewer than 4. It also stays 4 on systems other than Linux, where Nova doesn't look up how much memory there is.

If `max_query_memory_bytes` isn't set:

| Cores | Memory | Queries at once | Memory they can use together |
| ---: | ---: | ---: | ---: |
| 4 | 16 GiB | 4 | 1 GiB |
| 16 | 16 GiB | 8 | 2 GiB |
| 16 | 64 GiB | 15 | 3.75 GiB |
| 64 | 1 GiB | 4 | 128 MiB |
| 64 | 64 GiB | 32 | 8 GiB |

The system reports slightly less memory than a machine has, so the number can be one lower. A query counts each list it
makes before it makes it, also the list of the series it finds, so one that selects too many series for its memory is
refused with `MEMORY_LIMIT` before it takes that memory. The text of an answer counts toward `max_query_memory_bytes` too, so a query is refused with `MEMORY_LIMIT` if its answer doesn't fit. What the client
asked for doesn't count toward it while the query runs. That is at most the largest request, as Nova keeps it, times the
number of queries that run at once.

**On a machine or in a container with little memory, Nova lowers the limits for memory by itself**, unless they are
set. This is the memory of the machine, or of its container or service if that has a lower limit:

- `max_memory_bytes` is at most a quarter of it, so 2 GiB from 8 GiB on.
- `max_query_memory_bytes` is at most a thirty-second of it, so 256 MiB from 8 GiB on. The 4 queries that always run at
  once can then use an eighth of the memory together.
- Answers that wait for clients can use a sixteenth of it together, and so can bodies of requests over HTTP with their
  points and the series that recent requests named. That is 128 MiB from 2 GiB on.
- What clients asked for in queries that [wait for others](#queries-at-once) can use a third of what answers can, which
  is a forty-eighth of the memory, and 42 MiB from 2 GiB on. Deletions and changes of rules for retention and rollups
  that wait count there too: two of each run at once. A command that doesn't fit is refused with `MEMORY_LIMIT`. One
  alone always fits.
- Requests of more than 8 KiB that arrive over other connections than HTTP can use as much again, until they are
  complete. Each reserves 64 KiB first, for which there is half of that memory, so about 336 fit at once with 42 MiB. One
  that is longer reserves `max_request_bytes` then, 256 KiB by default. The others wait, and Nova reads on when it is
  their turn. Nothing is refused for that. While others wait, a connection is closed in two cases: its client doesn't
  send the rest of a request within `client_idle_timeout_ms`, or it has sent many requests at once and takes less than
  16 MiB of the answers in that time. **If you raise `max_request_bytes`, fewer long
  requests fit at once**: with 16 MiB, only 2.
- So all of them together use a little more than half of the memory. The rest is for the other parts of the process, the
  system, and other programs.
- Connections come on top of that. Each keeps 8 KiB for what arrives next, so 10,000 of them take about 80 MiB while
  nothing happens. One that creates series can keep about 8 KiB more until it has several to create together. Each can also have up to 64 KiB of answers that its client hasn't taken, before those count toward the
  limit above. That is up to 625 MiB more if none of 10,000 clients reads. On a small machine, lower `max_connections`.
- None of them goes below 16 MiB by itself, and none is ever raised. A number that is set always counts, even if it is
  the default.

| Memory | `max_memory_bytes` | `max_query_memory_bytes` |
| ---: | ---: | ---: |
| 512 MiB | 128 MiB | 16 MiB |
| 1 GiB | 256 MiB | 32 MiB |
| 4 GiB | 1 GiB | 128 MiB |
| 8 GiB or more | 2 GiB | 256 MiB |

On systems other than Linux, Nova doesn't look up how much memory there is, and nothing changes. Set both there if the
machine has less than 8 GiB.

The log says at the start how many queries run at once and why, and which limits for memory Nova lowered. `check-config`
says it too.

### When memory gets short

Other programs can take memory that was free when Nova started. On Linux, Nova looks four times a second at how much
memory is left for it, in its container or group of processes and on the machine, and at how long programs wait for
memory. From that it chooses a level, and uses less at each one:

| Level | Starts when | What Nova does | What clients see |
| --- | --- | --- | --- |
| 0 | | Uses the limits from the start | Nothing |
| 1 | Less than 35% of the memory is left | Answers that wait for clients get half the memory, and so do queries that wait for others and [requests over HTTP](HTTP.md#memory-for-requests) | A large answer or a request over HTTP can wait longer for room, and fail with `MEMORY_LIMIT` |
| 2 | Less than a fifth is left, or programs wait for memory more than a tenth of the time | Half as many queries run at once, each with half of `max_query_memory_bytes`. Answers, queries that wait, and requests over HTTP get a quarter of the memory. No series are created. Requests longer than 64 KiB are refused, except over HTTP | Large queries wait longer, and can fail with `MEMORY_LIMIT` where they worked before. Writes to existing series work. A write that would create a series gets `MEMORY_SHORT`, and a longer request `REQUEST_TOO_LARGE` |
| 3 | Less than a tenth is left, all programs wait for memory more than 5% of the time, or the container ran out of memory | A quarter as many queries run at once, but at least one, each with a quarter of the memory. Moves the points in memory to disk at once, if writing them fits in `max_memory_bytes`. Every 5 seconds, stops the query that holds the most memory, if it holds more than a quarter of `max_query_memory_bytes`. Closes the connection of a client that takes none of its answers for 5 seconds while others wait for room | That query gets `MEMORY_LIMIT`. Writes to existing series still work, but can wait for the disk |

Queries give up memory first. Points keep theirs at every level, so writes go on as before: points move to disk when
a segment is full, as usual, and at level 3 at once. Writing a segment, and merging segments, takes about 400 bytes for
each series in it until it is done. `nova_memory_bytes` includes that, but writes don't wait for it, because merges are
what makes room for them when series fill the memory. It also includes points and indexes that have left for the disk
or a merge while a query still reads them, until that query ends.

Files that the kernel can drop at once count as left, since they would only fill the memory up otherwise. Levels start
early, so that Nova has time to free memory before the container's limit.

A level starts at once. It ends after 30 calm seconds, one level at a time, and Nova then uses more again, up to the
limits from the start. None of this changes the log or what a confirmed write means, so no confirmed write is lost.
Nobody has to do anything: the log says when a level starts and ends, `/status` shows it as `memory_level`, and the
metric `nova_memory_level` has the level.

On Linux without control groups or without pressure information, Nova goes by what the machine has left. On other
systems, it stays at level 0 and keeps the limits from the start.

On Linux, the server keeps its memory with jemalloc, which is built into it. Each thread takes small blocks from a
cache of its own, and threads spread over four arenas, so writes from many connections rarely wait for each other.
A thread of jemalloc gives pages that Nova freed back to the system after about a second, also while no requests come.
jemalloc would otherwise keep them for 10 seconds, in four arenas for each processor, and with 1 GiB that memory was
enough for the kernel to stop Nova. On other systems, the server uses the system's allocator. The log says at start which one keeps the memory, and
`/status` shows it as `memory_allocator`, with what jemalloc keeps as `memory_allocator_bytes`:

- allocated: in blocks that Nova uses now;
- active: in pages that hold those blocks, which is more by the free room between them;
- resident: in pages from the system, with freed pages that weren't given back yet.

The metrics `nova_allocator_allocated_bytes`, `nova_allocator_active_bytes`, `nova_allocator_resident_bytes` and
`nova_allocator_retained_bytes` say the same. Active well above allocated means memory is split into small free
pieces. Resident well above active means freed pages are still to go back.

On arm64, the server is built for pages of 64 KiB, the largest that arm64 systems use, because jemalloc doesn't start
on a system whose pages are larger than those it was built for. So the same program runs on systems with 4 KiB pages,
such as most Ubuntu and Debian installations and Amazon's Graviton machines, and on those with 64 KiB pages, such as
the 64 KiB kernels of Red Hat Enterprise Linux. On a system with 4 KiB pages, jemalloc then takes and gives back memory in steps of 64 KiB, which can
leave more memory resident than with 4 KiB pages.

### On a machine with 1 GiB

Nova runs on a machine or in a container with 1 GiB of memory, with nothing to set. Every pull request is tested that
way: Nova runs in a container with 1 GiB and no swap, next to another program that takes up to 700 MiB of it, while
clients write, create series and query. The test fails if the kernel stops Nova, if a confirmed write is missing, or
if a read of the last 10 minutes isn't answered.

**What Nova does by itself.** On Linux:

- It lowers its limits to fit: 256 MiB for series and points (`max_memory_bytes`), 32 MiB for each query, 4 queries at
  once, 64 MiB for answers that wait for clients, and 64 MiB for bodies of requests over HTTP. That is 512 MiB, half
  of the memory. Queries that wait for others and requests that have only partly arrived can use about 21 MiB each on
  top of that.
- It gives the pages that it freed back to the system, with a thread of jemalloc.
- It watches how much memory is left and goes up the levels as other programs take memory, and down again when they
  give it back.

In eight runs of the test, Nova itself mostly used about 230 MiB, and 390 MiB at most, while `memory_bytes` mostly said
120 to 150 MiB. The rest is the program, its threads, queries, and memory that was freed but is kept for later. So
[plan for twice `max_memory_bytes`](guides/capacity.md#memory), 512 MiB here.

**What gets refused first**, as memory gets short, always with a code. The connection stays open, except after
`REQUEST_TOO_LARGE`:

1. Large answers and requests over HTTP wait longer for room, and can get `MEMORY_LIMIT` (level 1). Over HTTP, it comes
   with the status 503, after which Prometheus sends the same again.
2. Queries over many points get `MEMORY_LIMIT`, writes that would create a series get `MEMORY_SHORT`, and
   requests longer than 64 KiB get `REQUEST_TOO_LARGE`, except over HTTP (level 2).
3. A query or read that needs more than a quarter of `max_query_memory_bytes`, 8 MiB with 1 GiB or about 200,000
   points of one series, gets `MEMORY_LIMIT`. One that started earlier and holds more than that is stopped with
   `MEMORY_LIMIT`, the largest every 5 seconds (level 3). Only a client that takes none of its answers for 5 seconds
   loses its connection.

Writes to series that exist are never refused for memory, and neither are reads of recent points, such as a dashboard
makes. Once memory is back, the levels go down one at a time after 30 calm seconds, and what was refused works again.

**What to look at.** `/status` on the status address shows:

- `memory_level`: `no` while memory is plentiful, and what Nova does about it at the other levels. The metric
  `nova_memory_level` has the number.
- `memory_bytes`: what Nova counts, and `max_memory_bytes`.
- `memory_allocator`: `jemalloc 5.4.0 (background_thread:true,dirty_decay_ms:1000,narenas:4); a thread of its own
  gives freed pages back` on Linux, and
  `memory_allocator_bytes` with what it keeps.
- `series` and `queries_running`, each with its limit.

The metrics are `nova_memory_level`, `nova_memory_bytes` and `nova_memory_limit_bytes`. The log says at the start which
limits Nova lowered and how many queries run at once, and when each level starts and ends.

If `nova_memory_level` stays above 0 for a long time, or new series are refused, the machine needs more memory, or fewer
other programs on it.

### Mistakes in settings

**Mistakes are found at the start:**

- A value that can't work stops the server before it opens the database. The error names every such setting, where it
  is set, and what it can be. Names that don't exist stop it too, if they are in the file or in an option.
- 0 doesn't mean that there is no limit, as it does in some programs. It is only accepted where it has a use: with 0 for
  `expiry_delay_ms`, expired points are deleted without a delay. `warn_free_disk_bytes` and
  `min_free_disk_bytes` turn off the warning and the limit with 0. With 0 for `client_idle_timeout_ms`, a client that waits
  can lose its connection to another at once. With 0 for `max_segment_age_ms`, points stay in memory until a segment is
  full.
- The log has a warning for numbers that are so low that they probably aren't meant, such as `1MiB` for
  `max_memory_bytes`, and for environment variables that start with `NOVA_` but have no effect, such as `NOVA_MAX_SERIE`.
- Neither shows the value of an environment variable, because it could be a password.

Check the settings without starting the server, for example before you restart it with a new file:

```bash
nova-server check-config --config nova.toml
```

This does everything that the server does before it opens the database, such as reading the password and looking up the
addresses. So run it on the same machine, as the same user, and with the same environment variables. It changes nothing,
also works while the server runs, and doesn't look at the database or at whether an address is in use. It also says how
many [queries run at once](#queries-at-once). It exits with 0 if the settings are valid, even if there are warnings, and
with 1 if not. Options can be before or after the word `check-config`.
