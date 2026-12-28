//! Replication on the server ([RFC 0021](../../../../docs/rfcs/0021-replication.md)): a primary sends its changes to
//! replicas, which store them in the same order.
//!
//! Each replica that is connected to a primary has one task, which reads the primary's durable changes from its logs
//! (on a thread for blocking work), sends them, and reads what the replica confirms. A replica has one task that
//! follows its primary: it reads messages, and hands the changes to a second task that stores them, so that the next
//! ones arrive while the disk is busy. A third task sends what it confirms. They talk through channels, and nothing
//! that a client writes waits for any of them.

pub mod aside;
mod bad_copy;
mod clock;
mod copy;
mod diverged;
mod failover;
mod fit;
mod frames;
mod lag;
mod lost;
mod primary;
mod promote;
mod refused;
mod rejoin;
mod replica;
mod report;
mod successor;
#[cfg(test)]
mod tests;

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use nova_engine::{EngineOptions, ReplicationOptions};
use nova_replication::{
    Decision, JoinRequest, Position, ReplicationState, Role, STATE_FILE_NAME, ServerId, StateError,
    StreamId, StreamState, Terms, decide_join,
    failover::{Age, DataAge},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, futures::Notified, mpsc, watch};
use tracing::{debug, info, warn};

use crate::{SharedEngine, admin::Audit, commands::Refusal};

pub use failover::vote;
pub use failover::{
    FailoverMode, FailoverReport, FailoverSettings, Voters, accepted as accepted_vote, parse_vote,
    serve_voter,
};
pub use primary::serve_replica;
pub use promote::{ReplicaCommand, parse_replica};
pub use replica::follow;
pub use report::{Report, measure, redis_info, redis_role, two_primaries_text};
pub use successor::announce;

/// The lowest and the highest version of the protocol that this server speaks. The two sides send messages in the
/// highest version that both speak.
/// Version 2 adds `SUCCESSOR`, with which a new primary tells the old one. Version 3 adds lists of terms whose numbers
/// rise by more than [`nova_replication::MAX_TERM_JUMP`] at once, after elections that nobody won, which earlier
/// versions took for damage.
const LOWEST_VERSION: u32 = 1;
const VERSION: u32 = 3;
/// The first version with lists of terms that rise far.
pub(super) const FAR_TERMS_VERSION: u32 = 3;
/// A primary sends to at most this many replicas at once.
const MAX_REPLICAS: usize = 8;
/// The default of `replication_log_bytes`, unless a tenth of the disk is less.
const DEFAULT_LOG_BYTES: u64 = 4 << 30;
/// The newest kind of record in a log that this version can store. 2 has batches with long names and labels
/// ([RFC 0016](../../../../docs/rfcs/0016-longer-names-and-labels.md)), and 3 the command for a rollup from one series
/// into another, as `TS.CREATERULE` makes it ([RFC 0019](../../../../docs/rfcs/0019-rollups.md)), and 4 the record of a
/// finished round of a rollup. A primary refuses a replica that knows fewer, since it may send such records at any time:
/// replicas are upgraded first, then the primary.
/// Any change to what the log holds that an older server can't read raises it: a new kind of record, a new format of
/// one, and also a new kind of command in a record of commands, or a new version of their format. The engine's test
/// `every_kind_of_command_is_known_to_replication` fails when a kind of command is added.
const NEWEST_RECORD: u8 = 4;
/// A connection ends if the primary sends nothing for this long.
const PRIMARY_SILENCE: Duration = Duration::from_secs(10);
/// A connection ends if a replica confirms nothing for this long.
const REPLICA_SILENCE: Duration = Duration::from_secs(30);
/// How often the primary says where it is, and a replica what it has.
const BEAT: Duration = Duration::from_secs(1);
/// How much longer than the voters a replica may wait to hear from its primary: one `BEAT`, which says where the primary
/// is, and a margin for its delivery. Voters hear from the primary more often, so this is left out of the time since a
/// replica's last contact, and a replica that has everything doesn't seem older than it is.
const STATE_GAP_MS: u64 = 1_200;

/// The settings for replication.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ReplicationSettings {
    /// Whether a server without a role becomes a primary.
    pub enabled: bool,
    /// How many bytes of logs to keep for replicas that were away. See [`DEFAULT_LOG_BYTES`].
    pub log_bytes: Option<u64>,
    /// How many bytes of logs to keep for restores to a chosen moment, once their points are in segments. 0 keeps
    /// none. See [`archive_options`].
    pub archive_bytes: u64,
    /// The primary that a server with an empty data directory follows.
    pub replica_of: Option<String>,
    /// How the primary shows this replica.
    pub replica_name: Option<String>,
    /// How many milliseconds a replica can be behind and still be ready. 0 sets no limit.
    pub max_lag_ms: u64,
    pub primary_user: Option<String>,
    pub primary_password_file: Option<PathBuf>,
    pub primary_tls: bool,
    pub primary_tls_ca: Option<PathBuf>,
    pub primary_allow_unencrypted: bool,
    pub failover: FailoverSettings,
    /// How much room the disk keeps free, the same as for the database: a copy is checked with it before it is put in
    /// place.
    pub disk: nova_engine::DiskLimits,
}

/// What [`prepare`] found before the engine opens.
pub struct Prepared {
    path: PathBuf,
    state: ReplicationState,
    keep_log_bytes: u64,
    follow: Option<nova_client::Options>,
    name: String,
    copied: Option<copy::About>,
    /// Whether this primary may have had data before its changes had positions.
    had_data: bool,
    max_lag_ms: Option<u64>,
    failover: Option<failover::Plan>,
    connect: Connect,
    wants_copy: bool,
    /// The primary that the settings name, which counts only for an empty data directory.
    replica_of: Option<String>,
    /// Why a replica doesn't follow the primary that its file names: the address can't be one.
    unusable_address: Option<String>,
    lost_copy: lost::LostCopy,
    bad_copies: bad_copy::BadCopies,
}

/// Makes the settings for following the primary at an address, from the settings of this server.
type Connect = Arc<dyn Fn(&str) -> anyhow::Result<nova_client::Options> + Send + Sync>;

/// Length of the longest file with the state of replication, far more than any history of terms takes.
const MAX_STATE_BYTES: u64 = 16 << 20;

/// Says why a file of replication can't be used. One from a newer version isn't damaged, so nobody should repair it.
pub(super) fn unreadable(path: &Path, error: StateError) -> anyhow::Error {
    let file = path.display();
    let what = match error {
        StateError::Damaged(_) => format!("{file} is damaged"),
        StateError::Newer(_) => {
            format!(
                "this version of Nova can't read {file}, so install the one that wrote it, or a later one"
            )
        }
    };
    anyhow::Error::from(error).context(what)
}

