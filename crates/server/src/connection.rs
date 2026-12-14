//! One client's connection.
//!
//! A client can send requests without waiting for the answers to earlier ones. Writes that arrive
//! together are stored together, and every other command waits until the writes before it are visible.
//! Answers are always in the order of the requests.

use std::{
    collections::VecDeque,
    io::{self, ErrorKind},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use nova_metrics::Entered;
use nova_protocol::{
    Command, parse,
    resp::{self, MalformedRequest, Reply, Version},
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::watch,
    time::timeout,
};

use crate::{
    ServerLimits, Services,
    commands::{self, Prepared, Refusal},
    monitor::RequestKind,
    redis::{self, Connection},
    slots::Slot,
    writer::{Commit, CommitError},
};

/// Most writes of one connection that are stored at the same time.
const MAX_PENDING_WRITES: usize = 1024;
/// How much is read at once at first. This doubles while a client sends more.
const MIN_READ_BYTES: usize = 8 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024;
/// Answers are sent once there are this many bytes, or no more requests.
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Refuses a connection because there are too many.
pub async fn reject(stream: &mut TcpStream) -> anyhow::Result<()> {
    stream
        .write_all(b"ERR TOO_MANY_CONNECTIONS maximum connection limit reached\n")
        .await?;
    stream.shutdown().await?;
    Ok(())
}

/// Answers requests until the client leaves, the server shuts down, or another client needs the place.
pub async fn serve(
    stream: TcpStream,
    services: &Services,
    mut shutdown: watch::Receiver<bool>,
    limits: ServerLimits,
    slot: &Slot,
) -> anyhow::Result<()> {
    let metrics = &services.monitor.metrics;
    let _connected = metrics.connections.enter();
    metrics.connections_accepted.increment();
    let (reader, writer) = stream.into_split();
    let mut session = Session {
        services,
        slot,
        limits,
        writer,
        input: Input::new(reader),
        protocol: None,
        pending: VecDeque::new(),
        output: String::new(),
    };
    loop {
        let end = session.answer_all().await?;
        session.finish_writes().await;
        session.send().await?;
        if end || *shutdown.borrow() {
            break;
        }
        slot.wait();
        tokio::select! {
            read = session.input.fill() => {
                // A request that was cut off isn't carried out, since a part of it may be missing.
                if read? == 0 {
                    return Ok(());
                }
            }
            () = slot.evicted() => {
                session.say_goodbye();
                session.send().await?;
                break;
            }
            changed = shutdown.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
    session.writer.shutdown().await?;
    Ok(())
}

/// What a client speaks, which its first byte decides.
#[derive(Clone, Copy)]
enum Protocol {
    /// Nova's own, with one command on each line.
    Text,
    Resp(Version),
}

struct Session<'a> {
    services: &'a Services,
    slot: &'a Slot,
    limits: ServerLimits,
    input: Input,
    writer: OwnedWriteHalf,
    /// Not set until something arrives.
    protocol: Option<Protocol>,
    pending: VecDeque<PendingWrite<'a>>,
    /// Answers that were not sent yet.
    output: String,
}

/// A write whose answer comes next, after those before it.
struct PendingWrite<'a> {
    commit: Result<Commit, CommitError>,
    kind: RequestKind,
    started: Instant,
    _running: Entered<'a>,
}

/// A complete request.
struct Request {
    command: Result<redis::Request, Refusal>,
    /// How many bytes of the input it takes.
    length: usize,
}

impl Session<'_> {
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
            self.input.consume(request.length);
            match request.command {
                Ok(redis::Request::Connection(command)) => {
                    if self.manage(command).await {
                        return Ok(true);
                    }
                }
                Ok(redis::Request::Nova(command)) => self.execute(command).await,
                Err(refusal) => self.refuse(RequestKind::Invalid, refusal).await,
            }
            if self.pending.len() >= MAX_PENDING_WRITES {
                self.finish_writes().await;
            }
            if self.output.len() >= MAX_OUTPUT_BYTES {
                self.send().await?;
            }
        }
    }

    /// Reads the next request, or returns `None` if its end hasn't arrived. Fails if nothing after it can
    /// be understood.
    fn next_request(&mut self) -> Result<Option<Request>, Refusal> {
        let max_bytes = self.limits.max_request_bytes;
        loop {
            let input = self.input.rest();
            let Some(&first) = input.first() else {
                return Ok(None);
            };
            let protocol = *self.protocol.get_or_insert(if first == b'*' {
                Protocol::Resp(Version::default())
            } else {
                Protocol::Text
            });
            match protocol {
                Protocol::Text => {
                    let Some(line) = self.input.line(max_bytes)? else {
                        return Ok(None);
                    };
                    let length = line.len();
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    let line = std::str::from_utf8(line)
                        .map_err(|_| Refusal::new("INVALID_TEXT", "the line is not valid UTF-8"))?;
                    let command = parse(line).map(redis::Request::Nova);
                    return Ok(Some(Request {
                        command: command.map_err(Refusal::from),
                        length,
                    }));
                }
                Protocol::Resp(_) => {
                    let request =
                        resp::read_request(input, max_bytes).map_err(|error| match error {
                            MalformedRequest::Syntax => Refusal::new("ERR", error),
                            MalformedRequest::TooLarge => too_large(max_bytes),
                        })?;
                    let Some(request) = request else {
                        return Ok(None);
                    };
                    let length = request.length;
                    if request.arguments.is_empty() {
                        self.input.consume(length);
                        continue;
                    }
                    let command = redis::parse_request(&request.arguments);
                    return Ok(Some(Request { command, length }));
                }
            }
        }
    }

    /// Carries out a command, or starts to if it is a write.
    async fn execute(&mut self, command: Command) {
        let started = Instant::now();
        let kind = RequestKind::from(&command);
        let metrics = self.services.monitor.metrics.request(kind);
        let running = metrics.running.enter();
        let result = match commands::prepare(command) {
            Ok(Prepared::Write(write)) => {
                self.pending.push_back(PendingWrite {
                    commit: self.services.queue.submit(write).await,
                    kind,
                    started,
                    _running: running,
                });
                return;
            }
            Ok(Prepared::Read(command)) => {
                self.finish_writes().await;
                commands::execute(command, self.services).await
            }
            Err(refusal) => {
                self.finish_writes().await;
                Err(refusal)
            }
        };
        metrics.duration.record(started.elapsed());
        self.count(kind, &result);
        self.answer(result);
    }

    /// Answers a question about the connection. Returns whether it has to end.
    async fn manage(&mut self, command: Connection) -> bool {
        let Some(Protocol::Resp(version)) = &mut self.protocol else {
            return true;
        };
        let started = Instant::now();
        let is_end = command == Connection::Quit;
        let reply = command.answer(version);
        self.finish_writes().await;
        let kind = RequestKind::Connection;
        let metrics = self.services.monitor.metrics.request(kind);
        metrics.duration.record(started.elapsed());
        self.answer(Ok(reply));
        is_end
    }

    /// Answers a request that can't be carried out.
    async fn refuse(&mut self, kind: RequestKind, refusal: Refusal) {
        self.finish_writes().await;
        let metrics = self.services.monitor.metrics.request(kind);
        metrics.duration.record(Duration::ZERO);
        let result = Err(refusal);
        self.count(kind, &result);
        self.answer(result);
    }

    /// Waits until all writes are stored, and answers them.
    async fn finish_writes(&mut self) {
        while let Some(write) = self.pending.pop_front() {
            let result = match write.commit {
                Ok(commit) => commit.wait().await,
                Err(error) => Err(error),
            };
            let result = result.map(|()| Reply::ok()).map_err(Refusal::from);
            let metrics = self.services.monitor.metrics.request(write.kind);
            metrics.duration.record(write.started.elapsed());
            self.count(write.kind, &result);
            self.answer(result);
        }
    }

    fn count(&self, kind: RequestKind, result: &Result<Reply, Refusal>) {
        if let Err(refusal) = result {
            let metrics = &self.services.monitor.metrics;
            metrics.count_error(kind, refusal.code);
        }
    }

    /// Adds an answer to those that will be sent.
    fn answer(&mut self, result: Result<Reply, Refusal>) {
        match self.protocol {
            Some(Protocol::Resp(version)) => {
                let reply = result.unwrap_or_else(|refusal| {
                    Reply::Error(format!("{} {}", refusal.code, refusal.message))
                });
                reply.write(version, &mut self.output);
            }
            Some(Protocol::Text) | None => {
                match result {
                    Ok(Reply::Simple(text) | Reply::Bulk(text)) => self.output.push_str(&text),
                    // Only clients of Redis can ask for anything else.
                    Ok(_) => {}
                    Err(refusal) => self.output.push_str(&refusal.to_string()),
                }
                self.output.push('\n');
            }
        }
    }

    /// Says why the connection ends. Clients of Redis don't expect an answer without a question.
    fn say_goodbye(&mut self) {
        let metrics = &self.services.monitor.metrics;
        metrics.count_connection_error("IDLE_TIMEOUT");
        if !matches!(self.protocol, Some(Protocol::Resp(_))) {
            self.answer(Err(Refusal::new(
                "IDLE_TIMEOUT",
                format!(
                    "connection idle for more than {} ms",
                    self.limits.client_idle_timeout.as_millis()
                ),
            )));
        }
    }

    /// Sends the answers.
    async fn send(&mut self) -> anyhow::Result<()> {
        let output = self.output.as_bytes();
        write_response(&mut self.writer, output, self.limits.client_idle_timeout).await?;
        self.output.clear();
        // After a large answer, the memory isn't needed while waiting for the next request.
        self.output.shrink_to(MAX_READ_BYTES);
        Ok(())
    }
}

