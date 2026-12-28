//! A simulation of voters: messages are cut, dropped, and delayed, voters crash and pause, and their clocks run at
//! different speeds. The checker fails if two voters hold a lease at the same moment, or two win the same term.

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::{Position, Term, Terms};

mod slow_trials;
mod terms;

/// A replica that just heard from its primary, without a limit on the age of its data: the simulation leaves that to
/// tests of its own.
const fn in_contact() -> Age {
    Age::Known(DataAge {
        lag_ms: 0,
        since_contact_ms: 0,
        limit_ms: u64::MAX,
    })
}

/// Random numbers that the seed decides, so that a failure can be repeated.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit.max(1)
    }

    fn chance(&mut self, per_million: u64) -> bool {
        self.below(1_000_000) < per_million
    }
}

/// What a voter's stored role says, which survives its crashes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stored {
    Replica,
    Primary,
    /// It handed over its writes, as the server's role `handing over` says, and isn't the primary: it stands only for
    /// the term right after its history's. A primary that gave up its lease to hand over is this, until it goes on.
    HandedOver,
}

/// One voter in the simulation, with what survives its crashes.
struct Slot {
    node: Option<Node>,
    setup: Setup,
    stored: Votes,
    /// What its stored role says.
    role: Stored,
    history: History,
    may_stand: bool,
    /// Its clock runs this many thousandths as fast as the simulation's.
    rate: u64,
    offset: Millis,
    down_until: Millis,
    paused_until: Millis,
    restarts: u64,
    /// Whether it hands over to a replica: it confirms no writes meanwhile.
    handing_over: bool,
    /// Until when its disk keeps writes waiting, so that it keeps quiet if it is the primary.
    quiet_until: Millis,
    /// How long its server takes to store the term that it won: 0 stores it at once.
    store_ms: Millis,
    /// Until when its server stores the term that it won, and which term: its voter goes on with the older term in its
    /// history meanwhile, as the server's does.
    storing: Option<(Millis, u64)>,
    /// Whether its server can't store the term that it wins, as on a full disk: it gives up the lease at once, and its
    /// history stays as it was.
    takeover_fails: bool,
    /// How long each trial of its disk takes before it may stand, as on a slow disk that works: 0 takes no time.
    trial_ms: Millis,
    /// Since when its trial runs, if one does, and when the last one ended.
    trial_from: Option<Millis>,
    trial_ended: Millis,
}

impl Slot {
    fn clock(&self, now: Millis) -> Millis {
        self.offset + now * self.rate / 1000
    }

    fn running(&self, now: Millis) -> bool {
        self.node.is_some() && now >= self.paused_until
    }
}

struct Delivery {
    from: usize,
    to: usize,
    envelope: Envelope,
    message: VoterMessage,
}

/// Orders histories: by term, then by position.
fn order(history: History) -> (u64, u64) {
    (history.term, history.position.get())
}

/// What a run may do to the voters.
#[derive(Clone, Copy)]
struct Chaos {
    voters: usize,
    witness: bool,
    /// Seconds of faults, followed by seconds in which all is well.
    faulty_seconds: u64,
    calm_seconds: u64,
    mistake: Option<Mistake>,
    /// The largest difference of clock speeds, in thousandths.
    drift: u64,
}

struct Sim {
    random: Random,
    now: Millis,
    slots: Vec<Slot>,
    queue: BTreeMap<(Millis, u64), Delivery>,
    sent: u64,
    /// Voters in different groups can't reach each other.
    groups: Vec<u8>,
    groups_until: Millis,
    /// Links that lose every message, from one voter to another.
    blocked: Vec<(usize, usize)>,
    drop_per_million: u64,
    longest_delay: Millis,
    winners: HashMap<u64, usize>,
    /// The newest write that a primary confirmed.
    confirmed: History,
    leases_seen: u64,
    elections_won: u64,
    /// Whether a voter that wins a term must have every write that a primary confirmed.
    winners_keep_writes: bool,
    /// Whether a voter may crash right after it stores its votes.
    crashes_after_storing: bool,
    /// A mistake of the server, not of its voter: a new primary confirms writes before its term is stored.
    confirm_before_stored: bool,
}

const STEP: Millis = 10;

impl Sim {
    fn new(seed: u64, chaos: Chaos) -> Self {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let stream = StreamId::from_bytes([7; 16]);
        let addresses: Vec<String> = (0..chaos.voters)
            .map(|voter| format!("10.0.0.{voter}:7422"))
            .collect();
        let checksum = VotersChecksum::of(&addresses);
        let first = History {
            term: 1,
            position: Position::ZERO,
        };
        let slots = (0..chaos.voters)
            .map(|me| {
                let witness = chaos.witness && me == chaos.voters - 1;
                let mut server = [0; 16];
                server[0] = u8::try_from(me).unwrap() + 1;
                let setup = Setup {
                    me,
                    voters: chaos.voters,
                    server: ServerId::from_bytes(server),
                    stream,
                    checksum,
                    address: addresses[me].clone(),
                    witness,
                    timing: Timing::default(),
                };
                let rate = 1000 - chaos.drift / 2 + random.below(chaos.drift + 1);
                Slot {
                    node: None,
                    stored: Votes::new(stream, checksum, 1),
                    role: if me == 0 {
                        Stored::Primary
                    } else {
                        Stored::Replica
                    },
                    history: if witness { History::default() } else { first },
                    may_stand: !witness,
                    setup,
                    rate,
                    offset: random.below(1_000_000),
                    down_until: 0,
                    paused_until: 0,
                    restarts: 0,
                    handing_over: false,
                    quiet_until: 0,
                    store_ms: 0,
                    storing: None,
                    takeover_fails: false,
                    trial_ms: 0,
                    trial_from: None,
                    trial_ended: 0,
                }
            })
            .collect();
        let mut sim = Self {
            random,
            now: 0,
            slots,
            queue: BTreeMap::new(),
            sent: 0,
            groups: vec![0; chaos.voters],
            groups_until: 0,
            blocked: Vec::new(),
            drop_per_million: 0,
            longest_delay: 5,
            winners: HashMap::new(),
            leases_seen: 0,
            confirmed: History::default(),
            elections_won: 0,
            winners_keep_writes: false,
            crashes_after_storing: true,
            confirm_before_stored: false,
        };
        for voter in 0..chaos.voters {
            sim.start(voter, chaos.mistake);
        }
        sim
    }

    fn start(&mut self, voter: usize, mistake: Option<Mistake>) {
        let seed = self.random.next();
        let slot = &mut self.slots[voter];
        let clock = slot.clock(self.now);
        let mut node = Node::new(
            slot.setup.clone(),
            slot.stored,
            slot.role == Stored::Primary,
            slot.history,
            seed,
            clock,
        );
        node.mistake = mistake;
        node.set_history(slot.history, slot.may_stand);
        node.set_age(in_contact(), clock);
        node.set_handed_over(slot.role == Stored::HandedOver);
        slot.node = Some(node);
        slot.restarts += 1;
    }

    /// Brings faults at random, and returns the voter that gives up its lease for a handover that nobody finishes, if
    /// any.
    fn faults(&mut self, mistake: Option<Mistake>) -> Option<usize> {
        let voters = self.slots.len();
        let random = &mut self.random;
        if self.now >= self.groups_until && random.chance(2_000) {
            for group in &mut self.groups {
                *group = u8::try_from(random.below(2)).unwrap();
            }
            self.groups_until = self.now + 500 + random.below(12_000);
        } else if self.now >= self.groups_until {
            self.groups.fill(0);
        }
        if random.chance(1_000) {
            self.drop_per_million =
                [0, 0, 50_000, 200_000, 500_000][usize::try_from(random.below(5)).unwrap()];
            self.longest_delay = [5, 50, 300, 2_000][usize::try_from(random.below(4)).unwrap()];
        }
        if random.chance(1_000) {
            let voter = usize::try_from(random.below(voters as u64)).unwrap();
            let slot = &mut self.slots[voter];
            if slot.node.is_some() {
                slot.node = None;
                slot.down_until = self.now + 100 + random.below(8_000);
            }
        }
        if random.chance(600) {
            let voter = usize::try_from(random.below(voters as u64)).unwrap();
            self.slots[voter].paused_until = self.now + 100 + random.below(9_000);
        }
        // A planned promotion that nobody finishes: the primary gives up its lease, and goes on once it may.
        let releases = random
            .chance(300)
            .then(|| usize::try_from(random.below(voters as u64)).unwrap());
        // A disk that hangs, and answers again.
        if random.chance(600) {
            let voter = usize::try_from(random.below(voters as u64)).unwrap();
            self.slots[voter].quiet_until = self.now + 100 + random.below(9_000);
        }
        for voter in 0..voters {
            if self.slots[voter].node.is_none() && self.now >= self.slots[voter].down_until {
                self.start(voter, mistake);
            }
        }
        releases
    }

