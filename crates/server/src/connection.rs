//! One client's connection.
//!
//! A client can send requests without waiting for the answers to earlier ones. Writes that arrive
//! together are stored together, and every other command waits until the writes before it are visible.
//! Answers are always in the order of the requests.
//!
//! What carries the bytes can be anything that reads and writes, not only TCP. A writer may keep what it was
//! given until it is flushed, as encryption does.

use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    mem,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use nova_engine::{EngineError, key_bytes};
use nova_metrics::{Counter, Entered};
use nova_protocol::{
    Command, Hello, Login, NEWEST_PROTOCOL, NO_PLACE, OLDEST_PROTOCOL, parse, parse_auth,
    parse_hello,
    resp::{self, MalformedRequest, Reply, Start, Version},
    timeseries::{CreateOptions, TimeSeriesCommand},
};
use nova_types::SeriesKey;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{AcquireError, Notify, OwnedSemaphorePermit, Semaphore, futures::Notified, watch},
    time::{self, sleep_until, timeout},
};

use crate::{
    LOGIN_TIMEOUT, ServerLimits, Services, TLS_FIRST_BYTE, VERSION,
    admin::{self, Client, Description, Running, Written},
    commands::{self, Prepared, Refusal},
    features::features,
    incoming::{AHEAD_BYTES, BASE_BYTES, Overdue, Room, Taken},
    logins::{Account, Entry, Fingerprint, LoginError, Seat, ViewStamp},
    monitor::RequestKind,
    redis::{self, Connection},
    replication, rollups,
    slots::Slot,
    timeseries::{self, WriteAnswer, Writes},
    users::{self, Right, Rights, View, changes_data, check_metrics, right_for, right_needed},
    writer::{Collected, Collector, CommitError, Parts},
};

static NEXT_ID: AtomicI64 = AtomicI64::new(1);
/// Requests whose writes wait to be stored take at most about this much memory in a connection, without the memory of
/// the writes themselves, which the queue of the writer bounds. Beyond it, the connection answers them before it
/// reads on. That is like the bound on answers that a client didn't take, and lies at over 100,000 requests.
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
/// Commands that create series are carried out once they take this many bytes of memory, even if more follow.
const MAX_CREATION_BYTES: usize = 256 * 1024;
/// How much memory for answers a connection keeps once they were sent.
const KEPT_OUTPUT_BYTES: usize = 64 * 1024;
/// Answers are sent once there are this many bytes, or no more requests.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// Requests wait once this many bytes of answers were not taken by the client. Many clients send all
/// requests of a pipeline before they read the first answer, so this decides how long one can be.
pub const MAX_UNSENT_BYTES: usize = 16 * 1024 * 1024;
/// From this length on, an answer takes the place of the empty output instead of being copied into it. Shorter ones
/// are copied, so that the output keeps its room for the next.
const LONG_ANSWER_BYTES: usize = 64 * 1024;

/// How long a client can accept no bytes of an answer before it has logged in.
const GUEST_STALL_TIMEOUT: Duration = Duration::from_secs(1);
/// The longest request before that.
const MAX_GUEST_REQUEST_BYTES: usize = 1024;
/// The connection is closed once this many bytes of answers were not taken by the client before that.
const MAX_GUEST_UNSENT_BYTES: usize = 256 * 1024;
/// The connection is closed after this many wrong passwords.
const MAX_WRONG_PASSWORDS: u32 = 3;

/// How many bytes of answers can wait in this way for all clients together in tests, without the first
/// [`MAX_OUTPUT_BYTES`] of each.
const MAX_TOTAL_UNSENT_BYTES: usize = if cfg!(test) {
    2 * 1024 * 1024
} else {
    crate::MAX_WAITING_BYTES
};

/// The memory for answers that clients don't take yet, without the first few bytes of each.
#[derive(Debug)]
pub struct Unsent {
    bytes: AtomicUsize,
    /// The most that they can take, and that while memory isn't short.
    limit: AtomicUsize,
    base: usize,
    /// Wakes connections that wait for room.
    freed: Notify,
    /// Lets one connection at a time go on without room.
    turn: Arc<Semaphore>,
    /// How many answers found no room.
    without_room: Counter,
    /// How many of them had to be given up.
    refused: Counter,
}

impl Default for Unsent {
    fn default() -> Self {
        Self::new(MAX_TOTAL_UNSENT_BYTES)
    }
}

impl Unsent {
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: AtomicUsize::new(0),
            limit: AtomicUsize::new(limit),
            base: limit,
            freed: Notify::new(),
            turn: Arc::new(Semaphore::new(1)),
            without_room: Counter::default(),
            refused: Counter::default(),
        }
    }

    /// Lowers the limit to a half for each step, while memory is short. Answers that take more already go on.
    pub fn set_share(&self, steps: u8) {
        self.limit.store(self.base >> steps, Ordering::Relaxed);
    }

    /// Changes the limit of the answers of one user. Answers that take more already go on.
    pub fn set_limit(&self, limit: usize) {
        self.limit.store(limit, Ordering::Relaxed);
        self.freed.notify_waiters();
    }

    /// The most that they can take while memory isn't short.
    pub const fn most(&self) -> usize {
        self.base
    }

    /// How many bytes are taken now.
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// How many bytes can be taken now, which is less while memory is short.
    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::Relaxed)
    }

    /// How many answers found no room since the start. They waited for it, or for the turn to go on without.
    pub fn without_room(&self) -> u64 {
        self.without_room.get()
    }

    /// How many answers found no room in time since the start, so that their query was refused or their connection
    /// closed.
    pub fn refused(&self) -> u64 {
        self.refused.get()
    }

    /// Takes more memory even if there isn't room for it, for an answer that exists already.
    fn add(&self, bytes: usize) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Takes more memory. Returns false, and changes nothing, if there would be too many bytes in all.
    fn take(&self, bytes: usize) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        let add = |total: usize| {
            let total = total.checked_add(bytes)?;
            (total <= limit).then_some(total)
        };
        let added = self
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, add);
        added.is_ok()
    }

    /// Takes memory for one answer, for which this waits if there isn't enough. Returns `None` if that takes too long.
    pub async fn hold(self: &Arc<Self>, bytes: usize, wait: Duration) -> Option<Held> {
        let held = |bytes, turn| Held {
            total: Arc::clone(self),
            bytes,
            turn,
            user: None,
        };
        let bytes = bytes.saturating_sub(MAX_OUTPUT_BYTES);
        // Most answers are small enough, or there is room for them, and need no clock.
        if bytes == 0 || self.take(bytes) {
            return Some(held(bytes, None));
        }
        self.without_room.increment();
        let turn = Arc::clone(&self.turn).acquire_owned();
        let until = time::Instant::now() + wait;
        tokio::pin!(turn);
        loop {
            // It notices everything that is freed from here on.
            let freed = self.freed.notified();
            if self.take(bytes) {
                return Some(held(bytes, None));
            }
            tokio::select! {
                turn = &mut turn => return turn.ok().map(|turn| held(0, Some(turn))),
                () = freed => {}
                () = sleep_until(until) => {
                    self.refused.increment();
                    return None;
                }
            }
        }
    }

    /// Takes memory for one answer from the part of its user as well, first from that. Returns `None` if either takes
    /// too long.
    pub async fn hold_for(
        self: &Arc<Self>,
        user: Option<&Arc<Self>>,
        bytes: usize,
        wait: Duration,
    ) -> Option<Held> {
        let of_user = match user {
            Some(user) => Some(Box::new(user.hold(bytes, wait).await?)),
            None => None,
        };
        let mut held = self.hold(bytes, wait).await?;
        held.user = of_user;
        Some(held)
    }

    fn free(&self, bytes: usize) {
        if bytes > 0 {
            self.bytes.fetch_sub(bytes, Ordering::Relaxed);
            self.freed.notify_waiters();
        }
    }
}

/// What one connection takes of one limit.
#[derive(Default)]
struct Share {
    bytes: usize,
    /// Set if the last change found no room.
    is_full: bool,
    /// Lets the connection go on without room, which only one at a time of this limit may.
    turn: Option<OwnedSemaphorePermit>,
}

impl Share {
    /// Changes the bytes that it takes, which ends a turn. Returns false, and changes nothing, if there is no room.
    fn resize(&mut self, unsent: &Unsent, bytes: usize) -> bool {
        if bytes <= self.bytes {
            unsent.free(self.bytes - bytes);
        } else if !unsent.take(bytes - self.bytes) {
            // It tries again and again until there is room. An answer that brought its turn was counted before.
            if !self.is_full && self.turn.is_none() {
                unsent.without_room.increment();
            }
            self.is_full = true;
            return false;
        }
        self.bytes = bytes;
        self.is_full = false;
        self.turn = None;
        true
    }

    /// Whether it has room, or the turn to go on without.
    const fn may_go_on(&self) -> bool {
        !self.is_full || self.turn.is_some()
    }

    /// Takes over what was taken for an answer.
    fn adopt(&mut self, held: &mut Held) {
        self.bytes += mem::take(&mut held.bytes);
        if let Some(turn) = held.turn.take() {
            self.turn = Some(turn);
        }
    }
}

/// Waits for a notification, or forever without one.
async fn notified_or_never(notified: Option<Notified<'_>>) {
    match notified {
        Some(notified) => notified.await,
        None => std::future::pending().await,
    }
}

/// A turn that a connection waits for.
type Waiting = Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, AcquireError>> + Send>>;

/// The part of one connection, of the limit of all clients and of the one of its user. Each counts the bytes for
/// which it had room. A connection that has none goes on only if it has the turn of each limit that is full. It takes
/// them in one order, its user's first, so that no two connections wait for each other.
struct Reservation<'a> {
    total: &'a Unsent,
    of_total: Share,
    /// What the answers of the user that the connection logged in as take, and the part of this connection.
    user: Option<(Arc<Unsent>, Share)>,
    /// The turn that this waits for: whether it is the one of the user, and how it waits.
    waiting: Option<(bool, Waiting)>,
}

impl<'a> Reservation<'a> {
    const fn new(total: &'a Unsent) -> Self {
        Self {
            total,
            of_total: Share {
                bytes: 0,
                is_full: false,
                turn: None,
            },
            user: None,
            waiting: None,
        }
    }

    /// Changes the size of this part in each limit that has room for it, which ends the turn there. Returns false
    /// if one hasn't.
    fn resize(&mut self, bytes: usize) -> bool {
        let of_user = match &mut self.user {
            Some((user, share)) => share.resize(user, bytes),
            None => true,
        };
        let of_total = self.of_total.resize(self.total, bytes);
        of_user && of_total
    }

    /// Whether the connection may go on: it has room, or the turn, in each limit.
    fn may_go_on(&self) -> bool {
        let of_user = self
            .user
            .as_ref()
            .is_none_or(|(_, share)| share.may_go_on());
        of_user && self.of_total.may_go_on()
    }

    /// Returns the turn that the connection needs next, the user's first. While it needs that one, it gives back the
    /// turn of all clients, so that whoever has the user's turn can get that one.
    fn needed_turn(&mut self) -> Option<(bool, Arc<Semaphore>)> {
        if let Some((user, share)) = &self.user
            && !share.may_go_on()
        {
            self.of_total.turn = None;
            return Some((true, Arc::clone(&user.turn)));
        }
        (!self.of_total.may_go_on()).then(|| (false, Arc::clone(&self.total.turn)))
    }

    /// Counts that the connection is closed because it found no room, for the limit that it waited for.
    fn count_refused(&self) {
        match &self.user {
            Some((user, share)) if !share.may_go_on() => user.refused.increment(),
            _ => self.total.refused.increment(),
        }
    }

    /// Waits for the turn that the connection needs, and keeps it. Waits forever if it needs none, and keeps its
    /// place in the queue for a turn until it has it, or needs another.
    async fn take_turn(&mut self) -> Result<(), AcquireError> {
        let Some((is_user, semaphore)) = self.needed_turn() else {
            self.waiting = None;
            return std::future::pending().await;
        };
        if self
            .waiting
            .as_ref()
            .is_none_or(|(waits_for, _)| *waits_for != is_user)
        {
            self.waiting = Some((is_user, Box::pin(semaphore.acquire_owned())));
        }
        let (_, waiting) = self.waiting.as_mut().expect("it was just set");
        let turn = waiting.await?;
        self.waiting = None;
        match &mut self.user {
            Some((_, share)) if is_user => share.turn = Some(turn),
            _ => self.of_total.turn = Some(turn),
        }
        Ok(())
    }

    /// Counts this part for another user, or for none. Its bytes move there, also if they are more than it may have.
    fn set_user(&mut self, user: Option<Arc<Unsent>>) {
        if let Some((old, share)) = self.user.take() {
            old.free(share.bytes);
        }
        self.waiting = None;
        self.user = user.map(|user| {
            let bytes = self.of_total.bytes;
            user.add(bytes);
            let share = Share {
                bytes,
                ..Share::default()
            };
            (user, share)
        });
    }

    /// What the answers of the connection's user take, if it logged in.
    fn user(&self) -> Option<&Arc<Unsent>> {
        self.user.as_ref().map(|(user, _)| user)
    }

