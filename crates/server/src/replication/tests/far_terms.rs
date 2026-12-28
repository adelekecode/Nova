//! Terms that rise far at once, after elections that nobody won: version 3 of the protocol and of `REPLICATION` carry
//! them. A build of version 2 works with this one as before while the terms don't rise far, an older replica is told to
//! upgrade by a primary whose terms do, and a replica of this version follows that primary.

use std::path::Path;

use nova_replication::{MAX_TERM_JUMP, StateError, TermId};

use super::{
    NEWEST_RECORD, Server, data_directory, local_listener, primary_failure, primary_settings,
    replica_settings, wait_until, write,
};
use crate::replication::{FAR_TERMS_VERSION, Speaks, read_state, save, unreadable};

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

/// Somebody who reads "damaged" repairs the file or restores a backup, where the right version is all that it takes.
#[test]
fn a_file_of_a_newer_version_is_not_called_damaged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("REPLICATION");
    let newer = format!("{:#}", unreadable(&path, StateError::Newer(9)));
    assert!(newer.contains("install the one that wrote it"), "{newer}");
    assert!(newer.contains("version 9"), "{newer}");
    assert!(!newer.contains("damaged"), "{newer}");
    std::fs::write(&path, "no state of replication").unwrap();
    let damaged = format!("{:#}", read_state(&path).unwrap_err());
    assert!(damaged.contains("REPLICATION is damaged"), "{damaged}");
}
