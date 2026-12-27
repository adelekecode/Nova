//! Copies of the whole database for replicas: the primary sends one when a replica can't go on with the logs that it
//! has, and the replica puts it in place of its data at its next start.
//!
//! On the primary, one thread reads the files of the copy and hands their parts to the task of the replica through a
//! channel, so that the next part is read while the last one is sent. On the replica, a thread writes the parts that
//! the task of the connection hands to it.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, PoisonError},
};

use anyhow::{Context, bail, ensure};
use nova_engine::{ReplicaCopy, file_checksum};
use nova_replication::{
    CopiedFile, Message, Position, Refusal, ReplicationState, Role, StreamId, StreamState, Terms,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task,
    time::{interval, timeout},
};
use tracing::{info, warn};

use super::{
    BEAT, CopyingFrom, Hub, PRIMARY_SILENCE, REPLICA_SILENCE, aside,
    frames::{Messages, send},
    primary::{now_ms, refuse},
    save,
};

/// Where a replica receives a copy, in its data directory.
pub const PARTIAL_NAME: &str = "incoming.partial";
/// The same directory once all of the copy is there and durable.
pub const INCOMING_NAME: &str = "incoming";
/// A copy that is deleted, under a name that only ever is: what is left of it after a crash is no copy.
pub const DELETED_COPY_NAME: &str = "incoming.old";
/// The files of the copy, in [`INCOMING_NAME`].
const FILES_NAME: &str = "copy";
/// What the primary said about the copy, in [`INCOMING_NAME`].
const ABOUT_NAME: &str = "ABOUT";
/// The same, in the data directory, once the copy is in place. A replica tells its primary from it where it is.
pub const COPIED_NAME: &str = "COPIED";
/// Exists after a copy failed its check because the disk was full: the next one needs the room to check it without
/// links, and more room than the one that failed had, which the file says in bytes if it could find out. It goes with
/// the data when a copy is in place.
pub const ROOM_FAILED_NAME: &str = "COPY-ROOM-FAILED";
/// How many bytes one message of a copy has at most.
const PART_BYTES: usize = 64 * 1024;
/// How many parts wait to be sent or written.
const WAITING_PARTS: usize = 8;

/// What a replica knows about a copy that it received.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct About {
    pub stream: StreamId,
    pub terms: Terms,
    pub position: Position,
    pub checksum: u32,
}

impl About {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        nova_replication::encode(
            &Message::Copy {
                stream: self.stream,
                terms: self.terms.clone(),
                position: self.position,
                checksum: self.checksum,
                files: Vec::new(),
            },
            &mut bytes,
        );
        bytes
    }

    fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        match nova_replication::decode(bytes)? {
            Some((
                Message::Copy {
                    stream,
                    terms,
                    position,
                    checksum,
                    ..
                },
                used,
            )) if used == bytes.len() => Ok(Self {
                stream,
                terms,
                position,
                checksum,
            }),
            _ => bail!("not a description of a copy"),
        }
    }

    /// Reads the file that says where the last copy ended, if there is one.
    ///
    /// # Errors
    ///
    /// Returns an error if it is damaged or can't be read.
    pub fn read(path: &Path) -> anyhow::Result<Option<Self>> {
        // Far more than the terms of any stream take.
        match nova_engine::read_whole(path, 16 << 20) {
            Ok(bytes) => Self::decode(&bytes)
                .map(Some)
                .with_context(|| format!("{} is damaged", path.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context(format!("failed to read {}", path.display())),
        }
    }
}

/// Puts a copy that was received completely in place of the data, before the engine opens. Returns where the stream
/// goes on, or `None` if there was no copy. Also finishes an installation that was interrupted, and deletes what an
/// interrupted copy left behind.
///
/// # Errors
///
/// Returns an error if the copy is damaged, or files can't be moved or deleted.
pub fn install(
    directory: &Path,
    state_path: &Path,
    state: &mut ReplicationState,
    disk: nova_engine::DiskLimits,
) -> anyhow::Result<Option<Position>> {
    remove_all(&directory.join(PARTIAL_NAME))?;
    remove_all(&directory.join(DELETED_COPY_NAME))?;
    nova_engine::remove_set_aside(directory)
        .context("failed to delete what was left of a restored copy")?;
    let incoming = directory.join(INCOMING_NAME);
    let state_name = state_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(nova_replication::STATE_FILE_NAME);
    // What a voter stored has to outlive the data: a voter that forgot its vote could vote twice in a term. Changes that
    // only an old primary had stay too, and so does what a replica refused, which counts the copies that it cost, and
    // when one that can't read a segment may ask for the next copy, and when one whose history split from its
    // primary's may set its changes aside again. The file that asks for this copy goes with the old data.
    let keep = [
        state_name,
        COPIED_NAME,
        nova_replication::failover::VOTES_FILE_NAME,
        super::failover::OFF_FILE_NAME,
        super::aside::REPLACED_DIRECTORY,
        super::refused::REFUSED_NAME,
        super::lost::LOST_COPY_NAME,
        super::diverged::DIVERGED_NAME,
    ];
    let Some(about) = About::read(&incoming.join(ABOUT_NAME))? else {
        if directory.join(nova_engine::MOVING_COPY_FILE_NAME).exists() {
            // An installation that was interrupted while it deleted the copy, after its data was in place.
            nova_engine::install_copy(directory, &incoming.join(FILES_NAME), &keep, disk)
                .context("failed to finish putting the copy from the primary in place")?;
            return Ok(About::read(&directory.join(COPIED_NAME))?.map(|about| about.position));
        }
        remove_restored(directory)?;
        remove_copy(directory)?;
        return Ok(None);
    };
    if !state.stream.is_none() && state.stream != about.stream {
        bail!(
            "{} has a copy of another stream than this replica follows. Delete it to keep the data",
            incoming.display()
        );
    }
    // Checked first, so that a copy that fails changes nothing of the data or the state. Restoring it can fail because it
    // was damaged after it arrived, or because this server can't take it: either way, a new copy is the way on.
    if let Err(error) = nova_engine::check_copy(directory, &incoming.join(FILES_NAME), disk) {
        remove_copy(directory)?;
        if error.code() == "DISK_FULL" {
            // Nothing is wrong with the copy. The next one waits until the disk has room for it and its check, and comes
            // as soon as it has. Its check may not count on links, which may be what failed, so that the same copy
            // doesn't come again and again.
            note_room_failed(directory, free_bytes_in(directory).ok());
            warn!(
                error = %error,
                "the disk is too full to check the copy from the primary, so it is deleted. This replica keeps its data, \
                 and joins the primary for a new copy once the disk has room for it"
            );
            return Ok(None);
        }
        let reason = format!("{} {error}", error.code());
        let wait_s = match super::bad_copy::BadCopies::count_another(directory, &reason) {
            Ok(bad) => bad.wait_ms / 1000,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "can't count the copy that failed its check"
                );
                0
            }
        };
        warn!(
            error = %error,
            code = error.code(),
            wait_s,
            "the copy from the primary fails its check, so it is deleted. This replica keeps its data, and joins the \
             primary for a new copy after the wait"
        );
        return Ok(None);
    }
    // First, so that a crash after the old data is gone leaves a replica that knows where it is.
    write_durably(&directory.join(COPIED_NAME), &about.encode())?;
    state.stream = about.stream;
    state.terms = about.terms.clone();
    save(state_path, state)?;
    info!(position = %about.position, "putting the copy from the primary in place of the data");
    nova_engine::install_copy(directory, &incoming.join(FILES_NAME), &keep, disk)
        .context("failed to put the copy from the primary in place")?;
    Ok(Some(about.position))
}