    /// Takes over the memory that was taken for an answer, which is now part of those of this connection. The next
    /// change of the size makes the parts the same again.
    fn adopt(&mut self, mut held: Held) {
        self.of_total.adopt(&mut held);
        // The part of another user, if the user changed while the answer was made, is given back.
        if let (Some((user, share)), Some(of_user)) = (&mut self.user, &mut held.user)
            && Arc::ptr_eq(&of_user.total, user)
        {
            share.adopt(of_user);
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.total.free(self.of_total.bytes);
        if let Some((user, share)) = &self.user {
            user.free(share.bytes);
        }
    }
}

/// The memory of an answer that was finished before any of it is sent.
pub struct Held {
    total: Arc<Unsent>,
    bytes: usize,
    /// Set if there are more answers than there is room for.
    turn: Option<OwnedSemaphorePermit>,
    /// The same bytes in the part of the user who asked, if it has one.
    user: Option<Box<Held>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.total.free(self.bytes);
    }
}

/// Refuses a connection because there are too many, with the same line in every protocol.
pub async fn reject(stream: &mut TcpStream) -> anyhow::Result<()> {
    stream.write_all(NO_PLACE.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Returns the answer to a client that doesn't encrypt its connection although it has to. Its first byte says which
/// protocol it speaks.
#[cfg(feature = "tls")]
pub fn refuse_unencrypted(refusal: &Refusal, first: u8) -> String {
    if first == b'*' {
        format!("-{}\r\n", refusal.to_resp())
    } else {
        format!("{refusal}\n")
    }
}

/// Answers requests until the client leaves, the server shuts down, or another client needs the place.
pub async fn serve(
    reader: impl AsyncRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    services: &Services,
    shutdown: watch::Receiver<bool>,
    limits: ServerLimits,
    slot: &Slot,
) -> anyhow::Result<()> {
    let metrics = &services.monitor.metrics;
    let _connected = metrics.connections.enter();
    metrics.connections_accepted.increment();
    let mut session = Session::new(reader, writer, services, shutdown, limits, slot);
    session.forget_login(slot.accepted());
    loop {
        let end = session.answer_all().await? || *session.shutdown.borrow();
        if end {
            session.leave_requests();
        } else if session.read_on().await? {
            continue;
        }
        session.finish_writes().await;
        if end {
            session.send().await?;
            if let (Some(from), Some(hub)) = (session.voting.take(), &services.replication) {
                let Session {
                    input, shutdown, ..
                } = session;
                let (reader, rest) = input.into_parts();
                let hub = Arc::clone(hub);
                return replication::serve_voter(reader, rest, hub, from, shutdown).await;
            }
            if let (Some(place), Some(hub)) = (session.replicating.take(), &services.replication) {
                let Session {
                    input,
                    writer,
                    shutdown,
                    ..
                } = session;
                let (reader, rest) = input.into_parts();
                let hub = Arc::clone(hub);
                return replication::serve_replica(reader, writer, rest, hub, place, shutdown)
                    .await;
            }
            break;
        }
        session.send_some()?;
        let is_sending = session.is_sending();
        let login_until = session.guest.as_ref().map(|guest| guest.until);
        if !is_sending {
            slot.wait();
        }
        let max_bytes = session.max_request_bytes();
        let patience = session.patience();
        tokio::select! {
            read = session.input.fill(max_bytes, patience) => match read? {
                // A request that was cut off isn't carried out, since a part of it may be missing.
                Ok(0) => {
                    session.leave_requests();
                    return session.send().await;
                }
                Ok(_) => {}
                Err(Overdue) => {
                    session.give_up_request(patience);
                    session.leave_requests();
                    session.send().await?;
                    break;
                }
            },
            // Some clients only read answers after they have sent everything.
            written = timeout(
                limits.client_idle_timeout,
                write_more(&mut session.writer, &session.output[session.sent..]),
            ), if is_sending => {
                let written = written.map_err(|_| stalled(limits.client_idle_timeout))??;
                session.note_written(written);
            }
            () = slot.evicted() => {
                session.say_goodbye();
                session.leave_requests();
                session.send().await?;
                break;
            }
            () = sleep_until(login_until.unwrap_or_else(time::Instant::now)), if login_until.is_some() => {
                session.say_goodbye();
                session.leave_requests();
                session.send().await?;
                break;
            }
            changed = session.shutdown.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = until_changed(session.known.as_mut()) => {
                if !session.update_rights() {
                    session.leave_requests();
                    session.send().await?;
                    break;
                }
            }
        }
    }
    session.leave_requests();
    // This can also have something to send.
    timeout(limits.client_idle_timeout, session.writer.shutdown())
        .await
        .map_err(|_| stalled(limits.client_idle_timeout))??;
    Ok(())
}

/// Waits until the users of the server change. This only matters to a client that has logged in.
async fn until_changed(known: Option<&mut (Fingerprint, watch::Receiver<()>)>) {
    if let Some((_, changes)) = known
        && changes.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

/// What a client speaks, which its first byte decides.
#[derive(Clone, Copy)]
enum Protocol {
    /// Nova's own, with one command on each line.
    Text,
    Resp(Version),
}

struct Session<'a, R, W> {
    services: &'a Services,
    slot: &'a Slot,
    limits: ServerLimits,
    input: Input<'a, R>,
    writer: W,
    /// Not set until something arrives.
    protocol: Option<Protocol>,
    pending: VecDeque<PendingWrite<'a>>,
    /// Estimated memory that these take.
    pending_bytes: usize,
    /// Has the writes of those, until it hands them over to the writer, and then what became of them.
    collector: Collector,
    /// Commands after the pending writes that create series, and writes among them. They wait for more of
    /// them, so that all are stored together.
    creations: Vec<Creation<'a>>,
    /// Estimated memory that these take.
    creation_bytes: usize,
    /// Counts that memory once it is more than a little.
    creation_room: Option<Taken<'a>>,
    /// Answers, of which the first `sent` bytes were sent.
    output: Vec<u8>,
    sent: usize,
    /// How much the client has taken since the time that it has for that began again.
    taken_bytes: usize,
    /// Whether the writer may still have a part of those.
    needs_flush: bool,
    /// Who has logged in.
    user: Option<Arc<str>>,
    /// The administrative command that is carried out now.
    recorded: Option<Running>,
    /// Says when that command is in the file with the record, which is before its client has the answer.
    written: Option<Written>,
    /// What the answers that were not sent take of the memory for those of all clients.
    reservation: Reservation<'a>,
    /// Tells this connection apart from all others since the server started.
    id: i64,
    /// Set as long as the client has to log in.
    guest: Option<Guest<'a>>,
    /// What the client may do. It has none of these until it has logged in.
    rights: Rights,
    /// How the client logged in, and what tells whether it still may. Not set without a login.
    known: Option<(Fingerprint, watch::Receiver<()>)>,
    /// Counts this connection for its user's `max_connections`. Not set without a login.
    seat: Option<Seat>,
    /// The only metrics that the user of the request that is carried out may use, if there is a limit. It is read for
    /// each request, as the users file has it then.
    view: Option<Arc<View>>,
    /// What the view is of, so that it is made again only after a change.
    view_stamp: ViewStamp,
    wrong_passwords: u32,
    shutdown: watch::Receiver<bool>,
    /// Set once the client asked for replication, which takes over the connection.
    replicating: Option<OwnedSemaphorePermit>,
    /// The place of the voter that sent `VOTE`, whose messages this connection reads after the answer.
    voting: Option<usize>,
}

/// Code of a login that its user's `max_connections` refuses.
pub const USER_CONNECTION_LIMIT: &str = "USER_CONNECTION_LIMIT";

/// Refuses a login because the user has as many connections as it may.
pub fn user_connection_limit(account: &Account, max: usize) -> Refusal {
    Refusal::new(
        USER_CONNECTION_LIMIT,
        format!(
            "the user {} has {max} connections already, as many as its max_connections allows",
            account.name()
        ),
    )
}

/// A client that has to log in.
struct Guest<'a> {
    /// When it must have done that.
    until: time::Instant,
    _counted: Entered<'a>,
}

/// A write whose answer comes next, after those before it.
struct PendingWrite<'a> {
    commits: Vec<Result<Collected, CommitError>>,
    answer: WriteAnswer,
    kind: RequestKind,
    started: Instant,
    _running: Entered<'a>,
}

/// Estimates the memory of a request whose writes wait to be stored, without the writes themselves, in bytes.
fn pending_bytes(commits: &[Result<Collected, CommitError>]) -> usize {
    size_of::<PendingWrite<'_>>() + size_of_val(commits)
}

/// A series to create, points to write, or both.
struct Creation<'a> {
    series: Option<(SeriesKey, CreateOptions)>,
    writes: Option<Writes>,
    kind: RequestKind,
    started: Instant,
    running: Entered<'a>,
}

/// Estimates the memory of a command that creates a series, in bytes. With many short labels, that is far more than
/// the request had.
fn creation_bytes(series: Option<&(SeriesKey, CreateOptions)>, writes: Option<&Writes>) -> usize {
    /// Memory is given out in pieces of at least this size.
    const SMALLEST: usize = 16;
    let key = series.map_or(0, |(key, _)| key_bytes(key));
    let labels = series.map_or(&[][..], |(_, options)| &options.labels);
    let labels = labels.iter().map(|(name, value)| {
        size_of::<(String, String)>() + name.len().max(SMALLEST) + value.len().max(SMALLEST)
    });
    let parts = writes.map_or(0, |writes| writes.parts.memory_bytes());
    size_of::<Creation<'_>>() + key + labels.sum::<usize>() + parts
}

/// A complete request.
struct Request {
    command: Result<redis::Request, Refusal>,
    /// How many bytes of the input it takes.
    length: usize,
}

impl<'a, R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Session<'a, R, W> {
    fn new(
        reader: R,
        writer: W,
        services: &'a Services,
        shutdown: watch::Receiver<bool>,
        limits: ServerLimits,
        slot: &'a Slot,
    ) -> Self {
        Self {
            services,
            slot,
            limits,
            writer,
            input: Input::new(
                reader,
                Room::new(&services.incoming, &services.monitor.pressure),
            ),
            protocol: None,
            pending: VecDeque::new(),
            pending_bytes: 0,
            collector: Collector::new(&services.queue),
            creations: Vec::new(),
            creation_bytes: 0,
            creation_room: None,
            output: Vec::new(),
            sent: 0,
            taken_bytes: 0,
            needs_flush: false,
            user: None,
            recorded: None,
            written: None,
            reservation: Reservation::new(&services.unsent),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            guest: None,
            rights: Rights::ALL,
            known: None,
            seat: None,
            view: None,
            view_stamp: ViewStamp::default(),
            wrong_passwords: 0,
            shutdown,
            replicating: None,
            voting: None,
        }
    }

    /// Answers every request that has arrived completely. Returns whether the connection has to end.
    async fn answer_all(&mut self) -> anyhow::Result<bool> {
        loop {
            let request = match self.next_request() {
                Ok(Some(request)) => request,
                Ok(None) => return Ok(false),
                Err(refusal) => {
                    let metrics = &self.services.monitor.metrics;
                    metrics.count_connection_error(refusal.code);
                    self.finish_writes().await;
                    self.answer(Err(refusal));
                    return Ok(true);
                }
            };
            if !self.slot.begin() {
                self.say_goodbye();
                return Ok(true);
            }
            let has_changed =
                |(_, changes): &(_, watch::Receiver<()>)| changes.has_changed().unwrap_or(true);
            if self.known.as_ref().is_some_and(has_changed) {
                self.finish_writes().await;
                if !self.update_rights() {
                    return Ok(true);
                }
            }
            self.input.consume(request.length);
            let is_last = self.carry_out(request.command).await?;
            self.wait_for_record().await;
            if is_last {
                return Ok(true);
            }
            if self.pending_bytes >= MAX_PENDING_BYTES || !self.may_collect() {
                self.finish_writes().await;
            }
            if self.output.len() >= MAX_OUTPUT_BYTES {
                self.send_some()?;
            }
            if self.guest.is_some() && self.unsent() >= MAX_GUEST_UNSENT_BYTES {
                return Ok(true);
            }
            if self.unsent() >= MAX_UNSENT_BYTES {
                self.send().await?;
            } else if !self.reserve() && !self.reservation.may_go_on() {
                if self.guest.is_some() {
                    self.send().await?;
                } else {
                    self.wait_for_room().await?;
                }
            }
        }
    }

    /// Hands over the writes so far, and reads what has arrived since, if anything, so that the next writes join
    /// them instead of waiting until these are stored. Returns whether something was read.
    ///
    /// Only after a read that took as much as it could. Otherwise, the client most likely waits for these answers, and
    /// trying to read would only find nothing, and the next read would have to wait to be told that something came.
    async fn read_on(&mut self) -> anyhow::Result<bool> {
        if self.pending.is_empty() || !self.input.was_full {
            return Ok(false);
        }
        self.collector.hand_over();
        Ok(self.input.read_on(self.max_request_bytes()).await? > 0)
    }

    /// Drops the requests that will not be answered anymore, and gives back their room. A connection that ends does this
    /// before anything else, because its client may be slow to take the last answers.
    fn leave_requests(&mut self) {
        // Another server that begins to vote or to replicate can have sent more already.
        if self.voting.is_none() && self.replicating.is_none() {
            self.input.forget_all();
        }
        self.input.room.give_back();
    }

