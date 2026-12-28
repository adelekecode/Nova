//! `REPLICA OF`: a replica follows another primary of its stream, and a server that was replaced becomes a replica
//! again ([RFC 0021](../../../../docs/rfcs/0021-replication.md#an-old-primary-comes-back)).
//!
//! The command asks the other server first, with the same `JOIN` that a replica sends. If this server has changes that
//! the other one lacks, it writes them to a file of their own in the directory `replaced`, and asks for a new copy;
//! if its logs don't have them anymore, it changes nothing. Only then does it store the new role and address, and the
//! task that follows connects again.

use std::{
    fs,
    io::{self, Write as _},
    path::Path,
    sync::{Arc, PoisonError, atomic::Ordering},
};

use anyhow::Context;
use nova_replication::{Position, Role, Terms};
use tracing::{info, warn};

use super::{
    CopyingFrom, Hub,
    aside::{self, NotSetAside},
    copy, replica,
};
use crate::commands::Refusal;

/// Length of the longest list of files of changes that the data has again, far more than their names take.
const MAX_WANTED_BYTES: u64 = 16 << 20;

/// The file, in the data directory, that has a replica ask for a new copy, since its own changes were set aside. The
/// copy deletes it with the old data. It names each file in `replaced` that has changes that are still in the data, one
/// on each line, so that a server that goes on with its old data can mark them restored.
pub const COPY_WANTED_NAME: &str = "COPY_WANTED";

/// What a file of changes that were set aside is renamed to once the server goes on with the data that has them, so
/// that nobody sends them again. `nova-server changes` still lists it.
pub const RESTORED_EXTENSION: &str = "restored";

