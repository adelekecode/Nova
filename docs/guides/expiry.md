# Keep data for a limited time

Nova keeps every point until you say for how long. There is one limit for everything, and you can set others for some
series. **Points that are too old disappear from results at once. A little later, they are deleted for good.**

## 1. Set a limit for everything

Put it in the [settings](settings.md), and restart the server:

```toml
retention = "30d"
```

The units are `ms`, `s`, `m`, `h`, `d`, `w`, and `y`. To try this guide, set it for one start. **Use a new directory**,
since Nova deletes older points from the one it has:

```bash
nova-server --data-dir ./practice --retention 30d
```

The age of a point counts from its own timestamp, and not from when it was written.

## 2. Write some points

```text
$ nova-cli WRITE 'cpu{env="prod"}' -40d 10
OK
$ nova-cli WRITE 'cpu{env="prod"}' -2d 20
OK
$ nova-cli WRITE 'cpu{env="test"}' -2d 30
OK
$ nova-cli WRITE 'cpu{env="test"}' now 40
OK
$ nova-cli QUERY cpu -60d now
cpu{env="prod"}
timestamp      value
1797114567704  20

cpu{env="test"}
timestamp      value
1797114567655  30
1797287367744  40

(2 series, 3 points)
```

The point from 40 days ago was accepted, but is too old to be shown.

## 3. Set another limit for some series

Data from tests is only needed for a day, and the bills for ever:

```text
$ nova-cli RETENTION SET 'cpu{env="test"}' 1d
OK
$ nova-cli RETENTION SET billing.total forever
OK
$ nova-cli RETENTION
(all others)     30d
billing.total    forever
cpu{env="test"}  1d
$ nova-cli QUERY 'cpu{env="test"}' -60d now
cpu{env="test"}
timestamp      value
1797287367744  40

(1 series, 1 points)
```

These limits are stored in the database and stay after a restart. If several match a series, the one with the most
conditions counts.

## 4. Undo a mistake

If a limit was too short, raise it again. The points are back:

```text
$ nova-cli RETENTION SET 'cpu{env="test"}' 7d
OK
$ nova-cli QUERY 'cpu{env="test"}' -60d now
cpu{env="test"}
timestamp      value
1797114567655  30
1797287367744  40

(1 series, 2 points)
```

**You have 10 minutes for this.** Nova deletes nothing until the limits have stayed the same for that long. If you need
more time to think, stop the server: the 10 minutes start again with the next start. `expiry_delay_ms` changes them.

To go back to the limit for everything, remove the other one:

```text
$ nova-cli RETENTION REMOVE 'cpu{env="test"}'
OK
```

## When the disk space is free

Within minutes, if a large part of a file has expired, and after about a day otherwise. If nothing is written anymore,
the last files stay. `segment_file_bytes` in [`/status`](../OPERATIONS.md#monitoring) shows how much the files take.

## If something goes wrong

| You see | Reason, and what to do |
| --- | --- |
| New points disappear at once | Their timestamps are probably in seconds. Nova counts in milliseconds, so they look like points from 1970. Write them again with the right times |
| A limit doesn't apply to a series | Another limit with more conditions does. `RETENTION` lists them. A limit that a Redis client gave a series with `TS.CREATE` comes before all others, and isn't in that list |
| `UNKNOWN_RULE` when removing | `REMOVE` needs exactly the conditions that `RETENTION` shows |
| The server doesn't start, with `MISSING_RULES` | Both copies of the file with the limits are gone. [What to do](not-starting.md#bring-the-limits-back) |

To remove certain points now, and not by their age, [delete them](deleting.md).
