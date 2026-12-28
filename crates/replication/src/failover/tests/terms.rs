//! Terms that rise while nobody takes over: elections whose winner can't store its term, a long time without a
//! majority, and voters with a term far ahead. A term that the voters elected can always be begun, which the simulation
//! checks as the server does, a message with a term that no election reaches is ignored, there is no term after the
//! last, a voter that was away catches up by itself, and one far ahead makes the primary step down once at most.

use super::*;
use crate::{MAX_TERM, MAX_TERM_JUMP, MAX_TERM_STEP, failover::REACH};

/// Runs the simulation for `ms`, and starts again voters that crashed once their time down is over.
fn run_for(sim: &mut Sim, ms: Millis) {
    let end = sim.now + ms;
    while sim.now < end {
        for voter in 0..sim.slots.len() {
            if sim.slots[voter].node.is_none() && sim.now >= sim.slots[voter].down_until {
                sim.start(voter, None);
            }
        }
        sim.step().unwrap();
        sim.now += STEP;
    }
}

fn down(sim: &mut Sim, voter: usize) {
    sim.slots[voter].node = None;
    sim.slots[voter].down_until = Millis::MAX;
}

/// The term that a voter stored last.
fn term_of(sim: &Sim, voter: usize) -> u64 {
    sim.slots[voter].stored.term
}

/// The replica wins again and again, and can't store its term each time, so the term of the voters rises far beyond
/// its history. Once it can, it begins the term that the voters elect it in, which the simulation checks as its server
/// does.
#[test]
fn a_term_far_beyond_the_history_can_be_begun() {
    let mut sim = Sim::new(3, THREE);
    run_for(&mut sim, 3_000);
    sim.slots[1].takeover_fails = true;
    down(&mut sim, 0);
    let mut waited = 0;
    while term_of(&sim, 1) <= sim.slots[1].history.term + MAX_TERM_JUMP {
        assert!(waited < 60 * 60_000, "the term is {}", term_of(&sim, 1));
        run_for(&mut sim, 10_000);
        waited += 10_000;
    }
    sim.slots[1].takeover_fails = false;
    run_for(&mut sim, 30_000);
    assert_eq!(sim.holder(), Some(1));
    assert!(sim.slots[1].history.term > 1 + MAX_TERM_JUMP);
}

/// A replica that reaches no majority asks only whether the others would vote, which stores nothing, so the term
/// stays as it is however long that lasts.
#[test]
fn a_long_time_without_a_majority_raises_no_term() {
    let mut sim = Sim::new(4, THREE);
    run_for(&mut sim, 3_000);
    let term = term_of(&sim, 1);
    down(&mut sim, 0);
    down(&mut sim, 2);
    run_for(&mut sim, 60 * 60_000);
    assert_eq!(term_of(&sim, 1), term);
}

/// Sends `voter` a `BEAT` and an `ASK` with the term `far` from voter 0, whose data is in term `data`, as a voter in
/// the list could send them, and returns what it stored. Voter 1 is a replica with data in term 1, and voter 2 a
/// witness.
fn hear_term(voter: usize, far: u64, data: u64) -> Votes {
    let mut sim = Sim::new(1, THREE);
    let slot = &mut sim.slots[voter];
    let setup = slot.setup.clone();
    let node = slot.node.as_mut().unwrap();
    let envelope = Envelope {
        stream: setup.stream,
        voters: setup.checksum,
        term: far,
        sender: ServerId::from_bytes([1; 16]),
    };
    let history = History {
        term: data,
        position: Position::new(1),
    };
    let beat = Beat {
        primary: true,
        history,
        round: 1,
        may_stand: false,
    };
    node.receive(0, &envelope, VoterMessage::Beat(beat), 0);
    let ask = Ask {
        pre: false,
        term: far,
        term_id: TermId::from_bytes([1; 16]),
        history,
        age: Age::Forced,
    };
    node.receive(0, &envelope, VoterMessage::Ask(ask), 60_000);
    *node.votes()
}

/// One message with a term further above the voter's own data than elections raise it, as a damaged or forged message
/// could have, is ignored, whatever data it claims: the voter neither takes the term nor votes in it, so it doesn't run
/// out of terms.
#[test]
fn one_message_cant_push_the_term_far() {
    for voter in [1, 2] {
        for far in [
            u64::MAX,
            MAX_TERM,
            u64::MAX / 2,
            REACH + 2,
            10 * MAX_TERM_STEP,
        ] {
            for data in [1, far.saturating_sub(REACH), MAX_TERM - REACH] {
                let votes = hear_term(voter, far, data);
                assert_eq!(votes.term, 1, "{voter}, {far}, {data}");
                assert_eq!(votes.voted_for, None, "{voter}, {far}, {data}");
            }
        }
    }
}

/// A term that elections could have raised, however far, is taken from the first message, as in Raft: a voter that was
/// away catches up at once.
#[test]
fn a_term_within_reach_is_taken_at_once() {
    for voter in [1, 2] {
        for far in [2 + MAX_TERM_JUMP, 1 + REACH] {
            assert_eq!(hear_term(voter, far, 1).term, far, "{voter}, {far}");
        }
    }
}