/// Reads the file `REPLICATION`, if there is one.
fn read_state(path: &Path) -> anyhow::Result<Option<ReplicationState>> {
    match nova_engine::read_whole(path, MAX_STATE_BYTES) {
        Ok(bytes) => Ok(Some(
            ReplicationState::decode(&bytes).map_err(|error| unreadable(path, error))?,
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context(format!("failed to read {}", path.display())),
    }
}

/// Returns the state of a server with data that starts replication, as a replica or a primary, or `None` if it
/// doesn't. A primary goes on with the stream of an archive of logs.
fn new_state(
    directory: &Path,
    settings: &ReplicationSettings,
    archived: Option<(StreamId, Terms)>,
) -> anyhow::Result<Option<ReplicationState>> {
    if let Some(address) = &settings.replica_of {
        if has_data(directory)? {
            bail!(
                "replica_of only counts for an empty data directory, and {} has data. A replica gets all its data \
                 from its primary, so give it a directory of its own",
                directory.display()
            );
        }
        let mut state = ReplicationState::new_primary()?;
        state.role = Role::Replica;
        state.stream = StreamId::NONE;
        address.clone_into(&mut state.address);
        return Ok(Some(state));
    }
    if !settings.enabled {
        return Ok(None);
    }
    let mut state = ReplicationState::new_primary()?;
    if let Some((stream, terms)) = archived {
        state.stream = stream;
        state.terms = terms;
    }
    Ok(Some(state))
}

/// Reads or creates the file `REPLICATION` of a data directory, before the engine opens it. Returns `None` if
/// replication is off for this server. A replica puts a copy that it received from its primary in place of its data
/// here, and a primary deletes copies that it didn't finish sending.
///
/// # Errors
///
/// Returns an error if the file is damaged or can't be written, if `replica_of` is set for a data directory with
/// data, or if the settings for connecting to the primary are wrong.
pub fn prepare(
    directory: &Path,
    settings: &ReplicationSettings,
) -> anyhow::Result<Option<Prepared>> {
    let path = directory.join(STATE_FILE_NAME);
    let stored = read_state(&path)?;
    let witness = settings.failover.witness;
    // The file of a server that only archives logs. If replication starts, its stream goes on.
    let archived = stored
        .as_ref()
        .filter(|state| state.role == Role::Off)
        .map(|state| (state.stream, state.terms.clone()));
    let stored = stored.filter(|state| state.role != Role::Off);
    let is_stored = stored.is_some();
    let mut state = match stored {
        Some(state) if (state.role == Role::Witness) != witness => {
            if witness {
                bail!(
                    "{} belongs to a server with data, and a witness needs a directory of its own",
                    directory.display()
                );
            }
            bail!(
                "{} belongs to a witness. Set witness, or give this server another directory",
                directory.display()
            );
        }
        Some(state) => {
            warn_if_settings_differ(&state, settings);
            state
        }
        None if witness => {
            if has_data(directory)? {
                bail!(
                    "a witness has no data, and {} has some, so give the witness a directory of its own",
                    directory.display()
                );
            }
            let mut state = ReplicationState::new_primary()?;
            state.role = Role::Witness;
            state.stream = StreamId::NONE;
            state
        }
        None => match new_state(directory, settings, archived)? {
            Some(state) => state,
            None => return off(settings),
        },
    };
    if state.role == Role::Off {
        return off(settings);
    }
    // Before anything is stored: once the file has the role, `replica_of` no longer counts, so an address that can't be
    // followed would stay.
    let (follow, unusable_address) = follow_at_start(&state, settings, is_stored)?;
    let mut failover = failover::plan(directory, &settings.failover)?;
    if let Some(plan) = &mut failover
        && state.role != Role::Witness
    {
        plan.add_follows(|address| client_options(address, settings))?;
    }
    // Also true if an earlier start ended before the first log with positions, as its files are there.
    let had_data = state.role == Role::Primary && has_data(directory)?;
    // As it was read, the file is only made durable, which needs no room on a full disk.
    let stored = nova_engine::read_whole(&path, MAX_STATE_BYTES);
    if stored.is_ok_and(|bytes| bytes == state.encode()) {
        make_durable(&path)?;
    } else {
        save_in(directory, &path, &state)?;
    }
    let installed = if state.role == Role::Replica {
        copy::install(directory, &path, &mut state, settings.disk)?.is_some()
    } else {
        if state.role != Role::Witness {
            nova_engine::remove_copies(directory)
                .context("failed to delete copies for replicas")?;
        }
        false
    };
    let wants_copy = rejoin::wants_copy(directory, state.role)?;
    let lost_copy = lost::at_start(directory, state.role, installed)?;
    let bad_copies = bad_copy::at_start(directory, state.role);
    let copied = copy::About::read(&directory.join(copy::COPIED_NAME))?;
    if unusable_address.is_some() {
        // Only in memory, so that `INFO`, `REPLICA`, and refusals don't show it. The file keeps it until `REPLICA OF`.
        state.address.clear();
    }
    let connect: Connect = {
        let settings = settings.clone();
        Arc::new(move |address: &str| client_options(address, &settings))
    };
    Ok(Some(Prepared {
        connect,
        wants_copy,
        lost_copy,
        bad_copies,
        keep_log_bytes: settings
            .log_bytes
            .unwrap_or_else(|| default_log_bytes(directory))
            .max(settings.archive_bytes),
        // A copy can have changed the role.
        follow: follow.filter(|_| state.role == Role::Replica),
        path,
        state,
        name: settings.replica_name.clone().unwrap_or_else(machine_name),
        copied,
        had_data,
        max_lag_ms: (settings.max_lag_ms > 0).then_some(settings.max_lag_ms),
        failover,
        replica_of: settings.replica_of.clone(),
        unusable_address,
    }))
}

/// Sets what an engine has to know before it opens: with replication, what `prepared` says, and without it, how
/// archived logs get positions.
///
/// # Errors
///
/// Returns an error if the state of replication is damaged or can't be written.
pub fn set_engine_options(
    prepared: Option<&Prepared>,
    directory: &Path,
    settings: &ReplicationSettings,
    options: &mut EngineOptions,
) -> anyhow::Result<()> {
    if let Some(prepared) = prepared {
        prepared.set_options(options);
    } else {
        options.replication = archive_options(directory, settings)?;
    }
    Ok(())
}

/// Returns how the engine gives changes positions on a server without replication that archives logs, or `None` if
/// it doesn't. Call it only when [`prepare`] returned `None`.
///
/// Archived logs need positions, so that a restore can tell the logs of one history from those of another. The server
/// gets a stream in the file `REPLICATION`, with the role `off`: nothing of replication starts, and if it starts
/// later, the stream goes on.
///
/// # Errors
///
/// Returns an error if the file is damaged or can't be written.
fn archive_options(
    directory: &Path,
    settings: &ReplicationSettings,
) -> anyhow::Result<Option<ReplicationOptions>> {
    let path = directory.join(STATE_FILE_NAME);
    if settings.archive_bytes == 0 {
        // Logs written from now on have no positions. If the archive came back with the same stream, its logs would
        // seem to reach back across that gap, so the stream ends here. The archived logs stay: a setting can be lost
        // by accident, and they carry the ID of their stream, so they are never taken for a later one. They go when
        // space runs short, or when a new archive reaches its limit.
        if let Ok(Some(state)) = read_state(&path)
            && state.role == Role::Off
        {
            fs::remove_file(&path)
                .with_context(|| format!("failed to delete {}", path.display()))?;
            info!("log_archive_max_bytes is 0, so logs written from now on aren't archived");
        }
        let kept = nova_engine::kept_log_bytes(directory);
        if kept > 0 {
            info!(
                bytes = kept,
                "kept-logs has logs of an earlier archive, for restores with a backup of that time. They go when space \
                 runs short, or when a new archive reaches log_archive_max_bytes"
            );
        }
        return Ok(None);
    }
    // Data from before counts as the first change, which no log has, as for a primary. A restore can then tell that
    // only a backup made from now on fits the archive, and a new replica gets a copy.
    let had_data = has_data(directory)?;
    let state = if let Some(state) = read_state(&path)? {
        state
    } else {
        let mut state = ReplicationState::new_primary()?;
        state.role = Role::Off;
        fs::create_dir_all(directory)
            .with_context(|| format!("failed to create {}", directory.display()))?;
        save(&path, &state)?;
        state
    };
    if state.stream.is_none() {
        return Ok(None);
    }
    let mut options = options_for(state.stream, &state.terms, settings.archive_bytes);
    options.start = u64::from(had_data);
    Ok(Some(options))
}

/// Returns the address of the primary that a data directory follows, or `None` if it isn't one of a replica. Nothing is
/// changed.
///
/// # Errors
///
/// Returns an error if the file `REPLICATION` is damaged or can't be read.
pub fn primary_of(directory: &Path) -> anyhow::Result<Option<String>> {
    let state = read_state(&directory.join(STATE_FILE_NAME))?;
    let replica = state.filter(|state| state.role == Role::Replica);
    Ok(replica.map(|state| state.address))
}

/// Replication is off, which failover needs.
fn off(settings: &ReplicationSettings) -> anyhow::Result<Option<Prepared>> {
    if settings.failover.mode != FailoverMode::Off {
        bail!("failover needs replication: set replication, or replica_of on a replica");
    }
    Ok(None)
}

impl Prepared {
    /// Sets what an engine has to know before it opens: whether this server follows a primary, and how changes get
    /// positions, which a replica that doesn't know its stream yet can't say.
    pub fn set_options(&self, options: &mut EngineOptions) {
        // A server that doesn't accept writes doesn't calculate rollups either, since that writes.
        options.is_following = !self.role().accepts_writes();
        options.replication = self.positions();
    }

    fn positions(&self) -> Option<ReplicationOptions> {
        if self.state.stream.is_none() {
            return None;
        }
        let mut options = options_for(self.state.stream, &self.state.terms, self.keep_log_bytes);
        // The data of a replica can begin with a copy, whose logs don't say where the stream is.
        if let Some(copied) = &self.copied {
            options.start = copied.position.get();
        } else if self.had_data {
            // The data from before counts as the first change, which no log has. A new replica needs that change, so it
            // gets a copy. From position 0, it would follow at once and never learn that it lacks the data.
            options.start = 1;
        }
        Some(options)
    }

    /// Returns the role that the file has.
    #[must_use]
    pub const fn role(&self) -> Role {
        self.state.role
    }
}

fn options_for(stream: StreamId, terms: &Terms, keep_log_bytes: u64) -> ReplicationOptions {
    let term = terms.last();
    ReplicationOptions {
        stream: stream.to_bytes(),
        term: (term.number, term.id.to_bytes()),
        start: 0,
        keep_log_bytes,
    }
}

fn warn_if_settings_differ(state: &ReplicationState, settings: &ReplicationSettings) {
    let differs = match state.role {
        Role::Replica => settings
            .replica_of
            .as_ref()
            .is_some_and(|address| *address != state.address),
        Role::Primary => settings.replica_of.is_some() || !settings.enabled,
        _ => false,
    };
    if differs {
        warn!(
            role = state.role.name(),
            "the settings for replication differ from the role in REPLICATION, which counts after the first start"
        );
    }
}

/// Stores the state in a data directory, which is created if it's missing.
fn save_in(directory: &Path, path: &Path, state: &ReplicationState) -> anyhow::Result<()> {
    fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    save(path, state)
}

/// Whether a data directory has anything in it.
fn has_data(directory: &Path) -> anyhow::Result<bool> {
    match fs::read_dir(directory) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context(format!("failed to read {}", directory.display())),
    }
}

/// A tenth of the disk of the data directory, or [`DEFAULT_LOG_BYTES`] if that is less or the size is unknown.
fn default_log_bytes(directory: &Path) -> u64 {
    let size = rustix::fs::statvfs(directory)
        .ok()
        .map(|disk| disk.f_blocks.saturating_mul(disk.f_frsize));
    size.map_or(DEFAULT_LOG_BYTES, |size| (size / 10).min(DEFAULT_LOG_BYTES))
}

fn machine_name() -> String {
    rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned()
}

/// Synchronizes a file that was just read, and its directory. A start that was killed after a new file took the place
/// of the old one, and before the directory was synchronized, left the new one only in the memory of the system. Acting
/// on it, and then losing power, would bring back the old one: a term, a role or a vote that this server had acted on
/// would be gone. This needs no room on the disk.
pub(super) fn make_durable(path: &Path) -> anyhow::Result<()> {
    let synchronize = || -> io::Result<()> {
        nova_engine::durable::file(&File::open(path)?)?;
        nova_engine::durable::parent(path)
    };
    synchronize().with_context(|| format!("failed to synchronize {}", path.display()))?;
    #[cfg(test)]
    MADE_DURABLE.with_borrow_mut(|made| made.push(path.to_path_buf()));
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// The files that [`make_durable`] synchronized on this thread.
    pub(super) static MADE_DURABLE: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Replaces the file, so that it is either the old one or the new one after a crash.
///
/// # Errors
///
/// Fails when the new state can't be stored for good. A failure stays one after a restart: if the new file is in place
/// already, and only making that durable failed, the earlier file is put back in the same way. The error and the log
/// say whether that worked.
fn save(path: &Path, state: &ReplicationState) -> anyhow::Result<()> {
    save_keeping(path, state, None)
}

/// [`save`], which puts back `kept`, the state that the server keeps, if it is given, and otherwise the file that was
/// there. Unless that is back in place durably, the error holds a [`NotStored`], so that the state is written again.
fn save_keeping(
    path: &Path,
    state: &ReplicationState,
    kept: Option<&ReplicationState>,
) -> anyhow::Result<()> {
    let failed = || format!("failed to write {}", path.display());
    let before = match kept {
        Some(kept) => Some(kept.encode()),
        None => match nova_engine::read_whole(path, MAX_STATE_BYTES) {
            Ok(before) => Some(before),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).with_context(failed),
        },
    };
    let temporary = path.with_extension("new");
    let mut in_place = false;
    let mut write = || -> io::Result<()> {
        let mut file = nova_engine::create_replacing(&temporary)?;
        file.write_all(&state.encode())?;
        nova_engine::durable::file(&file)?;
        fs::rename(&temporary, path)?;
        in_place = true;
        nova_engine::durable::step(path);
        nova_engine::durable::parent(path)
    };
    let Err(error) = write() else {
        return Ok(());
    };
    let error = anyhow::Error::from(error).context(failed());
    if !in_place {
        return Err(error);
    }
    let file = path.display();
    match put_back(path, before.as_deref()) {
        PutBack::Durably => {
            warn!(%file, error = format!("{error:#}"), "the earlier state of replication is back in place");
            Err(error
                .context("the earlier state is back in place, so it holds after a restart too"))
        }
        PutBack::NotDurably(again) => {
            warn!(
                %file,
                error = format!("{error:#}"),
                again = %again,
                "the earlier state of replication is back in place, but not durably"
            );
            Err(error.context(NotStored(format!(
                "the earlier state is back in place, so a restart reads it, but it isn't durable ({again}). It is \
                 written again every second until it is"
            ))))
        }
        PutBack::Not(again) => {
            warn!(
                %file,
                error = format!("{error:#}"),
                again = %again,
                "the earlier state of replication can't be put back, so it is written again every second until it is"
            );
            let why = format!(
                "{file} names another state than this server keeps, since the earlier state couldn't be put back \
                 after a change that failed ({again}). It is written again every second until that works"
            );
            Err(error.context(NotStored(why)))
        }
    }
}

/// Says that the file of the state of replication holds another state than the server keeps, or not durably.
#[derive(Debug)]
struct NotStored(String);

impl std::fmt::Display for NotStored {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Writes `bytes` to a new file and puts it in place of the one at `path`. Returns whether the new file was made
/// durable before, or an error if it isn't in place.
fn put_in_place(path: &Path, bytes: &[u8]) -> io::Result<io::Result<()>> {
    let temporary = path.with_extension("new");
    let mut file = nova_engine::create_replacing(&temporary)?;
    file.write_all(bytes)?;
    let durable = nova_engine::durable::file(&file);
    fs::rename(&temporary, path)?;
    Ok(durable)
}

/// The file of the state of replication that tests can't put back, as on a disk that fails writes.
#[cfg(test)]
pub(super) static PUT_BACK_FAILS: Mutex<Option<PathBuf>> = Mutex::new(None);

/// What became of the earlier state of replication after the new one was in place but couldn't be made durable.
enum PutBack {
    /// It is back in place, durably.
    Durably,
    /// It is back in place, but making it durable failed with this error.
    NotDurably(io::Error),
    /// It couldn't be put back, with this error.
    Not(io::Error),
}

/// Puts `before` back in place of the file at `path`, or removes the file if there was none. Puts it in place even if
/// making it durable fails first, so that at least a restart reads it.
fn put_back(path: &Path, before: Option<&[u8]>) -> PutBack {
    #[cfg(test)]
    if PUT_BACK_FAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_deref()
        == Some(path)
    {
        return PutBack::Not(io::Error::other("tests make putting back fail"));
    }
    let durable = match before {
        Some(before) => match put_in_place(path, before) {
            Ok(durable) => durable,
            Err(error) => return PutBack::Not(error),
        },
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) => return PutBack::Not(error),
        },
    };
    nova_engine::durable::step(path);
    match durable.and_then(|()| nova_engine::durable::parent(path)) {
        Ok(()) => PutBack::Durably,
        Err(error) => PutBack::NotDurably(error),
    }
}

