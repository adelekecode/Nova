//! The memory of requests that have only partly arrived, except for those over HTTP.
//!
//! Every connection has a small buffer that isn't counted. To read more than that, it needs room, which all connections
//! share. Without room, it stops reading, so that the client waits and nothing else happens to it. What is left of a
//! request while it waits for something else counts here too.

use std::{
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
    time::Duration,
};

use nova_metrics::{Counter, Exposition};
use tokio::{
    sync::{Notify, Semaphore, SemaphorePermit},
    time::{Instant, sleep_until},
};

use crate::pressure::Pressure;

/// What every connection may keep without room. It is also how much is read at once at first.
pub const BASE_BYTES: usize = 8 * 1024;
/// The room of a connection that reads ahead, which is also the most that is read at once.
pub const AHEAD_BYTES: usize = 64 * 1024;

/// The memory that all connections share.
///
/// A connection takes its room in two steps. The first is enough for most requests, so many fit at once. Whoever needs
/// more takes the second, which is enough for any. First steps never take more than half of the memory. Otherwise, those
/// of large requests could take all of it, and then wait for each other.
#[derive(Debug)]
pub struct Incoming {
    /// What there is while memory isn't short.
    max_bytes: usize,
    /// This, the next, and how many wait need one order for all threads. Otherwise, whoever frees room could see nobody
    /// waiting, while whoever begins to wait still sees too little.
    bytes: AtomicUsize,
    /// How much of it are first steps.
    first_bytes: AtomicUsize,
    first: Line,
    second: Line,
    /// Tells those that hold room that somebody waits for it.
    wanted: Notify,
    /// Lets one connection at a time go on without room. It then only waits for its own client, so that those that
    /// hold the room and wait for each other can't stop everything.
    extra: Semaphore,
    without_room: Counter,
    closed: Counter,
    #[cfg(test)]
    taken: Counter,
}

/// Connections that wait for the same step.
#[derive(Debug)]
struct Line {
    waiting: AtomicUsize,
    /// Held by the first of them. The others wait for this, in the order in which they came.
    turn: Semaphore,
    /// Wakes the first of them.
    freed: Notify,
}

/// What a connection takes next.
#[derive(Clone, Copy, Debug)]
enum Step {
    /// [`AHEAD_BYTES`].
    First,
    /// Some bytes more.
    Second(usize),
}

impl Step {
    const fn bytes(self) -> usize {
        match self {
            Self::First => AHEAD_BYTES,
            Self::Second(bytes) => bytes,
        }
    }
}

impl Line {
    fn new() -> Self {
        Self {
            waiting: AtomicUsize::new(0),
            turn: Semaphore::new(1),
            freed: Notify::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.waiting.load(SeqCst) == 0
    }

    fn wake(&self) {
        if !self.is_empty() {
            self.freed.notify_one();
        }
    }
}

impl Incoming {
    /// They can take a third of `max_waiting_bytes`.
    pub fn new(max_waiting_bytes: usize) -> Self {
        Self {
            max_bytes: max_waiting_bytes / 3,
            bytes: AtomicUsize::new(0),
            first_bytes: AtomicUsize::new(0),
            first: Line::new(),
            second: Line::new(),
            wanted: Notify::new(),
            extra: Semaphore::new(1),
            without_room: Counter::default(),
            closed: Counter::default(),
            #[cfg(test)]
            taken: Counter::default(),
        }
    }

    /// How many bytes are taken now.
    pub fn bytes(&self) -> usize {
        self.bytes.load(SeqCst)
    }

    fn limit(&self, pressure: &Pressure) -> usize {
        pressure.shared_bytes(self.max_bytes)
    }

    fn is_wanted(&self) -> bool {
        !(self.first.is_empty() && self.second.is_empty())
    }

    const fn line(&self, step: Step) -> &Line {
        match step {
            Step::First => &self.first,
            Step::Second(_) => &self.second,
        }
    }

    /// Takes a step if there is room for it and nobody waits for one.
    fn try_take(&self, step: Step, pressure: &Pressure) -> Option<Taken<'_>> {
        let line = self.line(step);
        if !line.is_empty() {
            return None;
        }
        let taken = self.take(step, pressure);
        if taken.is_none() {
            // Somebody who began to wait meanwhile could have found less than there is.
            line.wake();
        }
        taken
    }

