# RFC 0024: Queries on several cores

- Status: proposed
- Roadmap: Milestone 7

## Problem

**One query uses one core, and reads one block at a time.** On a server with 64 cores, a chart over many millions of points
keeps 63 of them waiting. If the data isn't in memory, even the one core mostly waits for the disk.

Until now, at most four queries also ran next to each other by default, so that Nova used four cores for reading on any
server. [A change of its own](#more-queries-at-once) solves that, and helps many clients. It does nothing for the one that
waits for a large query.

**Nova is judged on a dedicated Linux server,** and not on the laptop on which it is written. Such servers have 4 to 64
equal cores and different disks. **Nothing has been measured on one
yet.** All times below come from a laptop. They show where to look, and no limit or number of threads is taken from them.

### Where the time goes

The slowest query that was measured is the hourly average by region of 8 million points in 2,000 series
([RFC 0005](0005-serving-queries.md#measurements)), with one point every 10 seconds. It took 244 ms on an Apple M4. 7
million points were in files, which the operating system most likely had in its memory, and a million in Nova's memory.

**No profile of it exists.** These are estimates from the other queries in the same table, so they can be wrong by a
good part. [The server](#what-the-server-has-to-answer) has to replace them.

| Part | Estimate | Where it comes from |
| --- | ---: | --- |
| Finding the series, copying recent points, and sending the answer | 5 ms | The last value of the same 2,000 series takes 4.7 ms |
| Putting the points in order and adding them up, one at a time | 90 ms | The maximum over the million points in memory takes 16 ms. So this is about 11 ns for each point |
| Reading, checking, and decoding the blocks on disk | 150 ms | The rest, about 21 ns for each point on disk |

**The last part has since been measured for a single block** of 4,096 points, on the same laptop while other programs were
busy. Reading, checking, and decoding it takes 4 to 25 µs. But the whole call took 80 to 110 µs, because it also searched
for the minimum and the maximum with two slow loops, only to compare them with the index. One better loop needs 3 µs for
that. So most of the 150 ms can go without any threads. **This and the disk table below have to be calculated again once
that change and the next one are measured.**

Almost all of it can be divided. Reading from files costs little here, because they had just been written and were most
likely still in memory.

### What stored sums already save

**For this query, nothing.** [Segment format 2](0014-segment-format-2.md) stores the sum of each block, and a query can
use it only if the whole block is in one period. With one point every 10 seconds, an hour has 360 points. A block with
more than that is always cut by the end of an hour, so it has to be read. With the default settings, the blocks here
have about 500 points or more.

A block can have 4,096 points, which is 11.4 hours in this case. The share of such blocks that stored sums answer is:

| Period | Answered from stored sums |
| --- | ---: |
| An hour | 0% |
| A day | about 53% |
| A week | about 93% |
| No periods, the whole range | all but those at both ends |

Points in memory have no stored sums at all. **So what stays slow is exactly what charts ask for:** many points, and
periods that are shorter than a block. [Rollups](0019-rollups.md) solve that for periods that somebody chose before.

## Goals

- The query above is at least 2.5 times as fast with 4 threads as with one, on a server with 8 or more equal cores and
  with the data in memory. It keeps getting faster up to 16 threads.
- If the data isn't in the system's memory, a query waits for several blocks at the same time. On a server with more data
  than memory, this is the normal case and not the exception.
- Nothing depends on one machine. Limits follow the number of cores, or a time that is measured while a query runs.
- **The same query on the same data gives the same bits,** with any number of threads, also for `SUM`, `AVG`, and
  `RATE`. They are also the same bits as today.
- A small query isn't slower than before.
- Writes and other queries aren't noticeably slower while a large query runs.
- A query that works on one thread also works on several. Limits, the time limit, and cancelling keep their meaning.
- No new dependency, and no `unsafe`.

## Non-goals

- **Faster writes.** They wait for the disk, and are written by [one thread](../adr/0002-single-writer.md).
- **More queries per second by dividing them.** If all cores are busy, that gains nothing. What helps there is to
  [run more of them at once](#more-queries-at-once).
- Dividing a query between servers.

## Design

### Dividing by series

[RFC 0002](0002-query-semantics.md#sum-and-average) fixes the order of additions: first the points of one series within a
period in the order of time, and then the series of a group in the order of their keys. The first part needs nothing
from other series, and is almost all of the work. The second part is one addition for each series and period, 24,000 in
this query.

1. The thread of the query finds the series and sorts them by key, as today.
2. **Any thread takes the next few series** from the front of the list, as many as take about 2 ms. For each, it
   calculates what today's loop calculates before it adds it to the group: one summary for each period.
3. **The thread of the query adds these summaries to the groups, always in the order of the keys,** whatever order they
   were finished in. Meanwhile it takes series itself. It only waits when none are left.

Taking small parts in turn also evens out everything that makes threads unequal: long series, blocks that aren't in
memory, and cores that are busy with something else.

So every addition has the same two operands as today, and the result has the same bits. How many threads there are, who
is faster, and how many series are taken at once makes no difference.

**Sums of sums aren't an option.** If each thread added up its own series of a group, and these totals were added at the
end, the last digits would depend on where the list was cut.

`FIRST`, `LAST`, and queries for points are divided in the same way. Their results are put behind each other.

Threads stay close together: none takes a series that is more than four tasks per thread ahead of the last one that was
added. So few summaries wait in memory.

### Dividing a long series

This gains nothing if a query has only one series, or a few long ones. Then a series is cut **at the start of a period**,
into parts that take about 2 ms. Each period is still calculated as a whole, in the order of time, so the bits stay the
same. This also holds for `RATE`, which starts again in each period.

- A block at a cut is read by both sides. It counts as scanned once, for the side on which it starts.
- **Without periods, or with very long ones, a series isn't cut.** `SUM`, `AVG`, `MIN`, `MAX`, and `COUNT` then mostly come
  from stored values. `RATE` has to read everything and stays on one thread.

This is a second step, after the first has shown its worth. It isn't needed for the query above.

**Why not divide by block?** Threads could decode blocks, and one thread add up the points. That would also help `RATE`
without periods. But adding up is perhaps a third of the work and would stay on one thread. With that, 16 or 64 cores could never
make a query more than three times as fast. And all decoded points would go from one core to another.

### When to use more threads

**A query starts alone.** After 2 ms, it looks at how much is left: the share of series that are left, times the time so
far. For every 2 ms that are left, it asks for one helper. It looks again after each task, in case the first series were
shorter than the rest.

- Small queries never notice any of this, and nothing has to be guessed about them first.
- **The border is a time and not a number of points.** So it fits slow and fast cores, short and long blocks, and data
  that comes from a disk.
- Starting a thread has to cost much less than 2 ms. On Linux that is usually some tens of microseconds. The server has
  to confirm it, and the border is set to at least 20 times what it costs there.

### How many threads

One setting, `max_query_threads`, is for **all queries together**. The default is half of the cores that the server may
use (`available_parallelism`, which also knows the limits of a container). If a core runs two threads, the operating system
counts it twice, and then half of them is one thread for each real core.

- **Each running query always has its own thread,** as today.
- It gets helpers only while there are fewer threads for queries than `max_query_threads`.
- After each task, so after about 2 ms, a helper stops if there are now too many, for example because another query began.
- **One query has at most 16 threads,** until the server shows that more are worth it.

| Cores | Default for all queries | One query | Four queries |
| ---: | ---: | --- | --- |
| 1 or 2 | 1 | 1 thread | 1 each, as today |
| 4 | 2 | 2 | 1 each, as today |
| 8 | 4 | 4 | 1 each, as today |
| 16 | 8 | 8 | 8 together |
| 32 | 16 | 16 | 16 together |
| 64 | 32 | 16 | 32 together |

So half of the cores is left for writes and connections, unless more queries run than that, which is possible today as
well. `max_query_threads = 1` switches all of this off.

**Why 16?** Some of the work always stays on one thread: finding the series, adding up the summaries, and writing the
answer. What that share is decides how much more threads can bring:

| Share on one thread | 4 threads | 8 | 16 | 32 | 64 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 2% | 3.8 times as fast | 7.0 | 12.3 | 19.8 | 28.3 |
| 5% | 3.5 | 5.9 | 9.1 | 12.5 | 15.4 |
| 10% | 3.1 | 4.7 | 6.4 | 7.8 | 8.8 |

The laptop suggests 2% to 5%, and waiting for memory that all cores share comes on top. So twice as many threads for one
query bring little after 16, while other queries could use them fully.

**What can get in the way with many cores:**

- **Asking the system for memory.** Each block that is read asks for two new buffers of 32 KB today. Threads that do that
  all the time can wait for each other. So each thread has to use its buffers again, which is faster on one core too.
- **Shared counters.** Threads count for themselves, and add to the totals once per task.
- **Servers with two processors,** or processors of several parts: memory next to the other one is slower. Threads aren't
  bound to cores, since Nova can't do that without more dependencies. The server shows how much it matters.

### More queries at once

`max_concurrent_queries` was 4 by default, on 4 cores as on 64. For many clients with small queries, this number matters more
than anything else in this document. It needs nothing from this RFC, so **it is a change of its own that comes first.**

The default is then one less than the number of cores, so that writes always have one, and at least 4. Together, queries can
also use at most a quarter of the memory. With 256 MiB for each (`max_query_memory_bytes`), that is 15 queries with 16 cores
and 64 GiB, and 63 with 64 cores and 64 GiB.

If that many run, none of them gets a helper, because there are more than `max_query_threads` already. Helpers are for
the time when a server has cores to spare.

## Data that comes from a disk

So far, no measurement of queries made sure that the files come from the disk. If the database is larger than the memory, or
after a restart, they do. **Then a query mostly waits.** It asks for one block, waits, and only then
asks for the next one.

A block of 4,096 points has 2 to 15 KB. These are usual times for reading so little from any place of a disk, not
measurements. The last two columns compare them with the time that the laptop needed to decode and add up a block, about
130 µs for 4,096 points, and 16 µs for 500:

| Disk | One read | Time spent waiting, large blocks | Small blocks | Reads at once that it can do well |
| --- | ---: | ---: | ---: | ---: |
| NVMe | 0.1 ms | 45% | 85% | 32 and more |
| SSD with SATA | 0.15 ms | 55% | 90% | up to 32 |
| Network disk of a cloud | 1 ms | 90% | 98% | depends on what was paid for |
| Hard disk | 8 ms | 98% | nearly 100% | 1 or 2 |

**A faster core makes this worse.** If a large block takes 40 µs instead of 130, waiting for NVMe takes 70% of the time instead
of 45%.

**So reading several blocks at the same time can help more than decoding them at the same time.** With small blocks on an
NVMe disk, 16 reads at once could make a query 7 times as fast on a single core. With a network disk, a query on one core
could have 60 reads under way before the core has enough to do.

**If a query wants most series of a metric, it is better already.** A segment has its series in the order of their names,
so their blocks are next to each other, and Linux reads ahead by itself when a file is read from front to back. Queries
for a few of many series, such as one server of a thousand, jump through the file and get nothing from this.

### What to do about it

Everything here is separate from the threads that calculate, and also helps a query that stays on one.

1. **Read neighbors together.** When a thread takes some series, it knows all the blocks that it will need. Blocks of a
   file that are next to each other, or nearly, are read with one call of up to 256 KB. This saves calls in memory too.
2. **Ask early.** For the blocks after these, Nova tells the system which parts of the files it will need soon. Linux then
   starts to read, while the thread calculates. The call is `posix_fadvise`, which `nova-storage` can use through `rustix`,
   without `unsafe` and without a new dependency.
3. **One limit for all queries,** `max_query_reads`, on how many reads can be under way. The default is 32, and 1 if the
   disk is known to be a hard disk.

- **Why not a thread for each read?** They would also work where the system ignores such hints. But they cost a change of
  threads for each block, and 32 of them hold memory while they wait. They are the second choice, if the server shows
  that hints don't work well on a kind of disk.
- **Why not count waiting threads as helpers?** A thread that waits uses no core. If the limit on threads also limited the
  reads, a server with 4 cores could never read more than 2 blocks at once, however good its disk is.
- **`io_uring`** is made for this, but needs `unsafe` or a new dependency, and many containers forbid it.
- **Mapping files into memory** makes this worse: a thread that touches a missing part stops, and nothing can be done
  meanwhile. It also needs `unsafe`.
- **Other systems** go on as today. macOS and Windows have nothing in the standard library for step 2.

**Reads can slow down writes on the same disk.** Every write waits until the disk has really stored it, and a disk that is
busy with 32 reads can take longer for that. This is the main reason for a limit, and the server has to show which one is
harmless. The limits on memory count what is read together. What the system reads early is in its own memory.

### Limits

The threads of a query share one account. Each has its own small part of it, and takes more when that is used up, so that
they don't slow each other down.

| Limit | With several threads |
| --- | --- |
| Series | Checked before anything is divided |
| Scanned points | One total. A query exceeds it or doesn't, in whatever order the blocks are read |
| Points in the result | Counted by the one thread that puts the result together. A task also stops if it has more by itself |
| Time, and cancelling | Every thread checks both before each read and every 4,096 points. A read of several blocks takes longer than one block today, at most 256 KB. If one stops, the others do at their next check |
| Memory | One total. See below |

**Several threads need more memory,** for a block and a list of summaries each. That must not refuse a query that would
have worked before. So when there is no memory for a task, the task is given up, its points are taken off the account, and
the helpers end. Summaries of later tasks are thrown away. The thread of the query does the rest alone, as it would
today. Only if it doesn't get the memory either, the query fails with `MEMORY_LIMIT`.

**If several things are wrong,** such as two damaged blocks, the query reports the one in the first series by key. With a
limit and a damaged block, which of them is reported can depend on timing. There is never a partial result.

### The code

- `nova_query` gets one function: run tasks on up to N threads, and hand their results to one function in order. It uses
  `std::thread::scope`, so threads can borrow the view, and all of them have ended when the query returns.
- `aggregate` and `select` in `execute.rs` use it. With one thread, the loop is the same as today.
- **Each thread has its own reader of the same view.** Today's reader keeps files open in a `RefCell`, which threads can't
  share. A view never changes, so sharing that is safe. Each reader has at most as many files open as one query today.
- `Budget` gets shared totals, and `Clock` has to allow use from several threads. Both are changes to the library's
  interface, not to the protocol.
- The server counts threads in `queries.rs`, next to the permits for queries, and passes a way to ask for helpers.

**A pool of our own** would save the start of threads. But threads of a pool can't borrow the view without `unsafe`, so
everything would have to be shared by counted references. A pool can come later if starting threads turns out to matter.

**Rayon** has a proven pool, and can also keep results in order. But it would be the first dependency only for speed,
it has much `unsafe` code of its own, and the limit over all queries, the order of summaries, and going back to one thread
for lack of memory would still be ours to write.

### PromQL

**It doesn't get this for free.** PromQL reads through the same view, so it gains from everything that makes reading a
block faster. But it has its own loop over the series, and asks for one point after the other on one thread.

That loop has the same shape: for each series, it calculates one row of values, and hands the rows on in the order of the
keys. So the same function can run it, and the bits stay the same for the same reason. It needs:

- one more function in the trait `Data`, which gives a thread its own reader. Without it, PromQL runs on one thread, so the
  crate still doesn't depend on the engine;
- rows that are kept until it is their turn. They count as memory, and the same way back to one thread applies.

This is a third step with its own measurements. Sorting series, operators between series, and writing JSON stay on one
thread.

## Faster on one core

**This should come first.** It helps on every machine, for small queries, and while all cores are busy. The first point is
measured for a single block, the others come from reading the code:

- **Comparing a block with its stored minimum and maximum** took 60% to 95% of the time of reading it. With one loop
  without branches, it is about 25 times as fast.
- **Every point goes through a heap** that merges overlapping blocks, also where nothing overlaps, which is the usual
  case. Then count, minimum, maximum, and sum are updated for it, even if only one of them is needed. For blocks that
  don't overlap, a loop over the part of a block in one period can add up the values directly. On the
  laptop, this was about a third of the time, and perhaps two thirds of that can go.
- **Each block is looked at five times**: checksum, decoding times, decoding values, comparing with the stored
  minimum, maximum, and counts, and checking the order again in the query. Some of these can be one loop. Buffers can be
  used again instead of being allocated for each block.
- **Times at a fixed interval** are stored as "the same step 4,096 times". Finding the end of a period in that is one
  division, and they don't have to be unpacked. The same holds for adding up equal values.
- The codec for values with all digits (`Xor`) reads bit by bit, and each value depends on the one before. It can't use
  wide instructions, and would need a new codec to become much faster. The one for decimal values already works in
  groups of 128.

Both multiply: a query that is twice as fast on one core, and then three times as fast on four cores, takes a sixth of
the time. Both make the share of waiting larger if the data comes from a disk.

## What the server has to answer

**The order is: measure, make one core faster, read from disks better, measure again, and then divide.** Each step stands
by itself and can be the last one.

**Machines:** dedicated Linux servers with 4, 16, and 64 equal cores. One with 64 can also stand for the others, if the
server is limited to some of its cores (`taskset`). **Disks:** NVMe, an SSD with SATA, and a network disk of a cloud.

**Data:** the query above, with blocks of 500 and of 4,096 points. Once in memory, and once from the disk, for which the
system's memory is emptied before each run (`/proc/sys/vm/drop_caches`). For the disk also a database that is three times as
large as the memory.

| Question | Measurement | What it decides |
| --- | --- | --- |
| Where does the time go? | Each stage of a block by itself, and whole queries (`read_path`, N-34) | What to change on one core |
| What does it cost to start a thread? | Starting and ending one, with the server under load | The border of 2 ms |
| How far does dividing go? | 1, 2, 4, 8, 16, 32, and 64 threads for one query, in memory | The limit of 16 for one query |
| What stays on one thread? | The time of finding, adding up, and answering, for 10, 2,000, and 10,000 series, and with a period for each point | Whether adding up has to be divided too |
| How many reads at once? | 1 to 64 reads, with and without reading neighbors together, for all series and for 1 in 100, on each disk | `max_query_reads`, and whether hints are enough |
| Are hints as good as threads? | The same reads, once with hints and once with a thread for each | Which of them is built |
| What do writes notice? | Points per second, and the median and the slowest 1% and 0.1% of writes from 32 clients, next to large queries, on each disk | Half of the cores, and the limit on reads |
| How many queries at once? | Small and large queries per second from 64 clients, and writes next to them, with 4, 8, 16, 32, and 63 at once | Whether the new default of `max_concurrent_queries` is right |
| Is memory in the way? | The largest use of memory, and the time spent in getting it, with 16 and 64 threads | Whether buffers that are used again are enough |

### What we would have to see

| Case | Condition |
| --- | --- |
| One large query in memory, 4 threads | At least 2.5 times as fast as with one |
| The same, 16 threads | At least 6 times as fast. Otherwise the limit for one query is lower |
| Any doubling of threads for one query | At least 1.3 times as fast. The last one that isn't sets the limit |
| 1 series in 100 from NVMe, with a database three times as large as the memory, and several blocks read ahead by one thread | At least 3 times as fast as today |
| The same, but with a thread for each read | If this is more than 1.25 times as fast as reading ahead with one thread, threads are built instead of hints |
| All series from NVMe, where Linux reads ahead by itself | Not slower than today |
| `max_query_threads = 1`, and everything in memory | At most 2% slower than before the change |
| Small queries | No difference beyond the noise |
| A period for each point, so that summaries are as many as points | Not slower than on one thread |
| As many large queries as there are cores for them | All finish within 5% of the time without this |
| Writes next to large queries | At most 5% fewer points per second, and at most 10% more for the slowest 1% |

**All of these count on the dedicated server.** The laptop can only show at first whether a change helps at all on the same
machine.

**If 4 threads are less than twice as fast, dividing isn't worth its code** and stays undone. If writes suffer, the default
becomes 1, and only people who ask for it get it.

## Failure modes

| Failure | Result |
| --- | --- |
| A thread can't be started | The query goes on with those that it has |
| The system ignores a hint, or refuses it | The block is read when it is needed, as today |
| The disk fails while it reads early | The error appears when the block is needed, and only then |
| A damaged block | `CORRUPT` with the first one by key, as today. The other threads stop |
| A thread panics | The query fails as it does today, after the others have ended. The server goes on |
| The client is gone, or the server shuts down | All threads stop at their next check |
| Too little memory for several threads | The rest runs on one |

## Compatibility

Nothing changes in files or in the protocol. `EXPLAIN` gets one more pair at its end, `threads=4`. Its
`peak_memory_bytes` can differ from run to run. All other numbers are the same with any number of threads.
`max_query_threads` and `max_query_reads` are new, and have defaults.

## Observability and security

`/metrics` gets the number of helpers that run now, how many queries had helpers, and how long queries waited for reads. The
last one tells whether a faster disk or more cores would help.

One client can use up to 16 cores with one large query, where it got one before. With many queries, it could already use all
but one. The limit on scanned points bounds the total work of a query, which doesn't change.

## Testing

- The random queries that are compared with the reference run with 1, 2, 3, 8, and 64 threads, and a border of zero,
  so that everything is divided. Results must have the same bits, and `EXPLAIN` the same numbers except for memory and time.
- A source for tests holds back chosen series, so that they finish in every order.
- For random limits, a query that works with one thread works with several, and one that fails there fails here.
- Blocks that are read together are the same as blocks read alone, also if one of them is damaged or the file ends early.
- Helpers are refused, fail to start, and panic. Cancelling ends all of them within the time of one block.
- Queries on several threads run while points move to disk and files are merged. The weekly run with ThreadSanitizer
  includes `nova-query` then.

## Alternatives

- **Nothing.** Charts over weeks stay slow unless they have rollups, and each new core in a machine gains nothing for them.
- **Only rollups.** They are much faster than this, but only for periods and functions that were chosen before.
- **Smaller blocks,** so that stored sums fit into an hour. Files get larger, and every full read becomes slower.
- **Stored sums for parts of a block,** such as each 256 points. Less would be read in step 2, but it needs a new format,
  and a block still has to be read where a part is cut.
- **More queries next to each other.** That helps many clients, and not the one that waits.

## Open questions

Those that a measurement answers are [above](#what-the-server-has-to-answer). These are left:

- Should points in memory have sums as well? A million of them are added up one at a time for every query.
- How does Nova know that a disk is a hard disk? Linux says so in `/sys/block`, but not for network disks, and not in every
  container. Otherwise it stays a setting.