/// How a replica connects to the primary in its state at a start, or why it can't. An address from `replica_of` is
/// refused with an error, since nothing is stored yet. One that the file has already is left there, and the replica
/// follows no primary until `REPLICA OF` names one.
fn follow_at_start(
    state: &ReplicationState,
    settings: &ReplicationSettings,
    is_stored: bool,
) -> anyhow::Result<(Option<nova_client::Options>, Option<String>)> {
    if state.role != Role::Replica {
        return Ok((None, None));
    }
    if !is_stored {
        let checked = client_options(&state.address, settings)
            .context("replica_of names the primary that this server follows")?;
        return Ok((Some(checked), None));
    }
    if let Err(error) = check_address(&state.address) {
        let failure = format!(
            "the address of the primary in {STATE_FILE_NAME} can't be followed: {error:#}. This replica follows no \
             primary until REPLICA OF names one"
        );
        warn!(%failure, "a replica can't follow its primary");
        return Ok((None, Some(failure)));
    }
    Ok((Some(client_options(&state.address, settings)?), None))
}

/// How a replica connects to its primary. Every address that it may follow comes here before it is stored.
fn client_options(
    address: &str,
    settings: &ReplicationSettings,
) -> anyhow::Result<nova_client::Options> {
    check_address(address)?;
    let mut options = nova_client::Options::new(address);
    if let Some(file) = &settings.primary_password_file {
        let password = crate::read_password(Some(file), Err(std::env::VarError::NotPresent))?;
        if let Some(password) = password {
            options = options.password(password.reveal());
        }
    }
    if let Some(user) = &settings.primary_user {
        options = options.user(user);
    }
    if settings.primary_tls {
        options = encrypt(options, settings.primary_tls_ca.as_deref())?;
    } else if !settings.primary_allow_unencrypted && !is_local(address) {
        bail!(
            "a replica sends its password and receives all data from {address}, which is another machine. Set \
             primary_tls, or primary_allow_unencrypted for a network that you trust"
        );
    }
    Ok(options)
}

#[cfg(feature = "tls")]
fn encrypt(
    options: nova_client::Options,
    ca: Option<&Path>,
) -> anyhow::Result<nova_client::Options> {
    let encryption = match ca {
        Some(file) => nova_client::Encryption::trusting(file)
            .with_context(|| format!("failed to read {}", file.display()))?,
        None => nova_client::Encryption::trusting_system()
            .context("failed to read the certificates of the system")?,
    };
    Ok(options.encryption(encryption))
}

#[cfg(not(feature = "tls"))]
fn encrypt(
    _options: nova_client::Options,
    _ca: Option<&Path>,
) -> anyhow::Result<nova_client::Options> {
    bail!("primary_tls needs a build with the feature `tls`")
}

/// Refuses an address that no primary can have, and that would change what `INFO`, `REPLICA`, and the log show: one
/// with an empty host, control characters, white space, or `=`, or without a port. Any other host counts, also the name
/// of a container with underscores, or an IPv6 address in brackets with a zone.
fn check_address(address: &str) -> anyhow::Result<()> {
    let is_bad =
        |character: char| character.is_control() || character.is_whitespace() || character == '=';
    let why = if let Some(bad) = address.chars().find(|&character| is_bad(character)) {
        if bad == '=' {
            "it has =".to_owned()
        } else if bad.is_control() {
            "it has a control character".to_owned()
        } else {
            "it has white space".to_owned()
        }
    } else {
        match address.rsplit_once(':') {
            None => "it has no port".to_owned(),
            Some((host, _)) if host.is_empty() || host == "[]" => "its host is empty".to_owned(),
            Some((_, port)) if port.parse::<u16>().is_err() => {
                format!("its port {port} isn't a number up to 65535")
            }
            Some(_) => return Ok(()),
        }
    };
    let shown = crate::commands::one_line(address.to_owned());
    bail!(
        "\"{shown}\" can't be the address of a primary, since {why}. An address is a host and a port, such as \
         10.0.0.5:7422"
    )
}