    /// Answers one request, or starts to. Returns whether the connection has to end.
    async fn carry_out(
        &mut self,
        request: Result<redis::Request, Refusal>,
    ) -> anyhow::Result<bool> {
        let request = match request {
            Ok(request) => request,
            Err(refusal) => {
                self.refuse(RequestKind::Invalid, refusal).await;
                return Ok(false);
            }
        };
        // Nobody has looked at the data yet, so the answer says nothing about what there is.
        let right = right_for(&request);
        // Of the account that the connection is counted for, as the users file and the rules are now.
        match &self.seat {
            Some(seat) => {
                let engine = &self.services.engine;
                seat.account()
                    .keep_view(engine, &mut self.view_stamp, &mut self.view);
            }
            None => self.view = None,
        }
        let refusal = right
            .filter(|right| !self.rights.has(*right))
            .map(right_needed);
        if let Some(refusal) = refusal.or_else(|| self.refuse_metrics(&request)) {
            // Somebody who hasn't logged in gets this for everything.
            if self.known.is_some() {
                let audit = &self.services.monitor.audit;
                audit.refuse(
                    self.client(),
                    admin::describe(&request).name(),
                    refusal.code,
                );
            }
            self.refuse(request.kind(), refusal).await;
            return Ok(false);
        }
        if right == Some(Right::Admin)
            && let Description::Administrative { text, .. } = admin::describe(&request)
        {
            // The answers before this one are none of its own.
            self.finish_writes().await;
            self.recorded = Some(self.services.monitor.audit.begin(self.client(), text));
        }
        if let Some(refusal) = self.refuse_on_witness(&request) {
            self.refuse(request.kind(), refusal).await;
            return Ok(false);
        }
        if let Some(refusal) = self.refuse_changes(&request) {
            self.refuse(request.kind(), refusal).await;
            return Ok(false);
        }
        let changes = changes_data(&request);
        match request {
            redis::Request::Replicate(lowest, highest) => {
                return Ok(self.start_replicating(lowest, highest).await);
            }
            redis::Request::Vote(lowest, highest, place) => {
                return Ok(self.start_voting(lowest, highest, place).await);
            }
            redis::Request::Connection(command) => return self.manage(command).await,
            redis::Request::Hello => self.say_hello().await,
            redis::Request::Login(login) => return self.authenticate(&login).await,
            redis::Request::Nova(command) => self.execute(command, changes).await,
            redis::Request::Info => self.show_info().await,
            redis::Request::Replica(command) => self.execute_replica(command).await,
            redis::Request::TimeSeries(command) => self.execute_redis(command, changes).await,
        }
        Ok(false)
    }

    /// Refuses a request of a user that may only use some metrics, if it names others or is about all of them. The
    /// limit is the one that the users file has now.
    fn refuse_metrics(&self, request: &redis::Request) -> Option<Refusal> {
        let view = self.view.as_ref()?;
        check_metrics(request, view).err()
    }

    /// Refuses a request that would change data on a server that may not change it, such as a replica.
    fn refuse_changes(&self, request: &redis::Request) -> Option<Refusal> {
        let hub = self.services.replication.as_ref()?;
        changes_data(request)
            .then(|| hub.refuse_changes())
            .flatten()
    }

    /// Refuses to confirm a write while this primary holds no lease from the voters of automatic failover.
    fn lease_refusal(&self) -> Option<Refusal> {
        self.services.replication.as_ref()?.lease_refusal()
    }

    /// Refuses to confirm a request that `changes` data, such as a deletion, once it is carried out, while this primary
    /// holds no lease. Writes of points are checked as they are confirmed, in [`Self::finish_pending`].
    fn confirm_change<T>(&self, changes: bool, answered: Result<T, Refusal>) -> Result<T, Refusal> {
        if changes
            && answered.is_ok()
            && let Some(refusal) = self.lease_refusal()
        {
            return Err(refusal);
        }
        answered
    }

    /// Refuses all but logging in, `VOTE`, and `REPLICA` on a witness, which has no data.
    fn refuse_on_witness(&self, request: &redis::Request) -> Option<Refusal> {
        let hub = self.services.replication.as_ref()?;
        let allowed = matches!(
            request,
            redis::Request::Login(_)
                | redis::Request::Hello
                | redis::Request::Connection(_)
                | redis::Request::Vote(..)
                | redis::Request::Replica(_)
                | redis::Request::Nova(Command::Ping | Command::Audit(_))
        );
        (!allowed && hub.is_witness()).then(|| {
            Refusal::new(
                "WITNESS",
                "this server is a witness: it only votes for automatic failover, and has no data",
            )
        })
    }

    /// Answers `VOTE`. Returns whether the connection ends here, as it does when it is switched over.
    async fn start_voting(&mut self, lowest: u32, highest: u32, place: usize) -> bool {
        let started = Instant::now();
        self.finish_writes().await;
        let admitted = match &self.services.replication {
            None => Err(replication_off()),
            Some(hub) => hub.admit_voter(lowest, highest, place),
        };
        match admitted {
            Ok(from) => {
                self.finish(
                    RequestKind::Connection,
                    started,
                    Ok(Reply::Simple(replication::accepted_vote())),
                );
                self.voting = Some(from);
                true
            }
            Err(refusal) => {
                self.finish(RequestKind::Connection, started, Err(refusal));
                false
            }
        }
    }

    /// Answers `REPLICATE`. Returns whether the connection ends here, as it does when it is switched over.
    async fn start_replicating(&mut self, lowest: u32, highest: u32) -> bool {
        let started = Instant::now();
        self.finish_writes().await;
        let admitted = match &self.services.replication {
            None => Err(replication_off()),
            Some(hub) => hub.admit(lowest, highest),
        };
        match admitted {
            Ok((place, version)) => {
                self.finish(
                    RequestKind::Connection,
                    started,
                    Ok(Reply::Simple(replication::accepted(version))),
                );
                self.replicating = Some(place);
                true
            }
            Err(refusal) => {
                self.finish(RequestKind::Connection, started, Err(refusal));
                false
            }
        }
    }

    /// Counts the answers that wait for the client. Returns false if there is no room for them.
    fn reserve(&mut self) -> bool {
        let waiting = self.unsent().saturating_sub(MAX_OUTPUT_BYTES);
        self.reservation.resize(waiting)
    }

    /// Waits until there is room for the answers that wait for the client, or until it is the turn of this
    /// connection to go on without.
    ///
    /// Waiting for the client isn't enough. It may only read after it has sent everything, as all others may
    /// that take the room. With the turn, one of them can always finish, and then makes room for the next.
    async fn wait_for_room(&mut self) -> anyhow::Result<()> {
        self.input.settle();
        let total = self.reservation.total;
        let user = self.reservation.user().cloned();
        let pressure = &self.services.monitor.pressure;
        let stall_timeout = pressure.stall_timeout(self.limits.client_idle_timeout);
        let mut until = time::Instant::now() + stall_timeout;
        loop {
            // It notices everything that is freed from here on.
            let freed = total.freed.notified();
            let freed_of_user = user.as_ref().map(|user| user.freed.notified());
            let before = self.unsent();
            self.send_some()?;
            if self.reserve() || self.reservation.may_go_on() {
                return Ok(());
            }
            if self.unsent() < before {
                until = time::Instant::now() + stall_timeout;
            }
            tokio::select! {
                taken = self.reservation.take_turn() => taken?,
                () = freed => {}
                () = notified_or_never(freed_of_user) => {}
                written = write_more(&mut self.writer, &self.output[self.sent..]) => {
                    self.note_written(written?);
                    until = time::Instant::now() + stall_timeout;
                }
                () = sleep_until(until) => {
                    self.reservation.count_refused();
                    return Err(stalled(stall_timeout));
                }
                Overdue = self.input.room.held_up(self.limits.client_idle_timeout) => {
                    return Err(self.give_up_answers());
                }
            }
        }
    }

    /// The longest request that the client may send now.
    fn max_request_bytes(&self) -> usize {
        let bytes = self.limits.max_request_bytes;
        if self.guest.is_some() {
            MAX_GUEST_REQUEST_BYTES.min(bytes)
        } else {
            self.services.monitor.pressure.max_request_bytes(bytes)
        }
    }

    /// How long a long request may take to arrive once others wait for its memory.
    fn patience(&self) -> Duration {
        let pressure = &self.services.monitor.pressure;
        pressure.stall_timeout(self.limits.client_idle_timeout)
    }

    /// Says that the connection ends because a request took too long to arrive.
    fn give_up_request(&mut self, patience: Duration) {
        self.services.incoming.count_closed();
        let refusal = Refusal::new(
            "MEMORY_LIMIT",
            format!(
                "the request didn't arrive completely within {} ms, and others need its memory",
                patience.as_millis()
            ),
        );
        let metrics = &self.services.monitor.metrics;
        metrics.count_connection_error(refusal.code);
        self.answer(Err(refusal));
    }

    /// Counts that the connection ends because its client is too slow to take answers.
    fn give_up_answers(&self) -> anyhow::Error {
        self.services.incoming.count_closed();
        anyhow!(
            "client took less than {MAX_UNSENT_BYTES} bytes of its answers in {} ms, and others need the memory of its requests",
            self.limits.client_idle_timeout.as_millis()
        )
    }

    /// Reads the next request, or returns `None` if its end hasn't arrived. Fails if nothing after it can
    /// be understood.
    fn next_request(&mut self) -> Result<Option<Request>, Refusal> {
        let is_guest = self.guest.is_some();
        let max_bytes = self.max_request_bytes();
        let too_large = || {
            if is_guest {
                login_needed()
            } else {
                too_large(max_bytes)
            }
        };
        loop {
            let input = self.input.rest();
            let Some(&first) = input.first() else {
                return Ok(None);
            };
            if self.protocol.is_none() && first == TLS_FIRST_BYTE {
                return Err(Refusal::new(
                    "TLS_NOT_SUPPORTED",
                    "connections to this address aren't encrypted. The setting tls_listen adds one for those that are",
                ));
            }
            let protocol = *self.protocol.get_or_insert(if first == b'*' {
                Protocol::Resp(Version::default())
            } else {
                Protocol::Text
            });
            match protocol {
                Protocol::Text => {
                    let line = self.input.line(max_bytes).map_err(|TooLong| too_large())?;
                    let Some(line) = line else {
                        return Ok(None);
                    };
                    let length = line.len();
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    let line = std::str::from_utf8(line)
                        .map_err(|_| Refusal::new("INVALID_TEXT", "the line is not valid UTF-8"))?;
                    if is_http(line) {
                        return Err(Refusal::new(
                            "HTTP_NOT_SUPPORTED",
                            "this address is for Nova and Redis clients, not for HTTP. The setting http_listen adds one that is",
                        ));
                    }
                    let command = match parse_auth(line) {
                        Some(login) => login.map(redis::Request::Login).map_err(Refusal::from),
                        None if is_guest => Err(login_needed()),
                        None => parse_line(line),
                    };
                    return Ok(Some(Request { command, length }));
                }
                Protocol::Resp(_) => {
                    if input.len() < self.input.needed {
                        return Ok(None);
                    }
                    let start =
                        resp::read_request(input, max_bytes).map_err(|error| match error {
                            MalformedRequest::Syntax => Refusal::new("ERR", error),
                            MalformedRequest::TooLarge => too_large(),
                        })?;
                    let request = match start {
                        Start::Request(request) => request,
                        Start::Incomplete { needed } => {
                            self.input.needed = needed;
                            return Ok(None);
                        }
                    };
                    let length = request.length;
                    if request.arguments.is_empty() {
                        self.input.consume(length);
                        continue;
                    }
                    let command = if is_guest && !redis::is_for_guests(request.arguments[0]) {
                        Err(login_needed())
                    } else {
                        redis::parse_request(&request.arguments)
                    };
                    return Ok(Some(Request { command, length }));
                }
            }
        }
    }

    /// Carries out a command, or starts to if it is a write.
    async fn execute(&mut self, command: Command, changes: bool) {
        let started = Instant::now();
        let kind = RequestKind::from(&command);
        let metrics = self.services.monitor.metrics.request(kind);
        let running = metrics.running.enter();
        let result = match commands::prepare(command) {
            Ok(Prepared::Write(writes)) => {
                let writes = self.after_creations(writes).await;
                return self.submit(writes, kind, started, running).await;
            }
            Ok(Prepared::Read(command)) => {
                if !command.is_immediate() {
                    self.input.settle();
                }
                self.finish_writes().await;
                let queries = self
                    .services
                    .queries
                    .for_user(self.reservation.user(), self.view.as_ref());
                let answered = commands::execute(command, self.services, &queries).await;
                let answered = self.confirm_change(changes, answered);
                return self.finish_answered(kind, started, answered);
            }
            Err(refusal) => {
                self.finish_writes().await;
                Err(refusal)
            }
        };
        self.finish(kind, started, result);
    }

    /// Answers a request whose answer took memory, which this connection takes over once it has the answer.
    fn finish_answered(
        &mut self,
        kind: RequestKind,
        started: Instant,
        answered: Result<(Reply, Option<Held>), Refusal>,
    ) {
        let (result, room) = match answered {
            Ok((reply, room)) => (Ok(reply), room),
            Err(refusal) => (Err(refusal), None),
        };
        self.finish(kind, started, result);
        if let Some(room) = room {
            self.reservation.adopt(room);
        }
    }

