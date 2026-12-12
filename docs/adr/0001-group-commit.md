# 0001: Share each log sync between concurrent writes

- Status: accepted
- Date: 2026-12-12

## Context

Nova acknowledges a write only after the write-ahead log has been synchronized. On the machine used for
the [write baseline](../../benchmarks/results/2026-12-12-write-baseline/README.md), one sync takes about
5 ms whether it covers 1 record or 10,000. Requests were synchronized one after another, so throughput
stayed near 220 requests per second however many clients were writing, and each added client only
waited longer.

## Decision

One writer task commits everything waiting in its queue with a single sync, then acknowledges all of
it. Writes that arrive during a sync share the next one. The writer never waits for more writes to
arrive.

If a group fails, all of it is rolled back and every write in it is refused. The queue and the size of
a group are limited, and connections wait when the queue is full.

## Consequences

- Throughput grows with the number of concurrent clients. With 64 clients it rose from 213 to 7,206
  single-point writes per second, and the median wait fell from 310 ms to 8.8 ms
  ([results](../../benchmarks/results/2026-12-12-group-commit/README.md)).
- A single client is as slow as before, because it has nobody to share a sync with. It has to use
  `BATCH` to write faster.
- The durability guarantee is unchanged. Every write is still synchronized before it is acknowledged.
- One failed sync refuses unrelated writes from several clients.
- With several clients, the median write waits for about two syncs, so throughput is about half of
  what one sync per round of clients would give. That leaves room for improvement.
- Losing power during a sync can persist parts of an unacknowledged group out of order. Nova cannot
  always tell that apart from damage, so the log may need `nova-server repair` even though no
  acknowledged write was lost.

## Alternatives

- **Wait briefly for more writes before each sync.** This makes larger groups, but adds delay to every
  write, including when only one client is writing, and needs a setting that fits each disk.
- **Acknowledge before synchronizing.** This is much faster, but a crash loses acknowledged writes. If
  it is ever offered, it has to be a separate mode that is named as unsafe.