/// Whether an address is on this machine.
fn is_local(address: &str) -> bool {
    let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What a replica knows about its primary and its connection.
#[derive(Clone, Debug, Default)]
pub struct Following {
    /// What the primary said last.
    pub primary: Option<StreamState>,
    /// Why the replica isn't following, if it isn't.
    pub failure: Option<String>,
    /// A change of the primary that the replica refused, until it stored one after it.
    pub refused: Option<refused::Refused>,
    /// The newest file in `replaced` with points that a copy from the primary lacked, and what it holds, once known.
    pub lacked: Option<(String, String)>,
    /// The last time that the replica set its changes aside because the primary refused it with `DIVERGED`.
    pub diverged: Option<diverged::Diverged>,
    /// Whether a connection is open.
    pub connected: bool,
    /// Set while a copy from the primary waits for room on the disk.
    pub room: Option<copy::NoRoom>,
    /// When the primary reached which position, by its clock.
    lag: lag::Lag,
    /// When the primary said something last, by [`clock::steady_ms`], which goes on while the system is suspended. A
    /// replica tells the voters how long ago that was, as it asks for votes.
    heard_at: Option<u64>,
    /// Since when, by [`clock::steady_ms`], the replica has had no connection, or a failure. Only following the stream
    /// again ends it: a copy that begins and then fails for lack of room doesn't.
    stopped_at: Option<u64>,
}

impl Following {
    /// Notes when the replica stopped following, after a change of its state.
    fn note_stop(&mut self) {
        if !self.connected || self.failure.is_some() {
            self.stopped_at.get_or_insert_with(clock::steady_ms);
        }
    }
}

/// A replica that is connected to this primary.
#[derive(Clone, Debug)]
pub struct Connected {
    pub server: ServerId,
    pub name: String,
    /// Everything up to this position is on its disk.
    pub confirmed: Position,
    /// How many milliseconds it is behind.
    pub behind_ms: u64,
}

/// The primary that a replica gets a copy from, or set its changes aside for: what a person who promotes it with its
/// old data loses.
#[derive(Clone, Debug)]
struct CopyingFrom {
    address: String,
    /// Its history, as it said when the two split or when its copy began.
    terms: Terms,
    /// Where its copy ends, and when that copy began, by this server's clock.
    copy: Option<(Position, i64)>,
}

/// The replication state, and what readiness reads of it without waiting: the lock is held while the state is written
/// to disk, which can hang.
struct StateCell {
    state: Mutex<ReplicationState>,
    /// The role, whether there is a stream, and the number of the last term, as they were when the lock was last
    /// released. Changes are stored while the lock is held, so these say what is stored, and the voter reads them
    /// without waiting for the disk.
    role: AtomicU8,
    has_stream: AtomicBool,
    term: AtomicU64,
    /// Wakes those that wait for the server to know its stream, once it does.
    stream_known: Notify,
}

impl StateCell {
    fn new(state: ReplicationState) -> Self {
        Self {
            role: AtomicU8::new(state.role.to_byte()),
            has_stream: AtomicBool::new(!state.stream.is_none()),
            term: AtomicU64::new(state.terms.last().number),
            stream_known: Notify::new(),
            state: Mutex::new(state),
        }
    }
}

/// The locked replication state. What changed shows without the lock once this is dropped.
struct StateGuard<'a> {
    state: MutexGuard<'a, ReplicationState>,
    cell: &'a StateCell,
}

impl std::ops::Deref for StateGuard<'_> {
    type Target = ReplicationState;

    fn deref(&self) -> &ReplicationState {
        &self.state
    }
}

impl std::ops::DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut ReplicationState {
        &mut self.state
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        let cell = self.cell;
        // The term first: whoever reads the new role reads its term too.
        cell.term
            .store(self.state.terms.last().number, Ordering::Release);
        cell.role
            .store(self.state.role.to_byte(), Ordering::Release);
        let has_stream = !self.state.stream.is_none();
        if !cell.has_stream.swap(has_stream, Ordering::AcqRel) && has_stream {
            cell.stream_known.notify_waiters();
        }
    }
}

/// What every connection and task of replication shares.
/// A handover that began in this process.
#[derive(Clone, Copy, Debug)]
pub(super) struct RunningHandover {
    pub began: Instant,
    /// Whether the replica that takes over is still connected. A handover that `REPLICA OF` began has none.
    pub connected: bool,
}

pub struct Hub {
    /// The primary that the settings name. After the first start, the stored role counts.
    replica_of: Option<String>,
    engine: SharedEngine,
    path: PathBuf,
    state: StateCell,
    keep_log_bytes: u64,
    /// Set while clients may not change anything. Checked for each request, so it isn't behind a lock.
    read_only: AtomicBool,
    /// Changes whenever more changes may be durable.
    durable: watch::Sender<()>,
    slots: Arc<Semaphore>,
    replicas: Mutex<Vec<Connected>>,
    following: Mutex<Following>,
    /// How this replica connects to its primary. Automatic failover can point it at another one.
    follow: Mutex<Option<nova_client::Options>>,
    /// Counts the times that failover pointed this replica at another primary, which ends its connection.
    retarget: watch::Sender<u64>,
    name: String,
    /// Where the last copy from the primary ended, if this replica's data began with one.
    copied: Option<copy::About>,
    /// Becomes true once a copy from the primary is complete, and the server has to start again to put it in place.
    copy_ready: watch::Sender<bool>,
    /// Set once someone asked the server to stop. A copy that completes after that doesn't make it start again.
    stop_asked: AtomicBool,
    /// How far behind a replica may be and still be ready.
    max_lag_ms: Option<u64>,
    /// What the logs that are kept for replicas take, as last measured. Measuring reads a directory.
    kept_bytes: AtomicU64,
    /// Hands `REPLICA PROMOTE` to the task that follows the primary.
    promotions: mpsc::Sender<promote::Promotion>,
    /// What that task takes when it starts.
    promotion_requests: Mutex<Option<mpsc::Receiver<promote::Promotion>>>,
    /// Automatic failover, if it is on.
    voting: Option<failover::Voting>,
    /// How to follow another primary, for `REPLICA OF`.
    connect: Connect,
    /// Set once this replica's own changes were set aside, until it has a new copy.
    wants_copy: AtomicBool,
    /// Whether this replica asks for a copy because a segment can't be read, and when it may ask again.
    lost_copy: Mutex<lost::LostCopy>,
    /// The copies in a row that failed their check at a start, and when this replica joins its primary again.
    bad_copies: bad_copy::BadCopies,
    /// How far a copy from the primary that comes now is.
    copy_progress: copy::Progress,
    /// Closed while a person promotes this replica with its old data: a copy from the primary that completes meanwhile
    /// isn't put in place. Whoever renames the copy or makes the server the primary holds it.
    copy_gate: Mutex<bool>,
    /// Wakes a copy that waits for the gate.
    copy_gate_opened: Condvar,
    /// What this replica knows of the primary that it gets a copy from, for what a promotion with its old data lacks.
    copying_from: Mutex<Option<CopyingFrom>>,
    /// Where promotions by the voters are recorded. Commands of clients are recorded by their connections.
    audit: OnceLock<Arc<Audit>>,
    /// Held by whoever writes a copy, so that a copy that begins after a promotion failed waits for the one before.
    copy_writer: Mutex<()>,
    /// Held while the file that asks for a copy is written or deleted, so that nobody drops another's names.
    copy_mark: Mutex<()>,
    /// The term of the takeover and the primary that the voters chose then, which this server follows by itself once it
    /// was replaced. The same server can take over again in a later term.
    rejoin_to: watch::Sender<Option<(u64, String)>>,
    /// Why this replaced server can't follow that primary yet, and when it tries again.
    rejoin_failing: Mutex<Option<rejoin::Failing>>,
    /// The handover that runs in this process, if one does. A server that started as handing over has none: what it
    /// waits for is in its state.
    handover: Mutex<Option<RunningHandover>>,
    /// What `SUCCESSOR` brought in this process, as caller and as the one called.
    successor: SuccessorNotes,
    /// Where tests hold a copy that is being written: 1 before it is renamed, 2 after, 3 at its first part, 6 before it
    /// begins.
    #[cfg(test)]
    pub(super) copy_held_at: std::sync::atomic::AtomicU8,
    /// Where the copy that tests hold has arrived.
    #[cfg(test)]
    pub(super) copy_reached: std::sync::atomic::AtomicU8,
    /// After which step tests make a promotion with the old data end, as if the server crashed there.
    #[cfg(test)]
    pub(super) promotion_crashes_after: std::sync::atomic::AtomicU8,
    /// How tests make this replica fail to store what its primary sends: 1 refuses it, 2 fails to store it.
    #[cfg(test)]
    pub(super) store_fails: std::sync::atomic::AtomicU8,
    /// The newest kind of record that this server says it can store, which tests lower to be an older build.
    #[cfg(test)]
    pub(super) newest_record: std::sync::atomic::AtomicU8,
    /// Whether tests keep this replica from storing what its primary sends, as a disk that is slow.
    #[cfg(test)]
    pub(super) store_paused: AtomicBool,
    /// How many milliseconds tests make each store take, as a slow disk.
    #[cfg(test)]
    pub(super) store_delay_ms: std::sync::atomic::AtomicU64,
    /// Whether tests keep this replica from reaching its primary, as a broken link.
    #[cfg(test)]
    pub(super) cut_from_primary: AtomicBool,
    /// What tests change on this server, or read from it: the versions that it speaks, and the steps of a handover.
    #[cfg(test)]
    pub(super) test: TestHooks,
    /// Whether tests make promotions fail.
    #[cfg(test)]
    pub(super) promotion_fails: AtomicBool,
    /// Whether tests make writing a copy fail, as a disk that is full.
    #[cfg(test)]
    pub(super) copy_disk_full: AtomicBool,
    /// How many bytes tests say the disk has free, instead of the system.
    #[cfg(test)]
    pub(super) free_bytes: std::sync::Mutex<Option<u64>>,
    /// Whether a trial of what taking over needs runs, so that no other begins meanwhile on the same file.
    pub(super) trial_running: AtomicBool,
    /// Why `REPLICATION` doesn't hold the state that this server keeps durably, if it doesn't: it couldn't be put back,
    /// or not durably, after a change that failed. It is written again every second until that works.
    unstored: Mutex<Option<String>>,
    /// Whether tests keep a replaced server from following the new primary by itself, which most tests of a replaced
    /// server need. It is true by default in tests: a replaced server then stays replaced, whatever the voters chose. A
    /// test of what a replaced server does by itself releases it with `let_rejoin` in the tests, as servers outside of
    /// tests always are.
    #[cfg(test)]
    pub(super) rejoin_held: AtomicBool,
    /// Whether tests make setting changes aside for a rejoin fail, as a disk that is full.
    #[cfg(test)]
    pub(super) aside_disk_full: AtomicBool,
    /// After which step tests make setting changes aside for a rejoin end, as if the server crashed there: 1 once the
    /// file is written, 2 once the file asking for a copy is.
    #[cfg(test)]
    pub(super) rejoin_crashes_after: std::sync::atomic::AtomicU8,
    /// How often a handover ended without the replica taking over, for tests.
    #[cfg(test)]
    pub(super) handovers_failed: AtomicU64,
}

