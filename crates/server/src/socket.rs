//! A client's connection, split into a half that reads and a half that writes.
//!
//! The reading half asks the event loop only about arriving data. The writing half writes straight
//! to the socket, and asks the event loop when there is room to write only while a client takes an
//! answer more slowly than it is written. An answer that fits in the socket's buffer, which is
//! almost all of them, then causes no event. When the event loop watched for room all the time, each
//! answer that the client received woke it once more.

// A `TcpStream` keeps its descriptor for as long as it is owned, which is what registering it needs.
#![allow(deprecated)]

use std::{
    io::{self, Read, Write},
    net::{Shutdown, TcpStream as StdStream},
    pin::Pin,
    task::{Context, Poll, ready},
};

use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf, unix::AsyncFd},
    net::TcpStream,
};

/// Splits a connection into its reading and writing halves.
pub fn split(stream: TcpStream) -> io::Result<(Reader, Writer)> {
    let stream = stream.into_std()?;
    let writer = stream.try_clone()?;
    let reader = AsyncFd::with_interest(stream, Interest::READABLE)?;
    Ok((
        Reader { stream: reader },
        Writer {
            stream: Some(writer),
            waiting: None,
        },
    ))
}

pub struct Reader {
    stream: AsyncFd<StdStream>,
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let mut ready = ready!(self.stream.poll_read_ready(context))?;
            let unfilled = buffer.initialize_unfilled();
            let wanted = unfilled.len();
            match ready.try_io(|stream| stream.get_ref().read(unfilled)) {
                Ok(Ok(read)) => {
                    // What arrives later is announced again, so a read that took less than it could
                    // needn't be followed by one that finds nothing.
                    if read > 0 && read < wanted {
                        ready.clear_ready();
                    }
                    buffer.advance(read);
                    return Poll::Ready(Ok(()));
                }
                Ok(Err(error)) => return Poll::Ready(Err(error)),
                Err(_would_block) => {}
            }
        }
    }
}

pub struct Writer {
    /// The socket, while every answer so far went out at once.
    stream: Option<StdStream>,
    /// The socket, while the event loop says when there is room for more.
    waiting: Option<AsyncFd<StdStream>>,
}

impl Writer {
    fn stream(&self) -> &StdStream {
        match (&self.stream, &self.waiting) {
            (Some(stream), _) => stream,
            (None, Some(waiting)) => waiting.get_ref(),
            (None, None) => unreachable!("a writer always has its socket"),
        }
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        loop {
            if let Some(waiting) = &this.waiting {
                let mut ready = ready!(waiting.poll_write_ready(context))?;
                match ready.try_io(|stream| stream.get_ref().write(bytes)) {
                    Ok(Ok(written)) if written == bytes.len() => {
                        // Everything went out, so the next answer is written straight away again.
                        let waiting = this.waiting.take().expect("checked above");
                        this.stream = Some(waiting.into_inner());
                        return Poll::Ready(Ok(written));
                    }
                    Ok(result) => return Poll::Ready(result),
                    Err(_would_block) => continue,
                }
            }
            let stream = this
                .stream
                .as_ref()
                .expect("a writer always has its socket");
            match (&*stream).write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let stream = this.stream.take().expect("checked above");
                    match AsyncFd::try_with_interest(stream, Interest::WRITABLE) {
                        Ok(waiting) => this.waiting = Some(waiting),
                        Err(failed) => {
                            let (stream, error) = failed.into_parts();
                            this.stream = Some(stream);
                            return Poll::Ready(Err(error));
                        }
                    }
                }
                result => return Poll::Ready(result),
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.stream().shutdown(Shutdown::Write))
    }
}