/// Deletes what a copy from the primary left, complete or not, for a server that isn't a replica: only a replica puts
/// a copy in place.
///
/// # Errors
///
/// Returns an error if it can't be deleted.
pub fn remove_received(directory: &Path) -> anyhow::Result<()> {
    remove_all(&directory.join(PARTIAL_NAME))?;
    remove_restored(directory)?;
    remove_copy(directory)
}

/// Deletes a copy that is complete, but isn't put in place. Its description makes it complete, and files are deleted in
/// any order, so it is first renamed to [`DELETED_COPY_NAME`], durably: a crash while it is deleted leaves no copy that
/// seems complete with files missing, which would fail its check as if it was damaged. Nothing is deleted if the rename
/// fails.
///
/// # Errors
///
/// Returns an error if it can't be renamed or deleted.
fn remove_copy(directory: &Path) -> anyhow::Result<()> {
    let incoming = directory.join(INCOMING_NAME);
    let deleted = directory.join(DELETED_COPY_NAME);
    remove_all(&deleted)?;
    match fs::rename(&incoming, &deleted) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to rename {}", incoming.display()));
        }
    }
    nova_engine::durable::step(&deleted);
    nova_engine::durable::directory(directory)
        .with_context(|| format!("failed to sync {}", directory.display()))?;
    remove_all(&deleted)
}

/// Deletes what was restored of a copy that isn't installed. Once the copy is being moved into place, part of the data
/// is in it, and it stays.
fn remove_restored(directory: &Path) -> anyhow::Result<()> {
    if directory.join(nova_engine::MOVING_COPY_FILE_NAME).exists() {
        return Ok(());
    }
    nova_engine::remove_restored_copy(directory)
        .context("failed to delete what was restored of a copy")
}