    /// Takes a step if there is room for it. If there isn't, this wakes nobody, as it could be the one that waits.
    fn take(&self, step: Step, pressure: &Pressure) -> Option<Taken<'_>> {
        let limit = self.limit(pressure);
        let is_first = matches!(step, Step::First);
        if is_first && !add(&self.first_bytes, AHEAD_BYTES, most_first(limit)) {
            return None;
        }
        if !add(&self.bytes, step.bytes(), limit) {
            if is_first {
                self.first_bytes.fetch_sub(AHEAD_BYTES, SeqCst);
            }
            return None;
        }
        Some(self.taken(step.bytes(), is_first, None))
    }

    fn taken<'a>(
        &'a self,
        bytes: usize,
        is_first: bool,
        extra: Option<SemaphorePermit<'a>>,
    ) -> Taken<'a> {
        #[cfg(test)]
        self.taken.increment();
        Taken {
            incoming: self,
            bytes,
            is_first,
            extra,
        }
    }

    /// Counts memory that is in use already, also if there is no room for it.
    pub fn count(&self, bytes: usize) -> Taken<'_> {
        self.bytes.fetch_add(bytes, SeqCst);
        self.taken(bytes, false, None)
    }

    /// Takes room for what a connection collects, for which it doesn't wait.
    pub fn collect(&self, bytes: usize, pressure: &Pressure) -> Option<Taken<'_>> {
        if self.is_wanted() {
            return None;
        }
        self.try_take(Step::Second(bytes), pressure)
    }

    /// Frees some bytes, and some of first steps.
    fn free(&self, bytes: usize, first_bytes: usize) {
        if bytes + first_bytes == 0 {
            return;
        }
        self.bytes.fetch_sub(bytes, SeqCst);
        self.first_bytes.fetch_sub(first_bytes, SeqCst);
        self.first.wake();
        self.second.wake();
    }

    /// Waits for room, or for the turn to go on without. Those who came first get it first.
    async fn wait(&self, step: Step, pressure: &Pressure) -> Taken<'_> {
        let line = self.line(step);
        let _waits = Waits::new(self, line);
        self.without_room.increment();
        // Neither of the two is ever closed.
        let _turn = line.turn.acquire().await;
        loop {
            // It notices everything that happens from here on.
            let (freed, changed) = (line.freed.notified(), pressure.changed());
            if let Some(taken) = self.take(step, pressure) {
                return taken;
            }
            tokio::select! {
                extra = self.extra.acquire() => {
                    self.bytes.fetch_add(step.bytes(), SeqCst);
                    return self.taken(step.bytes(), false, extra.ok());
                }
                () = freed => {}
                () = changed => {}
            }
        }
    }

    /// Waits until some time, and then until connections wait for room.
    async fn needed_since(&self, until: Instant) {
        sleep_until(until).await;
        loop {
            let wanted = self.wanted.notified();
            if self.is_wanted() {
                return;
            }
            wanted.await;
        }
    }

    /// Counts a connection that is closed because its client held room for too long.
    pub fn count_closed(&self) {
        self.closed.increment();
    }

    /// Says how much is taken, and how often it was too much.
    pub fn describe(&self, pressure: &Pressure) -> String {
        format!(
            "{} bytes of {}, {} found no room, {} closed",
            self.bytes(),
            self.limit(pressure),
            self.without_room.get(),
            self.closed.get()
        )
    }

    pub fn write(&self, text: &mut Exposition, pressure: &Pressure) {
        text.gauge(
            "nova_request_buffer_bytes",
            "Memory that is reserved for requests that have only partly arrived, and for those that wait to be stored. Over HTTP, nova_http_body_bytes has it.",
            self.bytes(),
        );
        text.gauge(
            "nova_request_buffer_limit_bytes",
            "How much memory such requests may reserve together. Less while memory is short on the machine.",
            self.limit(pressure),
        );
        text.counter(
            "nova_request_buffers_closed",
            "Connections that were closed because a request took too long to arrive, or answers too long to be taken, while others waited for the memory of the requests.",
            self.closed.get(),
        );
    }

    /// How often room was taken.
    #[cfg(test)]
    pub fn times_taken(&self) -> u64 {
        self.taken.get()
    }

    /// How many connections wait for room.
    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.first.waiting.load(SeqCst) + self.second.waiting.load(SeqCst)
    }
}

/// How much of the limit first steps can take. One always fits.
fn most_first(limit: usize) -> usize {
    (limit / 2).max(AHEAD_BYTES)
}

/// Adds to a count unless that makes it larger than a limit. Returns whether it did.
fn add(count: &AtomicUsize, bytes: usize, limit: usize) -> bool {
    let sum = |total: usize| {
        let sum = total.checked_add(bytes)?;
        (sum <= limit).then_some(sum)
    };
    count.fetch_update(SeqCst, SeqCst, sum).is_ok()
}

/// A connection that waits for room.
struct Waits<'a>(&'a Line);