    /// Carries out one of the time-series commands of Redis, or starts to.
    async fn execute_redis(&mut self, command: TimeSeriesCommand, changes: bool) {
        let started = Instant::now();
        let kind = timeseries::Prepared::kind(&command);
        let running = self.services.monitor.metrics.request(kind).running.enter();
        let engine = &self.services.engine;
        // Only a write that can create its series, or one after others that do, needs to know whether it exists. It
        // takes a lock that the writer needs too.
        let existing = match &command {
            TimeSeriesCommand::Add {
                series, options, ..
            } if *options != CreateOptions::default() || !self.creations.is_empty() => {
                engine.has_series(series)
            }
            _ => false,
        };
        let result = match timeseries::Prepared::new(command) {
            Ok(timeseries::Prepared::Create(series, options)) => {
                self.collect(Creation {
                    series: Some((series, options)),
                    writes: None,
                    kind,
                    started,
                    running,
                });
                return;
            }
            Ok(timeseries::Prepared::Write { create, writes }) => {
                let series = create.filter(|_| !existing);
                // A series that exists already makes no difference to those that are created before this.
                if series.is_some() || (existing && !self.creations.is_empty()) {
                    self.collect(Creation {
                        series,
                        writes: Some(writes),
                        kind,
                        started,
                        running,
                    });
                    return;
                }
                let writes = self.after_creations(writes).await;
                return self.submit(writes, kind, started, running).await;
            }
            Ok(timeseries::Prepared::Rule(command)) => {
                self.input.settle();
                self.finish_writes().await;
                let answered = rollups::execute_rule(command, self.services).await;
                let answered = answered.map(|answer| (answer, None));
                let answered = self.confirm_change(changes, answered);
                return self.finish_answered(kind, started, answered);
            }
            Ok(timeseries::Prepared::Read(command)) => {
                self.input.settle();
                self.finish_writes().await;
                let version = match self.protocol {
                    Some(Protocol::Resp(version)) => version,
                    _ => Version::default(),
                };
                let queries = self
                    .services
                    .queries
                    .for_user(self.reservation.user(), self.view.as_ref());
                let answered = timeseries::read(command, &queries, version).await;
                let answered = answered.map(|answered| (answered.answer, Some(answered.room)));
                let answered = self.confirm_change(changes, answered);
                return self.finish_answered(kind, started, answered);
            }
            Err(refusal) => {
                self.finish_writes().await;
                Err(refusal)
            }
        };
        self.finish(kind, started, result);
    }

    /// Lets a command wait for more of those that create series.
    fn collect(&mut self, mut creation: Creation<'a>) {
        creation.writes = creation.writes.map(Writes::pack);
        self.creation_bytes += creation_bytes(creation.series.as_ref(), creation.writes.as_ref());
        self.creations.push(creation);
    }

    /// Whether commands that create series can wait for more of them. All of them together have a limit, and beyond a
    /// little memory they need room, as requests do. Without it, they are carried out at once.
    fn may_collect(&mut self) -> bool {
        if self.creation_bytes > BASE_BYTES && self.creation_room.is_none() {
            let services: &'a Services = self.services;
            let (incoming, pressure) = (&services.incoming, &services.monitor.pressure);
            self.creation_room = incoming.collect(MAX_CREATION_BYTES, pressure);
            if self.creation_room.is_none() {
                self.creation_room = Some(incoming.count(self.creation_bytes));
                return false;
            }
        }
        self.creation_bytes < MAX_CREATION_BYTES
    }

    /// Creates all series that wait for it before some writes, and returns those.
    async fn after_creations(&mut self, writes: Writes) -> Writes {
        if self.creations.is_empty() {
            return writes;
        }
        let writes = writes.pack();
        self.create_series().await;
        writes
    }

    /// Creates all series that wait for it, and starts to store the points that came with them.
    async fn create_series(&mut self) {
        if self.creations.is_empty() {
            return;
        }
        // Earlier writes can be what creates one of them.
        self.finish_pending().await;
        let mut creations = mem::take(&mut self.creations);
        self.creation_bytes = 0;
        let mut is_new = Vec::with_capacity(creations.len());
        let mut series = Vec::with_capacity(creations.len());
        for creation in &mut creations {
            let wanted = creation.series.take();
            is_new.push(wanted.is_some());
            series.extend(wanted);
        }
        let results = timeseries::create(&self.services.engine, series).await;
        self.creation_room = None;
        let mut results = results.into_iter();
        for (creation, is_new) in creations.into_iter().zip(is_new) {
            let result = if is_new { results.next() } else { None };
            let result = result.unwrap_or(Ok(()));
            let writes = match (result, creation.writes) {
                (Ok(()) | Err(EngineError::SeriesExists), Some(writes)) => writes,
                (Ok(()), None) => Writes::known(self.confirm_change(true, Ok(Reply::ok()))),
                (Err(EngineError::SeriesExists), None) => {
                    Writes::known(Err(Refusal::new("ERR", "TSDB: key already exists")))
                }
                (Err(error), _) => Writes::known(Err(error.into())),
            };
            let Creation {
                kind,
                started,
                running,
                ..
            } = creation;
            self.submit(writes, kind, started, running).await;
        }
    }

    /// Starts to store points. The answer follows later.
    async fn submit(
        &mut self,
        writes: Writes,
        kind: RequestKind,
        started: Instant,
        running: Entered<'a>,
    ) {
        let count = writes.parts.len();
        let commits = match writes.parts.unpack() {
            Ok(parts) => {
                let (input, incoming) = (&mut self.input, &self.services.incoming);
                // They take the place of the text that they came from.
                let before_waiting = |bytes| {
                    input.settle();
                    incoming.count(bytes)
                };
                let parts = Parts::Ready(parts);
                self.collector.add_counted(parts, before_waiting).await
            }
            Err(error) => (0..count).map(|_| Err(error.clone())).collect(),
        };
        self.pending_bytes += pending_bytes(&commits);
        self.pending.push_back(PendingWrite {
            commits,
            answer: writes.answer,
            kind,
            started,
            _running: running,
        });
    }

    /// Answers `HELLO` in Nova's own protocol. All versions that it can ask for are the same so far.
    async fn say_hello(&mut self) {
        let started = Instant::now();
        self.finish_writes().await;
        let reply = Reply::Bulk(hello(self.services).to_string());
        self.finish(RequestKind::Connection, started, Ok(reply));
    }

    /// Answers `INFO` in the form that clients of Redis can read.
    async fn show_info(&mut self) {
        let started = Instant::now();
        self.finish_writes().await;
        let limited = self.view.is_some();
        let facts = commands::info_for(&self.services.engine, limited);
        let facts = facts
            .iter()
            .map(|(name, value)| format!("{name}:{value}\r\n"));
        let mut text = format!("# Nova\r\n{}", facts.collect::<String>());
        let replication = replication::redis_info(self.services.replication.as_deref());
        // Positions count the changes of all users, so such a user only learns the role.
        let replication = replication.map(|section| {
            if !limited {
                return section;
            }
            let lines = section.split_inclusive("\r\n");
            let lines = lines.filter(|line| line.starts_with('#') || line.starts_with("role:"));
            lines.collect()
        });
        if let Some(replication) = replication {
            text = format!("{text}\r\n{replication}");
        }
        let reply = Reply::Bulk(text);
        self.finish(RequestKind::Info, started, Ok(reply));
    }

    /// Answers `REPLICA`. A promotion can take up to half a minute, while the replica stores the last changes of its
    /// primary.
    async fn execute_replica(&mut self, command: replication::ReplicaCommand) {
        let started = Instant::now();
        self.finish_writes().await;
        let result = match &self.services.replication {
            None => Err(replication_off()),
            Some(hub) => hub.execute(command).await,
        };
        self.finish(RequestKind::Replica, started, result);
    }

    /// Answers a request, and counts it.
    fn finish(&mut self, kind: RequestKind, started: Instant, result: Result<Reply, Refusal>) {
        let view = self.view.as_deref();
        // Also the refusals inside an answer, so that no kind of answer can name a rollup to such a user.
        let result = result
            .map(|mut reply| {
                users::hide_in(&mut reply, view);
                reply
            })
            .map_err(|refusal| users::as_seen_with(refusal, view));
        let metrics = self.services.monitor.metrics.request(kind);
        metrics.duration.record(started.elapsed());
        if let Err(refusal) = &result {
            let metrics = &self.services.monitor.metrics;
            metrics.count_error(kind, refusal.code);
        }
        if let Some(command) = self.recorded.take() {
            self.written = command.finish(result.as_ref().err().map(|refusal| refusal.code));
        }
        self.answer(result);
    }

    /// Waits until the last command is in the file with the record, if there is one. Its disk may not answer, so this has
    /// an end. After that, `/status` reports it.
    async fn wait_for_record(&mut self) {
        let Some(written) = self.written.take() else {
            return;
        };
        tokio::select! {
            _ = timeout(admin::PATIENCE, written) => {}
            _ = self.shutdown.wait_for(|is_stopping| *is_stopping) => {}
        }
    }

    /// Says for the record who this is.
    fn client(&self) -> Client {
        Client {
            user: self.user.clone(),
            address: Some(self.slot.address()),
        }
    }

    /// Answers a question about the connection. Returns whether it has to end.
    async fn manage(&mut self, mut command: Connection) -> anyhow::Result<bool> {
        let started = Instant::now();
        // Answers to earlier requests depend on the version that this can change.
        self.finish_writes().await;
        if let Connection::Hello(_, login) = &mut command {
            let refusal = match login.take() {
                Some(login) => match self.log_in(&login).await? {
                    LoginResult::Done => None,
                    LoginResult::Refused(refusal) => Some(refusal),
                    LoginResult::Gone => return Ok(true),
                },
                None => self.guest.is_some().then(login_needed),
            };
            if let Some(refusal) = refusal {
                return Ok(self.refuse_login(started, refusal));
            }
        }
        if command == Connection::Reset {
            // A client that hasn't logged in keeps the time that it has, which a reset doesn't make longer.
            let start = self
                .guest
                .as_ref()
                .map_or_else(time::Instant::now, |guest| {
                    guest
                        .until
                        .checked_sub(LOGIN_TIMEOUT)
                        .unwrap_or(guest.until)
                });
            self.forget_login(start);
        }
        let Some(Protocol::Resp(version)) = &mut self.protocol else {
            return Ok(true);
        };
        let is_end = command == Connection::Quit;
        let role = if matches!(command, Connection::Hello(..)) {
            replication::redis_role(self.services.replication.as_deref())
        } else {
            None
        };
        let reply = command.answer(version, self.id, role, || hello(self.services));
        self.finish(RequestKind::Connection, started, Ok(reply));
        Ok(is_end)
    }

    /// Answers `AUTH`. Returns whether the connection has to end.
    async fn authenticate(&mut self, login: &Login) -> anyhow::Result<bool> {
        let started = Instant::now();
        self.finish_writes().await;
        match self.log_in(login).await? {
            LoginResult::Done => {
                self.finish(RequestKind::Auth, started, Ok(Reply::ok()));
                Ok(false)
            }
            LoginResult::Refused(refusal) => Ok(self.refuse_login(started, refusal)),
            LoginResult::Gone => Ok(true),
        }
    }

    /// Answers a login that failed. Returns whether the connection has to end.
    fn refuse_login(&mut self, started: Instant, refusal: Refusal) -> bool {
        let is_end =
            refusal.code == TOO_MANY_ATTEMPTS || self.wrong_passwords >= MAX_WRONG_PASSWORDS;
        self.finish(RequestKind::Auth, started, Err(refusal));
        is_end
    }

    /// Checks a user and a password. A connection stays what it was unless they are right.
    async fn log_in(&mut self, login: &Login) -> anyhow::Result<LoginResult> {
        let Some(logins) = &self.services.logins else {
            let is_resp = matches!(self.protocol, Some(Protocol::Resp(_)));
            let code = if is_resp { "ERR" } else { "NO_PASSWORD_SET" };
            let message = "AUTH was sent, but this server has no password";
            return Ok(LoginResult::Refused(Refusal::new(code, message)));
        };
        // Before the check, so that no change after it is missed.
        let known = (logins.fingerprint(login), logins.changes());
        // This can take a while, and the answers before it are ready.
        self.send_some()?;
        let before = time::Instant::now();
        let result = tokio::select! {
            result = logins.check(self.slot.origin(), login) => result,
            () = self.slot.evicted() => {
                self.say_goodbye();
                return Ok(LoginResult::Gone);
            }
            _ = self.shutdown.changed() => return Ok(LoginResult::Gone),
        };
        match result {
            Ok(Entry { rights, account }) => {
                // Logging in again as the same user keeps the place.
                let seat = match &self.seat {
                    Some(seat) if Arc::ptr_eq(seat.account(), &account) => None,
                    _ => match account.take_seat() {
                        Ok(seat) => Some(seat),
                        Err(max) => {
                            let refusal = user_connection_limit(&account, max);
                            let client = Client {
                                user: Some(account.name().into()),
                                address: Some(self.slot.address()),
                            };
                            let audit = &self.services.monitor.audit;
                            audit.refuse(client, "LOGIN", refusal.code);
                            return Ok(LoginResult::Refused(refusal));
                        }
                    },
                };
                if self.guest.is_some() && !self.slot.leave_guests() {
                    self.say_goodbye();
                    return Ok(LoginResult::Gone);
                }
                self.guest = None;
                self.rights = rights;
                self.known = Some(known);
                self.user = Some(login.user.as_str().into());
                if let Some(seat) = seat {
                    self.reservation
                        .set_user(Some(Arc::clone(seat.account().waiting())));
                    self.seat = Some(seat);
                }
                Ok(LoginResult::Done)
            }
            Err(error) => {
                if let Some(guest) = &mut self.guest {
                    guest.until += before.elapsed();
                }
                let refusal = match error {
                    LoginError::Wrong => {
                        self.wrong_passwords += 1;
                        Refusal::new("WRONGPASS", "the user or the password is wrong")
                    }
                    LoginError::TooMany => Refusal::new(
                        TOO_MANY_ATTEMPTS,
                        "too many passwords from this address wait to be checked; try again later",
                    ),
                };
                let client = Client {
                    user: logins.existing_user(login),
                    address: Some(self.slot.address()),
                };
                self.services
                    .monitor
                    .audit
                    .refuse(client, "LOGIN", refusal.code);
                Ok(LoginResult::Refused(refusal))
            }
        }
    }