    fn calm(&mut self, mistake: Option<Mistake>) {
        self.groups.fill(0);
        self.drop_per_million = 0;
        self.longest_delay = 5;
        for voter in 0..self.slots.len() {
            self.slots[voter].paused_until = self.slots[voter].paused_until.min(self.now);
            self.slots[voter].quiet_until = self.slots[voter].quiet_until.min(self.now);
            if self.slots[voter].node.is_none() {
                self.start(voter, mistake);
            }
        }
    }

    fn step(&mut self) -> Result<(), String> {
        let due: Vec<_> = self
            .queue
            .range(..=(self.now, u64::MAX))
            .map(|(key, _)| *key)
            .collect();
        for key in due {
            let delivery = self.queue.remove(&key).unwrap();
            let slot = &self.slots[delivery.to];
            if slot.node.is_none() {
                continue;
            }
            if self.now < slot.paused_until {
                self.sent += 1;
                self.queue.insert((slot.paused_until, self.sent), delivery);
                continue;
            }
            self.deliver(delivery)?;
        }
        self.store_terms();
        self.try_disks();
        for voter in 0..self.slots.len() {
            if self.slots[voter].running(self.now) {
                let clock = self.slots[voter].clock(self.now);
                let quiet = self.now < self.slots[voter].quiet_until;
                let handed_over = self.slots[voter].role == Stored::HandedOver;
                let node = self.slots[voter].node.as_mut().unwrap();
                node.set_quiet(quiet);
                node.set_handed_over(handed_over);
                let out = node.tick(clock);
                self.carry_out(voter, out)?;
            }
        }
        self.write();
        self.check()
    }

    /// Like the server, a replica with slow trials of its disk tries it again twice as long after each trial ends as
    /// the trial took, and a second at least, and doesn't stand while a trial has run for a second or more. A trial that
    /// ends passes, however long it took.
    fn try_disks(&mut self) {
        const TRY_EVERY_MS: Millis = 1_000;
        const TRIAL_SLOW_MS: Millis = 1_000;
        let now = self.now;
        for slot in &mut self.slots {
            if slot.trial_ms == 0 {
                continue;
            }
            let Some(node) = &mut slot.node else {
                continue;
            };
            match slot.trial_from {
                Some(from) if now >= from + slot.trial_ms => {
                    slot.trial_from = None;
                    slot.trial_ended = now;
                }
                None if now >= slot.trial_ended + TRY_EVERY_MS.max(2 * slot.trial_ms) => {
                    slot.trial_from = Some(now);
                }
                _ => {}
            }
            let slow = slot
                .trial_from
                .is_some_and(|from| now >= from + TRIAL_SLOW_MS);
            node.set_history(slot.history, slot.may_stand && !slow);
        }
    }

    /// Like the server, which hands its voter the term that it stored, a winner's voter goes on with the older term
    /// until the new one is stored.
    fn store_terms(&mut self) {
        for slot in &mut self.slots {
            let Some((until, term)) = slot.storing else {
                continue;
            };
            if self.now >= until {
                slot.storing = None;
                slot.history.term = slot.history.term.max(term);
            }
            if let Some(node) = &mut slot.node {
                node.set_history(slot.history, slot.may_stand);
            }
        }
    }

    fn deliver(&mut self, delivery: Delivery) -> Result<(), String> {
        let to = delivery.to;
        let clock = self.slots[to].clock(self.now);
        let slot = &mut self.slots[to];
        let node = slot.node.as_mut().unwrap();
        // A replica gets the changes of the primary that it follows, as RFC 0021 sends them.
        if let VoterMessage::Beat(beat) = &delivery.message
            && beat.primary
            && !slot.setup.witness
            && !node.is_primary()
            && delivery.envelope.term >= node.votes().term
            && beat.history > slot.history
        {
            slot.history = beat.history;
            node.set_history(slot.history, slot.may_stand);
        }
        if let VoterMessage::Beat(beat) = &delivery.message
            && beat.primary
            && !slot.setup.witness
            && !node.is_primary()
        {
            node.set_age(in_contact(), clock);
        }
        let out = node.receive(delivery.from, &delivery.envelope, delivery.message, clock);
        self.carry_out(to, out)
    }

    /// Makes the primary `voter` give up its lease for a handover, and returns what it sends. Like the server, which
    /// is then `handing over`, it doesn't count as the primary on restart, and stands only for the term right after
    /// its history's.
    fn release(&mut self, voter: usize, resume: bool) -> Vec<Output> {
        let clock = self.slots[voter].clock(self.now);
        let slot = &mut self.slots[voter];
        slot.role = Stored::HandedOver;
        let node = slot.node.as_mut().unwrap();
        node.set_handed_over(true);
        let out = node.release(clock);
        if resume {
            node.resume();
        }
        out
    }

    /// Makes `voter` give up its lease, if it is the primary, and go on once nobody took over.
    fn release_and_resume(&mut self, voter: usize) -> Result<(), String> {
        let primary = self.slots[voter]
            .node
            .as_ref()
            .is_some_and(Node::is_primary);
        if !self.slots[voter].running(self.now) || !primary {
            return Ok(());
        }
        let out = self.release(voter, true);
        self.carry_out(voter, out)
    }

    fn carry_out(&mut self, voter: usize, out: Vec<Output>) -> Result<(), String> {
        for output in out {
            match output {
                Output::Store(stored) => {
                    self.slots[voter].stored = stored;
                    // A crash right after storing loses what would have followed.
                    if self.crashes_after_storing && self.random.chance(2_000) {
                        let pause = 100 + self.random.below(3_000);
                        let slot = &mut self.slots[voter];
                        slot.node = None;
                        slot.down_until = self.now + pause;
                        return Ok(());
                    }
                }
                Output::Send {
                    to,
                    envelope,
                    message,
                } => {
                    if self.groups[voter] != self.groups[to]
                        || self.blocked.contains(&(voter, to))
                        || self.random.chance(self.drop_per_million)
                    {
                        continue;
                    }
                    let delay = 1 + self.random.below(self.longest_delay);
                    self.sent += 1;
                    self.queue.insert(
                        (self.now + delay, self.sent),
                        Delivery {
                            from: voter,
                            to,
                            envelope,
                            message,
                        },
                    );
                }
                Output::Promote { term, .. } => {
                    if let Some(&winner) = self.winners.get(&term)
                        && winner != voter
                    {
                        return Err(format!("voters {winner} and {voter} both won term {term}"));
                    }
                    let slot = &self.slots[voter];
                    // Async replication may lose the last writes of a primary that dies, within a limit. A server
                    // that handed over, though, must lack nothing that a primary confirmed after it.
                    if slot.role == Stored::HandedOver
                        && order(slot.history) < order(self.confirmed)
                    {
                        return Err(format!(
                            "voter {voter} handed over at {:?}, and won term {term} without the writes confirmed up \
                             to {:?}",
                            slot.history, self.confirmed
                        ));
                    }
                    if self.winners_keep_writes && order(slot.history) < order(self.confirmed) {
                        return Err(format!(
                            "voter {voter} won term {term} at {:?}, without the writes confirmed up to {:?}",
                            slot.history, self.confirmed
                        ));
                    }
                    self.winners.insert(term, voter);
                    self.elections_won += 1;
                    // Like the server, which begins the term after its history's last, or fails to take over.
                    if self.slots[voter].takeover_fails
                        || !can_begin(self.slots[voter].history.term, term)
                    {
                        let clock = self.slots[voter].clock(self.now);
                        let out = self.slots[voter].node.as_mut().unwrap().release(clock);
                        self.carry_out(voter, out)?;
                        continue;
                    }
                    let now = self.now;
                    let slot = &mut self.slots[voter];
                    slot.role = Stored::Primary;
                    if slot.store_ms == 0 {
                        slot.history.term = term;
                    } else {
                        slot.storing = Some((now.saturating_add(slot.store_ms), term));
                    }
                }
                Output::StepDown { .. } => {
                    let slot = &mut self.slots[voter];
                    if slot.role == Stored::Primary {
                        slot.role = Stored::Replica;
                    }
                }
                Output::Resume { .. } => self.slots[voter].role = Stored::Primary,
                // It follows another primary, and isn't handing over anymore.
                Output::Follow { voter: other, .. } if other != voter => {
                    let slot = &mut self.slots[voter];
                    if slot.role == Stored::HandedOver {
                        slot.role = Stored::Replica;
                    }
                }
                Output::Follow { .. } | Output::Decided { .. } => {}
            }
        }
        Ok(())
    }

