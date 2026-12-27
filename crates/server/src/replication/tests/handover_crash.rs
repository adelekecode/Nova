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
    ReplicationSettings, Server, Voters, ask, bind_again, data_directory, primary_settings,
    replica_settings, try_write, voters_ready_to_promote, voters_settings, wait_for_write,
    wait_until, write,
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
    replica_directory: TempDir,
    /// Whether the replica is the primary now.
    took_over: bool,
    /// Whether the old primary stored that it hands over, before it crashed.
    stored: bool,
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
        replica_directory,
        took_over,
        stored: expected_role == Role::HandingOver,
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

/// Starts the replica again, which names the old primary in its settings.
async fn start_replica_again(directory: &Path, old: SocketAddr) -> Server {
    let settings = ReplicationSettings {
        replica_of: Some(old.to_string()),
        replica_name: Some("test".to_owned()),
        ..ReplicationSettings::default()
    };
    Server::start(directory, &settings).await
}

/// Starts the old primary again on its address as a replica of `new`, as the server does once it has a copy.
async fn start_following(directory: &Path, address: SocketAddr, new: SocketAddr) -> Server {
    let settings = ReplicationSettings {
        replica_of: Some(new.to_string()),
        replica_name: Some("old".to_owned()),
        ..ReplicationSettings::default()
    };
    Server::start_on(
        bind_again(address).await,
        directory,
        &settings,
        EngineOptions::default(),
    )
}

/// In which order the two servers come back after the crash.
#[derive(Clone, Copy, Debug)]
enum Back {
    /// The replica runs on, and the old primary starts again.
    OldOnly,
    /// Both were off: the old primary starts first.
    OldFirst,
    /// Both were off: the replica starts first.
    ReplicaFirst,
}

/// How many of the servers accept writes now. It doesn't wait for a state that is being written.
fn writers(servers: &[Option<&Server>]) -> usize {
    servers
        .iter()
        .flatten()
        .filter(|server| {
            let hub = server.hub.as_ref().unwrap();
            !hub.read_only.load(Ordering::Relaxed) && hub.lease_refusal().is_none()
        })
        .count()
}

/// Waits until `is_done`, and checks meanwhile that at most `most` servers accept writes.
async fn watch_until(
    what: &str,
    servers: &[Option<&Server>],
    most: usize,
    mut is_done: impl FnMut() -> bool,
) {
    let started = tokio::time::Instant::now();
    loop {
        let count = writers(servers);
        assert!(
            count <= most,
            "{count} servers accept writes, while: {what}"
        );
        if is_done() {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited for: {what}"
        );
        sleep(Duration::from_millis(10)).await;
    }
}

/// The old primary goes on if the replica didn't take over, and steps aside if it did, in whichever order they come
/// back. Never both accept writes, but for one case: a primary that never stored that it hands over, whose replica was
/// forced. Both are primaries then until a person sends `REPLICA OF`, and the new one says so.
async fn ends_well(crashed: Crashed, back: Back) -> TempDir {
    let Crashed {
        old,
        address,
        replica,
        replica_directory,
        took_over,
        stored,
    } = crashed;
    let (primary, replica) = match back {
        Back::OldOnly => (start_again(old.path(), address).await, replica),
        Back::OldFirst => {
            replica.stop().await;
            let primary = start_again(old.path(), address).await;
            // A while alone: it waits, or it never stored that it hands over and is the primary.
            watch_until("the old primary runs alone", &[Some(&primary)], 1, || true).await;
            sleep(Duration::from_millis(300)).await;
            if stored {
                assert_eq!(writers(&[Some(&primary)]), 0, "{back:?}");
            }
            (
                primary,
                start_replica_again(replica_directory.path(), address).await,
            )
        }
        Back::ReplicaFirst => {
            replica.stop().await;
            let replica = start_replica_again(replica_directory.path(), address).await;
            sleep(Duration::from_millis(300)).await;
            (start_again(old.path(), address).await, replica)
        }
    };
    if took_over && !stored {
        return two_primaries_until_replica_of(primary, replica, old, address, back).await;
    }
    let servers = [Some(&primary), Some(&replica)];
    let (old_hub, new_hub) = (
        Arc::clone(primary.hub.as_ref().unwrap()),
        Arc::clone(replica.hub.as_ref().unwrap()),
    );
    if took_over {
        watch_until(
            "the old primary hears that the replica took over",
            &servers,
            1,
            || old_hub.role() == Role::Replaced,
        )
        .await;
        let answer = try_write(primary.address, "cpu", 6).await;
        assert!(answer.starts_with("ERR REPLACED "), "{answer}");
        write(replica.address, "cpu", 6..=6).await;
        assert_eq!(replica.timestamps("cpu"), [1, 2, 3, 4, 5, 6]);
        // It calls no more once the old one knows.
        watch_until("the new primary forgets the old one", &servers, 1, || {
            new_hub.lock_state().address.is_empty()
        })
        .await;
        assert_eq!(
            old_hub.lock_state().terms,
            new_hub.lock_state().terms,
            "both agree on the terms"
        );
    } else {
        watch_until("the old primary goes on", &servers, 1, || {
            old_hub.role() == Role::Primary
        })
        .await;
        wait_for_write(primary.address, "cpu", 6).await;
        watch_until("the replica follows again", &servers, 1, || {
            replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
        })
        .await;
        let answer = try_write(replica.address, "cpu", 7).await;
        assert!(answer.starts_with("ERR READ_ONLY "), "{answer}");
        assert_eq!(old_hub.lock_state().terms.last().number, 1);
    }
    assert!(writers(&servers) <= 1, "{back:?}");
    drop((old_hub, new_hub));
    primary.stop().await;
    replica.stop().await;
    old
}

