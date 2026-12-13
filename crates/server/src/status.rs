//! A small HTTP server for monitoring systems. It only answers `GET` and `HEAD` requests without a body, one
//! for each connection.

use std::{io, sync::Arc, time::Duration};

use nova_metrics::Exposition;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    time::timeout,
};
use tracing::debug;

use crate::{accept, monitor::Monitor};

/// Others wait until one of these is done.
const MAX_REQUESTS: usize = 64;
/// How long a client has to send its request and to read the response.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEAD_BYTES: usize = 8 * 1024;
const TEXT: &str = "text/plain; charset=utf-8";

/// Answers HTTP requests about a server until the returned future is dropped.
///
/// | Path | Answer |
/// | --- | --- |
/// | `/health` | 200, or 503 if only a restart can make the server work again |
/// | `/ready` | 200 while the server accepts commands, or 503 |
/// | `/metrics` | Every metric in the `OpenMetrics` format |
/// | `/status` | A summary and current problems, for people |
///
/// Start this before opening the database, because replaying logs can take a while. There is no
/// authentication, so only trusted systems should be able to reach the address.
pub async fn serve_status(listener: TcpListener, monitor: Arc<Monitor>) {
    let permits = Arc::new(Semaphore::new(MAX_REQUESTS));
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await;
        let (stream, peer) = accept(&listener).await;
        let monitor = Arc::clone(&monitor);
        tokio::spawn(async move {
            let _permit = permit;
            match timeout(TIMEOUT, answer(stream, &monitor)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => debug!(%peer, %error, "status request failed"),
                Err(_) => debug!(%peer, "status request took too long"),
            }
        });
    }
}

async fn answer(mut stream: TcpStream, monitor: &Monitor) -> io::Result<()> {
    let Some(head) = read_head(&mut stream).await? else {
        return Ok(());
    };
    stream.write_all(&respond(&head, monitor)).await?;
    stream.shutdown().await
}

/// Reads a request up to its first empty line. Returns `None` if the client leaves before that.
async fn read_head(stream: &mut TcpStream) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    while !head.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
        if head.len() >= MAX_HEAD_BYTES {
            // This gets an error response, because it isn't complete.
            head.clear();
            return Ok(Some(head));
        }
        if stream.read_buf(&mut head).await? == 0 {
            return Ok(None);
        }
    }
    Ok(Some(head))
}

fn respond(head: &[u8], monitor: &Monitor) -> Vec<u8> {
    let Some((method, path)) = parse_request_line(head) else {
        return response("400 Bad Request", TEXT, "bad request\n", true);
    };
    if !matches!(method, "GET" | "HEAD") {
        return response("405 Method Not Allowed", TEXT, "use GET\n", true);
    }
    let (status, content_type, body) = match path {
        "/health" => check(monitor.health(), "ok\n"),
        "/ready" => check(monitor.readiness(), "ready\n"),
        "/metrics" => ("200 OK", Exposition::CONTENT_TYPE, monitor.exposition()),
        "/status" => ("200 OK", TEXT, monitor.describe()),
        _ => {
            let paths = "try /health, /ready, /metrics, or /status\n";
            ("404 Not Found", TEXT, paths.to_owned())
        }
    };
    response(status, content_type, &body, method == "GET")
}

fn check(result: Result<(), &'static str>, success: &str) -> (&'static str, &'static str, String) {
    match result {
        Ok(()) => ("200 OK", TEXT, success.to_owned()),
        Err(reason) => ("503 Service Unavailable", TEXT, format!("{reason}\n")),
    }
}

/// Returns the method and the path without its query.
fn parse_request_line(head: &[u8]) -> Option<(&str, &str)> {
    let line = head.split(|&byte| byte == b'\r').next()?;
    let mut words = std::str::from_utf8(line).ok()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    if words.next().is_some() || !version.starts_with("HTTP/1.") {
        return None;
    }
    Some((method, target.split('?').next()?))
}

fn response(status: &str, content_type: &str, body: &str, has_body: bool) -> Vec<u8> {
    let allow = if status.starts_with("405") {
        "Allow: GET, HEAD\r\n"
    } else {
        ""
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{allow}\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    if has_body {
        response.push_str(body);
    }
    response.into_bytes()
}
