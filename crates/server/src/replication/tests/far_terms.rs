//! Terms that rise far at once, after elections that nobody won: version 3 of the protocol and of `REPLICATION` carry
//! them. A build of version 2 works with this one as before while the terms don't rise far, an older replica is told to
//! upgrade by a primary whose terms do, and a group whose voters' term ran far ahead of every history, which builds of
//! version 2 couldn't take over in, gets a primary by itself once a server with data is updated, in any order.

use std::{path::Path, time::Duration};

use nova_replication::{
    MAX_TERM_JUMP, Role, TermId,
    failover::{VOTES_FILE_NAME, Votes},
};
use tokio::time::sleep;

use super::{
    EngineOptions, NEWEST_RECORD, Server, ask, bind_again, bind_voter, data_directory, failover_of,
    let_rejoin, local_listener, primary_failure, primary_settings, replica_settings, try_write,
    voters_settings, wait_for_write, wait_until, write,
};
use crate::replication::{FAR_TERMS_VERSION, FailoverMode, Speaks, read_state, save};

/// What a build of version 2 of the protocol speaks, which took terms that rise far for damage.
const fn older_build() -> Speaks {
    Speaks {
        lowest: 1,
        highest: FAR_TERMS_VERSION - 1,
        newest_record: NEWEST_RECORD,
    }
}

/// The version in which a server last joined its primary.
fn joined(server: &Server) -> u32 {
    server
        .hub
        .as_ref()
        .unwrap()
        .test
        .joined
        .load(std::sync::atomic::Ordering::Relaxed)
}

/// The version of `REPLICATION` in a data directory.
fn state_version(directory: &Path) -> u32 {
    let bytes = std::fs::read(directory.join(nova_replication::STATE_FILE_NAME)).unwrap();
    u32::from_le_bytes(bytes[4..8].try_into().unwrap())
}

/// A replica of version 2 follows a primary of this version whose terms don't rise far, in version 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_older_replica_follows_a_primary_whose_terms_dont_rise_far() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start_speaking(
        local_listener().await,
        replica_directory.path(),
        &replica_settings(&primary),
        older_build(),
    );
    write(primary.address, "cpu", 4..=6).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    assert_eq!(joined(&replica), FAR_TERMS_VERSION - 1);
    assert_eq!(state_version(primary_directory.path()), 1);
    replica.stop().await;
    primary.stop().await;
}

/// A replica of this version follows a primary of version 2, in version 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replica_follows_an_older_primary() {
    let (primary_directory, replica_directory) = (data_directory(), data_directory());
    let primary = Server::start_speaking(
        local_listener().await,
        primary_directory.path(),
        &primary_settings(),
        older_build(),
    );
    write(primary.address, "cpu", 1..=3).await;
    let replica = Server::start(replica_directory.path(), &replica_settings(&primary)).await;
    write(primary.address, "cpu", 4..=6).await;
    wait_until("the replica has every point", || {
        replica.timestamps("cpu") == [1, 2, 3, 4, 5, 6]
    })
    .await;
    assert_eq!(joined(&replica), FAR_TERMS_VERSION - 1);
    assert_eq!(state_version(replica_directory.path()), 1);
    replica.stop().await;
    primary.stop().await;
}

