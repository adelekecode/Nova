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
use nova_metrics::{Counter, Exposition, Gauge, Labels};
use tokio::{
    sync::{Mutex, Notify},
    time::{Instant, sleep_until, timeout, timeout_at},
};

use super::{Failure, stream::Progress};
use crate::{commands::Refusal, connection::Held, pressure::Pressure};

/// How much memory the bodies of all requests can take together in tests, and how much their points.
#[cfg(test)]
pub const MAX_BODIES_BYTES: usize = 8 * 1024 * 1024;
/// What a body takes before more of it arrived, which is enough for most. It takes the rest once that is full.
const FIRST_BYTES: usize = 64 * 1024;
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

    const fn parts(&self) -> [(&'static str, &Pool); 2] {
        [("bodies", &self.bodies), ("points", &self.points)]
    }

    /// Says how much of each part requests hold, and how often there was no room.
    pub fn describe(&self, pressure: &Pressure) -> String {
        let parts = self.parts().map(|(name, pool)| {
            format!(
                "{} bytes of {} for {name}, {} found no room, {} given up",
                pool.used(),
                pool.limit(pressure),
                pool.0.without_room.get(),
                pool.0.refused.get()
            )
        });
        parts.join(", ")
    }

    pub fn write(&self, text: &mut Exposition, pressure: &Pressure) {
        let parts = self.parts().map(|(name, pool)| ([("part", name)], pool));
        let each = || parts.iter().map(|(labels, pool)| (labels as Labels, *pool));
        text.gauges(
            "nova_http_body_bytes",
            "Memory that is reserved for the bodies of HTTP requests, and for the points in them.",
            each().map(|(labels, pool)| (labels, pool.used())),
        );
        text.gauges(
            "nova_http_body_limit_bytes",
            "How much memory all HTTP requests may reserve together. Less while memory is short on the machine.",
            each().map(|(labels, pool)| (labels, pool.limit(pressure))),
        );
        text.counters(
            "nova_http_bodies_without_room",
            "HTTP requests that waited because others had the memory for their body or its points.",
            each().map(|(labels, pool)| (labels, pool.0.without_room.get())),
        );
        text.counters(
            "nova_http_bodies_refused",
            "HTTP requests that were refused because they waited too long for that memory.",
            each().map(|(labels, pool)| (labels, pool.0.refused.get())),
        );
        text.counters(
            "nova_http_bodies_too_slow",
            "HTTP requests that were refused because their body held memory for longer than client_idle_timeout_ms while others waited for it.",
            each().map(|(labels, pool)| (labels, pool.0.too_slow.get())),
        );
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
    /// Tells bodies that hold memory that a request waits for some.
    wanted: Notify,
    /// Whether that request found no room and waits.
    waiting: Gauge,
    /// How many requests had to wait.
    without_room: Counter,
    /// How many of them waited too long.
    refused: Counter,
    /// How many bodies were refused because they took too long to arrive while others waited for their memory.
    too_slow: Counter,
}

impl Pool {
    fn new(max_bytes: usize) -> Self {
        Self(Arc::new(Shared {
            max_bytes,
            used: AtomicUsize::new(0),
            freed: Notify::new(),
            turn: Mutex::new(()),
            wanted: Notify::new(),
            waiting: Gauge::default(),
            without_room: Counter::default(),
            refused: Counter::default(),
            too_slow: Counter::default(),
        }))
    }

    /// How many bytes are reserved now.
    pub fn used(&self) -> usize {
        self.0.used.load(Relaxed)
    }

    /// How many bytes there are for all requests now.
    fn limit(&self, pressure: &Pressure) -> usize {
        pressure.shared_bytes(self.0.max_bytes)
    }

    /// Reserves memory, for which this waits if there isn't enough. Those who came first get it first. A request that
    /// needs more than there is has to wait until it is alone.
    ///
    /// When memory gets short, what is reserved already stays, and only new requests have less.
    pub async fn reserve(
        &self,
        bytes: usize,
        wait: Duration,
        pressure: &Pressure,
    ) -> Result<Room, Failure> {
        let taken = timeout(
            wait,
            self.wait_for(bytes, 0, pressure, std::future::pending()),
        );
        match taken.await {
            Ok(Some(shared)) => Ok(Room { shared, bytes }),
            _ => Err(self.no_room()),
        }
    }

    /// Makes the room of a body that arrives as large as `bytes`, as [`reserve`](Self::reserve) takes it, also if it
    /// held the room for too long when it is behind others in line.
    async fn grow(
        &self,
        room: &mut Room,
        bytes: usize,
        wait: Duration,
        patience: &Patience<'_>,
        pressure: &Pressure,
    ) -> Result<(), Failure> {
        let more = bytes.saturating_sub(room.bytes);
        let behind = self.needed_since(patience.until);
        match timeout(wait, self.wait_for(more, room.bytes, pressure, behind)).await {
            Ok(Some(_)) => {
                room.bytes += more;
                Ok(())
            }
            Ok(None) => Err(patience.too_slow()),
            Err(_) => Err(self.no_room()),
        }
    }

    fn no_room(&self) -> Failure {
        self.0.refused.increment();
        let message = "there is no room for the request, because of those from other clients; try again later";
        let refusal = Refusal::new("MEMORY_LIMIT", message);
        Failure::unavailable(refusal)
    }

    /// Waits until some time, and then until a request waits for room.
    async fn needed_since(&self, until: Instant) {
        sleep_until(until).await;
        loop {
            let wanted = self.0.wanted.notified();
            if self.0.waiting.get() > 0 {
                return;
            }
            wanted.await;
        }
    }

    /// Returns once the bytes are taken, besides the `own` that the request holds already, or `None` if `behind` ends
    /// while the request is behind another that waits.
    async fn wait_for(
        &self,
        bytes: usize,
        own: usize,
        pressure: &Pressure,
        behind: impl Future<Output = ()>,
    ) -> Option<Arc<Shared>> {
        let Self(shared) = self;
        // One that comes behind a request that waits has to wait as well.
        let is_behind = shared.waiting.get() > 0;
        if is_behind {
            shared.without_room.increment();
        }
        // The first in line gives up nothing: the others make room for it.
        let _turn = tokio::select! {
            turn = shared.turn.lock() => turn,
            () = behind => return None,
        };
        let mut waits = None;
        loop {
            // They notice everything that happens from here on.
            let (freed, changed) = (shared.freed.notified(), pressure.changed());
            if shared.take(bytes, own, self.limit(pressure)) {
                return Some(Arc::clone(shared));
            }
            if waits.is_none() {
                waits = Some(shared.waiting.enter());
                shared.wanted.notify_waiters();
                if !is_behind {
                    shared.without_room.increment();
                }
            }
            tokio::select! {
                () = freed => {}
                () = changed => {}
            }
        }
    }
}

impl Shared {
    /// Returns false, and changes nothing, if there isn't enough room. A single request always has enough, so one that
    /// holds `own` bytes already has enough once they are all that is used.
    fn take(&self, bytes: usize, own: usize, limit: usize) -> bool {
        let add = |used: usize| {
            let total = used.saturating_add(bytes);
            (used <= own || total <= limit).then_some(total)
        };
        self.used.fetch_update(Relaxed, Relaxed, add).is_ok()
    }
}

/// A part of the memory of a [`Pool`], which is free again once this is dropped.
#[derive(Debug)]
pub struct Room {
    shared: Arc<Shared>,
    bytes: usize,
}

impl Room {
    /// Takes a part away, so that only enough for `bytes` is left.
    pub fn split_off(&mut self, bytes: usize) -> Self {
        let rest = self.bytes.saturating_sub(bytes);
        self.bytes -= rest;
        Self {
            shared: Arc::clone(&self.shared),
            bytes: rest,
        }
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.shared.used.fetch_sub(self.bytes, Relaxed);
        self.shared.freed.notify_waiters();
    }
}

/// For how long a body may hold memory while it arrives, once others wait for some.
pub struct Patience<'a> {
    pool: &'a Pool,
    /// How long, from when it began.
    length: Duration,
    until: Instant,
}