impl Hub {
    /// Follows the primary at `address`, for `REPLICA OF`. Returns what the log says, and what the answer adds to `OK`
    /// if changes were set aside.
    ///
    /// # Errors
    ///
    /// Says why it doesn't: the role of this server, the other server, or changes that only this server has and its
    /// logs lack.
    pub(super) async fn follow_other(
        self: &Arc<Self>,
        address: &str,
    ) -> Result<(String, Option<String>), Refusal> {
        let role = self.role();
        // A server that hands over and has nobody to wait for anymore, because it started that way or its replica's
        // time is up, can't know whether the replica took over. A person decides: it goes on as a replaced one.
        if role == Role::HandingOver
            && let Some(left) = self.handover_running()
        {
            return Err(Refusal::new(
                "NOT_REPLICA",
                format!(
                    "this server hands over to a replica; try again in {} seconds",
                    left.as_secs()
                ),
            ));
        }
        refuse_role(role, role == Role::HandingOver)?;
        if role == Role::Primary && self.failover_promotes() {
            return Err(Refusal::new(
                "FAILOVER_ON",
                "with failover on, the voters choose the primary, so a primary can't follow another server",
            ));
        }
        let options = (self.connect)(address)
            .map_err(|error| Refusal::new("INVALID_ARGUMENT", format!("{error:#}")))?;
        // A replica that follows there already is told so, rather than asked to connect again.
        if role == Role::Replica && self.lock_state().address == address {
            return Ok((format!("this replica follows {address} already"), None));
        }
        // A primary stops accepting writes first, so that it writes nothing that the other one lacks while it asks.
        let stopped = role == Role::Primary && self.stop_writes().await?;
        let probed = match replica::probe(self, &options).await {
            Ok(replica::Probe::Fits) => Ok(None),
            Ok(replica::Probe::Refused(text)) => Err(Refusal::new(
                "PRIMARY_UNREACHABLE",
                format!("{address} refuses this server: {text}"),
            )),
            Ok(replica::Probe::Diverged(terms)) => self
                .set_aside(address, terms)
                .await
                .map(|(text, _)| Some(text)),
            Err(error) => Err(Refusal::new(
                "PRIMARY_UNREACHABLE",
                format!("{address} can't be followed: {error:#}"),
            )),
        };
        let set_aside = match probed {
            Ok(set_aside) => set_aside,
            Err(refusal) => {
                if stopped {
                    self.resume_writes().await;
                }
                return Err(refusal);
            }
        };
        // Its history fits without a copy, so it goes on with its data, which has the changes that an earlier
        // set-aside named.
        if set_aside.is_none() && role != Role::Replica {
            let hub = Arc::clone(self);
            let forgotten = tokio::task::spawn_blocking(move || hub.forget_copy_now()).await;
            if let Err(error) = forgotten
                .map_err(|error| anyhow::anyhow!(error))
                .and_then(|result| result)
            {
                warn!(
                    error = format!("{error:#}"),
                    "can't mark files of changes restored. The next start does"
                );
            }
        }
        let hub = Arc::clone(self);
        let to = address.to_owned();
        let became = tokio::task::spawn_blocking(move || hub.become_replica(&to, options)).await;
        match became
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            Ok(()) => Ok((format!("this server follows {address} now"), set_aside)),
            Err(error) => {
                warn!(error = format!("{error:#}"), "can't follow another primary");
                // It stays what it was. A file that asks for a copy is deleted at the next start of a server that
                // isn't a replica.
                self.wants_copy.store(false, Ordering::Relaxed);
                if stopped {
                    self.resume_writes().await;
                }
                Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}")))
            }
        }
    }

    /// Stores that this server is a replica of `address`, and has the task that follows connect there. Writes a file,
    /// so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Fails when the role changed meanwhile, or the state of replication can't be stored.
    fn become_replica(&self, address: &str, options: nova_client::Options) -> anyhow::Result<()> {
        let mut state = self.lock_state();
        refuse_role(state.role, true).map_err(|refusal| anyhow::anyhow!(refusal.message))?;
        let was = state.role;
        let mut following = state.clone();
        following.role = Role::Replica;
        following.handing_over_to = None;
        address.clone_into(&mut following.address);
        self.store_state(&following, &state)?;
        *state = following;
        self.note_handover(None);
        drop(state);
        // A server that was replaced refuses writes already, and calculates no rollups.
        self.set_read_only(true);
        self.engine.set_following(true);
        *self.follow.lock().unwrap_or_else(PoisonError::into_inner) = Some(options);
        self.retarget.send_modify(|count| *count += 1);
        let position = Position::new(self.engine.durable_position()?.unwrap_or(0));
        info!(
            primary = address,
            was = was.name(),
            %position,
            "this server follows another primary"
        );
        Ok(())
    }

    /// Writes the changes that only this server has, after the last that it shares with the other server's `terms`, to
    /// a file of their own, and has the task that follows ask for a new copy. Returns what the answer says of them, and
    /// the name of the file in `replaced`, if there were any.
    ///
    /// # Errors
    ///
    /// `CHANGES_LOST` if the logs don't have them anymore, and `REPLICA_OF_FAILED` if they can't be written.
    pub(super) async fn set_aside(
        self: &Arc<Self>,
        address: &str,
        terms: Terms,
    ) -> Result<(String, Option<String>), Refusal> {
        let hub = Arc::clone(self);
        let to = address.to_owned();
        let set_aside = tokio::task::spawn_blocking(move || hub.set_aside_now(&to, &terms)).await;
        match set_aside {
            Ok(Ok(set_aside)) => Ok(set_aside),
            Ok(Err(NotSetAside::Lost)) => Err(Refusal::new(
                "CHANGES_LOST",
                format!(
                    "this server has changes that {address} doesn't have, and its logs don't have all of them \
                     anymore, so they can't be kept and nothing changed. Keep this server's directory if they matter, \
                     and start a new replica of {address} with an empty one"
                ),
            )),
            Ok(Err(NotSetAside::Failed(error))) => {
                warn!(error = format!("{error:#}"), "can't set changes aside");
                let is_disk_full = error.chain().any(|cause| {
                    cause
                        .downcast_ref::<io::Error>()
                        .is_some_and(|error| error.kind() == io::ErrorKind::StorageFull)
                });
                if is_disk_full {
                    let free = self
                        .free_bytes()
                        .map_or_else(|_| "unknown".to_owned(), |free| free.to_string());
                    return Err(Refusal::new(
                        "DISK_FULL",
                        format!(
                            "this server can't set its own changes aside, since the disk is full ({free} bytes free): \
                             {error:#}"
                        ),
                    ));
                }
                Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}")))
            }
            Err(error) => Err(Refusal::new("REPLICA_OF_FAILED", error.to_string())),
        }
    }

    /// [`Hub::set_aside`], on a thread for blocking work.
    fn set_aside_now(
        &self,
        address: &str,
        terms: &Terms,
    ) -> Result<(String, Option<String>), NotSetAside> {
        #[cfg(test)]
        if self.aside_disk_full.load(Ordering::Relaxed) {
            return Err(NotSetAside::Failed(
                io::Error::from(io::ErrorKind::StorageFull).into(),
            ));
        }
        let (shared, term) = {
            let state = self.lock_state();
            (state.terms.shared_with(terms), state.terms.last().number)
        };
        let last = self
            .engine
            .durable_position()
            .context("failed to read the logs")?
            .unwrap_or(0);
        let directory = self.path.parent().unwrap_or_else(|| Path::new("."));
        let mut file_name = None;
        let text = if last > shared.get() {
            let (path, summary) =
                aside::set_aside(&self.engine, directory, term, shared.get(), last)?;
            file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned);
            let name = path
                .strip_prefix(directory)
                .unwrap_or(&path)
                .display()
                .to_string();
            warn!(
                primary = address,
                file = name,
                changes = summary.changes,
                points = summary.points,
                "this server had changes that the primary it follows now lacks, and set them aside"
            );
            format!(
                "this server had {} after position {shared} that {address} lacks, and gets a new copy. They are in \
                 {name} of the data directory, and nova-server changes lists them",
                summary.describe()
            )
        } else {
            format!(
                "the history of this server split from that of {address} after its last change, so it gets a new copy"
            )
        };
        #[cfg(test)]
        self.crash_rejoin(1)?;
        self.ask_for_copy(file_name.as_deref().as_slice())?;
        #[cfg(test)]
        self.crash_rejoin(2)?;
        *self.lock_copying_from() = Some(CopyingFrom {
            address: address.to_owned(),
            terms: terms.clone(),
            copy: None,
        });
        Ok((text, file_name))
    }

    /// Ends a set-aside at `point` while tests ask for that, as a crash would, and holds the rejoin until the test
    /// starts the server again.
    #[cfg(test)]
    fn crash_rejoin(&self, point: u8) -> Result<(), NotSetAside> {
        if self.rejoin_crashes_after.load(Ordering::Relaxed) != point {
            return Ok(());
        }
        self.rejoin_held.store(true, Ordering::Relaxed);
        Err(NotSetAside::Failed(anyhow::anyhow!(
            "a test crashes the rejoin here"
        )))
    }

    /// Stops accepting writes, as for a handover. Returns whether this server was the primary.
    async fn stop_writes(self: &Arc<Self>) -> Result<bool, Refusal> {
        let hub = Arc::clone(self);
        let stopped = tokio::task::spawn_blocking(move || hub.begin_handover()).await;
        match stopped
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            Ok(last) => Ok(last.is_some()),
            Err(error) => Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}"))),
        }
    }

    /// Accepts writes again, once the other server can't be followed.
    async fn resume_writes(self: &Arc<Self>) {
        let hub = Arc::clone(self);
        let resumed = tokio::task::spawn_blocking(move || hub.end_handover()).await;
        if let Err(error) = resumed
            .map_err(|error| anyhow::anyhow!(error))
            .and_then(|result| result)
        {
            warn!(error = format!("{error:#}"), "can't accept writes again");
        }
    }
}

