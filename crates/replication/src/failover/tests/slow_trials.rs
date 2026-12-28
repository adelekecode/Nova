//! Replicas whose trials of the disk are slow but pass, as on a disk where each synchronization takes long. A replica
//! may stand from the end of each trial until the next has run for a second, and the next begins twice as long after
//! the end as the trial took: long enough for an election that splits the votes and the next one. The group still gets
//! a primary by itself, later by at most the rest of one trial.

use super::*;

/// The primary goes away, and every other voter's trials take `trial_ms`, each begun at another moment. Returns how
/// long the group was without a primary.
fn without_a_primary(seed: u64, voters: usize, trial_ms: Millis) -> Result<Millis, String> {
    let chaos = Chaos {
        voters,
        witness: false,
        drift: 0,
        ..THREE
    };
    let mut sim = Sim::new(seed, chaos);
    while sim.now < 3_000 {
        step_and_restart(&mut sim)?;
    }
    let primary = sim.holder().ok_or("nobody became the primary")?;
    sim.slots[primary].node = None;
    sim.slots[primary].down_until = Millis::MAX;
    let gone = sim.now;
    for voter in 0..voters {
        let slot = &mut sim.slots[voter];
        slot.trial_ms = trial_ms;
        let begun = sim.random.below(trial_ms);
        slot.trial_from = Some(gone.saturating_sub(begun));
    }
    while sim.holder().is_none() {
        if sim.now - gone > 10 * (trial_ms + 1_000) {
            return Err(format!(
                "seed {seed}: nobody took over in {} ms",
                sim.now - gone
            ));
        }
        step_and_restart(&mut sim)?;
    }
    Ok(sim.now - gone)
}

#[test]
fn replicas_with_slow_trials_still_take_over() {
    for (voters, trial_ms) in [(3, 1_500), (5, 1_500), (3, 10_000), (5, 10_000)] {
        let mut longest = 0;
        for seed in 0..runs() {
            let took =
                without_a_primary(seed, voters, trial_ms).unwrap_or_else(|error| panic!("{error}"));
            longest = longest.max(took);
        }
        // The lease of 4 s and the extra second, then the rest of a trial that is slow, and the random wait and the
        // election, which take far less than the 3 s left.
        let bound = 5_000 + trial_ms + 3_000;
        assert!(
            longest <= bound,
            "{voters} voters, trials of {trial_ms} ms: {longest} ms without a primary"
        );
    }
}