impl<'a> Patience<'a> {
    /// From now on, for `patience`.
    pub fn new(pool: &'a Pool, patience: Duration) -> Self {
        Self {
            pool,
            length: patience,
            until: Instant::now() + patience,
        }
    }

    fn too_slow(&self) -> Failure {
        self.pool.0.too_slow.increment();
        let message = format!(
            "the body didn't arrive completely within {} ms, and others need its memory",
            self.length.as_millis()
        );
        Failure::unavailable(Refusal::new("MEMORY_LIMIT", message))
    }
}

/// The room of a body that arrives, which grows to what it may be once more arrived than fits.
struct Growing<'a> {
    room: &'a mut Room,
    most: usize,
    wait: Duration,
    pressure: &'a Pressure,
}

/// The body of a request, which has arrived completely.
pub struct Received {
    pub bytes: Vec<u8>,
    room: Room,
}

impl Received {
    /// Takes `bytes` more of the memory, for what is made of the body. This waits for them as
    /// [`reserve`](Pool::reserve) does.
    pub async fn grow(
        &mut self,
        bytes: usize,
        memory: &Pool,
        wait: Duration,
        pressure: &Pressure,
    ) -> Result<(), Failure> {
        let own = self.room.bytes;
        let taken = timeout(
            wait,
            memory.wait_for(bytes, own, pressure, std::future::pending()),
        );
        match taken.await {
            Ok(Some(_)) => {
                self.room.bytes += bytes;
                Ok(())
            }
            _ => Err(memory.no_room()),
        }
    }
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