impl Hub {
    /// Starts replication for an engine that was opened with [`Prepared::set_options`].
    #[expect(clippy::too_many_lines, reason = "it sets every field of the hub")]
    pub fn start(prepared: Prepared, engine: &SharedEngine) -> Arc<Self> {
        let Prepared {
            path,
            state,
            keep_log_bytes,
            follow,
            name,
            copied,
            had_data: _,
            max_lag_ms,
            failover,
            connect,
            wants_copy,
            replica_of,
            unusable_address,
            lost_copy,
            bad_copies,
        } = prepared;
        let (promotions, promotion_requests) = mpsc::channel(1);
        let hub = Arc::new(Self {
            engine: Arc::clone(engine),
            path,
            read_only: AtomicBool::new(!state.role.accepts_writes()),
            state: StateCell::new(state),
            keep_log_bytes,
            durable: watch::channel(()).0,
            slots: Arc::new(Semaphore::new(MAX_REPLICAS)),
            replicas: Mutex::default(),
            following: Mutex::new(Following {
                failure: unusable_address,
                ..Following::default()
            }),
            follow: Mutex::new(follow),
            retarget: watch::Sender::new(0),
            name,
            copied,
            copy_ready: watch::Sender::new(false),
            stop_asked: AtomicBool::new(false),
            max_lag_ms,
            kept_bytes: AtomicU64::new(0),
            promotions,
            promotion_requests: Mutex::new(Some(promotion_requests)),
            voting: failover.map(failover::Voting::new),
            connect,
            wants_copy: AtomicBool::new(wants_copy),
            replica_of,
            lost_copy: Mutex::new(lost_copy),
            bad_copies,
            copy_progress: copy::Progress::default(),
            copy_gate: Mutex::new(false),
            copy_gate_opened: Condvar::new(),
            copying_from: Mutex::default(),
            audit: OnceLock::new(),
            copy_writer: Mutex::default(),
            copy_mark: Mutex::default(),
            rejoin_to: watch::Sender::new(None),
            rejoin_failing: Mutex::default(),
            handover: Mutex::default(),
            successor: SuccessorNotes::default(),
            #[cfg(test)]
            copy_held_at: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            copy_reached: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            promotion_crashes_after: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            store_paused: AtomicBool::new(false),
            #[cfg(test)]
            store_fails: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            newest_record: std::sync::atomic::AtomicU8::new(NEWEST_RECORD),
            #[cfg(test)]
            store_delay_ms: std::sync::atomic::AtomicU64::new(0),
            #[cfg(test)]
            cut_from_primary: AtomicBool::new(false),
            #[cfg(test)]
            test: TestHooks::default(),
            #[cfg(test)]
            promotion_fails: AtomicBool::new(false),
            #[cfg(test)]
            copy_disk_full: AtomicBool::new(false),
            #[cfg(test)]
            free_bytes: std::sync::Mutex::new(None),
            trial_running: AtomicBool::new(false),
            unstored: Mutex::new(None),
            #[cfg(test)]
            rejoin_held: AtomicBool::new(true),
            #[cfg(test)]
            aside_disk_full: AtomicBool::new(false),
            #[cfg(test)]
            rejoin_crashes_after: std::sync::atomic::AtomicU8::new(0),
            #[cfg(test)]
            handovers_failed: AtomicU64::new(0),
        });
        hub.hear_of_durable_changes();
        info!(
            role = hub.role().name(),
            position = engine.replication_position(),
            "replication is on"
        );
        hub
    }

    /// Has the engine tell the tasks of replicas when more changes may be durable.
    fn hear_of_durable_changes(self: &Arc<Self>) {
        let notified = Arc::downgrade(self);
        self.engine.on_durable_changes(Box::new(move || {
            if let Some(hub) = notified.upgrade() {
                hub.durable.send_replace(());
            }
        }));
    }

