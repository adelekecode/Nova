# Run two servers that take over from each other

Two servers keep the same data, and a third one, the witness, only votes. When the server that takes writes, the
primary, is gone, the other one takes over by itself, usually within 7 seconds. You can also hand over on purpose, such
as for an update, and then no write is lost.

**Automatic failover isn't ready to be relied on yet.** [RFC 0026](../rfcs/0026-automatic-failover.md) says what is
missing. Replication and failover are off unless you turn them on. In any case, keep [backups](backups.md): a deletion
or a wrong value reaches the other server too.

Here all three run on one machine, to try it. [On three machines](#on-three-machines) says what changes for real use.
You need four terminals, one for each server and one for commands, and `curl`. [RFC 0021](../rfcs/0021-replication.md)
and [RFC 0026](../rfcs/0026-automatic-failover.md) explain how it works.

## Settings

Write one file of settings for each server. All three have the same list of voters, in the same order: the addresses on
which they take commands.

```toml
# db-1.toml
listen = "127.0.0.1:7422"
status_listen = "127.0.0.1:7423"
data_dir = "db-1"
replication = true
replica_name = "db-1"
failover = "on"
voters = ["127.0.0.1:7422", "127.0.0.1:7432", "127.0.0.1:7442"]
```

```toml
# db-2.toml
listen = "127.0.0.1:7432"
status_listen = "127.0.0.1:7433"
data_dir = "db-2"
replica_of = "127.0.0.1:7422"
replica_name = "db-2"
failover = "on"
voters = ["127.0.0.1:7422", "127.0.0.1:7432", "127.0.0.1:7442"]
```

```toml
# witness.toml
listen = "127.0.0.1:7442"
status_listen = "127.0.0.1:7443"
data_dir = "witness"
witness = true
failover = "on"
voters = ["127.0.0.1:7422", "127.0.0.1:7432", "127.0.0.1:7442"]
```

- `replication = true` makes db-1 the first primary.
- `replica_of` makes db-2 a replica of it. It counts only for an empty data directory: after the first start, each
  server keeps the role that it has, which changes with every takeover. `/status` shows `replica_of_setting` then, which
  says what the server does instead. On a primary that took over, that is normal and nothing has to be done. Only a
  replica that follows another server is told how `REPLICA OF` would make it follow the named one.
- `replica_name` is how a primary lists its replica. Both servers have one, since both can be either.
- The witness has no data, but needs a data directory of its own, for its votes.

Check them:

```bash
nova-server --config db-1.toml check-config
nova-server --config db-2.toml check-config
nova-server --config witness.toml check-config
```

## Start them

Start each one in a terminal of its own, and leave it running:

```bash
nova-server --config witness.toml
```

```bash
nova-server --config db-1.toml
```

```bash
nova-server --config db-2.toml
```

db-1 takes writes once a majority of the voters, two of three, confirms it. It asks them again and again, and each
answer lets it accept writes for a few seconds more. This time is its *lease*. `/ready?role=primary` answers only on a
primary that may take writes, as a load balancer for writes would ask. This waits until it does:

```text
$ curl --silent --fail --retry 30 --retry-all-errors --retry-delay 1 'http://127.0.0.1:7423/ready?role=primary'
primary
```

## Write on the primary, read on both

```text
$ nova-cli WRITE cpu 1000 1.5
OK
```

db-1 confirms the write before db-2 has it, as Redis does, and db-2 gets it within about a second:

```bash
sleep 5
```

```text
$ nova-cli -p 7432 RANGE cpu 0 2000
timestamp  value
1000       1.5
(1 points)
```

A replica refuses writes, and names the primary:

```text
$ nova-cli -p 7432 WRITE cpu 2000 2
ERR READ_ONLY this server is a replica; write to 127.0.0.1:7422
```

`REPLICA` shows the role of each server, and how far a replica is behind. The numbers will differ:

```
$ nova-cli REPLICA
REPLICA role=primary position=1 log_bytes=0 replica=db-2,1,0,0 failover=on failover_term=1 lease_ms=3524 voters_reachable=3/3 failover_failing=false
$ nova-cli -p 7432 REPLICA
REPLICA role=replica position=1 log_bytes=0 primary=127.0.0.1:7422 connected=true primary_position=1 behind_changes=0 behind_ms=54 copies=0 clock_off_ms=1 failover=on failover_term=1 failover_primary=127.0.0.1:7422 voters_reachable=3/3 failover_failing=false
```

`voters_reachable=3/3` matters most: with only two, one more failure leaves nobody who can take over.

## Hand over on purpose

`REPLICA PROMOTE`, sent to the replica, makes it the primary. The primary first sends its last changes, so no confirmed
write is lost, and writes wait for a moment:

```text
$ nova-cli -p 7432 REPLICA PROMOTE
OK
$ nova-cli -p 7432 WRITE cpu 3000 3
OK
```

db-1 follows db-2 by itself now:

```bash
sleep 5
```

```text
$ nova-cli WRITE cpu 3000 3
ERR READ_ONLY this server is a replica; write to 127.0.0.1:7432
$ nova-cli RANGE cpu 0 5000
timestamp  value
1000       1.5
3000       3
(2 points)
```

## When the primary is gone

Stop db-2, the primary now, with Ctrl-C in its terminal, or with this:

```bash
pkill -INT -f db-2.toml
```

db-1 waits until db-2's lease is over, asks the witness for its vote, and takes over, about 6 seconds later:

```text
$ curl --silent --fail --retry 30 --retry-all-errors --retry-delay 1 'http://127.0.0.1:7423/ready?role=primary'
primary
$ nova-cli WRITE cpu 4000 4
OK
```

A new replica can take over only from about the lease plus 1 second after its first copy has ended, since it counts the
lease from then. So a takeover that you try right after setting up a pair can take up to about 7 seconds with the
default lease of 4 seconds.

Start db-2 again. It finds out that db-1 took over, and follows it, which takes about 3 seconds:

```bash
nova-server --config db-2.toml
```

```bash
sleep 5
```

```text
$ nova-cli -p 7432 RANGE cpu 0 5000
timestamp  value
1000       1.5
3000       3
4000       4
(3 points)
```

Here db-2 had nothing that db-1 lacked, since it stopped cleanly and db-1 had kept up. After a crash or a cut network, an
old primary may have confirmed writes that never reached the new one. It writes them to a file in `replaced/` of its
data directory, gets a full copy of the new primary's data, and follows. [An old primary after a
takeover](../OPERATIONS.md#an-old-primary-after-a-takeover) says what to do with that file, and why the copy needs free
room for a second copy of the data.

## When a primary should follow another one

If a primary should be a replica after all, for example because `replica_of` was added to a server that already had
data: when the named server follows this one, [hand over](#hand-over-on-purpose) with `REPLICA PROMOTE` sent to the
named server, and nothing is lost. Otherwise send this one `REPLICA OF <address>`; with automatic failover on, the
answer is `FAILOVER_ON` instead. What only this server has isn't dropped silently: it writes those changes to a file in
the directory `replaced` of its data directory, says how many and over which time in its answer and in the log, and gets
a copy of the other server's data, which goes in place at its next restart. `nova-server changes <file>` shows them, so
you can send again what still matters. If its logs don't have all of them anymore, the answer is `CHANGES_LOST` and
nothing changes. [Following another primary](../COMMANDS.md#following-another-primary) has the details.

## Update one server at a time

A primary that stops doesn't hand over: the others wait for its lease to end, and take over without its last writes.
So hand over on purpose before you stop a primary, and update the primary last:

1. Update the witness, and restart it.
2. Update the replica, and restart it. Wait until `REPLICA` on it says `connected=true`.
3. Send `REPLICA PROMOTE` to the replica.
4. Update the old primary, which is a replica now, and restart it.

A replica that is older than its primary may be refused with `REPLICA_TOO_OLD`, when the primary can store something
that the replica can't read. It keeps its data, answers reads, and follows by itself once it is updated, so replicas go
first. If the notes of a release say that its servers don't vote with those of the version before, follow [these
steps](../rfcs/0026-automatic-failover.md#updating-from-version-1-of-vote) instead.

`install.sh` [knows this](../OPERATIONS.md#as-a-service): on a server that votes, it puts the new version in place but
restarts the server only if it isn't the primary, and says so.

## On three machines

Each server runs on a machine of its own, and so does the witness, which needs little: put it where a failure of one of
the other two doesn't take it along. Then:

- **Addresses.** Each server needs a certificate and an address for encrypted connections, `tls_listen`, usually on port
  7425. **`voters` and `replica_of` name the machines by that port,** such as `["10.0.0.5:7425", "10.0.0.6:7425",
  "10.0.0.7:7425"]`. With the port of `listen`, which isn't encrypted, the servers can't reach each other, no primary
  ever accepts a write, and the log says `the server doesn't encrypt connections to this address`. Keep `listen` on
  `127.0.0.1`.
- **Passwords.** On all three, a [users file](../OPERATIONS.md#users) has a user with the right `replicate`, such as
  `replica`. Each server logs in as that user with `primary_user` and `primary_password_file`, and each voter with
  `voters_user` and `voters_password_file`. Both servers need the settings for following a primary, since either one
  may follow the other.
- **Encryption.** Between machines, servers connect only with [TLS](../OPERATIONS.md#encryption): `primary_tls = true`
  and `voters_tls = true`. A certificate has to be made for the address that `voters` lists, such as
  `subjectAltName=IP:10.0.0.5`. If you made the certificates yourself, put all three into one file, one after the other,
  and name it with `primary_tls_ca` and `voters_tls_ca`. In a network that nobody else can reach,
  `primary_allow_unencrypted` and `voters_allow_unencrypted` allow connections without it. Then `voters` and
  `replica_of` have the port of `listen`, which the others have to reach.
- **Clocks and expiry.** A replica takes over only if its clock is within a minute of the primary's and it has the same
  default `retention`, since it would delete points by them. `REPLICA` shows `fits_primary=false` if not.
- **Disk.** A replica that needs a full copy, such as a new one or an old primary after a crash, needs room for a second
  copy of the data while it arrives.
- **As a service.** Run [`install.sh`](../OPERATIONS.md#as-a-service) on each machine, and add the settings above to
  `/etc/nova/nova.toml`. Files that they name go in `/etc/nova`, belonging to `root:nova` with mode `0640`. Every file
  of replication and failover is in the data directory, which is the only one where the service may write. To read a
  file in `replaced/`, run `sudo -u nova nova-server changes /var/lib/nova/replaced/<file>`.

This is all of it for db-1, at 10.0.0.5:

```toml
listen = "127.0.0.1:7422"      # not encrypted, so only for this machine
tls_listen = "0.0.0.0:7425"    # for clients, the other server, and the witness
tls_cert_file = "/etc/nova/cert.pem"
tls_key_file = "/etc/nova/key.pem"
users_file = "/etc/nova/users.toml"
data_dir = "/var/lib/nova"

replication = true
replica_name = "db-1"
primary_user = "replica"
primary_password_file = "/etc/nova/replica-password"
primary_tls = true
primary_tls_ca = "/etc/nova/all-servers.pem"

failover = "on"
voters = ["10.0.0.5:7425", "10.0.0.6:7425", "10.0.0.7:7425"]
voters_user = "replica"
voters_password_file = "/etc/nova/replica-password"
voters_tls = true
voters_tls_ca = "/etc/nova/all-servers.pem"
```

db-2 has `replica_of = "10.0.0.5:7425"` in place of `replication = true`, and `replica_name = "db-2"`. The witness has
`witness = true` in place of the whole second part. Check each file with `nova-server --config <file> check-config` as
the user that runs the server, start all three, and look at `REPLICA` on each: `voters_reachable=3/3` says that they
reach each other.

To run the witness on a machine that runs another Nova, make a unit for a second server from the one that `install.sh`
put in place, with settings and a data directory of its own:

```sh
sed -e 's|^StateDirectory=nova$|StateDirectory=nova-%i|' -e 's|/etc/nova/nova.toml|/etc/nova/%i.toml|' \
  /etc/systemd/system/nova-server.service | sudo tee /etc/systemd/system/nova-server@.service >/dev/null
sudo systemctl daemon-reload
sudo systemctl enable --now nova-server@witness
```

That one reads `/etc/nova/witness.toml`, which says `data_dir = "/var/lib/nova-witness"` and listens on ports of its own.

### Restore a backup

A restored database begins a history of its own. The other two servers know the old one, so with their old data
directories they refuse the restored server, and it accepts no writes. **All three start again together:**

1. Stop all three servers.
2. Restore the backup on db-1, the server with `replication = true`, into an empty directory, as [for one
   server](backups.md#restore-it), and put it in the place of the data directory.
3. On db-2 and the witness, rename the data directory and keep it until everything works. db-2 gets its data from db-1.
4. Start the witness, db-1, and db-2. It has worked if db-1 accepts a write and `REPLICA` says `voters_reachable=3/3` on
   all three.

### When one server lost its disk

This needs no backup, since another server has the data. Leave the others running, and start the lost one with an empty
data directory:

- **A server with data** gets a copy from the present primary, which `replica_of` has to name. If its settings say
  `replication = true`, as those of db-1 do, **replace that line first**, such as with `replica_of = "10.0.0.6:7425"`.
  Otherwise it begins as a primary without data: it accepts no writes, but answers queries as if there were no points.
- **The witness** needs no change.

### Watch them

A load balancer sends writes to the server whose `/ready?role=primary` answers, and reads to any whose
`/ready` does; set [`max_replica_lag_ms`](../OPERATIONS.md#replicas-and-load-balancers) to 1000 or more for that. Alert
on these metrics. [`alerts.yml`](../../deploy/grafana/README.md#alerts) has the same as rules for Prometheus:

| Metric | Alert when | Rule |
| --- | --- | --- |
| `nova_replicas` | It is 0 for a minute: there is no copy of new writes. Only a primary has it | `NovaPrimaryWithoutReplica` |
| `nova_replica_lag_seconds` | It is above `nova_max_failover_lag_seconds` for a minute on a replica: it would not take over by itself | `NovaReplicaBehind` |
| `nova_failover_voters_reachable` | It is below 3 for a minute: one more failure, and nobody takes over | `NovaVoterUnreachable` |
| `nova_failovers_total` | It grows: a takeover happened, and the old primary may have set writes aside. `REPLICA PROMOTE` counts too | `NovaTookOver` |
| `nova_replication_role{role="primary"}` | It is 1 on two servers for a minute, and both have a lease: their data parts | `NovaTwoPrimaries` |

[What a client sees on a replica](../COMMANDS.md#what-a-client-sees-on-a-replica) says which writes a client can read
where, and [Promoting a replica](../COMMANDS.md#promoting-a-replica) what to do when two of the three are lost for good.