/// Sends every voter a `BEAT` from the voter after it with the term `term`, which claims data in the term `data`.
fn lie_to_every_voter(sim: &mut Sim, term: u64, data: u64) {
    for voter in 0..sim.slots.len() {
        let from = (voter + 1) % sim.slots.len();
        let clock = sim.slots[voter].clock(sim.now);
        let setup = sim.slots[voter].setup.clone();
        let Some(node) = sim.slots[voter].node.as_mut() else {
            continue;
        };
        let envelope = Envelope {
            stream: setup.stream,
            voters: setup.checksum,
            term,
            sender: ServerId::from_bytes([9; 16]),
        };
        let beat = Beat {
            primary: false,
            history: History {
                term: data,
                position: Position::new(1),
            },
            round: 1,
            may_stand: false,
        };
        let out = node.receive(from, &envelope, VoterMessage::Beat(beat), clock);
        sim.carry_out(voter, out).unwrap();
    }
}

/// Starts a voter again with what it stores changed by `change`.
fn restart_with(sim: &mut Sim, voter: usize, change: impl FnOnce(&mut Slot)) {
    down(sim, voter);
    change(&mut sim.slots[voter]);
    sim.slots[voter].down_until = sim.now;
}

/// Makes the primary unreachable `rounds` times, for `away` milliseconds each, and checks that a primary holds a lease
/// within 15 s each time, the one that came back or another.
fn a_primary_comes_each_time(sim: &mut Sim, what: &str, rounds: usize, away: Millis) {
    for round in 0..rounds {
        run_for(sim, 15_000);
        let (gone, _) = holder_and_term(sim)
            .unwrap_or_else(|| panic!("{what}, round {round}: nobody is the primary"));
        down(sim, gone);
        run_for(sim, away);
        sim.slots[gone].down_until = sim.now;
        run_for(sim, 15_000);
        assert!(
            holder_and_term(sim).is_some(),
            "{what}, round {round}: nobody took over"
        );
    }
}

/// Nothing that a voter is told keeps the servers with data from electing a primary: false messages to every voter, a
/// server whose `REPLICATION` claims terms far ahead, as a damaged one could, and a witness at the last term. A
/// primary comes each time, which the simulation checks begins its term as the server does.
#[test]
fn false_terms_dont_keep_a_group_from_getting_a_primary() {
    for seed in 0..runs().min(20) {
        let start = |seed| {
            let mut sim = Sim::new(seed, Chaos { drift: 0, ..THREE });
            sim.crashes_after_storing = false;
            run_for(&mut sim, 5_000);
            assert!(holder_and_term(&sim).is_some(), "seed {seed}");
            sim
        };
        // A term at the last one with data just below it, one 2^32 above the data with data 2^31 above it, and the
        // highest term that each voter still takes.
        let mut sim = start(seed);
        let data = (0..2)
            .map(|voter| sim.slots[voter].history.term)
            .max()
            .unwrap();
        lie_to_every_voter(&mut sim, MAX_TERM, MAX_TERM - REACH);
        lie_to_every_voter(&mut sim, data + MAX_TERM_STEP, data + REACH);
        lie_to_every_voter(&mut sim, data + REACH, data);
        // Elections that the winner can't finish raise the term further.
        for voter in 0..2 {
            sim.slots[voter].takeover_fails = true;
        }
        run_for(&mut sim, 20_000);
        for voter in 0..2 {
            sim.slots[voter].takeover_fails = false;
        }
        a_primary_comes_each_time(&mut sim, &format!("seed {seed}, false messages"), 3, 15_000);
        // A server with data whose list of terms claims them far ahead.
        let mut sim = start(seed);
        let damaged = usize::try_from(seed % 2).unwrap();
        restart_with(&mut sim, damaged, |slot| {
            slot.history.term += 10 * MAX_TERM_STEP;
        });
        a_primary_comes_each_time(&mut sim, &format!("seed {seed}, damaged file"), 3, 15_000);
        // A witness pushed to the last term votes for nobody, so the servers with data elect each other: the primary
        // is away briefly, and comes back.
        let mut sim = start(seed);
        restart_with(&mut sim, 2, |slot| slot.stored.term = MAX_TERM);
        a_primary_comes_each_time(&mut sim, &format!("seed {seed}, far witness"), 3, 3_000);
        let witness = sim.slots[2].node.as_ref().unwrap().votes().term;
        assert_eq!(witness, MAX_TERM, "seed {seed}");
        assert!(
            term_of(&sim, 0).max(term_of(&sim, 1)) < MAX_TERM_STEP,
            "seed {seed}"
        );
    }
}

/// The primary that holds a lease at the end, and its term.
fn holder_and_term(sim: &Sim) -> Option<(usize, u64)> {
    sim.holder().map(|holder| (holder, term_of(sim, holder)))
}

