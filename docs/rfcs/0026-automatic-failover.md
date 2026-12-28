# RFC 0026: Automatic failover

- Status: built, and off by default, but **not ready to be relied on yet**: the weekly test that cuts the network
  between real processes has only passed on 2026-12-22 and 2026-12-24. Only the second of these runs checked that an
  old primary follows the new one by itself. It builds on [RFC 0021](0021-replication.md). The owner hasn't answered
  the [questions](#questions-for-the-owner) at the end yet, and the code follows their recommendations
- Roadmap: Milestone 11, "Automated failover design and failure model" and "Split-brain prevention", and Milestone 12,
  "Evaluate Raft or another consensus mechanism for metadata and failover coordination" (issue N-45)

## Problem

With [RFC 0021](0021-replication.md), a replica becomes the primary when a person runs `REPLICA PROMOTE`. If the
primary's machine dies at 3 in the morning, nobody can write until someone wakes up, checks that the old machine is
really off, and runs `REPLICA PROMOTE FORCE`. That person also has to get the check right, or two servers accept
writes.

A program could run the command. But with two servers, no program can tell "the other one is off" from "the cable
between us is broken" ([RFC 0021](0021-replication.md#what-cant-be-prevented)). A script that promotes whenever it loses
the primary turns every short network fault into two primaries.

## Goals

- When the primary is lost, a replica takes over by itself, usually within 7 seconds, without a person.
- **At no moment do two servers accept writes,** as long as the clocks of the machines run at about the same speed (see
  [what is assumed](#what-is-assumed)). This also holds when the network is cut anywhere, and when a server is paused
  and then goes on.
- A primary that is cut off from the others stops accepting writes by itself, before anyone else can take over.
- What a replaced primary confirmed and the new one lacks is kept in a file and reported, as in RFC 0021. Nothing is
  dropped silently.
- A replica that is too far behind never takes over by itself. A person decides then.
- It runs with three machines, and the third one needs no copy of the data.
- Without the setting `failover`, nothing changes.

## Non-goals

- **Waiting for replicas before a write is confirmed.** Writes stay as fast as without replication. So an automatic
  failover can lose the last moments before it, as a manual one with `FORCE` can. [What can be lost](#what-can-be-lost)
  says how much.
- Dividing data among servers, and several servers that accept writes. That is Milestone 12.
- Changing the list of voters while they run. It is changed with all of them [stopped or switched to
  manual](#changing-the-voters).
- Moving an address or a DNS name to the new primary. Nova tells clients where it is, and other tools can follow that.
- Machines in different regions. It works there, but the times below assume one data center.

## In short

```text
          votes and leases, twice a second
   ┌─────────────────────┬─────────────────────┐
   ▼                     ▼                     ▼
 primary ──changes──▶ replica              witness
 (data)               (data)               (no data)
```

- **Three voters.** Two servers with data and a small **witness** without data, or three servers with data. Each has one
  vote.
- **The primary holds a lease.** It accepts writes only while a majority of the voters, itself included, has confirmed
  in the last 4 seconds that it is still the primary. Cut off from the others, it stops after 4 seconds.
- **A voter promises.** It doesn't vote for a new primary until 5 seconds after it last confirmed the old one. So a new
  primary can only be chosen once the old lease is over everywhere.
- **The best replica stands.** When the lease is over, a replica asks for votes for the next term. A majority makes it
  the primary, with the next term of RFC 0021. Voters prefer the replica that has the most changes.

This is the election and the lease of Raft, without its log. The log stays Nova's own, and is copied as in RFC 0021,
without waiting.

## What is assumed

Every algorithm for this assumes something. This one assumes:

- **Clocks run at about the same speed.** Each server measures time with a clock that can't be set and goes on while
  the system is suspended (`CLOCK_BOOTTIME` on Linux, `CLOCK_MONOTONIC` on macOS), and never compares its time with
  another server's. A lease of 4 seconds and a wait of 5 tolerate clocks that run up to 20% apart. Real ones differ by
  far less than 0.1%. The usual clock of a program, the one behind Rust's `Instant`, stands still while the system
  sleeps, on both: a primary that woke up would still trust a lease that ended meanwhile.
- **A server that answers doesn't lie.** Voters log in with the right `replicate`, as in RFC 0021. Whoever has it can
  read everything and stop a primary already.
- **The voters' files survive a restart.** A voter that lost its disk must join as a new voter, see
  [changing the voters](#changing-the-voters).

If the first assumption fails, for example in a virtual machine that is frozen and moved without its clock noticing,
two servers can accept writes for a short time. **A machine that its host pauses may not notice by any clock:** what the
guest's clocks show after a pause depends on the hypervisor, and a write that the primary checked against its lease just
before the pause is confirmed after it. Nova can't rule that out, so failover on virtual machines that may be paused
relies on the next part.

A voter runs every 50 ms. If its clock moved on by more than 2 seconds since it last ran, it votes for nobody for a
lease and the extra second, as after a start, since a promise that it gave may have been measured across the gap. With
a clock that counts a suspend, that only matters for a clock that misbehaves. Redis Sentinel does the same with its
TILT mode, which stops acting for 30 seconds after its timer ran more than 2 seconds late or the time went back. A
primary needs nothing of the kind: its lease counts by the same clock, so a jump only makes it end sooner, and it
confirms nothing until a majority confirms a lease again. The terms of RFC 0021 still make sure that nothing is dropped silently:
the old primary's last writes end up in its `replaced/<term>-<time>.changes` file.

## Setting it up

On each of the three servers:

```toml
failover = "on"
voters = ["10.0.0.5:7422", "10.0.0.6:7422", "10.0.0.7:7422"]
```

The witness is `nova-server` with the setting `witness = true` and its own small data directory. It has no database,
answers no queries, and refuses every command but logging in, `VOTE`, `REPLICA`, and `/status`.

| Setting | Meaning |
| --- | --- |
| `failover` | `off` by default. `observe` votes and logs what it would do, but never promotes. `on` promotes |
| `voters` | The address of every voter, this one included. All of them need the same list |
| `failover_lease_ms` | How long a primary's lease lasts. 4,000 by default. Voters wait 1,000 more |
| `max_failover_lag_ms` | A replica whose data may be older than this never [takes over by itself](#who-takes-over): it was further behind at its last contact with the primary, or the other voters heard from the primary for longer after it. 10,000 by default. With `fast`, a primary sends replicas only what it synchronized, every `max_unsynced_ms` / 2, so a replica that keeps up is up to about that plus one synchronization behind: keep the limit well above that, or a busy primary has no replica that may take over |
| `failover_stall_ms` | How long writes may wait for a [hung disk](#a-hung-disk) before the primary stops asking for a lease. 30,000 by default |
| `witness` | This server only votes |

`voters_user`, `voters_password_file`, and `voters_tls_ca` say how a voter logs in to the others, as `primary_user` and
the rest do in RFC 0021. The witness needs a users file with one user that has the right `replicate`.

**Which server starts as the primary** is decided the first time all three can reach each other: the one that has a
database and isn't a replica. A primary with replicas from RFC 0021 keeps its role when `failover` is turned on.

`min_replicas` from RFC 0021 is refused together with `failover`, because the lease does the same, and better.

## Part 1: Leases

### The primary

Every 500 ms, the primary sends `BEAT` to each other voter, with its term, its position, and a number that rises with
each round. A voter answers `LEASE`, if the term is the newest that it knows. The primary counts the lease from the
moment it **sent** the round, never from when the answer came.

**It accepts writes while it holds a majority.** With three voters, that is its own vote and one answer from the last
4 seconds. With five, two answers.

- **The lease is checked when a write is confirmed,** not when it arrives. A write that waited for the disk while the
  lease ended is refused with `NOT_PRIMARY`, though it may be in the log. This is the same case as a write whose answer
  got lost, and it is [kept and reported](#what-can-be-lost) if the server is replaced.
- **A primary that was paused** (for example with `SIGSTOP`, or by a machine that froze) finds its lease over when it
  goes on, and confirms nothing until it holds one again.
- While it has no lease, it answers queries, refuses writes with `NO_MAJORITY`, and keeps trying. If no other server
  took over, it gets the lease back with the next answer and goes on.

### The voters

Each voter has the file `VOTES`:

| Part | Contents |
| --- | --- |
| Header, 12 bytes | `NVVT`, the version 1, and the checksum of both, as in [RFC 0001](0001-segment-storage.md#conventions) |
| 16 | ID of the stream |
| 32 | Checksum of the list of voters (SHA-256 of the addresses in order) |
| 8, 16 | The highest term that it knows, with its ID |
| 16 | The server that it voted for in that term, or zeros |
| 4 | CRC-32 of everything after the header |

It is replaced like the manifest, and is synchronized **before** an answer leaves, so a voter that crashes and starts
again never votes twice in one term.

Replicas send `BEAT` to the voters too, with their last term and position, so every voter knows which replica has the
most. A replica's `BEAT` asks for no lease.

A voter that confirms a lease remembers when it did, by its clock that can't be set. It doesn't vote for anyone else
until `failover_lease_ms` plus 1 second later. That wait is not stored: after a restart, a voter waits that long before
its first vote anyway.

## Part 2: Choosing a new primary

### When it starts

A replica starts an election when it hasn't heard a `BEAT` for `failover_lease_ms` plus 1 second, and isn't too far
behind (below). It waits a little more first: at random up to 250 ms, and 500 ms more for each replica that should ask
before it, one with more changes, or with as many from an earlier place. This lets the best replica ask first, and keeps
two from asking at the same moment.

It then stores the next term in `VOTES`, votes for itself, and sends `ASK` to the other voters with that term, the last
term of RFC 0021 that it has, and its position.

### Who votes for whom

A voter says yes if all of these are true, and otherwise says no with the reason:

| Condition | Why |
| --- | --- |
| The term is higher than every term that it knows | One vote per term |
| It voted for nobody else in that term | The same |
| The lease that it last confirmed is over by its clock, with the extra second | The old primary has stopped |
| The candidate's history is at least as long as its own: a later last term, or the same and at least the same position | Raft's rule. A witness has no history, so this always holds for it |
| No other replica told it in the last 2 seconds that it has a longer history | Prefer the replica that has the most |
| The candidate's data is at most its `max_failover_lag_ms` old, by what this voter heard: the candidate's lag at its last contact with the primary, and the time that the primary went on after that, until the voter last heard from it | A replica cut off long ago, while the primary went on with the others, lacks what the primary confirmed meanwhile. The candidate can't tell that itself. A voter that has heard from no primary since it started can't tell either, and says yes |
| The checksum of the list of voters and the stream are its own | Voters from different setups never mix |

With a majority, the candidate takes over as in steps 5 and 6 of [the planned
promotion](0021-replication.md#planned-the-primary-is-reachable): it stores the term with itself as the primary in
`REPLICATION`, starts a new log, and accepts writes once it also holds a lease. It sends `NEW_PRIMARY` to every voter,
and the other replicas follow it as in RFC 0021.

Without a majority after 2 seconds, it gives up for this term and waits again.

### Messages

A voter connects to another on the usual address, logs in with the right `replicate`, and sends `VOTE <lowest version>
<highest version>`. The answers are those of `REPLICATE` in RFC 0021. Messages are framed in the same way: a length, a
kind, the contents, and a CRC-32. Every one has the ID of the stream, the checksum of the list of voters, and the
sender's highest term.

| Kind | From | Contents |
| --- | --- | --- |
| 20 `BEAT` | Any server with data | Its role, its last term with its ID, its position, and for the primary the number of the round |
| 21 `LEASE` | Voter | The number of the round that it confirms |
| 22 `ASK` | Candidate | The new term with its ID, its last term, and its position. Then how old its data may be: how far behind it was at its last contact with the primary, how long ago that was less 1.2 s, and its `max_failover_lag_ms`. Or instead that it is forced, isn't a replica, or doesn't know |
| 23 `VOTED` | Voter | Yes or no for that term, with a code for the reason |
| 24 `NEW_PRIMARY` | New primary | Its term and the address that clients use |
| 25 `RELEASE` | Primary | It gives up its lease, in a [planned promotion](#part-3-what-changes-for-rfc-0021). It carries the last round that the primary sent, so that a voter that answered a newer round ignores it |
| 26 `REFUSED` | Any | A code and a text for people, as in RFC 0021 |

A voter that gets a message with a higher term stores it in `VOTES` first. A primary that sees one stops accepting
writes at once, before its lease ends. A voter that was away while the others' term rose takes their term from their
first message, as in Raft, however far it rose. Only a term more than 2^31 above the term of its own data is ignored,
with the whole message, whatever data the sender claims: no election raises a term that far, at ten a second it would
take more than 6 years, so the message is damaged or forged, or its voter took such a term from one. Ignored, a
message neither uses up the terms nor makes the primary step down. A server begins a term up to 2^32 above its data,
and stands only for such a term, so every server with current data can begin each term that it takes, also after
2^31 elections that nobody won, and only real data moves the bound: a damaged `REPLICATION` that claims terms far
ahead moves only its own server's. A witness, which has no data, measures from its own term; whatever it is told, the
servers with data ignore what is beyond their own bound, so a witness pushed far ahead only stops voting, and the
servers with data still elect a primary among themselves. The simulation sends every voter false terms, the highest
that each still takes among them, gives a server a list of terms far ahead and the witness the last term, and gets a
primary at each takeover after that. A voter that comes back with a term far ahead, but within that, makes the
primary step down once: the others take its term, and one of them is elected in the next. A voter that took a term
beyond that, which needs messages forged by a peer that has the password to replicate, stays out of elections until
it is put right, and the others go on without it; a witness so pushed votes again once its `VOTES` is removed. Such a
peer can still send the term right after a voter's own, which a voter always takes, as in Raft, and so make the
primary step down each time; 2^32 such messages one after the other, each of which costs every voter a synchronization
of `VOTES`, would take the servers past every term that they can begin, weeks at a millisecond each. The password of
the voters, `voters_password_file`, keeps anyone else from sending them. etcd's Raft takes any higher term in full; with its check of a quorum, it ignores
only votes asked for while a leader is heard. Builds before version 3 of the replication protocol took a term in full,
however far ahead.

### Who takes over

Only a replica that has the whole copy, follows the same stream, and was at most `max_failover_lag_ms` behind at its
last contact with the primary stands. RFC 0021 measures that in seconds, by the primary's clock.

That alone doesn't show how much it lacks: a replica cut off from the primary long ago, while the primary went on with
the other voters, was up to date at its last contact. So it sends with `ASK` how far behind it was then, how long ago
that was by its own clock, and its own `max_failover_lag_ms`. Each voter adds the time that the primary went on after
that contact, by when it last heard a `BEAT` of the primary, and refuses with `OLD_DATA` if the sum is over the limit.
No two clocks are compared: each side counts only time that passed by its own. The limit travels in `ASK`, so it is
set where the data is, on the replica, and a witness needs no setting for it.

- A replica hears where the primary is once a second, by RFC 0021, and the voters hear a `BEAT` more often. So the
  replica leaves 1.2 seconds out of the time since its last contact: one such message and a margin for its delivery.
  Otherwise a replica that has everything would seem up to a second older than it is, and with a small limit never
  win. Its lag at that contact counts in full.
- The candidate judges its own data in the same way, by when its own voter last heard the primary, and doesn't vote
  for itself if it is too old. Its replication link may have broken while its voter link didn't, so it may know that
  the primary went on when the other voters can't tell.
- Only a replica sends an age. A server that hands over has every change that it confirmed as the primary, and what it
  heard as a replica, before it was promoted, says nothing about that: it sends that it isn't a replica, and the voters
  don't judge it. A replica that heard from no primary since it started sends that it doesn't know, and a voter that
  heard from a primary refuses it. `REPLICA PROMOTE FORCE` sends that it is forced.
- A voter that has heard no primary since it started says yes, since it can't tell. If the primary goes on with the
  witness, and the witness restarts just before the election, a replica cut off long ago can win as before this check,
  without the changes that it lacks, unless it knows itself: these stay in the old primary's log, as after any
  takeover, which helps only if its disk survived. Once the restarted voter hears from a primary again, it judges
  again.
- Time counts by a clock that can't be set and goes on while the system is suspended. On a virtual machine that its
  host paused, it may not have run meanwhile, so that server counts too little time since its last contact, as with the
  lease.

`REPLICA PROMOTE` without `FORCE` says which voters refused the replica, and why. For `OLD_DATA` it says that `FORCE`
takes over without the changes that the replica lacks. They stay in the old primary's log, which helps only if its disk
survived.

If no replica qualifies, **nothing is promoted.** `/status` and `REPLICA` say why, and a person decides with
`REPLICA PROMOTE FORCE`, which still asks the voters but skips the limit.

A replica also doesn't stand while its clock differs from the primary's by more than a minute, or while its default
expiry differs ([RFC 0021](0021-replication.md#expired-points)). Nobody would read the warning at night, and a wrong
clock after a promotion can delete data once its wait is over.

Nor does a replica stand while it can't store its new role. Taking over writes `REPLICATION` and makes it durable, so
before a replica stands it tries the same on its disk: it writes a small file of its own next to `REPLICATION`, syncs
it and the directory, and removes it. It does that once when its voter starts, and once a second after it has heard no
primary for a second, well before it may stand. `REPLICA PROMOTE` without `FORCE` does it before the primary hands
over, and the primary stays the primary if it fails. While the last trial failed, `REPLICA` shows
`failover_failing=true` with the reason, and the replica tries four times a second, so that it takes over soon once
there is room. If the trial passed and taking over still fails, the replica doesn't stand for half a second, then
1, 2 and at most 4 seconds after each failure in a row, so that another replica can win meanwhile and the terms don't
run away. A trial takes under a millisecond on an SSD, and adds nothing to the time below, since it runs while the
replica waits for the lease. A trial that runs for a second counts as failed, as on a disk that hangs, whatever an
earlier trial found: the replica doesn't stand until it ends, `REPLICA` shows for how long it has run, and
`REPLICA PROMOTE` fails. Only one trial runs at a time: one that begins while another still runs fails at once, so
that hung trials don't pile up. A trial that panics fails like one that finds no room, so the next one starts in time. A
trial that ends passes, however long it took. The next one starts a second after its end, or twice as long as the
trial took if that is longer, so on a slow disk that works, a replica may stand from the end of each trial until the
next has run for a second: long enough for an election that splits the votes and the next one, and the trials keep
the disk busy a third of the time at most. The group still gets a primary by itself, later by at most the rest of one
trial. With trials of 1.5 s on every replica, it takes 5.5 s at most in the simulation, about as long as with a fast disk.

If the new `REPLICATION` is in place but its directory can't be made durable, taking over fails, and the state that
the server keeps is put back the same way, so that a restart finds the role that it kept. Unless that is durable, the
server writes it again every second until it is; `REPLICA` shows `state_unstored=true`, `/status` a
problem, and `nova_replication_state_unstored` is 1. Redis Cluster writes `nodes.conf` the same way, as a temporary
file that it syncs, renames and then syncs the directory of, and leaves the new file in place when only the last step
fails; where the file must be stored, as after a failover, it then ends the process.

### How long it takes

| Step | Time |
| --- | --- |
| The last lease that the primary got runs out | Up to 4 s after the last answer |
| The voters' extra second | 1 s |
| The random wait of the best replica | 0 to 0.25 s |
| Votes, storing the term, and a new log | About 50 ms |
| **Total** | **About 5 to 6 s, and less than 7** |

For comparison: Redis Sentinel's examples use 5 to 60 seconds before a primary counts as down, and Patroni's lock
for PostgreSQL lasts 30 seconds by default.

### A hung disk

A primary whose disk stops answering still sends `BEAT`, so nobody would take over. So `BEAT` comes from the same thread
that confirms writes, and stops when writes have waited for the disk for `failover_stall_ms`. The lease then ends, and a
replica takes over.

A **full** disk doesn't count. Writes are refused then with a clear message ([RFC 0012](0012-full-and-slow-disks.md)),
the replica's disk is likely as full, and moving doesn't help.

## Part 3: What changes for RFC 0021

| In RFC 0021 | With `failover` |
| --- | --- |
| `REPLICA PROMOTE` | Asks the voters for the next term. The old primary stops writes, and sends `RELEASE` once the replica has its last change, so the voters needn't wait, and nothing is lost |
| `REPLICA PROMOTE FORCE` | Also asks the voters, but ignores `max_failover_lag_ms`, and they don't judge the age of its data |
| Two replicas promoted at the same time | Can't happen. A term has one winner |
| The old primary waits 5 s at its start | It waits for a lease instead |
| `min_replicas` | Refused. The lease replaces it |

**If two of three voters are lost for good,** no majority is left, and nothing is promoted. That is right: the survivor
can't know whether the others are off. `REPLICA PROMOTE ALONE` on a replica makes it the primary without votes, turns
`failover` to `off` on it, and logs it. The others refuse its term until a person adds them again with `REPLICA OF`.

### Changing the voters

The list is the same everywhere, and every message carries its checksum. To change it, set `failover = "off"` on all
servers, change the list, and set it back. Without votes, writes go on as with RFC 0021 alone. Adding or removing a
voter while the others vote, as Raft can, needs much more code, and three machines rarely change.

A witness that lost its disk is a change of the list too, since it might have voted in a term that it forgot.

## What can be lost

The same as an [unplanned promotion](0021-replication.md#what-can-be-lost), and no more:

| Durability of the primary | Lost from the new primary |
| --- | --- |
| `always`, `group` | What the primary confirmed and the replica didn't have yet: usually below a second, at most `max_failover_lag_ms` |
| `fast`, the default | The same, and up to `max_unsynced_ms` more |

**After the network cuts the primary off, more is lost.** It goes on confirming writes alone until its lease runs out,
up to `failover_lease_ms` (4 seconds by default), and no replica gets them. In the weekly network test that passed on 22
December 2026, these were 600 to 760 writes per takeover, about 5.5 in 100 of all the writes that were confirmed. After
a crash it is far less: after `kill -9`, the server's own tests lose the last 30 to 40 milliseconds of writes.

**If the old primary comes back with its disk,** it learns of the new term from the first voter that it reaches, and
keeps those changes in its `replaced/<term>-<time>.changes` file. `nova-server changes` lists them, as in RFC 0021.
Nothing disappears, but a client that reads from the new primary doesn't see them until a person sends them again.

**Failover isn't ready to be relied on yet.** The network test has passed once, and doesn't check yet that an old
primary that comes back follows the new one by itself, as it does since December 2026: it sets these changes aside in
`replaced/`, gets a full copy, and follows. That copy is usual after a crash or a cut network, and needs room for a
second copy of the data beside the first.

What `failover` adds is that this happens without a person. So the documentation says plainly: a primary that dies can
lose its last second of writes, and nobody is asked first. Who can't accept that keeps `failover` off, or waits for
replicas before writes are confirmed, which RFC 0021 leaves for later.

## Failure modes

**Covered** (with three voters, of which one fails or is cut off):

| What happens | Result |
| --- | --- |
| The primary's machine dies | A replica takes over in about 6 seconds |
| The primary's process crashes and starts again within the lease | It keeps its role, as today |
| The network cuts the primary off from both others | It stops accepting writes after 4 s. A replica takes over after 5 to 6 s |
| The network cuts the primary off from one voter | Nothing changes. It still has a majority |
| The primary is paused for longer than its lease, then goes on | It confirms nothing until it has a lease again. By then, it learns of the new term |
| The primary's disk hangs | It asks for no lease after `failover_stall_ms`, and a replica takes over once the lease is over. If the disk answers first, the primary gets a lease again |
| A replica or the witness fails | Nothing changes for writes. Until it is back, one more failure stops automatic failover |
| A voter crashes during an election | It never votes twice in one term, since `VOTES` is synchronized first |
| Two replicas ask at the same time | At most one gets a majority in that term. The other tries a higher one later, or follows |
| A message arrives late, from an old term | It is ignored. Every message has a term |
| Every replica is too far behind | Nothing is promoted. `/status` says why |

**Not covered:**

| What happens | Result |
| --- | --- |
| Two of three voters are lost | No automatic failover. A person can use `REPLICA PROMOTE ALONE` |
| The primary's last changes before it died | Lost on the new primary, as [above](#what-can-be-lost) |
| Clocks that run more than 20% apart, or a frozen virtual machine whose clock jumps | Two primaries are possible for a short time. Their changes are kept, not dropped |
| A server with the right `replicate` that lies on purpose | It can stop writes, as in RFC 0021 |
| The whole data center fails | Nothing is left to take over. Backups are for that |
| A disk that is full | No failover, on purpose |
| A primary that answers queries wrongly but writes fine | Not noticed. Nova only watches writes and the network |

## Compatibility

- Without `failover`, nothing changes, and `VOTES` doesn't exist.
- `failover = "observe"` can run next to manual promotion for as long as an operator wants, to see what it would do.
- Version 2 of `VOTE` added the round to `RELEASE`, and the age of the candidate's data to `ASK`. A voter of version 1
  would follow a `RELEASE` that came late, so the two don't vote together: each refuses the other with
  `REPLICATION_VERSION`, logs it, and `REPLICA` shows it as `failover_failing`. See [updating from version
  1](#updating-from-version-1-of-vote).
- A server of the previous minor version can't vote. Upgrade with `failover = "observe"`, as in [RFC
  0021](0021-replication.md#servers-with-different-versions), and set it back to `on` when all three are new.
- Turning it off leaves `VOTES` in place. Turning it on again checks that the stream and the list match.

### Updating from version 1 of `VOTE`

Servers are updated one at a time. Two voters of the same version are a majority, and the third, of the other version,
is alone: nobody votes with it. So the second server to be updated decides what happens.

- If the one left alone is a replica or the witness, nothing stops. The primary keeps its lease with the other new one.
- If the one left alone is the primary, it can't renew its lease, and refuses writes once it ends. The two new ones
  elect the replica, as after any failure of the primary, after the lease and the extra wait: 5 seconds with the
  defaults. Writes stop until then, and the old primary follows the new one once it is updated too.

So the primary has to be among the first two:

1. Update the witness. The primary keeps its lease with the replica, which is still of version 1.
2. Update the primary, with a restart in place, not a planned promotion: the replica it would hand over to is still of
   version 1, and the witness wouldn't vote for it. Writes stop for as long as the restart takes, and the primary gets
   its lease back from the witness. Meanwhile nobody can elect the replica, which is alone.
3. Update the replica. It votes with the other two again.

Without even that pause, set `failover = "observe"` on all three first, update them, and set it back to `on`. In
`observe`, a primary needs no lease, so nothing stops, but each server restarts twice, and nothing takes over by itself
meanwhile.

**Later versions** should not need either. `VOTE` already says the lowest and highest version that a voter speaks, so a
new voter can speak the old version to an old one, and leave out only what the old one can't handle safely, until all
three speak the new one. For this change that would have meant: while a voter of version 1 takes part, a primary that
hands over never releases its lease, and the replica waits for the lease to end, a few seconds longer. A version should
be refused only when no such safe subset exists.

## Observability and security

| Metric | Meaning |
| --- | --- |
| `nova_failover_term` | The highest term that this voter knows |
| `nova_failover_lease_seconds` | On the primary, how long its lease lasts still. 0 means that it refuses writes |
| `nova_failover_lease_limit_seconds` | How long a lease lasts from when the primary gets one, from `failover_lease_ms` |
| `nova_max_failover_lag_seconds` | How old a replica's data may be for it to take over by itself, from `max_failover_lag_ms`. A witness doesn't have it |
| `nova_failover_voters_reachable` | How many voters answered in the last 4 s, this one included |
| `nova_failovers_total` | Elections that this server won |
| `nova_failover_messages_dropped_total` | Messages for other voters that were dropped, since their connection was too slow. A primary that gave up its lease repeats its `RELEASE` with every beat, so one lost message doesn't hold up a planned promotion |
| `nova_failing{task="failover"}` | No majority, or no replica that may take over. `/status` says why |

`/ready?role=primary` answers 200 only on the primary with a lease, so a load balancer for writes can follow it. The
error `READ_ONLY` already names the primary, and `NO_MAJORITY` names the voters that it can't reach.

Each election is logged on every voter: who asked, the term, the vote, and the reason for a no.

Voters log in with the right `replicate`, and use encryption between machines as RFC 0021 does. A witness stores no
data, but whoever controls it can block failover, so it is protected like the other servers.

## Testing

The votes and leases are code without a network in `crates/replication`, like the rest of RFC 0021: messages and a clock
go in, messages and stored files come out. That allows a simulation of thousands of runs per second.

- **The main check.** Three or five voters, with random cuts of the network, lost and late messages, crashes at every
  step, pauses, and clocks whose speeds differ by up to 10%. A checker with the simulation's own clock fails if two
  servers hold a lease at the same moment, or two win the same term.
- **No change is dropped.** With writes running: every confirmed change is on the new primary, or in a replaced file.
- **The lag limit.** A replica that is further behind than `max_failover_lag_ms` never wins without `FORCE`, nor one cut
  off long before the primary stopped.
- **Planted mistakes,** which the checker must find: counting the lease from the answer instead of from sending,
  forgetting to synchronize `VOTES`, voting before the extra second, checking the lease when a write arrives instead of
  when it is confirmed.
- **Real processes,** in the weekly job for failures on purpose (N-39): `kill -9`, `SIGSTOP` for 10 seconds, the network
  cut with `iptables`, and a disk that hangs. Writes go on in a loop, and afterwards every confirmed write must be on
  the primary or in a replaced file. This is what Jepsen does, and what Milestone 11's exit criteria ask for.
- A fuzz target for the new messages and for `VOTES`.

**To measure before it counts as done:** the time from killing the primary until the first write is confirmed again,
with the goal of below 7 seconds, and the cost of leases for writes, with the goal of none that can be measured.

## Rollout

| Step | What it contains |
| ---: | --- |
| 1 | Votes and leases as code without a network, with the simulation and the checker |
| 2 | `VOTES`, the witness, the settings, the messages, and the metrics. Only `observe`: it logs what it would do |
| 3 | `on`: automatic promotion, and `REPLICA PROMOTE` through the voters |
| 4 | The hung disk, `REPLICA PROMOTE ALONE`, and the weekly test with real processes |

It starts after step 6 of RFC 0021, since it needs promotion and terms. Step 1 can be built earlier.

## Changes while building it

Steps 1 to 4 of the rollout are built. The weekly test with a cut network passed on 22 December 2026, with a witness
and with three data servers ([run 51200619779](https://github.com/adelekecode/Nova/actions/runs/51200619779)):
`crates/replication/src/failover` holds the votes and leases without a network, and a simulation checks them, and the
server votes with them in `failover = "observe"` or `"on"`. These came up, and the code follows them:

| What the RFC said | What Nova does, and why |
| --- | --- |
| A replica asks for votes for the next term at once | It first asks with `ASK` marked as a **trial**, which stores nothing anywhere. Only if a majority would vote does it store the next term and ask for real. A replica cut off from the primary, but not from the witness, would otherwise raise the term of every voter again and again, and a voter that knows a newer term refuses the primary's lease |
| A voter that gets a message with a higher term stores it first | Except an `ASK`: a voter that says no **stores nothing**, for the same reason |
| `BEAT` has the role, the last term, the position, and the round | It also says whether a replica **may stand**: whether it has the whole copy and isn't too far behind. A voter prefers a replica with a longer history only if that one may stand, so a replica that may not never blocks the others |
| Every message has the stream, the checksum of the voters, and the highest term | It also has the **ID of the sender**, which `VOTES` keeps for the vote |
| `VOTES` | Its parts are as listed, which makes **104 bytes** |
| The primary refuses to vote while it holds a lease | It refuses while it **sends rounds**, as a voter that confirmed one would, so a primary that only lost its answers still doesn't vote for another server |
| The checker of the simulation finds planted mistakes | It finds a lease counted from the answer, and a vote without the extra second. A vote answered before `VOTES` is stored can't be found there: after a restart, a voter waits a whole lease before its first vote, which also protects that case. A test checks the order of storing and answering instead |
| Step 2: the server votes, with `failover = "observe"` | Built |
| Step 3: `on`, with automatic promotion and `REPLICA PROMOTE` through the voters | Built. `REPLICA PROMOTE` runs the handover of RFC 0021, and the primary sends `RELEASE` once the replica confirmed its last change: released earlier, the voters could elect the replica before that change arrives. If the replica leaves before that, the primary still holds its lease, so nobody can have taken over, and it accepts writes again. If the voters don't elect the replica after the release, because it leaves or can't win, the primary **goes on by itself**: twice the lease and the extra second after the release, when the replica's own wait for its election is over too, it asks the voters for leases in its term again, and accepts writes once it holds one, about 10 seconds with the default lease. A voter that voted for another meanwhile refuses it, so this can't give two leases. Its new rounds are newer than the one in its `RELEASE`, and a voter that answered one ignores that `RELEASE` if it comes late, so it can't vote for the replica while the primary's lease rests on it again. The replica that had the last change follows the primary again. The replica then **stands at once**, without the random wait, and stands again when `RELEASE` reaches it, in case its first `ASK` came earlier. Another replica may still win, and the command then says which. `FORCE` skips the handover and `max_failover_lag_ms`, but not a lease that the replica confirmed: it votes for itself only once that is over, as it would for another, so it waits for its election that much longer: three times the lease and the extra second, against twice without `FORCE`. Without `FORCE`, a replica whose clock or default limit doesn't fit is refused before the handover, since the voters wouldn't elect it. On a server that isn't a replica, both are refused with `FAILOVER_ON`, since a term that the voters didn't choose would leave it without a lease. The old primary accepts the new term from the replica even if it is more than one above its own |
| The new primary's term in `REPLICATION` | It has the **number of the voters' term**, which may be more than one above the last, since elections that nobody won count too. It was accepted only up to 1,000 above, so a group whose takeovers failed many times in a row could raise the voters' term beyond what any server could begin, and stay without a primary. Now any number up to 2^63 is accepted that rises by 2^32 at most, which elections can't reach, and a voter takes a term from a message only up to 2^31 above its own data, so that the winner can always begin its term. A list that rises by more than 1,000 at once is stored as version 3 of `REPLICATION` and sent only in version 3 of the protocol, since older builds took it for damage: a primary with such a list tells an older replica to upgrade |
| A write that waited while the lease ended is refused with `NOT_PRIMARY`, and one that arrives without a lease with `NO_MAJORITY` | Both get **`NO_MAJORITY`**, whose message says that the write may have been stored. So do other changes, such as deletions, checked the same way. The voter task publishes the end of the lease in an atomic number, so a write reads it without a lock, once when it arrives and once before its answer. Without `failover = "on"`, nothing is read |
| The other replicas follow the new primary as in RFC 0021 | RFC 0021 doesn't have that yet, so failover does it: a replica that learns of a new primary from the voters stores its address in `REPLICATION` and follows it, with the settings for a primary (`primary_user`, `primary_password_file`, `primary_tls`). With `on`, these have to fit every voter, which the server checks at its start |
| The old primary learns of the new term from the first voter that it reaches | It stops confirming writes at once, and once the voters name the new primary, it becomes `replaced` with its address, as after a planned promotion. What it had confirmed after the new term began is set aside with `REPLICA OF` of RFC 0021, in `replaced/<term>-<time>.changes` |
| `BEAT` comes from the thread that confirms writes, and stops after `failover_stall_ms` | The engine notes, in every durability mode, since when the oldest store or synchronization of its log that hasn't ended began. A store or synchronization while the log is locked and the background thread's synchronization, which doesn't keep it locked, can overlap, so each has **an atomic number of its own**, and the older of the two counts. A single number, as first built, forgot a wait that began while another was under way, once the other ended, so a disk that hung then didn't show. **What counts** is every single operation on the disk while the log is locked, since every write waits then: storing and synchronizing writes, the marks in the log, ending a log and creating the next one, the files that a command stores, such as rules, deletions and descriptions, and deleting `RESERVE`. **The background threads' work counts as well**, but only while the thread that holds the log waits for them, such as a write that waits for room in memory, a deletion that waits for segments to reach the disk, or anything that waits for the files that a background thread holds. Then the single operation on the disk that the checkpoint thread or the rollup thread is in counts, from the later of its start and the start of that wait: writing, synchronizing, renaming or deleting a segment, a copy of its index or the manifest, reading a segment to merge it, removing the logs that segments replaced or keeping them for replicas, and filling or deleting `RESERVE`. Looking at the free space doesn't count: a thread of its own does that, and nothing waits for it. So a merge made of many short operations doesn't count, however long it takes, and neither does one long synchronization before a write began to wait for it. Each of the two threads has a number of its own, which only it sets. **What doesn't count** is the background threads' work while no write waits for it; the work on the disk of a thread that doesn't hold the log, such as a backup that notes the files, even while a write waits for them; and what a start does before the server takes part in failover. The voter task reads the numbers on every tick, without a lock. Once it reaches `failover_stall_ms`, the primary **stops asking for a lease**, and stops standing: it sends no rounds, so the lease ends as if the primary were paused, and a replica takes over. `BEAT` keeps going, though not as the primary's, since the other voters still need to know whom it reaches. It doesn't send `RELEASE`, so that it can ask again once the disk answers: a `RELEASE` that arrived late could make a voter vote while the lease that it gave again still lasts. A replica takes over after the lease and the extra second, which matters little after `failover_stall_ms`. A full disk refuses writes at once, so it doesn't count |
| Real processes in the weekly job: `kill -9`, `SIGSTOP`, `iptables`, a hung disk | `crates/server/tests/failover.rs` runs `kill -9` and `SIGSTOP` with every build, with writes in a loop to both servers. Every confirmed write is on the new primary or in the old one's log, and the old primary confirms no write that was sent after the new one confirmed its first. The network cut needs root, so it runs in the weekly job, where it first passed on 22 December 2026: a primary cut off from the others, or whose messages didn't arrive, was replaced in 4.6 to 5.3 seconds. `scripts/partition.py` puts each server in a network namespace of its own, and cuts the links between them, in both directions or in one, makes them lossy, or changes them at random, while clients write. It checks that no server confirms a write while another one may still hold a lease, that every confirmed write is on the last primary or in `replaced/`, and that a primary cut off from the others is replaced within 7 seconds; the hung disk is tested in the server's own tests |
| To measure: the time until a write is confirmed again, below 7 seconds | With the default lease of 4 seconds, **about 4.7 seconds** after `kill -9` and **about 5.2** after `SIGSTOP`, on the machine that built it; with a lease of 1 second, about 1.7 and 2.2. The writes that only the old primary's log had were the last 30 to 40 milliseconds before it stopped, since writes don't wait for replicas. A witness uses **about 11.5 MB** of memory |
| `REPLICA PROMOTE ALONE` | Built. It writes the file **`FAILOVER_OFF`** next to `VOTES` before anything else, then stops the voter task, so a primary needs no lease from then on and nobody can reach this server with `VOTE`. At a start, the file keeps failover off, and the log says to delete it once the others follow this server again. Sent to a primary that lost its majority, it only turns failover off, so that it writes again. A replica asked to stand that no majority elects hears that `ALONE` exists. The others are added again with `REPLICA OF` of RFC 0021 |
| A replica that gets a new copy keeps `VOTES` | Putting a copy in place deleted everything in the data directory but the state of replication, so a voter forgot its vote and could have voted twice in one term. It now **keeps `VOTES`**, `FAILOVER_OFF`, and the directory `replaced` |
| `VOTE <lowest> <highest>` | `VOTE <lowest> <highest> <place>`: the sender's **place in the list**, counted from 1. Each voter sends its messages over the connection that it opened, and only reads on the ones that others opened, so the receiver needs to know who sends |
| How a voter knows which entry of `voters` is its own | The entry whose port it listens on, at an address of this machine. With `0.0.0.0`, an address counts if the machine can bind it |
| The witness sends `LEASE` and `VOTED` | It sends `BEAT` too, with no history, so that every voter knows which others it can reach, for `nova_failover_voters_reachable` |
| The witness's `VOTES` has the stream | A new witness learns it from the first voter with the same list, and stores it. Its `REPLICATION` has the new role `witness`, with its ID |
| A witness answers logging in, `VOTE`, `REPLICA`, and `/status` | Also `PING`, which load balancers use. Everything else gets the error `WITNESS`. It refuses to start with `http_listen` |
| `voters_user`, `voters_password_file`, `voters_tls_ca` | Also `voters_tls` and `voters_allow_unencrypted`, as for a replica and its primary. A voter on another machine needs one of them |
| `REPLICA` shows failover | It shows the mode, the term, the primary that the voters know, the lease left on the primary, how many voters it reaches, and whether failover fails. Why it fails is in `/status`, since `REPLICA` answers one line |
| A replica doesn't stand while its clock or default expiry differs | Built. It compares its clock with the one that the primary sent last in `STATE`, plus the time since by a clock that can't be set, and the default limit that the primary sends there, which was always 0 before. `REPLICA` shows `clock_off_ms` and `fits_primary=false`, and `/status` shows `unfit_to_promote` with what differs. A person can still promote it, and the answer says what differs |
| A replica that was at most `max_failover_lag_ms` behind at its last contact may stand | That says nothing of what the primary confirmed **after** that contact. A replica cut off on both links, while the primary went on with the witness, could take over once the primary stopped, without those writes. Judging that on the replica alone, with the time since its last contact, kept an up-to-date replica from ever taking over after a witness that was away for longer than the limit. So the **other voters judge it**, as above. `REPLICA` shows the voters that refused the replica in its last election, with their reasons, as `failover_refused`, and so does `/status` |
| A candidate that a voter refused asks again after its candidacy, 2 s later | A voter that refused it with `LeaseHeld` is **asked again 100 ms later**, with the same term, until the candidacy ends: its wait often ends a few milliseconds after it refused. The weekly network test found that, with three data servers, a replica that had lost only the primary asked at its own rhythm, just before the other replica's wait for the lease ended. The other stood right after with fewer changes, was refused, and the takeover took 7.1 s. With a witness, which never stands, the same costs up to 2 s. A voter writes `voted` to its log only when its answer to that candidate changes, so the asks don't fill it |
| The random wait keeps two replicas from asking at the same moment | Not reliably: two replicas with the same history could still ask within one round trip, each vote for itself, and **split the term**, about 5 times in 100 in the simulation with three data servers. A replica now waits 500 ms for each replica that should go first, by history and then by place, before its random wait of up to 250 ms, as Redis Cluster ranks replicas by their offset. A replica that is down stops counting once its last report is 2 s old |

## Alternatives

N-45 asks for three to be compared. All of them need three machines for the same reason: with two, nobody can tell a
dead server from a broken cable.

| | Processes | Extra software | A cut-off primary stops | Switch over in | Work in Nova |
| --- | --- | --- | --- | --- | --- |
| **Votes and leases among the servers** (this RFC) | 2 with data and a witness, or 3 with data | None | Yes, after 4 s | About 6 s | Medium |
| **Separate watchers,** as Redis Sentinel | 2 with data and 3 watchers | None | Only with a setting like `min_replicas`, after 10 s | 5 to 60 s in Redis' examples | Medium |
| **Raft for every write** | 3 with data | None | Yes | 1 to 2 s, and nothing lost | Large |
| **Leave it to other tools,** such as Patroni with etcd, Pacemaker, or Kubernetes | 2 with data, and 3 of etcd or similar | etcd, Consul, or Kubernetes | Only if the tool fences it | 30 s with Patroni's defaults | Small |

- **Separate watchers.** In Redis, Sentinels watch the primary, and a majority of them must agree before one promotes a
  replica. They are good at it, and can also tell clients where the primary is. But they don't stop a primary that is
  cut off from them. Redis' own documentation says that what it accepts then is lost, and only `min-replicas-to-write`
  limits that. It also means five processes instead of three. The vote here is the same idea, with the data servers as
  voters, so the primary can stop itself.
- **Raft for every write.** A write is confirmed once a majority has it, so nothing is ever lost. But every write waits
  for a second machine, which is what question 1 of RFC 0021 recommends against, and it needs three copies of the data.
  It could come later as an option for single writes, since the terms here are the same as Raft's.
- **Other tools.** Nova would only offer what they need: `REPLICA PROMOTE FORCE`, terms that fence an old primary, and
  `/ready`. That is the least work, and some operators will prefer it, especially on Kubernetes. But each user has to
  get fencing right, which is where most such setups fail, and a time-series database that writes all day has little
  time to notice a mistake. Nothing here prevents it: with `failover = "off"`, those tools can still use RFC 0021's
  commands.
- **A lease in etcd** instead of among the voters. That is the Patroni way and works well, but makes etcd a dependency
  of every setup with failover, against Nova's single binary.
- **Doing nothing.** RFC 0021 alone is safe, but a primary that dies at night stops all writes until a person acts.

**The recommendation is the first one.** What it costs to run: a third machine, which can be the smallest that a
provider rents, since the witness keeps a file of about 100 bytes and needs a few MB of memory; and fewer than 20 small
messages a second between the voters.

## Open questions

These don't block acceptance:

- Are 500 ms, 4 seconds, and 1 second the right numbers for a data center? Between regions, all three would be larger.
- Should the witness be built into `nova-server`, or be a binary of its own? This RFC uses the same binary, so there is
  one thing to install.
- Should a replica that was cut off from the primary but not from the others warn before it takes over? It can't know
  whether the primary still reaches clients, but the lease makes sure that the primary has stopped by then.

## Questions for the owner

**1. Should Nova switch to the second server by itself?**

Say the main machine dies at 3 in the morning.

- **A: Yes, as a setting** (recommended). Writing works again after about 6 seconds, without anyone. The price: a third
  small machine, and the last second of writes before the crash can be missing. Who doesn't want that leaves it off.
- **B: Only with a person,** as RFC 0021 does now. Nothing is decided without someone checking, but nobody can write
  until then.

I recommend A, built after RFC 0021 works, and first only in the mode `observe`, which logs what it would do.

**2. How far behind may a replica be and still take over by itself?**

Say the replica was 30 seconds behind because its disk was slow, and then the primary dies. Taking over would lose those
30 seconds.

I recommend 10 seconds. If it is further behind, it waits for a person, who might still get the old disk back.

**3. Should Redis clients find the new primary by themselves?**

Many Redis client libraries can ask Redis Sentinel where the primary is, and switch when it moves. Nova could answer the
same question.

I recommend yes, as a later step. Until then, clients get an error that names the new primary.

**4. Should a hung disk count as a failure?**

If the primary's disk stops answering, writes wait but the machine looks alive.

I recommend yes, after 30 seconds of waiting writes. A full disk doesn't count, because the second one is likely full
too.
