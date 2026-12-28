//! A small HTTP server for monitoring systems. It only answers `GET` and `HEAD` requests without a body, one
//! for each connection.

use std::{
    collections::BTreeMap,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use nova_metrics::Exposition;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
    time::timeout,
};
use tracing::debug;

use crate::{
    Access, Certificate, Language, accept,
    admin::Client,
    basic::parse_login,
    hosts::is_fixed_host,
    is_reachable,
    logins::{LoginError, Origin},
    monitor::Monitor,
    tls,
    users::Right,
};

/// Another one ends the connection that has kept its place the longest.
const MAX_CONNECTIONS: usize = 64;
/// How long a client has to send its request and to read the response.
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HEAD_BYTES: usize = 8 * 1024;
const UNAUTHORIZED: &str = "401 Unauthorized";
const TEXT: &str = "text/plain; charset=utf-8";
const OTHER_HOST: &str = "requests to this address have to use an IP address or localhost, and not another name. A proxy \
     has to set the header Host to one of them, or status_allow_without_password = true allows any name\n";

/// Where a server answers HTTP requests about itself.
#[derive(Debug)]
pub struct StatusAddress {
    pub listener: TcpListener,
    /// Who may read `/metrics` and `/status`, if not everyone may. They need the right to read.
    pub access: Option<Access>,
    /// Set if all connections have to be encrypted.
    pub certificate: Option<Certificate>,
    /// Whether requests for `/metrics` and `/status` can use any name for the host. Otherwise, they need an IP address or
    /// `localhost` if there is no login and only this machine can connect, so that no web page can read them.
    pub allow_any_host: bool,
}

impl From<TcpListener> for StatusAddress {
    /// Everyone may read everything, without encryption.
    fn from(listener: TcpListener) -> Self {
        Self {
            listener,
            access: None,
            certificate: None,
            allow_any_host: false,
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
        allow_any_host,
    } = address;
    let needs_login = access.as_ref().is_some_and(|access| access.0.is_some());
    let is_local = listener
        .local_addr()
        .is_ok_and(|address| !is_reachable(&address));
    let rules = Rules {
        access,
        needs_fixed_host: is_local && !needs_login && !allow_any_host,
    };
    let places = Arc::new(Places::default());
    for number in 0.. {
        let (stream, peer) = accept(&listener).await;
        let place = places.enter(number);
        let (monitor, rules) = (Arc::clone(&monitor), rules.clone());
        let certificate = certificate.clone();
        tokio::spawn(async move {
            let answer = async {
                let Some(certificate) = &certificate else {
                    return answer(stream, peer, &rules, &monitor, &place).await;
                };
                match tls::shake_hands(stream, certificate, Language::Status).await? {
                    Some(stream) => answer(stream, peer, &rules, &monitor, &place).await,
                    None => Ok(()),
                }
            };
            let result = tokio::select! {
                result = timeout(TIMEOUT, answer) => result,
                () = place.taken.notified() => {
                    debug!(%peer, "another status request needed the place of this one");
                    return;
                }
            };
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => debug!(%peer, %error, "status request failed"),
                Err(_) => debug!(%peer, "status request took too long"),
            }
        });
    }
}

/// Who may read `/metrics` and `/status`.
#[derive(Clone)]
struct Rules {
    access: Option<Access>,
    /// Whether requests need a host that no web page can choose. Only for an address that other machines can't reach: on
    /// others, monitoring systems use names, and whoever can connect may read everything anyway.
    needs_fixed_host: bool,
}

/// The connections that are open, in the order in which they lose their place: first those without a complete request,
/// and of these the oldest. A real request is complete in a moment, so clients that send nothing, or a byte now and
/// then, can't keep others from an answer.
#[derive(Debug, Default)]
struct Places(Mutex<BTreeMap<(bool, u64), Arc<Notify>>>);