/// Why a server that the voters replaced can't follow the primary that they chose yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failing {
    pub code: &'static str,
    pub text: String,
    /// When it tries again, as a Unix time in milliseconds. Never, if only a person can go on.
    pub next_try_ms: Option<i64>,
}

impl Hub {
    /// Has this server, which the voters replaced in `term`, follow the primary at `address` that they chose. The task
    /// that follows the primary does, as `REPLICA OF` would. Each takeover has a term of its own, so a server that takes
    /// over again, after this one was the primary in between, counts as new.
    pub(super) fn rejoin(&self, address: &str, term: u64) {
        self.rejoin_to.send_if_modified(|to| {
            if to
                .as_ref()
                .is_some_and(|(was, to)| *was == term && to == address)
            {
                return false;
            }
            *to = Some((term, address.to_owned()));
            true
        });
    }

    /// Notes why it can't follow that primary yet, or that it can.
    pub(super) fn note_rejoin_failing(&self, failing: Option<Failing>) {
        *self
            .rejoin_failing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = failing;
    }

    /// Returns why this server, which the voters replaced, can't follow the primary that they chose yet.
    pub(super) fn rejoin_failing(&self) -> Option<Failing> {
        if self.role() != Role::Replaced {
            return None;
        }
        self.rejoin_failing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Follows the primary that the voters chose last, if they chose another than `address` while this server began to
    /// follow that.
    pub(super) async fn follow_latest(
        self: &Arc<Self>,
        to: &mut tokio::sync::watch::Receiver<Option<(u64, String)>>,
        address: &str,
    ) {
        let Some((_, latest)) = to.borrow_and_update().clone() else {
            return;
        };
        if latest == address {
            return;
        }
        let retargeted = match (self.connect)(&latest) {
            Ok(options) => {
                let hub = Arc::clone(self);
                tokio::task::spawn_blocking(move || hub.retarget(&latest, options))
                    .await
                    .map_err(|error| anyhow::anyhow!(error))
                    .and_then(|result| result)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = retargeted {
            warn!(
                error = format!("{error:#}"),
                "can't follow the primary that the voters chose"
            );
        }
    }

    /// Deletes what a copy left, and marks the files of changes that the file asking for a copy names restored, under
    /// the lock for that file. Writes files, so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Returns an error if a file can't be deleted.
    pub(super) fn forget_copy_now(&self) -> anyhow::Result<()> {
        let _mark = self
            .copy_mark
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        forget_copy(self.directory(), &mut |_| Ok(()))
    }

    /// Has this replica ask for a new copy at its next `JOIN`, until one is in place, and adds the names of files in
    /// `replaced` that were just written, which can be none, to those that the file asking for it names already. It
    /// never drops a name. A crash leaves the old content or the new one, since the new one is written to a file of its
    /// own that replaces the old one once it is durable. Writes files, so it runs on a thread for blocking work.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or written.
    pub(super) fn ask_for_copy(&self, set_aside: &[&str]) -> anyhow::Result<()> {
        let directory = self.directory();
        let wanted = directory.join(COPY_WANTED_NAME);
        let _mark = self
            .copy_mark
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let write = || -> io::Result<()> {
            // Bytes, so that a line that isn't text doesn't keep it from adding names: it is ignored when read.
            let mut names = match nova_engine::read_whole(&wanted, MAX_WANTED_BYTES) {
                Ok(names) => names,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error),
            };
            if names.last().is_some_and(|last| *last != b'\n') {
                names.push(b'\n');
            }
            for name in set_aside {
                // A file that a set-aside used again is named once.
                if names
                    .split(|byte| *byte == b'\n')
                    .any(|line| line == name.as_bytes())
                {
                    continue;
                }
                names.extend_from_slice(name.as_bytes());
                names.push(b'\n');
            }
            let temporary = wanted.with_extension("new");
            let mut file = nova_engine::create_replacing(&temporary)?;
            file.write_all(&names)?;
            nova_engine::durable::file(&file)?;
            fs::rename(&temporary, &wanted)?;
            nova_engine::durable::step(&wanted);
            nova_engine::durable::directory(directory)
        };
        write().with_context(|| format!("failed to write {}", wanted.display()))?;
        self.wants_copy.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// Returns whether `name` is that of a file of changes that [`aside::set_aside`] writes: `<term>-<time>.changes`, with
/// the time such as `20261216T104500Z`, and `-<count>` after it for a second file in the same second.
fn is_set_aside_name(name: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let Some((term, rest)) = name
        .strip_suffix(".changes")
        .and_then(|stem| stem.split_once('-'))
    else {
        return false;
    };
    let (time, count) = match rest.split_once('-') {
        Some((time, count)) => (time, Some(count)),
        None => (rest, None),
    };
    let time_is_right = time.len() == 16
        && time.is_ascii()
        && digits(&time[..8])
        && &time[8..9] == "T"
        && digits(&time[9..15])
        && time.ends_with('Z');
    digits(term) && time_is_right && count.is_none_or(digits)
}

/// Returns a name for the file of changes at `path` once its changes are part of the data again, which no file in
/// `replaced` has yet.
fn restored_path(path: &Path) -> std::path::PathBuf {
    let mut restored = path.with_extension(RESTORED_EXTENSION);
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut count = 1;
    while restored.exists() {
        count += 1;
        restored = path.with_file_name(format!("{stem}-{count}.{RESTORED_EXTENSION}"));
    }
    restored
}

/// Returns whether a replica asks for a new copy, since its own changes were set aside. It does until it has one, which
/// deletes the file that says so with the old data. The file names files of changes that are still in this server's
/// data. While it is undecided what happens to the data, on a server that was replaced or hands over, only what a copy
/// left is deleted, and the file stays. A server that goes on with its data, as the primary, has them in its data
/// again: see [`forget_copy`].
///
/// # Errors
///
/// Returns an error if a file can't be deleted.
pub(super) fn wants_copy(directory: &Path, role: Role) -> anyhow::Result<bool> {
    aside::remove_unfinished(directory)?;
    match role {
        Role::Replica => Ok(directory.join(COPY_WANTED_NAME).exists()),
        Role::Replaced | Role::HandingOver => {
            copy::remove_received(directory)?;
            Ok(false)
        }
        Role::Primary | Role::Off | Role::Installing | Role::Witness => {
            forget_copy(directory, &mut |_| Ok(()))?;
            Ok(false)
        }
    }
}

/// Gives up a copy for a server that goes on with its old data, in an order that a crash at any step leaves a server
/// that finishes it at its next start: the files of changes that the data still has are renamed, so that nobody sends
/// them again, then what a copy left is deleted, and last the file that asks for a copy and names those files. Calls
/// `step` before each of the three, for tests.
///
/// # Errors
///
/// Returns an error if a file can't be read, renamed or deleted.
pub(super) fn forget_copy(
    directory: &Path,
    step: &mut dyn FnMut(u8) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let wanted = directory.join(COPY_WANTED_NAME);
    // What it can't read or rename doesn't keep a server that is fine from starting. The file stays then, so that the
    // next start tries again.
    let mut keep_wanted = false;
    let names = match nova_engine::read_whole(&wanted, MAX_WANTED_BYTES) {
        Ok(names) => names,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            warn!(
                error = %error,
                file = COPY_WANTED_NAME,
                "can't read which files of changes the data has again. The next start tries again"
            );
            keep_wanted = true;
            Vec::new()
        }
    };
    step(0)?;
    let replaced = directory.join(aside::REPLACED_DIRECTORY);
    let mut renamed = false;
    for line in names
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        // Only the name of a file of changes in `replaced` counts, never a path or a line that isn't text.
        let Some(name) = std::str::from_utf8(line)
            .ok()
            .filter(|name| is_set_aside_name(name))
        else {
            warn!(
                line = %String::from_utf8_lossy(line),
                file = COPY_WANTED_NAME,
                "a line that doesn't name a file of changes that were set aside is ignored"
            );
            continue;
        };
        let path = replaced.join(name);
        if !path.exists() {
            // Renamed before a crash.
            continue;
        }
        match fs::rename(&path, restored_path(&path)) {
            Ok(()) => {
                nova_engine::durable::step(&path);
                renamed = true;
                info!(
                    file = name,
                    "the data still has the changes that were set aside in this file, so it is marked restored"
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(
                    error = %error,
                    file = name,
                    "can't mark the file restored, although the data has these changes again. The next start tries \
                     again"
                );
                keep_wanted = true;
            }
        }
    }
    if renamed && let Err(error) = nova_engine::durable::directory(&replaced) {
        warn!(
            error = %error,
            directory = %replaced.display(),
            "can't make the files marked restored durable"
        );
    }
    step(1)?;
    copy::remove_received(directory)?;
    step(2)?;
    if keep_wanted {
        return Ok(());
    }
    match fs::remove_file(&wanted) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("failed to delete {}", wanted.display()))
        }
        _ => Ok(()),
    }
}

