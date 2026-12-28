# Delete points

You can delete a wrong value, a time range, a whole series, or every series that matches. **Deleting can't be undone.**
So the steps are always the same: look, delete, and look again.

If points should go because they are old, [set a limit](expiry.md) instead.

## Before you start

To practice, start a server with a new directory, and not with your real data:

```bash
nova-server --data-dir ./practice
```

In another terminal, write a few points with one that is wrong. The times are in milliseconds:

```text
$ nova-cli BATCH 'cpu{host="web-01"}' 1700000000000 42 'cpu{host="web-01"}' 1700000060000 9999 'cpu{host="web-02"}' 1700000000000 58
OK
$ nova-cli WRITE 'cpu{host="web-03",env="test"}' 1700000000000 1
OK
```

## Delete one wrong value

Look at it first, with the same series and the same times:

```text
$ nova-cli RANGE 'cpu{host="web-01"}' 1700000060000 1700000060000
timestamp      value
1700000060000  9999
(1 points)
$ nova-cli DELETE 'cpu{host="web-01"}' 1700000060000 1700000060000
OK
$ nova-cli RANGE 'cpu{host="web-01"}' 0 now
timestamp      value
1700000000000  42
(1 points)
```

Both times belong to the range. For a longer range, use its first and last time.

If you know the right value, you don't have to delete. Write it with the same time, and it replaces the wrong one.

`DELETE` doesn't accept times such as `-1h`. They would have moved on since you looked.

## Delete a whole series

```text
$ nova-cli DELETE 'cpu{host="web-02"}' ALL
OK
```

This is exactly the series that you name. `DELETE cpu ALL` would leave `cpu{host="web-01"}` alone, because a metric
without labels is a series of its own.

## Delete every series that matches

`MATCHING` finds series like `QUERY` does. So let `QUERY` count first:

```text
$ nova-cli QUERY 'cpu{env="test"}' 0 now COUNT
cpu{env="test",host="web-03"}
timestamp  value
0          1

(1 series, 1 points)
$ nova-cli DELETE MATCHING 'cpu{env="test"}' ALL
OK
$ nova-cli QUERY cpu 0 now
cpu{host="web-01"}
timestamp      value
1700000000000  42

(1 series, 1 points)
```

**Check with `QUERY` and not with `LIST`.** `LIST` also knows labels that Redis clients gave a series with `TS.CREATE`,
and `DELETE` doesn't. So the two can find different series.

## What happens then

- Nobody can read the points anymore once you see `OK`, also after a restart.
- New points at the same times are kept. A deletion only applies to what was written before it.
- The values leave the files within 24 hours. `deletions_waiting` in [`/status`](../OPERATIONS.md#monitoring) is 0 when
  that is done.
- **Old logs can have them for longer.** With replicas, or with an archive for restores to a chosen moment, the server
  keeps logs in `kept-logs/` in the data directory, and deletes them by size and not by age. `deletions_waiting` doesn't
  count those. [Deleted points](../OPERATIONS.md#deleted-points) says which settings limit them.
- **Copies still have the points:** your own backups, and files that `nova-server repair` has kept. Delete them there
  too if you have to, for example because the law requires it.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| `OK`, but the points are still there | The series has other labels than you named. `nova-cli LIST SERIES cpu` shows the exact names. `OK` also comes if there was nothing to delete |
| `WRONG_ARITY` | The times or `ALL` are missing. Nova never deletes everything just because the range was left out |
| `DELETION_LIMIT` | Too many deletions wait until their points are gone from the files. Nova is making room, so try again after the time that the message names. Delete one long range instead of many single points, and one selector instead of many. If it stays like this, look for a [damaged file](../OPERATIONS.md#repairing-damaged-segments) or a [full disk](problems/waiting-for-room.md) in `/status` |
| `CHECKPOINT_FAILED` | [Points can't be moved from memory to disk](problems/checkpoint-failed.md), which a deletion has to wait for. Nothing was deleted. Try again once the disk works |
| `IO` | Nothing was deleted, but it can still take effect after a restart. Send it again |
| `TS.CREATE` says that a deleted series exists | It counts as existing until its values have left the files |

Programs delete in the same way: send `DELETE` with the [client that you use](../REDIS.md#commands).
