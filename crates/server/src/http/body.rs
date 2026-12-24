//! The bodies of requests and answers, and the memory they take.

use std::{
    convert::Infallible,
    future::poll_fn,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::Duration,
};

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use nova_metrics::Gauge;
use tokio::{
    sync::{Mutex, Notify},
    time::{Instant, timeout, timeout_at},
};

use super::{Failure, stream::Progress};
use crate::{commands::Refusal, connection::Held, pressure::Pressure};

/// How much memory the bodies of all requests can take together in tests, and how much their points.
#[cfg(test)]
pub const MAX_BODIES_BYTES: usize = 8 * 1024 * 1024;
/// How long a client has for a body. Each time that another [`BYTES_PER_SECOND`] arrived, it has a second more.
const BODY_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const BYTES_PER_SECOND: u32 = 16 * 1024;
/// How much of a body is still read after its request was refused, and for how long. Closing the connection at once
/// would lose the answer on its way to some clients.
const MAX_DROPPED_BYTES: usize = 64 * 1024;
const DROP_TIMEOUT: Duration = Duration::from_secs(1);
/// Answers are passed on in pieces of this size.
const PIECE_BYTES: usize = 64 * 1024;

/// The memory for requests. Whoever waits for that of points can already have some for a body, but never the other way
/// round. So nobody waits forever.
#[derive(Clone, Debug)]
pub struct RequestMemory {
    /// For bodies that arrive.
    pub bodies: Pool,
    /// For their points, until those are stored.
    pub points: Pool,
}

impl RequestMemory {
    /// Bodies can take a third of `bytes` together, and their points what is left of the rest when `kept` bytes are
    /// kept for something else.
    pub fn new(bytes: usize, kept: usize) -> Self {
        Self {
            bodies: Pool::new(bytes / 3),
            points: Pool::new((bytes - bytes / 3).saturating_sub(kept)),
        }
    }
}

/// Memory that several requests share. While memory is short on the machine, it is less.
#[derive(Clone, Debug)]
pub struct Pool(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    /// What there is while memory isn't short.
    max_bytes: usize,
    used: AtomicUsize,
    /// Wakes the request that waits for room.
    freed: Notify,
    /// Held by the first request that waits. The others wait for this, in the order in which they came.
    turn: Mutex<()>,
}

impl Pool {
    fn new(max_bytes: usize) -> Self {
        Self(Arc::new(Shared {
            max_bytes,
            used: AtomicUsize::new(0),
            freed: Notify::new(),
            turn: Mutex::new(()),
        }))
    }

    /// Reserves memory, for which this waits if there isn't enough. Those who came first get it first. A request that
    /// needs more than there is has to wait until it is alone.
    ///
    /// When memory gets short, what is reserved already stays, and only new requests have less. The gauge counts the
    /// memory for exactly as long as it is reserved.
    pub async fn reserve(
        &self,
        bytes: usize,
        wait: Duration,
        pressure: &Pressure,
        reserved: &Arc<Gauge>,
    ) -> Result<Room, Failure> {
        if let Ok(shared) = timeout(wait, self.wait_for(bytes, pressure)).await {
            reserved.raise(bytes as u64);
            let reserved = Arc::clone(reserved);
            return Ok(Room {
                shared,
                reserved,
                bytes,
            });
        }
        let message = "there is no room for the request, because of those from other clients; try again later";
        let refusal = Refusal::new("MEMORY_LIMIT", message);
        Err(Failure::unavailable(refusal))
    }

    /// Returns once the bytes are taken.
    async fn wait_for(&self, bytes: usize, pressure: &Pressure) -> Arc<Shared> {
        let Self(shared) = self;
        let _turn = shared.turn.lock().await;
        loop {
            // They notice everything that happens from here on.
            let (freed, changed) = (shared.freed.notified(), pressure.changed());
            if shared.take(bytes, pressure.shared_bytes(shared.max_bytes)) {
                return Arc::clone(shared);
            }
            tokio::select! {
                () = freed => {}
                () = changed => {}
            }
        }
    }
}

