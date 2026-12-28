# RFC 0006: Health and metrics

- Status: implemented in `crates/server`, `crates/engine`, and `crates/metrics`
- Roadmap: Milestones 2 and 9

## Problem

`INFO` shows how much is stored, but not how the server is doing. When writes are slow or refused, nothing
tells whether the disk, the memory limit, or the number of clients is the reason. Service managers can't
tell a server that is replaying its log from one that hangs.

## Goals

- Show enough to explain why commands are slow or refused.
- Work with Prometheus and with the health checks of service managers and containers without an adapter.
- Answer while the database is being opened and while it closes.
- Cost nothing that can be measured on the path of a command.

## Non-goals

- Reading or writing data over HTTP.
- Authentication and encryption, which Milestone 10 covers for all of Nova.
- Metrics of the operating system, such as processor use.

## Design

`status_listen` sets an address for a small HTTP server. It is off by default.

| Path | Answer |
| --- | --- |
| `/health` | 200, or 503 if only a restart can make the server work again |
| `/ready` | 200 while the server accepts commands, 503 while it starts or stops or is unhealthy |
| `/metrics` | All metrics in the OpenMetrics 1.0 text format |
| `/status` | A summary for people, with current problems in plain words |

It starts before the database is opened and ends after it is closed. Replaying a log can take a while, and a
service manager that only sees refused connections would restart the server over and over.

### What counts as healthy

The server is unhealthy if the task that stores writes or one of the engine's background threads has ended.
That only happens because of a bug, and none of them starts again by itself.

A full or failing disk makes the server neither unhealthy nor unready. A restart wouldn't help, and reads
still work. If it became unready, clients would stop sending writes, and only a successful write shows that
the disk works again. `nova_failing` is there for alerts instead, and `/status` gives the reason.