/// A primary whose terms rose far stores them in version 3 of `REPLICATION`. It tells a replica of version 2 to
/// upgrade, and sends it nothing, and a replica of this version follows it in version 3.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_primary_whose_terms_rise_far_tells_an_older_replica_to_upgrade() {
    let primary_directory = data_directory();
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 1..=3).await;
    primary.stop().await;
    // As the voters would have elected it after many elections that nobody won.
    let path = primary_directory
        .path()
        .join(nova_replication::STATE_FILE_NAME);
    let mut state = read_state(&path).unwrap().unwrap();
    let far = state.terms.last().number + 5 * MAX_TERM_JUMP;
    let start = state.terms.last().start;
    state
        .terms
        .begin_numbered(far, TermId::from_bytes([7; 16]), start)
        .unwrap();
    save(&path, &state).unwrap();
    assert_eq!(state_version(primary_directory.path()), 3);
    let primary = Server::start(primary_directory.path(), &primary_settings()).await;
    write(primary.address, "cpu", 4..=4).await;

    let older_directory = data_directory();
    let older = Server::start_speaking(
        local_listener().await,
        older_directory.path(),
        &replica_settings(&primary),
        older_build(),
    );
    wait_until("the older replica says why it can't follow", || {
        primary_failure(&older).is_some_and(|failure| failure.contains("REPLICATION_VERSION"))
    })
    .await;
    let failure = primary_failure(&older).unwrap();
    assert!(failure.contains("Upgrade the replica"), "{failure}");
    assert!(older.timestamps("cpu").is_empty());

    let newer_directory = data_directory();
    let newer = Server::start(newer_directory.path(), &replica_settings(&primary)).await;
    wait_until("the replica of this version has every point", || {
        newer.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    assert_eq!(joined(&newer), FAR_TERMS_VERSION);
    assert_eq!(state_version(newer_directory.path()), 3);
    assert!(older.timestamps("cpu").is_empty());
    older.stop().await;
    newer.stop().await;
    primary.stop().await;
}

/// Raises the term in `VOTES` by `by`, as many elections that nobody won did.
fn raise_votes(directory: &Path, by: u64) -> u64 {
    let path = directory.join(VOTES_FILE_NAME);
    let mut votes = Votes::decode(&std::fs::read(&path).unwrap()).unwrap();
    votes.term += by;
    votes.term_id = TermId::NONE;
    votes.voted_for = None;
    std::fs::write(&path, votes.encode()).unwrap();
    votes.term
}

/// Starts the voter at `index` on its address, as a build of version 2 or of this one.
async fn start_voter(
    addresses: &[std::net::SocketAddr; 3],
    directory: &Path,
    index: usize,
    older: bool,
) -> Server {
    let settings = voters_settings(FailoverMode::On, true, addresses, index);
    let listener = bind_again(addresses[index]).await;
    let server = if older {
        Server::start_speaking(listener, directory, &settings, older_build())
    } else {
        Server::start_on(listener, directory, &settings, EngineOptions::default())
    };
    let_rejoin(&server);
    server
}

/// A group of builds of version 2, whose voters' term is far ahead of the history of both servers with data, as after
/// many takeovers that failed: whoever the voters elect can't begin that term, so nobody takes writes. Its servers are
/// then updated one by one in `order`, with nothing else touched. Once a server with data runs this version, it takes
/// over, and once all do, the other follows it with every write.
async fn a_stuck_group_gets_out(order: [usize; 3]) {
    let listeners = [bind_voter().await, bind_voter().await, bind_voter().await];
    let addresses = listeners
        .each_ref()
        .map(|listener| listener.local_addr().unwrap());
    let directories = [data_directory(), data_directory(), data_directory()];
    let mut index = 0;
    let servers = listeners.map(|listener| {
        let settings = voters_settings(FailoverMode::On, true, &addresses, index);
        let server = Server::start_speaking(
            listener,
            directories[index].path(),
            &settings,
            older_build(),
        );
        let_rejoin(&server);
        index += 1;
        server
    });
    wait_for_write(servers[0].address, "cpu", 1).await;
    write(servers[0].address, "cpu", 2..=3).await;
    wait_until("the replica has every write", || {
        servers[1].timestamps("cpu") == [1, 2, 3]
    })
    .await;
    for server in servers {
        server.stop().await;
    }
    let mut term = 0;
    for directory in &directories {
        term = term.max(raise_votes(directory.path(), 5 * MAX_TERM_JUMP));
    }
    let mut servers: [Option<Server>; 3] = [None, None, None];
    for (index, slot) in servers.iter_mut().enumerate() {
        *slot = Some(start_voter(&addresses, directories[index].path(), index, true).await);
    }
    let data = |servers: &[Option<Server>; 3]| {
        [0, 1].map(|index| servers[index].as_ref().unwrap().address)
    };
    // The lease of 1 s, the voters' extra second, and elections whose winner can't begin its term.
    sleep(Duration::from_secs(6)).await;
    for address in data(&servers) {
        let refused = try_write(address, "cpu", 4).await;
        assert!(refused.starts_with("ERR "), "{refused}");
    }
    let mut updated_data = false;
    for index in order {
        servers[index].take().unwrap().stop().await;
        servers[index] =
            Some(start_voter(&addresses, directories[index].path(), index, false).await);
        if index == 2 || updated_data {
            continue;
        }
        updated_data = true;
        // The first server with data that runs this version takes over, whatever the others run.
        assert_eq!(loop_until_primary(&servers).await, index);
        let known = failover_of(servers[index].as_ref().unwrap()).term;
        assert!(known > term, "{known} <= {term}");
        assert_eq!(state_version(directories[index].path()), 3);
    }
    let primary = loop_until_primary(&servers).await;
    let other = 1 - primary;
    let primary_server = servers[primary].as_ref().unwrap();
    wait_for_write(primary_server.address, "cpu", 4).await;
    let follower = servers[other].as_ref().unwrap();
    wait_until("the other server with data follows the new primary", || {
        follower.timestamps("cpu") == [1, 2, 3, 4]
    })
    .await;
    assert_eq!(primary_server.timestamps("cpu"), [1, 2, 3, 4]);
    assert_eq!(state_version(directories[primary].path()), 3);
    assert_eq!(state_version(directories[other].path()), 3);
    let shown = ask(follower.address, &["REPLICA"]).await.remove(0);
    assert!(!shown.contains("REPLICATION_VERSION"), "{shown}");
    for server in servers.into_iter().flatten() {
        server.stop().await;
    }
}

/// Waits until a server with data is the primary and holds a lease from the voters, and returns its index.
async fn loop_until_primary(servers: &[Option<Server>; 3]) -> usize {
    let started = std::time::Instant::now();
    loop {
        for index in [0, 1] {
            if let Some(server) = &servers[index]
                && server.hub.as_ref().unwrap().role() == Role::Primary
                && failover_of(server).is_primary
                && !failover_of(server).lease_left().is_zero()
            {
                return index;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "no server with data took over"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_group_gets_out_when_the_replica_is_updated_first() {
    a_stuck_group_gets_out([1, 0, 2]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_group_gets_out_when_the_old_primary_is_updated_first() {
    a_stuck_group_gets_out([0, 1, 2]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_group_gets_out_when_the_witness_is_updated_first() {
    a_stuck_group_gets_out([2, 1, 0]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_group_gets_out_when_the_witness_and_the_old_primary_come_first() {
    a_stuck_group_gets_out([2, 0, 1]).await;
}
