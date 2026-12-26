//! A primary that crashes while a replica takes over: before it stored that it hands over, after it, once it sent its
//! last position, and once the replica stored its new term. It ends up as the primary again or as replaced, by itself,
//! and never accepts writes while another server does.

use std::{
    net::SocketAddr,
    path::Path,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use nova_engine::EngineOptions;
use nova_replication::Role;
use tempfile::TempDir;
use tokio::{net::TcpListener, time::sleep};

use super::{
    Server, Voters, ask, bind_again, data_directory, primary_settings, replica_settings, try_write,
    voters_ready_to_promote, voters_settings, wait_for_write, wait_until, write,
};

/// Where a handover ends, as `TestHooks::handover_crashes_at` says.
#[derive(Clone, Copy, Debug)]
enum Crash {
    BeforeTheRoleIsStored = 1,
    AfterTheRoleIsStored = 2,
    AfterTheLastPosition = 3,
    AfterTheReplicasTerm = 4,
}

/// A primary that crashed in a handover, and its replica, which was forced to take over if `force` is set and it
/// didn't by itself.
struct Crashed {
    old: TempDir,
    address: SocketAddr,
    replica: Server,
    _replica_directory: TempDir,
    /// Whether the replica is the primary now.
    took_over: bool,
}

/// Writes points 1 to 5, lets the replica ask to take over, and crashes the primary at `crash`. What it stored stays.
async fn crash_during_handover(crash: Crash, force: bool) -> Crashed {
    let (old, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(old.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears that it is up to date", || {
        hub.report()
            .primary
            .is_some_and(|primary| primary.behind_changes == Some(0))
    })
    .await;
    let address = primary.address;
    let old_hub = Arc::clone(primary.hub.as_ref().unwrap());
    old_hub
        .test
        .handover_crashes_at
        .store(crash as u8, Ordering::Relaxed);
    let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
    let expected_role = match crash {
        Crash::BeforeTheRoleIsStored => Role::Primary,
        Crash::AfterTheReplicasTerm => {
            assert_eq!(answer, "OK");
            Role::HandingOver
        }
        _ => Role::HandingOver,
    };
    assert_eq!(old_hub.role(), expected_role, "{crash:?}: {answer}");
    drop(old_hub);
    primary.stop().await;
    wait_until("the replica notices", || {
        hub.role() == Role::Primary || !hub.following().connected
    })
    .await;
    if force && hub.role() == Role::Replica {
        assert_eq!(
            ask(replica.address, &["REPLICA PROMOTE FORCE"]).await,
            ["OK"]
        );
    }
    let took_over = hub.role() == Role::Primary;
    Crashed {
        old,
        address,
        replica,
        _replica_directory: replica_directory,
        took_over,
    }
}

/// Starts the old primary again on its address, which its replica and a new primary know.
async fn start_again(directory: &Path, address: SocketAddr) -> Server {
    let listener = bind_again(address).await;
    Server::start_on(
        listener,
        directory,
        &primary_settings(),
        EngineOptions::default(),
    )
}

/// The old primary goes on if the replica didn't take over, and steps aside if it did. Never both accept writes.
async fn ends_well(crashed: Crashed) {
    let Crashed {
        old,
        address,
        replica,
        _replica_directory,
        took_over,
    } = crashed;
    let primary = start_again(old.path(), address).await;
    let (old_hub, new_hub) = (
        Arc::clone(primary.hub.as_ref().unwrap()),
        Arc::clone(replica.hub.as_ref().unwrap()),
    );
    if took_over {
        wait_until("the old primary hears that the replica took over", || {
            old_hub.role() == Role::Replaced
        })
        .await;
        let answer = try_write(primary.address, "cpu", 6).await;
        assert!(answer.starts_with("ERR REPLACED "), "{answer}");
        write(replica.address, "cpu", 6..=6).await;
        assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
        // It calls no more once the old one knows.
        wait_until("the new primary forgets the old one", || {
            new_hub.lock_state().address.is_empty()
        })
        .await;
        assert_eq!(
            old_hub.lock_state().terms,
            new_hub.lock_state().terms,
            "both agree on the terms"
        );
    } else {
        wait_for_write(primary.address, "cpu", 6).await;
        assert_eq!(old_hub.role(), Role::Primary);
        wait_until("the replica follows again", || {
            replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
        })
        .await;
        let answer = try_write(replica.address, "cpu", 7).await;
        assert!(answer.starts_with("ERR READ_ONLY "), "{answer}");
        assert_eq!(old_hub.lock_state().terms.last().number, 1);
    }
    drop((old_hub, new_hub));
    primary.stop().await;
    replica.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_before_it_stored_the_handover_goes_on() {
    let crashed = crash_during_handover(Crash::BeforeTheRoleIsStored, false).await;
    assert!(!crashed.took_over);
    ends_well(crashed).await;
}

/// A primary that never stored that it hands over accepts writes after a restart. A replica that a person forced
/// meanwhile tells it, and it steps aside.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_before_it_stored_the_handover_steps_aside_for_a_forced_replica() {
    let crashed = crash_during_handover(Crash::BeforeTheRoleIsStored, true).await;
    assert!(crashed.took_over);
    ends_well(crashed).await;
}

/// The replica that asked to take over follows again in the same term, so it didn't take over, and the old primary
/// accepts writes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_restarted_while_handing_over_goes_on_once_its_replica_follows_again() {
    let crashed = crash_during_handover(Crash::AfterTheRoleIsStored, false).await;
    assert!(!crashed.took_over);
    ends_well(crashed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_restarted_while_handing_over_steps_aside_for_a_forced_replica() {
    let crashed = crash_during_handover(Crash::AfterTheRoleIsStored, true).await;
    assert!(crashed.took_over);
    ends_well(crashed).await;
}

/// Once the last position was sent, the replica may take over or not, as the connection ends. Either ends well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_once_it_sent_its_last_position_has_no_rival() {
    ends_well(crash_during_handover(Crash::AfterTheLastPosition, false).await).await;
    ends_well(crash_during_handover(Crash::AfterTheLastPosition, true).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_once_its_replica_stored_its_term_steps_aside() {
    let crashed = crash_during_handover(Crash::AfterTheReplicasTerm, false).await;
    assert!(crashed.took_over);
    ends_well(crashed).await;
}

/// A server that started as handing over waits: it accepts no writes, however long, says what it waits for, and a
/// person can make it follow the new primary. While a handover runs in its process, `REPLICA OF` says when to try again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_waits_after_a_handover_accepts_no_writes_until_someone_decides() {
    let crashed = crash_during_handover(Crash::AfterTheRoleIsStored, true).await;
    assert!(crashed.took_over);
    let Crashed {
        old,
        address,
        replica,
        _replica_directory,
        took_over: _,
    } = crashed;
    let new_hub = Arc::clone(replica.hub.as_ref().unwrap());
    // The new primary can't reach it, as if a network kept them apart.
    new_hub.test.announce_held.store(true, Ordering::Relaxed);
    write(replica.address, "cpu", 6..=7).await;
    let primary = start_again(old.path(), address).await;
    let old_hub = Arc::clone(primary.hub.as_ref().unwrap());
    assert_eq!(old_hub.role(), Role::HandingOver);
    sleep(Duration::from_secs(3)).await;
    let answers = ask(primary.address, &["WRITE cpu 8 1.5", "REPLICA"]).await;
    assert_eq!(
        answers[0],
        "ERR READ_ONLY this server is handing over, and accepts no writes"
    );
    assert!(
        answers[1].contains(" handover=waiting handover_to=test handover_term=1"),
        "{}",
        answers[1]
    );
    let described = old_hub.report().describe();
    let (_, handover) = described
        .iter()
        .find(|(name, _)| name == "handover")
        .unwrap();
    assert!(
        handover.starts_with("waits: it handed over to test and can't know whether that one took over. It goes on as the primary once test follows it again in term 1"),
        "{handover}"
    );
    assert!(handover.contains("REPLICA OF"), "{handover}");
    assert_eq!(old_hub.role(), Role::HandingOver);

    let answer = ask(
        primary.address,
        &[&format!("REPLICA OF {}", replica.address)],
    )
    .await;
    assert_eq!(answer, ["OK"]);
    assert_eq!(old_hub.role(), Role::Replica);
    wait_until("the old primary has the new writes", || {
        primary.timestamps("cpu") == [1, 2, 3, 4, 5, 6, 7]
    })
    .await;
    drop((old_hub, new_hub));
    primary.stop().await;
    replica.stop().await;

    // While a handover runs, it says when to try again.
    let directory = data_directory();
    let primary = Server::start(directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=1).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    tokio::task::spawn_blocking({
        let hub = Arc::clone(&hub);
        move || hub.begin_handover()
    })
    .await
    .unwrap()
    .unwrap();
    let answer = ask(primary.address, &["REPLICA OF 127.0.0.1:1"])
        .await
        .remove(0);
    assert!(
        answer.starts_with("ERR NOT_REPLICA this server hands over to a replica; try again in "),
        "{answer}"
    );
    let shown = ask(primary.address, &["REPLICA"]).await.remove(0);
    assert!(shown.contains(" handover=running "), "{shown}");
    hub.end_handover().unwrap();
    drop(hub);
    primary.stop().await;
}

/// With automatic failover on, the voters decide what becomes of a primary that crashes as its replica takes over:
/// it goes on in a later term, or the replica takes over, and never both accept writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_failover_a_primary_that_crashes_in_a_handover_has_no_rival() {
    for point in [Crash::AfterTheRoleIsStored, Crash::AfterTheLastPosition] {
        let Voters {
            servers: [primary, replica, witness],
            addresses,
            directories,
        } = voters_ready_to_promote().await;
        primary
            .hub
            .as_ref()
            .unwrap()
            .test
            .handover_crashes_at
            .store(point as u8, Ordering::Relaxed);
        let answer = ask(replica.address, &["REPLICA PROMOTE"]).await.remove(0);
        primary.stop().await;
        let settings = voters_settings(super::super::FailoverMode::On, true, &addresses, 0);
        let listener: TcpListener = bind_again(addresses[0]).await;
        let again = Server::start_on(
            listener,
            directories[0].path(),
            &settings,
            EngineOptions::default(),
        );
        // One of them accepts writes, in a later term.
        let started = tokio::time::Instant::now();
        let (writer, other) = loop {
            if try_write(again.address, "cpu", 4).await == "OK" {
                break (&again, &replica);
            }
            if try_write(replica.address, "cpu", 4).await == "OK" {
                break (&replica, &again);
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{point:?}: nobody accepts writes; the promotion answered {answer}"
            );
            sleep(Duration::from_millis(20)).await;
        };
        let other_hub = other.hub.as_ref().unwrap();
        wait_until("the other refuses writes", || {
            other_hub.role() != Role::Primary
        })
        .await;
        let answer = try_write(other.address, "cpu", 5).await;
        assert!(answer.starts_with("ERR "), "{point:?}: {answer}");
        assert_eq!(writer.timestamps("cpu"), [1, 2, 3, 4], "{point:?}");
        again.stop().await;
        replica.stop().await;
        witness.stop().await;
    }
}