### Metrics

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_build_info` | info | Version, commit, compiler, and profile |
| `nova_start_time_seconds` | gauge | When the server started |
| `nova_ready` | gauge | The same as `/ready` |
| `nova_connections` | gauge | Open connections |
| `nova_connections_before_login` | gauge | Those of them that still have to log in |
| `nova_http_connections` | gauge | Those of them that use [HTTP](../HTTP.md) |
| `nova_http_body_bytes{part}` | gauge | Memory that is reserved for the requests over HTTP, by `part`: `bodies` that arrive, and the `points` in them until those are stored. This and the next three are missing without `http_listen` |
| `nova_http_body_limit_bytes{part}` | gauge | The most that all of them may reserve [together](../HTTP.md#memory-for-requests). Less while memory is short on the machine. A request that needs more goes on alone |
| `nova_http_bodies_without_room_total{part}` | counter | Requests that waited because others had this memory |
| `nova_http_bodies_refused_total{part}` | counter | Those of them that waited too long, and got the status 503 |
| `nova_prometheus_samples_total` | counter | Samples that [Prometheus](../PROMETHEUS.md) sent, by `result`: `stored` or `refused` |
| `nova_prometheus_refused_total` | counter | What Nova couldn't store of that, by `reason`. Also counts native histograms and exemplars |
| `nova_promql_unsupported{name}` | counter | Queries in PromQL that were refused because Nova doesn't support this part of them |
| `nova_connections_accepted_total` | counter | Accepted connections |
| `nova_max_connections` | gauge | How many can be open at once: `max_connections`, or fewer if the system allows [fewer open files](../OPERATIONS.md#open-files) |
| `nova_connections_refused_total` | counter | Connections that were refused because there were that many, and none was idle |
| `nova_connections_evicted_total{limit}` | counter | Connections that were closed to make room for others, by `limit`: `max_connections` for idle ones, `before_login` for ones that hadn't logged in |
| `nova_waiting_bytes` | gauge | Memory for answers that wait for clients, without the first 64 KiB of each connection |
| `nova_max_waiting_bytes` | gauge | The most that they may take together. Less while memory is short on the machine |
| `nova_answers_without_room_total` | counter | Answers that didn't fit into that, and waited for room or for their turn to go on without |
| `nova_answers_refused_total` | counter | Those of them that found no room in time. The query was refused, or the connection closed |
| `nova_user_connections` | gauge | Connections that are logged in as a user with [limits](../OPERATIONS.md#users), by `user` |
| `nova_user_max_connections` | gauge | That user's `max_connections`, if it has one |
| `nova_user_connections_refused_total` | counter | Logins of the user that `max_connections` refused |
| `nova_user_waiting_bytes` | gauge | Memory for answers that wait for the user's clients |
| `nova_user_max_waiting_bytes` | gauge | That user's `max_waiting_bytes`, if it has one |
| `nova_user_answers_without_room_total`, `nova_user_answers_refused_total` | counter | The same as for all clients, for answers that didn't fit into the user's `max_waiting_bytes` |
| `nova_writes_without_writer_total` | counter | Writes that their connection stored, because no other write was waiting. Only with `fast` |
| `nova_command_duration_seconds` | histogram | Time from reading a command to having its response, by `command` |
| `nova_commands_in_progress` | gauge | Commands that run or wait, by `command` |
| `nova_errors_total` | counter | Error responses, by `command` and `code` |
| `nova_queries_running` | gauge | Queries that don't wait for others |
| `nova_max_concurrent_queries` | gauge | How many of them there may be. Fewer while memory is short on the machine |
| `nova_max_query_memory_bytes` | gauge | How much memory each may use. Less while memory is short on the machine |
| `nova_query_wait_seconds` | histogram | Time that queries waited for others |
| `nova_request_buffer_bytes` | gauge | Memory that is reserved for requests that have only partly arrived, and for those that wait to be stored, except over HTTP |
| `nova_request_buffer_limit_bytes` | gauge | How much that may be now. A connection that needs more waits |
| `nova_request_buffers_closed_total` | counter | Connections that were closed because a request took too long to arrive, or answers too long to be taken, while others waited for the memory of the requests |
| `nova_waiting_query_bytes` | gauge | Memory for what clients asked for in queries and administrative commands that wait for others, except over HTTP |
| `nova_waiting_query_limit_bytes` | gauge | How much that may be now |
| `nova_waiting_queries_refused_total` | counter | Queries and administrative commands that were refused because those that waited left no room |
| `nova_query_points_scanned_total` | counter | Points that successful queries read |
| `nova_points_written_total` | counter | Points that were stored and acknowledged |
| `nova_log_append_duration_seconds` | histogram | Time to write a group, and to synchronize it unless the durability is `fast` |
| `nova_log_append_writes` | histogram | Writes in each group |
| `nova_log_written_bytes_total` | counter | Bytes added to logs |
| `nova_log_append_failures_total` | counter | Groups that could not be stored |
| `nova_log_sync_duration_seconds` | histogram | Time of synchronizations that writes don't wait for, with `fast` |
| `nova_log_sync_failures_total` | counter | Failed attempts |
| `nova_log_cut_bytes_total` | counter | Bytes that a start cut from the end of a log, because they were damaged and never synchronized |
| `nova_damaged_logs_removed_total` | counter | Damaged logs whose kept files Nova deleted, the oldest first, because the disk was full |
| `nova_damaged_logs` | gauge | Logs in which writes can be missing. Nova keeps them until someone deletes them |
| `nova_damaged_log_file_bytes` | gauge | Size of the files that are kept for them |
| `nova_unsynced_seconds` | gauge | Age of the oldest acknowledged write that losing power would undo |
| `nova_max_unsynced_seconds` | gauge | How old it may become, from `max_unsynced_ms`. Only with the durability `fast` |
| `nova_copies_healed_total` | counter | Copies of small files, such as the manifest, that were missing, damaged, or older at the start, and were written again from the other copy |
| `nova_segments_given_up_total` | counter | Segments whose files stayed missing or damaged for so long that they were given up while the server ran |
| `nova_index_copies_repaired_total` | counter | Copies of the indexes of segments that were damaged, or of other segments, and were written again from the segments |
| `nova_memory_wait_seconds_total` | counter | Time that writes waited for memory to become free |
| `nova_checkpoint_wait_seconds` | histogram | Time that a segment in memory waited until writing it to disk started |
| `nova_checkpoint_duration_seconds` | histogram | Time to write a segment from memory to disk |
| `nova_checkpoint_written_bytes_total` | counter | Bytes of those segments |
| `nova_checkpoint_failures_total` | counter | Failed attempts |
| `nova_merge_duration_seconds` | histogram | Time to merge segments |
| `nova_merge_written_bytes_total` | counter | Bytes of merged segments |
| `nova_merge_failures_total` | counter | Failed attempts |
| `nova_points_expired_total`, `nova_series_expired_total` | counter | Points that were removed because they had [expired](0008-data-expiry.md), and series without any points left |
| `nova_deletions_total` | counter | [Deletions](0013-deleting-points.md) that were accepted |
| `nova_deletions_waiting` | gauge | Deletions whose points may still be in a file |
| `nova_points_deleted_total`, `nova_series_deleted_total` | counter | Points that were removed because they were deleted, and series without any points left |
| `nova_backup_last_success_timestamp_seconds` | gauge | Time of the newest complete [backup](0020-backup-and-restore.md), or 0 if there is none. This and the next five are only there if the server has a directory for backups |
| `nova_backup_damaged_blocks` | gauge | Blocks in it that were damaged in the database |
| `nova_backup_left_out_segments` | gauge | Segments of the database that it lacks, because they couldn't be read |
| `nova_backup_duration_seconds` | gauge | How long the last one took. Missing after a restart, or if it failed |
| `nova_backup_bytes_total` | counter | Bytes of complete backups |
| `nova_backup_failures_total` | counter | Backups that failed |
| `nova_rollup_lag_seconds{rollup}` | gauge | Age of the time before which every point is in a [rollup](0019-rollups.md). Missing while it catches up |
| `nova_rollup_points_total` | counter | Values of rollups that were stored |
| `nova_rollup_late_points_total` | counter | Points that arrived after something of their period was deleted, so that no rollup has them |
| `nova_rollup_skipped_periods_total` | counter | Periods that a rollup left as they were, because a block of their points is damaged |
| `nova_blocks_read_total` | counter | Blocks that reads needed from disk |
| `nova_reads_repeated_total` | counter | Blocks that were damaged when read, and were [read again](../OPERATIONS.md#repairing-damaged-segments) |
| `nova_incomplete_answers_total` | counter | Queries whose answers lack points that can't be read, also if they were refused because of that |
| `nova_metric_names`, `nova_series`, `nova_points` | gauge | What is stored |
| `nova_max_series` | gauge | How many series there may be. `max_memory_bytes` can allow fewer, so alert on `nova_series_nearly_full` |
| `nova_memory_bytes`, `nova_memory_limit_bytes` | gauge | Estimated memory, and when writes have to wait |
| `nova_memory_short` | gauge | Whether series and the indexes of segments leave so little memory that writes are refused, or may be soon |
| `nova_memory_level` | gauge | How short memory is on the machine, from 0 to 3. Nova [uses less](../OPERATIONS.md#when-memory-gets-short) at each level |
| `nova_allocator_allocated_bytes`, `nova_allocator_active_bytes`, `nova_allocator_resident_bytes`, `nova_allocator_retained_bytes` | gauge | Memory as jemalloc counts it, which Nova uses on Linux: in blocks in use, in the pages with such blocks, in all pages from the system, and given back to it. [How to read them](../OPERATIONS.md) |
| `nova_series_nearly_full` | gauge | Whether 80% of the series exist that `max_series` or `max_memory_bytes` allow |
| `nova_segments_waiting` | gauge | Segments in memory that wait for the disk |
| `nova_segments`, `nova_segment_file_bytes` | gauge | Segments on disk |
| `nova_merges_waiting`, `nova_merge_waiting_bytes` | gauge | Merges that would run if no new segments came, and the bytes they would read |
| `nova_unusable_segments` | gauge | Those of them that can't be read |
| `nova_gaps`, `nova_points_missing` | gauge | Blocks that can't be read, and the points in them |
| `nova_segments_to_give_up`, `nova_give_up_hours_left` | gauge | Segments that can't be read and whose failed tries count toward giving them up, and the fewest hours of tries left before one is, or 0 |
| `nova_log_file_bytes` | gauge | Size of all logs |
| `nova_disk_free_bytes`, `nova_disk_size_bytes` | gauge | The disk with the database. Missing on systems that don't tell |
| `nova_disk_limit_bytes`, `nova_disk_low` | gauge | [Limits on free space](0012-full-and-slow-disks.md#two-limits), and whether less is left, by `limit`: `warning` or `minimum` |
| `nova_failing` | gauge | Whether the last attempt failed, by `task`: `log`, `sync`, `checkpoint`, `merge`, `reload`, or `rollup` |
| `nova_certificate_expiry_timestamp_seconds` | gauge | Until when clients accept the certificate. Missing without one |

Writes wait in one queue, so `nova_commands_in_progress` for `write` and `batch` is the length of that queue
plus the group being stored. Errors that end a connection have `command="none"`, and requests that can't be
parsed have `command="invalid"`.

Labels only have values that are fixed in the code, so clients can't create more.

### Counting

Counters and the buckets of histograms are single atomic numbers. A command updates four of them, and a group
of writes six more. Only errors, and the result of each group, also take a lock that is held for a few
instructions. The total of a histogram is the sum of its buckets, so the two always agree.

## Failure modes

- If the status address can't be used, the server doesn't start.
- Requests have 10 seconds and 8 KiB, and at most 64 are handled at once. Their connections don't count
  against `max_connections`, so a server with too many clients can still be observed.
- If the process has no file handles left, new status connections wait like all others. This used to stop
  the whole server. Now both listeners try again every half second, and existing connections go on.

## Compatibility

Nothing changes unless `status_listen` is set. Until version 1.0, metrics can still be renamed.

## Security

There was no authentication at first. Since [part 2 of RFC 0010](0010-passwords-and-encryption.md#the-status-address),
`/metrics` and `/status` need a login if other machines can reach the address and the server has a password. The
answers contain no points, names of series, or values, but they show the version, the amount of data, error messages
that can contain file paths, and how busy the server is. Bind to a local or private address. Requests can't change
anything.

## Testing

- The states are checked from before a database is opened until after it is closed.
- The exact numbers are checked after a known sequence of commands, including refused ones.
- The metrics are checked against the rules of the format: one description for each, no duplicates, and the
  right suffix for each type.
- A real server gets a log that can't grow, and then too few file handles. It has to report the first, and to
  keep working in both cases.
- The engine's failures are injected, and must be reported until they end.

## Measurements

Apple M4 laptop, release builds before and after this change, taking turns. Medians.

| | Before | After |
| --- | ---: | ---: |
| `PING`, 200,000 sent at once | 0.79 µs | 0.83 µs |
| `RANGE` of one point, 200,000 sent at once | 1.12 µs | 1.19 µs |
| Writes, 32 clients with 10 points at a time | 38,300 points/s | 38,500 points/s |

A command takes about 0.05 µs longer, and the difference in writes is noise. Reading all metrics takes 0.14 ms
with 100,000 series, and returns 20 KB however many there are.

After a kill with 2,100,000 points in the log, the status address answered within 4 ms of starting the server.
`/ready` changed from `starting` to `ready` after 228 ms.

## Alternatives

- **The `prometheus` or `metrics` crates and an HTTP framework.** They bring in many more dependencies than
  the few hundred lines that are needed here.
- **A command in Nova's own protocol.** Monitoring systems would need an adapter, and it couldn't answer
  before the database is open or when all connections are taken.
- **On by default.** This would open a second port, without authentication, that people don't expect, and
  make two servers on one machine conflict.
- **The older Prometheus text format.** Prometheus has read OpenMetrics since 2018, and it is the one with a
  specification.

## Unresolved questions

- Percentiles for each metric name or client, which would need a limit on their number.