fn too_large(max_bytes: usize) -> Refusal {
    Refusal::new(
        "REQUEST_TOO_LARGE",
        format!("request exceeds maximum of {max_bytes} bytes"),
    )
}

/// What has arrived but was not used yet.
struct Input {
    reader: OwnedReadHalf,
    bytes: Vec<u8>,
    /// Where the part starts that was not used yet.
    start: usize,
    /// How many bytes of that part were searched for the end of a line, without success.
    searched: usize,
    read_bytes: usize,
}

impl Input {
    const fn new(reader: OwnedReadHalf) -> Self {
        Self {
            reader,
            bytes: Vec::new(),
            start: 0,
            searched: 0,
            read_bytes: MIN_READ_BYTES,
        }
    }

    fn rest(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    fn consume(&mut self, length: usize) {
        self.start += length;
        self.searched = 0;
    }

    /// Returns the next line with its end, or `None` if that hasn't arrived. Fails if the line is longer
    /// than allowed.
    fn line(&mut self, max_bytes: usize) -> Result<Option<&[u8]>, Refusal> {
        let rest = &self.bytes[self.start..];
        let end = rest[self.searched..].iter().position(|&byte| byte == b'\n');
        let length = end.map_or(rest.len(), |end| self.searched + end + 1);
        if length > max_bytes {
            return Err(too_large(max_bytes));
        }
        if end.is_none() {
            self.searched = length;
            return Ok(None);
        }
        Ok(Some(&rest[..length]))
    }

    /// Waits until more arrives, and returns how much. Nothing is lost if this is cancelled.
    async fn fill(&mut self) -> io::Result<usize> {
        self.bytes.drain(..self.start);
        self.start = 0;
        if self.bytes.is_empty() {
            self.bytes.shrink_to(self.read_bytes);
        }
        self.bytes.reserve(self.read_bytes);
        let mut limited = (&mut self.reader).take(self.read_bytes as u64);
        let read = limited.read_buf(&mut self.bytes).await?;
        self.read_bytes = if read == self.read_bytes {
            (self.read_bytes * 2).min(MAX_READ_BYTES)
        } else {
            MIN_READ_BYTES
        };
        Ok(read)
    }
}

/// Writes a whole response, failing if the client accepts no bytes for `stall_timeout`.
///
/// The timeout restarts whenever the client makes progress, so a slow reader of a large response
/// is not cut off.
async fn write_response(
    writer: &mut (impl AsyncWrite + Unpin),
    mut response: &[u8],
    stall_timeout: Duration,
) -> anyhow::Result<()> {
    while !response.is_empty() {
        let written = timeout(stall_timeout, writer.write(response))
            .await
            .map_err(|_| {
                anyhow!(
                    "client accepted no response data for {} ms",
                    stall_timeout.as_millis()
                )
            })??;
        if written == 0 {
            return Err(io::Error::from(ErrorKind::WriteZero).into());
        }
        response = &response[written..];
    }
    Ok(())
}
