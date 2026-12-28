//! Terms that rise while nobody takes over: elections whose winner can't store its term, a long time without a
//! majority, and a message with a term far ahead. One message can't push the term far, there is no term after the
//! last, and a voter that was away catches up by itself.

use super::*;
use crate::MAX_TERM_JUMP;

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

/// One message with a term far ahead, from a voter in the list, as a peer allowed to replicate could send it. The
/// voter doesn't take that term, so it doesn't run out of terms, and its next term is still within reach of the
/// others.
#[test]
fn one_message_cant_push_the_term_far() {
    for far in [
        u64::MAX,
        u64::MAX / 2,
        2 + MAX_TERM_JUMP,
        10 * MAX_TERM_JUMP,
    ] {
        let mut sim = Sim::new(1, THREE);
        let slot = &mut sim.slots[2];
        let setup = slot.setup.clone();
        let node = slot.node.as_mut().unwrap();
        let envelope = Envelope {
            stream: setup.stream,
            voters: setup.checksum,
            term: far,
            sender: ServerId::from_bytes([1; 16]),
        };
        let history = History {
            term: far,
            position: Position::new(1),
        };
        let beat = Beat {
            primary: true,
            history,
            round: 1,
            may_stand: false,
        };
        node.receive(0, &envelope, VoterMessage::Beat(beat), 0);
        assert!(
            node.votes().term <= 1 + MAX_TERM_JUMP,
            "{far}: {}",
            node.votes().term
        );
        let ask = Ask {
            pre: false,
            term: far,
            term_id: TermId::from_bytes([1; 16]),
            history,
            age: Age::Forced,
        };
        node.receive(0, &envelope, VoterMessage::Ask(ask), 60_000);
        let votes = *node.votes();
        assert!(votes.term <= 1 + 2 * MAX_TERM_JUMP, "{far}: {}", votes.term);
        assert_ne!(votes.voted_for, Some(envelope.sender), "{far}");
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
    assert!(term_of(&sim, 4) > away + 2 * MAX_TERM_JUMP);
}
