//! A small HTTP server for monitoring systems. It only answers `GET` and `HEAD` requests without a body, one
//! for each connection.

use std::{io, net::SocketAddr, sync::Arc, time::Duration};

use nova_metrics::Exposition;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    sync::Semaphore,
    time::timeout,
};
use tracing::debug;

use crate::{
    Access, Certificate, Language, accept,
    basic::parse_login,
    logins::{LoginError, Origin},
    monitor::Monitor,
    tls,
    users::Right,
};

/// Others wait until one of these is done.
const MAX_REQUESTS: usize = 64;
/// How long a client has to send its request and to read the response.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEAD_BYTES: usize = 8 * 1024;
const UNAUTHORIZED: &str = "401 Unauthorized";
const TEXT: &str = "text/plain; charset=utf-8";

/// Where a server answers HTTP requests about itself.
#[derive(Debug)]
pub struct StatusAddress {
    pub listener: TcpListener,
    /// Who may read `/metrics` and `/status`, if not everyone may. They need the right to read.
    pub access: Option<Access>,
    /// Set if all connections have to be encrypted.
    pub certificate: Option<Certificate>,
}

impl From<TcpListener> for StatusAddress {
    /// Everyone may read everything, without encryption.
    fn from(listener: TcpListener) -> Self {
        Self {
            listener,
            access: None,
            certificate: None,
        }
    }
}

/// Answers HTTP requests about a server until the returned future is dropped.
///
/// | Path | Answer |
/// | --- | --- |
/// | `/health` | 200, or 503 if only a restart can make the server work again |
/// | `/ready` | 200 while the server accepts commands, or 503 |
/// | `/metrics` | Every metric in the `OpenMetrics` format |
/// | `/status` | A summary and current problems, for people |
///
/// Start this before opening the database, because replaying logs can take a while. `/health` and `/ready` never need a
/// login, because load balancers ask for them, and they only say yes or no.
pub async fn serve_status(address: StatusAddress, monitor: Arc<Monitor>) {
    let StatusAddress {
        listener,
        access,
        certificate,
    } = address;
    let permits = Arc::new(Semaphore::new(MAX_REQUESTS));
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await;
        let (stream, peer) = accept(&listener).await;
        let (monitor, access) = (Arc::clone(&monitor), access.clone());
        let certificate = certificate.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let answer = async {
                let Some(certificate) = &certificate else {
                    return answer(stream, peer, access.as_ref(), &monitor).await;
                };
                match tls::shake_hands(stream, certificate, Language::Status).await? {
                    Some(stream) => answer(stream, peer, access.as_ref(), &monitor).await,
                    None => Ok(()),
                }
            };
            match timeout(TIMEOUT, answer).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => debug!(%peer, %error, "status request failed"),
                Err(_) => debug!(%peer, "status request took too long"),
            }
        });
    }
}

async fn answer(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    peer: SocketAddr,
    access: Option<&Access>,
    monitor: &Monitor,
) -> io::Result<()> {
    let Some(head) = read_head(&mut stream).await? else {
        return Ok(());
    };
    let mut response = respond(&head, monitor);
    if response.is_protected
        && let Some(access) = access
        && let Err(refusal) = log_in(&head, peer, access).await
    {
        response = refusal;
    }
    stream.write_all(&response.bytes).await?;
    stream.shutdown().await
}

/// Checks whether whoever sent this request may read everything.
async fn log_in(head: &[u8], peer: SocketAddr, access: &Access) -> Result<(), Response> {
    let refusal = |status, text| Err(response(status, TEXT, text, true));
    let Some(logins) = &access.0 else {
        return Ok(());
    };
    let Some(login) = authorization(head).and_then(parse_login) else {
        let text = "a user with the right to read is needed\n";
        return refusal(UNAUTHORIZED, text);
    };
    match logins.check(Origin::new(peer.ip()), &login).await {
        Ok(rights) if rights.has(Right::Read) => Ok(()),
        Ok(_) => refusal(
            "403 Forbidden",
            "this needs the right `read`, which your user doesn't have\n",
        ),
        Err(LoginError::Wrong) => refusal(UNAUTHORIZED, "the user or the password is wrong\n"),
        Err(LoginError::TooMany) => refusal(
            "429 Too Many Requests",
            "too many passwords from this address wait to be checked\n",
        ),
    }
}

/// Returns the value of the header with the login.
fn authorization(head: &[u8]) -> Option<&str> {
    let lines = std::str::from_utf8(head).ok()?.split("\r\n").skip(1);
    let mut headers = lines.filter_map(|line| line.split_once(':'));
    let (_, value) = headers.find(|(name, _)| name.eq_ignore_ascii_case("Authorization"))?;
    Some(value.trim_matches([' ', '\t']))
}

/// Returns the answer to a client that doesn't encrypt its connection although it has to.
#[cfg(feature = "tls")]
pub fn refuse_unencrypted(refusal: &crate::commands::Refusal) -> String {
    let bytes = response("400 Bad Request", TEXT, &format!("{refusal}\n"), true).bytes;
    String::from_utf8(bytes).expect("it was made from text")
}

/// Reads a request up to its first empty line. Returns `None` if the client leaves before that.
async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Vec<u8>>> {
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

fn respond(head: &[u8], monitor: &Monitor) -> Response {
    let Some((method, path)) = parse_request_line(head) else {
        return response("400 Bad Request", TEXT, "bad request\n", true);
    };
    if !matches!(method, "GET" | "HEAD") {
        return response("405 Method Not Allowed", TEXT, "use GET\n", true);
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let (status, content_type, body) = match path {
        "/health" => check(monitor.health(), "ok\n"),
        // For a load balancer that sends writes only to the primary.
        "/ready" if query == "role=primary" => check(monitor.primary_readiness(), "primary\n"),
        "/ready" => check(monitor.readiness(), "ready\n"),
        "/metrics" => ("200 OK", Exposition::CONTENT_TYPE, monitor.exposition()),
        "/status" => ("200 OK", TEXT, monitor.describe()),
        _ => {
            let paths = "try /health, /ready, /metrics, or /status\n";
            ("404 Not Found", TEXT, paths.to_owned())
        }
    };
    Response {
        is_protected: matches!(path, "/metrics" | "/status"),
        ..response(status, content_type, &body, method == "GET")
    }
}

struct Response {
    bytes: Vec<u8>,
    /// Whether only some may read it.
    is_protected: bool,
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
    Some((method, target))
}

fn response(status: &str, content_type: &str, body: &str, has_body: bool) -> Response {
    let header = if status.starts_with("405") {
        "Allow: GET, HEAD\r\n"
    } else if status == UNAUTHORIZED {
        "WWW-Authenticate: Basic realm=\"nova\", charset=\"UTF-8\"\r\n"
    } else {
        ""
    };
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{header}\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    if has_body {
        response.push_str(body);
    }
    Response {
        bytes: response.into_bytes(),
        is_protected: false,
    }
}
