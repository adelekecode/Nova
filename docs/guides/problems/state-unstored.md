# The state of replication isn't stored

```text
problem: /var/lib/nova/REPLICATION names another state than this server keeps, since it couldn't be put back after a change that failed (Input/output error (os error 5)). It is written again every second until that works; see docs/guides/problems/state-unstored.md
```

A change of this server's role failed, such as a promotion, and the file `REPLICATION` in the data directory, which says
the role after a restart, couldn't be set back to the role that the server keeps. The server goes on in the role that
it keeps, and writes that role to the file again every second. `REPLICA` shows `state_unstored=true`, and the metric
`nova_replication_state_unstored` is 1, until a write succeeds. The disk failed a write, not only ran full: the
change made room for its own file.

## Is data at risk?

Not while the server runs. A restart before the file is written again reads the role of the change that failed, which
the server didn't take. With [automatic failover](../../COMMANDS.md#automatic-failover), the voters still decide which
server takes writes after a restart. Without it, a server that restarts as a primary takes writes beside the one that
went on.

## What to do

1. Don't restart the server while the line shows, unless it has stopped anyway.
2. Look at the disk: the log says which write failed. `dmesg` or the system's log tells more about errors of the disk.
3. Once the disk works again, the line goes by itself within a second.

## When it is over

The line goes, and the log says that the state of replication is stored again as this server keeps it.