    /// Makes the client log in, if the server has a password. The time for that begins at `start`.
    fn forget_login(&mut self, start: time::Instant) {
        if self.services.logins.is_none() {
            return;
        }
        self.slot.join_guests();
        self.rights = Rights::default();
        self.known = None;
        self.user = None;
        self.seat = None;
        self.reservation.set_user(None);
        self.guest = Some(Guest {
            until: start + LOGIN_TIMEOUT,
            _counted: self
                .services
                .monitor
                .metrics
                .connections_before_login
                .enter(),
        });
    }

    /// Looks again at what the client may do, because the users have changed. Returns false if the connection has to
    /// end, because its user or the password is gone, or because a user of the same name that came back has as many
    /// connections as it may.
    fn update_rights(&mut self) -> bool {
        let (Some(logins), Some((fingerprint, changes))) = (&self.services.logins, &mut self.known)
        else {
            return true;
        };
        changes.mark_unchanged();
        let refusal = match logins.entry(*fingerprint) {
            Some(Entry { rights, account }) => {
                self.rights = rights;
                // A user that was removed and added again has another account, with the metrics and limits of now.
                let is_counted = self
                    .seat
                    .as_ref()
                    .is_some_and(|seat| Arc::ptr_eq(seat.account(), &account));
                if is_counted {
                    return true;
                }
                match account.take_seat() {
                    Ok(seat) => {
                        self.reservation
                            .set_user(Some(Arc::clone(seat.account().waiting())));
                        self.seat = Some(seat);
                        return true;
                    }
                    Err(max) => user_connection_limit(&account, max),
                }
            }
            None => Refusal::new(
                "NOAUTH",
                "your user or its password was removed; log in again",
            ),
        };
        let metrics = &self.services.monitor.metrics;
        metrics.count_connection_error(refusal.code);
        // A client of Redis would take this for the answer to its next request.
        if !matches!(self.protocol, Some(Protocol::Resp(_))) {
            self.answer(Err(refusal));
        }
        false
    }

    /// Answers a request that can't be carried out.
    async fn refuse(&mut self, kind: RequestKind, refusal: Refusal) {
        self.finish_writes().await;
        self.finish(kind, Instant::now(), Err(refusal));
    }

    /// Waits until everything is stored that clients sent so far, and answers it.
    async fn finish_writes(&mut self) {
        if !(self.pending.is_empty() && self.creations.is_empty()) {
            self.input.make_way();
        }
        self.create_series().await;
        self.finish_pending().await;
    }

    async fn finish_pending(&mut self) {
        // The writer can store them while the answers to earlier ones are made.
        self.collector.hand_over();
        while let Some(write) = self.pending.pop_front() {
            self.pending_bytes -= pending_bytes(&write.commits);
            let mut stored = Vec::with_capacity(write.commits.len());
            for commit in write.commits {
                let result = match commit {
                    Ok(Collected) => self.collector.next().await,
                    Err(error) => Err(error),
                };
                stored.push(result.map_err(Refusal::from));
            }
            // A primary confirms writes only while the voters still take it for the primary.
            if stored.iter().any(Result::is_ok)
                && let Some(refusal) = self.lease_refusal()
            {
                for result in &mut stored {
                    if result.is_ok() {
                        *result = Err(refusal.clone());
                    }
                }
            }
            let metrics = &self.services.monitor.metrics;
            let count = |code| metrics.count_error(write.kind, code);
            let result = write.answer.finish(stored, count);
            self.finish(write.kind, write.started, result);
        }
    }

    /// Adds an answer to those that will be sent.
    fn answer(&mut self, result: Result<Reply, Refusal>) {
        match self.protocol {
            Some(Protocol::Resp(version)) => {
                let reply = result.unwrap_or_else(|refusal| Reply::Error(refusal.to_resp()));
                reply.write(version, &mut self.output);
            }
            Some(Protocol::Text) | None => {
                match result {
                    // A long answer that comes first doesn't have to be copied.
                    Ok(Reply::Simple(text) | Reply::Bulk(text))
                        if self.output.is_empty() && text.len() >= LONG_ANSWER_BYTES =>
                    {
                        self.output = text.into_bytes();
                    }
                    Ok(Reply::Simple(text) | Reply::Bulk(text)) => {
                        self.output.extend_from_slice(text.as_bytes());
                    }
                    // Only clients of Redis can ask for anything else.
                    Ok(_) => {}
                    Err(refusal) => self
                        .output
                        .extend_from_slice(refusal.to_string().as_bytes()),
                }
                self.output.push(b'\n');
            }
        }
    }

    /// Says why the connection ends. Clients of Redis don't expect an answer without a question.
    fn say_goodbye(&mut self) {
        let refusal = if self.guest.is_some() {
            login_needed()
        } else {
            let timeout = self.limits.client_idle_timeout.as_millis();
            let message = format!("connection idle for more than {timeout} ms");
            Refusal::new("IDLE_TIMEOUT", message)
        };
        let metrics = &self.services.monitor.metrics;
        metrics.count_connection_error(refusal.code);
        if !matches!(self.protocol, Some(Protocol::Resp(_))) {
            self.answer(Err(refusal));
        }
    }

    /// Sends all answers. The client can take as long as it likes, unless others need the room of its next requests.
    async fn send(&mut self) -> anyhow::Result<()> {
        self.input.settle();
        let idle_timeout = self.limits.client_idle_timeout;
        let stall_timeout = if self.guest.is_some() {
            GUEST_STALL_TIMEOUT.min(idle_timeout)
        } else {
            idle_timeout
        };
        loop {
            // After the last one, the writer passes on what it kept.
            let is_last = self.unsent() == 0;
            let written = tokio::select! {
                biased;
                written = timeout(
                    stall_timeout,
                    write_more(&mut self.writer, &self.output[self.sent..]),
                ) => written.map_err(|_| stalled(stall_timeout))??,
                Overdue = self.input.room.held_up(idle_timeout) => {
                    return Err(self.give_up_answers());
                }
            };
            self.note_written(written);
            if is_last {
                break;
            }
        }
        self.forget_sent();
        self.reservation.resize(0);
        Ok(())
    }

    /// Sends as much as the client takes right now.
    fn send_some(&mut self) -> anyhow::Result<()> {
        // Nothing wakes this connection because of these attempts. Whoever waits for the client tries again.
        let mut context = Context::from_waker(Waker::noop());
        while self.is_sending() {
            let writer = Pin::new(&mut self.writer);
            let unsent = &self.output[self.sent..];
            let result = if unsent.is_empty() {
                writer.poll_flush(&mut context).map_ok(|()| 0)
            } else {
                match writer.poll_write(&mut context, unsent) {
                    Poll::Ready(Ok(0)) => Poll::Ready(Err(ErrorKind::WriteZero.into())),
                    result => result,
                }
            };
            match result {
                Poll::Ready(written) => self.note_written(written?),
                Poll::Pending => break,
            }
        }
        self.forget_sent();
        // If there isn't room for more, the caller has to wait for it.
        self.reserve();
        Ok(())
    }

    /// Remembers how many bytes [`write_more`] wrote, or that it flushed the writer if there are none.
    const fn note_written(&mut self, written: usize) {
        self.sent += written;
        self.needs_flush = written > 0;
        self.taken_bytes += written;
        if self.taken_bytes >= MAX_UNSENT_BYTES {
            self.taken_bytes = 0;
            self.input.room.go_on();
        }
    }

    const fn unsent(&self) -> usize {
        self.output.len() - self.sent
    }

    /// Returns whether the client hasn't taken all answers yet, as far as is known.
    const fn is_sending(&self) -> bool {
        self.unsent() > 0 || self.needs_flush
    }

    /// Frees the memory of answers that were sent, once there are more of them than of the others.
    fn forget_sent(&mut self) {
        if self.sent * 2 < self.output.len() {
            return;
        }
        self.output.drain(..self.sent);
        self.sent = 0;
        // After a large answer, the memory isn't needed while waiting for the next request.
        self.output
            .shrink_to(KEPT_OUTPUT_BYTES.max(self.output.len() * 2));
    }
}

const TOO_MANY_ATTEMPTS: &str = "TOO_MANY_ATTEMPTS";

/// What became of a login.
enum LoginResult {
    Done,
    Refused(Refusal),
    /// The connection has to end without an answer.
    Gone,
}

fn login_needed() -> Refusal {
    Refusal::new(
        "NOAUTH",
        "Authentication required. Send AUTH <password> first",
    )
}

/// Returns whether a line starts an HTTP request, such as `GET / HTTP/1.1`.
///
/// Nothing after it may be taken for a command. A web page can make a browser send any text to a server on the
/// same computer, where it would come after this line.
fn is_http(line: &str) -> bool {
    let last = line.split_ascii_whitespace().next_back();
    let Some((name, version)) = last.and_then(|word| word.split_once('/')) else {
        return false;
    };
    let is_version = |byte: u8| byte.is_ascii_digit() || byte == b'.';
    name.eq_ignore_ascii_case("HTTP") && version.bytes().all(is_version)
}

fn too_large(max_bytes: usize) -> Refusal {
    Refusal::new(
        "REQUEST_TOO_LARGE",
        format!("request exceeds maximum of {max_bytes} bytes"),
    )
}

/// A line that is longer than allowed.
struct TooLong;

/// What has arrived but was not used yet.
///
/// Up to [`BASE_BYTES`] of it aren't counted. To hold more, it needs room among all connections.
struct Input<'a, R> {
    reader: R,
    bytes: Vec<u8>,
    room: Room<'a>,
    /// Where the part starts that was not used yet.
    start: usize,
    /// How many bytes of that part were searched for the end of a line, without success.
    searched: usize,
    /// How long that part must be before it can contain a complete request, as far as is known.
    needed: usize,
    /// How much is read at once if there is room. This doubles while a client sends more.
    read_bytes: usize,
    /// Whether the last read took as much as it could, so that more is likely to wait.
    was_full: bool,
}

impl<'a, R: AsyncRead + Unpin> Input<'a, R> {
    const fn new(reader: R, room: Room<'a>) -> Self {
        Self {
            reader,
            bytes: Vec::new(),
            room,
            start: 0,
            searched: 0,
            needed: 0,
            read_bytes: BASE_BYTES,
            was_full: false,
        }
    }