impl Places {
    /// Gives a connection a place, and takes that of another if there are too many. Later ones have higher numbers.
    fn enter(self: &Arc<Self>, number: u64) -> Place {
        let taken = Arc::new(Notify::new());
        let mut open = self.lock();
        if open.len() >= MAX_CONNECTIONS
            && let Some((_, first)) = open.pop_first()
        {
            first.notify_one();
        }
        open.insert((false, number), Arc::clone(&taken));
        drop(open);
        Place {
            places: Arc::clone(self),
            number,
            taken,
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<(bool, u64), Arc<Notify>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The place of one connection.
struct Place {
    places: Arc<Places>,
    number: u64,
    /// Told when another connection gets the place.
    taken: Arc<Notify>,
}

impl Place {
    /// From now on, connections without a complete request lose their place before this one.
    fn has_request(&self) {
        let mut open = self.places.lock();
        if let Some(taken) = open.remove(&(false, self.number)) {
            open.insert((true, self.number), taken);
        }
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = self.places.lock();
        open.remove(&(false, self.number));
        open.remove(&(true, self.number));
    }
}

async fn answer(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    peer: SocketAddr,
    rules: &Rules,
    monitor: &Monitor,
    place: &Place,
) -> io::Result<()> {
    let Some(head) = read_head(&mut stream).await? else {
        return Ok(());
    };
    place.has_request();
    // Before anything is described, which takes work and memory.
    let refusal = if !is_protected(&head) {
        None
    } else if rules.needs_fixed_host && !headers(&head, "Host").all(is_fixed_host) {
        Some(self::response("403 Forbidden", TEXT, OTHER_HOST, true))
    } else if let Some(access) = &rules.access {
        log_in(&head, peer, access, monitor).await.err()
    } else {
        None
    };
    let response = refusal.unwrap_or_else(|| respond(&head, monitor));
    stream.write_all(&response.bytes).await?;
    stream.shutdown().await
}

/// Checks whether whoever sent this request may read everything.
async fn log_in(
    head: &[u8],
    peer: SocketAddr,
    access: &Access,
    monitor: &Monitor,
) -> Result<(), Response> {
    let refusal = |status, text| Err(response(status, TEXT, text, true));
    let Some(logins) = &access.0 else {
        return Ok(());
    };
    let Some(login) = authorization(head).and_then(parse_login) else {
        let text = "a user with the right to read is needed\n";
        return refusal(UNAUTHORIZED, text);
    };
    let refused = |command, code| {
        let client = Client {
            user: logins.existing_user(&login),
            address: Some(peer.ip()),
        };
        monitor.audit.refuse(client, command, code);
    };
    match logins.check(Origin::new(peer.ip()), &login).await {
        // They are about all series.
        Ok(entry) if entry.rights.has(Right::Read) && entry.account.metrics().is_some() => {
            refused("STATUS", "NOPERM");
            refusal(
                "403 Forbidden",
                "this is about all series, and your user may only use some metrics\n",
            )
        }
        Ok(entry) if entry.rights.has(Right::Read) => Ok(()),
        Ok(_) => {
            refused("STATUS", "NOPERM");
            refusal(
                "403 Forbidden",
                "this needs the right `read`, which your user doesn't have\n",
            )
        }
        Err(LoginError::Wrong) => {
            refused("LOGIN", "WRONGPASS");
            refusal(UNAUTHORIZED, "the user or the password is wrong\n")
        }
        Err(LoginError::TooMany) => {
            refused("LOGIN", "TOO_MANY_ATTEMPTS");
            refusal(
                "429 Too Many Requests",
                "too many passwords from this address wait to be checked\n",
            )
        }
    }
}

/// Returns the value of the header with the login.
fn authorization(head: &[u8]) -> Option<&str> {
    std::str::from_utf8(head).ok()?;
    headers(head, "Authorization").next()
}

/// Returns the values of all headers with a name. Those that aren't text are empty.
fn headers<'a>(head: &'a [u8], name: &'a str) -> impl Iterator<Item = &'a str> {
    let lines = head.split(|&byte| byte == b'\n').skip(1);
    lines.filter_map(move |line| {
        let colon = line.iter().position(|&byte| byte == b':')?;
        let is_it = line[..colon].eq_ignore_ascii_case(name.as_bytes());
        let value = std::str::from_utf8(&line[colon + 1..]).unwrap_or_default();
        is_it.then(|| value.trim_matches([' ', '\t', '\r']))
    })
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
    response(status, content_type, &body, method == "GET")
}

/// Whether only some may read the answer to the request with `head`.
fn is_protected(head: &[u8]) -> bool {
    parse_request_line(head).is_some_and(|(method, path)| {
        let path = path.split_once('?').map_or(path, |(path, _)| path);
        matches!(method, "GET" | "HEAD") && matches!(path, "/metrics" | "/status")
    })
}

struct Response {
    bytes: Vec<u8>,
}

fn check(result: Result<(), &'static str>, success: &str) -> (&'static str, &'static str, String) {
    match result {
        Ok(()) => ("200 OK", TEXT, success.to_owned()),
        Err(reason) => ("503 Service Unavailable", TEXT, format!("{reason}\n")),
    }
}

/// What [`fuzz_head`] finds in the head of a request: the method and the target, whether every `Host` is one that can't
/// be changed, and the user and the password of the login.
pub type FuzzedHead = (Option<(String, String)>, bool, Option<(String, String)>);

/// Reads the head of a request to the address that tells how the server is, as far as that happens before the login is
/// checked. Returns the method and the target, whether every `Host` is one that can't be changed, and the user and the
/// password of the login, if there is one. This is only for fuzzing.
#[doc(hidden)]
#[must_use]
pub fn fuzz_head(head: &[u8]) -> FuzzedHead {
    let line =
        parse_request_line(head).map(|(method, target)| (method.to_owned(), target.to_owned()));
    let hosts = headers(head, "Host").all(crate::hosts::is_fixed_host);
    let login = authorization(head).and_then(crate::basic::parse_login);
    (line, hosts, login.map(|login| (login.user, login.password)))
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
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len(),
    );
    if has_body {
        response.push_str(body);
    }
    Response {
        bytes: response.into_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_metrics_and_the_status_are_protected() {
        for head in [
            &b"GET /metrics HTTP/1.1\r\n\r\n"[..],
            b"HEAD /status HTTP/1.1\r\n\r\n",
            b"GET /status?all HTTP/1.1\r\n\r\n",
        ] {
            assert!(is_protected(head), "{}", String::from_utf8_lossy(head));
        }
        for head in [
            &b"GET /health HTTP/1.1\r\n\r\n"[..],
            b"GET /ready?role=primary HTTP/1.1\r\n\r\n",
            b"POST /metrics HTTP/1.1\r\n\r\n",
            b"GET /metricsx HTTP/1.1\r\n\r\n",
            b"nonsense",
        ] {
            assert!(!is_protected(head), "{}", String::from_utf8_lossy(head));
        }
    }

    #[test]
    fn the_oldest_connection_without_a_request_loses_its_place() {
        let places = Arc::new(Places::default());
        let mut open: Vec<_> = (0..64).map(|number| places.enter(number)).collect();
        let left = || places.lock().keys().copied().collect::<Vec<_>>();
        open[0].has_request();
        let newer = places.enter(64);
        assert!(!left().contains(&(false, 1)) && left().contains(&(true, 0)));
        assert_eq!(left().len(), 64);
        // It has lost its place, and doesn't get another.
        open[1].has_request();
        assert!(!left().contains(&(true, 1)));
        drop(open.remove(1));
        assert_eq!(left().len(), 64);

        // Only if all of them have asked something, one of these has to go.
        open.iter().for_each(Place::has_request);
        newer.has_request();
        let _newest = places.enter(65);
        assert!(!left().contains(&(true, 0)));
        assert_eq!(left().len(), 64);
        drop((open, newer));
        assert_eq!(left(), [(false, 65)]);
    }
}