    /// The primary confirms a write whenever it holds a lease.
    fn write(&mut self) {
        for slot in &mut self.slots {
            if !slot.running(self.now)
                || slot.handing_over
                || (slot.storing.is_some() && !self.confirm_before_stored)
            {
                continue;
            }
            let clock = slot.clock(self.now);
            let node = slot.node.as_mut().unwrap();
            if node.is_primary() && node.holds_lease(clock) {
                slot.history.position = Position::new(slot.history.position.get() + 1);
                node.set_history(slot.history, slot.may_stand);
                // A write confirmed before the term is stored still belongs to the new term.
                let written = History {
                    term: slot.storing.map_or(slot.history.term, |(_, term)| term),
                    ..slot.history
                };
                if order(written) > order(self.confirmed) {
                    self.confirmed = written;
                }
            }
        }
    }

    fn check(&mut self) -> Result<(), String> {
        let holders: Vec<usize> = (0..self.slots.len())
            .filter(|&voter| {
                let slot = &self.slots[voter];
                slot.running(self.now)
                    && slot
                        .node
                        .as_ref()
                        .unwrap()
                        .holds_lease(slot.clock(self.now))
            })
            .collect();
        if holders.len() > 1 {
            return Err(format!(
                "voters {holders:?} hold a lease at {} ms",
                self.now
            ));
        }
        self.leases_seen += holders.len() as u64;
        Ok(())
    }

    /// Whether nobody is the primary only since the server with the longest history handed over, and another voter
    /// took the term right after its history: it waits for that one, or for a primary to follow.
    fn waits_after_handover(&self) -> bool {
        let longest = self
            .slots
            .iter()
            .filter(|slot| !slot.setup.witness)
            .map(|slot| order(slot.history))
            .max();
        self.holder().is_none()
            && self.slots.iter().any(|slot| {
                slot.role == Stored::HandedOver
                    && Some(order(slot.history)) == longest
                    && slot
                        .node
                        .as_ref()
                        .is_some_and(|node| node.next_term_taken().is_some())
            })
    }

    fn holder(&self) -> Option<usize> {
        (0..self.slots.len()).find(|&voter| {
            let slot = &self.slots[voter];
            slot.running(self.now)
                && slot
                    .node
                    .as_ref()
                    .unwrap()
                    .holds_lease(slot.clock(self.now))
        })
    }
}

/// Whether a server whose last term is `last` can begin `term`, which the voters elected it in, by the rule that its
/// server applies.
fn can_begin(last: u64, term: u64) -> bool {
    let id = TermId::from_bytes([3; 16]);
    let history = Term {
        number: last.max(1),
        id,
        start: Position::ZERO,
    };
    Terms::new(vec![history])
        .is_ok_and(|mut terms| terms.begin_numbered(term, id, Position::ZERO).is_ok())
}

/// Runs one simulation, and returns what went wrong, if anything.
fn run(seed: u64, chaos: Chaos) -> Result<Sim, String> {
    let mut sim = Sim::new(seed, chaos);
    let fail = |error: String| format!("seed {seed}: {error}");
    while sim.now < chaos.faulty_seconds * 1000 {
        if let Some(voter) = sim.faults(chaos.mistake) {
            sim.release_and_resume(voter).map_err(fail)?;
        }
        sim.step().map_err(fail)?;
        sim.now += STEP;
    }
    sim.calm(chaos.mistake);
    let end = sim.now + chaos.calm_seconds * 1000;
    while sim.now < end {
        sim.step().map_err(fail)?;
        sim.now += STEP;
    }
    Ok(sim)
}

fn runs() -> u64 {
    std::env::var("NOVA_FAILOVER_RUNS")
        .ok()
        .and_then(|runs| runs.parse().ok())
        .unwrap_or(60)
}

const THREE: Chaos = Chaos {
    voters: 3,
    witness: true,
    faulty_seconds: 90,
    calm_seconds: 30,
    mistake: None,
    drift: 200,
};

#[test]
fn never_two_leases_or_two_winners_of_a_term_and_a_primary_once_all_is_well() {
    let mut elections = 0;
    let mut waiting = Vec::new();
    for (chaos, seeds) in [
        (THREE, 0..runs()),
        (
            Chaos {
                witness: false,
                ..THREE
            },
            1000..1000 + runs() / 2,
        ),
        (Chaos { voters: 5, ..THREE }, 2000..2000 + runs() / 2),
    ] {
        for seed in seeds {
            let sim = run(seed, chaos).unwrap_or_else(|error| panic!("{error}"));
            // A server that handed over stands only for the term right after its history's. If another voter took
            // that term and is gone, nobody may stand for the newest writes, and they wait for it.
            if sim.waits_after_handover() {
                waiting.push(seed);
                continue;
            }
            assert!(
                sim.holder().is_some(),
                "seed {seed}: no primary after {} calm seconds",
                chaos.calm_seconds
            );
            assert!(sim.leases_seen > 0);
            elections += sim.elections_won;
        }
    }
    // The faults are rough enough that primaries are replaced often.
    assert!(elections > runs(), "only {elections} elections");
    eprintln!(
        "{} of {} runs ended waiting for the voter that took the term after a handover: seeds {waiting:?}",
        waiting.len(),
        runs() * 2
    );
}

#[test]
fn a_killed_primary_is_replaced_within_seven_seconds() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, Chaos { drift: 0, ..THREE });
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        sim.slots[0].node = None;
        sim.slots[0].down_until = Millis::MAX;
        let killed = sim.now;
        while sim.holder().is_none() {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now - killed < 7_000,
                "seed {seed}: no new primary after 7 s"
            );
        }
        assert_eq!(sim.holder(), Some(1));
    }
}

#[test]
fn a_primary_cut_off_from_the_others_stops_before_a_replica_takes_over() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        sim.groups = vec![1, 0, 0];
        sim.groups_until = Millis::MAX;
        let cut = sim.now;
        let mut stopped = None;
        while sim.holder() != Some(1) {
            if stopped.is_none() && sim.holder().is_none() {
                stopped = Some(sim.now);
            }
            sim.step().unwrap();
            sim.now += STEP;
            assert!(sim.now - cut < 10_000, "seed {seed}");
        }
        let stopped = stopped.expect("the old primary stopped first");
        assert!(
            stopped - cut <= 4_500,
            "seed {seed}: it stopped after {} ms",
            stopped - cut
        );
    }
}

#[test]
fn a_primary_cut_off_from_one_voter_keeps_its_lease() {
    let mut sim = Sim::new(3, THREE);
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    // The replica no longer hears the primary, but the witness does.
    sim.groups = vec![0, 1, 0];
    sim.groups_until = Millis::MAX;
    while sim.now < 30_000 {
        sim.step().unwrap();
        assert_eq!(sim.holder(), Some(0), "at {} ms", sim.now);
        sim.now += STEP;
    }
    assert_eq!(
        sim.slots[1].stored.term, 1,
        "the replica raised nobody's term"
    );
    assert_eq!(sim.slots[2].stored.term, 1);
}

/// Takes a step, and starts again the voters that crashed right after storing their votes.
fn step_and_restart(sim: &mut Sim) -> Result<(), String> {
    sim.step()?;
    sim.now += STEP;
    for voter in 0..sim.slots.len() {
        if sim.slots[voter].node.is_none() && sim.now >= sim.slots[voter].down_until {
            sim.start(voter, None);
        }
    }
    Ok(())
}

/// The primary is cut off with more changes than the replica got, and the replica wins with the witness. Its server
/// takes long to store the new term, so its voter goes on with the old term in its history. Then its disk keeps writes
/// waiting, so that its lease runs out, the witness is cut off, and the old primary asks the replica for its vote. The
/// replica votes for it, since its history is shorter by the old term, and returns an error if the old primary wins
/// without a write that a primary confirmed.
fn a_term_stored_late(seed: u64, confirm_before_stored: bool) -> Result<(), String> {
    let mut sim = Sim::new(seed, THREE);
    sim.confirm_before_stored = confirm_before_stored;
    while sim.now < 3_000 {
        step_and_restart(&mut sim)?;
    }
    let ahead = History {
        term: 1,
        position: Position::new(sim.slots[0].history.position.get() + 100_000),
    };
    sim.slots[0].history = ahead;
    sim.slots[0].node.as_mut().unwrap().set_history(ahead, true);
    sim.groups = vec![1, 0, 0];
    sim.groups_until = Millis::MAX;
    sim.slots[1].store_ms = Millis::MAX;
    while sim.holder() != Some(1) {
        step_and_restart(&mut sim)?;
        assert!(sim.now < 20_000, "seed {seed}: the replica didn't win");
    }
    let won = sim.now;
    while sim.now < won + 1_000 {
        step_and_restart(&mut sim)?;
    }
    // Losing the old primary's last changes was allowed, but from now on no winner may lack a confirmed write.
    sim.winners_keep_writes = true;
    sim.slots[1].quiet_until = Millis::MAX;
    sim.groups = vec![0, 0, 1];
    while sim.holder() != Some(0) {
        step_and_restart(&mut sim)?;
        assert!(
            sim.now < won + 30_000,
            "seed {seed}: the old primary didn't win"
        );
    }
    assert!(
        sim.slots[1].storing.is_some(),
        "seed {seed}: the term was stored"
    );
    Ok(())
}

