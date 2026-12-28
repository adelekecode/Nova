//! Ends connections of those who take almost nothing of what they asked for. Otherwise the rest would wait in the
//! memory for as long as they like.

use std::{
    io,
    net::SocketAddr,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::serve::Listener;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::{Instant, Sleep, sleep_until},
};

/// Whoever is behind has to take at least so much in this time. Phones with a bad connection do.
const LEAST: usize = 64 * 1024;
const PATIENCE: Duration = Duration::from_secs(30);

pub struct Impatient(pub TcpListener);

impl Listener for Impatient {
    type Io = Watched<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, address) = Listener::accept(&mut self.0).await;
        (Watched::new(stream, PATIENCE), address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

pub struct Watched<S> {
    stream: S,
    patience: Duration,
    /// Since the other side is behind: when it has to have taken enough, and how much it took.
    behind: Option<(Pin<Box<Sleep>>, usize)>,
}

impl<S> Watched<S> {
    fn new(stream: S, patience: Duration) -> Self {
        Self {
            stream,
            patience,
            behind: None,
        }
    }

    /// Looks at what became of writing `length` bytes.
    fn check(
        &mut self,
        context: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
        length: usize,
    ) -> Poll<io::Result<usize>> {
        match written {
            Poll::Ready(Ok(bytes)) => {
                if let Some((_, taken)) = &mut self.behind {
                    *taken += bytes;
                    if bytes == length || *taken >= LEAST {
                        self.behind = None;
                    }
                }
                Poll::Ready(Ok(bytes))
            }
            Poll::Pending => {
                let end = Instant::now() + self.patience;
                let (end, _) = self
                    .behind
                    .get_or_insert_with(|| (Box::pin(sleep_until(end)), 0));
                ready!(end.as_mut().poll(context));
                Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
            }
            failed => failed,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(context, bytes);
        self.check(context, written, bytes.len())
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        parts: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(context, parts);
        let length = parts.iter().map(|part| part.len()).sum();
        self.check(context, written, length)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt, duplex},
        time::sleep,
    };

    use super::*;

    const SHORT: Duration = Duration::from_millis(300);

    #[tokio::test]
    async fn who_takes_nothing_is_cut_off() {
        let (mut reader, console) = duplex(1024);
        let mut console = Watched::new(console, SHORT);
        let started = Instant::now();
        let error = console.write_all(&[0; 10_000]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= SHORT);
        // A few bytes now and then aren't enough either.
        let mut console = Watched::new(console.stream, SHORT);
        let trickle = tokio::spawn(async move {
            while reader.read_u8().await.is_ok() {
                sleep(SHORT / 20).await;
            }
        });
        let error = console.write_all(&[0; 10_000]).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(console);
        trickle.await.unwrap();
    }

    #[tokio::test]
    async fn who_is_only_slow_gets_everything() {
        let (mut reader, console) = duplex(64 * 1024);
        let mut console = Watched::new(console, SHORT);
        let read = tokio::spawn(async move {
            let (mut part, mut all) = (vec![0; 64 * 1024], 0);
            loop {
                sleep(SHORT / 10).await;
                match reader.read(&mut part).await.unwrap() {
                    0 => return all,
                    bytes => all += bytes,
                }
            }
        });
        // This takes longer than the time for one part of it.
        console.write_all(&vec![0; 1024 * 1024]).await.unwrap();
        // A pause with nothing to send isn't the fault of the reader.
        sleep(SHORT * 2).await;
        console.write_all(&vec![0; 256 * 1024]).await.unwrap();
        drop(console);
        assert_eq!(read.await.unwrap(), 1280 * 1024);
    }
}
