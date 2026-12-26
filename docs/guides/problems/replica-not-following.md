# A replica doesn't follow its primary

```text
problem: this replica hasn't followed its primary 10.0.0.5:7422 for 300 seconds: its copy needs 2960647 bytes on the disk, which has 1933312 free. It tries again by itself; see docs/guides/problems/replica-not-following.md
```

The replica has had no working connection to its primary, or something stopped it, for at least a minute. A restart or
an update of the primary takes less, and doesn't show this line. While the primary makes a copy for the replica, which
can take long, the replica hears from it every second and follows as far as it can, so that isn't this problem either.
The metric `nova_failing{task="replication"}` is 1 from the first moment.

## Is data at risk?

Not on the primary. But the replica gets further behind, so it would lose more if it took over now, and until it
follows again the stream has one server with data fewer. `/ready` on the replica says 503 once it is further behind than
`max_replica_lag_ms`, so load balancers stop sending it reads.

## What to do

1. Read the reason in the line. On the replica, `nova-cli REPLICA` shows the same as `failure=`, and `/status` as
   `primary_failure`. While a copy from the primary comes, `REPLICA` shows `copy_received_bytes` and `copy_bytes` in
   place of `behind_changes`, `/status` shows `copy_receiving`, and `connected=true` then means that the copy moves on,
   not that the replica is up to date.
2. **It can't connect to the primary:** check that the primary runs, that the address in the line is right, and that
   the network between the two lets it through. With a password on the primary, the replica's `primary_password_file`
   has to hold it.
3. **Its copy needs room on the disk:** a copy goes beside the data that the replica has, which goes only once the copy
   is in place. Make room on the replica's disk, or give it a larger one. It asks for the copy again as soon as the disk
   has the room, at the latest at the time that `/status` shows as `copy_waits_for_room`.
4. **It refused a change of the primary:** the line names it and its code. Most often the primary is newer than the
   replica. Update the replica, since replicas are updated first, as in [the guide to upgrades](../upgrades.md). It asks
   for a new copy by itself.
5. **The primary refused it with `DIVERGED`:** the replica has changes after the history that it shares with the
   primary. It goes on by itself: it writes those changes to a file of their own in `replaced/` of its data directory,
   gets a new copy, and follows again once the copy is in place. The line names the file; `nova-server changes <file>`
   prints its changes as commands, so that you can decide which to send to the primary again. It does so at most once a
   day: if the primary refuses it again within a day, the line says when it tries again. It first stores how often it
   did so; if it can't, as on a full disk, it sets nothing aside and the line says why. If its logs lack some of those
   changes, the line says `CHANGES_LOST`, and the replica keeps its data as it is: keep its directory if they matter,
   and start a new replica with an empty one.
6. **It belongs to another database:** the line says `OTHER_STREAM`. The replica changes nothing, and stays refused
   until its `replica_of` names a primary of its own database, or it starts with an empty directory.
7. **An old primary after a takeover:** see [what it does](../../OPERATIONS.md#an-old-primary-after-a-takeover). If
   `rejoin_failing` is shown, it can't follow by itself.

## When it is over

The line goes as soon as the replica follows again, and `nova_failing{task="replication"}` is 0. `nova-cli REPLICA`
shows `connected=true`, and `behind_changes` gets smaller until it is near 0.