    fn lock_state(&self) -> StateGuard<'_> {
        StateGuard {
            state: self
                .state
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            cell: &self.state,
        }
    }

    fn lock_replicas(&self) -> MutexGuard<'_, Vec<Connected>> {
        self.replicas.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_gate(&self) -> MutexGuard<'_, bool> {
        self.copy_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_copying_from(&self) -> MutexGuard<'_, Option<CopyingFrom>> {
        self.copying_from
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_following(&self) -> MutexGuard<'_, Following> {
        self.following
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the data directory.
    fn directory(&self) -> &Path {
        self.path.parent().unwrap_or_else(|| Path::new("."))
    }

    fn copy_is_ready(&self) {
        report::count_copy();
        self.copy_ready.send_replace(true);
    }

    fn set_read_only(&self, is_read_only: bool) {
        self.read_only.store(is_read_only, Ordering::Relaxed);
    }

    /// Takes what `REPLICA PROMOTE` sends to the task that follows the primary. Only that task can.
    fn take_promotions(&self) -> Option<mpsc::Receiver<promote::Promotion>> {
        self.promotion_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Returns how many milliseconds this replica was behind its primary when it last heard from it, if it did.
    fn lag_at_last_contact_ms(&self) -> Option<u64> {
        let own = Position::new(self.engine.replication_position().unwrap_or(0));
        let mut following = self.lock_following();
        following.primary.as_ref()?;
        Some(following.lag.behind_ms(own, 0))
    }

    /// Returns how old this server's data may be, for the voters to judge against `limit_ms`, as it asks for votes. Only
    /// a replica has an age: a server that hands over has every change that it confirmed, and what it heard as a
    /// replica, before it was promoted, says nothing about that. A replica that heard from no primary since it started
    /// doesn't know its age.
    fn age(&self, limit_ms: u64) -> Age {
        if self.role() != Role::Replica {
            return Age::NotReplica;
        }
        let own = Position::new(self.engine.replication_position().unwrap_or(0));
        let mut following = self.lock_following();
        let (Some(_), Some(heard_at)) = (following.primary.as_ref(), following.heard_at) else {
            return Age::Unknown;
        };
        let since = clock::since_ms(heard_at);
        Age::Known(DataAge {
            lag_ms: following.lag.behind_ms(own, 0),
            since_contact_ms: since.saturating_sub(STATE_GAP_MS),
            limit_ms,
        })
    }

    /// Returns how this replica connects to its primary now.
    fn follow_options(&self) -> Option<nova_client::Options> {
        self.follow
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Points this replica at the primary that the voters chose, at `address`. The connection to the old one ends.
    /// Writes a file, so it runs on a thread for blocking work.
    fn retarget(&self, address: &str, options: nova_client::Options) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        if state.role != Role::Replica {
            return Ok(());
        }
        let mut following = state.clone();
        address.clone_into(&mut following.address);
        self.store_state(&following, &state)?;
        *state = following;
        drop(state);
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = Some(options);
        self.retarget.send_modify(|count| *count += 1);
        info!(
            primary = address,
            "the voters chose another primary, so this replica follows it"
        );
        Ok(())
    }

    /// Returns whether automatic failover chooses the primary, so that people don't promote replicas.
    fn failover_promotes(&self) -> bool {
        self.voting.as_ref().is_some_and(failover::Voting::promotes)
    }

    /// Asks the voters to elect this replica, and returns the term that they chose.
    ///
    /// # Errors
    ///
    /// Says why they didn't.
    pub(super) async fn stand(
        &self,
        force: bool,
    ) -> Result<(u64, nova_replication::TermId), Refusal> {
        match &self.voting {
            Some(voting) => voting.stand(force).await,
            None => Err(Refusal::new("PROMOTE_FAILED", "failover is off")),
        }
    }

    /// Turns failover off for good on this server, for `REPLICA PROMOTE ALONE`. Returns `false` if it was off already.
    ///
    /// # Errors
    ///
    /// Says why it can't.
    pub(super) async fn turn_failover_off(self: &Arc<Self>) -> Result<bool, Refusal> {
        if self.voting.is_none() {
            return Ok(false);
        }
        let hub = Arc::clone(self);
        let turned = tokio::task::spawn_blocking(move || {
            hub.voting
                .as_ref()
                .map_or(Ok(false), failover::Voting::turn_off)
        })
        .await
        .map_err(|error| anyhow::anyhow!(error))
        .and_then(|result| result);
        turned.map_err(|error| {
            warn!(error = format!("{error:#}"), "can't turn failover off");
            Refusal::new("PROMOTE_FAILED", format!("{error:#}"))
        })
    }

    /// Notes a step of a handover with the time, for tests.
    #[cfg_attr(
        not(test),
        expect(
            unused_variables,
            clippy::unused_self,
            reason = "only tests note steps"
        )
    )]
    pub(super) fn note_step(&self, step: impl FnOnce() -> String) {
        #[cfg(test)]
        self.test
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((std::time::Instant::now(), step()));
    }

    /// Gives up the lease of this primary, if it holds one, so that the voters needn't wait for it.
    pub(super) fn release_lease(&self) {
        if let Some(voting) = &self.voting {
            voting.release();
        }
    }

    /// Asks to be the primary again after giving up the lease for a handover that nobody finished.
    pub(super) fn resume_lease(&self) {
        if let Some(voting) = &self.voting {
            voting.resume();
        }
    }

    /// Refuses a write unless this primary holds a lease from the voters, if failover needs one. Checked without a
    /// lock, when a write arrives and when it is confirmed.
    #[must_use]
    pub fn lease_refusal(&self) -> Option<Refusal> {
        self.voting.as_ref()?.lease_refusal()
    }

    /// Returns whether this server only votes, and has no data.
    #[must_use]
    pub fn is_witness(&self) -> bool {
        self.role() == Role::Witness
    }

    /// Lets another voter in with `VOTE`, if failover is on.
    ///
    /// # Errors
    ///
    /// Says why it can't.
    pub fn admit_voter(&self, lowest: u32, highest: u32, place: usize) -> Result<usize, Refusal> {
        match &self.voting {
            Some(voting) => voting.admit(lowest, highest, place),
            None => Err(Refusal::new(
                "FAILOVER_OFF",
                "the setting failover isn't on for this server",
            )),
        }
    }

    /// Returns whether a copy from the primary waits to be put in place, which the server does when it starts again.
    #[must_use]
    pub fn has_copy(&self) -> bool {
        *self.copy_ready.borrow()
    }

    /// Returns whether the server starts again to put a copy in place: a copy is complete, and nobody asked the server
    /// to stop. A copy that completes while it stops goes in place at the next start of the process.
    #[must_use]
    pub fn starts_again(&self) -> bool {
        self.has_copy() && !self.stop_asked.load(Ordering::Relaxed)
    }

    /// Notes that someone asked the server to stop.
    pub(crate) fn note_stop(&self) {
        self.stop_asked.store(true, Ordering::Relaxed);
    }

    /// Returns whether this replica lacks data that it can follow from: it has none yet, waits for a copy to be put in
    /// place, or set its own changes aside and waits for a new copy. Such a replica can't be promoted or stand.
    #[must_use]
    pub fn lacks_data(&self) -> bool {
        !self.state.has_stream.load(Ordering::Acquire)
            || self.has_copy()
            || self.wants_copy.load(Ordering::Relaxed)
    }

    /// Returns what completes once the server learns its stream, from its first copy or from the first changes of its
    /// primary. Only those that wait already are woken, so it has to be created, and enabled, before the state is read.
    pub(crate) fn stream_known(&self) -> Notified<'_> {
        self.state.stream_known.notified()
    }

    /// Waits until a copy from the primary waits to be put in place.
    pub async fn wait_for_copy(&self) {
        let mut ready = self.copy_ready.subscribe();
        let _ = ready.wait_for(|ready| *ready).await;
    }

    /// Returns the role of this server. This never waits, also while the state is written.
    pub fn role(&self) -> Role {
        // Only bytes of roles are stored there.
        Role::from_byte(self.state.role.load(Ordering::Acquire)).unwrap_or(Role::Off)
    }

    /// Returns the number of the last term, as stored, without waiting for the lock, which is held while the state is
    /// written to the disk.
    fn last_term(&self) -> u64 {
        self.state.term.load(Ordering::Acquire)
    }

    /// Returns the replicas that are connected.
    pub fn replicas(&self) -> Vec<Connected> {
        self.lock_replicas().clone()
    }

    /// Returns what a replica knows about its primary.
    pub fn following(&self) -> Following {
        self.lock_following().clone()
    }

    /// Returns the copies in a row that failed their check, and when this replica joins its primary for a new one, while
    /// it waits for that.
    pub fn bad_copies_waiting(&self) -> Option<(bad_copy::BadCopies, u64)> {
        let next = self.bad_copies.next_try_ms(refused::now_ms())?;
        Some((self.bad_copies.clone(), next))
    }

    /// Returns the address of the primary that this replica follows.
    pub fn primary_address(&self) -> String {
        self.lock_state().address.clone()
    }

    /// Decides about a replica that wants to follow this server, which handed over and waits: the replica that asked to
    /// take over ends the handover if it never took over, and anyone else is refused with what the server waits for.
    /// Writes a file, so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Fails when the state of replication can't be stored.
    pub(super) fn resume_for(&self, join: &JoinRequest) -> anyhow::Result<Result<(), String>> {
        if self.role() != Role::HandingOver {
            return Ok(Ok(()));
        }
        if !self.is_taker_back(join) {
            return Ok(Err(self.waits_for_text()));
        }
        self.end_handover()?;
        info!(
            replica = join.name,
            "the replica that this server handed over to follows again in the same term, so it didn't take over"
        );
        Ok(Ok(()))
    }

    /// Returns whether a replica's `JOIN` shows that this server, which handed over to it and waits, can go on as the
    /// primary: it is that replica, and it follows again with its last change in this server's term or an earlier one,
    /// so it never wrote in a term of its own. A replica that took over doesn't follow this server anymore.
    fn is_taker_back(&self, join: &JoinRequest) -> bool {
        let state = self.lock_state();
        let term = state.terms.last();
        let in_term = join.last.is_some_and(|last| {
            last.term < term.number || last.term == term.number && last.term_id == term.id
        });
        state.role == Role::HandingOver
            && !self.failover_promotes()
            && self.handover_running().is_none()
            && join.stream == state.stream
            && in_term
            && state
                .handing_over_to
                .as_ref()
                .is_some_and(|taker| taker.server == join.server)
    }

    /// What a server that handed over and waits answers other replicas, and why.
    fn waits_for_text(&self) -> String {
        let state = self.lock_state();
        let name = state
            .handing_over_to
            .as_ref()
            .map_or("a replica", |taker| taker.name.as_str());
        format!(
            "this server handed over to {name} and waits for it: it goes on only once that replica follows again in \
             term {}, or a successor calls",
            state.terms.last().number
        )
    }

    /// Returns the primary that this one followed before it took over, while that one may not know: until it answered
    /// `SUCCESSOR`. The voters tell it instead if they promote. Waits for the lock, so it runs on a thread for blocking
    /// work.
    fn predecessor(&self) -> Option<successor::Predecessor> {
        #[cfg(test)]
        if self.test.announce_held.load(Ordering::Relaxed) {
            return None;
        }
        if self.role() != Role::Primary || self.failover_promotes() {
            return None;
        }
        let state = self.lock_state();
        (state.role == Role::Primary && !state.address.is_empty()).then(|| successor::Predecessor {
            term: state.terms.last().number,
            address: state.address.clone(),
            stream: state.stream,
            terms: state.terms.clone(),
        })
    }

    /// Forgets the address of the old primary once it knows that this server took over in `term`. Writes a file, so it
    /// runs on a thread for blocking work.
    fn forget_predecessor(&self, term: u64) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        if state.role != Role::Primary
            || state.terms.last().number != term
            || state.address.is_empty()
        {
            return Ok(());
        }
        let mut forgot = state.clone();
        forgot.address.clear();
        self.store_state(&forgot, &state)?;
        *state = forgot;
        Ok(())
    }

    /// Notes what this new primary learned of the old one that it calls, or that there is nothing to say.
    fn note_old_primary(&self, old: Option<OldPrimary>) {
        *self
            .successor
            .old_primary
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = old;
    }

    /// Returns what this new primary learned of the old one, while it is the primary.
    fn old_primary(&self) -> Option<OldPrimary> {
        if self.role() != Role::Primary {
            return None;
        }
        self.successor
            .old_primary
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Stores `state` as the state of replication. If that fails once its file is in place, puts `kept`, the state that
    /// this server keeps, back in place, and notes unless that is durable, which [`Self::store_again`] then mends.
    ///
    /// # Errors
    ///
    /// Fails when `state` can't be stored for good.
    fn store_state(&self, state: &ReplicationState, kept: &ReplicationState) -> anyhow::Result<()> {
        let stored = save_keeping(&self.path, state, Some(kept));
        let mut unstored = self.unstored.lock().unwrap_or_else(PoisonError::into_inner);
        match &stored {
            Ok(()) => *unstored = None,
            Err(error) => {
                if let Some(NotStored(why)) = error.downcast_ref::<NotStored>() {
                    *unstored = Some(why.clone());
                }
            }
        }
        stored
    }

    /// Writes the state that this server keeps again if `REPLICATION` holds another one, as after a change that failed
    /// and couldn't be put back. Writes a file, so it runs on a thread for blocking work.
    pub(super) fn store_again(&self) {
        if self
            .unstored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
        {
            return;
        }
        let state = self.lock_state();
        if let Err(error) = self.store_state(&state, &state) {
            debug!(
                error = format!("{error:#}"),
                "can't write the state of replication again yet"
            );
        } else {
            info!("the state of replication is stored again as this server keeps it");
        }
    }

    /// Returns why `REPLICATION` holds another state than this server keeps, if it does.
    pub fn unstored(&self) -> Option<String> {
        self.unstored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the address of the old primary that still accepts writes beside this one, if it said so.
    pub fn old_primary_writes(&self) -> Option<String> {
        match self.old_primary()? {
            OldPrimary::Writes(address) => Some(address),
            OldPrimary::Unknown { .. } => None,
        }
    }

    /// Returns the address of the old primary of which it isn't known whether it accepts writes, and why.
    pub fn old_primary_unknown(&self) -> Option<(String, String)> {
        match self.old_primary()? {
            OldPrimary::Unknown { address, why } => Some((address, why)),
            OldPrimary::Writes(_) => None,
        }
    }

    /// Notes that a handover began in this process, or that none runs anymore.
    fn note_handover(&self, handover: Option<RunningHandover>) {
        *self.handover.lock().unwrap_or_else(PoisonError::into_inner) = handover;
    }

    /// Notes that the connection of the replica that takes over ended. The handover still counts as running until the
    /// replica's time to take over is up.
    fn note_handover_disconnected(&self) {
        let mut handover = self.handover.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(running) = handover.as_mut() {
            running.connected = false;
        }
    }

    /// Returns how long the handover that runs in this process can still take, or `None` if none runs: none began
    /// since the start, or its replica's connection ended and its time to take over is up.
    pub fn handover_running(&self) -> Option<Duration> {
        let handover = self.handover.lock().unwrap_or_else(PoisonError::into_inner);
        let running = handover.as_ref()?;
        let left = promote::TAKE_OVER_TIME.saturating_sub(running.began.elapsed());
        (running.connected || !left.is_zero()).then(|| left.max(Duration::from_secs(1)))
    }

    /// Refuses a request that would change data, unless this server may.
    pub fn refuse_changes(&self) -> Option<Refusal> {
        if !self.read_only.load(Ordering::Relaxed) {
            return self.lease_refusal();
        }
        let state = self.lock_state();
        Some(match state.role {
            Role::Replica if state.address.is_empty() => Refusal::new(
                "READ_ONLY",
                "this server is a replica, and follows no primary for now",
            ),
            Role::Replica => Refusal::new(
                "READ_ONLY",
                format!("this server is a replica; write to {}", state.address),
            ),
            Role::Replaced => Refusal::new(
                "REPLACED",
                format!(
                    "another server took over: the replica {}. This one accepts no writes",
                    state.address
                ),
            ),
            role => Refusal::new(
                "READ_ONLY",
                format!("this server is {}, and accepts no writes", role.name()),
            ),
        })
    }

    /// Takes the place of a replica that wants to connect.
    ///
    /// # Errors
    ///
    /// Says why it can't: the versions differ, this server isn't the primary, or all places are taken. Otherwise returns
    /// the place and the version in which both sides send.
    pub fn admit(&self, lowest: u32, highest: u32) -> Result<(OwnedSemaphorePermit, u32), Refusal> {
        let (own_lowest, own_highest) = self.versions();
        let version = highest.min(own_highest);
        if version < lowest.max(own_lowest) {
            return Err(Refusal::new(
                "REPLICATION_VERSION",
                format!(
                    "the replica speaks {} of replication, and this primary {}. Upgrade the {}",
                    versions_text(lowest, highest),
                    versions_text(own_lowest, own_highest),
                    if highest < own_lowest {
                        "replica"
                    } else {
                        "primary"
                    }
                ),
            ));
        }
        let state = self.lock_state();
        if version < FAR_TERMS_VERSION && state.terms.rise_far() {
            return Err(Refusal::new(
                "REPLICATION_VERSION",
                format!(
                    "the replica speaks {} of replication, and the terms of this primary rose by more than {} at once, \
                     after elections that nobody won, which only version {FAR_TERMS_VERSION} and later can send. \
                     Upgrade the replica",
                    versions_text(lowest, highest),
                    nova_replication::MAX_TERM_JUMP,
                ),
            ));
        }
        // A server that handed over and waits lets replicas in, so that the one it waited for can say that it didn't
        // take over, and a new primary that it took over. Their first message decides.
        let waits = state.role == Role::HandingOver
            && !self.failover_promotes()
            && self.handover_running().is_none();
        if state.role != Role::Primary && !waits {
            let message = if state.address.is_empty() {
                format!("this server is {}", state.role.name())
            } else {
                format!(
                    "this server is {}; connect to {}",
                    state.role.name(),
                    state.address
                )
            };
            return Err(Refusal::new("NOT_PRIMARY", message));
        }
        drop(state);
        let place = Arc::clone(&self.slots).try_acquire_owned().map_err(|_| {
            Refusal::new(
                "TOO_MANY_REPLICAS",
                format!("{MAX_REPLICAS} replicas are connected already"),
            )
        })?;
        Ok((place, version))
    }

    /// The lowest and the highest version of the protocol that this server speaks.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "tests make a server speak others")
    )]
    fn versions(&self) -> (u32, u32) {
        #[cfg(test)]
        if let Some(speaks) = *self
            .test
            .speaks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return (speaks.lowest, speaks.highest);
        }
        (LOWEST_VERSION, VERSION)
    }

    /// Decides how a replica that joins goes on. Reads logs, so it runs on a thread for blocking work.
    async fn decide(self: &Arc<Self>, join: JoinRequest) -> anyhow::Result<Answer> {
        let hub = Arc::clone(self);
        tokio::task::spawn_blocking(move || hub.decide_now(&join)).await?
    }

    fn decide_now(&self, join: &JoinRequest) -> anyhow::Result<Answer> {
        // Before anything else, also before a copy: it couldn't read the logs or segments that it would get.
        if join.newest_record < self.newest_record() {
            return Ok(Answer::Refuse(nova_replication::Refusal::TooOld));
        }
        let (stream, terms) = {
            let state = self.lock_state();
            (state.stream, state.terms.clone())
        };
        let engine = &self.engine;
        let end = Position::new(engine.durable_position()?.unwrap_or(0));
        let after = join.last.map_or(Position::ZERO, |last| last.position);
        let can_send = after <= end && engine.find_change(after.get())?.is_some();
        let decision = decide_join(stream, &terms, end, can_send.then_some(after), join);
        Ok(match decision {
            Decision::Continue { after, check } => {
                // The terms agree already. The checksum is a second check, which needs the change on both sides: a
                // replica sends 0 when it doesn't know its last change, and a primary doesn't have it if it couldn't be
                // noted before its log was deleted. It goes on then, since a copy would delete changes that only the
                // replica has, if there are any.
                let lacks_checksum = match check {
                    None => None,
                    Some(0) => Some(Lacks::Replica),
                    Some(sent) => match self.checksum_of(stream, after.get())? {
                        None => Some(Lacks::Primary),
                        Some(own) if own == sent => None,
                        Some(_) => {
                            return Ok(Answer::Refuse(nova_replication::Refusal::Diverged));
                        }
                    },
                };
                Answer::Continue {
                    stream,
                    terms,
                    after,
                    lacks_checksum,
                }
            }
            Decision::Copy => Answer::Copy,
            Decision::Refuse(refusal) => Answer::Refuse(refusal),
        })
    }

    /// Notes a replica that follows from now on, until the returned guard is dropped.
    fn connect(self: &Arc<Self>, server: ServerId, name: String, after: Position) -> Listed {
        self.lock_replicas().push(Connected {
            server,
            name,
            confirmed: after,
            behind_ms: 0,
        });
        Listed {
            hub: Arc::clone(self),
            server,
        }
    }

    fn confirm(&self, server: ServerId, position: Position, behind_ms: u64) {
        let mut replicas = self.lock_replicas();
        if let Some(replica) = replicas.iter_mut().find(|replica| replica.server == server) {
            replica.confirmed = replica.confirmed.max(position);
            replica.behind_ms = behind_ms;
        }
    }

    #[allow(clippy::unused_self, reason = "tests lower it on the hub")]
    fn newest_record(&self) -> u8 {
        #[cfg(test)]
        return self.newest_record.load(Ordering::Relaxed);
        #[cfg(not(test))]
        NEWEST_RECORD
    }

    /// Returns the checksum of the change at a position, if this server knows it: from its logs, from the note of the last
    /// change that it deleted, or from the copy that its data began with, whose last change is in none of its logs.
    fn checksum_of(&self, stream: StreamId, position: u64) -> anyhow::Result<Option<u32>> {
        let copied = || {
            let copied = self.copied.as_ref()?;
            let fits = copied.stream == stream && copied.position.get() == position;
            // The server that sent the copy didn't know it either.
            (fits && copied.checksum != 0).then_some(copied.checksum)
        };
        Ok(self.engine.change_checksum(position)?.or_else(copied))
    }

    /// Says that a replica goes on although one side doesn't know the checksum of its last change. Once for each time that
    /// it joins.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "tests read what it said")
    )]
    fn note_uncompared(&self, replica: &str, position: Position, lacks_checksum: &str) {
        warn!(
            replica,
            %position,
            lacks_checksum,
            "a replica goes on after its last change. Its position and term fit. Its contents weren't compared, since the \
             checksum of that change isn't known on both sides anymore, as after an upgrade. Nothing is known to be \
             wrong, and nothing has to be done. If you want to be sure, stop the replica, move its data directory \
             aside and keep it, and start the replica with an empty one: it gets a new copy then. The old directory \
             has every point that the replica had, in case the primary lacks some"
        );
        #[cfg(test)]
        self.test
            .uncompared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((position.get(), lacks_checksum.to_owned()));
    }

    /// Returns what a replica sends when it joins. Reads its logs.
    fn join_request(&self) -> anyhow::Result<JoinRequest> {
        let (server, stream, terms) = {
            let state = self.lock_state();
            (state.server, state.stream, state.terms.clone())
        };
        let last = match self.engine.durable_position()? {
            Some(position) if !stream.is_none() => {
                let checksum = if position == 0 {
                    0
                } else {
                    // If the checksum of its last change isn't known, it sends 0, and the primary compares only the
                    // terms. It still says where it is: without that, the primary would take it for an empty replica,
                    // and send a copy in place of changes that only this server has.
                    self.checksum_of(stream, position)?.unwrap_or(0)
                };
                let position = Position::new(position);
                let term = terms.term_of(position);
                Some(nova_replication::LastChange {
                    term: term.number,
                    term_id: term.id,
                    position,
                    checksum,
                })
            }
            _ => None,
        };
        Ok(JoinRequest {
            server,
            name: self.name.clone(),
            stream,
            last,
            newest_record: self.newest_record(),
            wants_copy: self.wants_copy.load(Ordering::Relaxed) || self.asks_for_lost(),
        })
    }

    /// Takes the stream and terms that the primary sent, and checks that the changes go on where this replica is.
    fn begin_following(
        &self,
        stream: StreamId,
        terms: Terms,
        after: Position,
    ) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        let is_new = state.stream.is_none();
        if !is_new && state.stream != stream {
            bail!("the primary sends another stream than this replica follows");
        }
        let position = self.engine.durable_position()?;
        let own = Position::new(position.unwrap_or(0));
        if own != after {
            bail!("the primary goes on after position {after}, but this replica is at {own}");
        }
        if is_new || state.terms != terms {
            let mut joined = state.clone();
            joined.stream = stream;
            joined.terms = terms;
            self.store_state(&joined, &state)?;
            *state = joined;
        }
        // It follows from where it is, so it gets no copy.
        *self.lock_copying_from() = None;
        if position.is_none() {
            let options = options_for(stream, &state.terms, self.keep_log_bytes);
            self.engine.start_replication(options)?;
        }
        Ok(())
    }

    fn note_following(&self, change: impl FnOnce(&mut Following)) {
        let mut following = self.lock_following();
        change(&mut following);
        following.note_stop();
    }

    /// Notes what the primary said about its stream. Points expire by the primary's clock, but only once this replica
    /// has every change of a limit that the primary had made, since it could otherwise remove points too soon.
    fn note_primary(&self, state: StreamState) {
        let position = self.engine.replication_position().unwrap_or(0);
        if position >= state.last_limit_change.get() {
            self.engine.note_primary_time(state.clock_ms);
        }
        self.note_following(|following| {
            following.lag.note(state.clock_ms, state.position);
            following.heard_at = Some(clock::steady_ms());
            following.primary = Some(state);
        });
    }
}

