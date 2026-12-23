//! `REPLICA OF`: a replica follows another primary of its stream, and a server that was replaced becomes a replica
//! again ([RFC 0021](../../../../docs/rfcs/0021-replication.md#an-old-primary-comes-back)).
//!
//! The command asks the other server first, with the same `JOIN` that a replica sends. If this server has changes that
//! the other one lacks, it writes them to a file of their own in the directory `replaced`, and asks for a new copy;
//! if its logs don't have them anymore, it changes nothing. Only then does it store the new role and address, and the
//! task that follows connects again.

use std::{
    fs::{self, File},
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
    copy, replica, save,
};
use crate::commands::Refusal;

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
        refuse_role(role, false)?;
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
            Ok(replica::Probe::Diverged(terms)) => self.set_aside(address, terms).await.map(Some),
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
        address.clone_into(&mut following.address);
        save(&self.path, &following)?;
        *state = following;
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
    /// a file of their own, and has the task that follows ask for a new copy. Returns what the answer says of them.
    ///
    /// # Errors
    ///
    /// `CHANGES_LOST` if the logs don't have them anymore, and `REPLICA_OF_FAILED` if they can't be written.
    async fn set_aside(self: &Arc<Self>, address: &str, terms: Terms) -> Result<String, Refusal> {
        let hub = Arc::clone(self);
        let to = address.to_owned();
        let set_aside = tokio::task::spawn_blocking(move || hub.set_aside_now(&to, &terms)).await;
        match set_aside {
            Ok(Ok(text)) => Ok(text),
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
                Err(Refusal::new("REPLICA_OF_FAILED", format!("{error:#}")))
            }
            Err(error) => Err(Refusal::new("REPLICA_OF_FAILED", error.to_string())),
        }
    }

    /// [`Hub::set_aside`], on a thread for blocking work.
    fn set_aside_now(&self, address: &str, terms: &Terms) -> Result<String, NotSetAside> {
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
        self.ask_for_copy(file_name.as_deref().as_slice())?;
        *self.lock_copying_from() = Some(CopyingFrom {
            address: address.to_owned(),
            terms: terms.clone(),
            copy: None,
        });
        Ok(text)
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

impl Hub {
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
            let mut names = match fs::read(&wanted) {
                Ok(names) => names,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error),
            };
            if names.last().is_some_and(|last| *last != b'\n') {
                names.push(b'\n');
            }
            for name in set_aside {
                names.extend_from_slice(name.as_bytes());
                names.push(b'\n');
            }
            let temporary = wanted.with_extension("new");
            let mut file = File::create(&temporary)?;
            file.write_all(&names)?;
            file.sync_all()?;
            fs::rename(&temporary, &wanted)?;
            File::open(directory)?.sync_all()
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
/// deletes the file that says so. A server that isn't a replica, because it was promoted with its old data or didn't
/// become one, goes on with that data: see [`forget_copy`].
///
/// # Errors
///
/// Returns an error if a file can't be renamed or deleted.
pub(super) fn wants_copy(directory: &Path, role: Role) -> anyhow::Result<bool> {
    if role == Role::Replica {
        return Ok(directory.join(COPY_WANTED_NAME).exists());
    }
    forget_copy(directory, &mut |_| Ok(()))?;
    Ok(false)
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
    let names = match fs::read(&wanted) {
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
    if renamed && let Err(error) = File::open(&replaced).and_then(|opened| opened.sync_all()) {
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
/// handing over.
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
