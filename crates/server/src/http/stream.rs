//! The bytes of a connection, and how long a client can take to send or to accept them.

use std::{
    future::Future,
    io::{self, ErrorKind, IoSlice},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
    time::Duration,
};

use hyper::rt::{Read, ReadBufCursor, Write};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Instant, Sleep, sleep_until},
};

use crate::slots::Slot;

/// How long a client has to send the head of a request, counted from its first byte.
const HEAD_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const READ_BYTES: usize = 16 * 1024;

/// Sent if the head doesn't arrive in time. `hyper` can't answer before it has all of it.
const TOO_SLOW: &[u8] = b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Type: application/json\r\n\
    Content-Length: 77\r\n\r\n{\"error\":{\"code\":\"TIMEOUT\",\"message\":\"the request took too long to arrive\"}}\n";

/// What a connection does at the moment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    /// It waits for a request, so another client can have its place.
    Waiting,
    /// A part of the head of a request has arrived. All of it has to until then.
    Head(Instant),
    /// A request is being carried out.
    Working,
    /// The answer is being sent.
    Answering,
    /// The connection has the whole answer, but may not have sent it.
    Answered,
}

/// Shared by the stream, the requests, and their answers.
#[derive(Debug)]
pub struct Progress(Mutex<Phase>);

impl Progress {
    pub fn new(slot: &Slot) -> Arc<Self> {
        slot.wait();
        Arc::new(Self(Mutex::new(Phase::Waiting)))
    }

    /// Says that the head of a request has arrived. Returns false if the connection was evicted before that, so that
    /// the request must not be carried out.
    pub fn begin(&self, slot: &Slot) -> bool {
        let mut phase = self.lock();
        // A request can arrive together with the last one, and is then never waited for.
        let is_open = *phase != Phase::Waiting || slot.begin();
        *phase = Phase::Working;
        is_open
    }

    pub fn answer(&self) {
        *self.lock() = Phase::Answering;
    }

    /// Says that the last part of an answer was taken.
    pub fn end_answer(&self) {
        let mut phase = self.lock();
        if *phase == Phase::Answering {
            *phase = Phase::Answered;
        }
    }

    fn lock(&self) -> MutexGuard<'_, Phase> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Passes on the bytes of a connection.
pub struct Stream<'a, R, W> {
    reader: R,
    writer: W,
    slot: &'a Slot,
    progress: Arc<Progress>,
    /// How long the client can accept nothing of an answer.
    stall_timeout: Duration,
    /// Set while it doesn't.
    stalled: Option<Pin<Box<Sleep>>>,
    /// Set while a part of a head has arrived.
    head: Option<Pin<Box<Sleep>>>,
}

impl<'a, R, W: AsyncWrite + Unpin> Stream<'a, R, W> {
    pub const fn new(
        reader: R,
        writer: W,
        slot: &'a Slot,
        progress: Arc<Progress>,
        stall_timeout: Duration,
    ) -> Self {
        Self {
            reader,
            writer,
            slot,
            progress,
            stall_timeout,
            stalled: None,
            head: None,
        }
    }

    /// Fails if the client accepts nothing for too long.
    fn watch<T>(
        &mut self,
        result: Poll<io::Result<T>>,
        context: &mut Context<'_>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.stalled = None;
            return result;
        }
        let until = Instant::now() + self.stall_timeout;
        let stalled = self
            .stalled
            .get_or_insert_with(|| Box::pin(sleep_until(until)));
        stalled.as_mut().poll(context).map(|()| {
            let text = "the client accepted nothing of an answer for too long";
            Err(io::Error::new(ErrorKind::TimedOut, text))
        })
    }

    /// Ends the connection if the head of a request takes too long.
    fn watch_head(&mut self, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Phase::Head(until) = *self.progress.lock() else {
            self.head = None;
            return Poll::Pending;
        };
        let head = self
            .head
            .get_or_insert_with(|| Box::pin(sleep_until(until)));
        if head.as_mut().poll(context).is_pending() {
            return Poll::Pending;
        }
        // Nothing else is being sent now. If there is no room for this, the client doesn't read anyway.
        let mut writer = Pin::new(&mut self.writer);
        if writer.as_mut().poll_write(context, TOO_SLOW).is_ready() {
            let _ = writer.poll_flush(context);
        }
        let text = "the head of a request took too long";
        Poll::Ready(Err(io::Error::new(ErrorKind::TimedOut, text)))
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Read for Stream<'_, R, W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        mut buffer: ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        // `hyper` only lets unsafe code read into its buffer.
        let mut bytes = [0; READ_BYTES];
        let length = buffer.remaining().min(READ_BYTES);
        let mut bytes = ReadBuf::new(&mut bytes[..length]);
        match Pin::new(&mut self.reader).poll_read(context, &mut bytes) {
            Poll::Ready(result) => result?,
            Poll::Pending => return self.watch_head(context),
        }
        if !bytes.filled().is_empty() {
            let mut phase = self.progress.lock();
            if *phase == Phase::Waiting {
                if !self.slot.begin() {
                    return Poll::Ready(Err(ErrorKind::ConnectionAborted.into()));
                }
                *phase = Phase::Head(Instant::now() + HEAD_TIMEOUT);
            }
        }
        buffer.put_slice(bytes.filled());
        Poll::Ready(Ok(()))
    }
}

impl<R: Unpin, W: AsyncWrite + Unpin> Write for Stream<'_, R, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.writer).poll_write(context, bytes);
        self.watch(written, context)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.writer).poll_write_vectored(context, parts);
        self.watch(written, context)
    }

    fn is_write_vectored(&self) -> bool {
        self.writer.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.writer).poll_flush(context);
        // `hyper` first passes on all that it still has.
        if matches!(flushed, Poll::Ready(Ok(()))) {
            let mut phase = self.progress.lock();
            if *phase == Phase::Answered {
                *phase = Phase::Waiting;
                self.slot.wait();
            }
        }
        self.watch(flushed, context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let closed = Pin::new(&mut self.writer).poll_shutdown(context);
        self.watch(closed, context)
    }
}