/// What `SUCCESSOR` brought in this process.
#[derive(Default)]
struct SuccessorNotes {
    /// What this new primary learned of the old one that it calls.
    old_primary: Mutex<Option<OldPrimary>>,
    /// Whether this primary refused a `SUCCESSOR` already, which it logs once.
    refused: AtomicBool,
}

/// What a new primary learned of the old one that it calls with `SUCCESSOR`, which matters to a person.
#[derive(Clone, Debug, Eq, PartialEq)]
enum OldPrimary {
    /// It answered that it accepts writes, since it never began to hand over.
    Writes(String),
    /// Nobody could ask it, or it is an older build that can't be told: whether it accepts writes isn't known.
    Unknown { address: String, why: String },
}

/// What a primary answers a replica that joined.
enum Answer {
    Continue {
        stream: StreamId,
        terms: Terms,
        after: Position,
        /// Who doesn't know the checksum of the replica's last change, if it couldn't be compared.
        lacks_checksum: Option<Lacks>,
    },
    Copy,
    Refuse(nova_replication::Refusal),
}

/// The server that doesn't know the checksum of a change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Lacks {
    Primary,
    Replica,
}

/// Removes a replica from the list once its connection ends.
struct Listed {
    hub: Arc<Hub>,
    server: ServerId,
}