impl<'a> Waits<'a> {
    fn new(incoming: &Incoming, line: &'a Line) -> Self {
        line.waiting.fetch_add(1, SeqCst);
        incoming.wanted.notify_waiters();
        Self(line)
    }
}

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, SeqCst);
    }
}

/// Memory that counts until this is dropped.
#[derive(Debug)]
pub struct Taken<'a> {
    incoming: &'a Incoming,
    bytes: usize,
    /// Whether this counts as a first step.
    is_first: bool,
    /// Set if there was no room for it.
    extra: Option<SemaphorePermit<'a>>,
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let first_bytes = if self.is_first { AHEAD_BYTES } else { 0 };
        self.incoming.free(self.bytes, first_bytes);
    }
}

/// A request took too long to arrive while others waited for its memory.
#[derive(Debug, Eq, PartialEq)]
pub struct Overdue;

/// The room of one connection.
pub struct Room<'a> {
    incoming: &'a Incoming,
    pressure: &'a Pressure,
    taken: Option<Taken<'a>>,
    /// How this waits for more. It keeps its place in the line if nobody waits for this in between.
    waiting: Option<Pin<Box<dyn Future<Output = Taken<'a>> + Send + 'a>>>,
    /// Since when it waits for its client to send the rest of a request.
    since: Option<Instant>,
    /// How long it has waited for its client to take answers.
    held_up: Duration,
}

impl<'a> Room<'a> {
    pub const fn new(incoming: &'a Incoming, pressure: &'a Pressure) -> Self {
        Self {
            incoming,
            pressure,
            taken: None,
            waiting: None,
            since: None,
            held_up: Duration::ZERO,
        }
    }

    /// How much it has.
    pub fn bytes(&self) -> usize {
        self.taken.as_ref().map_or(0, |taken| taken.bytes)
    }

    /// Whether it goes on although there wasn't room for it. It must not read more than it needs then.
    pub fn is_extra(&self) -> bool {
        self.taken
            .as_ref()
            .is_some_and(|taken| taken.extra.is_some())
    }

    /// Whether others wait for room.
    pub fn is_wanted(&self) -> bool {
        self.incoming.is_wanted()
    }

    /// Takes room to read ahead, if there is some that nobody waits for.
    pub fn read_ahead(&mut self) {
        if self.taken.is_none() && !self.incoming.is_wanted() {
            self.taken = self.incoming.try_take(Step::First, self.pressure);
        }
    }

    /// Takes the next step, for which it waits if there isn't enough room. With the second, it has at least `whole`
    /// bytes. Nothing is lost if this is cancelled.
    ///
    /// The time that its client has stands still meanwhile, since the client can't do anything about it. That holds up
    /// nobody forever: whoever waits for a client has a limited time once others wait, and those that wait for a step get
    /// it in turn.
    pub async fn grow(&mut self, whole: usize) {
        self.since = None;
        let (incoming, pressure) = (self.incoming, self.pressure);
        let step = self.next_step(whole);
        let more = if let Some(waiting) = &mut self.waiting {
            waiting.await
        } else if self.is_extra() {
            // It has the turn to go on without room already.
            incoming.count(step.bytes())
        } else if let Some(taken) = incoming.try_take(step, pressure) {
            taken
        } else {
            let waiting = Box::pin(incoming.wait(step, pressure));
            self.waiting.insert(waiting).await
        };
        self.waiting = None;
        self.adopt(more);
    }

    /// Takes the next step if that needs no waiting. Otherwise, this returns false, and it doesn't join the line.
    pub fn try_grow(&mut self, whole: usize) -> bool {
        if self.waiting.is_some() {
            return false;
        }
        let step = self.next_step(whole);
        let more = if self.is_extra() {
            Some(self.incoming.count(step.bytes()))
        } else {
            self.incoming.try_take(step, self.pressure)
        };
        let has_grown = more.is_some();
        if let Some(more) = more {
            self.adopt(more);
        }
        has_grown
    }

    fn next_step(&self, whole: usize) -> Step {
        match self.bytes() {
            0 => Step::First,
            bytes => Step::Second(whole.saturating_sub(bytes)),
        }
    }

    fn adopt(&mut self, mut more: Taken<'a>) {
        let Some(taken) = &mut self.taken else {
            self.taken = Some(more);
            return;
        };
        taken.bytes += std::mem::take(&mut more.bytes);
        taken.extra = taken.extra.take().or(more.extra.take());
        // Both together are no first step anymore, which leaves room for another.
        if std::mem::take(&mut taken.is_first) {
            self.incoming.free(0, AHEAD_BYTES);
        }
    }

    /// Leaves the line, and lets another one go on without room. Whoever waits for something else than its client must
    /// not stand in the way of others.
    pub fn step_aside(&mut self) {
        self.waiting = None;
        if let Some(taken) = &mut self.taken {
            taken.extra = None;
        }
    }