impl Shared {
    /// Returns false, and changes nothing, if there isn't enough room. A single request always has enough.
    fn take(&self, bytes: usize, limit: usize) -> bool {
        let add = |used: usize| {
            let total = used.saturating_add(bytes);
            (used == 0 || total <= limit).then_some(total)
        };
        self.used.fetch_update(Relaxed, Relaxed, add).is_ok()
    }
}

/// A part of the memory of a [`Pool`], which is free again once this is dropped.
#[derive(Debug)]
pub struct Room {
    shared: Arc<Shared>,
    reserved: Arc<Gauge>,
    bytes: usize,
}

impl Room {
    /// Takes a part away, so that only enough for `bytes` is left.
    pub fn split_off(&mut self, bytes: usize) -> Self {
        let rest = self.bytes.saturating_sub(bytes);
        self.bytes -= rest;
        Self {
            shared: Arc::clone(&self.shared),
            reserved: Arc::clone(&self.reserved),
            bytes: rest,
        }
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        // Before others can have it, so that it never counts twice.
        self.reserved.lower(self.bytes as u64);
        self.shared.used.fetch_sub(self.bytes, Relaxed);
        self.shared.freed.notify_waiters();
    }
}

/// The body of a request, which has arrived completely.
pub struct Received {
    pub bytes: Vec<u8>,
    _room: Room,
}

/// What has arrived of a body, if nothing was reserved for it yet. It is at most a few kilobytes more than was needed.
pub struct Start(Vec<u8>);

impl Start {
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The body of a request, as it arrives.
pub struct RequestBody {
    body: Incoming,
    /// How many bytes the client said that there are.
    announced: Option<usize>,
    is_complete: bool,
    /// Whether the client only sends it once somebody reads it.
    waits_for_permission: bool,
}

impl RequestBody {
    pub fn new(body: Incoming, waits_for_permission: bool) -> Self {
        let announced = body.size_hint().exact();
        Self {
            announced: announced.map(|bytes| usize::try_from(bytes).unwrap_or(usize::MAX)),
            is_complete: body.is_end_stream(),
            body,
            waits_for_permission,
        }
    }

    /// Returns how long it is, if the client said so.
    pub fn announced(&self) -> Option<usize> {
        self.announced
    }

    /// Reads all of it. Memory for it is reserved before that.
    pub async fn read(
        &mut self,
        max_bytes: usize,
        memory: &Pool,
        wait: Duration,
        pressure: &Pressure,
        reserved: &Arc<Gauge>,
    ) -> Result<Received, Failure> {
        let announced = self.announced;
        if announced.is_some_and(|bytes| bytes > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let size = announced.unwrap_or(max_bytes);
        let mut room = memory.reserve(size, wait, pressure, reserved).await?;
        let bytes = Vec::with_capacity(announced.unwrap_or(0));
        let too_large = || too_large(max_bytes);
        let bytes = self.collect(bytes, usize::MAX, max_bytes, too_large);
        let mut bytes = bytes.await?;
        if announced.is_none() {
            // Nobody knew how much it would be.
            bytes.shrink_to_fit();
            drop(room.split_off(bytes.len()));
        }
        Ok(Received { bytes, _room: room })
    }

    /// Reads only as much as needed for the first few bytes. There are fewer if the body is shorter.
    pub async fn start(&mut self, bytes: usize) -> Result<Start, Failure> {
        // At least one part is always taken, and the reader limits how large one is.
        let too_large = || too_large(usize::MAX);
        let start = self.collect(Vec::new(), bytes, usize::MAX, too_large);
        start.await.map(Start)
    }

    /// Reads everything after the start, for which memory must be reserved. It is an error if all of it has more than
    /// `max_bytes`.
    pub async fn rest(
        &mut self,
        start: Start,
        max_bytes: usize,
        too_large: impl FnOnce() -> Failure,
    ) -> Result<Vec<u8>, Failure> {
        let Start(mut bytes) = start;
        if bytes.len() > max_bytes {
            return Err(too_large());
        }
        bytes.reserve_exact(self.announced.unwrap_or(0).saturating_sub(bytes.len()));
        self.collect(bytes, usize::MAX, max_bytes, too_large).await
    }

    /// Adds what arrives to some bytes, until there are `wanted` or the body ends.
    async fn collect(
        &mut self,
        mut bytes: Vec<u8>,
        wanted: usize,
        max_bytes: usize,
        too_large: impl FnOnce() -> Failure,
    ) -> Result<Vec<u8>, Failure> {
        let mut until = Instant::now() + BODY_TIMEOUT;
        loop {
            if bytes.len() >= wanted {
                return Ok(bytes);
            }
            let Ok(part) = timeout_at(until, self.next()).await else {
                let message = "the body of the request took too long to arrive";
                return Err(Refusal::new("TIMEOUT", message).into());
            };
            let Some(part) = part? else {
                return Ok(bytes);
            };
            if part.len() > max_bytes - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&part);
            let length = u32::try_from(part.len()).unwrap_or(u32::MAX);
            until += Duration::from_secs(1) * length / BYTES_PER_SECOND;
        }
    }

