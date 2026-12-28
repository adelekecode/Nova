//! Files of failover that can't be stored, as on a full disk: a vote, and the file that turns failover off. Each of them
//! guards against two primaries, so a failure must leave everything as it was: the vote counts for nobody, and failover
//! stays on.

use std::{path::Path, time::Duration};

use nova_replication::{
    Role,
    failover::{VOTES_FILE_NAME, Votes},
};
use nova_wal::no_space::{Fault, NoSpace};
use tokio::time::sleep;

use super::{
    Server, Voters, ask, failover_of, start_voters_in, try_write, voters_settings, wait_for_write,
    wait_until,
};
use crate::replication::{FailoverMode, failover::OFF_FILE_NAME};

/// Returns the term that `VOTES` in a directory holds, if there is one.
fn stored_term(directory: &Path) -> Option<u64> {
    let bytes = std::fs::read(directory.join(VOTES_FILE_NAME)).ok()?;
    Some(Votes::decode(&bytes).unwrap().term)
}

/// Returns whether one of the functions that asked for a synchronization is `name`, however the type before it is
/// written in this build.
fn asked_by(callers: &[String], name: &str) -> bool {
    callers
        .iter()
        .any(|caller| caller.ends_with(&format!("::{name}")))
}

/// The witness can't store its vote for the replica once the primary is gone. It stops voting, and never sends the vote,
/// so the replica, which has only its own, isn't elected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vote_that_cant_be_stored_counts_for_nobody() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories,
    } = start_voters_in(FailoverMode::On, true).await;
    wait_until("the primary holds a lease from all voters", || {
        let failover = failover_of(&primary);
        failover.is_primary && !failover.lease_left().is_zero() && failover.reachable == 3
    })
    .await;
    let witness_directory = directories[2].path();
    let term = stored_term(witness_directory);
    let (no_space, _watch) = NoSpace::watch(witness_directory, Fault::Never);
    no_space.fail_every_where(|what, _| what.starts_with(&format!("file {VOTES_FILE_NAME}")));
    primary.stop().await;
    wait_until("the witness stops voting", || {
        failover_of(&witness)
            .failing
            .is_some_and(|failing| failing.contains(VOTES_FILE_NAME))
    })
    .await;
    // The lease of 1 s, the voters' extra second, and a random wait of up to half a second: an election that the vote
    // made possible would be over by now.
    sleep(Duration::from_secs(4)).await;
    let failover = failover_of(&replica);
    assert_eq!(failover.wins, 0, "{failover:?}");
    assert!(!failover.is_primary, "{failover:?}");
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let refused = try_write(replica.address, "cpu", 10).await;
    assert!(refused.starts_with("ERR READ_ONLY "), "{refused}");
    assert_eq!(stored_term(witness_directory), term);
    assert!(
        no_space
            .failures()
            .iter()
            .any(|failure| failure.contains(VOTES_FILE_NAME)),
        "{:?}",
        no_space.failures()
    );
    replica.stop().await;
    witness.stop().await;
}

/// `REPLICA PROMOTE ALONE` can't store that failover is off, at `what`. The client gets an error, the replica isn't
/// promoted, and failover stays on, also after a restart.
async fn failover_that_cant_be_turned_off(what: &'static str) {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = start_voters_in(FailoverMode::On, true).await;
    wait_for_write(primary.address, "cpu", 1).await;
    wait_until("the replica has the write", || {
        replica.timestamps("cpu") == [1]
    })
    .await;
    primary.stop().await;
    witness.stop().await;
    let (no_space, watch) = NoSpace::watch(directories[1].path(), Fault::Never);
    no_space.fail_every_where(move |found, callers| found == what && asked_by(callers, "turn_off"));
    let answers = ask(replica.address, &["REPLICA PROMOTE ALONE", "REPLICA"]).await;
    assert!(
        answers[0].starts_with("ERR PROMOTE_FAILED "),
        "{what}: {answers:?}"
    );
    assert!(answers[1].contains(" failover=on "), "{what}: {answers:?}");
    assert_eq!(
        replica.hub.as_ref().unwrap().role(),
        Role::Replica,
        "{what}"
    );
    assert!(
        no_space
            .failures()
            .iter()
            .any(|failure| failure.starts_with(what)),
        "{what}: {:?}",
        no_space.failures()
    );
    no_space.stop();
    drop(watch);
    let off = directories[1].path().join(OFF_FILE_NAME);
    assert!(!off.exists(), "{what}: {} is left", off.display());
    replica.stop().await;
    let settings = voters_settings(FailoverMode::On, true, &addresses, 1);
    let again = Server::start(directories[1].path(), &settings).await;
    let shown = ask(again.address, &["REPLICA"]).await;
    assert!(shown[0].contains(" failover=on "), "{what}: {shown:?}");
    assert_eq!(again.hub.as_ref().unwrap().role(), Role::Replica, "{what}");
    again.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failover_stays_on_when_its_file_cant_be_written() {
    failover_that_cant_be_turned_off("file FAILOVER_OFF").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failover_stays_on_when_its_file_cant_be_named() {
    failover_that_cant_be_turned_off("directory .").await;
}