#[test]
fn a_winner_that_still_stores_its_term_hides_no_confirmed_write() {
    for seed in 0..20 {
        a_term_stored_late(seed, false).unwrap();
    }
}

/// The same with a server that confirms writes before its term is stored: its voter then hides them behind the old
/// term, and votes for a server without them.
#[test]
fn a_primary_that_confirms_before_its_term_is_stored_loses_writes() {
    for seed in 0..20 {
        let error = a_term_stored_late(seed, true).unwrap_err();
        assert!(
            error.contains("without the writes confirmed"),
            "seed {seed}: {error}"
        );
    }
}

#[test]
fn a_replica_that_may_not_stand_never_takes_over() {
    let mut sim = Sim::new(5, THREE);
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    sim.slots[1].may_stand = false;
    let history = sim.slots[1].history;
    sim.slots[1]
        .node
        .as_mut()
        .unwrap()
        .set_history(history, false);
    sim.slots[0].node = None;
    sim.slots[0].down_until = Millis::MAX;
    while sim.now < 60_000 {
        sim.step().unwrap();
        assert_eq!(sim.holder(), None);
        sim.now += STEP;
    }
}

#[test]
fn the_replica_with_the_longest_history_wins() {
    let five = Chaos {
        voters: 5,
        drift: 0,
        ..THREE
    };
    for seed in 0..20 {
        let mut sim = Sim::new(seed, five);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        // Replica 2 got further than the others before the primary died.
        let ahead = History {
            term: 1,
            position: Position::new(sim.slots[0].history.position.get() + 100),
        };
        sim.slots[2].history = ahead;
        sim.slots[2].node.as_mut().unwrap().set_history(ahead, true);
        sim.slots[0].node = None;
        sim.slots[0].down_until = Millis::MAX;
        while sim.holder().is_none() {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(sim.now < 20_000, "seed {seed}");
        }
        assert_eq!(sim.holder(), Some(2), "seed {seed}");
    }
}

#[test]
fn a_released_lease_lets_a_replica_take_over_at_once() {
    let mut sim = Sim::new(9, THREE);
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    let out = sim.release(0, false);
    let clock = sim.slots[0].clock(sim.now);
    assert!(!sim.slots[0].node.as_ref().unwrap().holds_lease(clock));
    sim.carry_out(0, out).unwrap();
    let released = sim.now;
    while sim.holder().is_none() {
        sim.step().unwrap();
        sim.now += STEP;
        assert!(
            sim.now - released < 2_000,
            "the replica waited for the lease"
        );
    }
    assert_eq!(sim.holder(), Some(1));
}

/// `REPLICA PROMOTE` makes the replica that it runs on stand at once, once the primary released its lease, though
/// another replica may also stand. Without `FORCE`, a replica that may not stand doesn't.
#[test]
fn a_replica_asked_to_stand_wins_once_the_lease_is_released() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let clock = sim.slots[1].clock(sim.now);
        sim.slots[1].may_stand = false;
        let history = sim.slots[1].history;
        let node = sim.slots[1].node.as_mut().unwrap();
        node.set_history(history, false);
        assert!(node.stand_now(clock, false).is_empty(), "seed {seed}");
        sim.slots[1].may_stand = true;
        sim.slots[1]
            .node
            .as_mut()
            .unwrap()
            .set_history(history, true);
        let out = sim.release(0, false);
        sim.carry_out(0, out).unwrap();
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
        sim.carry_out(1, out).unwrap();
        let asked = sim.now;
        while sim.holder().is_none() {
            sim.step().unwrap();
            sim.now += STEP;
            // Without the random wait, even if its first `ASK` came before the release.
            assert!(sim.now - asked < 200, "seed {seed}: nobody won at once");
        }
        assert_eq!(sim.holder(), Some(1), "seed {seed}");
    }
}

/// A planned promotion in which `RELEASE` reaches the witness only after the replica asked: the old primary, which gave
/// up its lease, votes for the replica, since the replica asks with every change that it has, and the two are a
/// majority. The replica doesn't wait for the witness, nor for its own election wait to end.
#[test]
fn a_release_late_at_the_witness_doesnt_hold_up_the_replica() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        sim.slots[0].handing_over = true;
        let last = sim.slots[0].history.position;
        while sim.slots[1].history.position < last {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let out = sim.release(0, false);
        sim.carry_out(0, out).unwrap();
        // The witness gets the RELEASE 3 s late, long after the replica asked.
        let late: Vec<_> = sim
            .queue
            .iter()
            .filter(|(_, delivery)| {
                delivery.to == 2 && matches!(delivery.message, VoterMessage::Release { .. })
            })
            .map(|(key, _)| *key)
            .collect();
        assert!(!late.is_empty(), "seed {seed}");
        for key in late {
            let delivery = sim.queue.remove(&key).unwrap();
            sim.queue.insert((sim.now + 3_000, key.1), delivery);
        }
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
        sim.carry_out(1, out).unwrap();
        sim.slots[1].handing_over = true;
        let asked = sim.now;
        while sim.holder() != Some(1) {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now - asked < 200,
                "seed {seed}: the replica didn't win at once"
            );
        }
    }
}

/// A planned promotion in which the replica's own voter never gets the `RELEASE`: the primary says again with every
/// beat that it gave up its lease, so the replica doesn't wait for the lease that it confirmed to end.
#[test]
fn a_release_lost_on_the_way_to_the_replica_doesnt_hold_it_up() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        sim.slots[0].handing_over = true;
        let last = sim.slots[0].history.position;
        while sim.slots[1].history.position < last {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let out = sim.release(0, false);
        sim.carry_out(0, out).unwrap();
        let dropped: Vec<_> = sim
            .queue
            .iter()
            .filter(|(_, delivery)| {
                delivery.to == 1 && matches!(delivery.message, VoterMessage::Release { .. })
            })
            .map(|(key, _)| *key)
            .collect();
        assert_eq!(dropped.len(), 1, "seed {seed}");
        sim.queue.remove(&dropped[0]);
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
        sim.carry_out(1, out).unwrap();
        sim.slots[1].handing_over = true;
        let asked = sim.now;
        while sim.holder() != Some(1) {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now - asked < 1_000,
                "seed {seed}: the replica waited for the lease that it confirmed"
            );
        }
    }
}

/// A planned promotion in which voters don't run for a while, as one that waits for its disk: the old primary's just
/// before it gives up its lease, while its server notes the handover, and the replica's and the witness's after, each
/// for less than the pause that a server takes for a clock that jumped. What arrived meanwhile waits for them. Once
/// they run again, the replica is elected at once, and doesn't wait for the lease that it confirmed.
#[test]
fn voters_that_pause_during_a_handover_dont_make_it_wait_for_the_lease() {
    for seed in 0..40 {
        let mut sim = Sim::new(seed, THREE);
        let run_until = |sim: &mut Sim, until: Millis| {
            while sim.now < until {
                sim.step().unwrap();
                sim.now += STEP;
            }
        };
        run_until(&mut sim, 3_000);
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        sim.slots[0].handing_over = true;
        let last = sim.slots[0].history.position;
        while sim.slots[1].history.position < last {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let resumes = sim.now + 1 + sim.random.below(1_900);
        sim.slots[0].paused_until = resumes;
        run_until(&mut sim, resumes);
        let out = sim.release(0, false);
        sim.carry_out(0, out).unwrap();
        for voter in [1, 2] {
            sim.slots[voter].paused_until = sim.now + sim.random.below(1_900);
        }
        // The replica asks its voter to stand once it has the last change, which the voter takes when it runs again.
        let stands = sim.slots[1].paused_until.max(sim.now);
        run_until(&mut sim, stands);
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
        sim.carry_out(1, out).unwrap();
        sim.slots[1].handing_over = true;
        let running = sim.slots[2].paused_until.max(sim.now);
        while sim.holder() != Some(1) {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now < running + 1_000,
                "seed {seed}: the replica waited for the lease that it confirmed, though all voters ran again at \
                 {running} ms"
            );
        }
    }
}