    /// Returns the next part, or `None` after the last one.
    async fn next(&mut self) -> Result<Option<Bytes>, Failure> {
        self.waits_for_permission = false;
        while !self.is_complete {
            match poll_fn(|context| Pin::new(&mut self.body).poll_frame(context)).await {
                Some(Ok(frame)) => {
                    // Anything else is a header that came after the body.
                    if let Ok(part) = frame.into_data() {
                        return Ok(Some(part));
                    }
                }
                Some(Err(error)) => {
                    let message = format!("the body of the request is malformed: {error}");
                    return Err(Refusal::new("INVALID_ARGUMENT", message).into());
                }
                None => self.is_complete = true,
            }
        }
        Ok(None)
    }

    /// Ends a request that may have been refused before its body was read. Returns whether the connection can be used
    /// again.
    pub async fn finish(mut self) -> bool {
        if self.waits_for_permission {
            return self.is_complete;
        }
        let mut left = MAX_DROPPED_BYTES;
        let rest = async {
            while let Ok(Some(part)) = self.next().await {
                let Some(less) = left.checked_sub(part.len()) else {
                    return false;
                };
                left = less;
            }
            self.is_complete
        };
        timeout(DROP_TIMEOUT, rest).await.unwrap_or(false)
    }
}

pub fn too_large(max_bytes: usize) -> Failure {
    let message = format!("request exceeds maximum of {max_bytes} bytes");
    Refusal::new("REQUEST_TOO_LARGE", message).into()
}

/// The body of an answer.
pub struct Answer {
    bytes: Bytes,
    /// Keeps the memory reserved for as long as the client takes.
    _held: Option<Held>,
    progress: Arc<Progress>,
}

impl Answer {
    pub fn new(bytes: impl Into<Bytes>, held: Option<Held>, progress: Arc<Progress>) -> Self {
        Self {
            bytes: bytes.into(),
            _held: held,
            progress,
        }
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        self.progress.end_answer();
    }
}

impl Body for Answer {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        if self.bytes.is_empty() {
            return Poll::Ready(None);
        }
        let length = self.bytes.len().min(PIECE_BYTES);
        Poll::Ready(Some(Ok(Frame::data(self.bytes.split_to(length)))))
    }

    fn is_end_stream(&self) -> bool {
        self.bytes.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.bytes.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        task,
        time::{sleep, timeout},
    };

    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    struct Requests {
        pool: Pool,
        reserved: Arc<Gauge>,
        pressure: Arc<Pressure>,
    }