fn remove_all(path: &Path) -> anyhow::Result<()> {
    match nova_engine::durable::remove_tree(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).context(format!("failed to delete {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub(super) fn write_durably(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let temporary = path.with_extension("new");
    let write = || -> io::Result<()> {
        let mut file = nova_engine::create_replacing(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        nova_engine::durable::step(path);
        sync_parent(path)
    };
    write().with_context(|| format!("failed to write {}", path.display()))
}

fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

/// Makes a copy, sends it, and waits until the replica closes its side of the connection.
///
/// # Errors
///
/// Returns an error if the copy can't be made or read, or the connection fails.
pub async fn send_copy<R: AsyncRead + Unpin>(
    hub: &Arc<Hub>,
    messages: &mut Messages<R>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<()> {
    let (stream, terms) = {
        let state = hub.lock_state();
        (state.stream, state.terms.clone())
    };
    let copy = match make_copy(hub, writer).await? {
        Ok(copy) => copy,
        Err(error) => {
            let text = format!("can't make a copy of the database for the replica: {error}");
            return refuse(writer, Refusal::Failed, &text).await;
        }
    };
    let _removed = Removed {
        hub: Arc::clone(hub),
        copy: copy.clone(),
    };
    info!(
        position = copy.position,
        files = copy.files.len(),
        "sending a copy of the database to a replica"
    );
    let files = copy
        .files
        .iter()
        .map(|file| CopiedFile {
            path: file.path.clone(),
            len: file.len,
            checksum: file.checksum,
        })
        .collect();
    let position = Position::new(copy.position);
    let about = Message::Copy {
        stream,
        terms,
        position,
        checksum: copy.checksum,
        files,
    };
    send(writer, &about).await?;
    let (parts, mut received) = mpsc::channel(WAITING_PARTS);
    let reading = task::spawn_blocking(move || read_parts(&copy, &parts));
    while let Some(part) = received.recv().await {
        send(writer, &part).await?;
    }
    reading.await??;
    send(
        writer,
        &Message::Copied {
            queries_from: position,
        },
    )
    .await?;
    // The replica sends nothing during a copy, and closes its side of the connection. It connects again once the copy
    // is in place.
    match timeout(REPLICA_SILENCE, messages.next()).await {
        Ok(Ok(None)) | Err(_) => Ok(()),
        Ok(Err(error)) => Err(error),
        Ok(Ok(Some(_))) => bail!("a replica sent a message after a copy"),
    }
}

/// Makes a copy, and says every second that the primary is still there, since that can take a while. A copy that a
/// connection that fails leaves behind is deleted when the primary starts again.
async fn make_copy(
    hub: &Arc<Hub>,
    writer: &mut (impl AsyncWrite + Unpin),
) -> anyhow::Result<Result<ReplicaCopy, nova_engine::EngineError>> {
    let engine = Arc::clone(&hub.engine);
    let mut making = task::spawn_blocking(move || engine.make_copy());
    let mut beat = interval(BEAT);
    loop {
        tokio::select! {
            made = &mut making => return Ok(made?),
            _ = beat.tick() => {
                let state = Message::State(StreamState {
                    clock_ms: now_ms(),
                    position: Position::new(hub.engine.replication_position().unwrap_or(0)),
                    last_limit_change: Position::new(hub.engine.last_limit_change()),
                    default_limit_ms: super::fit::limit_ms(hub.engine.default_retention()),
                });
                send(writer, &state).await?;
            }
        }
    }
}

/// Deletes a copy once it was sent, or couldn't be.
struct Removed {
    hub: Arc<Hub>,
    copy: ReplicaCopy,
}

impl Drop for Removed {
    fn drop(&mut self) {
        let engine = Arc::clone(&self.hub.engine);
        let copy = self.copy.clone();
        task::spawn_blocking(move || {
            if let Err(error) = engine.remove_copy(&copy) {
                warn!(%error, "can't delete a copy that was sent to a replica");
            }
        });
    }
}

/// Reads the files of a copy in parts, until they are all read or nobody waits for them.
fn read_parts(copy: &ReplicaCopy, parts: &mpsc::Sender<Message>) -> anyhow::Result<()> {
    for (number, file) in copy.files.iter().enumerate() {
        let path = copy.path.join(&file.path);
        let mut opened =
            File::open(&path).with_context(|| format!("failed to read {}", path.display()))?;
        let mut offset = 0;
        loop {
            let mut bytes = vec![0; PART_BYTES];
            let read = opened.read(&mut bytes)?;
            if read == 0 {
                break;
            }
            bytes.truncate(read);
            let part = Message::Data {
                file: u32::try_from(number)?,
                offset,
                bytes,
            };
            if parts.blocking_send(part).is_err() {
                return Ok(());
            }
            offset += read as u64;
        }
        ensure!(
            offset == file.len,
            "{} changed while it was sent",
            path.display()
        );
    }
    Ok(())
}

/// What a replica does with the parts of a copy.
enum Received {
    Part {
        file: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
    Done,
}

/// How many bytes of a copy that comes from the primary are written, and how many it has in all: 0 while none comes.
#[derive(Debug, Default)]
pub struct Progress {
    written: std::sync::atomic::AtomicU64,
    all: std::sync::atomic::AtomicU64,
}

impl Progress {
    /// Returns the bytes written and the bytes in all, while a copy comes.
    pub fn get(&self) -> Option<(u64, u64)> {
        use std::sync::atomic::Ordering::Relaxed;
        let all = self.all.load(Relaxed);
        (all > 0).then(|| (self.written.load(Relaxed).min(all), all))
    }

    fn add(&self, bytes: u64) {
        self.written
            .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Says that a copy comes until it is dropped.
struct Coming<'a>(&'a Progress);

impl<'a> Coming<'a> {
    fn new(progress: &'a Progress, all: u64) -> Self {
        use std::sync::atomic::Ordering::Relaxed;
        progress.written.store(0, Relaxed);
        // At least one byte, so that a copy without bytes also shows that it comes.
        progress.all.store(all.max(1), Relaxed);
        Self(progress)
    }
}

impl Drop for Coming<'_> {
    fn drop(&mut self) {
        self.0.all.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Receives a copy that begins with [`Message::Copy`], and makes it durable in [`INCOMING_NAME`]. The replica
/// puts it in place at its next start.
///
/// # Errors
///
/// Returns an error if the primary sends something else or damaged files, the connection fails, or the files can't be
/// written.
pub async fn receive_copy<R: AsyncRead + Unpin>(
    hub: &Arc<Hub>,
    messages: &mut Messages<R>,
    copy: Message,
) -> anyhow::Result<()> {
    let Message::Copy {
        stream,
        terms,
        position,
        checksum,
        files,
    } = copy
    else {
        bail!("the primary sent no copy");
    };
    #[cfg(test)]
    hub.hold_copy_before(6).await;
    let about = About {
        stream,
        terms,
        position,
        checksum,
    };
    hub.note_following(|following| {
        following.connected = true;
        following.failure = None;
    });
    {
        let state = hub.lock_state();
        ensure!(
            state.stream.is_none() || state.stream == about.stream,
            "the primary sends a copy of another stream than this replica follows"
        );
    }
    let directory = hub.directory().to_owned();
    for file in &files {
        relative_path(&file.path)?;
    }
    // A copy that the replica asked for only because a segment can't be read mustn't take points that only the replica
    // has.
    let checks_notes =
        hub.asks_for_lost() && !hub.wants_copy.load(std::sync::atomic::Ordering::Relaxed);
    let bytes = total_bytes(&files)?;
    hub.note_copy(&about);
    let _coming = Coming::new(&hub.copy_progress, bytes);
    info!(
        position = %about.position,
        files = files.len(),
        bytes,
        "receiving a copy of the database from the primary"
    );
    let (parts, received) = mpsc::channel(WAITING_PARTS);
    let writer = Arc::clone(hub);
    let writing = task::spawn_blocking(move || {
        // A copy that began before a promotion that failed may still be written.
        let _writer = writer
            .copy_writer
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let written = write_copy(&writer, &directory, &about, &files, checks_notes, received);
        // A copy that wasn't renamed takes no room: the next one begins from nothing, and a disk that is full may
        // have room again for a promotion. Nor does one that the server dropped once it became the primary.
        if written.is_err()
            && !writer.has_copy()
            && let Err(error) = remove_received(&directory)
        {
            warn!(
                error = format!("{error:#}"),
                "can't delete what a copy that failed left. The next copy or start does"
            );
        }
        written
    });
    let result = async {
        loop {
            let message = timeout(PRIMARY_SILENCE, messages.next())
                .await
                .context("the primary sent nothing for too long")??;
            let part = match message {
                Some(Message::Data {
                    file,
                    offset,
                    bytes,
                }) => Received::Part {
                    file,
                    offset,
                    bytes,
                },
                Some(Message::Copied { .. }) => Received::Done,
                Some(_) => bail!("the primary sent a message that doesn't belong to a copy"),
                None => bail!("the primary closed the connection during a copy"),
            };
            let is_done = matches!(part, Received::Done);
            if parts.send(part).await.is_err() || is_done {
                return Ok(());
            }
        }
    }
    .await;
    drop(parts);
    let written = writing.await?;
    result?;
    written
}

impl Hub {
    /// Notes where a copy from the primary that begins ends, and the primary's history, for what a promotion with the
    /// old data lacks.
    fn note_copy(&self, about: &About) {
        let address = self.primary_address();
        *self.lock_copying_from() = Some(CopyingFrom {
            address,
            terms: about.terms.clone(),
            copy: Some((about.position, now_ms())),
        });
    }

    /// Holds a copy before it begins, while tests ask for that at the step `at`, as [`Self::hold_copy`] does, but
    /// without keeping a thread. Until then the replica says why it can't follow, as before the copy.
    #[cfg(test)]
    async fn hold_copy_before(&self, at: u8) {
        use std::sync::atomic::Ordering;
        self.copy_reached.store(at, Ordering::Relaxed);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(45);
        while self.copy_held_at.load(Ordering::Relaxed) == at && std::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Holds a copy that is being written at the step `at`, while tests ask for that, for 45 seconds at most, so that a
    /// test that fails meanwhile ends, and one can outlast how long the primary waits after the last part.
    #[cfg(test)]
    fn hold_copy(&self, at: u8) {
        use std::sync::atomic::Ordering;
        self.copy_reached.store(at, Ordering::Relaxed);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(45);
        while self.copy_held_at.load(Ordering::Relaxed) == at && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// A copy that the disk has no room for: it would need `needed` bytes, with what `min_free_disk_bytes` keeps free, and
/// has `free`. Nothing of it was written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NoRoom {
    pub needed: u64,
    pub free: u64,
    /// When the replica asks for a copy again, as a Unix time in milliseconds, unless the disk has room before.
    pub next_try_ms: Option<i64>,
}

impl std::fmt::Display for NoRoom {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "DISK_FULL the copy from the primary needs {} bytes with what min_free_disk_bytes keeps free, and the disk \
             has {} bytes free. The data and the copy are on the disk at once until it is in place",
            self.needed, self.free
        )
    }
}

impl std::error::Error for NoRoom {}

impl Hub {
    /// Returns how many bytes the disk of the data directory has free for Nova.
    pub(super) fn free_bytes(&self) -> io::Result<u64> {
        #[cfg(test)]
        if let Some(free) = *self
            .free_bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Ok(free);
        }
        free_bytes_in(self.directory())
    }

    /// Returns how many bytes the disk keeps free for deleting and moving data: `min_free_disk_bytes`.
    pub(super) fn min_free_bytes(&self) -> u64 {
        self.engine
            .status()
            .disk
            .map_or(0, |disk| disk.minimum.bytes)
    }

    /// Returns a [`NoRoom`] for a copy of `copy_bytes` that is written already, and is deleted now, and a file of `bytes`
    /// beside it that doesn't fit.
    fn no_room_beside(&self, copy_bytes: u64, bytes: u64) -> anyhow::Error {
        let free = self.free_bytes().unwrap_or(0);
        NoRoom {
            needed: copy_bytes
                .saturating_add(bytes)
                .saturating_add(self.min_free_bytes()),
            free: free.saturating_add(copy_bytes),
            next_try_ms: None,
        }
        .into()
    }

    /// Fails with [`NoRoom`] unless the disk has room for a copy of `files`, and for its check, which restores it next
    /// to the data before it takes the data's place. Restored segments are links to those of the copy where the file
    /// system can do that, so only the small files take room twice. Without links, or after a copy failed its check
    /// because the disk was full, all of it does.
    fn check_copy_room(&self, files: &[CopiedFile]) -> anyhow::Result<()> {
        let total = total_bytes(files)?;
        let small = files.iter().filter(|file| !is_segment(&file.path));
        let small = small.map(|file| file.len).fold(0, u64::saturating_add);
        let failed = room_failed(self.directory());
        let links = failed == RoomFailed::No && nova_engine::can_link_in(self.directory());
        let room = match failed {
            RoomFailed::Yes(room) => room,
            RoomFailed::No => None,
        };
        let needed = copy_room(total, small, links, room, self.min_free_bytes());
        let free = self
            .free_bytes()
            .context("failed to find out how much room the disk has")?;
        if free < needed {
            return Err(NoRoom {
                needed,
                free,
                next_try_ms: None,
            }
            .into());
        }
        Ok(())
    }

    /// Fails with [`NoRoom`] unless the disk has room for `bytes` more.
    fn check_room(&self, bytes: u64) -> anyhow::Result<()> {
        let needed = bytes.saturating_add(self.min_free_bytes());
        let free = self
            .free_bytes()
            .context("failed to find out how much room the disk has")?;
        if free < needed {
            return Err(NoRoom {
                needed,
                free,
                next_try_ms: None,
            }
            .into());
        }
        Ok(())
    }
}

/// Notes that a copy failed its check because the disk was full, so that the next one needs the room to check it
/// without links. The note only saves a copy that would fail again: on a disk that was just full, a note that can't be
/// written is worth a warning, and the replica goes on without it.
fn note_room_failed(directory: &Path, free: Option<u64>) {
    let path = directory.join(ROOM_FAILED_NAME);
    let room = free.map(|free| format!("{free}\n")).unwrap_or_default();
    if let Err(error) = write_durably(&path, room.as_bytes()) {
        warn!(
            error = format!("{error:#}"),
            "can't note that the copy failed its check because the disk was full, so the next copy may come with too \
             little room for its check, and fail the same way"
        );
    }
}

/// Whether a copy failed its check because the disk was full.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoomFailed {
    No,
    /// With the room that the copy had, if the note says it. A note that can't be read says nothing more than that it is
    /// there.
    Yes(Option<u64>),
}

fn room_failed(directory: &Path) -> RoomFailed {
    let path = directory.join(ROOM_FAILED_NAME);
    if !path.exists() {
        return RoomFailed::No;
    }
    let read = nova_engine::read_whole(&path, 64).ok();
    RoomFailed::Yes(read.and_then(|bytes| String::from_utf8(bytes).ok()?.trim().parse().ok()))
}

/// Returns how many bytes the disk needs free for a copy of `total` bytes, whose files other than segments have `small`,
/// and its check, which restores it next to the data before it takes the data's place. Restored segments are links to
/// those of the copy if `links`, so only the small files take room twice. After a copy with `failed` bytes of room failed
/// its check, the next one waits until there is more, since the same copy would fail the same way.
fn copy_room(total: u64, small: u64, links: bool, failed: Option<u64>, min_free: u64) -> u64 {
    let checked = if links { small } else { total };
    let needed = total.saturating_add(checked).saturating_add(min_free);
    failed.map_or(needed, |failed| needed.max(failed.saturating_add(1)))
}

/// Returns how many bytes the disk of `directory` has free for Nova.
fn free_bytes_in(directory: &Path) -> io::Result<u64> {
    Ok(nova_engine::disk_space(directory)?.free_bytes)
}

/// Returns whether a path of a copy is that of a segment.
fn is_segment(path: &str) -> bool {
    // Nova names its segments itself, always in small letters.
    path.strip_prefix("segments/").is_some_and(|name| {
        !name.contains('/')
            && Path::new(name)
                .extension()
                .is_some_and(|kind| kind == "seg")
    })
}

/// Returns how many bytes the files of a copy have together, which no disk has room for if the sum is too large.
fn total_bytes(files: &[CopiedFile]) -> anyhow::Result<u64> {
    files
        .iter()
        .try_fold(0_u64, |total, file| total.checked_add(file.len))
        .context("the files of the copy are larger than any disk")
}

/// Returns a path of a copy as one in the data directory, if it stays in there.
fn relative_path(path: &str) -> anyhow::Result<PathBuf> {
    let relative = PathBuf::from(path);
    let is_plain = !path.is_empty()
        && relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    ensure!(is_plain, "the primary sent a file with the path {path:?}");
    Ok(relative)
}

fn write_copy(
    hub: &Hub,
    directory: &Path,
    about: &About,
    files: &[CopiedFile],
    checks_notes: bool,
    mut parts: mpsc::Receiver<Received>,
) -> anyhow::Result<()> {
    ensure!(
        !hub.has_copy(),
        "a copy that is complete goes in place already"
    );
    let partial = directory.join(PARTIAL_NAME);
    remove_all(&partial)?;
    remove_copy(directory)?;
    // Once what an earlier copy left is gone, the copy beside the data must fit, before anything is written.
    hub.check_copy_room(files)?;
    hub.note_following(|following| following.room = None);
    let root = partial.join(FILES_NAME);
    fs::create_dir_all(&root).with_context(|| format!("failed to create {}", root.display()))?;
    let mut open: Option<(u32, File, u64)> = None;
    let mut are_notes_checked = !checks_notes;
    // The notes come before the segments, since the files come in the order of their paths.
    let notes_file = files
        .iter()
        .position(|file| file.path == nova_engine::GAPS_FILE_NAME);
    loop {
        let Some(part) = parts.blocking_recv() else {
            bail!("the copy ended early");
        };
        ensure!(
            hub.role() == Role::Replica,
            "this server isn't a replica anymore, so it drops the copy"
        );
        #[cfg(test)]
        if open.is_none() {
            hub.hold_copy(3);
        }
        let (number, offset, bytes) = match part {
            Received::Done => break,
            Received::Part {
                file,
                offset,
                bytes,
            } => (file, offset, bytes),
        };
        let Some(file) = files.get(number as usize) else {
            bail!("the primary sent part of file {number}, which the copy doesn't have");
        };
        if open.as_ref().is_none_or(|(open, ..)| *open != number) {
            let has_notes = notes_file.is_none_or(|at| at < number as usize);
            if !are_notes_checked && has_notes && file.path.starts_with("segments/") {
                check_notes(hub, &root)?;
                are_notes_checked = true;
            }
            let path = root.join(relative_path(&file.path)?);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let created = OpenOptions::new().write(true).create_new(true).open(&path);
            let created =
                created.with_context(|| format!("failed to create {}", path.display()))?;
            if let Some((_, done, _)) = open.replace((number, created, 0)) {
                done.sync_all()?;
            }
        }
        let (_, opened, written) = open.as_mut().expect("opened above");
        ensure!(
            offset == *written && *written + bytes.len() as u64 <= file.len,
            "the primary sent a part of {} at the wrong place",
            file.path
        );
        #[cfg(test)]
        if hub
            .copy_disk_full
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(io::Error::from(io::ErrorKind::StorageFull))
                .context(format!("failed to write {}", file.path));
        }
        opened.write_all(&bytes)?;
        *written += bytes.len() as u64;
        hub.copy_progress.add(bytes.len() as u64);
    }
    if let Some((_, done, _)) = open {
        done.sync_all()?;
    }
    if !are_notes_checked {
        check_notes(hub, &root)?;
    }
    if !checks_notes {
        keep_what_the_copy_lacks(hub, directory, &root, files)?;
    }
    finish_copy(hub, directory, about, files)
}

/// Sets aside the points of this replica that a copy lacks, by its notes, unless the replica says that it lacks them
/// too. They go to a file in `replaced`, which is complete and on the disk before the copy is renamed, so before it
/// goes in place. The copy is kept, since the replica needs it
/// to follow. If the disk has no room for the file beside the copy and what `min_free_disk_bytes` keeps free, the copy
/// is dropped, and the replica asks for it again once the disk has room for both.
fn keep_what_the_copy_lacks(
    hub: &Hub,
    directory: &Path,
    root: &Path,
    files: &[CopiedFile],
) -> anyhow::Result<()> {
    let lacking = hub
        .engine
        .lacks_beyond(root)
        .context("can't read the notes of the copy from the primary")?;
    if lacking.is_empty() {
        return Ok(());
    }
    let copy_bytes: u64 = files.iter().map(|file| file.len).sum();
    let bytes = aside::lacked_bytes(&hub.engine, &lacking)
        .context("can't read the points that the copy from the primary lacks")?;
    if bytes == 0 {
        return Ok(());
    }
    #[cfg(test)]
    hub.hold_copy(4);
    if hub.check_room(bytes).is_err() {
        return Err(hub.no_room_beside(copy_bytes, bytes));
    }
    let set_aside = match aside::set_aside_lacked(&hub.engine, directory, &lacking) {
        Ok(set_aside) => set_aside,
        Err(error) if is_disk_full(&error) => return Err(hub.no_room_beside(copy_bytes, bytes)),
        Err(error) => {
            return Err(
                error.context("can't set aside the points that the copy from the primary lacks")
            );
        }
    };
    if let Some((path, summary)) = set_aside {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        warn!(
            file = %path.display(),
            "the copy from the primary may lack {} that this replica has, by the series and times that its notes name, \
             so they are set aside before the copy goes in place. nova-server changes lists them",
            summary.describe()
        );
        hub.note_lacked(&name, &summary);
        #[cfg(test)]
        hub.hold_copy(5);
    }
    ensure!(
        hub.role() == Role::Replica,
        "this server isn't a replica anymore, so it drops the copy"
    );
    Ok(())
}

/// Returns whether a disk had no room.
fn is_disk_full(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::StorageFull)
    })
}

/// Drops a copy whose notes say that it lacks points which this replica doesn't say it lacks: in place of the
/// replica's data, it would take them. The replica keeps its data and follows the primary again. So it does if they
/// can't be read, and asks again a day after it asked, as for any copy that it asks for because a segment can't be read.
fn check_notes(hub: &Hub, root: &Path) -> anyhow::Result<()> {
    let lacking = match hub.engine.lacks_beyond(root) {
        Ok(lacking) => lacking,
        Err(error) => {
            hub.end_lost_copy();
            return Err(error).context(
                "can't read the notes of the copy from the primary, so the replica keeps its own data and drops the \
                 copy",
            );
        }
    };
    if lacking.is_empty() {
        return Ok(());
    }
    hub.drop_lost_copy(&lacking);
    bail!(
        "the copy from the primary lacks points that this replica still has, so the replica keeps its own data and \
         drops the copy"
    )
}

/// Checks every file of a copy that was written, and renames it, so that it goes in place.
fn finish_copy(
    hub: &Hub,
    directory: &Path,
    about: &About,
    files: &[CopiedFile],
) -> anyhow::Result<()> {
    let partial = directory.join(PARTIAL_NAME);
    let root = partial.join(FILES_NAME);
    for file in files {
        let path = root.join(relative_path(&file.path)?);
        let (len, checksum) = match file_checksum(&path) {
            Ok(found) => found,
            // An empty file has no parts.
            Err(error) if error.kind() == io::ErrorKind::NotFound && file.len == 0 => {
                nova_engine::create_replacing(&path)?.sync_all()?;
                (0, crc32fast::hash(&[]))
            }
            Err(error) => return Err(error).context(format!("failed to read {}", path.display())),
        };
        ensure!(
            (len, checksum) == (file.len, file.checksum),
            "{} of the copy is damaged",
            file.path
        );
    }
    sync_directories(&root)?;
    write_durably(&partial.join(ABOUT_NAME), &about.encode())?;
    #[cfg(test)]
    hub.hold_copy(1);
    // Once it is renamed, the server puts it in place: not while a person promotes it with its old data, and not once
    // it is the primary.
    let gate = hub.lock_gate();
    let gate = hub
        .copy_gate_opened
        .wait_while(gate, |closed| *closed)
        .unwrap_or_else(PoisonError::into_inner);
    ensure!(
        hub.role() == Role::Replica,
        "this server became the primary, so it drops the copy"
    );
    let incoming = directory.join(INCOMING_NAME);
    fs::rename(&partial, &incoming)
        .and_then(|()| sync_parent(&incoming))
        .with_context(|| format!("failed to rename {}", partial.display()))?;
    drop(gate);
    #[cfg(test)]
    hub.hold_copy(2);
    // Here, and not where the copy was received: a promotion that held the old data and failed may have ended that.
    info!("the copy is complete, and goes in place of the data at the next start");
    hub.copy_is_ready();
    Ok(())
}

/// Makes the names of all files under a directory durable.
fn sync_directories(root: &Path) -> io::Result<()> {
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            }
        }
        File::open(&directory)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use nova_replication::{ReplicationState, Role};
    use tempfile::tempdir;

    use super::*;

    /// The note that a copy failed for room only saves work: a note that can't be written doesn't stop the server.
    #[test]
    fn a_note_of_a_full_disk_that_cant_be_written_is_only_a_warning() {
        let directory = tempdir().unwrap();
        let path = directory.path().join(ROOM_FAILED_NAME);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inside"), b"").unwrap();
        note_room_failed(directory.path(), Some(5));
        assert!(path.is_dir());
        fs::remove_dir_all(&path).unwrap();
        note_room_failed(directory.path(), Some(5));
        assert!(path.is_file());
    }

    /// The note says how much room the copy that failed had, if that was known. Without it, or from a build that wrote
    /// none, the note is still there.
    #[test]
    fn a_note_of_a_full_disk_says_how_much_room_there_was() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        assert_eq!(room_failed(directory), RoomFailed::No);
        note_room_failed(directory, Some(12_345));
        assert_eq!(room_failed(directory), RoomFailed::Yes(Some(12_345)));
        note_room_failed(directory, None);
        assert_eq!(room_failed(directory), RoomFailed::Yes(None));
        fs::write(directory.join(ROOM_FAILED_NAME), b"no number").unwrap();
        assert_eq!(room_failed(directory), RoomFailed::Yes(None));
    }

    /// A copy needs room for itself and its check, and after one failed its check for room, more room than it had.
    #[test]
    fn the_room_for_a_copy_counts_its_check() {
        // With links only the small files take room twice, without them all of it does.
        assert_eq!(copy_room(100, 10, true, None, 5), 115);
        assert_eq!(copy_room(100, 10, false, None, 5), 205);
        // The same room as the copy that failed isn't enough, whatever the rest says.
        assert_eq!(copy_room(100, 10, false, Some(1_000), 5), 1_001);
        assert_eq!(copy_room(100, 10, false, Some(50), 5), 205);
        assert_eq!(copy_room(u64::MAX, 10, false, Some(u64::MAX), 5), u64::MAX);
    }

    #[test]
    fn only_segments_of_a_copy_count_as_segments() {
        assert!(is_segment("segments/00000000000000000001.seg"));
        for path in [
            "segments/MANIFEST",
            "RULES",
            "segments/x/1.seg",
            "1.seg",
            "segments/1.index",
        ] {
            assert!(!is_segment(path), "{path}");
        }
    }

    #[test]
    fn the_files_of_a_copy_are_added_up_without_wrapping_around() {
        let file = |len| CopiedFile {
            path: "segments/MANIFEST".to_owned(),
            len,
            checksum: 0,
        };
        assert_eq!(total_bytes(&[file(1), file(2)]).unwrap(), 3);
        assert_eq!(total_bytes(&[]).unwrap(), 0);
        let error = total_bytes(&[file(u64::MAX), file(2)]).unwrap_err();
        assert!(
            error.to_string().contains("larger than any disk"),
            "{error}"
        );
    }

    #[test]
    fn only_paths_inside_the_data_directory_are_taken() {
        for path in ["segments/1.seg", "MANIFEST"] {
            assert!(relative_path(path).is_ok(), "{path}");
        }
        for path in [
            "",
            "/etc/passwd",
            "../outside",
            "segments/../../outside",
            "./here",
        ] {
            assert!(relative_path(path).is_err(), "{path}");
        }
    }

    #[test]
    fn what_a_replica_knows_about_a_copy_is_kept_as_it_was() {
        let state = ReplicationState::new_primary().unwrap();
        let about = About {
            stream: state.stream,
            terms: state.terms,
            position: Position::new(42),
            checksum: 7,
        };
        assert_eq!(About::decode(&about.encode()).unwrap(), about);
        assert!(About::decode(b"no copy").is_err());
        assert!(About::decode(&[about.encode(), vec![0]].concat()).is_err());

        let directory = tempdir().unwrap();
        let path = directory.path().join(COPIED_NAME);
        assert_eq!(About::read(&path).unwrap(), None);
        write_durably(&path, &about.encode()).unwrap();
        assert_eq!(About::read(&path).unwrap(), Some(about));
        fs::write(&path, b"damaged").unwrap();
        assert!(About::read(&path).is_err());
    }

    #[test]
    fn what_an_interrupted_copy_leaves_is_deleted_and_a_copy_of_another_stream_is_refused() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let state_path = directory.join(nova_replication::STATE_FILE_NAME);
        let mut state = ReplicationState::new_primary().unwrap();
        state.role = Role::Replica;

        // A copy that wasn't complete, and the empty directory of one that was put in place, with what was restored of
        // it and what a stop left while that was deleted.
        let installing = directory.join(nova_engine::INSTALLING_DIRECTORY_NAME);
        let set_aside = directory.join(nova_engine::SET_ASIDE_DIRECTORY_NAME);
        fs::create_dir_all(directory.join(PARTIAL_NAME).join(FILES_NAME)).unwrap();
        fs::create_dir_all(directory.join(INCOMING_NAME)).unwrap();
        fs::create_dir_all(installing.join("segments")).unwrap();
        fs::create_dir_all(set_aside.join("segments")).unwrap();
        fs::create_dir_all(directory.join(DELETED_COPY_NAME).join(FILES_NAME)).unwrap();
        fs::write(directory.join(DELETED_COPY_NAME).join(ABOUT_NAME), b"").unwrap();
        assert_eq!(
            install(
                directory,
                &state_path,
                &mut state,
                nova_engine::DiskLimits::default()
            )
            .unwrap(),
            None
        );
        for gone in [PARTIAL_NAME, INCOMING_NAME, DELETED_COPY_NAME] {
            assert!(!directory.join(gone).exists(), "{gone}");
        }
        assert!(!installing.exists() && !set_aside.exists());

        // A server that isn't a replica deletes what was restored too, unless it is being moved into place.
        fs::create_dir_all(installing.join("segments")).unwrap();
        fs::write(directory.join(nova_engine::MOVING_COPY_FILE_NAME), b"").unwrap();
        remove_received(directory).unwrap();
        assert!(installing.exists());
        fs::remove_file(directory.join(nova_engine::MOVING_COPY_FILE_NAME)).unwrap();
        remove_received(directory).unwrap();
        assert!(!installing.exists() && !set_aside.exists());

        // A complete copy of another stream stays, so that nothing is lost.
        let other = ReplicationState::new_primary().unwrap();
        let about = About {
            stream: other.stream,
            terms: other.terms,
            position: Position::new(3),
            checksum: 0,
        };
        let incoming = directory.join(INCOMING_NAME);
        fs::create_dir_all(incoming.join(FILES_NAME)).unwrap();
        write_durably(&incoming.join(ABOUT_NAME), &about.encode()).unwrap();
        let error = install(
            directory,
            &state_path,
            &mut state,
            nova_engine::DiskLimits::default(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("another stream"), "{error}");
        assert!(incoming.join(ABOUT_NAME).exists());
    }

    /// A copy is renamed before it is deleted, so that no part of it can seem complete, and stays whole if it can't be.
    #[cfg(unix)]
    #[test]
    fn a_copy_is_renamed_before_it_is_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().unwrap();
        let directory = directory.path();
        let incoming = directory.join(INCOMING_NAME);
        fs::create_dir_all(incoming.join(FILES_NAME)).unwrap();
        fs::write(incoming.join(FILES_NAME).join("BACKUP"), b"").unwrap();
        fs::write(incoming.join(ABOUT_NAME), b"").unwrap();
        // Where no name can change, nothing is deleted.
        let parent = directory.join("locked");
        fs::create_dir(&parent).unwrap();
        fs::rename(&incoming, parent.join(INCOMING_NAME)).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();
        let refused = remove_copy(&parent);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        // Root may change any name.
        if !rustix::process::geteuid().is_root() {
            assert!(refused.is_err());
            assert!(parent.join(INCOMING_NAME).join(ABOUT_NAME).exists());
            assert!(
                parent
                    .join(INCOMING_NAME)
                    .join(FILES_NAME)
                    .join("BACKUP")
                    .exists()
            );
        }
        // A copy that was deleted, and one that is deleted, are gone.
        fs::create_dir_all(directory.join(DELETED_COPY_NAME).join(FILES_NAME)).unwrap();
        fs::rename(parent.join(INCOMING_NAME), &incoming).ok();
        remove_copy(directory).unwrap();
        for gone in [INCOMING_NAME, DELETED_COPY_NAME] {
            assert!(!directory.join(gone).exists(), "{gone}");
        }
        remove_copy(directory).unwrap();
    }

    /// A copy that fails its check changes nothing, is deleted, and makes the replica wait longer before each next one.
    #[test]
    fn a_copy_that_fails_its_check_is_deleted_and_changes_nothing() {
        let directory = tempdir().unwrap();
        let directory = directory.path();
        let state_path = directory.join(nova_replication::STATE_FILE_NAME);
        let mut state = ReplicationState::new_primary().unwrap();
        state.role = Role::Replica;
        let before = state.clone();
        let about = About {
            stream: state.stream,
            terms: state.terms.clone(),
            position: Position::new(3),
            checksum: 0,
        };
        let incoming = directory.join(INCOMING_NAME);
        let mut waits = Vec::new();
        for _ in 0..2 {
            // Not a copy that can be restored: its list of files is damaged.
            fs::create_dir_all(incoming.join(FILES_NAME)).unwrap();
            fs::write(incoming.join(FILES_NAME).join("BACKUP"), b"damaged").unwrap();
            write_durably(&incoming.join(ABOUT_NAME), &about.encode()).unwrap();
            assert_eq!(
                install(
                    directory,
                    &state_path,
                    &mut state,
                    nova_engine::DiskLimits::default()
                )
                .unwrap(),
                None
            );
            assert!(!incoming.exists());
            assert!(!directory.join(COPIED_NAME).exists());
            assert!(!state_path.exists());
            assert_eq!(state, before);
            let bad = super::super::bad_copy::BadCopies::read(directory).unwrap();
            waits.push((bad.copies, bad.wait_ms));
        }
        assert_eq!(waits[0].0, 1);
        assert_eq!(waits[1], (2, waits[0].1 * 2));
    }
}

#[cfg(test)]
#[path = "install_stops_tests.rs"]
mod install_stops_tests;