/// Holds up, loses, or doubles each `RELEASE` and its copies at random, by up to 3 s, so that they also arrive out of
/// order with the beats and after the primary went on. Returns the keys of the deliveries that it looked at.
fn disturb_releases(sim: &mut Sim, seen: &mut std::collections::HashSet<u64>) {
    let fresh: Vec<_> = sim
        .queue
        .iter()
        .filter(|(key, delivery)| {
            matches!(delivery.message, VoterMessage::Release { .. }) && !seen.contains(&key.1)
        })
        .map(|(key, _)| *key)
        .collect();
    for key in fresh {
        seen.insert(key.1);
        let delay = 1 + sim.random.below(3_000);
        match sim.random.below(4) {
            0 => {}
            1 => {
                sim.queue.remove(&key);
            }
            2 => {
                let delivery = sim.queue.remove(&key).unwrap();
                sim.queue.insert((key.0 + delay, key.1), delivery);
            }
            _ => {
                let delivery = &sim.queue[&key];
                let copy = Delivery {
                    from: delivery.from,
                    to: delivery.to,
                    envelope: delivery.envelope,
                    message: delivery.message.clone(),
                };
                sim.sent += 1;
                seen.insert(sim.sent);
                sim.queue.insert((key.0 + delay, sim.sent), copy);
            }
        }
    }
}

/// A planned promotion whose `RELEASE` and its copies are lost, late, doubled, and out of order, with and without the
/// primary going on if nobody takes over. A replica that is asked to stand still wins long before the lease would
/// have ended, and with one that isn't asked, the primary goes on in its term. The checker finds nothing either way.
#[test]
fn releases_that_are_lost_late_doubled_or_out_of_order_neither_hold_up_nor_mislead() {
    for seed in 0..60 {
        let resume = seed % 2 == 1;
        // Without either, nobody would take over, as intended.
        let replica_stands = !resume || seed % 4 == 1;
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        sim.slots[0].handing_over = true;
        if !replica_stands {
            sim.slots[1].may_stand = false;
            let history = sim.slots[1].history;
            sim.slots[1]
                .node
                .as_mut()
                .unwrap()
                .set_history(history, false);
        }
        let last = sim.slots[0].history.position;
        while sim.slots[1].history.position < last {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let term = sim.slots[0].node.as_ref().unwrap().votes().term;
        let out = sim.release(0, resume);
        sim.carry_out(0, out).unwrap();
        let mut seen = std::collections::HashSet::new();
        disturb_releases(&mut sim, &mut seen);
        if replica_stands {
            let clock = sim.slots[1].clock(sim.now);
            let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
            sim.carry_out(1, out).unwrap();
            sim.slots[1].handing_over = true;
        }
        let released = sim.now;
        let expected = usize::from(replica_stands);
        let limit = if replica_stands { 4_000 } else { 13_000 };
        while sim.holder() != Some(expected) {
            sim.step()
                .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
            disturb_releases(&mut sim, &mut seen);
            sim.now += STEP;
            assert!(
                sim.now - released < limit,
                "seed {seed}: voter {expected} didn't hold the lease in time, resume {resume}"
            );
        }
        if !replica_stands {
            assert_eq!(
                sim.slots[0].node.as_ref().unwrap().votes().term,
                term,
                "seed {seed}"
            );
        }
        // Late copies arrive after this, and still mislead nobody.
        let until = sim.now + 4_000;
        while sim.now < until {
            sim.step()
                .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
            disturb_releases(&mut sim, &mut seen);
            sim.now += STEP;
        }
        assert_eq!(sim.holder(), Some(expected), "seed {seed}");
    }
}

/// `REPLICA PROMOTE FORCE` on a replica that the primary's lease rests on, while the witness no longer hears from the
/// primary. Returns what the checker found, and whether the replica won.
fn forced_promotion(seed: u64, mistake: Option<Mistake>) -> Result<bool, String> {
    let mut sim = Sim::new(seed, THREE);
    while sim.now < 3_000 {
        sim.step()?;
        sim.now += STEP;
    }
    assert_eq!(sim.holder(), Some(0), "seed {seed}");
    sim.slots[1].node.as_mut().unwrap().mistake = mistake;
    // The witness stops waiting for the primary's lease.
    sim.blocked = vec![(0, 2), (2, 0)];
    while sim.now < 10_000 {
        sim.step()?;
        sim.now += STEP;
    }
    // From now on the old primary still reaches the replica, but hears nothing back: what the replica confirmed keeps
    // its lease for a while, and a vote of the replica for itself must wait for that.
    sim.blocked.push((1, 0));
    let clock = sim.slots[1].clock(sim.now);
    let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, true);
    sim.carry_out(1, out)?;
    let elections = sim.elections_won;
    while sim.now < 20_000 {
        sim.step()?;
        sim.now += STEP;
    }
    Ok(sim.elections_won > elections)
}

/// The replica doesn't vote for itself while the primary's lease may rest on it, so it can't win with the witness
/// while the primary still confirms writes. Standing at once, it can, and the checker sees two leases.
#[test]
fn a_forced_promotion_waits_for_the_lease_that_rests_on_the_replica() {
    for seed in 0..20 {
        assert_eq!(forced_promotion(seed, None), Ok(false), "seed {seed}");
    }
    let found =
        (0..20).find_map(|seed| forced_promotion(seed, Some(Mistake::StandDespiteLease)).err());
    let error = found.expect("the simulation didn't find a replica that stood despite a lease");
    assert!(error.contains("hold a lease"), "{error}");
}

/// Once the primary is gone, a replica asked to stand does so, though only after the lease that rested on it.
#[test]
fn a_forced_promotion_wins_once_the_lease_is_over() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        sim.slots[0].node = None;
        sim.slots[0].down_until = u64::MAX;
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, true);
        sim.carry_out(1, out).unwrap();
        let asked = sim.now;
        while sim.holder().is_none() {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now - asked < 7_000,
                "seed {seed}: the replica didn't stand"
            );
        }
        assert_eq!(sim.holder(), Some(1), "seed {seed}");
    }
}

/// A planned promotion, as RFC 0026 makes it: the primary confirms no more writes, and the replica receives the
/// last changes. Returns how far the primary got, and how far the voter got that won next.
fn hand_over(seed: u64, release_once_the_replica_has_all: bool) -> (Position, Position) {
    let mut sim = Sim::new(seed, THREE);
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    sim.slots[0].handing_over = true;
    let last = sim.slots[0].history.position;
    if release_once_the_replica_has_all {
        while sim.slots[1].history.position < last {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(sim.now < 5_000, "seed {seed}: the replica didn't catch up");
        }
    }
    let out = sim.release(0, false);
    sim.carry_out(0, out).unwrap();
    if release_once_the_replica_has_all {
        // The replica asks once it stored the last change.
        let clock = sim.slots[1].clock(sim.now);
        let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
        sim.carry_out(1, out).unwrap();
    }
    // The winner writes nothing, so that it shows what it had.
    sim.slots[1].handing_over = true;
    let released = sim.now;
    let winner = loop {
        if let Some(winner) = sim.holder() {
            break winner;
        }
        sim.step().unwrap();
        sim.now += STEP;
        assert!(sim.now - released < 2_000, "seed {seed}: nobody won");
    };
    (last, sim.slots[winner].history.position)
}

/// The primary gives up its lease only once the replica has its last change, so the replica that wins lacks nothing.
/// Given up earlier, the replica can win without the last changes, which the primary confirmed.
#[test]
fn a_handover_releases_the_lease_only_once_the_replica_has_the_last_change() {
    for seed in 0..20 {
        let (last, winner) = hand_over(seed, true);
        assert_eq!(winner, last, "seed {seed}");
    }
    let short = (0..20).any(|seed| {
        let (last, winner) = hand_over(seed, false);
        winner < last
    });
    assert!(
        short,
        "the simulation didn't find a replica that won without the last changes"
    );
}

/// A planned promotion where the replica dies once the primary gave up its lease: the primary goes on by itself, once
/// the replica could have been elected, and nobody acts.
#[test]
fn a_primary_goes_on_when_nobody_takes_over_after_its_release() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let out = sim.release(0, true);
        sim.carry_out(0, out).unwrap();
        sim.slots[1].node = None;
        sim.slots[1].down_until = u64::MAX;
        let released = sim.now;
        let term = sim.slots[0].node.as_ref().unwrap().votes().term;
        // Not while the replica could still have been elected.
        while sim.now - released < 9_000 {
            assert_eq!(sim.holder(), None, "seed {seed}");
            sim.step().unwrap();
            sim.now += STEP;
        }
        while sim.holder().is_none() {
            sim.step().unwrap();
            sim.now += STEP;
            assert!(
                sim.now - released < 13_000,
                "seed {seed}: the primary didn't go on"
            );
        }
        assert_eq!(sim.holder(), Some(0), "seed {seed}");
        // In the same term: it went on, and wasn't elected again.
        assert_eq!(
            sim.slots[0].node.as_ref().unwrap().votes().term,
            term,
            "seed {seed}"
        );
    }
}