    impl Requests {
        /// Starts a request, and gives it time to get what it needs.
        async fn start(&self, bytes: usize) -> task::JoinHandle<Room> {
            let (pool, pressure) = (self.pool.clone(), Arc::clone(&self.pressure));
            let reserved = Arc::clone(&self.reserved);
            let request = task::spawn(async move {
                let room = pool.reserve(bytes, LONG, &pressure, &reserved).await;
                room.unwrap_or_else(|_| panic!("no room for {bytes} bytes"))
            });
            sleep(Duration::from_millis(20)).await;
            request
        }

        fn used(&self) -> usize {
            let used = self.pool.0.used.load(Relaxed);
            assert_eq!(self.reserved.get(), used as u64);
            used
        }
    }

    async fn end(request: task::JoinHandle<Room>) -> Room {
        timeout(LONG, request).await.expect("room in time").unwrap()
    }

    fn requests(bytes: usize) -> Requests {
        Requests {
            pool: Pool::new(bytes),
            reserved: Arc::default(),
            pressure: Arc::default(),
        }
    }

    #[tokio::test]
    async fn new_requests_share_less_while_memory_is_short() {
        let all = requests(800);
        let first = end(all.start(500).await).await;
        let second = end(all.start(200).await).await;
        all.pressure.set_level(2);
        // Both keep what they have. There is room for 200 bytes now, but not next to them.
        let third = all.start(100).await;
        drop(first);
        sleep(Duration::from_millis(20)).await;
        assert!(!third.is_finished());
        assert_eq!(all.used(), 200);
        drop(second);
        let third = end(third).await;
        let fourth = end(all.start(100).await).await;
        assert!(!all.start(1).await.is_finished());
        drop((third, fourth));
    }

    #[tokio::test]
    async fn waiting_requests_go_on_once_memory_is_less_short() {
        let all = requests(800);
        all.pressure.set_level(3);
        let _first = end(all.start(200).await).await;
        let waiting = [all.start(200).await, all.start(200).await];
        all.pressure.set_level(1);
        sleep(Duration::from_millis(20)).await;
        assert_eq!(
            waiting.each_ref().map(task::JoinHandle::is_finished),
            [true, false]
        );
        all.pressure.set_level(0);
        for request in waiting {
            // The memory stays taken.
            std::mem::forget(end(request).await);
        }
        assert_eq!(all.used(), 600);
    }

    /// It neither waits forever nor lets others through together with it.
    #[tokio::test]
    async fn a_request_larger_than_the_memory_is_alone() {
        for level in 0..=3 {
            let all = requests(800);
            all.pressure.set_level(level);
            let small = end(all.start(1).await).await;
            let large = all.start(900).await;
            let others = [all.start(1).await, all.start(1).await];
            assert!(!large.is_finished(), "level {level}");
            // They came later, so they don't hold it up although there would be room.
            assert!(others.iter().all(|other| !other.is_finished()));
            drop(small);
            let large = end(large).await;
            sleep(Duration::from_millis(20)).await;
            assert!(others.iter().all(|other| !other.is_finished()));
            assert_eq!(all.used(), 900);
            drop(large);
            for other in others {
                end(other).await;
            }
            assert_eq!(all.used(), 0);
        }
    }

    #[tokio::test]
    async fn a_request_that_gives_up_holds_up_nobody() {
        let all = requests(800);
        let first = end(all.start(800).await).await;
        let short = Duration::from_millis(50);
        let failure = all
            .pool
            .reserve(700, short, &all.pressure, &all.reserved)
            .await
            .unwrap_err();
        assert_eq!(failure.refusal.code, "MEMORY_LIMIT");
        // One whose client left is dropped while it waits.
        all.start(700).await.abort();
        let last = all.start(300).await;
        drop(first);
        let mut room = end(last).await;
        let part = room.split_off(100);
        assert_eq!((room.bytes, part.bytes, all.used()), (100, 200, 300));
        drop(part);
        assert_eq!(all.used(), 100);
    }
}