    fn rest(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    const fn consume(&mut self, length: usize) {
        self.start += length;
        self.searched = 0;
        self.needed = 0;
        self.room.finish_request();
    }

    /// Returns the next line with its end, or `None` if that hasn't arrived. Fails if the line is longer
    /// than allowed.
    fn line(&mut self, max_bytes: usize) -> Result<Option<&[u8]>, TooLong> {
        let rest = &self.bytes[self.start..];
        let end = rest[self.searched..].iter().position(|&byte| byte == b'\n');
        let length = end.map_or(rest.len(), |end| self.searched + end + 1);
        if length > max_bytes {
            return Err(TooLong);
        }
        if end.is_none() {
            self.searched = length;
            return Ok(None);
        }
        Ok(Some(&rest[..length]))
    }

    /// Waits until more arrives, and returns how much, or that the rest of a request took too long although others
    /// need its room. A request can have `max_bytes`. Nothing is lost if this is cancelled.
    async fn fill(
        &mut self,
        max_bytes: usize,
        patience: Duration,
    ) -> io::Result<Result<usize, Overdue>> {
        self.forget_used();
        // Everything that arrived completely was answered.
        self.room.go_on();
        if self.is_full() {
            self.room.grow(self.whole(max_bytes)).await;
        } else {
            self.adjust_room(max_bytes);
        }
        if self.room.bytes() > 0 {
            // It keeps its room for as long as there is always something to read.
            if let Some(read) = self.try_read().await? {
                return Ok(Ok(read));
            }
            if self.bytes.len() >= BASE_BYTES {
                let wanted = self.prepare();
                let mut limited = (&mut self.reader).take(wanted as u64);
                let read = tokio::select! {
                    read = limited.read_buf(&mut self.bytes) => read?,
                    overdue = self.room.overdue(patience) => return Ok(Err(overdue)),
                };
                return Ok(Ok(self.note_read(read, wanted)));
            }
            self.give_back();
        }
        Ok(Ok(self.read().await?))
    }

    /// Reads what has arrived already, and returns how much. This never waits, not even for room.
    async fn read_on(&mut self, max_bytes: usize) -> io::Result<usize> {
        self.forget_used();
        if self.is_full() {
            if !self.room.try_grow(self.whole(max_bytes)) {
                return Ok(0);
            }
        } else {
            self.adjust_room(max_bytes);
        }
        Ok(self.try_read().await?.unwrap_or(0))
    }

    /// Whether nothing more can be read without more room.
    fn is_full(&self) -> bool {
        self.bytes.len() >= BASE_BYTES + self.room.bytes()
    }

    /// The room that is enough for any request.
    fn whole(&self, max_bytes: usize) -> usize {
        max_bytes.max(self.room.bytes() + BASE_BYTES)
    }

    /// Takes room to read ahead if that is likely to help, or gives back what others need more.
    fn adjust_room(&mut self, max_bytes: usize) {
        if self.room.bytes() == 0 {
            if self.was_full && max_bytes > BASE_BYTES {
                self.room.read_ahead();
            }
        } else if self.bytes.len() < BASE_BYTES && self.room.is_wanted() {
            self.give_back();
        }
    }

    /// Reads as much as there is room for, or returns `None` if nothing has arrived.
    async fn try_read(&mut self) -> io::Result<Option<usize>> {
        let read = tokio::select! {
            biased;
            read = self.read() => Some(read?),
            () = std::future::ready(()) => None,
        };
        if read.is_none() {
            // The next one would most likely find nothing either.
            self.was_full = false;
        }
        Ok(read)
    }

    /// Reads as much as there is room for.
    async fn read(&mut self) -> io::Result<usize> {
        let wanted = self.prepare();
        let mut limited = (&mut self.reader).take(wanted as u64);
        let read = limited.read_buf(&mut self.bytes).await?;
        Ok(self.note_read(read, wanted))
    }

    /// Makes the buffer large enough for the next read, and returns how much that may take.
    fn prepare(&mut self) -> usize {
        let most = BASE_BYTES + self.room.bytes();
        let step = if self.room.bytes() == 0 || self.room.is_extra() {
            BASE_BYTES
        } else {
            self.read_bytes
        };
        let length = self.bytes.len();
        let wanted = step.min(most - length);
        if self.bytes.capacity() < length + wanted {
            let capacity = (self.bytes.capacity() * 2).clamp(length + wanted, most);
            self.bytes.reserve_exact(capacity - length);
        }
        wanted
    }

    fn note_read(&mut self, read: usize, wanted: usize) -> usize {
        self.was_full = read == wanted;
        self.read_bytes = if self.was_full {
            (self.read_bytes * 2).min(AHEAD_BYTES)
        } else {
            BASE_BYTES
        };
        read
    }

    fn forget_used(&mut self) {
        self.bytes.drain(..self.start);
        self.start = 0;
    }

    /// Gives back all room. There must not be more than fits without it.
    fn give_back(&mut self) {
        self.bytes.shrink_to(BASE_BYTES);
        self.room.give_back();
    }

    /// Gives back the room that the requests after this one don't need. Whoever waits for something else than its
    /// client does this first.
    fn settle(&mut self) {
        self.room.step_aside();
        if self.room.bytes() == 0 {
            return;
        }
        let rest = self.rest().len();
        if rest <= BASE_BYTES {
            self.forget_used();
            self.give_back();
        } else if self.room.bytes() > AHEAD_BYTES
            && rest <= BASE_BYTES + AHEAD_BYTES
            && self.room.give_back_second()
        {
            self.forget_used();
            self.bytes.shrink_to(BASE_BYTES + AHEAD_BYTES);
        }
    }

    /// Does the same if others need the room, or if this goes on without any. This is for short waits, for which it would
    /// not be worth to give it back otherwise.
    fn make_way(&mut self) {
        if self.room.is_extra() || self.room.is_wanted() {
            self.settle();
        }
    }

    fn forget_all(&mut self) {
        self.bytes = Vec::new();
        self.start = 0;
        self.searched = 0;
        self.needed = 0;
    }

    /// Returns the reader, and what it has read already. This gives back all room.
    fn into_parts(self) -> (R, Vec<u8>) {
        let rest = self.rest().to_vec();
        (self.reader, rest)
    }
}

fn stalled(timeout: Duration) -> anyhow::Error {
    anyhow!(
        "client accepted no response data for {} ms",
        timeout.as_millis()
    )
}

/// Waits until the writer takes a part of some answers, and returns how much. If there are none, waits until it has
/// passed on those that it took before. Nothing is lost if this is cancelled.
async fn write_more(writer: &mut (impl AsyncWrite + Unpin), unsent: &[u8]) -> io::Result<usize> {
    if unsent.is_empty() {
        writer.flush().await?;
        return Ok(0);
    }
    match writer.write(unsent).await? {
        0 => Err(ErrorKind::WriteZero.into()),
        written => Ok(written),
    }
}

fn replication_off() -> Refusal {
    Refusal::new(
        "REPLICATION_OFF",
        "the setting replication isn't on for this server",
    )
}

/// Parses a line of text that isn't a login.
/// What the server speaks and can do.
fn hello(services: &Services) -> Hello {
    let hub = services.replication.as_ref();
    Hello::new(VERSION, &features(hub.is_some_and(|hub| hub.is_witness())))
}

/// Reads a line of Nova's own protocol, and the words of a request in RESP. Returns, for each that is a request,
/// whether a user that may use the metrics of those patterns that are valid may send it, and whether one that may use
/// every metric may. This is only for fuzzing.
#[doc(hidden)]
#[must_use]
pub fn fuzz_requests(line: &str, words: &[&[u8]], patterns: &[&str]) -> Vec<(bool, bool)> {
    let requests = [parse_line(line), redis::parse_request(words)];
    let requests = requests.iter().filter_map(|request| request.as_ref().ok());
    requests
        .map(|request| users::fuzz_check_metrics(request, patterns))
        .collect()
}

fn parse_line(line: &str) -> Result<redis::Request, Refusal> {
    if let Some(version) = parse_hello(line) {
        return match version?.map(str::parse) {
            None | Some(Ok(OLDEST_PROTOCOL..=NEWEST_PROTOCOL)) => Ok(redis::Request::Hello),
            // The connection stays open, and keeps the version that it had.
            Some(_) => Err(Refusal::new(
                "PROTOCOL_VERSION",
                format_args!("this server speaks versions {OLDEST_PROTOCOL} to {NEWEST_PROTOCOL}"),
            )),
        };
    }
    if let Some(vote) = replication::parse_vote(line) {
        return vote.map(|(lowest, highest, place)| redis::Request::Vote(lowest, highest, place));
    }
    if let Some(versions) = replication::parse_replicate(line) {
        return versions.map(|(lowest, highest)| redis::Request::Replicate(lowest, highest));
    }
    let words: Vec<_> = line.split_ascii_whitespace().collect();
    if let Some(command) = replication::parse_replica(&words) {
        return command.map(redis::Request::Replica);
    }
    parse(line).map(redis::Request::Nova).map_err(Refusal::from)
}

#[cfg(test)]
mod tests {
    use std::{
        fs, future,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use nova_engine::{Engine, PreparedWrite};
    use nova_types::Point;
    use tempfile::tempdir;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, BufWriter, DuplexStream, duplex, split},
        net::{TcpListener, TcpSocket},
        sync::watch,
        task::JoinSet,
        time::{self, timeout},
    };

    use super::{
        AHEAD_BYTES, BASE_BYTES, CreateOptions, Input, MAX_CREATION_BYTES, MAX_TOTAL_UNSENT_BYTES,
        Parts, Reply, Reservation, Room, Session, Unsent, Writes, creation_bytes, serve,
    };
    use crate::{
        Access, Password, Right, ServerLimits, Services, Users,
        admin::{self, Audit},
        describe_user,
        incoming::Incoming,
        monitor::Monitor,
        pressure::{CRITICAL, Pressure},
        serve_with_limits_until_shutdown,
        slots::Slots,
    };

    /// Otherwise, a client could make the server keep far more than it sent.
    #[test]
    fn short_labels_of_new_series_count_with_the_memory_that_they_take() {
        let options = CreateOptions {
            retention: None,
            labels: vec![("a".to_owned(), "1".to_owned()); 1_000],
        };
        let series = ("cpu".parse().unwrap(), options);
        assert!(creation_bytes(Some(&series), None) >= 80 * 1_000);
        let write = PreparedWrite::point("cpu".parse().unwrap(), Point::new(1, 1.0)).unwrap();
        let bytes = write.memory_bytes();
        let writes = Writes {
            parts: Parts::Ready(vec![write]),
            ..Writes::known(Ok(Reply::ok()))
        };
        assert!(creation_bytes(None, Some(&writes)) > bytes);
    }

    /// All of them have arrived, but together they would take more memory than one client may use for this.
    #[tokio::test]
    async fn a_long_row_of_new_series_is_created_in_parts() {
        const LABELS: usize = 30;
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let limits = ServerLimits::default();
        let (services, _) = Services::start(&engine, limits, None, &Arc::default(), None);
        let slots = Slots::new(2, Duration::from_secs(60), false);
        let exists = |number: usize| engine.has_series(&format!("s{number}").parse().unwrap());
        // Enough to go beyond the limit twice, and too few for it.
        for (first, count) in [(0, 2 * MAX_CREATION_BYTES / (80 * LABELS)), (1_000, 3)] {
            let mut request = Vec::new();
            for number in first..first + count {
                let mut words = vec![
                    "TS.CREATE".to_owned(),
                    format!("s{number}"),
                    "LABELS".to_owned(),
                ];
                words.extend((0..LABELS).flat_map(|label| [format!("l{label}"), "1".to_owned()]));
                request.extend(format!("*{}\r\n", words.len()).bytes());
                let words = words
                    .iter()
                    .map(|word| format!("${}\r\n{word}\r\n", word.len()));
                request.extend(words.flat_map(String::into_bytes));
            }
            let slot = slots.enter([127, 0, 0, 1].into()).unwrap();
            let (_shutdown, receiver) = watch::channel(false);
            let mut session = Session::new(
                tokio::io::empty(),
                Vec::new(),
                &services,
                receiver,
                limits,
                &slot,
            );
            // All of it at once, as from a client that is faster than the server.
            session.input.bytes.extend_from_slice(&request);
            assert!(!session.answer_all().await.unwrap());

            let waiting = session.creations.len();
            assert!(session.creation_bytes < MAX_CREATION_BYTES);
            if count == 3 {
                assert_eq!(waiting, count);
            } else {
                assert!(waiting <= count / 2, "{waiting} of {count}");
            }
            for number in first..first + count {
                assert_eq!(exists(number), number < first + count - waiting, "{number}");
            }
            session.finish_writes().await;
            assert!((first..first + count).all(exists));
            session.send().await.unwrap();
            assert_eq!(session.writer, b"+OK\r\n".repeat(count));
        }
    }

