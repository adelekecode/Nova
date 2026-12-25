# Share a server between teams

Several teams can share one server, each with its own metrics. Give each team a user that may only use the metrics
whose names start with its prefix. Nova then answers that user as if the other teams' metrics didn't exist: lists,
labels, PromQL and Grafana show only its own.

The details are in [Users for some metrics only](../OPERATIONS.md#users).

## Before you start

To practice, use a new directory, and not your real data. The users below are `admin`, who may do everything, and
`team_a` and `team_b`, who may read and write their own metrics. Both teams may also use the metrics that start with
`shared_`.

## 1. Make a user for each team

```bash
(umask 077; nova-server password --user admin --rights read,write,admin > admin.toml)
(umask 077; nova-server password --user team_a --rights read,write > team_a.toml)
(umask 077; nova-server password --user team_b --rights read,write > team_b.toml)
```

The second line of each file is the user's password, after `# `. Give it to the team. Here, the passwords go into
files that `nova-cli` reads:

```bash
(umask 077; for user in admin team_a team_b; do sed -n '2s/^# //p' $user.toml > $user.password; done)
```

Then make the users file from the rest, without the comments, and add the metrics of each team below its user:

```bash
grep -v '^#' admin.toml > nova-users.toml
grep -v '^#' team_a.toml >> nova-users.toml
echo 'metrics = ["team_a_*", "shared_*"]' >> nova-users.toml
grep -v '^#' team_b.toml >> nova-users.toml
echo 'metrics = ["team_b_*", "shared_*"]' >> nova-users.toml
```

Each team's part of `nova-users.toml` now looks like this:

```text
[users.team_a]
rights = ["read", "write"]
password_sha256 = ["9d2e..."]
metrics = ["team_a_*", "shared_*"]
```

`*` stands for any text, also none. A user with `metrics` can't have the right `admin`, which is about every series.

## 2. Start the server

```bash
nova-server --users-file nova-users.toml --data-dir ./practice
```

## 3. Each team writes its own metrics

In another terminal:

```text
$ nova-cli --user team_a --password-file team_a.password WRITE team_a_cpu 1700000000000 21
OK
$ nova-cli --user team_b --password-file team_b.password WRITE team_b_cpu 1700000000000 55
OK
$ nova-cli --user team_a --password-file team_a.password WRITE team_b_cpu 1700000000000 1
ERR NOPERM your user may not use the metric team_b_cpu
```

The refusal names only the metric that was sent. It is the same whether or not that metric exists, so it tells
`team_a` nothing about `team_b`. Reading is refused in the same way:

```text
$ nova-cli --user team_a --password-file team_a.password RANGE team_b_cpu 0 now
ERR NOPERM your user may not use the metric team_b_cpu
```

## 4. What a team sees

Each team lists only its own metrics. The admin lists all of them:

```text
$ nova-cli --user team_a --password-file team_a.password LIST METRICS
team_a_cpu
(1 names)
$ nova-cli --user admin --password-file admin.password LIST METRICS
team_a_cpu
team_b_cpu
(2 names)
```

A metric that fits the patterns of both teams can be used by both. One team writes it, and the other reads it:

```text
$ nova-cli --user team_a --password-file team_a.password WRITE shared_uptime 1700000000000 1
OK
$ nova-cli --user team_b --password-file team_b.password RANGE shared_uptime 0 now
timestamp      value
1700000000000  1
(1 points)
```

The same holds for everything that finds series by their labels: `QUERY`, every selector of PromQL, `TS.MGET` and
`TS.MRANGE` find only the user's own series, and `TOP` counts only those. Grafana logs in with the team's user and
password, and shows only its metrics.

`INFO` shows a team only what is about the server, such as the version and the durability, and nothing about series:

```text
$ nova-cli --user team_a --password-file team_a.password INFO
...
durability  fast
retention   forever
```

## 5. What a team doesn't see

Anything about all series together is refused, such as `MEMORY` without a selector:

```text
$ nova-cli --user team_a --password-file team_a.password MEMORY
ERR NOPERM MEMORY is about all series, and your user may only use some metrics
```

`/metrics` and `/status` are about the whole server too. On an address that other machines can reach, they need a
user who may read everything, and a team gets `403 Forbidden`. If only this machine can reach the address, everyone
on it may read them without a login, as for every server.

**A rollup made from another team's metric.** Its values are made of that team's points. So if its name fits a team's
patterns, that team is refused it anyway:

```text
$ nova-cli --user admin --password-file admin.password ROLLUP SET team_b_cpu EVERY 1h OF MAX AS team_a_peak
OK
$ nova-cli --user team_a --password-file team_a.password RANGE team_a_peak 0 now
ERR NOPERM your user may not use the metric team_a_peak
```

`team_a` learns that the name exists, but not its values. Give a rollup a name in the prefix of the team whose metric
it reads, such as `team_b_cpu_peak`, and this doesn't happen. The log warns about such names, and `/status` has a line
for them, such as `user_team_a_hidden: team_a_peak, ...`.

## 6. Change what a team may use

Change `metrics` in the users file. A running server reads the file again within 20 seconds. From then on, the next
command of every connection uses the new metrics, and a command that is already running keeps the ones with which it
started. A user that is removed from the file is told so, and its connections end.

## 7. Keep one team from taking what others need

A team can have limits of its own on memory and connections, besides its metrics:

```text
[users.team_a]
rights = ["read", "write"]
password_sha256 = ["9d2e..."]
metrics = ["team_a_*", "shared_*"]
max_connections = 50
max_waiting_bytes = "16 MiB"
```

`max_connections` is how many connections may be logged in as the team at once. `max_waiting_bytes` is how much memory
answers may take that the team's clients haven't read yet. Neither limits how many requests or points a team sends: a
busy team is as fast as before. [Limits for a user](../OPERATIONS.md#users) has the details.

## 8. Delete the passwords

Once each team, and whoever uses `admin`, has its password, delete the files that hold them. The files from step 1
have them in their comments too. The server needs only `nova-users.toml`, which has the hashes:

```bash
rm admin.password team_a.password team_b.password admin.toml team_a.toml team_b.toml
```

## When something goes wrong

| What you see | What to do |
| --- | --- |
| `NOPERM your user may not use the metric ...` | The name doesn't fit the user's `metrics`. Check the prefix, and that the file was read again after a change |
| ``a user with `metrics`, as in line 4, can't have the right `admin` or `replicate` `` | The server doesn't start with such a users file. Give admin work to a user without `metrics` |
| `NOPERM ... is about all series` | Ask someone with a user without `metrics`, such as `admin` |
| A team finds a name but gets `NOPERM` for it | It is calculated from another team's metric, as in step 5. Rename the rollup, or remove it |
| Grafana shows no metrics | The data source needs the team's user and password, and the names have to start with the team's prefix |
