# Metrics

Everything that `/metrics` says. [Monitoring](OPERATIONS.md#monitoring) explains how to turn it on, and
[deploy/grafana](../deploy/grafana/README.md) has dashboards and alerts that use it.

**Start with these.** The [alerts](../deploy/grafana/README.md#alerts) have rules for them:

| Metric | Look at it when |
| --- | --- |
| `up` | It is 0: Prometheus can't reach Nova. This one comes from Prometheus, so it also says when Nova is gone |
| `nova_failing` | It is 1: [something that Nova tried failed](#what-nova_failing-says) |
| `nova_disk_low` | It is 1: the [disk](guides/full-disk.md) fills up |
| `nova_memory_short`, `nova_series_nearly_full` | It is 1: new series are refused, or will be soon |
| `nova_unusable_segments`, `nova_gaps`, `nova_damaged_logs` | It is above 0: something is damaged, and points can be missing |
| `nova_backup_last_success_timestamp_seconds` | It is too long ago for you |

A **counter** only grows, and starts from 0 when the server starts, so look at its `rate`. A **gauge** goes up and down.
A **histogram** has three metrics, whose names end with `_bucket`, `_count`, and `_sum`. An **info** is always 1, and
its labels say something. Names in braces, such as `{part}`, are labels. Words such as *segment*, *block*, and *log* are
explained in [ARCHITECTURE.md](../ARCHITECTURE.md#words). Until version 1.0, metrics can still be renamed.

## The server

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_build_info` | info | Version, commit, compiler, and profile |
| `nova_start_time_seconds` | gauge | When the server started |
| `nova_ready` | gauge | The same as `/ready` |

## Connections and commands

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_connections` | gauge | Open connections |
| `nova_connections_before_login` | gauge | Those of them that still have to log in |
| `nova_connections_accepted_total` | counter | Accepted connections |
| `nova_max_connections` | gauge | How many can be open at once: `max_connections`, or fewer if the system allows [fewer open files](OPERATIONS.md#open-files) |
| `nova_connections_refused_total` | counter | Connections that were refused because there were that many, and none was idle |
| `nova_connections_evicted_total{limit}` | counter | Connections that were closed to make room for others, by `limit`: `max_connections` for idle ones, `before_login` for ones that hadn't logged in |
| `nova_command_duration_seconds` | histogram | Time from reading a command to having its response, by `command` |
| `nova_commands_in_progress` | gauge | Commands that run or wait, by `command` |
| `nova_errors_total` | counter | Error responses, by `command` and `code` |

Writes wait in one queue, and those that wait together are stored as one *group*. So `nova_commands_in_progress` for
`write` and `batch` is the length of that queue plus the group that is being stored. Errors that end a connection have
`command="none"`, and requests that Nova couldn't understand have `command="invalid"`.
[COMMANDS.md](COMMANDS.md#formats-and-limits) says what each `code` means.

## Queries and reads

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_queries_running` | gauge | Queries that don't wait for others |
| `nova_max_concurrent_queries` | gauge | How many of them there may be. Fewer while memory is short on the machine |
| `nova_max_query_memory_bytes` | gauge | How much memory each may use. Less while memory is short on the machine |
| `nova_query_wait_seconds` | histogram | Time that queries waited for others |
| `nova_query_points_scanned_total` | counter | Points that successful queries read |
| `nova_blocks_read_total` | counter | Blocks that reads needed from disk |
| `nova_reads_repeated_total` | counter | Blocks that were damaged when read, and were [read again](OPERATIONS.md#repairing-damaged-segments) |
| `nova_incomplete_answers_total` | counter | Queries whose answers lack points that can't be read, also if they were refused because of that |

## Memory for answers and requests

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_waiting_bytes` | gauge | Memory for answers that wait for clients, without the first 64 KiB of each connection |
| `nova_max_waiting_bytes` | gauge | The most that they may take together. Less while memory is short on the machine |
| `nova_answers_without_room_total` | counter | Answers that didn't fit into that, and waited for room or for their turn to go on without |
| `nova_answers_refused_total` | counter | Those of them that found no room in time. The query was refused, or the connection closed |
| `nova_request_buffer_bytes` | gauge | Memory that is reserved for requests that have only partly arrived, and for those that wait to be stored, except over HTTP |
| `nova_request_buffer_limit_bytes` | gauge | How much that may be now. A connection that needs more waits |
| `nova_request_buffers_closed_total` | counter | Connections that were closed because a request took too long to arrive, or answers too long to be taken, while others waited for the memory of the requests |
| `nova_waiting_query_bytes` | gauge | Memory for what clients asked for in queries and administrative commands that wait for others, except over HTTP |
| `nova_waiting_query_limit_bytes` | gauge | How much that may be now |
| `nova_waiting_queries_refused_total` | counter | Queries and administrative commands that were refused because those that waited left no room |

## Requests over HTTP, and Prometheus

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_http_connections` | gauge | Open connections that use [HTTP](HTTP.md) |
| `nova_http_body_bytes{part}` | gauge | Memory that is reserved for the requests over HTTP, by `part`: `bodies` that arrive, and the `points` in them until those are stored. This and the next four are missing without `http_listen` |
| `nova_http_body_limit_bytes{part}` | gauge | The most that all of them may reserve [together](HTTP.md#memory-for-requests). Less while memory is short on the machine. A request that needs more goes on alone |
| `nova_http_bodies_without_room_total{part}` | counter | Requests that waited because others had this memory |
| `nova_http_bodies_refused_total{part}` | counter | Those of them that waited too long, and got the status 503 |
| `nova_http_bodies_too_slow_total{part}` | counter | Requests that were refused because their body held this memory for longer than `client_idle_timeout_ms`, while others waited for it |
| `nova_prometheus_samples_total` | counter | Samples that [Prometheus](PROMETHEUS.md) sent, by `result`: `stored` or `refused` |
| `nova_prometheus_refused_total` | counter | What Nova couldn't store of that, by `reason`. Also counts native histograms and exemplars |
| `nova_promql_unsupported{name}` | counter | Queries in PromQL that were refused because Nova doesn't support this part of them |

## Users with limits

Only for users with [limits](OPERATIONS.md#users) of their own.

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_user_connections` | gauge | Connections that are logged in as a user with [limits](OPERATIONS.md#users), by `user` |
| `nova_user_max_connections` | gauge | That user's `max_connections`, if it has one |
| `nova_user_connections_refused_total` | counter | Logins of the user that `max_connections` refused |
| `nova_user_waiting_bytes` | gauge | Memory for answers that wait for the user's clients |
| `nova_user_max_waiting_bytes` | gauge | That user's `max_waiting_bytes`, if it has one |
| `nova_user_answers_without_room_total`, `nova_user_answers_refused_total` | counter | The same as for all clients, for answers that didn't fit into the user's `max_waiting_bytes` |

## Writes and the log

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_writes_without_writer_total` | counter | Writes that their connection stored, because no other write was waiting. Only with `fast` |
| `nova_points_written_total` | counter | Points that were stored and acknowledged |
| `nova_log_append_duration_seconds` | histogram | Time to write a group, and to synchronize it unless the durability is `fast` |
| `nova_log_append_writes` | histogram | Writes in each group |
| `nova_log_written_bytes_total` | counter | Bytes added to logs |
| `nova_log_append_failures_total` | counter | Groups that could not be stored |
| `nova_log_sync_duration_seconds` | histogram | Time of synchronizations that writes don't wait for, with `fast` |
| `nova_log_sync_failures_total` | counter | Failed attempts |
| `nova_log_cut_bytes_total` | counter | Bytes that a start cut from the end of a log, because they were damaged and never synchronized |
| `nova_unsynced_seconds` | gauge | Age of the oldest acknowledged write that losing power would undo |
| `nova_max_unsynced_seconds` | gauge | How old it may become, from `max_unsynced_ms`. Only with the durability `fast` |
| `nova_memory_wait_seconds_total` | counter | Time that writes waited for memory to become free |
| `nova_log_file_bytes` | gauge | Size of all logs |

## Moving points to disk, and merging

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_checkpoint_wait_seconds` | histogram | Time that a segment in memory waited until writing it to disk started |
| `nova_checkpoint_duration_seconds` | histogram | Time to write a segment from memory to disk |
| `nova_checkpoint_written_bytes_total` | counter | Bytes of those segments |
| `nova_checkpoint_failures_total` | counter | Failed attempts |
| `nova_merge_duration_seconds` | histogram | Time to merge segments |
| `nova_merge_written_bytes_total` | counter | Bytes of merged segments |
| `nova_merge_failures_total` | counter | Failed attempts |
| `nova_segments_waiting` | gauge | Segments in memory that wait for the disk |
| `nova_segments`, `nova_segment_file_bytes` | gauge | Segments on disk |
| `nova_merges_waiting`, `nova_merge_waiting_bytes` | gauge | Merges that would run if no new segments came, and the bytes they would read |

## What is stored

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_metric_names`, `nova_series`, `nova_points` | gauge | What is stored |
| `nova_max_series` | gauge | How many series there may be. `max_memory_bytes` can allow fewer, so alert on `nova_series_nearly_full` |

## Memory of the server

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_memory_bytes`, `nova_memory_limit_bytes` | gauge | Estimated memory, and when writes have to wait |
| `nova_memory_short` | gauge | Whether series and the indexes of segments leave so little memory that writes are refused, or may be soon |
| `nova_memory_level` | gauge | How short memory is on the machine, from 0 to 3. Nova [uses less](OPERATIONS.md#when-memory-gets-short) at each level |
| `nova_allocator_allocated_bytes`, `nova_allocator_active_bytes`, `nova_allocator_resident_bytes`, `nova_allocator_retained_bytes` | gauge | Memory as jemalloc counts it, which Nova uses on Linux: in blocks in use, in the pages with such blocks, in all pages from the system, and given back to it. [How to read them](OPERATIONS.md#when-memory-gets-short) |
| `nova_series_nearly_full` | gauge | Whether 80% of the series exist that `max_series` or `max_memory_bytes` allow |

## The disk, and what fails

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_disk_free_bytes`, `nova_disk_size_bytes` | gauge | The disk with the database. Missing on systems that don't tell |
| `nova_disk_limit_bytes`, `nova_disk_low` | gauge | [Limits on free space](rfcs/0012-full-and-slow-disks.md#two-limits), and whether less is left, by `limit`: `warning` or `minimum` |
| `nova_failing{task}` | gauge | Whether the last attempt at a task failed. [What each task is](#what-nova_failing-says) |
| `nova_certificate_expiry_timestamp_seconds` | gauge | Until when clients accept the certificate. Missing without one |

### What `nova_failing` says

`/status` has the reason in words, with the [page](guides/problems/README.md) that says what to do.

| `task` | What failed | Page |
| --- | --- | --- |
| `log` | Storing writes, which are refused | [The last write failed](guides/problems/write-failed.md) |
| `sync` | Making writes durable that were confirmed already, with the durability `fast` | [Confirmed writes aren't durable](guides/problems/sync-failed.md) |
| `checkpoint` | Moving points from memory to disk | [Points can't be moved from memory to disk](guides/problems/checkpoint-failed.md) |
| `merge` | Merging segments | [Segments can't be merged or cleaned](guides/problems/merge-failed.md) |
| `rollup` | Calculating a rollup | [Rollups can't be calculated](guides/problems/rollup-failed.md) |
| `reload` | Using a changed file of users, or a new certificate. The old one stays in use | [Changed passwords or certificates can't be used](guides/problems/reload-failed.md) |
| `audit_file` | Writing who did what. Only with [`audit_file`](OPERATIONS.md#who-did-what) | [The record of commands can't be written to its file](guides/problems/audit-file-failed.md) |
| `replication` | Following the primary. Only on a server with `replication` | [A replica doesn't follow its primary](guides/problems/replica-not-following.md) |
| `failover` | Reaching a majority of the voters, or finding a replica that may take over. Only with `failover` | [Run two servers](guides/pairs.md) |

## Damage

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_damaged_logs_removed_total` | counter | Damaged logs whose kept files Nova deleted, the oldest first, because the disk was full |
| `nova_damaged_logs` | gauge | Logs in which writes can be missing. Nova keeps them until someone deletes them |
| `nova_damaged_log_file_bytes` | gauge | Size of the files that are kept for them |
| `nova_copies_healed_total` | counter | Copies of small files, such as the manifest, that were missing, damaged, or older at the start, and were written again from the other copy |
| `nova_segments_given_up_total` | counter | Segments whose files stayed missing or damaged for so long that they were given up while the server ran |
| `nova_index_copies_repaired_total` | counter | Copies of the indexes of segments that were damaged, or of other segments, and were written again from the segments |
| `nova_unusable_segments` | gauge | Segments on the disk that can't be read |
| `nova_gaps`, `nova_points_missing` | gauge | Blocks that can't be read, and the points in them |
| `nova_segments_to_give_up`, `nova_give_up_hours_left` | gauge | Segments that can't be read and whose failed tries count toward giving them up, and the fewest hours of tries left before one is, or 0 |

## Data that goes: expiry and deletions

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_points_expired_total`, `nova_series_expired_total` | counter | Points that were removed because they had [expired](rfcs/0008-data-expiry.md), and series without any points left |
| `nova_deletions_total` | counter | [Deletions](rfcs/0013-deleting-points.md) that were accepted |
| `nova_deletions_waiting` | gauge | Deletions whose points may still be in a file |
| `nova_points_deleted_total`, `nova_series_deleted_total` | counter | Points that were removed because they were deleted, and series without any points left |

## Rollups

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_rollup_lag_seconds{rollup}` | gauge | Age of the time before which every point is in a [rollup](rfcs/0019-rollups.md). Missing while it catches up |
| `nova_rollup_points_total` | counter | Values of rollups that were stored |
| `nova_rollup_late_points_total` | counter | Points that arrived after something of their period was deleted, so that no rollup has them |
| `nova_rollup_skipped_periods_total` | counter | Periods that a rollup left as they were, because a block of their points is damaged |

## Backups

Only if the server has a directory for [backups](OPERATIONS.md#backups).

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_backup_last_success_timestamp_seconds` | gauge | Time of the newest complete [backup](rfcs/0020-backup-and-restore.md), or 0 if there is none |
| `nova_backup_damaged_blocks` | gauge | Blocks in it that were damaged in the database |
| `nova_backup_left_out_segments` | gauge | Segments of the database that it lacks, because they couldn't be read |
| `nova_backup_duration_seconds` | gauge | How long the last one took. Missing after a restart, or if it failed |
| `nova_backup_bytes_total` | counter | Bytes of complete backups |
| `nova_backup_failures_total` | counter | Backups that failed |

## Replication

Only with the setting [`replication`](COMMANDS.md#replication).

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_replication_role{role}` | gauge | 1 for the role that the server has: `primary`, `replica`, `handing_over`, or `replaced` |
| `nova_replication_state_unstored` | gauge | 1 while the file `REPLICATION` [doesn't hold the state that this server keeps](guides/problems/state-unstored.md), which it writes again every second. A restart reads the file |
| `nova_replication_position` | gauge | The number of the last change that is on the disk |
| `nova_replicas` | gauge | Replicas that are connected. Only on a primary |
| `nova_replica_lag_changes`, `nova_replica_lag_seconds` | gauge | How far a replica is behind its primary. On the primary, one for each `replica` |
| `nova_max_replica_lag_seconds` | gauge | How far behind a replica may be and still be ready, from `max_replica_lag_ms`. Missing if that isn't set |
| `nova_replication_log_bytes` | gauge | Logs that are only kept for replicas |
| `nova_replication_log_limit_bytes` | gauge | How much of them is kept at most, also if Nova chose it. A replica that needs older ones gets a full copy |
| `nova_replication_copies_total` | counter | Full copies that this replica received. If it rises often, `replication_log_bytes` is too small on the primary |
| `nova_replication_failed_copies` | gauge | Copies in a row that failed their check, while the replica waits to ask for the next. 0 otherwise |
| `nova_replication_copy_received_bytes`, `nova_replication_copy_bytes` | gauge | How much of a copy has arrived, and its whole size. Only while one comes |

## Automatic failover

Only with the setting [`failover`](guides/pairs.md).

| Metric | Type | Meaning |
| --- | --- | --- |
| `nova_failover_term` | gauge | The highest term that this voter knows. It grows with each election |
| `nova_failover_lease_seconds` | gauge | On the primary, how long its lease lasts still. 0 means that it refuses writes |
| `nova_failover_lease_limit_seconds` | gauge | How long a lease lasts from when the primary gets one, from `failover_lease_ms` |
| `nova_max_failover_lag_seconds` | gauge | How old a replica's data may be for it to take over by itself, from `max_failover_lag_ms`. A witness doesn't have it |
| `nova_failover_voters_reachable` | gauge | How many voters answered within the time of a lease, this one included |
| `nova_failovers_total` | counter | Elections that this server won |
| `nova_failover_messages_dropped_total` | counter | Messages for other voters that were dropped, since their connection was too slow |
