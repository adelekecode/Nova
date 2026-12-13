# 0002: Keep one writer instead of shards

- Status: accepted
- Date: 2026-12-13

## Context

One task writes everything to one log ([decision 0001](0001-group-commit.md)). Some databases divide series among
shards instead, each with its own log and writer, so that writes can use several processor cores. Changing to that
later would be expensive, because atomic batches and consistent queries rely on a single order of writes.

To find out what Nova would gain, `nova-bench --shards` runs several independent databases in one process and
divides the clients among them. This is the best case for shards, as it leaves out the cost of routing writes and of
batches that span several shards.

| 64 clients | 1 log | 2 logs | 4 logs |
| --- | ---: | ---: | ---: |
| `group`, 1 point per request | 7,846/s | 3,906/s | 2,359/s |
| `group`, 37 points per request | 271,898 points/s | 139,764 points/s | 77,330 points/s |
| `unsafe`, 1 point per request | 167,209/s | 167,587/s | 137,840/s |
| `unsafe`, 37 points per request | 3,296,907 points/s | 3,875,535 points/s | 2,531,910 points/s |

[All results](../../benchmarks/results/2026-12-13-durability-modes/README.md) come from a laptop with one SSD. Those
with `unsafe` vary by up to a third between runs.

## Decision

Nova keeps one writer and one log for each database.

## Consequences

- Synchronized writes keep their speed. The disk does one sync after another, so several logs compete for it, and
  each sync then covers fewer writes.
- Batches stay atomic and queries see one moment in time, without coordination between shards.
- One processor core limits how fast points can be stored. That limit is far away: without the network, the engine
  stored about 7 million single points per second in groups of 64 in a quick test, and the whole server 167,000.
- Making the network and parsing cheaper, and sending more points per request, matters more than a second writer.

## When to look at this again

- On a server whose drive handles several syncs at once. `nova-bench --shards` answers this in a few minutes.
- If a profile shows that the writer uses a whole core while clients wait for it.

## Alternatives

- **Several writers for one log.** They would have to agree on an order for every write, which is the part that is
  serial anyway.
- **Parsing and checking writes outside the writer.** Connections already do this.