impl Drop for Listed {
    fn drop(&mut self) {
        let mut replicas = self.hub.lock_replicas();
        if let Some(index) = replicas
            .iter()
            .position(|replica| replica.server == self.server)
        {
            replicas.swap_remove(index);
        }
    }
}

/// Parses `REPLICATE <lowest> <highest>`, if the line is that command.
pub fn parse_replicate(line: &str) -> Option<Result<(u32, u32), Refusal>> {
    let mut words = line.split_ascii_whitespace();
    if !words.next()?.eq_ignore_ascii_case("REPLICATE") {
        return None;
    }
    let mut number = || words.next().and_then(|word| word.parse::<u32>().ok());
    let versions = (number(), number(), words.next());
    Some(match versions {
        (Some(lowest), Some(highest), None) if lowest <= highest => Ok((lowest, highest)),
        _ => Err(Refusal::new(
            "WRONG_ARITY",
            "wrong number of arguments, expected REPLICATE <lowest version> <highest version>",
        )),
    })
}

/// The answer that switches a connection to replication, in `version`.
pub fn accepted(version: u32) -> String {
    format!("OK {version} {}", env!("CARGO_PKG_VERSION"))
}

/// Names one version, or a range of them.
fn versions_text(lowest: u32, highest: u32) -> String {
    if lowest == highest {
        format!("only version {lowest}")
    } else {
        format!("versions {lowest} to {highest}")
    }
}

/// What tests change on a server, or read from it: the versions of the protocol that it speaks, as another build, whose
/// newest kind of record is set in `newest_record` with them, the version in which it last joined its primary, and the
/// steps of a handover.
#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct TestHooks {
    pub speaks: Mutex<Option<Speaks>>,
    pub joined: std::sync::atomic::AtomicU32,
    /// When the steps of a handover happened on this server, which tests show if it took too long.
    pub steps: Mutex<Vec<(std::time::Instant, String)>>,
    /// For how many milliseconds the primary holds the state while it notes that it hands over, as a slow disk would.
    pub save_delay_ms: AtomicU64,
    /// Where a primary's handover ends, as if the server crashed there: 1 before the role is stored, 2 after it, 3 once
    /// the last position was sent, 4 once the replica said that it took over, before this server stores it, and 5 at the
    /// next beat to a replica, whatever the connection does then.
    pub handover_crashes_at: AtomicU8,
    /// Whether tests keep a new primary from telling the old one that it took over.
    pub announce_held: AtomicBool,
    /// For how many milliseconds a replica that takes over holds the state before it stores its new term, as a slow
    /// disk would.
    pub promotion_save_delay_ms: AtomicU64,
    /// The longest pause between a new primary's calls to the old one, if tests make it shorter.
    pub call_pause_ms: AtomicU64,
    /// Whether a new primary's calls to the old one find its address unusable, as with a certificate that can't be read.
    pub successor_cant_connect: AtomicBool,
    /// The positions of replicas that went on without a comparison, and who lacked the checksum.
    pub uncompared: Mutex<Vec<(u64, String)>>,
    /// Whether a trial of what taking over needs waits before it begins, as on a disk that hangs, and whether it panics.
    pub trial_held: AtomicBool,
    pub trial_panics: AtomicBool,
    /// How long each trial takes at least, as on a slow disk that works.
    pub trial_ms: AtomicU64,
    /// Whether tests keep this server from acting on the primary that the voters chose.
    pub holds_voters_word: AtomicBool,
    /// Whether tests keep this primary from acting on a replica's word that it took over.
    pub holds_replicas_word: AtomicBool,
    /// How often this primary acted on a replica's word that it took over.
    pub replicas_words: AtomicU64,
}

/// What tests make a server speak, as a build of another version.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Speaks {
    pub lowest: u32,
    pub highest: u32,
    pub newest_record: u8,
}