/// The primary gives up its lease, nobody takes over, and it goes on with newer rounds, which the witness answers. Its
/// `RELEASE` reaches the witness only then, twice. The witness ignores it, so the replica that is asked to stand can't
/// win while the primary's lease rests on the witness. Returns what the checker found, and whether the replica won.
fn late_release(seed: u64, mistake: Option<Mistake>) -> Result<bool, String> {
    let mut sim = Sim::new(seed, THREE);
    while sim.now < 3_000 {
        sim.step()?;
        sim.now += STEP;
    }
    sim.slots[2].node.as_mut().unwrap().mistake = mistake;
    // The replica stands only when asked.
    sim.slots[1].may_stand = false;
    let history = sim.slots[1].history;
    sim.slots[1]
        .node
        .as_mut()
        .unwrap()
        .set_history(history, false);
    let out = sim.release(0, true);
    let (late, out): (Vec<_>, Vec<_>) = out.into_iter().partition(|output| {
        matches!(
            output,
            Output::Send {
                to: 2,
                message: VoterMessage::Release { .. },
                ..
            }
        )
    });
    sim.carry_out(0, out)?;
    let released = sim.now;
    while sim.now - released < 500 {
        sim.step()?;
        sim.now += STEP;
    }
    // From now on, the primary's lease rests on the witness alone.
    sim.blocked = vec![(0, 1), (1, 0)];
    while sim.holder() != Some(0) {
        sim.step()?;
        sim.now += STEP;
        if sim.now - released > 15_000 {
            return Err("the primary didn't go on".to_owned());
        }
    }
    for output in late.iter().chain(&late) {
        if let Output::Send {
            to,
            envelope,
            message,
        } = output
        {
            sim.sent += 1;
            let delivery = Delivery {
                from: 0,
                to: *to,
                envelope: *envelope,
                message: message.clone(),
            };
            sim.queue.insert((sim.now + 1, sim.sent), delivery);
        }
    }
    let clock = sim.slots[1].clock(sim.now);
    let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, true);
    sim.carry_out(1, out)?;
    let elections = sim.elections_won;
    let end = sim.now + 10_000;
    while sim.now < end {
        sim.step()?;
        sim.now += STEP;
    }
    Ok(sim.elections_won > elections)
}

#[test]
fn a_release_that_arrives_after_the_primary_went_on_is_ignored() {
    for seed in 0..20 {
        assert_eq!(late_release(seed, None), Ok(false), "seed {seed}");
    }
    let found =
        (0..20).find_map(|seed| late_release(seed, Some(Mistake::ReleaseWithoutRound)).err());
    let error = found.expect("the simulation didn't find a late RELEASE that was followed");
    assert!(error.contains("hold a lease"), "{error}");
}

/// The primary hands over and stops at once. The replica wins the next term with the witness, confirms writes, and
/// stops for good. The old primary comes back: the witness, which has no history, would vote for it, but the term after
/// its history is taken, so it doesn't stand. In a later term, it would win without the replica's writes. Returns
/// what the checker found, and who holds a lease at the end.
fn back_after_handover(seed: u64, mistake: Option<Mistake>) -> Result<Option<usize>, String> {
    let mut sim = Sim::new(seed, THREE);
    while sim.now < 3_000 {
        sim.step()?;
        sim.now += STEP;
    }
    let out = sim.release(0, false);
    sim.carry_out(0, out)?;
    sim.slots[0].node = None;
    sim.slots[0].down_until = u64::MAX;
    let clock = sim.slots[1].clock(sim.now);
    let out = sim.slots[1].node.as_mut().unwrap().stand_now(clock, false);
    sim.carry_out(1, out)?;
    let start = sim.now;
    while sim.holder() != Some(1) || sim.now - start < 5_000 {
        sim.step()?;
        sim.now += STEP;
        if sim.now - start > 15_000 {
            return Err("the replica didn't take over".to_owned());
        }
    }
    sim.slots[1].node = None;
    sim.slots[1].down_until = u64::MAX;
    sim.slots[0].down_until = sim.now;
    sim.start(0, mistake);
    let back = sim.now;
    while sim.now - back < 20_000 {
        sim.step()?;
        sim.now += STEP;
    }
    Ok(sim.holder())
}

#[test]
fn a_server_that_handed_over_doesnt_win_a_term_after_the_next() {
    for seed in 0..20 {
        assert_eq!(back_after_handover(seed, None), Ok(None), "seed {seed}");
    }
    let found =
        (0..20).find_map(|seed| back_after_handover(seed, Some(Mistake::StandAfterNextTerm)).err());
    let error = found.expect("the simulation didn't find a server that stood after the next term");
    assert!(error.contains("without the writes confirmed"), "{error}");
}

/// After a restart, a server that handed over doesn't know whether it gave up its lease, and stands for the term
/// right after its history's when nobody else does.
#[test]
fn a_server_that_handed_over_and_restarted_takes_the_next_term() {
    for seed in 0..20 {
        let mut sim = Sim::new(seed, THREE);
        while sim.now < 3_000 {
            sim.step().unwrap();
            sim.now += STEP;
        }
        let out = sim.release(0, true);
        sim.carry_out(0, out).unwrap();
        // The replica is gone, and the old primary restarts before it would go on.
        sim.slots[1].node = None;
        sim.slots[1].down_until = u64::MAX;
        sim.slots[0].node = None;
        sim.slots[0].down_until = sim.now + 1_000;
        let term = sim.slots[0].history.term;
        let start = sim.now;
        while sim.holder() != Some(0) {
            if sim.now >= sim.slots[0].down_until && sim.slots[0].node.is_none() {
                sim.start(0, None);
            }
            sim.step().unwrap();
            sim.now += STEP;
            assert!(sim.now - start < 15_000, "seed {seed}: nobody took over");
        }
        assert_eq!(sim.slots[0].history.term, term + 1, "seed {seed}");
    }
}

#[test]
fn voters_of_another_setup_are_refused() {
    let mut sim = Sim::new(1, THREE);
    let node = sim.slots[1].node.as_mut().unwrap();
    let envelope = Envelope {
        stream: StreamId::from_bytes([8; 16]),
        voters: VotersChecksum([0; 32]),
        term: 99,
        sender: ServerId::from_bytes([9; 16]),
    };
    let out = node.receive(0, &envelope, VoterMessage::Release { round: 0 }, 0);
    assert!(matches!(
        out.as_slice(),
        [Output::Send {
            message: VoterMessage::Refused {
                refusal: Refusal::OtherStream,
                ..
            },
            ..
        }]
    ));
    assert_eq!(node.votes().term, 1);
    let refused = VoterMessage::Refused {
        refusal: Refusal::OtherStream,
        text: String::new(),
    };
    assert!(node.receive(0, &envelope, refused, 0).is_empty());
    // Nor does it listen to itself, or to a voter that isn't in the list.
    let own = Envelope {
        stream: StreamId::from_bytes([7; 16]),
        ..envelope
    };
    assert!(
        node.receive(1, &own, VoterMessage::Release { round: 0 }, 0)
            .is_empty()
    );
    assert!(
        node.receive(3, &own, VoterMessage::Release { round: 0 }, 0)
            .is_empty()
    );
}

#[test]
fn a_primary_that_restarts_with_a_newer_term_stored_steps_down() {
    let setup = Sim::new(0, THREE).slots[0].setup.clone();
    let mut votes = Votes::new(setup.stream, setup.checksum, 5);
    votes.voted_for = Some(ServerId::from_bytes([2; 16]));
    let history = History {
        term: 4,
        position: Position::new(10),
    };
    let mut node = Node::new(setup.clone(), votes, true, history, 1, 0);
    assert!(!node.is_primary());
    assert_eq!(node.tick(0).first(), Some(&Output::StepDown { term: 5 }));
    // One whose history is newer than its votes stores the term first.
    let node = Node::new(setup, votes, true, History { term: 6, ..history }, 1, 0);
    assert!(node.is_primary());
    assert_eq!(node.votes().term, 6);
    assert_eq!(node.votes().voted_for, None);
}

/// Runs until the checker fails, and returns how.
fn find(mistake: Mistake) -> String {
    let chaos = Chaos {
        mistake: Some(mistake),
        drift: 200,
        ..THREE
    };
    for seed in 0..400 {
        if let Err(error) = run(seed, chaos) {
            return error;
        }
    }
    panic!("the simulation didn't find {mistake:?}");
}