    /// Reads all of it. Memory for it is reserved as it arrives: a little at first, and then all that it can need. It
    /// may hold that for `patience` while others wait for memory.
    pub async fn read(
        &mut self,
        max_bytes: usize,
        memory: &Pool,
        wait: Duration,
        patience: Duration,
        pressure: &Pressure,
    ) -> Result<Received, Failure> {
        let announced = self.announced;
        if announced.is_some_and(|bytes| bytes > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let size = announced.unwrap_or(max_bytes);
        let first = size.min(FIRST_BYTES);
        let mut room = memory.reserve(first, wait, pressure).await?;
        let patience = Patience::new(memory, patience);
        let bytes = Vec::with_capacity(announced.unwrap_or(0).min(first));
        let too_large = || too_large(max_bytes);
        let growing = Growing {
            room: &mut room,
            most: size,
            wait,
            pressure,
        };
        let bytes = self.collect(
            bytes,
            usize::MAX,
            max_bytes,
            too_large,
            Some(&patience),
            Some(growing),
        );
        let mut bytes = bytes.await?;
        if announced.is_none() {
            // Nobody knew how much it would be.
            bytes.shrink_to_fit();
            drop(room.split_off(bytes.len()));
        }
        Ok(Received { bytes, room })
    }

    /// Reads only as much as needed for the first few bytes. There are fewer if the body is shorter.
    pub async fn start(&mut self, bytes: usize) -> Result<Start, Failure> {
        // At least one part is always taken, and the reader limits how large one is.
        let too_large = || too_large(usize::MAX);
        let start = self.collect(Vec::new(), bytes, usize::MAX, too_large, None, None);
        start.await.map(Start)
    }

    /// Reads everything after the start, for which memory must be reserved, and may be held with `patience`. It is an
    /// error if all of it has more than `max_bytes`.
    pub async fn rest(
        &mut self,
        start: Start,
        max_bytes: usize,
        too_large: impl FnOnce() -> Failure,
        patience: &Patience<'_>,
    ) -> Result<Vec<u8>, Failure> {
        let Start(mut bytes) = start;
        if bytes.len() > max_bytes {
            return Err(too_large());
        }
        bytes.reserve_exact(self.announced.unwrap_or(0).saturating_sub(bytes.len()));
        self.collect(
            bytes,
            usize::MAX,
            max_bytes,
            too_large,
            Some(patience),
            None,
        )
        .await
    }

    /// Adds what arrives to some bytes, until there are `wanted` or the body ends.
    async fn collect(
        &mut self,
        mut bytes: Vec<u8>,
        wanted: usize,
        max_bytes: usize,
        too_large: impl FnOnce() -> Failure,
        patience: Option<&Patience<'_>>,
        mut growing: Option<Growing<'_>>,
    ) -> Result<Vec<u8>, Failure> {
        let mut until = Instant::now() + BODY_TIMEOUT;
        // From when on others may need the memory that it holds.
        let mut held_until = patience.map(|patience| patience.until);
        loop {
            if bytes.len() >= wanted {
                return Ok(bytes);
            }
            let next = timeout_at(until, self.next());
            let part = match (patience, held_until) {
                (Some(patience), Some(held_until)) => tokio::select! {
                    part = next => part,
                    () = patience.pool.needed_since(held_until) => return Err(patience.too_slow()),
                },
                _ => next.await,
            };
            let Ok(part) = part else {
                let message = "the body of the request took too long to arrive";
                return Err(Refusal::new("TIMEOUT", message).into());
            };
            let Some(part) = part? else {
                return Ok(bytes);
            };
            if part.len() > max_bytes - bytes.len() {
                return Err(too_large());
            }
            if let (Some(growing), Some(patience)) = (&mut growing, patience) {
                let needed = bytes.len() + part.len();
                if needed > growing.room.bytes {
                    // All that it can need at once, so that it waits for room at most once more.
                    let bytes_wanted = growing.most.max(needed);
                    let pool = patience.pool;
                    let asked = Instant::now();
                    pool.grow(
                        growing.room,
                        bytes_wanted,
                        growing.wait,
                        patience,
                        growing.pressure,
                    )
                    .await?;
                    // Nothing was read meanwhile, so the client gets that time back.
                    let waited = asked.elapsed();
                    until += waited;
                    held_until = held_until.map(|held_until| held_until + waited);
                    bytes.reserve_exact(bytes_wanted.saturating_sub(bytes.len()));
                }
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
        pressure: Arc<Pressure>,
    }

    impl Requests {
        /// Starts a request, and gives it time to get what it needs.
        async fn start(&self, bytes: usize) -> task::JoinHandle<Room> {
            let (pool, pressure) = (self.pool.clone(), Arc::clone(&self.pressure));
            let request = task::spawn(async move {
                let room = pool.reserve(bytes, LONG, &pressure).await;
                room.unwrap_or_else(|_| panic!("no room for {bytes} bytes"))
            });
            sleep(Duration::from_millis(20)).await;
            request
        }

        fn used(&self) -> usize {
            self.pool.used()
        }

        /// How many found no room, and how many of them gave up.
        fn counts(&self) -> (u64, u64) {
            let Pool(shared) = &self.pool;
            (shared.without_room.get(), shared.refused.get())
        }
    }

    async fn end(request: task::JoinHandle<Room>) -> Room {
        timeout(LONG, request).await.expect("room in time").unwrap()
    }

    fn requests(bytes: usize) -> Requests {
        Requests {
            pool: Pool::new(bytes),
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
        assert_eq!(all.counts(), (1, 0));
        assert!(!all.start(1).await.is_finished());
        // One behind it waits too, and each counts once although the level changes.
        assert!(!all.start(1).await.is_finished());
        all.pressure.set_level(3);
        sleep(Duration::from_millis(20)).await;
        assert_eq!(all.counts(), (3, 0));
        drop((third, fourth));
        sleep(Duration::from_millis(20)).await;
        end(all.start(1).await).await;
        assert_eq!(all.counts(), (3, 0), "nobody waits anymore");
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
            .reserve(700, short, &all.pressure)
            .await
            .unwrap_err();
        assert_eq!(failure.refusal.code, "MEMORY_LIMIT");
        assert_eq!(all.counts(), (1, 1));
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
