# Add a replica

A replica is a second server that copies every change of the first one, the primary, and answers queries too. If the
primary is lost, you decide when the replica takes its place. For two servers that decide by themselves, see [the guide
with a witness](pairs.md).

**Replication isn't ready to be relied on yet.** Keep [backups](backups.md) in any case: a deletion or a wrong value
reaches the replica too.

Here both run on one machine, to try it. You need three terminals, one for each server and one for commands.

## 1. Let the primary replicate

This also works for a server that has data already. It needs one more setting and a restart:

```bash
nova-server --data-dir ./first --replication
```

In a file, that is `replication = true`. Write something:

```text
$ nova-cli WRITE cpu 1700000000000 42
OK
```

## 2. Start the replica

It needs an empty data directory of its own, and the address of the primary:

```bash
nova-server --data-dir ./second --listen 127.0.0.1:7432 --replica-of 127.0.0.1:7422 --replica-name second
```

```bash
sleep 3
```

It gets everything that the primary has, and then each change as it comes. It answers queries, and refuses writes:

```text
$ nova-cli -p 7432 RANGE cpu 0 now
timestamp      value
1700000000000  42
(1 points)
$ nova-cli -p 7432 WRITE cpu 1700000060000 43
ERR READ_ONLY this server is a replica; write to 127.0.0.1:7422
```

`nova-cli -p 7432 REPLICA` shows whether it is connected and how far it is behind, in `behind_changes` and `behind_ms`.
A query on a replica can miss the last moments.

`replica_of` only counts for an empty directory. After that, the server remembers its role, which changes below.

## 3. Hand over on purpose

Such as for an update of the primary. No write is lost:

```text
$ nova-cli -p 7432 REPLICA PROMOTE
OK
$ nova-cli -p 7432 WRITE cpu 1700000060000 43
OK
$ nova-cli WRITE cpu 1700000120000 44
ERR REPLACED another server took over: the replica second. This one accepts no writes
```

**The programs have to write to the new primary now.** Change their address, or let a load balancer ask each server's
[`/ready?role=primary`](../OPERATIONS.md#replicas-and-load-balancers). The old primary becomes the replica:

```text
$ nova-cli REPLICA OF 127.0.0.1:7432
OK
```

## 4. When the primary is lost

`REPLICA PROMOTE` is refused then with `PRIMARY_UNREACHABLE`, which says how recent the data of the replica is. The
replica can't know whether the primary is really gone, or only the connection to it. So:

1. **Make sure that the old primary is off** and stays off. If both take writes, their data parts for good.
2. Send the replica `REPLICA PROMOTE FORCE`. It takes writes from then on. What only the lost server had is missing.
3. Send the programs to it.

When the old server is back, start it without letting programs reach it, and send it `REPLICA OF` with the address of
the new primary. It writes the changes that only it had into a file in `replaced/`, says how many there are, and gets a
new copy. `nova-server changes <file>` shows them, so that you can send again what still matters. If its disk is lost,
start it with an empty directory and `replica_of` instead.

## On two machines

- **Addresses and encryption.** Between machines, servers only connect with [encryption](network.md): `replica_of` names
  the port of `tls_listen`, such as `10.0.0.5:7425`, and the replica has `primary_tls = true`. If you made the
  certificate yourself, `primary_tls_ca` names it.
- **Password.** Make a user with only the right `replicate`. The replica logs in with `primary_user` and
  `primary_password_file`.
- Give **both** servers all of these settings, since each may follow the other one day.
- Both need a clock that is right, and the same default `retention`.
- **Watch it.** Alert if `nova_replicas` is 0 on the primary for a minute, and if `nova_replica_lag_seconds` grows on
  the replica.

[Replication](../COMMANDS.md#replication) has every command and answer.
