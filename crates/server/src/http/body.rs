//! The bodies of requests and answers, and the memory they take.

use std::{
    convert::Infallible,
    future::poll_fn,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use nova_metrics::{Entered, Gauge};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout, timeout_at},
};

use super::{Failure, stream::Progress};
use crate::{commands::Refusal, connection::Held};

/// How much memory the bodies of all requests can take together in tests, and how much their points.
#[cfg(test)]
pub const MAX_BODIES_BYTES: usize = 8 * 1024 * 1024;
/// One permit stands for this many bytes.
const PERMIT_BYTES: usize = 1024;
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

/// Memory that several requests share.
#[derive(Clone, Debug)]
pub struct Pool {
    permits: Arc<Semaphore>,
    max_permits: u32,
}

impl Pool {
    fn new(bytes: usize) -> Self {
        let max_permits = u32::try_from(bytes / PERMIT_BYTES).unwrap_or(u32::MAX);
        Self {
            permits: Arc::new(Semaphore::new(max_permits as usize)),
            max_permits,
        }
    }

    /// Reserves memory, for which this waits if there isn't enough. Those who came first get it first. A request that
    /// needs more than there is has to wait until it is alone.
    pub async fn reserve(
        &self,
        bytes: usize,
        wait: Duration,
    ) -> Result<OwnedSemaphorePermit, Failure> {
        let permits = u32::try_from(bytes.div_ceil(PERMIT_BYTES))
            .map_or(self.max_permits, |permits| permits.min(self.max_permits));
        let permit = Arc::clone(&self.permits).acquire_many_owned(permits);
        if let Ok(Ok(permit)) = timeout(wait, permit).await {
            return Ok(permit);
        }
        let message = "there is no room for the request, because of those from other clients; try again later";
        let refusal = Refusal::new("MEMORY_LIMIT", message);
        Err(Failure::unavailable(refusal))
    }
}

/// Takes a part of some memory away, so that only enough for `bytes` is left.
pub fn split_off(permit: &mut OwnedSemaphorePermit, bytes: usize) -> Option<OwnedSemaphorePermit> {
    let kept = bytes.div_ceil(PERMIT_BYTES);
    permit.split(permit.num_permits().saturating_sub(kept))
}

/// Keeps memory reserved.
struct Reserved<'a> {
    _permit: OwnedSemaphorePermit,
    _counted: Entered<'a>,
}

/// The body of a request, which has arrived completely.
pub struct Received<'a> {
    pub bytes: Vec<u8>,
    _reserved: Reserved<'a>,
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
    pub async fn read<'a>(
        &mut self,
        max_bytes: usize,
        memory: &Pool,
        wait: Duration,
        reserved: &'a Gauge,
    ) -> Result<Received<'a>, Failure> {
        let announced = self.announced;
        if announced.is_some_and(|bytes| bytes > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let size = announced.unwrap_or(max_bytes);
        let reserved = Reserved {
            _permit: memory.reserve(size, wait).await?,
            _counted: reserved.enter_many(size as u64),
        };
        let bytes = Vec::with_capacity(announced.unwrap_or(0));
        let too_large = || too_large(max_bytes);
        Ok(Received {
            bytes: self
                .collect(bytes, usize::MAX, max_bytes, too_large)
                .await?,
            _reserved: reserved,
        })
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