/// The old primary never began to hand over: it refuses the call of the replica, which was forced, and goes on
/// writing. The new primary says so, until a person sends `REPLICA OF` to the old one.
async fn two_primaries_until_replica_of(
    primary: Server,
    replica: Server,
    old: TempDir,
    address: SocketAddr,
    back: Back,
) -> TempDir {
    let servers = [Some(&primary), Some(&replica)];
    let (old_hub, new_hub) = (
        Arc::clone(primary.hub.as_ref().unwrap()),
        Arc::clone(replica.hub.as_ref().unwrap()),
    );
    // The old primary never began to hand over: it refuses the new one's call and goes on writing. The calls go on,
    // with pauses that grow, here only to a second.
    new_hub.test.call_pause_ms.store(1_000, Ordering::Relaxed);
    watch_until(
        "the new primary hears that the old one writes",
        &servers,
        2,
        || new_hub.old_primary_writes() == Some(address.to_string()),
    )
    .await;
    assert_eq!(old_hub.role(), Role::Primary, "{back:?}");
    wait_for_write(primary.address, "cpu", 6).await;
    let shown = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        shown.contains(&format!(" old_primary_writes={address}")),
        "{shown}"
    );
    // A person ends it.
    let answer = ask(
        primary.address,
        &[&format!("REPLICA OF {}", replica.address)],
    )
    .await
    .remove(0);
    assert!(answer.starts_with("OK"), "{answer}");
    assert_eq!(old_hub.role(), Role::Replica);
    drop(old_hub);
    // It has writes of its own, which it sets aside, and it may need a copy, after which the process starts again.
    let started = tokio::time::Instant::now();
    let mut primary = primary;
    // Until the new primary noticed, and the old one holds what the new one has, also after a copy.
    while new_hub.old_primary_writes().is_some()
        || primary.hub.as_ref().unwrap().has_copy()
        || primary.timestamps("cpu") != replica.timestamps("cpu")
    {
        assert!(writers(&[Some(&primary), Some(&replica)]) <= 1);
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the old primary doesn't follow, or the new one still says that it writes"
        );
        if primary.hub.as_ref().unwrap().has_copy() {
            primary.stop().await;
            primary = start_following(old.path(), address, replica.address).await;
        }
        sleep(Duration::from_millis(20)).await;
    }
    let answer = try_write(primary.address, "cpu", 7).await;
    assert!(answer.starts_with("ERR READ_ONLY "), "{answer}");
    drop(new_hub);
    primary.stop().await;
    replica.stop().await;
    old
}