    /// Gives back all.
    pub fn give_back(&mut self) {
        self.waiting = None;
        self.since = None;
        self.held_up = Duration::ZERO;
        self.taken = None;
    }

    /// Gives back all but a first step. Returns false if there is no room for one, and keeps all then.
    pub fn give_back_second(&mut self) -> bool {
        let most = most_first(self.incoming.limit(self.pressure));
        let Some(taken) = &mut self.taken else {
            return false;
        };
        if !taken.is_first {
            if !add(&self.incoming.first_bytes, AHEAD_BYTES, most) {
                return false;
            }
            taken.is_first = true;
        }
        let less = taken.bytes - AHEAD_BYTES;
        taken.bytes -= less;
        self.incoming.free(less, 0);
        true
    }

    /// Notes that a request has arrived completely.
    pub const fn finish_request(&mut self) {
        self.since = None;
    }

    /// Waits until the rest of the request took too long and somebody else needs the room. The time begins when this
    /// is first called for a request. Nothing is lost if this is cancelled.
    pub async fn overdue(&mut self, patience: Duration) -> Overdue {
        let since = *self.since.get_or_insert_with(Instant::now);
        self.incoming.needed_since(since + patience).await;
        Overdue
    }

    /// Waits until its client held it up for too long by not taking answers, and somebody else needs the room. Only the
    /// time in which this waits counts, and all of it together. Waits forever without room.
    pub async fn held_up(&mut self, patience: Duration) -> Overdue {
        if self.taken.is_none() {
            return std::future::pending().await;
        }
        let start = Instant::now();
        let until = start + patience.saturating_sub(self.held_up);
        let _adds = AddsElapsed {
            start,
            total: &mut self.held_up,
        };
        self.incoming.needed_since(until).await;
        Overdue
    }

    /// Notes that its client has taken enough answers, or all.
    pub const fn go_on(&mut self) {
        self.held_up = Duration::ZERO;
    }
}

/// Adds the time until it is dropped to a total.
struct AddsElapsed<'a> {
    start: Instant,
    total: &'a mut Duration,
}