#[test]
fn the_simulation_finds_a_lease_counted_from_the_answer() {
    let error = find(Mistake::LeaseFromAnswer);
    assert!(error.contains("hold a lease"), "{error}");
}

#[test]
fn the_simulation_finds_a_vote_without_the_extra_wait() {
    let error = find(Mistake::NoExtraWait);
    assert!(error.contains("hold a lease"), "{error}");
}

#[test]
fn a_vote_is_stored_before_it_leaves_and_holds_after_a_restart() {
    let sim = Sim::new(0, THREE);
    let setup = sim.slots[2].setup.clone();
    let votes = Votes::new(setup.stream, setup.checksum, 1);
    let history = History::default();
    let mut witness = Node::new(setup.clone(), votes, false, history, 1, 0);
    let envelope = |sender: u8| Envelope {
        stream: setup.stream,
        voters: setup.checksum,
        term: 1,
        sender: ServerId::from_bytes([sender; 16]),
    };
    let ask = |term| {
        VoterMessage::Ask(Ask {
            pre: false,
            term,
            term_id: TermId::from_bytes([4; 16]),
            history: History {
                term: 1,
                position: Position::new(3),
            },
            age: Age::Forced,
        })
    };
    // Right after its start, it waits for any lease to be over.
    let out = witness.receive(1, &envelope(2), ask(2), 10);
    assert!(out.iter().any(|output| matches!(
        output,
        Output::Decided {
            reason: Reason::LeaseHeld,
            ..
        }
    )));
    assert_eq!(witness.votes().term, 1, "a no stores nothing");
    let out = witness.receive(1, &envelope(2), ask(2), 5_000);
    let stored = out
        .iter()
        .position(|output| matches!(output, Output::Store(_)));
    let sent = out
        .iter()
        .position(|output| matches!(output, Output::Send { .. }));
    assert!(stored.unwrap() < sent.unwrap(), "{out:?}");
    let Some(Output::Store(votes)) = stored.map(|index| out[index].clone()) else {
        unreachable!()
    };
    // After a restart, it still voted in term 2, and answers the same candidate again.
    let mut witness = Node::new(setup.clone(), votes, false, history, 2, 100_000);
    let out = witness.receive(0, &envelope(1), ask(2), 200_000);
    assert!(out.iter().any(|output| matches!(
        output,
        Output::Decided {
            reason: Reason::VotedElsewhere,
            ..
        }
    )));
    let out = witness.receive(1, &envelope(2), ask(2), 200_000);
    assert!(out.iter().any(|output| matches!(
        output,
        Output::Decided {
            reason: Reason::Yes,
            ..
        }
    )));
    assert!(!out.iter().any(|output| matches!(output, Output::Store(_))));
}

#[test]
fn a_new_witness_learns_the_stream_from_the_first_voter_with_the_same_list() {
    let sim = Sim::new(3, THREE);
    let mut setup = sim.slots[2].setup.clone();
    assert!(setup.witness);
    let stream = setup.stream;
    setup.stream = StreamId::NONE;
    let votes = Votes::new(StreamId::NONE, setup.checksum, 0);
    let mut node = Node::new(setup.clone(), votes, false, History::default(), 1, 0);
    let envelope = Envelope {
        stream,
        voters: setup.checksum,
        term: 1,
        sender: ServerId::from_bytes([9; 16]),
    };
    // Another list teaches it nothing.
    let other = Envelope {
        voters: VotersChecksum([1; 32]),
        ..envelope
    };
    node.receive(0, &other, VoterMessage::Release { round: 0 }, 0);
    assert!(node.stream().is_none());
    let out = node.receive(0, &envelope, VoterMessage::Release { round: 0 }, 0);
    assert_eq!(node.stream(), stream);
    assert!(matches!(out.first(), Some(Output::Store(votes)) if votes.stream == stream));
    // Then it holds on to it.
    let another = Envelope {
        stream: StreamId::from_bytes([8; 16]),
        ..envelope
    };
    node.receive(0, &another, VoterMessage::Release { round: 0 }, 0);
    assert_eq!(node.stream(), stream);
}

/// Runs three voters until the primary, voter 0, holds a lease. Then one replica loses the primary, and keeps asking
/// for votes at its own rhythm, which the third voter refuses while it owes the primary its lease. `offset` ms later,
/// nothing from the primary reaches the third voter either. With three servers with data, voter 2 is the replica that
/// lost the primary, and gets every change by replication again just then, though its voter link stays cut: voter 1
/// then stands with a shorter history, as `scripts/partition.py` found. With a witness, voter 1 is that replica, and
/// voter 2 the witness. Returns how long the replica took to take over, by how much the term rose, and how often a
/// voter crashed meanwhile.
fn lease_held_by_the_last_voter(seed: u64, offset: Millis, witness: bool) -> (Millis, u64, u64) {
    let mut sim = Sim::new(
        seed,
        Chaos {
            witness,
            drift: 0,
            ..THREE
        },
    );
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    assert_eq!(sim.holder(), Some(0), "seed {seed}");
    let term = sim.slots[0].node.as_ref().unwrap().votes().term;
    let (lonely, other) = if witness { (1, 2) } else { (2, 1) };
    sim.blocked = vec![(0, lonely), (lonely, 0)];
    let cut = sim.now + offset;
    while sim.now < cut {
        sim.step().unwrap();
        sim.now += STEP;
    }
    sim.blocked.push((0, other));
    if !witness {
        let primary = sim.slots[0].history;
        let replica = &mut sim.slots[lonely];
        replica.history = primary;
        if let Some(node) = replica.node.as_mut() {
            node.set_history(primary, replica.may_stand);
        }
    }
    let mut crashes = 0;
    loop {
        for voter in 0..3 {
            if sim.slots[voter].node.is_none() && sim.now >= sim.slots[voter].down_until {
                sim.start(voter, None);
                crashes += 1;
            }
        }
        sim.step().unwrap();
        sim.now += STEP;
        if let Some(holder @ (1 | 2)) = sim.holder() {
            let won = sim.slots[holder].node.as_ref().unwrap().votes().term;
            return (sim.now - cut, won - term, crashes);
        }
        assert!(
            sim.now - cut < 60_000,
            "seed {seed}, offset {offset}: nobody took over"
        );
    }
}

/// Lists the takeovers that took 6 s or more, at offsets 6 to 8.5 s, against the rhythm of the replica's asks.
fn slow_after_a_lease_held(witness: bool) -> Vec<(Millis, Millis, u64)> {
    let mut slow = Vec::new();
    for offset in (6_000..8_500).step_by(10) {
        let (took, rose, crashes) = lease_held_by_the_last_voter(offset, offset, witness);
        if crashes == 0 && took >= 6_000 {
            slow.push((offset, took, rose));
        }
    }
    slow
}

/// A replica that a voter refused because it still owed the old primary its lease asks it again soon after, since the
/// lease may end a few milliseconds later. Without that, it asked again only 2 seconds later, after the other
/// replica, which has less, stood and was refused.
#[test]
fn a_voter_that_refused_for_a_lease_is_asked_again_soon() {
    let slow = slow_after_a_lease_held(false);
    assert!(
        slow.is_empty(),
        "slow takeovers (offset, ms, term increase): {slow:?}"
    );
}

/// The same with a witness, which never stands itself: a replica that lost only the primary asks at its own rhythm,
/// so its ask can reach the witness just before the witness's wait for the lease ends.
#[test]
fn a_witness_that_refused_for_a_lease_is_asked_again_soon() {
    let slow = slow_after_a_lease_held(true);
    assert!(
        slow.is_empty(),
        "slow takeovers (offset, ms, term increase): {slow:?}"
    );
}

