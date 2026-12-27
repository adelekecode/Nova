# Two servers accept writes

```text
problem: the old primary 10.0.0.5:7422 still accepts writes, since it never began to hand over before this server took over: two servers accept writes. REPLICA OF on it, naming this server, makes it follow and sets aside what only it has; see docs/guides/problems/two-primaries.md
```

This server became the primary with `REPLICA PROMOTE FORCE` while its old primary was away, and the old primary had not
begun to hand over. When the old one runs again, the new one calls it. The old one answers that it is still the primary,
and goes on accepting writes, since it can't tell this server from a copy of a replica's disk that someone promoted on
another machine. Only a person can tell. The line shows on the new primary, and `REPLICA` there shows
`old_primary_writes`. Without [automatic failover](../../COMMANDS.md#automatic-failover) Nova doesn't decide this by
itself. Redis doesn't either: a promoted replica leaves its old master a master until someone tells it.

## Is data at risk?

Yes. Clients that write to the old primary write to a server that the new one doesn't follow, so the two histories part
from the moment the new one took over. Nothing is deleted, but each has writes that the other lacks.

## What to do

1. Decide which server is the primary. Usually it is the new one, which clients were sent to.
2. Send clients to it, and only to it.
3. Send `REPLICA OF <new primary>` to the old one. It writes what only it has to a file in `replaced/` of its data
   directory, and follows the new one. `nova-server changes <file>` prints those writes as commands, to send again those
   that matter. See [following another primary](../../COMMANDS.md#following-another-primary).
4. If the new server was a copy that nobody should use, stop it instead, and delete its data directory.

## When it is over

The new primary goes on calling the old one, at most once a minute, and the line goes within a minute once the old one
follows it, or at once if this server is no longer the primary. On the old one, `nova-cli REPLICA` shows
`role=replica`.