impl Drop for AddsElapsed<'_> {
    fn drop(&mut self) {
        *self.total += self.start.elapsed();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, DuplexStream, ReadHalf, split},
        sync::watch,
        task::JoinSet,
        time::{Instant, sleep, timeout},
    };

    use super::{AHEAD_BYTES, BASE_BYTES, Incoming, Overdue, Room};
    use crate::{
        ServerLimits,
        connection::MAX_UNSENT_BYTES,
        pressure::Pressure,
        testing::{TestServer, line, until},
    };

    const LONG: Duration = Duration::from_secs(60);
    const SHORT: Duration = Duration::from_millis(50);
    /// What the largest request takes.
    const WHOLE: usize = 256 * 1024;

    /// Returns whether something still waits after a moment.
    async fn waits(waiting: impl Future) -> bool {
        timeout(SHORT, waiting).await.is_err()
    }

    #[tokio::test(start_paused = true)]
    async fn one_goes_on_without_room_and_the_others_wait_in_line() {
        let pressure = Pressure::default();
        // Two first steps are half of it.
        let incoming = Incoming::new(3 * 4 * AHEAD_BYTES);
        let new = || Room::new(&incoming, &pressure);
        let (mut one, mut two, mut extra, mut next, mut last) = (new(), new(), new(), new(), new());
        one.grow(WHOLE).await;
        two.grow(WHOLE).await;
        assert_eq!((one.bytes(), two.bytes()), (AHEAD_BYTES, AHEAD_BYTES));
        extra.grow(WHOLE).await;
        assert!(extra.is_extra() && !two.is_extra());
        assert!(waits(next.grow(WHOLE)).await);
        assert!(waits(last.grow(WHOLE)).await);
        assert_eq!((incoming.bytes(), incoming.waiting()), (3 * AHEAD_BYTES, 2));
        // Nobody takes room to read ahead or to collect something meanwhile.
        assert!(incoming.collect(0, &pressure).is_none());
        let mut ahead = new();
        ahead.read_ahead();
        assert_eq!(ahead.bytes(), 0);

        // There is room again, first for the one that came first, although it was cancelled in between.
        one.give_back();
        assert!(waits(last.grow(WHOLE)).await);
        next.grow(WHOLE).await;
        assert!(!next.is_extra());
        extra.give_back();
        last.grow(WHOLE).await;
        assert!(last.is_extra());
        assert_eq!((incoming.bytes(), incoming.waiting()), (3 * AHEAD_BYTES, 0));
        drop((one, two, extra, next, last));
        assert_eq!(
            (incoming.bytes(), incoming.first_bytes.load(SeqCst)),
            (0, 0)
        );
    }

    /// One that waits sleeps until something is freed, also if there is room for another first step, but not for its
    /// bytes. Otherwise, this would never end.
    #[tokio::test(start_paused = true)]
    async fn whoever_waits_sleeps() {
        let pressure = Pressure::default();
        let incoming = Incoming::new(3 * 4 * AHEAD_BYTES);
        let _extra = incoming.extra.acquire().await.unwrap();
        let full = incoming.count(4 * AHEAD_BYTES);
        let mut room = Room::new(&incoming, &pressure);
        assert!(waits(room.grow(WHOLE)).await);
        drop(full);
        room.grow(WHOLE).await;
        assert!(!room.is_extra());
    }

    /// Whoever has its second step leaves room for another first one, and can go back to the first.
    #[tokio::test(start_paused = true)]
    async fn second_steps_have_the_other_half() {
        let pressure = Pressure::default();
        let incoming = Incoming::new(3 * 2 * WHOLE);
        let new = || Room::new(&incoming, &pressure);
        let mut first: Vec<_> = (0..4).map(|_| new()).collect();
        for room in &mut first {
            room.grow(WHOLE).await;
        }
        let first_bytes = || incoming.first_bytes.load(SeqCst);
        assert_eq!((incoming.bytes(), first_bytes()), (WHOLE, WHOLE));
        first[0].grow(WHOLE).await;
        assert_eq!((first[0].bytes(), first_bytes()), (WHOLE, 3 * AHEAD_BYTES));
        let mut other = new();
        other.grow(WHOLE).await;
        assert!(!other.is_extra());
        // Half is taken by others again, so it keeps all.
        assert!(!first[0].give_back_second());
        assert_eq!(first[0].bytes(), WHOLE);
        other.give_back();
        assert!(first[0].give_back_second());
        assert_eq!((incoming.bytes(), first_bytes()), (WHOLE, WHOLE));

        // The one with the turn to go on without room gets all of it at once, and others the turn once it steps aside.
        let mut extra = new();
        extra.grow(WHOLE).await;
        extra.grow(WHOLE).await;
        assert!(extra.is_extra());
        assert_eq!(extra.bytes(), WHOLE);
        assert!(waits(other.grow(WHOLE)).await);
        extra.step_aside();
        other.grow(WHOLE).await;
        assert!(other.is_extra() && !extra.is_extra());
        drop((first, other, extra));
        assert_eq!((incoming.bytes(), first_bytes()), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_request_is_only_overdue_once_others_wait() {
        let pressure = Pressure::default();
        let incoming = Incoming::new(3 * 2 * AHEAD_BYTES);
        let new = || Room::new(&incoming, &pressure);
        let (mut slow, mut extra, mut other) = (new(), new(), new());
        slow.grow(WHOLE).await;
        assert!(waits(slow.overdue(Duration::ZERO)).await);
        extra.grow(WHOLE).await;
        assert!(extra.is_extra());
        assert!(waits(other.grow(WHOLE)).await);
        // It still has the rest of its time.
        assert!(waits(slow.overdue(LONG)).await);
        assert_eq!(slow.overdue(LONG).await, Overdue);
        drop(extra);
        other.grow(WHOLE).await;
        assert!(other.is_extra());

        // However long it waits for room itself, the time begins again after that.
        assert!(timeout(10 * LONG, slow.grow(WHOLE)).await.is_err());
        other.give_back();
        slow.grow(WHOLE).await;
        assert!(waits(other.grow(WHOLE)).await);
        assert!(waits(slow.overdue(LONG)).await);
        assert_eq!(slow.overdue(LONG).await, Overdue);
    }

    /// Many clients stop in the middle of a long request. The server only takes as much of them as there is room for,
    /// and all of them get their answers once they go on.
    #[tokio::test]
    async fn unfinished_requests_of_all_clients_have_a_limit() {
        const CLIENTS: usize = 40;
        const PIPE: usize = 1024;
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 4 * WHOLE,
            max_request_bytes: WHOLE,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let sent = Arc::new(AtomicUsize::new(0));
        let (go_on, may_end) = watch::channel(false);
        let mut clients = JoinSet::new();
        for _ in 0..CLIENTS {
            let mut client = server.connect(PIPE);
            let (sent, mut may_end) = (Arc::clone(&sent), may_end.clone());
            clients.spawn(async move {
                for _ in 0..200 {
                    client.write_all(&[b'x'; 1024]).await.unwrap();
                    sent.fetch_add(1024, SeqCst);
                }
                may_end.wait_for(|&may_end| may_end).await.unwrap();
                client.write_all(b"\n").await.unwrap();
                line(&mut client).await
            });
        }
        // Until nothing changes anymore.
        let mut before = usize::MAX;
        while sent.load(SeqCst) != before {
            before = sent.load(SeqCst);
            sleep(Duration::from_millis(200)).await;
        }
        // One of them goes on without room. The others have their small buffers besides.
        let most = 5 * WHOLE + CLIENTS * (BASE_BYTES + PIPE);
        assert!((WHOLE..=most).contains(&before), "{before} of {most}");
        let incoming = Arc::clone(&server.services.incoming);
        assert!(incoming.bytes() <= 5 * WHOLE, "{}", incoming.bytes());
        assert!(incoming.waiting() >= CLIENTS / 2, "{}", incoming.waiting());

        go_on.send_replace(true);
        let answers = timeout(LONG, clients.join_all()).await.expect("no circle");
        assert!(answers.iter().all(|answer| answer.starts_with("ERR ")));
        until("the room is free", || server.services.incoming.bytes() == 0).await;
    }

    /// If all requests are large, and far more than there is room for, all get their turn. None is given up, although
    /// it takes much longer than a client may take for one.
    #[tokio::test]
    async fn many_large_requests_all_get_through() {
        const CLIENTS: usize = 300;
        const PATIENCE: Duration = Duration::from_secs(3);
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 4 * WHOLE,
            max_request_bytes: WHOLE,
            client_idle_timeout: PATIENCE,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let mut clients = JoinSet::new();
        let started = Instant::now();
        for _ in 0..CLIENTS {
            let mut client = server.connect(1024);
            clients.spawn(async move {
                let part = b"x".repeat(24 * 1024);
                for _ in 0..10 {
                    client.write_all(&part).await.unwrap();
                    sleep(Duration::from_millis(10)).await;
                }
                client.write_all(b"\n").await.unwrap();
                let mut answer = Vec::new();
                while !answer.ends_with(b"\n") {
                    assert_ne!(client.read_buf(&mut answer).await.unwrap(), 0);
                }
                String::from_utf8(answer).unwrap()
            });
        }
        let answers = timeout(LONG, clients.join_all())
            .await
            .expect("all answers");
        for answer in answers {
            assert!(
                answer.starts_with("ERR ") && !answer.contains("MEMORY_LIMIT"),
                "{answer}"
            );
        }
        assert!(started.elapsed() > PATIENCE, "{:?}", started.elapsed());
        let shown = server.services.incoming.describe(&server.monitor.pressure);
        assert!(shown.ends_with(" 0 closed"), "{shown}");
        until("the room is free", || server.services.incoming.bytes() == 0).await;
    }

    /// Takes one byte of the answers now and then, which is enough to never count as idle.
    async fn read_slowly(mut reader: ReadHalf<DuplexStream>) {
        while reader.read_u8().await.is_ok() {
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Sends a request that needs room, and expects its answer within a short time.
    async fn send_long(server: &mut TestServer) {
        let mut client = server.connect(1 << 20);
        client.write_all(&b"x".repeat(20_000)).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        let answer = timeout(Duration::from_secs(5), line(&mut client)).await;
        assert!(answer.expect("a turn").starts_with("ERR "));
    }

    /// Two clients have all the room, and one of them the turn to go on without. Then they hardly take their answers.
    #[tokio::test]
    async fn clients_that_take_answers_slowly_give_back_what_they_do_not_need() {
        const REQUEST: usize = 16 * 1024 * 1024;
        const RANGE: &str = "RANGE cpu 0 9999999999999\n";
        let limits = ServerLimits {
            max_waiting_bytes: 3 * REQUEST,
            max_request_bytes: REQUEST,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let mut client = server.connect(1 << 20);
        for part in 0..5 {
            let points = (0..1000).map(|point| format!(" cpu {part}000000{point:03} 0.123456789"));
            let batch = format!("BATCH{}\n", points.collect::<String>());
            client.write_all(batch.as_bytes()).await.unwrap();
            assert_eq!(line(&mut client).await, "OK\n");
        }
        client.write_all(RANGE.as_bytes()).await.unwrap();
        let ranges = MAX_UNSENT_BYTES / line(&mut client).await.len();

        let mut slow = JoinSet::new();
        let mut writers = Vec::new();
        for number in 1..=2 {
            let (reader, mut writer) = split(server.connect(1 << 16));
            slow.spawn(read_slowly(reader));
            let ranges = RANGE.repeat(ranges);
            writer.write_all(ranges.as_bytes()).await.unwrap();
            writer.write_all(&b"x".repeat(100_000)).await.unwrap();
            until("it has all it needs", || {
                server.services.incoming.bytes() >= number * REQUEST
            })
            .await;
            writers.push(writer);
        }
        for writer in &mut writers {
            writer.write_all(b"\n").await.unwrap();
            writer.write_all(&b"INFO\n".repeat(3_000)).await.unwrap();
        }
        // The last bytes of each don't count.
        until("they stop at their answers", || {
            server.services.unsent.bytes() >= 2 * (MAX_UNSENT_BYTES - (1 << 16))
        })
        .await;
        send_long(&mut server).await;
    }

    /// What such a client has sent already keeps its room, but not for longer than others can wait.
    #[tokio::test]
    async fn a_client_that_takes_answers_too_slowly_is_closed_once_others_need_its_memory() {
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 2 * AHEAD_BYTES,
            max_request_bytes: 2 * AHEAD_BYTES,
            client_idle_timeout: Duration::from_millis(300),
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let incoming = Arc::clone(&server.services.incoming);
        let _extra = incoming.extra.acquire().await.unwrap();
        // The answers of this one take all the memory for answers, so that the next has to wait for its client.
        let (reader, mut writer) = split(server.connect(1024));
        let first = tokio::spawn(read_slowly(reader));
        writer.write_all(&b"INFO\n".repeat(3_000)).await.unwrap();
        until("the memory for answers is full", || {
            server.services.unsent.bytes() >= limits.max_waiting_bytes
                || server.services.unsent.without_room() > 0
        })
        .await;
        let (reader, mut second_writer) = split(server.connect(1 << 20));
        let second = tokio::spawn(read_slowly(reader));
        // It has to stop in the middle of what it reads at once, about 340 KiB from the start. At the end of that, it
        // would have no room to keep.
        let requests = "PING\n".repeat(66_000) + &"INFO\n".repeat(60_000);
        second_writer.write_all(requests.as_bytes()).await.unwrap();
        // Nobody needs its room, so it can take as long as it likes.
        sleep(Duration::from_millis(900)).await;
        assert_eq!((incoming.bytes(), incoming.closed.get()), (AHEAD_BYTES, 0));

        send_long(&mut server).await;
        assert_eq!(incoming.closed.get(), 1);
        first.abort();
        second.abort();
    }

    #[tokio::test]
    async fn a_client_that_is_given_up_keeps_no_room_for_its_last_answer() {
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 2 * AHEAD_BYTES,
            max_request_bytes: 2 * AHEAD_BYTES,
            client_idle_timeout: Duration::from_millis(300),
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let incoming = Arc::clone(&server.services.incoming);
        let _extra = incoming.extra.acquire().await.unwrap();
        let (reader, mut writer) = split(server.connect(1024));
        let slow = tokio::spawn(read_slowly(reader));
        writer.write_all(&b"INFO\n".repeat(10)).await.unwrap();
        writer.write_all(&b"x".repeat(20_000)).await.unwrap();
        until("it has room", || incoming.bytes() == AHEAD_BYTES).await;
        send_long(&mut server).await;
        assert_eq!(incoming.closed.get(), 1);
        // It still has its last answers to take.
        assert!(!slow.is_finished());
        slow.abort();
    }

    /// Without others, a client can take as long as it likes for a request.
    #[tokio::test]
    async fn a_client_that_is_too_slow_is_closed_once_others_need_its_memory() {
        const REQUEST: usize = 128 * 1024;
        let limits = ServerLimits {
            max_waiting_bytes: 3 * REQUEST,
            max_request_bytes: REQUEST,
            client_idle_timeout: Duration::from_millis(300),
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        let mut slow = server.connect(REQUEST);
        slow.write_all(&b"x".repeat(20_000)).await.unwrap();
        for _ in 0..10 {
            sleep(Duration::from_millis(100)).await;
            slow.write_all(b"x").await.unwrap();
        }
        // It has an answer like any other after all this time.
        slow.write_all(b"\n").await.unwrap();
        assert!(line(&mut slow).await.starts_with("ERR "));

        let mut stuck = Vec::new();
        for _ in 0..2 {
            let mut client = server.connect(REQUEST);
            client.write_all(&b"x".repeat(20_000)).await.unwrap();
            stuck.push(client);
            let bytes = stuck.len() * AHEAD_BYTES;
            until("it has room", || server.services.incoming.bytes() == bytes).await;
        }
        sleep(Duration::from_millis(600)).await;
        slow.write_all(&b"x".repeat(20_000)).await.unwrap();
        slow.write_all(b"\n").await.unwrap();
        assert!(line(&mut slow).await.starts_with("ERR "));
        for mut client in stuck {
            let answer = line(&mut client).await;
            assert!(
                answer.starts_with("ERR MEMORY_LIMIT the request didn't"),
                "{answer}"
            );
            assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
        }
        let shown = server.services.incoming.describe(&server.monitor.pressure);
        assert!(shown.ends_with(" 2 closed"), "{shown}");
    }

    /// Sends a request many times over one connection as fast as it can, and returns how often this took room.
    async fn send_many(server: &mut TestServer, request: &str, answer: &str, count: usize) -> u64 {
        let before = server.services.incoming.times_taken();
        let (mut reader, mut writer) = split(server.connect(1 << 20));
        let requests = request.repeat(count);
        let sending = tokio::spawn(async move {
            writer.write_all(requests.as_bytes()).await.unwrap();
            writer
        });
        let mut answers = vec![0; answer.len() * count];
        let answered = timeout(LONG, reader.read_exact(&mut answers));
        answered.await.expect("all answers").unwrap();
        assert_eq!(answers, answer.repeat(count).as_bytes());
        drop(sending.await.unwrap());
        server.services.incoming.times_taken() - before
    }

    /// A pipeline keeps its room as long as it is busy, and does without if a whole request needs it.
    #[tokio::test]
    async fn a_busy_pipeline_seldom_takes_room_and_leaves_it_to_others() {
        let limits = ServerLimits {
            max_waiting_bytes: 3 * 256 * 1024,
            max_request_bytes: 256 * 1024,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        for (request, answer, count) in [
            ("PING\n", "PONG\n", 1_000_000),
            ("WRITE cpu 1 1\n", "OK\n", 200_000),
        ] {
            let taken = send_many(&mut server, request, answer, count).await;
            let reads = request.len() * count / AHEAD_BYTES;
            assert!(
                (1..=reads as u64 / 3).contains(&taken),
                "{taken} times in {reads} reads of {request}"
            );
        }
        until("the room is free", || server.services.incoming.bytes() == 0).await;

        // Two of these have room, one goes on without, and one waits.
        let mut large = Vec::new();
        for number in 1..=4 {
            let mut client = server.connect(1 << 20);
            client.write_all(&b"x".repeat(20_000)).await.unwrap();
            large.push(client);
            let bytes = number.min(3) * AHEAD_BYTES;
            until("they have room", || {
                server.services.incoming.bytes() == bytes
                    && server.services.incoming.waiting() == number.saturating_sub(3)
            })
            .await;
        }
        let taken = send_many(&mut server, "PING\n", "PONG\n", 100_000).await;
        assert_eq!(taken, 0);
        for client in &mut large {
            client.write_all(b"\n").await.unwrap();
            assert!(line(client).await.starts_with("ERR "));
        }
    }

    /// Room that a connection has to read ahead goes back for the next whole request.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn reading_ahead_never_holds_up_a_whole_request() {
        const REQUEST: usize = 128 * 1024;
        let limits = ServerLimits {
            max_waiting_bytes: 3 * REQUEST,
            max_request_bytes: REQUEST,
            ..ServerLimits::default()
        };
        let mut server = TestServer::start(limits);
        // This has the turn to go on without room.
        let extra = Arc::clone(&server.services.incoming);
        let _extra = extra.extra.acquire().await.unwrap();
        let mut busy = JoinSet::new();
        for _ in 0..4 {
            let (mut reader, mut writer) = split(server.connect(1 << 20));
            busy.spawn(async move {
                let pings = b"PING\n".repeat(10_000);
                while writer.write_all(&pings).await.is_ok() {}
            });
            busy.spawn(async move {
                let mut answers = vec![0; 1 << 16];
                while reader.read(&mut answers).await.is_ok_and(|read| read > 0) {}
            });
        }
        until("they read ahead", || {
            server.services.incoming.bytes() >= AHEAD_BYTES
        })
        .await;
        for _ in 0..20 {
            let mut client = server.connect(1 << 20);
            client.write_all(&b"x".repeat(100_000)).await.unwrap();
            client.write_all(b"\n").await.unwrap();
            assert!(line(&mut client).await.starts_with("ERR "));
        }
        busy.shutdown().await;
    }

    #[test]
    fn what_is_in_use_already_counts_without_room() {
        let pressure = Pressure::default();
        let incoming = Incoming::new(3 * 1000);
        let counted = incoming.count(5000);
        assert!(incoming.collect(1, &pressure).is_none());
        drop(counted);
        let collected = incoming.collect(1000, &pressure).unwrap();
        assert_eq!(incoming.bytes(), 1000);
        drop(collected);
        // Less while memory is short.
        pressure.set_level(1);
        assert!(incoming.collect(501, &pressure).is_none());
        assert!(incoming.collect(500, &pressure).is_some());
        assert_eq!(incoming.bytes(), 0);
    }
}