/// Refuses `REPLICA OF` on a server that can't follow another one now. A primary stops writes first, and is then
/// handing over, and so is a server that handed over and has nobody to wait for anymore.
fn refuse_role(role: Role, stopped: bool) -> Result<(), Refusal> {
    let text = match role {
        Role::Replica | Role::Replaced | Role::Primary => return Ok(()),
        Role::HandingOver if stopped => return Ok(()),
        Role::Off => "replication is off for this server",
        Role::HandingOver => "this server hands over to a replica",
        Role::Installing => "this server is putting a copy of the data in place",
        Role::Witness => "this server is a witness, which has no data",
    };
    Err(Refusal::new("NOT_REPLICA", text))
}

#[cfg(test)]
mod tests {
    use super::is_set_aside_name;

    #[test]
    fn only_names_of_files_of_changes_count() {
        for name in [
            "1-20261216T104500Z.changes",
            "12-20261216T104500Z-2.changes",
        ] {
            assert!(is_set_aside_name(name), "{name}");
        }
        for name in [
            "",
            "1-20261216T104500Z.restored",
            "../1-20261216T104500Z.changes",
            "replaced/1-20261216T104500Z.changes",
            "x-20261216T104500Z.changes",
            "1-2026121T104500Z.changes",
            "1-20261216X104500Z.changes",
            "1-20261216T104500Z-.changes",
            "1-20261216T104500Z-2a.changes",
            "1-20261216T1045ÿZ.changes",
            "1-20261216T104500Z.changes\r",
        ] {
            assert!(!is_set_aside_name(name), "{name:?}");
        }
    }
}