/// Starts a voter other than the primary again with `by` added to the term that it stored, as a voter that took a term
/// far ahead, from a forged message or as an older build that took any term: the one `after` the primary in the list.
/// Returns how the primary and its term changed in the minute after.
fn comes_back_ahead(seed: u64, after: usize, by: u64) -> Vec<Option<(usize, u64)>> {
    let mut sim = Sim::new(seed, Chaos { drift: 0, ..THREE });
    // Only the voter that comes back changes anything.
    sim.crashes_after_storing = false;
    run_for(&mut sim, 5_000);
    let before = holder_and_term(&sim);
    let (holder, _) = before.unwrap_or_else(|| panic!("seed {seed}: nobody is the primary"));
    let voter = (holder + after) % sim.slots.len();
    down(&mut sim, voter);
    run_for(&mut sim, 100);
    sim.slots[voter].stored.term += by;
    sim.slots[voter].down_until = sim.now;
    let mut changes = vec![before];
    for _ in 0..6_000 {
        run_for(&mut sim, 10);
        let now = holder_and_term(&sim);
        if changes.last() != Some(&now) {
            changes.push(now);
        }
    }
    changes
}

/// A voter that comes back with a term far ahead, but within what elections could raise it, makes the primary step
/// down once: the others take its term at once, one of them is elected in the next, and keeps its role from then on.
#[test]
fn a_voter_far_ahead_makes_the_primary_step_down_once() {
    for seed in 0..runs() {
        for after in [1, 2] {
            let changes = comes_back_ahead(seed, after, 1_000_000_000);
            let primaries: Vec<_> = changes.iter().flatten().collect();
            assert_eq!(
                primaries.len(),
                2,
                "seed {seed}, after {after}: {changes:?}"
            );
            assert!(primaries[1].1 > 1_000_000_000, "seed {seed}: {changes:?}");
            assert!(
                changes.last().unwrap().is_some(),
                "seed {seed}: {changes:?}"
            );
        }
    }
}

/// A voter that comes back with a term further ahead than elections could raise it is ignored: the primary keeps its
/// role and its term all the time.
#[test]
fn a_voter_beyond_reach_doesnt_disturb_the_primary() {
    for seed in 0..runs() {
        for after in [1, 2] {
            let changes = comes_back_ahead(seed, after, 2 * MAX_TERM_STEP);
            assert_eq!(changes.len(), 1, "seed {seed}, after {after}: {changes:?}");
        }
    }
}

/// A voter that stored the last term there is, as one message could make it before, doesn't stand: there is no term
/// after it.
#[test]
fn a_voter_at_the_last_term_doesnt_stand() {
    let setup = Sim::new(0, THREE).slots[1].setup.clone();
    let votes = Votes::new(setup.stream, setup.checksum, u64::MAX);
    let history = History {
        term: 1,
        position: Position::new(1),
    };
    let mut node = Node::new(setup, votes, false, history, 1, 0);
    node.set_history(history, true);
    node.set_age(in_contact(), 0);
    for now in (0..120_000).step_by(10) {
        let out = node.tick(now);
        assert!(
            !out.iter().any(|output| matches!(
                output,
                Output::Send {
                    message: VoterMessage::Ask(_),
                    ..
                }
            )),
            "{out:?}"
        );
        assert_eq!(node.votes().term, u64::MAX);
    }
}

/// While one voter is away, the others raise the term far beyond what it knows, as replicas whose takeovers fail do.
/// It comes back with its old term, and the others need its vote: it catches up, and a replica takes over.
#[test]
fn a_voter_that_was_away_catches_up_with_terms_far_ahead() {
    let five = Chaos {
        voters: 5,
        witness: false,
        drift: 0,
        ..THREE
    };
    let mut sim = Sim::new(6, five);
    run_for(&mut sim, 3_000);
    down(&mut sim, 0);
    down(&mut sim, 4);
    let away = term_of(&sim, 4);
    for voter in 1..4 {
        sim.slots[voter].takeover_fails = true;
    }
    let mut waited = 0;
    while term_of(&sim, 1) <= away + 2 * MAX_TERM_JUMP {
        assert!(waited < 3 * 60 * 60_000, "the term is {}", term_of(&sim, 1));
        run_for(&mut sim, 10_000);
        waited += 10_000;
    }
    for voter in 1..4 {
        sim.slots[voter].takeover_fails = false;
    }
    // Voters 1, 2 and 4 are a majority of five only with the one that was away.
    down(&mut sim, 3);
    sim.slots[4].down_until = sim.now;
    let mut waited = 0;
    while sim.holder().is_none() {
        assert!(
            waited < 120_000,
            "nobody took over: terms {:?}",
            (0..5).map(|voter| term_of(&sim, voter)).collect::<Vec<_>>()
        );
        run_for(&mut sim, 100);
        waited += 100;
    }
    let holder = sim.holder().unwrap();
    assert!(sim.slots[holder].history.term > away + 2 * MAX_TERM_JUMP);
    assert!(term_of(&sim, 4) > away + 2 * MAX_TERM_JUMP);
}
