//! Files of failover that can't be stored, as on a full disk: a vote, the state of a replica that the voters elected,
//! and the file that turns failover off. Each of them guards against two primaries, so a failure must leave everything
//! as it was: the vote counts for nobody, the old primary goes on, and failover stays on. A replica that can't store
//! what taking over needs doesn't stand, and one that the voters elected but couldn't take over waits longer each time
//! before it stands again, so that the terms don't run away.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use nova_replication::{
    Role, STATE_FILE_NAME,
    failover::{VOTES_FILE_NAME, Votes},
};
use nova_wal::no_space::{Fault, NoSpace};
use tokio::time::sleep;

use super::{
    EngineOptions, Server, Voters, ask, bind_again, data_directory, failover_of, let_rejoin,
    primary_settings, replica_settings, start_voters_in, try_write, voters_ready_to_promote,
    voters_settings, wait_for_write, wait_until, write,
};
use crate::replication::{FailoverMode, failover::OFF_FILE_NAME, read_state};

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
    // The term that every voter knows by now.
    let term = failover_of(&primary).term;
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
    // The witness may write VOTES again with the term that it has, but never with a newer one.
    let stored = stored_term(witness_directory).unwrap_or_default();
    assert!(stored <= term, "{stored} > {term}");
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

/// A planned promotion in which the replica that the voters elected can't store its new role, at `what` as
/// `nova_wal::no_space` names it, for as long as the disk has no room. It isn't promoted, and no two servers ever take
/// writes. Once there is room, one server takes writes again, with every write that was confirmed, and the other follows
/// it, also after a restart.
async fn a_promotion_that_cant_be_stored(what: &'static str) {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters_ready_to_promote().await;
    // A replaced server follows the new primary by itself, as it does outside of tests.
    for server in [&primary, &replica] {
        let_rejoin(server);
    }
    let (no_space, watch) = NoSpace::watch(directories[1].path(), Fault::Never);
    // The disk fails from the promotion on: a trial of the disk before it passes. From then on, `what` fails whoever
    // asks for it, so that no other synchronization of the directory, such as of VOTES, makes the new role durable.
    let failing = Arc::new(AtomicBool::new(false));
    let fails = Arc::clone(&failing);
    no_space.fail_every_where(move |found, callers| {
        if found != what {
            return false;
        }
        if asked_by(callers, "become_primary") {
            fails.store(true, Ordering::Relaxed);
        }
        fails.load(Ordering::Relaxed)
    });
    // The term that every voter knows by now.
    let term = failover_of(&primary).term;
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(
        answer.starts_with("ERR PROMOTE_FAILED "),
        "{what}: {answer}"
    );
    fails_for_5_seconds(what, &primary, &replica, &witness, term).await;
    let refused = try_write(replica.address, "cpu", 4).await;
    assert!(refused.starts_with("ERR "), "{what}: {refused}");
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
    // Whichever takes writes now, the other refuses them.
    let mut taker = None;
    for _ in 0..1_000 {
        for (index, server) in [&primary, &replica].into_iter().enumerate() {
            if try_write(server.address, "cpu", 4).await == "OK" {
                taker = Some(index);
            }
        }
        if taker.is_some() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let taker = taker.unwrap_or_else(|| panic!("{what}: nobody takes writes once there is room"));
    let (new, other) = if taker == 0 {
        (primary, replica)
    } else {
        (replica, primary)
    };
    let refused = try_write(other.address, "cpu", 5).await;
    assert!(refused.starts_with("ERR "), "{what}: {refused}");
    write(new.address, "cpu", 5..=6).await;
    assert_eq!(new.timestamps("cpu"), [1, 2, 3, 4, 5, 6], "{what}");
    wait_until("the other server follows with every write once", || {
        other.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    // Nothing holds failover back any more.
    for server in [&new, &other] {
        wait_until("failover says nothing fails", || {
            failover_of(server).failing.is_none()
        })
        .await;
    }
    // What the other server stored says the same.
    other.stop().await;
    let other_index = 1 - taker;
    let settings = voters_settings(FailoverMode::On, true, &addresses, other_index);
    let listener = bind_again(addresses[other_index]).await;
    let again = Server::start_on(
        listener,
        directories[other_index].path(),
        &settings,
        EngineOptions::default(),
    );
    assert_ne!(again.hub.as_ref().unwrap().role(), Role::Primary, "{what}");
    write(new.address, "cpu", 7..=7).await;
    wait_until("the restarted server follows", || {
        again.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7]
    })
    .await;
    for directory in &directories[..2] {
        let replaced = directory
            .path()
            .join(crate::replication::aside::REPLACED_DIRECTORY);
        assert!(
            !replaced.exists(),
            "{what}: changes were set aside in {}",
            replaced.display()
        );
    }
    again.stop().await;
    new.stop().await;
    witness.stop().await;
}

/// Watches for 5 s while the voters elect the replica again, and it fails each time. No two servers take writes, the
/// replica says why, and it waits longer each time before it stands again: 0.5 s, then 1, 2 and 4 s. So the terms rise
/// by a few from `term`, not by dozens.
async fn fails_for_5_seconds(
    what: &str,
    primary: &Server,
    replica: &Server,
    witness: &Server,
    term: u64,
) {
    let mut said = false;
    for _ in 0..50 {
        let roles = [primary, replica].map(|server| server.hub.as_ref().unwrap().role());
        assert_ne!(roles[1], Role::Primary, "{what}");
        assert!(!roles.iter().all(|role| *role == Role::Primary), "{what}");
        // Once its takeover failed, a trial of the disk, or storing VOTES, may fail too, and says so first.
        said |= failover_of(replica).failing.is_some_and(|failing| {
            failing.contains("couldn't become the primary") || failing.contains("can't store")
        });
        sleep(Duration::from_millis(100)).await;
    }
    assert!(said, "{what}: {:?}", failover_of(replica));
    let terms = failover_of(witness).term.saturating_sub(term);
    assert!(terms <= 8, "{what}: {terms} terms in 5 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_whose_new_role_cant_be_written_leaves_the_old_primary() {
    a_promotion_that_cant_be_stored("file REPLICATION.new").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_whose_new_role_cant_be_named_leaves_the_old_primary() {
    a_promotion_that_cant_be_stored("directory .").await;
}

/// The disk of the replica is full. A planned promotion leaves the primary as it is, and the replica says why. Once the
/// primary is gone, the replica doesn't stand, so the terms stay as they are. Once there is room, it takes over by
/// itself with every confirmed write, and the old primary follows it after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_cant_store_its_new_role_doesnt_stand() {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters_ready_to_promote().await;
    // Writes are confirmed before a replica has them, and a takeover loses those that it lacks.
    wait_until("the replica has every write", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    let (no_space, watch) = NoSpace::watch(directories[1].path(), Fault::Never);
    no_space.fail_every_where(|_, _| true);
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(
        answer.starts_with("ERR PROMOTE_FAILED ")
            && answer.contains("the primary stays the primary"),
        "{answer}"
    );
    assert!(
        no_space
            .failures()
            .iter()
            .any(|failure| failure.contains(crate::replication::failover::TRIAL_FILE_NAME)),
        "{:?}",
        no_space.failures()
    );
    // The voter shows it from its next tick on.
    wait_until("the replica says why it doesn't stand", || {
        failover_of(&replica)
            .failing
            .is_some_and(|failing| failing.contains("can't store what taking over needs"))
    })
    .await;
    let shown = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(shown.contains(" failover_failing=true"), "{shown}");
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    // The term that every voter knows by now.
    let term = failover_of(&primary).term;
    primary.stop().await;
    // The lease of 1 s, the voters' extra second, and a random wait of up to half a second: the replica would have
    // stood by now.
    sleep(Duration::from_secs(4)).await;
    let failover = failover_of(&replica);
    assert_eq!(failover.wins, 0, "{failover:?}");
    assert!(
        failover
            .failing
            .is_some_and(|failing| failing.contains("can't store what taking over needs")),
        "{:?}",
        failover_of(&replica)
    );
    // Nobody stood: no voter knows a newer term.
    for server in [&replica, &witness] {
        let known = failover_of(server).term;
        assert!(known <= term, "{known} > {term}");
    }
    let stored = stored_term(directories[2].path()).unwrap_or_default();
    assert!(stored <= term, "{stored} > {term}");
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let started = std::time::Instant::now();
    no_space.stop();
    drop(watch);
    wait_until("the replica takes writes once there is room", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(4), "{took:?}");
    // It accepts writes once the voters gave it a lease.
    wait_for_write(replica.address, "cpu", 4).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    let settings = voters_settings(FailoverMode::On, true, &addresses, 0);
    // On its old address, where the other voters reach it.
    let listener = bind_again(addresses[0]).await;
    let again = Server::start_on(
        listener,
        directories[0].path(),
        &settings,
        EngineOptions::default(),
    );
    let_rejoin(&again);
    let started = std::time::Instant::now();
    while again.timestamps("cpu") != [1, 2, 3, 4] {
        if started.elapsed() > Duration::from_secs(20) {
            let shown = ask(again.address, &["REPLICA"]).await;
            panic!(
                "the old primary doesn't follow: {shown:?}, {:?}",
                again.timestamps("cpu")
            );
        }
        sleep(Duration::from_millis(10)).await;
    }
    let refused = try_write(again.address, "cpu", 5).await;
    assert!(refused.starts_with("ERR "), "{refused}");
    again.stop().await;
    replica.stop().await;
    witness.stop().await;
}

/// The trial of the replica's disk hangs, then panics. A planned promotion leaves the primary as it is, and the next
/// trial fails while that one still runs. Once the primary is gone, the replica doesn't stand while its own trial hangs,
/// nor while trials panic, and says why each time. Once trials pass again, it takes over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_trial_hangs_or_panics_doesnt_stand() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    wait_until("the replica has every write", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    let hooks = &replica.hub.as_ref().unwrap().test;
    hooks.trial_held.store(true, Ordering::Relaxed);
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(
        answer.starts_with("ERR PROMOTE_FAILED ") && answer.contains("hasn't ended"),
        "{answer}"
    );
    assert_eq!(primary.hub.as_ref().unwrap().role(), Role::Primary);
    wait_until("the next trial fails while that one runs", || {
        failover_of(&replica)
            .failing
            .is_some_and(|failing| failing.contains("still runs"))
    })
    .await;
    hooks.trial_held.store(false, Ordering::Relaxed);
    wait_until("trials pass again", || {
        failover_of(&replica).failing.is_none()
    })
    .await;
    hooks.trial_held.store(true, Ordering::Relaxed);
    let term = failover_of(&primary).term;
    primary.stop().await;
    wait_until("the replica says that its trial runs long", || {
        failover_of(&replica)
            .failing
            .is_some_and(|failing| failing.contains("has run for"))
    })
    .await;
    // The replica would have stood by now.
    sleep(Duration::from_secs(3)).await;
    assert_eq!(failover_of(&replica).wins, 0);
    hooks.trial_panics.store(true, Ordering::Relaxed);
    hooks.trial_held.store(false, Ordering::Relaxed);
    wait_until("the replica says that its trial panicked", || {
        failover_of(&replica)
            .failing
            .is_some_and(|failing| failing.contains("panicked"))
    })
    .await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(failover_of(&replica).wins, 0);
    for server in [&replica, &witness] {
        let known = failover_of(server).term;
        assert!(known <= term, "{known} > {term}");
    }
    hooks.trial_panics.store(false, Ordering::Relaxed);
    wait_until("the replica takes over once trials pass", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    wait_for_write(replica.address, "cpu", 4).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    replica.stop().await;
    witness.stop().await;
}

/// Each trial of the replica's disk takes 1.5 s, as on a slow disk that works. A trial that ends passes however long
/// it took, so once the primary is gone, the replica still takes over by itself with every write, a little later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_whose_trials_are_slow_takes_over() {
    let Voters {
        servers: [primary, replica, witness],
        addresses: _,
        directories: _directories,
    } = voters_ready_to_promote().await;
    wait_until("the replica has every write", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    let hooks = &replica.hub.as_ref().unwrap().test;
    hooks.trial_ms.store(1_500, Ordering::Relaxed);
    primary.stop().await;
    let gone = std::time::Instant::now();
    wait_until("the replica takes over", || {
        replica.hub.as_ref().unwrap().role() == Role::Primary
    })
    .await;
    // The lease of 1 s and the extra second, then at most the rest of a trial that is slow, and the random wait.
    let took = gone.elapsed();
    assert!(took < Duration::from_secs(6), "{took:?}");
    wait_for_write(replica.address, "cpu", 4).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    replica.stop().await;
    witness.stop().await;
}

/// Makes the synchronization of the directory fail once the replica put its new role in place, each time it tries to
/// take over. If not `every` time, the earlier role is put back durably, and else it is put back but not durably. The
/// rest of the disk works.
fn fail_naming_the_role(
    directory: &Path,
    every: bool,
) -> (Arc<NoSpace>, nova_wal::sync::watch::Watch) {
    let (no_space, watch) = NoSpace::watch(directory, Fault::Never);
    no_space.fail_every_where(move |found, callers| {
        found == "directory ."
            && asked_by(callers, "become_primary")
            && (every || !asked_by(callers, "put_back"))
    });
    (no_space, watch)
}

/// Says what a replica whose new role couldn't be made durable says about its earlier one.
const fn put_back(every: bool) -> &'static str {
    if every {
        "the earlier state is back in place, so a restart reads it, but it isn't durable"
    } else {
        "the earlier state is back in place, so it holds after a restart too"
    }
}

/// Returns the role that `REPLICATION` in a directory names.
fn stored_role(directory: &Path) -> Role {
    read_state(&directory.join(STATE_FILE_NAME))
        .unwrap()
        .unwrap()
        .role
}

/// Starts the server of `index` again in its directory.
async fn restart(voters_at: &[std::net::SocketAddr; 3], directory: &Path, index: usize) -> Server {
    let settings = voters_settings(FailoverMode::On, true, voters_at, index);
    let listener = bind_again(voters_at[index]).await;
    Server::start_on(listener, directory, &settings, EngineOptions::default())
}

/// A planned promotion whose new role is in place, but which fails since the directory can't be synchronized. The
/// promotion fails, and the replica's earlier role is back in its file, so a restart finds a replica too, which
/// refuses writes. Once the disk works, one server takes writes, with every write, and the other follows.
async fn a_failed_promotion_stays_failed_after_a_restart(every: bool) {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters_ready_to_promote().await;
    for server in [&primary, &replica] {
        let_rejoin(server);
    }
    let (no_space, watch) = fail_naming_the_role(directories[1].path(), every);
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(answer.starts_with("ERR PROMOTE_FAILED "), "{answer}");
    assert!(answer.contains(put_back(every)), "{answer}");
    assert_eq!(stored_role(directories[1].path()), Role::Replica);
    replica.stop().await;
    no_space.stop();
    drop(watch);
    let replica = restart(&addresses, directories[1].path(), 1).await;
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let refused = try_write(replica.address, "cpu", 4).await;
    assert!(refused.starts_with("ERR "), "{refused}");
    // Whichever the voters choose now takes writes, and the other follows.
    let mut servers = [primary, replica];
    let mut taker = None;
    for _ in 0..1_000 {
        for (index, server) in servers.iter().enumerate() {
            if try_write(server.address, "cpu", 4).await == "OK" {
                taker = Some(index);
            }
        }
        if taker.is_some() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let taker = taker.expect("nobody takes writes");
    servers.swap(0, taker);
    let [new, other] = servers;
    assert_eq!(new.timestamps("cpu"), [1, 2, 3, 4]);
    wait_until("the other server follows", || {
        other.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    new.stop().await;
    other.stop().await;
    witness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_that_failed_once_stays_failed_after_a_restart() {
    a_failed_promotion_stays_failed_after_a_restart(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_promotion_that_failed_again_and_again_stays_failed_after_a_restart() {
    a_failed_promotion_stays_failed_after_a_restart(true).await;
}

/// A planned promotion without automatic failover whose new role is in place, but which fails, and whose earlier role
/// can't be put back either. The replica keeps its role, says so in `REPLICA`, and writes it again every second, which
/// works once the disk does. The primary goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_role_that_cant_be_put_back_is_written_again() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    let settings = replica_settings(&primary);
    let replica = Server::start(replica_directory.path(), &settings).await;
    write(primary.address, "cpu", 1..=3).await;
    wait_until("the replica is connected", || {
        replica.timestamps("cpu") == [1, 2, 3]
    })
    .await;
    let file = replica_directory.path().join(STATE_FILE_NAME);
    *crate::replication::PUT_BACK_FAILS.lock().unwrap() = Some(file);
    let (no_space, watch) = NoSpace::watch(replica_directory.path(), Fault::Never);
    no_space.fail_every_where(|found, callers| {
        found == "directory ."
            && (asked_by(callers, "become_primary") || asked_by(callers, "store_again"))
    });
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    assert!(answer.starts_with("ERR PROMOTE_FAILED "), "{answer}");
    assert!(answer.contains("written again every second"), "{answer}");
    let shown = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(shown.contains(" state_unstored=true"), "{shown}");
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    // It goes on writing it again while the disk fails.
    sleep(Duration::from_secs(2)).await;
    assert!(replica.hub.as_ref().unwrap().unstored().is_some());
    *crate::replication::PUT_BACK_FAILS.lock().unwrap() = None;
    no_space.stop();
    drop(watch);
    wait_until("the replica's role is stored again", || {
        replica.hub.as_ref().unwrap().unstored().is_none()
    })
    .await;
    assert_eq!(stored_role(replica_directory.path()), Role::Replica);
    let shown = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(!shown.contains("state_unstored"), "{shown}");
    wait_for_write(primary.address, "cpu", 4).await;
    wait_until("the replica follows", || {
        replica.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    primary.stop().await;
    replica.stop().await;
}

/// The voters elect the replica once the primary is gone, and its new role is in place, but the directory can't be
/// synchronized. It says so, its earlier role is back in its file, and a restart finds a replica, which refuses
/// writes. Once the disk works, the voters elect it again, and it takes writes.
async fn a_failed_takeover_stays_failed_after_a_restart(every: bool) {
    let Voters {
        servers: [primary, replica, witness],
        addresses,
        directories,
    } = voters_ready_to_promote().await;
    let (no_space, watch) = fail_naming_the_role(directories[1].path(), every);
    primary.stop().await;
    wait_until("the replica says that it couldn't take over", || {
        failover_of(&replica)
            .failing
            .is_some_and(|failing| failing.contains(put_back(every)))
    })
    .await;
    assert_ne!(replica.hub.as_ref().unwrap().role(), Role::Primary);
    assert_eq!(stored_role(directories[1].path()), Role::Replica);
    replica.stop().await;
    no_space.stop();
    drop(watch);
    let replica = restart(&addresses, directories[1].path(), 1).await;
    assert_eq!(replica.hub.as_ref().unwrap().role(), Role::Replica);
    let refused = try_write(replica.address, "cpu", 4).await;
    assert!(refused.starts_with("ERR "), "{refused}");
    wait_for_write(replica.address, "cpu", 4).await;
    assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4]);
    replica.stop().await;
    witness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_takeover_that_failed_once_stays_failed_after_a_restart() {
    a_failed_takeover_stays_failed_after_a_restart(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_takeover_that_failed_again_and_again_stays_failed_after_a_restart() {
    a_failed_takeover_stays_failed_after_a_restart(true).await;
}

/// `REPLICA PROMOTE ALONE` can't store that failover is off, at `what`. The client gets an error, the replica isn't
/// promoted, and failover stays on, also after a restart. The error says whether the file may come back after a loss
/// of power, which it may only when its removal can't be made durable either. Removing it brings the directory back to
/// what was durable, which needs no room, so on a full disk it doesn't say so.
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
    // Whoever asks: a trial of the replica's disk can sync the directory too.
    no_space.fail_every_where(move |found, _| found == what);
    let answers = ask(replica.address, &["REPLICA PROMOTE ALONE", "REPLICA"]).await;
    assert!(
        answers[0].starts_with("ERR PROMOTE_FAILED "),
        "{what}: {answers:?}"
    );
    assert!(
        !answers[0].contains("may be off after a restart"),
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
