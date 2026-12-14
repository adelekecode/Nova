# Running Nova

How to start, configure, watch, and repair a server. [COMMANDS.md](COMMANDS.md) describes what clients
can send.

## Starting and stopping

Nova listens on `127.0.0.1:7422` and stores data under `./nova-data` by default. Use `--listen`
and `--data-dir` to change those server values. Pass `--no-banner` to `nova-server` to suppress
the startup banner.

Only one server can use a data directory at a time. Nova locks it through a `nova.lock` file, and a
second server pointed at the same directory exits with an error. The lock is released when the
process ends, even after a crash, so a leftover `nova.lock` is harmless and never needs deleting.

Ctrl-C and `SIGTERM` both shut the server down cleanly. It stops accepting connections, gives active
ones up to five seconds to finish, then performs a final flush and exits.

## Durability

`--durability` selects when the server confirms a write. Killing the server never loses a confirmed write.
The modes differ in what happens when the machine loses power:

| Mode | Confirmed | After losing power |
| --- | --- | --- |
| `always` | after a disk sync for each write | Nothing is lost |
| `group` (default) | after a disk sync that waiting writes share | Nothing is lost |
| `unsafe` | before the disk sync | The last writes are lost |

With `unsafe`, confirmed writes that can be lost were all made within one second, or the period that
`--max-unsynced-ms` sets. If the disk is too slow for that, writes wait for it. After losing power, the log
can also need a [repair](#repairing-a-damaged-log) before the server starts. Only use it for data that you
can afford to lose.

On an Apple M4 laptop, one client that waits for each answer stores about 220 points per second with `group` and
34,000 with `unsafe`. With 64 clients, it is 7,800 and 167,000
([results](../benchmarks/results/2026-12-13-durability-modes/README.md)). Sending points in batches helps in every
mode. [RFC 0007](rfcs/0007-durability-modes.md) describes each guarantee.

## Monitoring

Nova can answer HTTP requests about itself on a separate address. This is off by default:

```bash
cargo run -p nova-server -- --status-listen 127.0.0.1:7423
```

| Path | Answer |
| --- | --- |
| `/health` | 200, or 503 if the server has to be restarted |
| `/ready` | 200 while the server accepts commands, or 503 while it starts or stops |
| `/metrics` | Metrics for Prometheus and other systems that read OpenMetrics |
| `/status` | A summary, and what is wrong at the moment |

A full disk doesn't change the first two, because reads still work. To find out about it, alert on
`nova_failing`. [RFC 0006](rfcs/0006-health-and-metrics.md) lists every metric.

There is no password, so only use an address that others can't reach. Both addresses need file handles, one
for each connection. If the limit is low (`ulimit -n`), new clients have to wait until others leave.

## Repairing a damaged log

If the log is damaged, the server refuses to start instead of guessing what is missing. With the
server stopped, see what is damaged and what can be recovered. This checks every log that isn't in
segments yet:

```bash
cargo run -p nova-server -- repair --data-dir ./nova-data
```

This changes nothing. Add `--apply` to keep every intact write, including those after the damage,
and drop the rest. The original log is kept next to the new one as `nova.wal.damaged-1`, so a repair
needs enough free space for a second copy of the log. The command exits with 0 if the log is intact
or was repaired, 2 if it found damage and left it in place, and 1 on errors.

If a damaged write had replaced an earlier value, the earlier value becomes visible again.

## Repairing damaged segments

Segments are the compressed files that points move to from memory. If a part of one is damaged, the server still
starts, but reads that need that part fail with `CORRUPT` and name the file. The same command finds and repairs this.
Stop the server first:

```bash
cargo run -p nova-server -- repair --data-dir ./nova-data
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

This changes nothing. Add `--apply` to write a new segment without the damaged blocks. **The points in those blocks
are lost**, so restore a backup instead if you have a recent one. What else to know before using it:

- **Earlier values can come back.** If a point was written twice, an older segment may still hold the first value. It
  becomes visible again if the second one is lost. The report counts these values and shows the first ten for each
  block. It can't tell which of them had really been replaced, and it doesn't look into the logs. A newer value in a
  log stays in use. After the repair, `RANGE` shows every value in that time.
- **Originals are kept** next to the new segments, with `.damaged-1` added to their names. Nova never reads or deletes
  them. Delete them once you don't need them anymore. A repair needs enough free space for a second copy of each
  damaged segment.
- **Some damage can't be repaired.** If the start, the index, or the end of a segment is damaged, or the file is
  missing or shorter than it was, nothing shows reliably what it held. The server doesn't start in that case, and
  `repair` names the file and changes no segment. Restore the data directory from a backup. The same applies if
  the file can't be read or was written by a newer version of Nova.
- **An interrupted repair** can be repeated. Each segment is replaced in one step, after the new one was read back
  as a check.

Logs and segments are repaired independently, and the exit codes are the same for both.

## Listing segments

With the server stopped, this lists every segment in use, oldest first, with its size, its number of series and
points, and its first and last time. `--series` adds the points and times of each series:

```bash
cargo run -p nova-server -- segments --series --data-dir ./nova-data
```

Where two segments have a point for the same series and time, the one that is listed later is used. The command only
reads the index of each segment, so it is fast but finds only damage to that. It exits with 0, with 2 if a segment
can't be opened, and with 1 on errors.

## Configuration file

`nova-server` can also read a TOML config file:

```toml
listen = "127.0.0.1:7422"
data_dir = "./nova-data"
status_listen = "127.0.0.1:7423"
no_banner = false
durability = "group"
max_unsynced_ms = 1000
max_connections = 1024
max_request_bytes = 8192
client_idle_timeout_ms = 60000
max_series = 1000000
max_series_per_metric = 100000
max_values_per_label = 100000
max_memory_bytes = 1073741824
max_segment_points = 1000000
max_segment_bytes = 67108864
max_concurrent_queries = 4
max_query_series = 10000
max_query_scanned_points = 50000000
max_query_result_points = 1000000
max_query_memory_bytes = 268435456
query_timeout_ms = 30000
```

Pass it with `--config path/to/nova.toml` or `NOVA_CONFIG`. Configuration precedence is explicit:
defaults, then config file, then environment variables, then command-line flags. Supported
environment overrides are `NOVA_LISTEN`, `NOVA_DATA_DIR`, `NOVA_STATUS_LISTEN`,
`NOVA_NO_BANNER`, `NOVA_DURABILITY`, `NOVA_MAX_UNSYNCED_MS`, `NOVA_MAX_CONNECTIONS`,
`NOVA_MAX_REQUEST_BYTES`, `NOVA_CLIENT_IDLE_TIMEOUT_MS`, `NOVA_MAX_SERIES`,
`NOVA_MAX_SERIES_PER_METRIC`, `NOVA_MAX_VALUES_PER_LABEL`, `NOVA_MAX_MEMORY_BYTES`,
`NOVA_MAX_SEGMENT_POINTS`, `NOVA_MAX_SEGMENT_BYTES`, `NOVA_MAX_CONCURRENT_QUERIES`,
`NOVA_MAX_QUERY_SERIES`, `NOVA_MAX_QUERY_SCANNED_POINTS`, `NOVA_MAX_QUERY_RESULT_POINTS`,
`NOVA_MAX_QUERY_MEMORY_BYTES`, and `NOVA_QUERY_TIMEOUT_MS`.