/// A voter reports an answer to a candidate only when it differs from the last one that it gave that candidate, since
/// one that it refused for a lease asks again ten times a second, and the server logs each report.
#[test]
fn a_voter_reports_only_an_answer_that_changed() {
    let sim = Sim::new(3, THREE);
    let setup = sim.slots[2].setup.clone();
    let votes = Votes::new(setup.stream, setup.checksum, 1);
    let mut witness = Node::new(setup.clone(), votes, false, History::default(), 1, 0);
    let envelope = Envelope {
        stream: setup.stream,
        voters: setup.checksum,
        term: 1,
        sender: ServerId::from_bytes([2; 16]),
    };
    let ask = |pre, term| {
        VoterMessage::Ask(Ask {
            pre,
            term,
            term_id: TermId::from_bytes([4; 16]),
            history: History {
                term: 1,
                position: Position::new(3),
            },
            age: Age::Forced,
        })
    };
    let mut reported = |message, now| {
        let out = witness.receive(1, &envelope, message, now);
        assert!(
            out.iter()
                .any(|output| matches!(output, Output::Send { to: 1, .. }))
        );
        out.iter()
            .filter_map(|output| match output {
                Output::Decided {
                    pre, term, reason, ..
                } => Some((*term, *pre, *reason)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(reported(ask(true, 2), 10), [(2, true, Reason::LeaseHeld)]);
    for now in (110..4_000).step_by(100) {
        assert_eq!(reported(ask(true, 2), now), [], "at {now}");
    }
    assert_eq!(reported(ask(true, 2), 5_000), [(2, true, Reason::Yes)]);
    assert_eq!(reported(ask(true, 2), 5_100), []);
    assert_eq!(reported(ask(false, 2), 5_200), [(2, false, Reason::Yes)]);
    assert_eq!(reported(ask(false, 2), 5_300), []);
    assert_eq!(reported(ask(true, 3), 5_400), [(3, true, Reason::Yes)]);
}

/// Runs three voters with data until the primary, voter 0, holds a lease, then lets nothing from it arrive. Returns
/// how long the replicas took to elect one of them, by how much the term rose, and how often a voter crashed meanwhile.
fn nothing_from_the_primary(seed: u64) -> (Millis, u64, u64) {
    let mut sim = Sim::new(
        seed,
        Chaos {
            witness: false,
            drift: 0,
            ..THREE
        },
    );
    while sim.now < 3_000 {
        sim.step().unwrap();
        sim.now += STEP;
    }
    assert_eq!(sim.holder(), Some(0), "seed {seed}");
    let term = sim.slots[0].node.as_ref().unwrap().votes().term;
    sim.blocked = vec![(0, 1), (0, 2)];
    let cut = sim.now;
    let mut crashes = 0;
    loop {
        for voter in 0..3 {
            if sim.slots[voter].node.is_none() && sim.now >= sim.slots[voter].down_until {
                sim.start(voter, None);
                crashes += 1;
            }
        }
        sim.step().unwrap();
        sim.now += STEP;
        if let Some(holder @ (1 | 2)) = sim.holder() {
            let won = sim.slots[holder].node.as_ref().unwrap().votes().term;
            return (sim.now - cut, won - term, crashes);
        }
        assert!(sim.now - cut < 60_000, "seed {seed}: nobody took over");
    }
}

/// Replicas with the same history don't stand at the same moment: the one at the earlier place goes first, and the
/// other a whole random wait later. Otherwise both could vote for themselves in one term, and nobody would win it.
#[test]
fn replicas_with_the_same_history_stand_one_after_the_other() {
    let mut slow = Vec::new();
    for seed in 0..1_000 {
        let (took, rose, crashes) = nothing_from_the_primary(seed);
        if crashes == 0 && (rose > 1 || took >= 6_000) {
            slow.push((seed, took, rose));
        }
    }
    assert!(
        slow.is_empty(),
        "split or slow takeovers (seed, ms, term increase): {slow:?}"
    );
}

/// A voter that heard from the primary after a candidate last did refuses it if the candidate may lack more of the
/// primary's changes than its limit: its lag at its last contact, and the time that the primary went on after. A voter
/// that heard from no primary since it started can't tell, and says yes, and so does every voter to `FORCE`.
#[test]
fn a_voter_refuses_a_candidate_whose_data_is_too_old() {
    let sim = Sim::new(3, THREE);
    let setup = sim.slots[2].setup.clone();
    let votes = Votes::new(setup.stream, setup.checksum, 1);
    let envelope = |sender: u8, term| Envelope {
        stream: setup.stream,
        voters: setup.checksum,
        term,
        sender: ServerId::from_bytes([sender; 16]),
    };
    let ask = |term, age| {
        VoterMessage::Ask(Ask {
            pre: true,
            term,
            term_id: TermId::from_bytes([4; 16]),
            history: History {
                term: 1,
                position: Position::new(3),
            },
            age,
        })
    };
    let age = |lag_ms, since_contact_ms| {
        Age::Known(DataAge {
            lag_ms,
            since_contact_ms,
            limit_ms: 10_000,
        })
    };
    let answer = |out: Vec<Output>| {
        out.iter()
            .find_map(|output| match output {
                Output::Send {
                    to: 1,
                    message: VoterMessage::Voted { reason, .. },
                    ..
                } => Some(*reason),
                _ => None,
            })
            .unwrap()
    };
    let beat = VoterMessage::Beat(Beat {
        primary: true,
        history: History {
            term: 1,
            position: Position::new(9),
        },
        round: 1,
        may_stand: false,
    });

    // Just started: it can't tell, whatever the candidate sends.
    let mut witness = Node::new(setup.clone(), votes, false, History::default(), 1, 0);
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, age(0, 60_000)), 6_000)),
        Reason::Yes
    );

    // The primary's last round arrived at 1 000, and its lease is over at 6 000 by this voter's clock.
    let mut witness = Node::new(setup.clone(), votes, false, History::default(), 1, 0);
    witness.receive(0, &envelope(1, 1), beat, 1_000);
    let at = 6_500;
    // The candidate last heard from the primary 9.5 s before the voter did: it lacks those changes, and its lag of
    // 0.6 s.
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, age(600, 15_000)), at)),
        Reason::OldData
    );
    // 9 s and its lag of 1 s are within the limit, just.
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, age(1_000, 14_500)), at)),
        Reason::Yes
    );
    // Heard from the primary after the voter did: only its lag counts.
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, age(9_000, 1_000)), at)),
        Reason::Yes
    );
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, age(11_000, 1_000)), at)),
        Reason::OldData
    );
    // FORCE, and a server that hands over, which has all that it confirmed as the primary.
    for age in [Age::Forced, Age::NotReplica] {
        assert_eq!(
            answer(witness.receive(1, &envelope(2, 1), ask(2, age), at)),
            Reason::Yes
        );
    }
    // A replica that doesn't know its age doesn't pass as either.
    assert_eq!(
        answer(witness.receive(1, &envelope(2, 1), ask(2, Age::Unknown), at)),
        Reason::OldData
    );
}

/// A candidate sends the age of its data, but none for `REPLICA PROMOTE FORCE`, and judges its own as the others do:
/// it may know, by its own voter link, that the primary went on after its last contact, though a voter that just
/// restarted can't tell. It then doesn't vote for itself, and says so in its refusals.
#[test]
fn a_candidate_sends_and_judges_the_age_of_its_data() {
    let sim = Sim::new(3, THREE);
    let setup = sim.slots[1].setup.clone();
    let history = sim.slots[1].history;
    let beat = VoterMessage::Beat(Beat {
        primary: true,
        history,
        round: 1,
        may_stand: false,
    });
    let from_primary = Envelope {
        stream: setup.stream,
        voters: setup.checksum,
        term: 1,
        sender: ServerId::from_bytes([1; 16]),
    };
    let known = |since_contact_ms| {
        Age::Known(DataAge {
            lag_ms: 20,
            since_contact_ms,
            limit_ms: 10_000,
        })
    };
    // The primary's last round arrives at 4 000, the server says the age at 5 000, and the replica stands at 9 500,
    // once the lease is over.
    let stand = |age: Age, heard: bool, force: bool| {
        let votes = Votes::new(setup.stream, setup.checksum, 1);
        let mut node = Node::new(setup.clone(), votes, false, history, 1, 0);
        node.set_history(history, true);
        if heard {
            node.receive(0, &from_primary, beat.clone(), 4_000);
        }
        node.set_age(age, 5_000);
        let out = node.stand_now(9_500, force);
        let asked: Vec<_> = out
            .iter()
            .filter_map(|output| match output {
                Output::Send {
                    message: VoterMessage::Ask(ask),
                    ..
                } => Some(ask.age),
                _ => None,
            })
            .collect();
        (asked, node.refusals().collect::<Vec<_>>())
    };
    let old = Some((1, Reason::OldData));
    // 4.8 s since its last contact, 5.5 s since its voter heard the primary: only its lag counts.
    assert_eq!(
        stand(known(300), true, false),
        (vec![known(4_800); 2], vec![])
    );
    // 24.5 s since its last contact: the primary went on for 19 s after it.
    let (asked, refused) = stand(known(20_000), true, false);
    assert_eq!(
        (asked, refused.first().copied()),
        (vec![known(24_500); 2], old)
    );
    // The same, without a voter link to the primary since the start: it can't tell.
    assert_eq!(stand(known(20_000), false, false).1, []);
    assert_eq!(stand(Age::Unknown, true, false).1.first().copied(), old);
    assert_eq!(
        stand(Age::NotReplica, true, false),
        (vec![Age::NotReplica; 2], vec![])
    );
    assert_eq!(
        stand(known(20_000), true, true),
        (vec![Age::Forced; 2], vec![])
    );
}