    /// Without room for them, no more than a little memory waits.
    #[tokio::test]
    async fn new_series_only_wait_for_more_if_there_is_room() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let limits = ServerLimits::default();
        let (services, _) = Services::start(&engine, limits, None, &Arc::default(), None);
        let slots = Slots::new(2, Duration::from_secs(60), false);
        let slot = slots.enter([127, 0, 0, 1].into()).unwrap();
        let mut full = Some(services.incoming.count(limits.max_waiting_bytes));
        for (round, is_full) in [(0, true), (1, false)] {
            if !is_full {
                full = None;
            }
            let others = services.incoming.bytes();
            let (_shutdown, receiver) = watch::channel(false);
            let reader = tokio::io::empty();
            let mut session = Session::new(reader, Vec::new(), &services, receiver, limits, &slot);
            for number in 0..200 {
                let request = format!("*2\r\n$9\r\nTS.CREATE\r\n$6\r\ns{round}{number:04}\r\n");
                session.input.bytes.extend_from_slice(request.as_bytes());
            }
            assert!(!session.answer_all().await.unwrap());
            assert_eq!(session.creation_bytes <= super::BASE_BYTES, is_full);
            let counted = if is_full { 0 } else { MAX_CREATION_BYTES };
            assert_eq!(services.incoming.bytes() - others, counted);
            session.finish_writes().await;
            assert_eq!(services.incoming.bytes(), others);
            session.send().await.unwrap();
            assert_eq!(session.writer, b"+OK\r\n".repeat(200));
        }
        assert!(full.is_none());
    }

    /// Sends requests over one connection, and returns what the record says about them, the oldest first: the user, the
    /// command, its result, and how many there were.
    async fn recorded(requests: &[u8], rights: &[Right]) -> Vec<String> {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let file = directory.path().join("users.toml");
        let password = Password::new(PASSWORD.to_owned()).unwrap();
        fs::write(&file, describe_user("anna", rights, &password).unwrap()).unwrap();
        let users = Users::default().with_file(&file).unwrap();
        let access = Access::new(&users).unwrap();
        let monitor = Arc::new(Monitor::default());
        let limits = ServerLimits::default();
        let (services, _) = Services::start(&engine, limits, access.0, &monitor, None);
        let slots = Slots::new(1, Duration::from_secs(60), true);
        let slot = slots.enter([192, 0, 2, 7].into()).unwrap();
        let (_shutdown, receiver) = watch::channel(false);
        serve(requests, Vec::new(), &services, receiver, limits, &slot)
            .await
            .unwrap();
        let entries = monitor.audit.newest(usize::MAX);
        let shown = format!("{entries:?}");
        assert!(!shown.contains(PASSWORD), "{shown}");
        let lines = entries.iter().rev().map(|entry| {
            assert_eq!(entry.client.address, Some([192, 0, 2, 7].into()));
            let user = entry.client.user.as_deref().unwrap_or("-");
            format!("{user} {} {} {}", entry.command, entry.result, entry.count)
        });
        lines.collect()
    }

    const PASSWORD: &str = "a-secret-of-anna";

    #[tokio::test]
    async fn administrative_commands_are_recorded_with_their_user_and_result() {
        let requests = format!(
            "AUTH anna {PASSWORD}\nWRITE cpu 1 48.25\nDELETE cpu 1 5\nEXPLAIN QUERY cpu 1 5 COUNT\n\
             RETENTION SET cpu 30d\nRETENTION\nRETENTION REMOVE mem\nDELETE cpu 5 1\nBACKUP START\n\
             REPLICA PROMOTE FORCE\nREPLICA\n"
        );
        let all = [Right::Read, Right::Write, Right::Admin];
        assert_eq!(
            recorded(requests.as_bytes(), &all).await,
            [
                "anna DELETE cpu 1 5 OK 1",
                "anna RETENTION SET cpu 30d OK 1",
                "anna RETENTION REMOVE mem UNKNOWN_RULE 1",
                "anna DELETE cpu 5 1 INVALID_RANGE 1",
                "anna BACKUP START NO_BACKUP_DIRECTORY 1",
                "anna REPLICA PROMOTE FORCE REPLICATION_OFF 1",
            ]
        );
    }

    /// A client has its answer once its command is in the file, and nobody else waits for that.
    #[tokio::test]
    async fn only_the_client_of_a_command_waits_for_the_file() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let (go_on, blocked) = std::sync::mpsc::channel();
        let mut monitor = Monitor::default();
        monitor.audit = Arc::new(Audit::with_writer(move |lines| {
            if !lines.is_empty() {
                let _ = blocked.recv();
            }
            admin::Added::all(lines)
        }));
        let monitor = Arc::new(monitor);
        let limits = ServerLimits::default();
        let (services, _) = Services::start(&engine, limits, None, &monitor, None);
        let services = &services;
        let slots = &Slots::new(4, Duration::from_secs(60), false);
        let (stop, stopping) = watch::channel(false);
        let ask = |requests: &'static [u8]| {
            let stopping = stopping.clone();
            async move {
                let slot = slots.enter([192, 0, 2, 7].into()).unwrap();
                let mut answers = Vec::new();
                let served = serve(requests, &mut answers, services, stopping, limits, &slot);
                served.await.unwrap();
                String::from_utf8(answers).unwrap()
            }
        };
        let short = Duration::from_millis(300);

        let mut deletion = Box::pin(ask(b"DELETE cpu ALL\nPING\n"));
        timeout(short, &mut deletion).await.unwrap_err();
        // Refusals aren't in the file either.
        assert_eq!(
            ask(b"WRITE cpu 1 2\nINFO x\nPING\n").await.lines().count(),
            3
        );
        go_on.send(()).unwrap();
        assert_eq!(deletion.await, "OK\nPONG\n");

        let mut deletion = Box::pin(ask(b"DELETE cpu ALL\n"));
        timeout(short, &mut deletion).await.unwrap_err();
        stop.send(true).unwrap();
        // The deletion itself can still wait for the disk. This is less than what a client waits for the file.
        let answer = timeout(admin::PATIENCE / 2, deletion).await;
        assert_eq!(answer.unwrap(), "OK\n");
    }

    #[tokio::test]
    async fn previews_change_nothing_and_say_what_would_be_removed() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Arc::new(Monitor::default());
        let limits = ServerLimits::default();
        let (services, _) = Services::start(&engine, limits, None, &monitor, None);
        let slots = Slots::new(1, Duration::from_secs(60), true);
        let slot = slots.enter([192, 0, 2, 7].into()).unwrap();
        let (_shutdown, receiver) = watch::channel(false);
        let requests = b"BATCH cpu 1 2 cpu 2 3 mem 1 4\nEXPLAIN DELETE cpu 2 9\n\
            EXPLAIN DELETE MATCHING cpu{!host} ALL\nEXPLAIN DELETE cpu 9 2\n\
            EXPLAIN RETENTION SET cpu 1d\nEXPLAIN RETENTION REMOVE cpu\nRETENTION\nDELETE cpu 2 9\n\
            EXPLAIN DELETE cpu ALL\nAUDIT\nEXPLAIN MERGE\n";
        let mut answers = Vec::new();
        serve(
            &requests[..],
            &mut answers,
            &services,
            receiver,
            limits,
            &slot,
        )
        .await
        .unwrap();
        let answers = String::from_utf8(answers).unwrap();
        let answers: Vec<_> = answers.lines().collect();
        let rest = "segments=0 bytes=0 returning_points=0 rollups=0 blocks_lost=0 periods_removed=0 \
                    periods_recalculated=0";
        assert_eq!(answers[1], format!("EXPLAIN series=1 points=1 {rest}"));
        assert_eq!(answers[2], format!("EXPLAIN series=1 points=2 {rest}"));
        assert!(answers[3].starts_with("ERR INVALID_RANGE "));
        assert_eq!(answers[4], format!("EXPLAIN series=1 points=2 {rest}"));
        assert!(answers[5].starts_with("ERR UNKNOWN_RULE "));
        assert_eq!(answers[6], "RETENTION forever 0");
        assert_eq!(answers[7], "OK");
        // The deletion before moves the points to a segment, which may be done by now.
        assert!(answers[8].starts_with("EXPLAIN series=1 points=1 segments="));
        let entries = nova_protocol::parse_audit(answers[9]).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "DELETE cpu 2 9");
        assert_eq!(entries[0].address, Some([192, 0, 2, 7].into()));
        assert_eq!(answers[10], "EXPLAIN merges=0 segments=0 points=0 bytes=0");
    }

    /// People type a password in place of a name, and clients send values that nobody else may see.
    #[tokio::test]
    async fn refusals_are_recorded_without_what_may_be_secret() {
        let requests = format!(
            "AUTH {PASSWORD} x\nAUTH anna x\nAUTH anna {PASSWORD}\nWRITE cpu 1 48.25\nWRITE cpu 2 48.25\n\
             DELETE cpu{{key=\"{PASSWORD}\"}} ALL\n"
        );
        assert_eq!(
            recorded(requests.as_bytes(), &[Right::Read]).await,
            [
                "- LOGIN WRONGPASS 1",
                "anna LOGIN WRONGPASS 1",
                "anna WRITE NOPERM 2",
                "anna DELETE NOPERM 1",
            ]
        );
        let hello = format!(
            "*5\r\n$5\r\nHELLO\r\n$1\r\n3\r\n$4\r\nAUTH\r\n$4\r\nanna\r\n$17\r\n{PASSWORD}x\r\n"
        );
        assert_eq!(
            recorded(hello.as_bytes(), &[Right::Read]).await,
            ["anna LOGIN WRONGPASS 1"]
        );
    }

    #[test]
    fn answers_for_all_clients_share_one_limit() {
        let total = Unsent::default();
        let reservation = || Reservation::new(&total);
        let (mut first, mut second) = (reservation(), reservation());
        assert!(first.resize(MAX_TOTAL_UNSENT_BYTES - 10));
        assert!(second.resize(10));
        assert!(!second.resize(11) && !second.may_go_on());
        second.of_total.turn = Some(Arc::clone(&total.turn).try_acquire_owned().unwrap());
        assert!(second.may_go_on());
        assert!(!second.resize(11));
        assert!(total.turn.try_acquire().is_err());
        // What was refused changes nothing, and what is given back can be used by others.
        assert!(first.resize(5));
        assert!(second.resize(MAX_TOTAL_UNSENT_BYTES - 5));
        assert!(total.turn.try_acquire().is_ok(), "the turn is over");
        assert!(!first.resize(usize::MAX));
        drop(second);
        assert!(first.resize(MAX_TOTAL_UNSENT_BYTES));
        drop(first);
        assert!(reservation().resize(MAX_TOTAL_UNSENT_BYTES));
    }

    /// A user with a limit waits for room once its connections have that much together. Each limit counts what it
    /// has room for, and a connection goes on without room only with the turn of each limit that has none.
    #[tokio::test(start_paused = true)]
    async fn answers_of_a_user_have_a_limit_of_their_own() {
        let total = Arc::new(Unsent::new(1000));
        let user = Arc::new(Unsent::new(usize::MAX));
        user.set_limit(100);
        let reservation = || {
            let mut reservation = Reservation::new(&total);
            reservation.set_user(Some(Arc::clone(&user)));
            reservation
        };
        let (mut first, mut second) = (reservation(), reservation());
        assert!(first.resize(60));
        assert!(!second.resize(41) && !second.may_go_on());
        assert_eq!(
            (total.bytes(), user.bytes()),
            (101, 60),
            "only all clients had room"
        );
        assert!(matches!(second.needed_turn(), Some((true, _))));
        assert!(second.resize(30));
        assert_eq!((total.bytes(), user.bytes()), (90, 90));

        // The user's room alone isn't enough without the room of all clients.
        let mut other = Reservation::new(&total);
        assert!(other.resize(910));
        assert!(!first.resize(61) && !first.may_go_on());
        assert_eq!((total.bytes(), user.bytes()), (1000, 91));
        assert!(matches!(first.needed_turn(), Some((false, _))));
        drop(other);
        assert!(first.resize(61));

        // As for all clients, one answer of the user at a time goes on without room, with the user's turn. It counts
        // where there is room, and the connection then waits until its client has it.
        assert!(second.resize(39));
        let wait = Duration::from_secs(1);
        let held = total.hold_for(Some(&user), super::MAX_OUTPUT_BYTES + 50, wait);
        let held = held.await.unwrap();
        assert_eq!((total.bytes(), user.bytes()), (150, 100));
        first.adopt(held);
        assert!(
            !first.resize(111) && first.may_go_on(),
            "with the user's turn"
        );
        assert_eq!((total.bytes(), user.bytes()), (150, 100));
        assert!(first.resize(0) && second.resize(0));
        assert_eq!((total.bytes(), user.bytes()), (0, 0));
        assert!(user.turn.try_acquire().is_ok(), "the turn is over");

        // A connection that logs in as someone else takes its bytes there.
        first.set_user(None);
        let held = total.hold_for(Some(&user), super::MAX_OUTPUT_BYTES + 10, wait);
        let held = held.await.unwrap();
        assert_eq!(user.bytes(), 10);
        first.adopt(held);
        assert_eq!(
            (total.bytes(), user.bytes()),
            (10, 0),
            "what the user took is given back"
        );
        first.set_user(Some(Arc::clone(&user)));
        assert_eq!(user.bytes(), 10);
        user.set_limit(usize::MAX);
        assert!(first.resize(500));
        drop((first, second));
        assert_eq!((total.bytes(), user.bytes()), (0, 0));
    }

    /// Each answer without room counts once, however often its connection tries, and for the limit that was full.
    #[tokio::test(start_paused = true)]
    async fn answers_without_room_are_counted() {
        let total = Arc::new(Unsent::new(1000));
        let user = Arc::new(Unsent::new(usize::MAX));
        user.set_limit(100);
        let counts = || {
            let count = |unsent: &Unsent| (unsent.without_room(), unsent.refused());
            (count(&total), count(&user))
        };
        let mut other = Reservation::new(&total);
        let mut mine = Reservation::new(&total);
        mine.set_user(Some(Arc::clone(&user)));
        assert!(other.resize(500) && mine.resize(100));
        assert_eq!(counts(), ((0, 0), (0, 0)));

        for bytes in [101, 101, 102] {
            assert!(!mine.resize(bytes));
        }
        assert_eq!(counts(), ((0, 0), (1, 0)));
        mine.count_refused();
        assert_eq!(counts(), ((0, 0), (1, 1)));
        // The next answer counts again.
        assert!(mine.resize(100) && !mine.resize(101));
        assert_eq!(counts(), ((0, 0), (2, 1)));
        // With the turn of its user, it is one that waits for all clients.
        mine.take_turn().await.unwrap();
        assert!(!mine.resize(600) && !mine.may_go_on());
        mine.count_refused();
        assert_eq!(counts(), ((1, 1), (2, 1)));
        drop(mine);

        // An answer that was made before it is sent counts then, and not again once its connection has it.
        assert!(other.resize(1000));
        let wait = Duration::from_secs(1);
        let bytes = super::MAX_OUTPUT_BYTES + 50;
        let held = total.hold(bytes, wait).await.unwrap();
        assert_eq!(counts(), ((2, 1), (2, 1)));
        assert!(total.hold(bytes, wait).await.is_none());
        assert_eq!(counts(), ((3, 2), (2, 1)));
        let mut next = Reservation::new(&total);
        next.adopt(held);
        assert!(!next.resize(50) && next.may_go_on());
        assert_eq!(counts(), ((3, 2), (2, 1)));
    }

    /// A connection that logs in as another user while it waits for the turn of its user, or has it, keeps nothing of
    /// that user: neither bytes, nor the turn, nor its place in the queue for it.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_logs_in_again_keeps_nothing_of_the_old_user() {
        let total = Unsent::new(1000);
        let user = || {
            let user = Arc::new(Unsent::new(usize::MAX));
            user.set_limit(100);
            user
        };
        let (old, new) = (user(), user());
        let reservation = || {
            let mut reservation = Reservation::new(&total);
            reservation.set_user(Some(Arc::clone(&old)));
            reservation
        };
        let (mut holder, mut waiter) = (reservation(), reservation());
        assert!(holder.resize(60) && waiter.resize(30));
        assert!(!waiter.resize(50) && !waiter.may_go_on());
        assert!(!holder.resize(150));
        holder.take_turn().await.unwrap();
        assert!(holder.may_go_on(), "the holder has the user's turn");
        let wait = time::timeout(Duration::from_millis(1), waiter.take_turn());
        assert!(wait.await.is_err(), "the waiter is in the queue for it");
        assert_eq!((old.bytes(), total.bytes()), (90, 200));

        waiter.set_user(Some(Arc::clone(&new)));
        assert_eq!((old.bytes(), new.bytes()), (60, 50));
        assert!(waiter.may_go_on() && waiter.needed_turn().is_none());
        assert!(holder.resize(0));
        assert_eq!(old.bytes(), 0);
        let turn = old.turn.try_acquire();
        assert!(turn.is_ok(), "the waiter's place in the queue is gone");
        drop(turn);

        // One that has the turn gives it back.
        assert!(!holder.resize(150));
        holder.take_turn().await.unwrap();
        holder.set_user(Some(Arc::clone(&new)));
        assert!(old.turn.try_acquire().is_ok(), "the turn is given back");
        assert_eq!(
            (old.bytes(), new.bytes()),
            (0, 200),
            "both are the new user's"
        );
        drop((holder, waiter));
        assert_eq!((old.bytes(), new.bytes(), total.bytes()), (0, 0, 0));
    }

    /// Many users whose answers are larger than their share, while all clients have no room: at most one answer
    /// more than all clients may have is on its way, and each connection finishes. Each goes on as a connection does
    /// that waits for room. How many go on at once is up to chance, since the answers of those that wait for the turn of
    /// their user take room as well.
    #[tokio::test(start_paused = true)]
    async fn turns_of_many_users_take_no_more_than_one_answer_of_all_clients() {
        const ANSWER: usize = 150;
        let total: &'static Unsent = Box::leak(Box::new(Unsent::new(1000)));
        let on_their_way = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let fullest = Arc::new(AtomicUsize::new(0));
        let mut connections = JoinSet::new();
        for _ in 0..20 {
            let user = Arc::new(Unsent::new(usize::MAX));
            user.set_limit(100);
            for _ in 0..2 {
                let (user, on_their_way, most, fullest) = (
                    Arc::clone(&user),
                    Arc::clone(&on_their_way),
                    Arc::clone(&most),
                    Arc::clone(&fullest),
                );
                connections.spawn(async move {
                    let mut reservation = Reservation::new(total);
                    reservation.set_user(Some(Arc::clone(&user)));
                    loop {
                        let (freed, freed_of_user) =
                            (total.freed.notified(), user.freed.notified());
                        if reservation.resize(ANSWER) || reservation.may_go_on() {
                            break;
                        }
                        tokio::select! {
                            taken = reservation.take_turn() => taken.unwrap(),
                            () = freed => {}
                            () = freed_of_user => {}
                        }
                    }
                    let now = on_their_way.fetch_add(ANSWER, Ordering::SeqCst) + ANSWER;
                    most.fetch_max(now, Ordering::SeqCst);
                    fullest.fetch_max(total.bytes(), Ordering::SeqCst);
                    // The client reads the answer.
                    time::sleep(Duration::from_millis(1)).await;
                    on_their_way.fetch_sub(ANSWER, Ordering::SeqCst);
                    drop(reservation);
                });
            }
        }
        let all = async {
            while let Some(finished) = connections.join_next().await {
                finished.unwrap();
            }
        };
        time::timeout(Duration::from_secs(600), all)
            .await
            .expect("all of them finish");
        let (most, fullest) = (most.load(Ordering::SeqCst), fullest.load(Ordering::SeqCst));
        assert!(most <= 1000 + ANSWER, "{most} on their way");
        // Otherwise, nothing was tested.
        assert_eq!(fullest, 900, "there was room for one more");
        assert_eq!(total.bytes(), 0);
    }

    /// Returns the next line that the server sends.
    async fn line(client: &mut DuplexStream) -> String {
        let mut answer = Vec::new();
        while !answer.ends_with(b"\n") {
            let read = timeout(Duration::from_secs(20), client.read_buf(&mut answer));
            assert_ne!(read.await.expect("an answer").unwrap(), 0);
        }
        String::from_utf8(answer).unwrap()
    }

    /// Queries that wait for their turn count with what Nova keeps of them, and are refused once that is too much.
    #[tokio::test]
    async fn queries_that_wait_are_counted() {
        const LIMIT: usize = 1 << 20;
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let limits = ServerLimits {
            max_concurrent_queries: Some(1),
            max_waiting_bytes: 3 * LIMIT,
            ..ServerLimits::default()
        };
        let monitor = Arc::new(Monitor::default());
        let (services, _) = Services::start(&engine, limits, None, &monitor, None);
        monitor.start(&engine, limits, None, None);
        let turns = Arc::clone(monitor.turns.get().unwrap());
        let slots = Slots::new(100, limits.client_idle_timeout, false);
        let (shutdown, receiver) = watch::channel(false);
        let mut connections = JoinSet::new();
        let mut connect = async |request: &str| {
            let slot = slots.enter([127, 0, 0, 1].into()).unwrap();
            let (mut client, stream) = duplex(1 << 20);
            let (services, receiver) = (services.clone(), receiver.clone());
            connections.spawn(async move {
                let (reader, writer) = split(stream);
                serve(reader, writer, &services, receiver, limits, &slot).await
            });
            client.write_all(request.as_bytes()).await.unwrap();
            client
        };
        let waits = async |bytes: std::ops::Range<usize>| {
            let state = async {
                while !bytes.contains(&monitor.waiting_reads.state().0) {
                    time::sleep(Duration::from_millis(1)).await;
                }
            };
            let is_reached = timeout(Duration::from_secs(20), state).await.is_ok();
            assert!(is_reached, "{:?}", monitor.waiting_reads.state());
        };

        // One that runs at once isn't counted.
        assert_eq!(
            line(&mut connect("QUERY cpu 0 10\n").await).await,
            "SERIES 0\n"
        );
        let turn = turns.acquire().await.unwrap();
        // 5 KB of text, for which Nova keeps 4,096 conditions of 56 bytes and a name for each of 2,501.
        let short = format!("QUERY cpu{{{}n}} 0 10\n", "n,".repeat(2_500));
        let mut waiting = Vec::new();
        for number in 1..=3 {
            waiting.push(connect(&short).await);
            waits(number * 260_000..number * 300_000).await;
        }
        for _ in 0..3 {
            let answer = line(&mut connect(&short).await).await;
            assert!(answer.starts_with("ERR MEMORY_LIMIT "), "{answer}");
            assert!(answer.ends_with("try again later\n"), "{answer}");
        }
        // Those that need little still fit.
        waiting.push(connect("QUERY cpu 0 10\n").await);
        waiting.push(connect("RANGE cpu 0 10\n").await);
        waiting.push(connect("LIST METRICS\n").await);
        let filter = format!("a=(b,{}b)", "b,".repeat(20_000));
        let request = format!(
            "*3\r\n$7\r\nTS.MGET\r\n$6\r\nFILTER\r\n${}\r\n{filter}\r\n",
            filter.len()
        );
        let answer = line(&mut connect(&request).await).await;
        assert!(answer.starts_with("-MEMORY_LIMIT "), "{answer}");
        let shown = monitor.exposition();
        for expected in [
            format!("nova_waiting_query_limit_bytes {LIMIT}\n"),
            "nova_waiting_queries_refused_total 4\n".to_owned(),
        ] {
            assert!(shown.contains(&expected), "{expected} isn't in {shown}");
        }

        // All of it is free once they run.
        drop(turn);
        let answers = [
            "SERIES 0", "SERIES 0", "SERIES 0", "SERIES 0", "POINTS 0", "",
        ];
        for (client, expected) in waiting.iter_mut().zip(answers) {
            let answer = line(client).await;
            assert!(answer.starts_with(expected), "{answer}");
        }
        waits(0..1).await;

        // However short memory is, one alone has room.
        monitor.pressure.fix_level(CRITICAL);
        let turn = turns.acquire().await.unwrap();
        // 20,001 conditions, for which there are 32,768 places.
        let long = format!("QUERY cpu{{{}n}} 0 10\n", "n,".repeat(20_000));
        let mut alone = connect(&long).await;
        waits(LIMIT..4 * LIMIT).await;
        let answer = line(&mut connect(&short).await).await;
        assert!(answer.starts_with("ERR MEMORY_LIMIT "), "{answer}");
        drop(turn);
        assert_eq!(line(&mut alone).await, "SERIES 0\n");
        waits(0..1).await;
        drop(shutdown);
    }

    /// Serves one client through a pipe, with a writer that keeps up to 64 KiB until it is flushed. Encryption
    /// does the same.
    async fn serve_through_a_pipe(
        idle_timeout: Duration,
        client: impl AsyncFnOnce(DuplexStream),
    ) -> anyhow::Result<()> {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let limits = ServerLimits {
            client_idle_timeout: idle_timeout,
            ..ServerLimits::default()
        };
        let (services, _) = Services::start(&engine, limits, None, &Arc::default(), None);
        let slots = Slots::new(1, idle_timeout, false);
        let slot = slots.enter([127, 0, 0, 1].into()).unwrap();
        let (_shutdown, receiver) = watch::channel(false);
        let (end, stream) = duplex(1_000);
        let (reader, writer) = split(stream);
        let writer = BufWriter::with_capacity(64 * 1024, writer);
        let serve = serve(reader, writer, &services, receiver, limits, &slot);
        let (result, ()) = timeout(Duration::from_secs(60), async {
            tokio::join!(serve, client(end))
        })
        .await
        .expect("nobody waits forever");
        result
    }

    #[tokio::test]
    async fn answers_arrive_through_a_writer_that_keeps_them() {
        let result = serve_through_a_pipe(Duration::from_secs(10), async |mut client| {
            // A short answer alone, and then far more than the pipe and the writer can hold.
            for (length, requests) in [(1, 1), (4096, 1_000), (1, 1)] {
                let message = "x".repeat(length);
                let request = format!("*2\r\n$4\r\nPING\r\n${length}\r\n{message}\r\n");
                let expected = format!("${length}\r\n{message}\r\n").repeat(requests);
                let request = request.repeat(requests);
                client.write_all(request.as_bytes()).await.unwrap();
                let mut answers = vec![0; expected.len()];
                client.read_exact(&mut answers).await.unwrap();
                assert!(answers == expected.as_bytes());
            }
        });
        result.await.unwrap();
    }

    /// All of the answer is in the writer, so the server has nothing left to write itself.
    #[tokio::test]
    async fn a_client_that_takes_nothing_from_the_writer_is_noticed() {
        let result = serve_through_a_pipe(Duration::from_millis(100), async |mut client| {
            let message = "x".repeat(5_000);
            let request = format!("*2\r\n$4\r\nPING\r\n$5000\r\n{message}\r\n");
            client.write_all(request.as_bytes()).await.unwrap();
            // Until the server gives up.
            client.write_all(&[b' '; 10_000]).await.unwrap_err();
        });
        let error = result.await.unwrap_err().to_string();
        assert!(error.contains("accepted no response data"), "{error}");
    }

    /// Reading on while writes are stored must not stand in the way of others that wait for room.
    #[tokio::test]
    async fn reading_on_never_waits_for_room() {
        let pressure = Pressure::default();
        let incoming = Incoming::new(3 * 2 * AHEAD_BYTES);
        let full = incoming.count(2 * AHEAD_BYTES);
        let mut input = Input::new(&b"more"[..], Room::new(&incoming, &pressure));
        input.bytes = b"x".repeat(BASE_BYTES);
        let most = 2 * AHEAD_BYTES;
        assert_eq!(input.read_on(most).await.unwrap(), 0);
        assert_eq!((incoming.waiting(), input.room.bytes()), (0, 0));
        drop(full);
        assert_eq!(input.read_on(most).await.unwrap(), 4);
        assert_eq!(input.room.bytes(), AHEAD_BYTES);
    }

    /// All of them send everything before they read, and their answers need far more than the limit.
    #[tokio::test]
    async fn clients_that_read_late_do_not_wait_for_each_other() {
        const CLIENTS: usize = 8;
        const REQUESTS: usize = 2_000;
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let limits = ServerLimits {
            client_idle_timeout: Duration::from_secs(10),
            ..ServerLimits::default()
        };
        tokio::spawn(serve_with_limits_until_shutdown(
            listener,
            engine,
            limits,
            future::pending(),
        ));

        let message = "x".repeat(4096);
        let request = format!("*2\r\n$4\r\nPING\r\n$4096\r\n{message}\r\n").repeat(REQUESTS);
        let answers: Arc<str> = format!("$4096\r\n{message}\r\n").repeat(REQUESTS).into();
        let request: Arc<str> = request.into();
        let mut clients = JoinSet::new();
        for _ in 0..CLIENTS {
            let (request, answers) = (Arc::clone(&request), Arc::clone(&answers));
            clients.spawn(async move {
                let socket = TcpSocket::new_v4().unwrap();
                // The system keeps less, so that more waits in the server.
                socket.set_recv_buffer_size(4096).unwrap();
                let mut stream = socket.connect(address).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                let mut received = vec![0; answers.len()];
                stream.read_exact(&mut received).await.unwrap();
                assert!(received == answers.as_bytes());
            });
        }
        let all = async { while clients.join_next().await.transpose().unwrap().is_some() {} };
        timeout(Duration::from_secs(60), all).await.unwrap();
    }
}