/// Crashes the primary at `crash`, forces the replica if `force` is set, and lets both come back in each order.
async fn in_each_order(crash: Crash, force: bool, took_over: Option<bool>) {
    for back in [Back::OldOnly, Back::OldFirst, Back::ReplicaFirst] {
        let crashed = crash_during_handover(crash, force).await;
        if let Some(took_over) = took_over {
            assert_eq!(crashed.took_over, took_over, "{crash:?} {back:?}");
        }
        ends_well(crashed, back).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_before_it_stored_the_handover_goes_on() {
    in_each_order(Crash::BeforeTheRoleIsStored, false, Some(false)).await;
}

/// A primary that never stored that it hands over accepts writes after a restart, also beside a replica that a person
/// forced meanwhile: the new primary says so, and `REPLICA OF` ends it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_before_it_stored_the_handover_stays_the_primary_beside_a_forced_replica()
 {
    in_each_order(Crash::BeforeTheRoleIsStored, true, Some(true)).await;
}

/// The replica that asked to take over follows again in the same term, so it didn't take over, and the old primary
/// accepts writes again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_restarted_while_handing_over_goes_on_once_its_replica_follows_again() {
    in_each_order(Crash::AfterTheRoleIsStored, false, Some(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_restarted_while_handing_over_steps_aside_for_a_forced_replica() {
    in_each_order(Crash::AfterTheRoleIsStored, true, Some(true)).await;
}

/// Once the last position was sent, the replica may take over or not, as the connection ends. Either ends well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_once_it_sent_its_last_position_has_no_rival() {
    in_each_order(Crash::AfterTheLastPosition, false, None).await;
    in_each_order(Crash::AfterTheLastPosition, true, Some(true)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_that_crashes_once_its_replica_stored_its_term_steps_aside() {
    in_each_order(Crash::AfterTheReplicasTerm, false, Some(true)).await;
}

/// A replica that has the last change stores its new term even if the connection ends meanwhile, and joins again only
/// once that attempt is over: its handover lives in the task that follows the primary, which takes over before it
/// connects again. So the old primary, which starts again meanwhile, waits, and never goes on while the replica can
/// still become the primary.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_that_stores_its_term_slowly_never_has_a_rival() {
    let (old, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(old.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=5).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    let new_hub = Arc::clone(replica.hub.as_ref().unwrap());
    wait_until("the replica hears that it is up to date", || {
        new_hub
            .report()
            .primary
            .is_some_and(|primary| primary.behind_changes == Some(0))
    })
    .await;
    new_hub
        .test
        .promotion_save_delay_ms
        .store(10_000, Ordering::Relaxed);
    let replica_address = replica.address;
    let promotion =
        tokio::spawn(async move { ask(replica_address, &["REPLICA PROMOTE"]).await.remove(0) });
    wait_until("the replica has the last change and stands", || {
        new_hub
            .test
            .steps
            .lock()
            .unwrap()
            .iter()
            .any(|(_, step)| step.contains("the last change is stored, so it stands"))
    })
    .await;
    // The old primary ends now, while the replica stores its term: first the connection, as in a crash, then the rest.
    let address = primary.address;
    let ending = Arc::clone(primary.hub.as_ref().unwrap());
    ending.test.handover_crashes_at.store(5, Ordering::Relaxed);
    wait_until("the connection to the replica ends", || {
        ending.replicas().is_empty()
    })
    .await;
    drop(ending);
    primary.stop().await;
    let primary = start_again(old.path(), address).await;
    let old_hub = Arc::clone(primary.hub.as_ref().unwrap());
    assert_eq!(old_hub.role(), Role::HandingOver);
    let servers = [Some(&primary), Some(&replica)];
    // While the replica stores its term, it doesn't join, and the old primary waits.
    let until = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < until {
        assert_eq!(writers(&servers), 0);
        assert_eq!(old_hub.role(), Role::HandingOver);
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        new_hub.role(),
        Role::Replica,
        "the term is still being stored"
    );
    watch_until("the replica is the primary", &servers, 1, || {
        new_hub.role() == Role::Primary
    })
    .await;
    assert_eq!(promotion.await.unwrap(), "OK");
    watch_until("the old primary hears it", &servers, 1, || {
        old_hub.role() == Role::Replaced
    })
    .await;
    write(replica.address, "cpu", 6..=6).await;
    drop((old_hub, new_hub));
    primary.stop().await;
    replica.stop().await;
}

/// The file is written in its second version only while the server hands over to a known replica, and in the first
/// again after each way out: the replica followed again, a successor called, or a person decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_file_is_in_its_first_version_again_after_each_way_out_of_a_handover() {
    let version = |directory: &Path| {
        let bytes = std::fs::read(directory.join(nova_replication::STATE_FILE_NAME)).unwrap();
        u32::from_le_bytes(bytes[4..8].try_into().unwrap())
    };
    // The replica follows again.
    let crashed = crash_during_handover(Crash::AfterTheRoleIsStored, false).await;
    assert_eq!(version(crashed.old.path()), 2);
    let old = ends_well(crashed, Back::OldOnly).await;
    assert_eq!(version(old.path()), 1);
    // A successor calls.
    let crashed = crash_during_handover(Crash::AfterTheRoleIsStored, true).await;
    assert_eq!(version(crashed.old.path()), 2);
    let old = ends_well(crashed, Back::OldOnly).await;
    assert_eq!(version(old.path()), 1);
    // A person decides, with REPLICA OF: see the test of a primary that waits.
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
        replica_directory: _replica_directory,
        took_over: _,
        stored: _,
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
    let file = std::fs::read(old.path().join(nova_replication::STATE_FILE_NAME)).unwrap();
    assert_eq!(file[4..8], 1_u32.to_le_bytes(), "the first version again");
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

/// A new primary that can't ask the old one, as with an address that can't be used, doesn't know whether that one
/// accepts writes, and says so in `REPLICA` and `/status`. It calls on, and once the address works, it learns more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_primary_says_when_it_cant_know_whether_the_old_one_writes() {
    let crashed = crash_during_handover(Crash::BeforeTheRoleIsStored, true).await;
    assert!(crashed.took_over);
    let Crashed {
        old,
        address,
        replica,
        replica_directory: _replica_directory,
        took_over: _,
        stored: _,
    } = crashed;
    let new_hub = Arc::clone(replica.hub.as_ref().unwrap());
    new_hub.test.call_pause_ms.store(500, Ordering::Relaxed);
    new_hub
        .test
        .successor_cant_connect
        .store(true, Ordering::Relaxed);
    wait_until("the new primary says that it can't know", || {
        new_hub
            .old_primary_unknown()
            .is_some_and(|(old, why)| old == address.to_string() && why.contains("unusable"))
    })
    .await;
    // The address works, but the old one is off: still unknown, for a reason that is up to date.
    new_hub
        .test
        .successor_cant_connect
        .store(false, Ordering::Relaxed);
    wait_until("the new primary gives the new reason", || {
        new_hub
            .old_primary_unknown()
            .is_some_and(|(_, why)| why.contains("could not connect"))
    })
    .await;
    new_hub
        .test
        .successor_cant_connect
        .store(true, Ordering::Relaxed);
    wait_until("the address is unusable again", || {
        new_hub
            .old_primary_unknown()
            .is_some_and(|(_, why)| why.contains("unusable"))
    })
    .await;
    let primary = start_again(old.path(), address).await;
    assert_eq!(new_hub.old_primary_writes(), None);
    let shown = ask(replica.address, &["REPLICA"]).await.remove(0);
    assert!(
        shown.contains(&format!(" old_primary_unknown={address}")),
        "{shown}"
    );
    let status = new_hub.report().describe();
    assert!(
        status
            .iter()
            .any(|(name, text)| name == "old_primary_unknown"
                && text.contains("isn't known whether that one still accepts writes")),
        "{status:?}"
    );
    // The address works again: the old one answers that it accepts writes.
    new_hub
        .test
        .successor_cant_connect
        .store(false, Ordering::Relaxed);
    wait_until("the new primary hears that the old one writes", || {
        new_hub.old_primary_writes() == Some(address.to_string())
    })
    .await;
    assert_eq!(new_hub.old_primary_unknown(), None);
    drop(new_hub);
    two_primaries_until_replica_of(primary, replica, old, address, Back::OldOnly).await;
}

/// A primary answers `SUCCESSOR` with `STILL_PRIMARY` also when the caller's stream or terms don't fit: only a server
/// that accepts no writes answers `DIVERGED` or `OTHER_STREAM`, so the caller can count on those.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_says_that_it_writes_whatever_the_successor_sends() {
    let directory = data_directory();
    let primary = Server::start(directory.path(), &primary_settings()).await;
    let hub = Arc::clone(primary.hub.as_ref().unwrap());
    let (stream, terms) = {
        let state = hub.lock_state();
        (state.stream, state.terms.clone())
    };
    let other = nova_replication::StreamId::from_bytes([7; 16]);
    for (stream, terms) in [(other, terms.clone()), (stream, terms)] {
        let answer = hub
            .become_replaced_by_successor(stream, terms, "b")
            .unwrap();
        let (refusal, text) = answer.unwrap_err();
        assert_eq!(refusal, nova_replication::Refusal::StillPrimary, "{text}");
    }
    assert_eq!(hub.role(), Role::Primary);
    assert!(hub.refuse_changes().is_none());
    drop(hub);
    primary.stop().await;
}
