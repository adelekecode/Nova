# Changelog

What changed for people who use or operate Nova. [How entries are written](docs/policies/releases.md#changelog).

## Unreleased

Nova has not had a release yet.

### Added

- **Restore to a moment: `nova-server restore <backup> --logs <old data directory> --until <time>`.** With
  `log_archive_max_bytes`, the server keeps its logs in `kept-logs/` after their points are in segments, up to that many
  bytes. A restore then carries out every change after the backup, as a replica would, up to the moment, a place that a
  restore printed (`--until-position`), or the end of the logs. It refuses, and writes nothing, if a log is missing,
  damaged or of another history, and names the last moment that it can reach. It says between which marks it stopped,
  and the place in front of the last mark before the moment, which has nothing from after it. The restored database
  begins a history of its own. [Restoring to a chosen moment](docs/OPERATIONS.md#restoring-to-a-chosen-moment)
- **A replica keeps the points that a copy from its primary lacks.** Before a copy that it needs goes in place, the
  replica writes its points in the series and times that the copy's notes say the primary can't read to
  `replaced/copy-<time>.changes`.
  `REPLICA` and `/status` name the file as `copy_lacked`, and `nova-server changes` prints it.
- **A replica that its primary refuses with `DIVERGED` goes on by itself.** It writes the changes that only it has to a
  file in `replaced/`, gets a new copy, and follows again, at most once a day. `REPLICA` and `/status` name the file,
  and `nova-server changes` prints it. A replica of another database stays refused, with its data untouched.
- **`/metrics` and `/status` show when limits hold clients up.** `nova_max_connections` and `nova_max_waiting_bytes`
  stand next to `nova_connections` and the new `nova_waiting_bytes`. Counters tell how often a connection was refused or
  closed to make room for another, and how often an answer found no room or was given up, for all clients and for
  each user with a limit. The memory for requests over HTTP has the same, and `nova_http_body_bytes` now tells bodies
  and points apart by `part`. The alert for too many connections follows the limit by itself now.
- **Requests that have only partly arrived share a limit for their memory**, a forty-eighth of the memory and at most
  42 MiB. Beyond it, connections with a request of more than 8 KiB wait for their turn, and `nova_request_buffer_bytes`
  shows how much is in use.
- **Deletions that wait are carried out together, and two changes of rules for retention and rollups run at once.**
  Others wait for their turn, so many of them no longer hold up queries, and deletions that wait for the disk don't hold
  up a shorter retention.
- **Deletions get room as soon as half of any limit on them is reached.** Until now, only the number of all deletions
  counted, so those with `MATCHING` or regular expressions could reach their lower limits and be refused for up to a
  day. A refused deletion is told after about how many seconds to try again. If it is refused because points can't be
  moved to disk, the code is now `CHECKPOINT_FAILED` instead of `DELETION_LIMIT`.
- **Metrics show the limits next to what they limit**, as they are now: how many queries may run and what each may use,
  which are less while memory is short, how much of the log is kept for replicas, also if Nova chose it, how many series
  there may be, and how far behind a synchronization, a replica, and one that takes over may be. The alert for a replica
  that is behind follows `max_failover_lag_ms` by itself now.
  [What each one tells](docs/OPERATIONS.md#clients-held-up-by-a-limit)
- **`INFO` tells whether something is missing.** `segments_unusable`, `gaps`, `points_missing`, and `damaged_logs` have
  the same names as on `/status`, and are 0 while the database is whole. A program that is connected anyway no longer
  needs the HTTP address for that. [What they mean](docs/COMMANDS.md#what-is-missing-in-info)
- **`/status` says when `replica_of` names another server than the stored role.** After a takeover or `REPLICA
  PROMOTE`, the settings of the new primary still name the old one, which is right: `replica_of` counts only for an empty
  data directory. `replica_of_setting` says what the server does instead. On a primary, nothing has to be done after a
  takeover, and the guide to pairs says what to do if it should be a replica; a replica that follows another server is
  told how `REPLICA OF` would make it follow the named one. It is information, not a problem.
- **`EXPLAIN DELETE` says what a deletion does to rollups.** `periods_removed` counts the periods that it covers
  whole, whose values go, and `periods_recalculated` those that it covers in part, which are calculated again, also for
  rules into another series. They are counted from the times alone, without reading points.
  [Commands](docs/COMMANDS.md#seeing-what-a-command-would-remove)
- **`nova-server restore --allow-damage` restores what is left of a backup that was damaged since it was made.** It
  copies damaged segments as they are for `repair`, leaves out those that can't be opened with notes that queries
  report, and with `--without RULES` or `--without DESCRIPTIONS` restores without a damaged file of limits, keeping
  every point. A damaged `DELETIONS` is still refused, so that deleted points never come back.
- **Limits for each user.** In `users_file`, `max_connections` limits how many connections a user may have at once, and
  `max_waiting_bytes` how much memory answers may take that its clients haven't read. Both are off unless they are set.
  A login past `max_connections` is refused with `USER_CONNECTION_LIMIT`, counted, and on record, and the connections
  that are there go on. `/status` and `/metrics` show both for each user that has one.
  [Users](docs/OPERATIONS.md#users)
- **Users for some metrics only.** A user with `metrics = ["team_a_*"]` in `users_file` may only use those metrics, in
  every protocol. Another name is refused with `NOPERM`, which says the same whether the metric exists. Lists, counts,
  `TS.MGET`, `TS.MRANGE`, and PromQL find only series of those metrics, as if there were no others, and `INFO`,
  `RETENTION`, `ROLLUP`, and `TS.INFO` leave out the rest. Rollups made of others' points are as if they weren't
  there. Such users can't have `admin` or `replicate`. [Users](docs/OPERATIONS.md#users), and
  [a guide](docs/guides/teams.md) for sharing a server between teams.
- **Upgrades have rules, a guide, and a command.** [RFC 0023](docs/rfcs/0023-upgrades.md) is accepted: every version
  opens the files of every release before it, and before 1.0, going back after an upgrade means restoring the backup
  from before it. A data directory can have a file `NEEDS` with the lowest version that reads it. A version that is
  older refuses to open it, or to restore a backup with such a note, with `NEEDS_NEWER_VERSION`, and changes nothing. A
  missing or damaged note never stops a start, and the builds of today write none. `nova-server migrate` shows what it
  would do to bring every file to the newest format, and does it with `--apply`: it moves the points of the logs to
  segments and writes older segments again, one at a time, with the same points. It stops before the limit of free disk
  space, can be interrupted and run again, and changes nothing if a file is damaged. Nobody has to run it.
  `tests/databases` holds databases made by earlier versions, which a test opens and compares, and
  [a guide](docs/guides/upgrades.md) says how to upgrade and go back.
- **`/status` and `/metrics` show how much merging waits.** `nova_merges_waiting` is the number of merges that would run
  one after the other if no new segments came, and `nova_merge_waiting_bytes` what they would read. Numbers that keep
  rising mean that merging doesn't keep up with the writes.
  [Metrics](docs/rfcs/0006-health-and-metrics.md)
- **`TS.CREATERULE` and `TS.DELETERULE`** keep one value per period of a series in another one, with `avg`, `sum`,
  `min`, `max` or `count`, as a rollup that `ROLLUP` lists under the name of the destination. `TS.RANGE`, `TS.GET` and
  `TS.MGET` show each period of the destination once the source has a later point, and with `LATEST` the period so
  far. The first value is that of the first period after the newest point of the source. The destination may only
  have older points, and only Nova writes it while the rule is there. Other aggregators and an `alignTimestamp` other
  than 0 are refused as not supported.
- **`TS.INFO`** shows the count, the first and last timestamps, the retention, the labels and the rules of a series.
- **A query can read a rollup by its name**, such as `QUERY cpu:1m{region="eu"} … AVG EVERY 3600000 BY host`, with
  `MIN`, `MAX`, `SUM`, `COUNT` and `AVG`. The periods that the rollup doesn't have yet are calculated from the points,
  so nothing is missing or late, and the answer is what the same query over the points returns, except that a period
  counts as a whole if it starts in the range. Points, `FIRST`, `LAST`, `RATE` and functions that the rollup doesn't
  keep are refused with `NOT_IN_ROLLUP`, and an `EVERY` that isn't a multiple of the width with `INVALID_BUCKET`.
  Writes to the name of a rollup without a colon, as `AS` can give it, are refused with `ROLLUP_OUTPUT` now too.
  [Rollups](docs/COMMANDS.md#rollups)
- **You can see what a command would remove before you send it.** `EXPLAIN` in front of `DELETE`, `RETENTION SET` or
  `RETENTION REMOVE` counts the series, points, files and bytes concerned, and changes nothing. `EXPLAIN MERGE` shows which
  merges wait.
  [How to read it](docs/COMMANDS.md#seeing-what-a-command-would-remove)
- **Nova records who carried out administrative commands.** `AUDIT` shows who deleted points or changed rules, when, from
  where and with which result, and which logins and commands were refused, without passwords or values. Each is a line in
  the log too, and in a file of its own with `audit_file`. [How to use it](docs/OPERATIONS.md#who-did-what),
  [RFC 0027](docs/rfcs/0027-previews-and-record.md)
- **It is written down what stays the same.** Programs that work with one version of Nova go on working for a promised
  time, and [the policy](docs/COMPATIBILITY.md) says for how long, what the numbers of versions mean, and how you hear
  that something goes away. A test compares 109 answers of the protocol, and CI fails if one of them changes.
- **`HELLO` says what a server can do.** It answers with the version of Nova, the versions of Nova's protocol that the
  server speaks, and the names of its features, such as `backup` and `rollups`, so that a client can ask before it uses
  something. `HELLO 1` also chooses the version, and one that the server doesn't speak is refused with
  `PROTOCOL_VERSION`. For Redis clients, the answer to `HELLO` has two new entries, `nova_protocol` and `nova_features`.
  `nova-client` asks when it connects, and if a server lacks something, the new error `MissingFeature` names it. In
  `nova-cli`, a note says so, and `DOCTOR` shows the versions of both and whether one is too old for the other.
  The packages for Python and Node.js have `hello()` and the error `MissingFeature`.
  [What a server can do](docs/COMMANDS.md#asking-what-a-server-can-do), [RFC 0022](docs/rfcs/0022-protocol-versions.md)
- **A server can follow another one as a replica.** With `replication = true` on the primary, a server with
  `replica_of` and an empty data directory takes every change from it over the usual address, keeps up as writes come
  in, and catches up after it was away. When the primary no longer has the logs that a replica needs, it sends a copy of
  the whole database, made as a backup is, and the replica puts it in place of its data and starts again by itself.
  Replication can be turned on for a database that has data already: its replicas start with such a copy. A
  replica answers reads and refuses writes with `READ_ONLY`. It logs in as a user with the new right `replicate`.
  Deletions, retention limits, rollups and created series reach replicas too, in their place among the writes. A replica gets rollup values from its primary and removes old points by the primary's clock, so both keep the same data. Both sides show how far a replica is behind, in changes and in seconds, in `/metrics` and `/status`, and with `max_replica_lag_ms` a replica that is too far behind answers 503 on `/ready`. `REPLICA` shows the role of a server and its replicas, and `REPLICA PROMOTE` makes a replica the primary: the primary hands over its last changes first, so no write is lost, and refuses writes from then on. When the primary is gone, `REPLICA PROMOTE FORCE` promotes the replica with what it has. Replication is off by default and changes nothing for a single server. **Automatic failover:** with `failover = "on"` and the same `voters` on three servers, or two and a small witness (`witness = true`), the voters confirm the primary's lease and make a replica the primary within about 5 seconds when the old one is gone. The primary confirms writes only while a majority confirms it, so one that is cut off stops with `NO_MAJORITY`, and one whose disk has kept writes waiting for 30 seconds (`failover_stall_ms`) gives up its lease; other replicas follow the new primary by themselves, and the old one refuses writes with `REPLACED` when it comes back. `REPLICA PROMOTE` asks the voters then, after the primary hands over its last changes. If a majority of the voters is lost for good, `REPLICA PROMOTE ALONE` makes a replica the primary without them, or lets a primary write again, and keeps failover off on that server. `REPLICA OF <address>` makes a replica follow another primary, or an old primary a replica of the new one, from where it is when the other server has every change of this one. Otherwise it writes the changes that only this server has to a file of their own in `replaced/`, says how many there are and over which time, and gets a new copy; `nova-server changes <file>` prints them as commands, so that you can decide which to send again. If its logs lack some of them, it answers `CHANGES_LOST` and changes nothing. A replica whose clock differs from the primary's by more than a minute, or whose default `retention` differs, doesn't stand for an election, since it would delete points by them; `REPLICA` shows `fits_primary=false`, and `REPLICA PROMOTE` still promotes it but answers with what differs. `failover = "observe"` only logs what it would do. `REPLICA`, `/status` and the new `nova_failover_*` metrics show the term, the lease, and the voters that can be reached, and `/ready?role=primary` answers 200 only on the primary that may write.
  [RFC 0021](docs/rfcs/0021-replication.md), [RFC 0026](docs/rfcs/0026-automatic-failover.md)
- **The documentation says what a client sees on a replica**: the primary shows a write at once, a replica a little
  later and in the primary's order, and Nova has nothing like Redis's `WAIT` yet. `check-config` warns about a
  `max_replica_lag_ms` below 1000, at which an up-to-date replica comes and goes on `/ready`. Over Redis, `HELLO`
  shows the role as `master` or `replica`, and `INFO` has a section `# Replication` with `role`, and on a replica
  `master_host` and `master_port`, by which clients such as Lettuce find the primary. It said `master` on every server before.
  [What a client sees](docs/COMMANDS.md#what-a-client-sees-on-a-replica)
- **nova-cli knows `REPLICA`**: it completes and explains it, and says what to do after `READ_ONLY`, `NO_MAJORITY`,
  `WITNESS` and `REPLACED`. A `REPLICA PROMOTE` or `REPLICA OF` whose answer was lost isn't sent again.
- **Nova's own clients keep writing while another server takes over.** After `READ_ONLY`, `REPLACED` or `NO_MAJORITY`,
  the Python and Node.js writers keep the points and send them again on a new connection, so that an address that
  follows the primary reaches the new one. `nova-client` does the same for up to 10 seconds, after `NO_MAJORITY` only
  with `repeat_writes`. After `NO_MAJORITY` their errors say that the points may have been stored, and
  `is_uncertain()` is true. In Node.js, the code of `READONLY` is `READ_ONLY`, as in the rest of Nova.
  [Clients and replicas](clients/README.md#replicas)
- **Files for Kubernetes**: plain manifests and a small Helm chart, for one server and for a primary with replicas. A
  replica is promoted by hand, since automatic failover is off in them. A test follows
  their guide on a cluster of one machine.
  [How to use them](deploy/kubernetes/README.md)
- **The server always starts by itself after losing power, also with a damaged or missing log.** It cuts off what was
  never on the disk, reads every intact write of a damaged log, keeps that log as it is, and goes on. `/status`,
  `nova_damaged_logs`, and the log of Nova say what can be missing. Only a log of a newer version stops it.
  [What it does](docs/OPERATIONS.md#a-damaged-log)
- **A segment whose start or index is damaged can still be read.** Each segment has a copy of its index in a small file
  next to it, which Nova uses if the one in the segment is damaged or the file was cut short. Only blocks that are
  damaged themselves are lost then. Segments of earlier versions get their copy in the background. `nova-server repair`
  says when a segment's copy was read, and `--apply` writes the segment again with an intact index. After each start,
  Nova looks in the background whether each copy is still right, and writes a damaged one again from its segment.
- **PromQL says where the values of a rollup are.** A query with the name of a rollup, such as `cpu:1m`, finds nothing,
  because only `QUERY` reads rollups so. The answer now has a warning with the names that exist, such as `cpu:1m:max`.
- **The server starts even if a segment is missing or can't be read.** Reads that may need its points go on without
  them, and everything else works. Nova tries the file again after 10 seconds, after a minute, and then every hour.
  `/metrics` has `nova_unusable_segments`.
- **If a segment and the copy of its index are both lost, only answers about its time say that they lack points,** and
  no longer all answers. Nova keeps the first and last timestamp of each segment in a small new file, `TIMES`. Notes in
  backups have these times too, so they end once the points would have expired.
- **What an interrupted backup left is removed again** if it already had notes about missing points or a note of the
  version that it needs. Such a directory stayed until someone removed it.
- **A running server gives up a segment whose file stays missing or damaged after 7 days of failed tries,** as
  `repair --accept-loss` would, while answers and `INFO` go on saying which points are missing. Only the hours in which
  it ran and tried count, also across restarts, and not while the disk seems at fault. `/status` and the log name the
  file and the time from the first hour, and the log again once a day. The files are kept with `.lost-1` added to their
  names, and the record of administrative commands names them. A replica holds off, since its primary may still have
  the points, and a promoted one still waits a day. A replica asks its primary for a new copy once a segment has failed
  for an hour, at most once a day, keeps its own data until the copy is complete, and can be promoted meanwhile. It
  drops a copy whose notes say that it lacks points which the replica still has, and then asks again after a week.
  `give_up_lost_files_days` changes the number of days, and 0 never gives up. `/metrics` has
  `nova_segments_given_up_total`, `nova_segments_to_give_up`, and `nova_give_up_hours_left`. While a copy comes,
  `REPLICA` and `/status` leave out `behind_changes` and show the copy's bytes so far and in all, as `/metrics` does
  with `nova_replication_copy_received_bytes` and `nova_replication_copy_bytes`.
- **`nova-server repair --accept-loss <segment>` gives up points that are lost for good,** so that answers no longer
  say that they may be missing. `repair` lists what is lost, with the numbers. It refuses a segment whose points may be
  intact, says first if a new copy from the primary has them, and keeps what is left of the files.
- **Merging, expiry, and deletions go on while a segment can't be read.** Until now, older segments weren't merged, no
  points left the disk, and deletions waited, so the disk could fill up. Only expired points that may be newer values of
  points in the lost segment stay, and the deletions that concern it. Once all of its points would have expired, Nova
  stops looking for it, also if only their times are known.
- **A damaged block no longer fails reads.** Nova reads it again at once, without the system's cached copy, and if it
  is still damaged, reads go on without its points. A block that stays damaged gets a note in the new file `GAPS`,
  which is checked again at each start and once a day. `/metrics` has `nova_gaps`, `nova_points_missing`, and
  `nova_reads_repeated_total`.
- **Answers say which points they lack.** If points that a query needs can't be read, the answer of `QUERY` ends with
  `INCOMPLETE` and the series and times, `/v1/query` has the field `incomplete`, `nova-cli` shows a line below the
  answer, and the Rust client has `QueryAnswer::incomplete`. Clients of earlier versions refuse such an answer. The
  setting `incomplete_answers = "refuse"` turns these answers into the error `INCOMPLETE`. `EXPLAIN` shows
  `chunks_lost`, and `/metrics` has `nova_incomplete_answers_total`. `TS.RANGE` and `TS.MRANGE` with `AGGREGATION`
  leave out buckets that lack points, rather than answer a sum that is too small. PromQL names them in `warnings`.

- **Nova Console**, a website on which people sign in with GitHub, create a Nova database, send data to it, and look at
  it: in charts, on dashboards, as a table, and live while points arrive. It imports CSV and Excel files, works with
  Grafana, and has an assistant that writes queries from plain words. An answer can have 64 MiB of text, and all answers
  together have a limit for their memory, `ANSWERS_MEMORY_BYTES`. A question to the assistant that failed without being
  too much doesn't count for the person who asked. The history of alerts goes back 30 days, and to 16 MiB for each
  database, or 128 with Pro. A message of an alert whose receiver can't be reached or is busy is sent again for some
  minutes, and the page shows for each whether it arrived. The documentation has a page about alerts, with what a
  webhook gets and how to check its signature, and the form for a webhook links to it. Whoever runs it can have every
  database backed up each night, encrypted. A database that loses its files gets its newest backup back by itself, and
  one that ever had a backup never starts empty unless its owner chooses that. [How to run and host
  it](nova-console/README.md)
- The programs and the container image come with the licenses of everything in them, in `THIRD-PARTY-LICENSES.txt`.
- Errors say what to do instead: how the command is written, which number is wrong, or which setting was probably meant.
  Their codes are the same as before. At a terminal, `nova-cli` also notes what probably isn't meant that way, such as
  times in seconds. [When it does](docs/COMMANDS.md#command-line-client)
- **Backups of a database in use.** Set `backup_dir`, and make one with `BACKUP START`. `nova-server check-backup` says
  whether it can be restored, and `nova-server restore` creates a database from it. Points that had expired stay away.
  [How to make one every night](docs/OPERATIONS.md#backups)
- `nova-server check-config` checks the settings without starting the server.
  [How to use it](docs/OPERATIONS.md#configuration-file)
- Settings that count bytes can have a unit, such as `1GiB`, and paths can start with `~/`.
  [What they mean](docs/OPERATIONS.md#configuration-file)
- **Points can be written and queried over HTTP**, with `curl` or any other program. `http_listen` sets an address for it.
  It is off by default. [How to use it](docs/HTTP.md)
- **Prometheus can send its data to Nova**, with two lines in its configuration. If Nova can't store one of the series, all
  others are stored, and the log of Prometheus says why. [How to set it up](docs/PROMETHEUS.md)
- Queries leave out the notes with which Prometheus says that a series ended. These are values with exactly the bits
  `0x7ff0000000000002`, which can't be written as text.
- **Nova answers PromQL**, in the way in which Grafana asks Prometheus. It understands a part of the language, and refuses
  everything else by name. [What works, and how to use it](docs/PROMQL.md)
- **A password.** Set it with `password_file` or `NOVA_PASSWORD`, and make one with `nova-server password`. Clients log
  in with `AUTH`. Guessing is slowed down for the address that tries. Errors never show the password, even if it was
  given in place of the path of its file. [How to use it](docs/OPERATIONS.md#passwords)
- **Several users with rights of their own**: to read, to write, or to delete and change how long points are kept. Set them
  with `users_file`, and make each with `nova-server password --user <name> --rights <rights>`. Without that file,
  nothing changes. `nova-cli` has `--user`, and the Rust client `Options::user`.
  [How to use it](docs/OPERATIONS.md#users)
- **Encrypted connections**, on an address of their own in `tls_listen`, for Nova's own protocol and Redis clients.
  `http_tls` encrypts HTTP. Nova needs a certificate for that. `nova-cli` has `--tls` and
  `--tls-ca`, and the Rust client `Options::encryption` with the feature `tls`. [How to use it](docs/OPERATIONS.md#encryption)
- Changed passwords, users, and certificates are used without a restart.
  [How it works](docs/OPERATIONS.md#changes-without-a-restart)
- `nova-cli` logs in with a password from `--password-file`, `NOVA_PASSWORD_FILE`, or `NOVA_PASSWORD`, and otherwise
  asks for it. [How it works](docs/COMMANDS.md#passwords)
- Redis clients work with Nova, with versions 2 and 3 of their protocol. They can use all of Nova's commands, and
  the most common time-series commands of Redis, such as `TS.ADD` and `TS.MRANGE`. [REDIS.md](docs/REDIS.md) lists
  these and every difference from Redis.
- Clients can send requests without waiting for the answers to earlier ones. Writes that arrive together wait for
  the disk together, so one connection can write many thousand points per second.
- `LIST METRICS`, `LIST LABELS`, `LIST VALUES <label>`, and `LIST SERIES <selector>` show what is in a database, including
  the labels that were given with `TS.CREATE`. Long lists can be read in parts with `AFTER` and `LIMIT`.
- `TOP METRICS`, `TOP LABELS`, and `TOP VALUES <label>` show what has the most series. `MEMORY` shows how much memory the
  database uses, or a metric or series.
- `QUERY ... FIRST <count>` returns the oldest points of each series.
- Guides for [Python, TypeScript, Go, and Java](clients/README.md), which use the Redis client of each language.
- [A small package for Python](clients/python/package/README.md) on top of redis-py. It writes points in batches, keeps them
  while the server is away, and reads the answers to `QUERY`, `RANGE`, `LIST`, and `RETENTION`. It isn't published yet.
- [A package for Node.js](clients/typescript/package/README.md), for which nobody needs to know a command of Nova or Redis:
  `await nova.write("temperature", { room: "kitchen" }, 21.5)` and
  `await nova.query("temperature").last("24h").average().every("1h")`. It writes in batches, keeps points while the server is away,
  and hands back those that couldn't be stored. It isn't published yet.
- [`nova-client`](crates/client/README.md), a library for Rust programs. It shares connections, divides points
  into batches, has time limits, logs in with a password, and connects again after a restart. A write that may
  have been stored already is only repeated if you allow it.
- [Examples](examples/README.md): sensors in Python, with averages per hour and readings that expire, and request rates
  in Rust.
- Points can expire. `retention` sets how long all points are kept, such as `30d`, and the command
  `RETENTION SET cpu{env="test"} 12h` sets other limits for some series. **Expired points are hidden at once and
  deleted from disk later**, by default not before 10 minutes after the last change (`expiry_delay_ms`). Nothing
  expires unless you set a limit. Metrics, `/status`, and `INFO` show them.
- **Nova notices if the file with these limits, or with the labels and limits that Redis clients gave to series, is lost.**
  It then doesn't start, since it could delete points too early. Restore the file, or give it up with
  `nova-server repair --without`. Once a database has such a file, earlier builds refuse to open it.
  [What to do](docs/OPERATIONS.md#data-expiry)
- `DELETE cpu{host="web-01"} 1700000000000 1700000060000` deletes points, `DELETE ... ALL` a whole series, and
  `DELETE MATCHING cpu{env="test"} ALL` every series that matches. **This can't be undone.** The points are hidden at once
  and gone from disk within 24 hours. With the first deletion, earlier builds refuse to open the database.
  [How to use it](docs/COMMANDS.md#deleting-points)
- Series whose points have all expired no longer count towards the limits on series.
- A `Dockerfile` and a Compose example build and start Nova without Rust. The process doesn't run as
  root, data is kept in a volume, and the port is only open on the local machine.
- Labels: a series is now a metric name with optional labels, such as `cpu{host="web-01"}`. Commands
  and databases without labels work as before. Once labels are written, earlier builds refuse to open the
  database, and **must not be used to repair it**.
- `QUERY` reads or aggregates every series of a metric that matches conditions on labels, such as
  `QUERY cpu{region="lagos"} 0 1800000000000 AVG EVERY 60000 BY host`. `EXPLAIN QUERY` shows what a query
  costs.
- `durability` selects when writes are confirmed: after a disk sync each (`always`), after one that they
  share (`group`), or before it (`fast`, the default, as in Redis). **With `fast`, losing power loses confirmed
  writes**, at most those of one period of `max_unsynced_ms`; if only Nova ends, none are lost. Set
  `durability = "group"` to confirm writes only once they are on disk. The old name `unsafe` still works, with a
  warning. `INFO` and `/status` show the mode. [What each mode promises](docs/OPERATIONS.md#durability)
- Nova warns before its disk is full, below 5 GiB of free space, and **refuses writes with `DISK_FULL` below 512 MiB**.
  Both are less on small disks. Reads go on, and `DELETE` and expiry can still make room then. If a server has that little
  space now, it stops accepting writes after an upgrade. `min_free_disk_bytes = 0` turns this off, and
  `warn_free_disk_bytes` the warning. [What to do then](docs/OPERATIONS.md#disk-space)
- Writes that fail because the disk is full get the error `DISK_FULL` instead of `IO`.
- `status_listen` sets an address that answers HTTP requests for `/health`, `/ready`, `/metrics`, and
  `/status`. It is off by default.
- Limits on queries, set with `max_concurrent_queries`, `max_query_series`, `max_query_scanned_points`,
  `max_query_result_points`, `max_query_memory_bytes`, and `query_timeout_ms`.
- **More queries run at once on servers with more cores.** The default for `max_concurrent_queries` was 4. Now it is one
  less than the number of cores, but at least 4, and not more than can share a quarter of the memory. A number that you set
  still counts. [How it is chosen](docs/OPERATIONS.md#queries-at-once)
- **A machine or container with 1 GiB of memory needs no settings.** On Linux, `max_memory_bytes` is at most a third of
  the memory and `max_query_memory_bytes` at most a sixteenth, unless they are set. The defaults of 2 GiB and 256 MiB are
  never raised. [Details](docs/OPERATIONS.md#queries-at-once)
- Limits on the number of series, set with `max_series`, `max_series_per_metric`, and
  `max_values_per_label`.
- `INFO` reports the number of series and segments, and memory use.
- Points move from memory to compressed files in a `segments` directory, after which their log is
  deleted. A restart only replays what was written since. An existing database is converted when it is
  opened or when memory fills up, and needs no steps. Earlier builds then refuse to open it, and **must
  not be used to repair it**.
- Numbers with a few decimal places, such as 42.7, and counters take less space on disk. Points of sensors and
  prices need about half to a quarter of what they did. Earlier builds still open the database, but **can't read
  such points**. If you may want to go back, copy the data directory before you upgrade.
- Segment files have a new format. It stores each name and label once per file, which makes files with many series or few
  points much smaller, and queries for `SUM`, `AVG`, and `LAST 1` read far fewer points. Existing files stay
  readable and are converted when they are merged. Earlier builds refuse to open the database soon after the upgrade,
  and at once after `nova-server repair --apply`.
  **If you may want to go back, copy the data directory before you upgrade.** The last digits of `SUM` and `AVG` can
  change when points move to disk or files are merged. Stored points never change.
  [How much](docs/COMMANDS.md#queries)
- Small segment files are merged into larger ones in the background, which keeps their number, and the
  memory for their indexes, small.
- `max_segment_points` and `max_segment_bytes` set how much is kept in memory before it is moved.
- A limit on memory, set with `max_memory_bytes`. Writes that reach it wait for points
  to move to disk, and are refused with `MEMORY_LIMIT` if that doesn't free enough.
- A TCP server with a line protocol: `PING`, `WRITE`, `BATCH`, `RANGE`, and `INFO`. A batch is stored
  completely or not at all.
- Writes are in a checksummed log and synchronized to disk before they are acknowledged, and the log is
  replayed on startup. A write that was interrupted by a crash is removed.
- `nova-server repair` reports damage to a stopped server's logs. With `--apply` it keeps every intact
  write and a copy of each original log.
- `nova-server repair` also checks segments. It names the series and times in damaged blocks, and earlier values that
  can become visible again. With `--apply` it writes new segments without those blocks and keeps the originals. Points
  that are intact are kept, even if their description in the file is wrong. Answers and `points_missing` go on saying
  what it left out, after restarts, merges and restores, until those points would have expired, were deleted, or
  the loss is accepted.
  [Repairing damaged segments](docs/OPERATIONS.md#repairing-damaged-segments)
- `nova-server segments` lists a stopped server's segments with their sizes, series, points, and times.
- Writing a timestamp again replaces its value, and points can be written in any order.
- Stable error codes: errors are sent as `ERR <CODE> <message>`.
- Limits on connections, request size, metric names, and idle time.
- Server settings from a TOML file, environment variables, and command-line options, in increasing
  order of precedence.
- `INFO` and the startup banner show the version and commit that the server was built from. Builds
  without a `.git` directory can pass the commit in `NOVA_COMMIT`.
- `nova-cli` has an interactive mode with command history, colors, and tables.
- `nova-cli` completes commands, the words of a query, and the names of metrics, labels, and values with the Tab key,
  and shows what is missing while you type.
- `nova-cli` connects again by itself after the server was restarted or closed an idle connection. A write
  whose answer was lost is reported, and not sent again.
- `nova-cli` shows control characters in answers as symbols in a terminal, gives up connecting after 10 seconds,
  and stores each command in the history before it runs.
- `nova-cli` accepts times relative to now, such as `RANGE cpu -1h now`, and periods such as `EVERY 5m`.
- `nova-cli --json` and `nova-cli --csv` print answers for other programs, and keep numbers exact.
- `nova-cli IMPORT` reads points from CSV, JSON Lines, and the line protocol of InfluxDB, and `nova-cli EXPORT` writes
  CSV and JSON Lines. Numbers stay exact, and memory doesn't grow with the file.
- `nova-cli` exits with status 1 if the server refused a command. Before, it was 0.
- `CHART` in `nova-cli` draws a range of time in the terminal, and `LIVE` the last minutes of a metric again and
  again. `TOP` shows the server, and `LATENCY` how long answers take.
- `nova-bench` measures write throughput and latency. It also keeps several requests in flight, sends `TS.ADD`,
  `PING`, reads of the newest point and of 10,000 points, and new connections, and shows the processor time of each
  request. `--tls-ca` measures encrypted connections.

### Changed

- **Series that are created with the text protocol take less memory.** The value of a label could keep up to twice the
  memory of its text for as long as the series was in use, until the next start. Now it takes what the text needs, as with
  the other ways to write.
- **A start reads each log only once.** It looked for the last command in a second pass over the last log, and with
  replication, it counted changes in a third one. Now it notes both while it reads the points. Only a log that was damaged,
  or that ends with an interrupted write, is read again.
- **A query counts the series it finds before it lists them.** The list of the series that a query selects, what the
  index finds for it, and the entries of what it reads count toward `max_query_memory_bytes` before they are made. So a
  query over more series than its memory allows is refused with `MEMORY_LIMIT` before it takes that memory, and a refused
  query shows that it holds nothing. `max_query_series` stays as it was. [Queries at once](docs/OPERATIONS.md#queries-at-once)
- **The notes of a backup and of a copy for a replica name every block that it lacks.** A block that the disk
  never read while it was copied is noted there, as are those noted before. So a restore says which times are
  missing, and a replica that has these points keeps them. The database notes the block too, as a query does, and
  `/status` shows it. A segment with many such blocks takes one line in the log, with their number and the first.
- **`nova repair` reads a block that the disk can't read again before it counts it as lost**, after pauses of up to
  ten seconds, and says so while it waits. A repair leaves out only what the disk never read. After three segments
  with such a block, blocks of the others are read again only once, without a pause.
- **A backup or a copy of a dying disk waits for seconds, not minutes.** Once three segments had a part that the disk
  never read, parts of the others are read again only once, without a pause, and the log says so once.
- **A block that the disk can't read is read again after a pause that starts at a second and doubles up to an
  hour**, instead of once a day. Once the disk reads it again, its points are back in answers by themselves. Notes of
  blocks whose bytes are damaged are still read again once a day.
- **A merge reads a block again, and sets apart only the segment whose block the disk can't read.** The other
  segments are merged as before. The segment that was set apart answers queries without that block, and is let back
  into merges after a pause that starts at a second and doubles up to an hour, so it is merged without a restart once
  the disk reads it again. `merge_failure` in `/status` names it after a merge fails on it.
- **A backup and a copy for a replica read a block again before they leave it out.** When the disk can't read part of
  a segment, the copy reads it again at once, after a second and after ten more, and leaves out only what never reads.
  It still counts that block in the backup's `damaged_blocks`, and the replica sees it as damaged. After one part that
  never read, others in the same segment are read again only once, so a disk with many bad sectors doesn't hold a copy
  up for minutes.
- **A start makes a key only for series that it doesn't know yet.** A start reads the index of every segment, and most
  of their series are in other segments too. It made a key of each, with a copy of every name and value, and threw
  away all but the first. Now it looks a series up by the names in the file, and makes a key only for a new one. Names
  that a file doesn't have in order are sorted or refused as before. The first segment that a start reads has only new
  series, so the index gets room for all of them at once, as many as it has, instead of growing to it.
  [Capacity](docs/guides/capacity.md)
- **Errors of reads and writes name a file without saying where it is.** When a file can't be read or written, the answer
  has its name and the reason, such as `I/O error on 00000000000000000017.seg: Too many open files`, in every protocol.
  The log has the whole path, at most once a minute for each file, and `left_out` counts the errors in between. Answers to
  commands that need the right `admin`, and `/status`, still have paths. [Error codes](docs/COMMANDS.md#formats-and-limits)
- **Administrative commands of many clients don't wait in line for `audit_file`.** Lines that arrive while the disk
  synchronizes others are written together, with one synchronization instead of one each. As before, a line is on the
  disk before its client has the answer, and the lines keep their order. [Who did what](docs/OPERATIONS.md#who-did-what)
- **Writes go on while a new log begins.** Nova begins a new log when the old one is full, and also for some commands.
  Before, all writes waited until the old log was on the disk. Now the new log takes them meanwhile, so with `fast` they
  don't wait for that. With `always` and `group`, a write is still confirmed only once both logs are durable up to it.
  If the old log can't be synchronized, writes are refused until its points are safe in a segment.
- **Kept logs go before the disk reaches the limit for writes.** Once free space is below halfway from
  `warn_free_disk_bytes` to `min_free_disk_bytes`, the server deletes the oldest logs in `kept-logs/` until it is back
  there, also those kept for replicas on a server without an archive. Before, they went only when writes were about to
  be refused. A replica that was away for long may then need a new copy sooner.
- **On Linux, merges start writing each 512 KiB of a merged file to the disk as soon as it is written.** Before, each 4
  MiB reached the disk at once when it was synchronized, and a synchronization of the log right after it waited for all
  of it. In a model of such a disk, that was up to 34 ms at 125 MB/s and 210 ms at 20 MB/s, for every write with
  `always` or `group` in that moment. What a real Linux disk gains is not measured yet. Nova asks the system with
  `posix_fadvise`, which doesn't wait, and synchronizes every 4 MiB as before. Other systems are unchanged. The guides
  now also say that `group` makes the same promise as `always` and is the better choice on a slow disk.
- **A write that would create a series while the machine is short of memory gets `MEMORY_SHORT`**, and over HTTP the
  status 503 instead of 422, because the same write works once there is memory again. Before, it got
  `SERIES_MEMORY_LIMIT`, which now only says that the series there are fill `max_memory_bytes`. Points of existing series
  are stored as before, also those in the same request over HTTP or from Prometheus.
  [When memory gets short](docs/OPERATIONS.md#when-memory-gets-short)
- **`incomplete_answers = "refuse"` applies to `RANGE` too. Check this before you upgrade if you use the setting.** If
  a point that `RANGE` needs can't be read, it now answers with the error `INCOMPLETE`, as `QUERY`, HTTP, PromQL and
  the `TS` commands do. Before, it left the point out without a word. A series that Nova doesn't know, but that may
  have been in a segment that can't be read, is refused as well, and so is `TS.GET` if a newer point than the one it
  found may be missing. Such answers count in `nova_incomplete_answers_total` with either setting. With `answer`, the
  default, `RANGE` answers as before.
- **Requests over HTTP take less memory while memory is short on the machine**: half at level 1, and a quarter from level 2
  on, as answers do. More of them wait for room then, and get the status 503 with `MEMORY_LIMIT` after
  `query_timeout_ms`, so Prometheus sends them again. [Memory for requests](docs/HTTP.md#memory-for-requests)
- **Addresses of one network share a limit for wrong passwords.** Those with the same first 24 bits, or 48 bits of IPv6,
  can try 100 together, and then ten per second, besides the limit of each address. An address from which a user logged
  in during the last day isn't held up by that, and private addresses have no such limit together.
  [Passwords](docs/OPERATIONS.md#passwords)
- **What Nova makes of a request over HTTP counts as memory from the start**: the parameters of a form as well as their
  text, and the points of a write by how many its text can have. A body gets back the time in which it waited for memory.
- **`audit_file` has to be a file with one name.** Nova doesn't write to one that a hard link gives a second name.
- **With `failover = "on"`, an old primary follows the new one by itself.** Once the voters name the new primary, it
  does what `REPLICA OF` does: with nothing of its own, it goes on where it was; otherwise it writes its own changes to
  a file in `replaced/` and gets a full copy, which is usual after a crash or a cut network, and needs room for a second
  copy of the data. Without the room it writes nothing and says so with `DISK_FULL`. If its logs lack some of its
  changes, it stays replaced for a person, with `rejoin_failing=CHANGES_LOST`. **A server that is replaced when you
  upgrade does this at its first start**, so its own changes are then only in `replaced/`: `nova-server changes <file>`
  lists them. `/status` counts the files there. A replica that waits for a copy can also be promoted with its old data,
  with `REPLICA PROMOTE FORCE` or `ALONE`, and the answer says what it lacks.
  [An old primary after a takeover](docs/OPERATIONS.md#an-old-primary-after-a-takeover)
- **Series can have much longer names and labels.** A series may have 256 labels, and its metric and labels 12,288
  bytes together, where each label counts two more, instead of 32 labels, 64 bytes for a name and 255 for a value.
  Values and names of labels can have any text, also dots and line breaks: `\n`, `\r`, `\t` and `\u{1b}` are new
  escapes, and a name that isn't plain is in quotes, as in `requests{"http route"="/cart"}`, also in `QUERY … BY`.
  Answers and errors write control characters as escapes, so they stay one line. Prometheus, the Python, Node.js and
  Rust clients and `nova-cli` take the same limits; `nova-cli` and the Rust client send batches of up to 96 KiB, and
  `check-config` warns of a `max_request_bytes` below that. **Upgrade replicas before their primary:** a primary
  refuses a replica that can't read its records with `REPLICA_TOO_OLD`, and the replica follows by itself once it is
  upgraded. Earlier builds can't read data with such names, and say that it is from a newer version.
  [Limits](docs/COMMANDS.md#formats-and-limits), [RFC 0016](docs/rfcs/0016-longer-names-and-labels.md)

- **A server whose connections are all taken says so in the words of Redis**, `-ERR max number of clients reached`, in
  place of `ERR TOO_MANY_CONNECTIONS ...`, which libraries for Redis couldn't read. nova-cli and the Rust client still
  show the code, and the Node.js package says that all connections are taken. Update them together with the server: an
  older nova-cli takes the new line for a normal answer. [Codes](docs/COMMANDS.md#formats-and-limits)
- **Aggregations with many buckets per series take a third to half less time.** Past 512 results in a group, the
  results of a series are kept in order and put into the group at once, instead of each being looked up there. On a
  Mac, an average by minute over a million points of one series took 15 ms instead of 23 ms, and 11 ms instead of 20 ms
  where the values don't change. Answers are the same.
- **Reading a block from disk takes 10 to 30% less time.** Queries read its bytes and decode its columns into the
  memory of the blocks they read before, and check that its timestamps ascend eight at a time, which the processor does
  with wide instructions. On a Mac, an hourly maximum over a million points whose values change took 2.7 ms instead of
  3.0 ms, and reading them all 8.7 ms instead of 9.3 ms. Answers are the same.
  [ADR 0003](docs/adr/0003-reading-blocks.md)
- **Aggregations over values that rarely change take a fraction of the time.** A block whose values are stored as
  runs of one value at a regular interval is added up run by run, without unpacking its points, wherever no other
  block overlaps it. On a Mac, an hourly maximum over a million points of one constant series took 0.24 ms instead of
  2.1 ms, and a rate 0.13 ms instead of 8 ms. Answers are the same to the last bit: a sum of a repeated value is
  worked out directly only where no step of adding it one value after the other would round.
  [RFC 0002](docs/rfcs/0002-query-semantics.md#runs)
- **Writes over HTTP take about half the processor time they did.** Nova remembers the series that recent requests
  named, so a name that comes again isn't read, put in order and checked again, and points of one series are found by a
  number rather than by their whole name. Points that come a little late, as they do when several clients write at
  once, go straight between the others. On the machine of the comparison, one server took over 2 million points a
  second where it took 1 million. The series take part of the memory that bodies of requests over HTTP have, a
  sixteenth of it.
- **Points move from memory to disk within 10 seconds**, and not only once a segment is full. A server that gets few
  writes no longer keeps hours of them in memory and in its log, and starts faster after a stop. The new setting
  `max_segment_age_ms` changes the time, and 0 keeps points in memory until a segment is full, as before.
  [Settings](docs/OPERATIONS.md#configuration-file)
- **`TS.GET`, `TS.RANGE` and `TS.MRANGE` write their answers straight from their points**, as `TS.MGET` does,
  without first making a reply for each point. The answers are the same, byte for byte.
- **On Linux, the server keeps its memory with jemalloc**, which is built into it, instead of glibc's allocator with
  two heaps. It has four arenas and gives freed pages back after about a second. Writes from many connections no longer wait for the heaps' locks, and the server no longer starts itself
  again to set `MALLOC_ARENA_MAX` and `MALLOC_MMAP_THRESHOLD_`. `/status` shows `memory_allocator` instead of
  `memory_heaps`, and `memory_allocator_bytes` with what jemalloc keeps; the metrics `nova_allocator_*_bytes` say the
  same. macOS keeps the system's allocator. On arm64 the server is built for 64 KiB pages, so that it starts on every
  arm64 system, whatever its page size.
- **`TS.MGET` writes its answer straight from the newest points**, without first making a reply for each series,
  label and point. The answer is the same, byte for byte.
- **`TS.GET` and `TS.MGET` answer from the newest point of each series**, which the server usually knows without a
  query, as Redis keeps it with each series. `TS.MGET` takes about half the processor time it did. Answers are the
  same. Where only a query can tell, such as after a deletion or with a damaged block, one runs as before, and an
  answer that lacks points is still counted and refused where `incomplete_answers` says so.
- **Answers in the protocol of Redis are written faster.** Whole numbers and values are written without Rust's general
  formatting, which took a tenth of the processor time of `TS.RANGE`. They are written exactly as before.
- **`TS.GET` and `TS.RANGE` take less than half the processor time they did.** A read of one series
  is done on the thread of its connection, without handing it to another thread and back. It keeps its turn among
  queries and all of their limits. One that would scan more than 100,000 points starts again on a thread of its own, so
  that it doesn't hold up other connections.
- **Nova allows 10,000 connections by default**, as many as Redis, and not 1,024. Each needs an open file, so at
  startup Nova raises its limit for open files to make room for them and for its own files. If the system doesn't allow
  that, Nova allows fewer connections, and the log says how many and how to raise the limit (`ulimit -n`, or
  `LimitNOFILE` for systemd).
- **Writes that create series no longer wait**, however many a client creates. The memory that series take is still
  limited by `max_memory_bytes` and `max_series`, and new series are refused when memory runs short.
  `max_new_series_per_second` and `NOVA_MAX_NEW_SERIES_PER_SECOND` have no effect anymore, and Nova starts with a
  warning if they are set. `/metrics` no longer has `nova_new_series_wait_seconds`.
- **If Nova has a password and other machines can reach the address in `status_listen`, `/metrics` and `/status` need a
  login** with the right `read`. If Prometheus or another program reads them from another machine, give it a user with
  `basic_auth`, or set `status_allow_without_password` to keep them open. Nothing changes where `status_listen` isn't
  set, which is the default, or where only the same machine can reach it, as with Nova Console. `/health` and `/ready`
  stay open. [How to set it up](docs/OPERATIONS.md#monitoring)
- `status_tls` encrypts that address.
- **The Rust client's `query` returns a `QueryAnswer`.** Iterating over it gives the series as before, and its field
  `series` has them as a list.
- **Nova doesn't start without a password on an address that other machines can reach**, and neither does its
  container. Set a password, or set `allow_without_password`. Earlier builds ignore the password in the
  environment, and are then open to everyone.
- Settings are checked before the server opens the database. It names every one that can't work, such as
  `max_connections = 0`, where it is set, and what it can be. Numbers that are probably a mistake, and environment
  variables that start with `NOVA_` but have no effect, lead to a warning in the log. Names and defaults stay the same.
- A limit of 0, such as `max_series = 0`, stops the server at the start. It never meant that there is no limit, but that
  everything is refused. To refuse new series but keep the others, set `max_series` to 1.
- Writes to a series with a label called `__name__` are refused, because Prometheus uses it for the name of the metric.
  Such series that exist already can still be read. [What is reserved](docs/COMMANDS.md#commands)
- Idle clients stay connected. `client_idle_timeout_ms` now says when one can be closed to make room for another.
- A request can have 256 KiB instead of 8 KiB, unless `max_request_bytes` says otherwise.
- A command is ignored if the connection ends before its line does, because a part of it may be missing.
- The reference for commands and for running a server moved from the README to `docs/COMMANDS.md` and
  `docs/OPERATIONS.md`.
- A batch can take 32 KiB in the log instead of 1 KiB.
- A log ends once it has 1 GiB, and not only after 1,000,000 points or 64 MiB in memory. This limits how long a start
  takes. Only series with long labels reach it.
- Writes that arrive at the same time share one disk sync, which raises throughput with many clients.
  Every write is still synchronized before it is acknowledged.
- `max_memory_bytes` is 2 GiB by default, and not 1 GiB. Set it to a lower number on machines with less than 4 GiB.
- Series can take at most three quarters of `max_memory_bytes`, counted with their entry in the index of a file. A write
  that would create more is refused with `SERIES_MEMORY_LIMIT`, and existing series still take points.
- Writes that wait to be stored take at most 64 MiB of memory together, or a sixteenth of `max_memory_bytes` if that is
  less. Clients wait if there are more.
- `/status`, two metrics, and the log say when memory is short, or when most series exist that the limits allow.
- Every problem in `/status` and most in the log name a page that says whether data is at risk and what to do.
  [All of them](docs/guides/problems/README.md)
  [How to watch this](docs/OPERATIONS.md#monitoring)
- With many series, files are merged earlier when their indexes take up much of `max_memory_bytes`. Writes then wait
  for that instead of being refused. If nothing helps, the `MEMORY_LIMIT` error and the log say what fills the memory.

### Fixed

- **A configuration file can name `primary_password_file` and `voters_password_file`.** Nova took both for passwords
  and refused the file, so they only worked as options and variables.
- **A primary's address has a host and a port, and nothing else.** `replica_of`, `REPLICA OF`, and the voters refuse an
  address with white space, control characters, or `=`, an empty host, or a port that isn't a number up to 65535. A
  refused `replica_of` stores nothing, so the next start with a right one works. A replica whose `REPLICATION` names
  such an address from before starts as a replica that follows no primary, says so in `REPLICA` and `/status`, and
  follows again after `REPLICA OF`.
- **Writes and queries go on while a segment that couldn't be read is tried again.** The server opens such a segment
  again after 10 seconds, after a minute, and then every hour. It now reads the disk for this first, and only then puts
  the segment in place, so a disk that takes long to answer no longer holds up every write and query meanwhile. A
  segment that was removed or given up in between stays removed. Segments that come back together are opened one at a
  time, and what each takes counts toward `max_memory_bytes` while it is opened. Without room, a segment waits for the
  next try, `/status` says so, and that wait doesn't count toward giving it up.
- **`nova-server repair --without RULES --apply` also gives up the rollups.** The database can be opened afterwards, as
  one without rollups could already. The values of the rollups stay as ordinary series, and `repair` says how to go on.
- **`REPLICA PROMOTE ALONE` that fails leaves failover on.** If `FAILOVER_OFF` couldn't be written, for example on a
  full disk, the command failed and failover stayed on, but the file could be left behind, and failover was off after
  the next restart. Now the file is removed again when writing it fails. If that removal can't be made durable either,
  the error says that failover may be off after a restart that follows a loss of power.

- **A promotion that fails leaves the server a replica, also after a restart.**
- **A server begins any term that the voters elect it in, however many elections nobody won before.** Each election
  that nobody can finish raises the voters' term, and a server could begin a term only up to 1,000 above its last one,
  so once the voters' term was further ahead, every server they elected failed to take over. Now a server begins a
  term up to 2^32 above its last one, and up to 2^63 in all; elections reach neither. When its terms rise by more than
  1,000 at once, it writes version 3 of `REPLICATION`, which earlier builds refuse as newer, and it refuses replicas
  of earlier builds with `REPLICATION_VERSION`, which says to upgrade them: they follow by themselves once upgraded. A
  voter ignores a message whose term is more than 2^31 above its own data, whatever data the sender claims, which no
  election reaches, and a list of terms that rises by more than 2^32 at once is damaged. One forged message can still
  raise the term by one and make the primary step down, as in Raft, so give the voters a password with
  `voters_password_file`. At the last term, `REPLICA` and the log say that the terms have run out. Downgrading a
  server whose terms rose that far isn't possible: an earlier build refuses its `REPLICATION` as newer and doesn't
  start.

- **A replica that can't store its new role doesn't stand for primary.** It first writes a small file next to
  `REPLICATION` and makes it durable: when its voter starts, while it hears no primary, and before `REPLICA PROMOTE`
  asks the primary to hand over. While that fails, as on a full disk, it doesn't stand, `REPLICA PROMOTE` fails and
  the primary stays the primary, and `REPLICA` shows `failover_failing=true` with the reason. Once there is room, it
  stands again within a second. If the voters elect it and it still can't take over, it waits half a second before it
  stands again, and twice as long after each such failure, up to 4 seconds. A trial that hasn't ended after a second,
  as on a disk that hangs, counts as a failure too: the replica doesn't stand until it ends, whatever an earlier trial
  found, `REPLICA PROMOTE` fails, and `REPLICA` says for how long the trial has run. A trial that ends passes, however
  long it took, and after a slow one the next waits twice as long as it took: on a slow disk that works, the replica
  still takes over by itself, later by at most the rest of one trial.

- **A new `audit_file` is on the disk before its first line is confirmed.** The name of a new file was synchronized
  after its first line, so a loss of power could take the line with it although the client had its answer. And if
  synchronizing the name failed, the file stayed, and the next line was confirmed in it without trying again. Now the
  name is synchronized first, and a new file whose name can't be is removed, so the next line creates it again.

- **A merge counts each series once in the memory Nova shows.** A merge counted 384 bytes for each series in each of the
  segments it merged, so a series in six of them counted six times, and `nova_memory_bytes` showed about a gigabyte too
  much while a large merge ran. What a merge holds is the index of the segment it writes, with one entry for each
  series. It now counts as many as its largest segment has, and more as it writes them. When memory is shortest, points
  move to disk at once only if writing them fits, and that now goes by the right number too.
  [Capacity](docs/guides/capacity.md)
- **Many queries at once can't use up Nova's open files.** Each query opens up to 17 files, but only connections had
  handles set aside for them. With many connections and a low limit for open files, queries failed with `Too many open
  files`, and Nova couldn't move points to disk until some ended. Nova now sets aside enough for `max_concurrent_queries`.
  Where the system's limit is low, that leaves room for fewer connections than before, and the log says how many. Raise
  `LimitNOFILE`, or lower `max_concurrent_queries`, for more. [Open files](docs/OPERATIONS.md#open-files)
- **A rollup keeps the values of a period that a deletion cut.** Such a period is calculated again from the points that
  are left, which stay until then even if they have expired. If expired points of other series were removed first, the
  rollup took the period for final and calculated nothing, so its values were missing. Now each period that a deletion
  cut is calculated again, and queries by the name of the rollup have it in the meantime. A replica keeps these points as
  well, and answers the same way. Only if its disk is almost full and nothing else makes room does it let them go, and then
  it takes the value from its primary instead of calculating it from the points that are left.
- **Rollups go on at once after the clock was set back.** If the clock was ahead for a while, the next round of a rollup
  could take as long as its period to come. Now rounds follow the corrected clock, and points that expire meanwhile stay
  until the rollup has them.
- **A replica carries out every deletion that its primary accepted.** Each server removes expired points at its own pace.
  If the replica had already removed some that a deletion near the retention limit cut a rollup's period from, it refused
  the deletion and got a new copy of the whole database. Now it carries it out and takes the new value of the period from
  its primary. In a planned promotion, the primary first calculates such values, for at most 2 seconds.
- **A start goes on when it can't make its last log durable on a full disk.** A start makes the last log durable,
  and cuts the end of one that was torn, before it goes on. On a disk that was full at that moment, the start was
  refused, and someone had to start the server again. Now it starts and answers queries, and writes are refused until
  the log is synchronized and a new one begins, which the next write tries again.
- **A start of a new term goes on when the disk is full for a moment.** A server with replication begins a new log when
  its term or stream changed. If the disk had no space for it at that moment, the start was refused, and someone had to
  start the server again. Now it starts, answers queries, and holds writes back until the new log exists, which the next
  write and the server itself try again.
- **A server with replication starts on a full disk.** Every start wrote the file `REPLICATION` again, so with no
  space left at all the server ended, and someone had to start it again once there was room. Now a start only
  synchronizes that file and `VOTES` with their directory, which needs no space. The first start with replication,
  which has to store them and begin a log with positions, uses the space kept for a full disk, and otherwise waits
  until more space is free, and goes on by itself within a second of that. See
  [the guide](docs/guides/problems/disk-full.md#if-a-server-with-replication-waits-at-its-first-start).
- **The error names the lock file when it can't be created**, as on a full disk, instead of the log.
- **A primary that stopped while a replica took over no longer waits forever.** Before, it came back refusing writes and
  `REPLICA OF`, and only `REPLICA PROMOTE FORCE` helped. Now it goes on as the primary once that replica follows it again
  in the same term, and steps aside once the replica calls it as the new primary, which a new primary now does until the
  old one answers, with pauses that grow from a second to a minute. A person can also make it follow the new primary
  with `REPLICA OF`. It never accepts writes only because time has passed, and `REPLICA` and `/status` say what it waits
  for. A primary that never began to hand over refuses that call and goes on accepting writes; the new primary then
  says in `/status`, `REPLICA` and as a problem that two servers accept writes, until a person sends `REPLICA OF` to the
  old one. With automatic failover, the voters decide, as before.
- **A stop after the disk was full no longer ends with an error once there is room again.** After a log failed to
  synchronize, its points count only once they are in segments. A stop that came before that reported the old failure,
  although nothing was lost. Now the stop waits up to five seconds for the points to reach segments, and succeeds. It
  reports the failure as before if the disk is still full, if the background thread fails, or if the time runs out. A
  stop without such a failure is unchanged.
- **A replica gets a new copy by itself when the one it received fails its check.** Until now, it couldn't start
  until someone deleted the copy. Now the copy is checked before anything of the data changes, and one that fails is
  deleted while the replica keeps its data. It waits a minute before the next copy, doubling up to an hour while copies
  keep failing, and `REPLICA`, `/status` and a metric say how many failed, why, and when it asks again. The check
  needs room only for the copy's small files, since its segments are restored as second names of the copy's files
  where the file system has hard links. A copy that can't be checked only because the disk is full is asked for again
  once the disk has room for it and a check without links, and only if that keeps failing does the replica wait longer
  each time, from a minute up to an hour. The check keeps the same space free as the database, `min_free_disk_bytes`.
  [How copies work](docs/OPERATIONS.md#an-old-primary-after-a-takeover)
- **Lengths and counts in files are checked before memory is taken for them.** A file is read whole only once it is
  known to be a regular file of a length that it can have, and a number that Nova never writes makes a file count as
  damaged, or as one that isn't Nova's, which is left alone. Temporary files take the place of whatever has their name,
  and the time to look through a damaged file grows with its length. A file named like a segment far above the others
  can no longer use up the numbers of new segments, and a new segment never takes the name of a file that is there. A
  backup is read only from regular files in its list, and a pipe or a device with the name of a log or a segment no
  longer makes the start wait.
- **A query by the name of a rollup no longer leaves out a series while the rollup stores new values.** A series that
  had no values in the rollup yet, or whose values had all been deleted, could be missing from one answer if its points
  came late, into a period the rollup had already stored, and the rollup took them in during the query. The same could
  happen while the rollup calculated a period again after a deletion that cut it. The query now starts again in these
  cases. After a few attempts it keeps the rollup from noting such values until it has found its
  series, so a busy rollup can't keep it trying.
- **A server no longer uses a whole core while its disk is too full for writes.** The background thread looked for old
  copies of damaged logs that it could delete, and if there were none or deleting them failed, it looked again at once.
  The same happened when neither merging segments nor moving points from memory to disk worked. Now it waits between
  attempts.
- **A backup isn't refused anymore because a replica joins.** While a primary made a copy for a replica, `BACKUP START`
  failed with `BACKUP_RUNNING`, so the backup of a night could be missing. Now it waits until the copy is made, and
  `BACKUP STATUS` says so with `waiting`, `waiting_since` and `waiting_for`. A name that is taken, or a lack of room, is
  still refused at once.
- **Two replicas can get their first copy in the same second.** The second one was refused before if the first copy was
  still being sent, and asked again a second later.
- **Writes go on while a rollup makes its values durable.** With `durability = "fast"`, every write waited for the disk
  once for each rollup and period before.
- **After a failure of the disk, a rollup counts its values as stored only once they are in segments.** Until then, it
  doesn't record that it is done with their points.
- **Writes and queries no longer wait for every series when points begin to move to disk.** Before, Nova gave back unused
  memory of all series at once then, and nothing else went on meanwhile, so the wait grew with the number of series.
  Now a background thread does that for a few series at a time.
- **A merge that waits for room starts as soon as there is room.** Before, it waited up to a minute for its next
  attempt, even once room had been made. The next look at the disk now brings it forward, but only once each time room
  returns, so a disk that goes back and forth around the limit doesn't make it try again and again.
- **Servers with different changes notice it also when a log is gone.** When a replica connects, the primary compares
  the last change of both. If either had deleted the log with that change, as with a small `replication_log_bytes`, it
  compared only how many changes both had, and the replica went on although its data was different. Now a server notes
  the checksum of that change before the log goes. If one of them still doesn't know it, as can happen once after an
  upgrade, the replica goes on, and the primary writes a warning that this change wasn't compared. Nothing has to be done
  then.
- **The text of a query over HTTP counts as memory for as long as Nova holds it.** That is until its turn, so many
  queries that wait keep within the [memory for requests](docs/HTTP.md#memory-for-requests). A mistake in it
  is still answered at once. A request without `Content-Length` now gives back what it didn't need as soon as its body
  is there.
- **Queries of all other clients count as memory while they wait for others.** What the client asked for, and the text of
  it, share a third of `max_waiting_bytes`, less while memory is short. One that doesn't fit is refused at once with
  `MEMORY_LIMIT` and can come again later. One alone always fits, and one that doesn't have to wait isn't counted.
  `nova_waiting_query_bytes`, its limit, and `nova_waiting_queries_refused_total` show it.
  [Memory](docs/OPERATIONS.md#queries-at-once)
- **Rollups get their points on a busy server.** Points that a rollup needs move to disk after 10 minutes in memory, but
  that time only started once a write wasn't holding the log at the moment the background thread looked. A server that
  took writes all the time could keep those points in memory, and the rollup without them, for much longer. Now the
  time counts from when the points were first seen in memory, and if a write holds the log once they are due, the next
  write moves them. If that fails, for example on a full disk, later writes don't try again until the next look.
- **Notes about lost points end.** A database that was restored from a backup without some segments kept its notes about
  them for good, even after their points would have expired. Now a note ends then, or once `DELETE` covers all of its
  time, and the log says so. [When notes end](docs/rfcs/0020-backup-and-restore.md#when-notes-end)
- **A series stays known while a note says that it lacks points.** If its other points expired, Nova forgot it, and
  queries by metric or label no longer said that anything was missing.
- **A replica no longer confirms changes that a failed synchronization can have cost it.** Some systems drop what they
  failed to write to disk, and report success the next time. A replica confirmed such changes all the same, so a
  primary could hand over to it, and a loss of power before their points were in a segment took them from the new
  primary. A replica now starts a new log after such a failure, and confirms the changes only once their points are in
  a segment.
- **Rollups and rules count old points at once.** If another series had newer points, the periods of points that came
  after them were missing from the destination of `TS.CREATERULE` and from queries by the name of a rollup, until the
  next round. Afterwards, `TS.RANGE` could also show the period that hadn't ended without `LATEST`. Now the periods that
  got points since the last round are calculated from the points, also when a point comes late, and only the points of
  the source decide which period has ended, as in Redis. A replica does the same: after each round, its primary tells
  it which points the values have. So a replica that becomes the primary doesn't calculate them all again, and it keeps
  expired points until the rollup has them, unless its disk is almost full.
- **A replica no longer answers with the value of a part of a period.** Such a value is stored when a rollup is
  calculated before its last period has ended. A replica took it for complete once newer points arrived, until its
  primary sent the next one. Now it calculates such periods from its points, as its primary does. Once this
  version has opened a database with replication and rollups, an earlier build can't open it reliably anymore.
- **A rollup no longer lacks a period after a break.** If nothing was written for longer than points are kept, the last
  period from before could be missing from queries by the name of a rollup and from the destination of
  `TS.CREATERULE` once writes went on, for up to about 15 minutes, mostly after a restart. The value was stored all the
  time, and is now shown before its points are removed.
- **Answers from the totals of a damaged block say that its points are missing.** `COUNT`, `MIN`, `MAX`, `SUM`, and
  `AVG` over whole blocks come from totals that a segment keeps of each block, without reading it. Once a read had found
  a block damaged, `RANGE` and a query of all points said that its points were missing, but these answers still counted
  them. Now every command, with and without periods, `TS.INFO`, and PromQL say so, or refuse with `INCOMPLETE`.
- **A replica with rollups could stop following after a restart.** Right after its start, it could take itself for a
  primary for a moment, and calculate values of a rollup or a rule of `TS.CREATERULE` itself. Its primary then refused
  it from the next connection on. Now a server knows that it is a replica before it opens its data, and stores no values
  of its own while it is one. A replica that was refused before stays refused, and needs a new copy: `REPLICA` on it
  shows `DIVERGED` as `failure=`. Stop it, rename its data directory, and start it with an empty one and with
  `replica_of`, and it gets a copy by itself. Delete the old directory once it follows again.
- **Answers say so if nobody knows which series are missing.** If a segment and the copy of its index couldn't be read,
  the series that only it had were gone without a word: `QUERY` found nothing and said nothing. The answer now ends with
  `INCOMPLETE` and the metric without labels, which stands for all series that may be missing. PromQL has a warning, also
  for searches without a metric. A database that was restored from a backup with such gaps lists the series that the
  backup names. `/status` shows a [problem](docs/guides/problems/segments-missing.md) while a segment can't be read.
- **`/metrics` names the takeovers `nova_failovers_total`** and the messages between voters that were dropped
  `nova_failover_messages_dropped_total`, as the documentation says. Both names ended in `_total` twice, so an alert
  for a takeover never fired. Change a dashboard or an alert that uses the name with `_total_total`.
  [Alerts for a pair](docs/guides/pairs.md#on-three-machines)
- **Only a primary shows `nova_replicas`.** A witness and a server that was replaced showed 0, which looked like a
  primary that has no copy of its writes.
- **A new replica votes as soon as it knows the primary's history.** Its voter looked for that once a second, so a takeover
  right after a pair was set up could take up to a second longer. It begins at once now, and counts the lease from then.
  [Run two servers that take over from each other](docs/guides/pairs.md#when-the-primary-is-gone)
- **A planned promotion no longer waits for the old primary's lease when its disk is slow.** While a server wrote its
  `REPLICATION` file, its voter waited for it too: it sent no rounds and read no messages, and after more than two
  seconds it took the pause for a clock that jumped and voted for nobody for a lease. The voter now reads what it needs
  without waiting for the file, so a slow disk only adds the time of its writes.
- **A backup warns of a segment with a damaged index only if its points would be lost.** Nova keeps a copy of each index
  and uses it at the next start, but the warning said that the database couldn't be opened again. It now appears only if
  the copy is damaged too, and says that the points in these segments can't be read anymore after a stop.
  [What to do](docs/guides/problems/segments-unusable.md)
- **On a slow disk, writes waited up to a minute while Nova merged files.** A merged file was synchronized only once it
  was complete, so up to a gigabyte waited in memory, and the next writes waited for all of it. Large files are now
  synchronized in parts of 4 MiB while they are written. On a disk that takes 20 MB a second, the longest wait of a write
  went from 51 seconds to 0.2.
- **With `failover = "on"`, a primary whose disk hung in the background could stay primary** while its writes waited for
  room in memory. It now counts that wait as it does for a disk that hangs while it writes the log, so a replica takes
  over.
- **A copy for a replica could fail** if the server moved or deleted an old log in the moment before it read it. The copy was
  thrown away then, and made again. A replica that joined at that moment had to connect again. The server now looks where
  the log is.
- **A replica that refused a change of its primary never followed again** until a person gave it a new copy. Such a
  change, for example a rollup whose name the replica's own series use already, can never be stored where it was
  refused. The replica now gets a new copy by itself, which has the change. If that happens again right after the copy,
  it waits before the next one, from a minute up to an hour, and meanwhile answers reads with the data it has.
  `REPLICA` and `/status` say which change was refused, why, and when the next copy comes.
  [Replication](docs/COMMANDS.md#replication)
- **A server whose last change had left its logs could lose its own changes when it followed another primary.** It
  said nothing of where it was, so the primary took it for an empty replica: `REPLICA OF` then either left it unable
  to follow, or put a copy in place of changes that only it had, without setting them aside or answering
  `CHANGES_LOST`. Logs go when they are larger than `log_bytes`, or when the disk is almost full. It now always says
  where it is, and the primary compares the terms.
- **A backup or a replica's copy lost the points of a segment that couldn't be read, without saying so.** The backup
  now has notes that say which series and times that segment held, and `check-backup` and `restore` show how many. The
  answer to `BACKUP START` has a sixth number, how many segments the backup lacks, and `BACKUP STATUS`, `/status` and
  `nova_backup_left_out_segments` say the same of the newest backup. `nova-cli` then warns to keep older backups and
  exits with 3, as `check-backup` and `restore` do for any note of a missing segment or series. The
  restored database, and a replica that got such a copy, say in their answers which points they lack, as the server
  did. **Breaking** only for such backups: they are written in version 2 of `BACKUP`, which earlier builds refuse as
  newer, so restore them with this version or a later one. Every other backup stays as before.
  [RFC 0020](docs/rfcs/0020-backup-and-restore.md#damage)
- **nova-cli left the terminal without echo when it was ended with `kill`** or its terminal closed, during a live
  view, at the prompt or while it asked for a password. It now puts the terminal back first, and ends with 128 and
  the number of the signal. A Linux CI job checks this in a pseudo-terminal.
- **Losing power could lose confirmed writes in rare cases.** A new database could disappear as a whole, because
  the name of its directory was not made durable. If the server was killed while it moved points to disk, and the
  power was lost soon after the next start, the files that replace its logs could be missing. Labels from before
  the server was killed could be lost in the same way.
- **Losing power after a write had failed on a full or failing disk could lose later writes, also with `group` and
  `always`.** The failed write could cost the log a note of how far it was synchronized. The next start then cut the log
  at that place, with everything after it. Nova now starts a new log after such a failure, and refuses writes until it
  has one.
- Writes could be refused with `MEMORY_LIMIT` although merging segments would have made room for them. This could
  happen with nearly full memory, if points moved to disk at that very moment. Such a write now waits for the merge.
- After a full disk, writes could be refused with `MEMORY_LIMIT` for up to a minute longer than necessary. This could
  happen with nearly full memory, if expired or deleted data had made the room on the disk.
- Writes that create series were refused with `MEMORY_LIMIT` if there was room for their points, but not for the new series
  as well, even if merging files would have made some. Such a write now waits for the merge too.
- Running out of file handles no longer stops the server. Systems that allow a process 256 of them, as macOS
  often does, reached that with about 250 clients. New clients now wait until others leave.
- `nova-server repair` also repairs logs that have records from a newer version. It lists them, and only drops them with
  `--drop-unknown-records`. [How to use it](docs/OPERATIONS.md#looking-at-a-log)
- **The log has a new format.** Each entry has a checksum over its header, so Nova always knows where it ends. The first start moves
  everything from an earlier log to a segment and begins a new one, so it needs a little space on the disk. **Earlier builds then
  refuse to open the database.** If the start of a log is so damaged that its format is unclear, the repair changes
  nothing, unless `--assume-log-format` says which one it is.
- A failed write, for example on a full disk, no longer leaves a partial record that makes the log
  unreadable at the next startup.
- A damaged length in the log is reported as damage. Before, it could cause that record and everything
  after it to be discarded without an error.
- Only one server can open a data directory. Two could corrupt each other's log.
- Shutdown no longer waits forever for clients that stopped reading, and `SIGTERM` now shuts down
  cleanly.
- `nova-cli` refuses a command that contains a line break. The server read it as several commands, and only the
  first answer was shown.
- Ctrl-C stops a command of `nova-cli` that gets no answer. Before, it had no effect in the interactive mode, and
  then ended the session with an error.
- A batch that is too large returns `BATCH_TOO_LARGE` instead of `CORRUPT`.
