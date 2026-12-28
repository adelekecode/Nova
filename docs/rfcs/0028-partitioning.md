# RFC 0028: Partitioning series across servers

- Status: draft. Its big choices are the owner's, listed under [Decisions for the owner](#decisions-for-the-owner).
- Roadmap: Milestone 12, partitioning and clustering

## Problem

One Nova server holds every series of a database. Replication ([RFC 0021](0021-replication.md)) and automatic
failover ([RFC 0026](0026-automatic-failover.md)) copy all of it to every replica, so they make it safer, not larger.
A database can't grow beyond the memory, disk and cores of one machine, and writes can't spread over several.

## Decisions for the owner

Nothing of this is in the server, and a database stays on one server until these are answered. Each question below
can be answered without knowing the code: it says what Redis Cluster does, what this RFC recommends, and what that
costs. A *server* in these questions is a primary with its replicas, which the rest of the RFC calls a group, and
the rest of the RFC explains each answer in detail.

**Settled by compatibility with Redis, not a question:** 16,384 slots, and the slot as CRC-16/XMODEM modulo 16,384.
Every Redis client already computes it, and its reasons hold for Nova too (see
[How Redis Cluster does it](#how-redis-cluster-does-it)). Once data is placed by it, it can never change without moving
every series.

### 1. What decides the slot of a series?

- **Redis:** the whole key, or the part between braces, a hash tag, if it has one.
- **Recommended:** the whole series, its metric and all its labels, written in one fixed way, so that the order of the
  labels makes no difference. Braces can't be tags in Nova, since they hold the labels of a key.
- **Cost:** series spread evenly, and no metric is too large for a server, but every query over many series asks every
  server. Choosing by the metric alone instead would keep a metric on one server, but one large metric, the usual
  reason for a cluster, couldn't be spread.

### 2. Should some labels keep series together, as hash tags do in Redis?

- **Redis:** hash tags in braces, chosen by whoever names the keys.
- **Recommended:** yes, as a setting of the cluster that names *tag labels*, such as `tenant`. Series with the same
  values of those labels share a slot, whatever their metric. None by default.
- **Cost:** queries, rollups and deletions within one tenant stay on one server, which makes them faster and lets them
  join series. One very large tenant can't be spread, though, and the setting can't change once data is placed by it.

### 3. What happens when a Redis cluster client sends a write to the wrong server?

- **Redis:** the server answers `MOVED` with the right one, and the client remembers it.
- **The difficulty:** a Redis client hashes the text between the first braces of a key, which for `cpu{host="a"}` is
  `host="a"`, not the series. It is right for series without labels, and usually wrong for the others.
- **Recommended:** the server forwards such a write to the right server and answers once that one confirmed. Nova's
  own clients compute the slot themselves and are answered with `MOVED`, as in Redis.
- **Cost:** one extra hop inside the cluster for writes from Redis clients, and connections between all servers.
  Answering `MOVED` instead needs no forwarding, but every write of a series with labels takes two trips for those
  clients, for as long as they run.

### 4. Who keeps the map of which servers own which slots?

- **Redis:** every node, spread by gossip on a second port. Conflicts are settled by an epoch that a failover raises.
- **Recommended:** the voters of automatic failover ([RFC 0026](0026-automatic-failover.md)), which already agree on
  terms and store them durably, agree on the map in the same way.
- **Cost:** a cluster needs voters, three at least, even without automatic failover; while most of them are down, the
  map can't change, though writes and queries go on. Gossip needs no voters but a second way to agree, which would
  have to be built and tested beside the one Nova has.

### 5. Is a rollup allowed to write into a series on another server?

- **Redis:** a command over keys of different slots fails with `CROSSSLOT`.
- **Recommended:** a rule for one source and one destination is refused across slots, unless tag labels put both in
  one slot. A rule with a filter over many series runs on every server, and each sends its part of a period to the
  server of the destination series.
- **Cost:** a refused rule has to be made with tag labels, or as a rule with a filter. Allowing it everywhere would make
  each server's rollups wait while another server is down.

### 6. How are segments laid out, so that one slot can move?

- **Redis:** each key is moved by itself, with `MIGRATE`.
- **Recommended:** each segment holds series of one range of slots, such as one sixty-fourth of them. A move copies
  whole segments, and merges stay within a range.
- **Cost:** a new version of the segment format, and more, smaller files on every server, also on one that is never in
  a cluster. Keeping segments as they are instead changes no format, but every move reads the whole database of the
  server it leaves.

### 7. What does a query say when a server doesn't answer?

- **Redis:** a command for keys of a server that is down fails.
- **Recommended:** the answer comes without that server's series and says so: over HTTP with `"partial": true` and the
  missing slots, as Prometheus does with warnings; over RESP with an error unless the client asked for partial answers.
- **Cost:** a dashboard over HTTP keeps showing most of its data while a server is down. A Redis client gets an error
  rather than an answer that silently lacks series, unless it asks for partial answers.

### 8. Is a backup of a cluster taken at one moment for all servers?

- **Redis:** no. Each node saves its own data, at its own moment.
- **Recommended:** yes, once clusters can be backed up: every server ends its backup at the same position of the map,
  after a short pause in which no write spans two servers.
- **Cost:** that short pause on every server for each backup. Without it, a restore can bring back one server a few
  seconds older than another, which a query across both can show.

## Goals

- Every series belongs to exactly one slot, by a function that never changes once data exists, and that clients in
  any language can compute.
- A slot belongs to exactly one group of servers at a time (a primary with its replicas, as today), and the cluster
  says which. Groups can be added and removed while writes go on.
- A slot moves from one group to another without stopping writes to other slots, and without a pause for writes to
  that slot that grows with its size.
- A query over many series asks every group that has some of them, merges the answers, and says plainly when a group
  didn't answer.
- Nothing that is confirmed today without a cluster is lost by a move, a failover inside a group, or a restart.

## Non-goals

- Object storage and tiering, and tenants with quotas. They are later parts of Milestone 12 and build on this.
- Transactions over several groups.
- Regions far apart. Groups are meant to be in one data centre, as replication is.
- Partitioning by time. Older points of a series stay where its newer points are, until tiering moves them.

## How Redis Cluster does it

Nova already speaks the protocol of Redis, and Redis Cluster is the best known way to spread such a database over
servers, with clients in every language. This design starts from it, and follows it where nothing about time series
argues against it.

- **Slots.** The key space has 16,384 slots. A key's slot is `CRC16(key) mod 16384`, with CRC-16/XMODEM (polynomial
  0x1021, initial value 0, no reflection; `"123456789"` gives 0x31C3). Each master serves some slots.
- **Hash tags.** If a key has a `{` and a later `}` with something between them, only that part is hashed, so that
  `{user1000}.following` and `{user1000}.followers` share a slot. That is how commands over several keys work.
- **Why 16,384.** Every heartbeat on the cluster bus carries the sender's slots as a bitmap of one bit per slot: 2 KB
  for 16,384, against 8 KB for 65,536, which its author found too much to send that often. He didn't expect clusters of
  more than about 1,000 masters, and 16,384 slots still give each of them enough slots to move keys off it (issue
  2576 of the Redis project, 2015).
- **Clients.** A client keeps a map from slot to node, fetched with `CLUSTER SHARDS`. A node that doesn't serve a slot
  answers `-MOVED slot host:port`, and the client fetches the map again. During a move it answers `-ASK slot
  host:port` for keys that it no longer has; the client sends `ASKING` and the command once to the other node, without
  changing its map.
- **Moving a slot.** The target is marked `IMPORTING`, the source `MIGRATING`. Keys move in batches with `MIGRATE`,
  each atomically. Keys that are still at the source are served there; missing ones are sent on with `ASK`. At the end,
  `CLUSTER SETSLOT slot NODE id` gives the slot to the target, under a new epoch.
- **Several keys.** A command over several keys works only if they share a slot, and fails with `CROSSSLOT`
  otherwise. During a move, keys of one slot split between two nodes give `TRYAGAIN`.
- **Membership.** Nodes talk on a second port (data port + 10,000) in a full mesh with gossip. A node that doesn't
  answer for `cluster-node-timeout` is suspected (`PFAIL`), and failed (`FAIL`) once most masters agree. Its replicas
  then stand for election: each asks the masters for a vote in a new `currentEpoch`, and a master votes once per epoch.
  The winner takes a `configEpoch` above all others, and for each slot the highest `configEpoch` wins.
- **Lost writes.** Replication is asynchronous, so a write that reached only the old master can be lost, and a master
  in a minority accepts writes until it notices, after `cluster-node-timeout`.

## What is the same for Nova, and what has to differ

**The same.** A fixed number of slots, a hash that clients can compute, a map from slot to group that clients keep,
redirection when it is out of date, slots that move one at a time, and an epoch that decides who owns a slot after a
failover. Each group is what a Nova primary with replicas is today, so RFC 0021 and RFC 0026 hold inside it.

**What has to differ, and why:**

1. **What is hashed.** A Redis key is a string. A Nova series is a metric with labels, and the same series can be
   written as `cpu{a="1",b="2"}` or `cpu{b="2",a="1"}`, or as `cpu` with `LABELS a 1 b 2`. So Nova hashes a canonical
   form of the series, not the text that a client sent. A Redis cluster client, which hashes the text of the key, picks
   the right group only for series whose key is the metric alone. See [Redis cluster clients](#redis-cluster-clients).
2. **Hash tags.** Nova keys use braces for labels, so a brace in a key can't mean a tag: every series with labels would
   be hashed by its labels alone. Nova needs another way to keep series together, if it needs one at all.
3. **Queries over many series.** In Redis, a command over many keys is the exception, and fails across slots. In Nova,
   it is the rule: almost every PromQL query and `TS.MRANGE` selects series by their labels, from any slot. So a query
   is sent to every group, and their answers are merged. That is new work that Redis doesn't do.
4. **Moving a slot.** A Redis key is one value, moved at once. A Nova series has points in many segments, which hold
   many series of many slots together. Taking one slot out of them means reading segments and writing new ones.
5. **Commands for the whole database.** Deletions with matchers, retention rules, rollup rules with filters and
   backups apply to series in every slot. Redis has nothing like them.

## Design

### Slots

- There are **16,384 slots**, numbered 0 to 16,383, for the same reasons as in Redis: the map fits in 2 KB in a
  message, and a slot of a large database is small enough to move while writes go on.
- The slot of a series is **CRC-16/XMODEM of its slot key, modulo 16,384**: the function of Redis, so that it is
  well known and every language has it. A CRC isn't a random hash: for names that count up, such as `host-1`,
  `host-2`, the slots are a little less even than random ones would be. What a group owns is a range of many slots,
  though, and each range of 256 slots gets its share within 1% in the tests.
- The **slot key** is the series written in one canonical way, which never changes:
  - the metric name, as its bytes;
  - then, for each label in ascending order of its name (by bytes, the order in which Nova keeps labels already), the
    byte `0xFF`, and the name and the value, each as its length in 4 bytes, least significant first, and its UTF-8
    bytes.
  - A metric name never has the byte `0xFF`, and UTF-8 text never has it either, so the metric ends where the first
    label begins. Values and names of labels can be any text, even with a byte 0, so the lengths are what keeps the
    form from being read in two ways.
  - A series without labels has its metric name as its slot key, which is what a Redis cluster client hashes for it.
- With **tag labels** ([decision 2](#2-should-some-labels-keep-series-together-as-hash-tags-do-in-redis)), the
  slot key of a series that has at least one of them is only those labels, written the same way, without the metric.
  All series with the same values of the tag labels then share a slot, whatever their metric and their other labels.
  A series without any of them uses the whole form.

The function is in `nova_types::slot` already (see [The first code](#the-first-code)), with fixed values that a test
compares forever, so that it can't change by accident.

### Groups and the map

- A **group** is a primary with its replicas and, with automatic failover, its voters, exactly as today. A group owns
  a set of slots.
- The **map** says which group owns each slot, and under which **epoch**. It is changed only by a few commands
  (add a group, move a slot, remove a group), and every change has a higher epoch than the one before.
- Where the map is kept is [decision 4](#4-who-keeps-the-map-of-which-servers-own-which-slots). The recommendation
  is a small **metadata group**: the voters of RFC 0026, which already agree on terms and store them durably, agree
  on the map in the same way. Redis spreads its map by gossip and settles conflicts with `configEpoch`; Nova already
  has a group that agrees, so it doesn't need a second way to agree.

### Clients and redirection

- `CLUSTER SHARDS` answers with the map, as in Redis, plus the epoch and the tag labels, so that a client can compute
  slots itself.
- A write for a series in a slot that the server's group doesn't own is answered with `-MOVED slot host:port`, as in
  Redis. During a move, `-ASK slot host:port` is answered for writes of a slot that is being moved away (see
  [Moving a slot](#moving-a-slot)).
- Nova's own clients learn to compute slots and to follow `MOVED` and `ASK`.

#### Redis cluster clients

A Redis cluster client hashes the text of the key it sends, with Redis's brace rule. For `TS.ADD cpu ...` that is the
slot of `cpu`, which is also Nova's slot key of a series without labels, so it goes to the right group. For
`TS.ADD cpu{host="a"} ...` the client hashes `host="a"`, Nova hashes the whole series, and they differ. Two ways:

- **Answer `MOVED` with Nova's slot.** The client sends the write again where Nova says, which works, but it then
  records that group for the wrong slot, and the next write of that series goes to the wrong group again. Every write
  takes two trips.
- **Forward.** A server that gets a write for another group's slot sends it on, over the connection that its group
  keeps to the others, and answers when that group confirms. It costs one hop, not two trips, and needs no change in
  any client. Nova's own clients still compute slots and avoid the hop.

The recommendation is to forward for clients that don't say they know Nova's slots (in `HELLO`), and to answer
`MOVED` to those that do
([decision 3](#3-what-happens-when-a-redis-cluster-client-sends-a-write-to-the-wrong-server)).

### Queries over many series

- A query that selects series by labels goes to **every group**, each answers for its slots, and the server that got
  the query merges the answers. Which server asks the others is the one the client is connected to.
- Where it can, a group **aggregates before it answers**: `sum`, `count`, `min`, `max`, and `avg` as a sum with a count,
  by the labels that the query keeps. A group answers with one series per result, not with its raw points. Functions
  that need all points of a result, such as quantiles over series and `topk`, get the series from each group and
  aggregate them at the end. Binary operations between two selectors join at the end too, unless tag labels keep both
  sides in one slot.
- A query for one series, such as `TS.RANGE`, goes only to the group of its slot.
- **Partial answers.** A group that doesn't answer in time leaves out its slots. The answer says so: over HTTP with
  `"partial": true` and the slots that are missing, in RESP with an error unless the client asked for partial answers
  ([decision 7](#7-what-does-a-query-say-when-a-server-doesnt-answer)). Silently partial answers are never given.
- Listing names and labels (RFC 0011) asks every group and merges the lists.

### Rollups

A rollup rule of RFC 0019 says which series it reads and where it writes. Its destination series can have another
slot than its sources.

- A **rule for one source and one destination** (`TS.CREATERULE`) is kept where the source is. Redis refuses such a rule
  across slots with `CROSSSLOT`; the recommendation for Nova is the same, unless tag labels put both in one slot,
  since a rollup that writes into another group needs that group to be up, and makes its writes depend on another
  group's log.
- A **rule with a filter** over many series runs in every group, each over its own sources. The destination series of
  a rule is in one slot, so each group sends its part of a period to the group of that slot, which adds them, as a
  query that aggregates does. Until that group has all parts of a period, it doesn't count it as done.

### Deletions and retention with matchers

- A deletion with matchers (RFC 0013) or a retention rule (RFC 0008) is sent to **every group**, and each applies it to
  its slots, durably, as today. The server that got the command answers once every group confirmed.
- A group that is down gets it when it is back: the command is kept in the map's log, with its epoch, until every group
  has confirmed it.
- A slot that moves takes the deletions and rules that apply to it with it, so that a deleted point doesn't come back
  with a move.

### Expiry

Expiry stays local: each group removes the expired points of its slots. Retention is a setting of the cluster, so all
groups apply the same.

### Backups

- Each group backs up its slots, as today, and a backup of the cluster is the backups of all groups with the map and
  its epoch.
- The backups of different groups are each consistent, but not at the same moment, unless they are made at one
  position of every group's log. A cluster-wide moment needs a short barrier: every group marks a position at the same
  epoch of the map, and the backups end there
  ([decision 8](#8-is-a-backup-of-a-cluster-taken-at-one-moment-for-all-servers)).
- A restore puts each group's backup back, and the map as it was. A restore into a cluster with another number of
  groups moves slots afterwards.

### Failover

- Inside a group, failover is RFC 0021 and RFC 0026 as they are. Nothing about slots changes it.
- Which group owns a slot doesn't change with a failover, only which server is that group's primary. So the map names
  groups, and each group says who its primary is, as `REPLICA` does today. A client that reaches a replica is sent on
  with `MOVED` to the primary of the same group.
- The metadata group's voters can be the same servers as a group's voters, so that a small cluster needs no extra
  servers.

### Moving a slot

A slot moves from group A to group B in steps, each recorded in the map with a higher epoch:

1. **B imports.** B begins to keep the slot's series from A: A sends B a copy of the slot, as the copy for a new
   replica does today (RFC 0021), but only of the series of that slot. Meanwhile A goes on taking writes for the slot,
   and sends them to B as it sends changes to a replica.
2. **B catches up.** Once B has the copy and follows A's changes for the slot closely, A stops taking writes for that
   slot only, sends the last of them, and the map gives the slot to B. Writes for that slot wait only for the last
   changes that B didn't have yet, not for the whole slot.
3. **A forgets.** A drops the slot's series from its segments when it next merges them, and its replicas do the same.

Writes for the slot during step 2 get `ASK` to B, or are forwarded, as for other slots. A move that fails at any step
before the map gives the slot to B leaves it with A. After that, B owns it, and A only drops data.

How the copy of one slot is taken out of segments that hold many slots is the costliest part
([decision 6](#6-how-are-segments-laid-out-so-that-one-slot-can-move)):

- **Segments as today.** The copy reads every segment and keeps the series of that slot. A move reads the whole
  database once, slowly in the background.
- **Segments by slot range.** Each segment holds only series of a range of slots, such as 1/64 of them. A move copies
  whole segments of its range, and merges stay within a range. It costs more files and smaller segments.

## Failure modes

- **A group is down.** Writes for its slots fail, or wait, as for one server today. Queries answer without its slots,
  and say so.
- **A crash during a move.** Every step is in the map with an epoch, so the next start goes on from the last step, or
  gives the move up if the map doesn't give the slot to B yet.
- **Two groups both think they own a slot.** The map's epoch decides: a group refuses writes for a slot once it learns
  of a higher epoch that gives it to another, as a primary steps down on a newer term today.
- **The metadata group is down.** The map can't change: no moves and no new groups. Writes and queries go on with the
  map as it is.
- **Hostile input.** A slot is computed from what Nova stores, after the series is checked, so no text can choose a
  slot that the series doesn't have.

## Compatibility

- A database without a cluster is a cluster of one group that owns all slots. It doesn't need the map, and nothing
  about it changes.
- The slot function is fixed once data is placed by it. Changing it later means moving every series.
- Redis cluster clients would keep working, with the forwarding of [Redis cluster clients](#redis-cluster-clients).

## Observability and security

- `CLUSTER SHARDS`, `/status` and the metrics say which slots each group owns, which moves run and how far they are,
  and which groups a query couldn't reach.
- Servers of a cluster trust each other as a primary and its replicas do today, with the same password or certificate.

## Testing

- The slot function has fixed values, so that a change of the function, the slot key, or the order of labels fails a
  test. Property tests show that series spread evenly over the slots, that the order of labels doesn't matter, and
  that tag labels keep series together.
- Each later step gets the tests that RFC 0021 and RFC 0026 have: crashes at each step of a move, a group that is cut
  off during a move, and queries that lose a group halfway.

## Alternatives

### A: Slots of Redis, with groups as today (recommended)

What this RFC describes. Its strengths: one well-known design, a function any client can compute, groups that are
what Nova already has, and moves of one slot at a time. Its cost: every query over many series asks every group.

### B: A ring with virtual nodes and replicas chosen by the ring

As in Dynamo and Cassandra, and in the hash rings of Cortex and Mimir: each series goes to several servers chosen by
the ring, writes need a quorum of them, and there is no primary. It spreads load without a map, and needs no failover.
But Nova's guarantees rest on one primary with an ordered log per group (RFC 0021); a quorum without an order gives up
the guarantee that a confirmed write is in every later answer, and needs repairs between replicas. It would replace
most of what Nova has, not build on it.

### C: Partition by metric name

Every series of a metric is in one slot. A query for one metric then asks one group, and binary operations between
series of one metric join there. But one large metric, such as `http_requests_total` with a label for each user,
can't be spread, and that is the case that needs a cluster most. With tag labels, A can keep a metric together where
an operator wants that, so C is a setting of A, not another design.

### Doing nothing

Nova stays one server per database, which is enough for many uses, and the roadmap's Milestone 12 stays open.

## The first code

`nova_types::slot` has the function, with nothing that uses it yet:

- `SLOTS`, `crc16`, and `key_slot`, which is Redis's function on bytes without hash tags;
- `redis_key_slot`, with Redis's hash tags, to show where a Redis cluster client sends a key;
- `series_slot`, for a series, with or without tag labels.

Its tests compare fixed values (`crc16("123456789") = 0x31C3`, slots that Redis gives for keys, and slots of series),
and check the spread over many generated series, the order of labels, and tag labels. It adds no dependency to the
workspace: only its tests use `proptest`, as those of other crates do.

## Open questions

- How a query that merges answers from many groups bounds its memory: the same limits as RFC 0005 per group, and one
  for the merge.
- Whether a replica of one group may serve queries for other groups' slots, as a cache. Not now.
- How a cluster is first made from one server: probably a command that turns a server into a group that owns all slots,
  and then moves slots to new groups.
