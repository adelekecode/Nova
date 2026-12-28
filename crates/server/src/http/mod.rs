//! Writing and querying over HTTP. `docs/HTTP.md` describes how programs use it, and RFC 0015 why it is like this.
//!
//! `hyper` reads requests and writes answers. This decides who may ask for what, how much memory it takes, and how
//! long a client has.

mod body;
mod json;
mod known;
mod points;
mod prometheus;
mod promql;
mod read_json;
mod store;
mod stream;
mod text;

use std::{
    fmt,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

pub use body::RequestMemory;
use body::{Answer, Received, RequestBody, too_large};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderName, HeaderValue},
    http::request::Parts,
    server::conn::http1,
    service::service_fn,
};
use known::KnownSeries;
use nova_metrics::Entered;
use nova_prometheus_api::Endpoint;
use nova_protocol::{parse_query, times::now};
use points::{Malformed, memory_for, parse_lines, read_lines};
pub use prometheus::Metrics as PrometheusMetrics;
use read_json::parse_json;
use store::{Outcome, Writer};
use stream::{Progress, Stream};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::watch,
    task,
    time::{Instant, sleep_until},
};

use crate::{
    LOGIN_TIMEOUT, ServerLimits, Services,
    admin::Client,
    basic::parse_login,
    commands::Refusal,
    connection::{Held, Unsent, user_connection_limit},
    hosts::is_fixed_host,
    logins::{Account, Entry, Fingerprint, LoginError, Logins, Seat, ViewStamp},
    monitor::RequestKind,
    queries::{Answered, JSON_POINT_BYTES, NO_ROOM, validate},
    slots::Slot,
    users::{self, Right, Rights, View, metric_not_allowed, right_needed},
};

const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;
/// How long a client has to log in, if it needs to. Waiting because of wrong passwords doesn't count.
/// The connection is closed after this many wrong passwords.
const MAX_WRONG_PASSWORDS: u32 = 3;
/// If points take more memory than this, they are read on a thread where that doesn't hold up other connections.
const MAX_BYTES_AT_ONCE: usize = 64 * 1024;

const JSON: HeaderValue = HeaderValue::from_static("application/json");
const TEXT: HeaderValue = HeaderValue::from_static("text/plain; charset=utf-8");

/// What all connections over HTTP share.
#[derive(Clone, Debug)]
pub struct Http {
    pub max_body_bytes: usize,
    /// Whether requests can be meant for a host with any name.
    pub allow_any_host: bool,
    memory: RequestMemory,
    /// Series that recent requests named.
    known: Arc<KnownSeries>,
}

impl Http {
    /// Bodies take up to a third of `waiting_bytes` together, series that recent requests named a sixteenth, and
    /// points of requests the rest. While memory is short on the machine, bodies and points can take less.
    pub fn new(max_body_bytes: usize, allow_any_host: bool, waiting_bytes: usize) -> Self {
        let known = waiting_bytes / 16;
        Self {
            max_body_bytes,
            allow_any_host,
            memory: RequestMemory::new(waiting_bytes, known),
            known: Arc::new(KnownSeries::new(known)),
        }
    }

    /// The memory that all requests share.
    pub const fn memory(&self) -> &RequestMemory {
        &self.memory
    }
}

/// What a request can ask for.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Action {
    Write,
    Query,
    Prometheus,
    Health,
    Ready,
    Promql(Endpoint),
}

#[derive(Clone, Debug)]
struct Route {
    path: &'static str,
    /// What the answer says about it if another method was used.
    methods: &'static str,
    /// What a user must be allowed to do. Without it, nobody needs a login.
    right: Option<Right>,
    action: Action,
}

/// Everything there is, except for what [`find_route`] adds. Each outside system gets paths that begin with its name,
/// and code of its own.
const ROUTES: [Route; 5] = [
    Route {
        path: "/v1/write",
        methods: "POST",
        right: Some(Right::Write),
        action: Action::Write,
    },
    Route {
        path: "/v1/query",
        methods: "GET, POST",
        right: Some(Right::Read),
        action: Action::Query,
    },
    Route {
        path: "/prometheus/api/v1/write",
        methods: "POST",
        right: Some(Right::Write),
        action: Action::Prometheus,
    },
    Route {
        path: "/health",
        methods: "GET, HEAD",
        right: None,
        action: Action::Health,
    },
    Route {
        path: "/ready",
        methods: "GET, HEAD",
        right: None,
        action: Action::Ready,
    },
];

/// Returns what is at a path. Each outside system gets paths that begin with its name, and code of its own, and this is
/// the only place that knows them.
fn find_route(path: &str) -> Option<Route> {
    let mut routes = ROUTES.iter();
    let found = routes.find(|route| route.path == path).cloned();
    found.or_else(|| promql::find_route(path))
}

/// Reads a text in every way in which a request can have one. Panics if points were read that can't be stored.
pub fn read_everything(text: &str) {
    for points in [parse_lines(text), parse_json(text)].into_iter().flatten() {
        points.check();
    }
    if let Some(parameters) = text::parse_parameters(text) {
        promql::read_everything(text, &parameters);
    }
    parse_login(text);
    is_fixed_host(text);
}

/// Refuses a connection because there are too many.
pub async fn reject(stream: &mut (impl AsyncWrite + Unpin)) -> anyhow::Result<()> {
    let refusal = Refusal::new("TOO_MANY_CONNECTIONS", "maximum connection limit reached");
    let answer = last_answer("503 Service Unavailable\r\nRetry-After: 1", &refusal);
    stream.write_all(answer.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

/// Returns the answer to a client that doesn't encrypt its connection although it has to.
#[cfg(feature = "tls")]
pub fn refuse_unencrypted(refusal: &Refusal) -> String {
    last_answer("400 Bad Request", refusal)
}

/// Returns a whole answer, for a connection that ends with it.
fn last_answer(status: &str, refusal: &Refusal) -> String {
    let body = json::write_error(refusal, None, None);
    let length = body.len();
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\n\
         Content-Length: {length}\r\n\r\n{body}"
    )
}

/// Answers requests until the client leaves, the server shuts down, or another client needs the place.
pub async fn serve(
    reader: impl AsyncRead + Unpin,
    writer: impl AsyncWrite + Unpin,
    http: &Http,
    services: &Services,
    mut shutdown: watch::Receiver<bool>,
    limits: ServerLimits,
    slot: &Slot,
) -> anyhow::Result<()> {
    let metrics = &services.monitor.metrics;
    let _connected = (
        metrics.connections.enter(),
        metrics.http_connections.enter(),
    );
    metrics.connections_accepted.increment();
    let progress = Progress::new(slot);
    let session = Session {
        http,
        services,
        limits,
        slot,
        guest: Mutex::new(services.logins.as_ref().map(|_| Guest {
            until: slot.accepted() + LOGIN_TIMEOUT,
            _counted: metrics.connections_before_login.enter(),
        })),
        known: Mutex::default(),
        seat: Mutex::default(),
        view: Mutex::default(),
        wrong_passwords: AtomicU32::new(0),
        is_evicted: AtomicBool::new(false),
        progress: progress.clone(),
    };
    let stream = Stream::new(reader, writer, slot, progress, limits.client_idle_timeout);
    let connection = http1::Builder::new()
        .max_headers(MAX_HEADERS)
        .max_header_size(MAX_HEAD_BYTES)
        .max_buf_size(MAX_HEAD_BYTES)
        .header_read_timeout(None)
        .serve_connection(stream, service_fn(|request| session.respond(request)));
    tokio::pin!(connection);
    if *shutdown.borrow_and_update() {
        return Ok(());
    }
    let mut is_stopping = false;
    loop {
        let login_until = session.guest().as_ref().map(|guest| guest.until);
        tokio::select! {
            result = &mut connection => {
                // Clients leave in many ways, and none of them is a problem of the server.
                if let Err(error) = result {
                    tracing::debug!(%error, "a connection over HTTP ended early");
                }
                return Ok(());
            }
            () = slot.evicted() => {
                metrics.count_connection_error("IDLE_TIMEOUT");
                return Ok(());
            }
            () = sleep_until(login_until.unwrap_or_else(Instant::now)), if login_until.is_some() => {
                // The time can have changed since then.
                if session.guest().as_ref().is_some_and(|guest| guest.until <= Instant::now()) {
                    metrics.count_connection_error("NOAUTH");
                    return Ok(());
                }
            }
            _ = shutdown.changed(), if !is_stopping => {
                is_stopping = true;
                connection.as_mut().graceful_shutdown();
            }
        }
    }
}

/// A client that has to log in.
struct Guest<'a> {
    /// When it must have done that.
    until: Instant,
    _counted: Entered<'a>,
}

/// One connection.
struct Session<'a> {
    http: &'a Http,
    services: &'a Services,
    limits: ServerLimits,
    slot: &'a Slot,
    /// Set as long as nobody has logged in.
    guest: Mutex<Option<Guest<'a>>>,
    /// The login of the last request that was allowed. Another with the same is allowed without using up the attempts of
    /// its address, which someone else can do who guesses passwords there.
    known: Mutex<Option<(Fingerprint, Arc<str>)>>,
    /// Counts this connection for the `max_connections` of the user of the last request that was allowed.
    seat: Mutex<Option<Seat>>,
    /// The view of the last request, and what it is of, so that it is made again only after a change.
    view: Mutex<(ViewStamp, Option<Arc<View>>)>,
    wrong_passwords: AtomicU32,
    /// Set if another client got the place, so that this one can't go on.
    is_evicted: AtomicBool,
    progress: Arc<Progress>,
}

/// The connection has to end without an answer.
#[derive(Debug)]
struct Evicted;

impl fmt::Display for Evicted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("another client needed the place of this connection")
    }
}

impl std::error::Error for Evicted {}

/// Why a request wasn't carried out, or only in part.
#[derive(Debug)]
pub struct Failure {
    refusal: Refusal,
    /// Set if it isn't the usual one for the code.
    status: Option<StatusCode>,
    /// The line of the body that is malformed.
    line: Option<usize>,
    /// How many points were stored anyway.
    points: Option<usize>,
    /// Something more for the head of the answer, such as the methods that the path has.
    header: Option<(HeaderName, HeaderValue)>,
    /// What a program for Prometheus gets to see.
    promql: Option<nova_prometheus_api::Failure>,
    /// Whether the connection has to end.
    is_last: bool,
}

impl Failure {
    fn new(status: StatusCode, refusal: Refusal) -> Self {
        Self {
            status: Some(status),
            ..Self::from(refusal)
        }
    }

    /// Something that can work later.
    fn unavailable(refusal: Refusal) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, refusal)
    }

    /// A query that was refused. If clients of other connections don't take their answers, that passes.
    fn from_answer(refusal: Refusal) -> Self {
        if refusal.message == NO_ROOM {
            return Self::unavailable(refusal);
        }
        Self::from(refusal)
    }
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        // What comes after these can't be understood, or isn't wanted.
        let is_last = matches!(refusal.code, "TIMEOUT" | "TOO_MANY_ATTEMPTS");
        Self {
            refusal,
            status: None,
            line: None,
            points: None,
            header: None,
            promql: None,
            is_last,
        }
    }
}

/// The status for each code in `docs/COMMANDS.md`, which says whether it makes sense to try again. All others say that
/// something is wrong in the server.
const STATUSES: [(StatusCode, &[&str]); 9] = [
    (
        StatusCode::BAD_REQUEST,
        &[
            "TLS_NEEDED",
            "WRONG_ARITY",
            "INVALID_ARGUMENT",
            "INVALID_METRIC",
            "INVALID_LABELS",
            "INVALID_NAME",
            "INVALID_NUMBER",
            "INVALID_RANGE",
            "INVALID_MATCHER",
            "INVALID_REGEX",
            "INVALID_OPERATION",
            "INVALID_LAST",
            "INVALID_BUCKET",
            "INVALID_GROUPING",
            "INVALID_RETENTION",
            "INVALID_RULE",
            "INVALID_TEXT",
            "PROTOCOL_VERSION",
            "NO_PASSWORD_SET",
            "REPLICATION_OFF",
            "REPLICATION_VERSION",
            "REPLICA_TOO_OLD",
            "FAILOVER_OFF",
            "FAILOVER_ON",
            "WITNESS",
            "NOT_REPLICA",
            "CHANGES_LOST",
            "COPY_INCOMPLETE",
            "INVALID_INPUT",
            "INVALID_ROLLUP",
            "ROLLUP_NAME",
            "NOT_IN_ROLLUP",
            "SERIES_REFUSED",
        ],
    ),
    (StatusCode::UNAUTHORIZED, &["NOAUTH", "WRONGPASS"]),
    (StatusCode::FORBIDDEN, &["FORBIDDEN_ORIGIN", "NOPERM"]),
    (
        StatusCode::NOT_FOUND,
        &["UNKNOWN_COMMAND", "UNKNOWN_RULE", "UNKNOWN_ROLLUP"],
    ),
    (StatusCode::REQUEST_TIMEOUT, &["TIMEOUT", "IDLE_TIMEOUT"]),
    (StatusCode::PAYLOAD_TOO_LARGE, &["REQUEST_TOO_LARGE"]),
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        &[
            "BATCH_TOO_LARGE",
            "SERIES_EXISTS",
            "SERIES_LIMIT",
            "SERIES_MEMORY_LIMIT",
            "METRIC_SERIES_LIMIT",
            "LABEL_VALUES_LIMIT",
            "RULE_LIMIT",
            "SCAN_LIMIT",
            "RESULT_LIMIT",
            "COUNT_OVERFLOW",
            "MEMORY_LIMIT",
            "NO_BACKUP_DIRECTORY",
            "BACKUP_EXISTS",
            "ROLLUP_EXISTS",
            "ROLLUP_OUTPUT",
            "ROLLUP_FROZEN",
        ],
    ),
    (StatusCode::TOO_MANY_REQUESTS, &["TOO_MANY_ATTEMPTS"]),
    (
        StatusCode::SERVICE_UNAVAILABLE,
        &[
            "DEADLINE_EXCEEDED",
            "TOO_MANY_CONNECTIONS",
            "USER_CONNECTION_LIMIT",
            "DISK_FULL",
            "MEMORY_SHORT",
            "DELETION_LIMIT",
            "CHECKPOINT_FAILED",
            "BACKUP_RUNNING",
            "BACKUP_DISK_FULL",
            "BACKUP_FAILED",
            "BACKUP_STOPPED",
            "READ_ONLY",
            "NO_MAJORITY",
            "NOT_PRIMARY",
            "TOO_MANY_REPLICAS",
            "REPLACED",
            "PRIMARY_UNREACHABLE",
            "PROMOTE_FAILED",
            "REPLICA_OF_FAILED",
        ],
    ),
];

/// Who waits for the answer of a path, and has to understand from the status whether to try again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Reader {
    Query,
    Write,
    /// It repeats a request only after a status from 500, and otherwise drops the data for good.
    Prometheus,
    /// A program that asks as it would ask Prometheus, such as Grafana. It reads errors as Prometheus writes them.
    Promql,
}

impl Reader {
    fn of(path: &str) -> Self {
        match ROUTES.iter().find(|route| route.path == path) {
            Some(route) => match route.action {
                Action::Write => Self::Write,
                Action::Prometheus => Self::Prometheus,
                Action::Query | Action::Health | Action::Ready | Action::Promql(_) => Self::Query,
            },
            None if promql::has(path) => Self::Promql,
            None => Self::Query,
        }
    }
}

fn status(code: &str, reader: Reader) -> StatusCode {
    let can_work_later = match reader {
        // It needs too much memory, or finds damage.
        Reader::Query | Reader::Promql => false,
        Reader::Write => matches!(code, "MEMORY_LIMIT" | "IO"),
        // Nobody looked at the password, or the network is slow.
        Reader::Prometheus => {
            matches!(
                code,
                "MEMORY_LIMIT" | "IO" | "TOO_MANY_ATTEMPTS" | "TIMEOUT"
            )
        }
    };
    if can_work_later {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let mut statuses = STATUSES.iter();
    statuses
        .find(|(_, codes)| codes.contains(&code))
        .map_or(StatusCode::INTERNAL_SERVER_ERROR, |(status, _)| *status)
}

impl<'a> Session<'a> {
    async fn respond(&self, request: Request<Incoming>) -> Result<Response<Answer>, Evicted> {
        if !self.progress.begin(self.slot) {
            return Err(Evicted);
        }
        let (head, body) = request.into_parts();
        let expect = head.headers.get(header::EXPECT);
        let mut body = RequestBody::new(body, expect.is_some());
        let result = self.answer(&head, &mut body).await;
        if self.is_evicted.load(Ordering::Relaxed) {
            return Err(Evicted);
        }
        let mut is_last = !body.finish().await;
        let mut response = result.unwrap_or_else(|failure| {
            is_last |= failure.is_last;
            self.refuse(failure, Reader::of(head.uri.path()))
        });
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if is_last {
            headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        self.progress.answer();
        Ok(response)
    }

    fn refuse(&self, failure: Failure, reader: Reader) -> Response<Answer> {
        let Failure {
            refusal,
            status,
            line,
            points,
            header,
            promql,
            ..
        } = failure;
        let status = status.unwrap_or_else(|| self::status(refusal.code, reader));
        let (status, kind, body) = match reader {
            // Others show the text to people, as it is.
            Reader::Prometheus => (
                status,
                TEXT,
                format!("{}: {}\n", refusal.code, refusal.message),
            ),
            Reader::Query | Reader::Write => {
                (status, JSON, json::write_error(&refusal, line, points))
            }
            Reader::Promql => {
                let (status, body) = promql::write_failure(promql, &refusal, status);
                (status, JSON, body)
            }
        };
        let mut response = self.response(status, kind, body);
        let extra: Option<(HeaderName, HeaderValue)> = match status {
            StatusCode::UNAUTHORIZED => Some((
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"nova\", charset=\"UTF-8\""),
            )),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                // These take a while to pass.
                let is_slow = matches!(refusal.code, "DISK_FULL" | "IO" | "MEMORY_SHORT");
                let seconds = if is_slow { "5" } else { "1" };
                Some((header::RETRY_AFTER, HeaderValue::from_static(seconds)))
            }
            _ => None,
        };
        response
            .headers_mut()
            .extend(extra.into_iter().chain(header));
        response
    }

    fn response(&self, status: StatusCode, kind: HeaderValue, body: String) -> Response<Answer> {
        let mut response = Response::new(Answer::new(body, None, self.progress.clone()));
        *response.status_mut() = status;
        response.headers_mut().insert(header::CONTENT_TYPE, kind);
        response
    }

    /// Carries out a request, and counts it.
    async fn answer(
        &self,
        head: &Parts,
        body: &mut RequestBody,
    ) -> Result<Response<Answer>, Failure> {
        let metrics = &self.services.monitor.metrics;
        let (action, view) = match self.route(head).await {
            Ok(routed) => routed,
            Err(failure) => {
                let kind = match failure.refusal.code {
                    "NOAUTH" | "WRONGPASS" | "TOO_MANY_ATTEMPTS" => RequestKind::Auth,
                    _ => RequestKind::Invalid,
                };
                metrics.count_error(kind, failure.refusal.code);
                return Err(failure);
            }
        };
        let kind = match &action {
            Action::Write => RequestKind::HttpWrite,
            Action::Query => RequestKind::HttpQuery,
            Action::Prometheus => RequestKind::PrometheusWrite,
            Action::Health => return Ok(self.check(self.services.monitor.health(), "ok\n")),
            Action::Ready => return Ok(self.check(self.services.monitor.readiness(), "ready\n")),
            Action::Promql(endpoint) if endpoint.is_query() => RequestKind::PromqlQuery,
            Action::Promql(_) => RequestKind::PromqlList,
        };
        let changes = matches!(action, Action::Write | Action::Prometheus);
        let replication = self.services.replication.as_ref();
        if changes && let Some(refusal) = replication.and_then(|hub| hub.refuse_changes()) {
            metrics.count_error(kind, refusal.code);
            return Err(refusal.into());
        }
        let request = metrics.request(kind);
        let _running = request.running.enter();
        let started = std::time::Instant::now();
        let result = match (action, view) {
            (Action::Write, view) => self.write(head, body, view.as_deref()).await,
            (Action::Query, view) => self.query(head, body, view.as_ref()).await,
            (Action::Prometheus, view) => self.receive(head, body, view.as_deref()).await,
            (Action::Promql(endpoint), view) => {
                self.ask_promql(head, body, endpoint, view.as_ref()).await
            }
            (Action::Health | Action::Ready, _) => unreachable!("answered before"),
        };
        // A primary confirms writes only while the voters still take it for the primary.
        let result = match result {
            Ok(_) if changes => match replication.and_then(|hub| hub.lease_refusal()) {
                Some(refusal) => Err(refusal.into()),
                None => result,
            },
            result => result,
        };
        request.duration.record(started.elapsed());
        if let Err(failure) = &result {
            metrics.count_error(kind, failure.refusal.code);
        }
        result
    }

    /// Returns what a request asks for, if it may, and the only metrics that its user may use, if there is a limit.
    async fn route(&self, head: &Parts) -> Result<(Action, Option<Arc<View>>), Failure> {
        self.check_origin(head)?;
        let path = head.uri.path();
        let route = find_route(path);
        // Nobody finds out what there is without a login.
        let (rights, view) = if route.as_ref().is_some_and(|route| route.right.is_none()) {
            (Rights::default(), None)
        } else {
            self.log_in(&head.headers).await?
        };
        let Some(route) = route else {
            if promql::has(path) {
                return Err(promql::unknown_path().into());
            }
            let paths = ROUTES.map(|route| route.path).join(", ");
            let message = format!("there is nothing at this path, only at {paths}");
            return Err(Refusal::new("UNKNOWN_COMMAND", message).into());
        };
        let mut methods = route.methods.split(", ");
        if !methods.any(|method| head.method.as_str() == method) {
            let message = format!("{path} only understands {}", route.methods);
            let refusal = Refusal::new("UNKNOWN_COMMAND", message);
            let mut failure = Failure::new(StatusCode::METHOD_NOT_ALLOWED, refusal);
            failure.header = Some((header::ALLOW, HeaderValue::from_static(route.methods)));
            return Err(failure);
        }
        if let Some(right) = route.right.filter(|right| !rights.has(*right)) {
            let refusal = right_needed(right);
            let user = self.known().as_ref().map(|(_, user)| Arc::clone(user));
            let client = self.client(user);
            self.services
                .monitor
                .audit
                .refuse(client, route.path, refusal.code);
            return Err(refusal.into());
        }
        Ok((route.action, view))
    }

    /// Refuses a request of a user that may only use some metrics, and records that.
    fn refuse_view(&self, head: &Parts, refusal: Refusal) -> Failure {
        let user = self.known().as_ref().map(|(_, user)| Arc::clone(user));
        let client = self.client(user);
        let audit = &self.services.monitor.audit;
        let path = find_route(head.uri.path()).map_or("HTTP", |route| route.path);
        audit.refuse(client, path, refusal.code);
        refusal.into()
    }

    /// Refuses a metric that a user may not use.
    fn refuse_metric(&self, head: &Parts, view: &View, metric: &str) -> Option<Failure> {
        let refused = !view.allows(metric);
        refused.then(|| self.refuse_view(head, metric_not_allowed(metric)))
    }

    /// Refuses what a web page makes the browser of its visitor send.
    fn check_origin(&self, head: &Parts) -> Result<(), Refusal> {
        let refuse = |message| Err(Refusal::new("FORBIDDEN_ORIGIN", message));
        if head.headers.contains_key(header::ORIGIN) {
            return refuse("web pages can't send requests to Nova");
        }
        if self.services.logins.is_some() || self.http.allow_any_host {
            return Ok(());
        }
        let hosts = head.headers.get_all(header::HOST).iter();
        let mut hosts = hosts.map(|host| host.to_str().unwrap_or_default());
        let is_fixed = hosts.all(is_fixed_host)
            && head
                .uri
                .authority()
                .is_none_or(|host| is_fixed_host(host.as_str()));
        if !is_fixed {
            return refuse(
                "without a password, requests have to use an IP address or localhost, and not another name",
            );
        }
        Ok(())
    }

    fn guest(&self) -> MutexGuard<'_, Option<Guest<'a>>> {
        self.guest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks who sends a request, if the server has a password, and returns what they may do, and the only metrics
    /// that they may use if there is a limit.
    async fn log_in(&self, headers: &HeaderMap) -> Result<(Rights, Option<Arc<View>>), Failure> {
        let header = headers.get(header::AUTHORIZATION);
        let Some(logins) = &self.services.logins else {
            if header.is_some() {
                let message = "the request has a password, but this server has none";
                return Err(Refusal::new("NO_PASSWORD_SET", message).into());
            }
            return Ok((Rights::ALL, None));
        };
        let Some(header) = header else {
            let message = "a password is needed, in the header `Authorization: Basic`";
            return Err(Refusal::new("NOAUTH", message).into());
        };
        let Some(login) = header.to_str().ok().and_then(parse_login) else {
            let message = "the header `Authorization` is malformed. Only `Basic` is supported";
            return Err(Refusal::new("NOAUTH", message).into());
        };
        let fingerprint = logins.fingerprint(&login);
        let known = self.known().as_ref().map(|(known, _)| *known);
        let is_known = known == Some(fingerprint);
        // The view is the one that the users file has now, for the account that the connection is counted for, so that
        // its limits and its metrics are of the same reading of that file.
        let view = |account: &Account| {
            // Only this connection takes it.
            let mut known = self.view.lock().unwrap_or_else(PoisonError::into_inner);
            let (stamp, view) = &mut *known;
            account.keep_view(&self.services.engine, stamp, view);
            view.clone()
        };
        // The user can be gone since then. Rights and account are of one reading of the users file.
        if let Some(entry) = logins.entry(fingerprint).filter(|_| is_known) {
            self.take_seat(&entry.account)?;
            return Ok((entry.rights, view(&entry.account)));
        }
        let entry = self.check_login(logins, &login).await?;
        self.take_seat(&entry.account)?;
        *self.known() = Some((fingerprint, login.user.as_str().into()));
        Ok((entry.rights, view(&entry.account)))
    }

    /// Says for the record who this is.
    fn client(&self, user: Option<Arc<str>>) -> Client {
        Client {
            user,
            address: Some(self.slot.address()),
        }
    }

    /// What the answers of the user of the last request that was allowed take, if it logged in.
    fn user_waiting(&self) -> Option<Arc<Unsent>> {
        let seat = self.seat.lock().unwrap_or_else(PoisonError::into_inner);
        seat.as_ref()
            .map(|seat| Arc::clone(seat.account().waiting()))
    }

    /// Counts the connection for this account, unless it is counted for that one already. Fails if the user has as
    /// many connections as it may.
    fn take_seat(&self, account: &Arc<Account>) -> Result<(), Refusal> {
        let mut seat = self.seat.lock().unwrap_or_else(PoisonError::into_inner);
        if seat
            .as_ref()
            .is_some_and(|seat| Arc::ptr_eq(seat.account(), account))
        {
            return Ok(());
        }
        match account.take_seat() {
            Ok(taken) => {
                *seat = Some(taken);
                Ok(())
            }
            Err(max) => {
                let refusal = user_connection_limit(account, max);
                let client = self.client(Some(account.name().into()));
                self.services
                    .monitor
                    .audit
                    .refuse(client, "LOGIN", refusal.code);
                Err(refusal)
            }
        }
    }

    fn known(&self) -> MutexGuard<'_, Option<(Fingerprint, Arc<str>)>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn check_login(
        &self,
        logins: &Logins,
        login: &nova_protocol::Login,
    ) -> Result<Entry, Failure> {
        let started = Instant::now();
        let result = logins.check(self.slot.origin(), login).await;
        let mut guest = self.guest();
        match result {
            Ok(entry) => {
                if guest.take().is_some() && !self.slot.leave_guests() {
                    self.is_evicted.store(true, Ordering::Relaxed);
                }
                Ok(entry)
            }
            Err(error) => {
                if let Some(guest) = &mut *guest {
                    guest.until += started.elapsed();
                }
                let refusal = match error {
                    LoginError::Wrong => {
                        Refusal::new("WRONGPASS", "the user or the password is wrong")
                    }
                    LoginError::TooMany => Refusal::new(
                        "TOO_MANY_ATTEMPTS",
                        "too many passwords from this address wait to be checked; try again later",
                    ),
                };
                let client = self.client(logins.existing_user(login));
                self.services
                    .monitor
                    .audit
                    .refuse(client, "LOGIN", refusal.code);
                let mut failure = Failure::from(refusal);
                let wrong = self.wrong_passwords.fetch_add(1, Ordering::Relaxed) + 1;
                failure.is_last |= wrong >= MAX_WRONG_PASSWORDS;
                Err(failure)
            }
        }
    }

    fn check(&self, result: Result<(), &'static str>, success: &str) -> Response<Answer> {
        match result {
            Ok(()) => self.response(StatusCode::OK, TEXT, success.to_owned()),
            Err(reason) => {
                let status = StatusCode::SERVICE_UNAVAILABLE;
                self.response(status, TEXT, format!("{reason}\n"))
            }
        }
    }

    /// Reads the body of a request.
    async fn read(
        &self,
        head: &Parts,
        body: &mut RequestBody,
        max_bytes: usize,
    ) -> Result<(String, Received), Failure> {
        let encoding = head.headers.get(header::CONTENT_ENCODING);
        if encoding.is_some_and(|encoding| !encoding.as_bytes().eq_ignore_ascii_case(b"identity")) {
            let message = "compressed requests are not supported";
            let refusal = Refusal::new("INVALID_ARGUMENT", message);
            return Err(Failure::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, refusal));
        }
        let wait = self.limits.query.timeout;
        let memory = &self.http.memory.bodies;
        let pressure = &self.services.monitor.pressure;
        let patience = pressure.stall_timeout(self.limits.client_idle_timeout);
        let received = body.read(max_bytes, memory, wait, patience, pressure);
        let mut received = received.await?;
        let text = String::from_utf8(std::mem::take(&mut received.bytes))
            .map_err(|_| Refusal::new("INVALID_TEXT", "the request is not valid UTF-8"))?;
        Ok((text, received))
    }

    async fn write(
        &self,
        head: &Parts,
        body: &mut RequestBody,
        view: Option<&View>,
    ) -> Result<Response<Answer>, Failure> {
        refuse_parameters(head)?;
        let (text, received) = self.read(head, body, self.http.max_body_bytes).await?;
        // No name of a metric starts like this.
        let is_json = text.trim_ascii_start().starts_with(['[', '{']);
        let known = Arc::clone(&self.http.known);
        let parse = move |text: &str| {
            if is_json {
                parse_json(text)
            } else {
                read_lines(text, Some(known))
            }
        };
        let bytes = memory_for(&text, is_json);
        let memory = &self.http.memory.points;
        let pressure = &self.services.monitor.pressure;
        let memory = memory.reserve(bytes, self.limits.query.timeout, pressure);
        let memory = memory.await?;
        // This goes on if the client leaves, and then still needs the memory.
        let parse = move || (parse(&text), memory);
        let (points, _memory) = if bytes <= MAX_BYTES_AT_ONCE {
            parse()
        } else {
            task::spawn_blocking(parse)
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
        };
        // The text is gone.
        drop(received);
        let points = points.map_err(|Malformed { refusal, line }| {
            let mut failure = Failure::from(refusal);
            failure.line = Some(line);
            failure
        })?;
        // As a batch, they are refused together.
        if let Some(view) = view
            && let Some(metric) = points.metrics().find(|metric| !view.allows(metric))
        {
            return Err(self.refuse_view(head, metric_not_allowed(metric)));
        }
        let writer = Writer::new(self.services);
        let Outcome {
            stored,
            limit,
            failure,
        } = writer.store(&mut points.stored()).await;
        if let Some(refusal) = failure.or(limit) {
            let mut failure = Failure::from(users::as_seen_with(refusal, view));
            failure.points = Some(stored);
            return Err(failure);
        }
        Ok(self.response(StatusCode::OK, JSON, json::write_stored(stored)))
    }

    async fn query(
        &self,
        head: &Parts,
        body: &mut RequestBody,
        view: Option<&Arc<View>>,
    ) -> Result<Response<Answer>, Failure> {
        let max_bytes = self.limits.max_request_bytes;
        let (text, received) = if head.method == Method::GET {
            (read_query(head.uri.query().unwrap_or_default())?, None)
        } else {
            refuse_parameters(head)?;
            let (text, received) = self.read(head, body, max_bytes).await?;
            (text, Some(received))
        };
        if text.trim_ascii().len() > max_bytes {
            return Err(too_large(max_bytes));
        }
        if text.trim_ascii().contains(['\n', '\r']) {
            let message = "a query has to be on one line";
            return Err(Refusal::new("INVALID_ARGUMENT", message).into());
        }
        let now = now();
        let read = move |text: &str| parse_query(text.trim_ascii(), now).map_err(Refusal::from);
        // What is wrong is said at once, but only the text is kept until it is this query's turn.
        let command = read(&text)?;
        if let Some(view) = view
            && let Some(failure) = self.refuse_metric(head, view, command.selector.metric.as_str())
        {
            return Err(failure);
        }
        validate(command)?;
        let read = move || {
            let query = read(&text).and_then(validate);
            // Once the text is gone, its memory is free for others.
            drop(text);
            drop(received);
            query
        };
        let user = self.user_waiting();
        let queries = self.services.queries.for_user(user.as_ref(), view);
        let answered = queries
            .answer_later(read, JSON_POINT_BYTES, |result, _| {
                json::write_result(&result.series, &result.incomplete)
            })
            .await;
        let Answered { answer, room } = answered.map_err(Failure::from_answer)?;
        Ok(json_response(answer, room, self.progress.clone()))
    }
}

/// Returns an answer in JSON, with the memory that is taken for it until the client has it.
fn json_response(answer: String, room: Held, progress: Arc<Progress>) -> Response<Answer> {
    let answer = Answer::new(answer, Some(room), progress);
    let mut response = Response::new(answer);
    response.headers_mut().insert(header::CONTENT_TYPE, JSON);
    response
}

/// Returns the text of a query from the parameters of an address.
fn read_query(parameters: &str) -> Result<String, Refusal> {
    let refuse = |message| Err(Refusal::new("INVALID_ARGUMENT", message));
    let Some(parameters) = text::parse_parameters(parameters) else {
        return refuse("the parameters in the address are malformed");
    };
    match parameters.as_slice() {
        [(name, query)] if name == "q" => Ok(query.clone()),
        _ => refuse("a query needs the parameter `q`, and no other"),
    }
}

/// Fails if there are parameters where none belong, because someone expects something from them.
fn refuse_parameters(head: &Parts) -> Result<(), Refusal> {
    if head.uri.query().is_none_or(str::is_empty) {
        return Ok(());
    }
    let message = "this path doesn't take parameters in the address when it is used with POST";
    Err(Refusal::new("INVALID_ARGUMENT", message))
}

#[cfg(test)]
mod tests {
    use std::{future, net::SocketAddr, sync::Arc, time::Duration};

    use hyper::StatusCode;
    use nova_engine::Engine;
    use tempfile::{TempDir, tempdir};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        time::{Instant, sleep, timeout},
    };

    use super::{
        Reader, STATUSES,
        body::MAX_BODIES_BYTES,
        prometheus::write::{Message, series},
        status,
    };
    use crate::{
        Access, Addresses, HttpAddress, Monitor, ServerLimits, SharedEngine, Users, serve,
        users::Right,
    };

    /// Documented codes that mean that something is wrong in the server.
    const PROBLEMS: [&str; 5] = [
        "CORRUPT",
        "INCOMPLETE",
        "IO",
        "HTTP_NOT_SUPPORTED",
        "TLS_NOT_SUPPORTED",
    ];

    #[test]
    fn every_documented_code_has_a_status() {
        let documentation = include_str!("../../../../docs/COMMANDS.md");
        let (_, table) = documentation.split_once("| Code | Meaning |\n").unwrap();
        let rows = table.lines().take_while(|line| line.starts_with('|'));
        let cells = rows.filter_map(|row| row.split('|').nth(1));
        // Every second part is between two of these marks.
        let documented: Vec<_> = cells
            .flat_map(|cell| cell.split('`').skip(1).step_by(2))
            .collect();
        assert!(documented.len() > 30, "{documented:?}");
        for code in &documented {
            let is_problem = status(code, Reader::Query) == StatusCode::INTERNAL_SERVER_ERROR;
            assert_eq!(is_problem, PROBLEMS.contains(code), "{code} needs a status");
        }
        let known = STATUSES.iter().flat_map(|(_, codes)| codes.iter());
        for code in known.chain(&PROBLEMS) {
            assert!(documented.contains(code), "{code} is not documented");
        }
    }

    struct Server {
        address: SocketAddr,
        engine: SharedEngine,
        monitor: Arc<Monitor>,
        _directory: TempDir,
    }

    impl Server {
        async fn start() -> Self {
            Self::start_with(ServerLimits::default()).await
        }

        /// All bodies together can take 8 MiB.
        async fn start_with(limits: ServerLimits) -> Self {
            Self::start_for(limits, Access::new(&Users::default()).unwrap()).await
        }

        /// Does the same with these users.
        async fn start_for(limits: ServerLimits, access: Access) -> Self {
            let directory = tempdir().unwrap();
            let engine = Arc::new(Engine::open(directory.path()).unwrap());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let http = HttpAddress {
                listener,
                certificate: None,
                max_body_bytes: 4 * 1024 * 1024,
                allow_any_host: false,
            };
            let limits = ServerLimits {
                max_waiting_bytes: 3 * MAX_BODIES_BYTES,
                ..limits
            };
            let monitor = Arc::new(Monitor::default());
            let addresses = Addresses {
                plain: Some(TcpListener::bind("127.0.0.1:0").await.unwrap()),
                http: Some(http),
                ..Addresses::default()
            };
            tokio::spawn(serve(
                addresses,
                Arc::clone(&engine),
                limits,
                access,
                Arc::clone(&monitor),
                future::pending(),
            ));
            Self {
                address,
                engine,
                monitor,
                _directory: directory,
            }
        }

        /// Sends a point for each of some series, and nothing else on this connection.
        async fn send(&self, name: &str, series: usize) -> TcpStream {
            let lines = (0..series).map(|number| format!("{name}{{n=\"{number}\"}} 1 1\n"));
            let body: String = lines.collect();
            let length = body.len();
            let request = format!(
                "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Length: {length}\r\n\r\n{body}"
            );
            let mut stream = TcpStream::connect(self.address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            stream
        }

        async fn write(&self, name: &str, series: usize) -> (String, Duration) {
            let started = Instant::now();
            let mut stream = self.send(name, series).await;
            rest(&mut stream, started).await
        }
    }

    /// Returns everything that arrives until the connection ends, and how long that took.
    async fn rest(stream: &mut TcpStream, started: Instant) -> (String, Duration) {
        let mut answer = Vec::new();
        // It can end with an error if the server didn't read everything.
        let _ = timeout(Duration::from_secs(20), stream.read_to_end(&mut answer))
            .await
            .expect("an end in time");
        let answer = String::from_utf8(answer).unwrap();
        (answer, started.elapsed())
    }

    /// In tests, a head and a body have one second instead of ten.
    #[tokio::test]
    async fn slow_clients_are_closed() {
        let server = Server::start().await;
        let expected = 900..4_000;

        // The whole head has to arrive in time, however regularly a part of it does.
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let started = Instant::now();
        let start = "GET /health HTTP/1.1\r\nHost: localhost\r\nX: ";
        stream.write_all(start.as_bytes()).await.unwrap();
        let (mut reader, mut writer) = stream.split();
        let mut answer = [0; 1024];
        let read = async {
            let read = timeout(Duration::from_secs(20), reader.read(&mut answer));
            read.await.expect("an answer in time").unwrap()
        };
        let write = async {
            while writer.write_all(b"x").await.is_ok() {
                sleep(Duration::from_millis(50)).await;
            }
            future::pending::<()>().await;
        };
        let read = tokio::select! {
            read = read => read,
            () = write => 0,
        };
        let answer = String::from_utf8_lossy(&answer[..read]);
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        assert!(expected.contains(&started.elapsed().as_millis()));

        // So does a body.
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let started = Instant::now();
        let start =
            "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\ncpu 1 1\n";
        stream.write_all(start.as_bytes()).await.unwrap();
        let (answer, time) = rest(&mut stream, started).await;
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        assert!(answer.contains("\"code\":\"TIMEOUT\""), "{answer}");
        assert!(expected.contains(&time.as_millis()), "{time:?}");
        assert_eq!(server.engine.series_count(), 0);

        // There is no such limit between requests.
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        let request = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n";
        for _ in 0..2 {
            stream.write_all(request).await.unwrap();
            let mut answer = [0; 1024];
            let read = timeout(Duration::from_secs(20), stream.read(&mut answer));
            let read = read.await.expect("an answer in time").unwrap();
            assert!(answer[..read].starts_with(b"HTTP/1.1 200 "));
            sleep(Duration::from_millis(1_500)).await;
        }
    }

    /// What requests hold now, for their bodies and points.
    fn reserved(server: &Server) -> usize {
        let clients = server.monitor.clients();
        let requests = clients.and_then(|clients| clients.requests);
        requests.map_or(0, |all| all.bodies.used() + all.points.used())
    }

    /// In tests, all bodies together can take 8 MiB. Each takes all that it says it has once some of it has arrived.
    #[tokio::test]
    async fn bodies_wait_for_memory() {
        let server = Server::start().await;
        let head = "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4194304\r\n\r\n";
        let start = head.to_owned() + &"x".repeat(64 * 1024 + 1);
        let started = Instant::now();
        let mut slow = Vec::new();
        for _ in 0..2 {
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            stream.write_all(start.as_bytes()).await.unwrap();
            slow.push(stream);
        }
        sleep(Duration::from_millis(300)).await;
        assert_eq!(reserved(&server), 8 * 1024 * 1024);
        // This waits until one of the others is too slow.
        let (answer, _) = server.write("a", 10).await;
        assert!(answer.ends_with("{\"points\":10}\n"), "{answer}");
        assert!(started.elapsed() > Duration::from_millis(900));
        for mut stream in slow {
            let (answer, _) = rest(&mut stream, started).await;
            assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        }
        assert_eq!(reserved(&server), 0);
        let metrics = server.monitor.exposition();
        for line in [
            "nova_http_body_limit_bytes{part=\"bodies\"} 8388608",
            "nova_http_bodies_without_room_total{part=\"bodies\"} 1",
            "nova_http_bodies_without_room_total{part=\"points\"} 0",
            "nova_http_bodies_refused_total{part=\"bodies\"} 0",
        ] {
            assert!(
                metrics.contains(&format!("\n{line}\n")),
                "{line}: {metrics}"
            );
        }
    }

    /// Nothing is read from a client while its body waits for room, so that time counts neither as its own nor as time
    /// in which it held memory that others need.
    #[tokio::test]
    async fn a_body_gets_back_the_time_it_waited_for_memory() {
        const FIRST: usize = 64 * 1024;
        let limits = ServerLimits {
            client_idle_timeout: Duration::from_secs(1),
            ..ServerLimits::default()
        };
        let server = Server::start_with(limits).await;
        // Once it answers, its memory for requests is there.
        server.write("first", 1).await;
        let clients = server.monitor.clients().unwrap();
        let bodies = clients.requests.unwrap().bodies.clone();
        let reserve = async |bytes| {
            let room = bodies.reserve(bytes, Duration::from_secs(1), &server.monitor.pressure);
            room.await.ok().expect("room")
        };
        let first = reserve(FIRST).await;
        let others = reserve(MAX_BODIES_BYTES - 2 * FIRST).await;

        let body = "cpu 1 1\n".repeat(FIRST / 8 + 2);
        let head = format!(
            "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n",
            body.len()
        );
        let started = Instant::now();
        let mut stream = TcpStream::connect(server.address).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        // In small parts, since each gives it more time. All of it has less than five seconds.
        let (most, last) = body.split_at(body.len() - 1);
        for part in most.as_bytes().chunks(4 * 1024) {
            stream.write_all(part).await.unwrap();
            sleep(Duration::from_millis(5)).await;
        }
        // Another one needs memory as well, also after the first got its room.
        let mut next = server.send("next", 10_000).await;
        sleep(Duration::from_millis(5_300).saturating_sub(started.elapsed())).await;
        assert_eq!(reserved(&server), MAX_BODIES_BYTES);
        drop(first);
        sleep(Duration::from_millis(300)).await;
        stream.write_all(last.as_bytes()).await.unwrap();
        let (answer, _) = rest(&mut stream, started).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        drop(others);
        let (answer, _) = rest(&mut next, started).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    }

    /// A request of Prometheus with one sample for each of 2,000 series, as it sends them by default.
    fn full_request(sender: usize) -> Vec<u8> {
        let (sender, text) = (sender.to_string(), "x".repeat(250));
        let names: Vec<_> = (0..2_000).map(|number| number.to_string()).collect();
        let all = names.iter().map(|name| {
            let labels = [("n", name.as_str()), ("sender", &sender), ("text", &text)];
            series("full", &labels, vec![(1, 1.0)])
        });
        let message = Message(all.collect()).encode();
        // The size, seven bits at a time, and then pieces that aren't compressed.
        let mut body = Vec::new();
        let mut size = message.len();
        while size >= 0x80 {
            body.push(size.to_le_bytes()[0] | 0x80);
            size >>= 7;
        }
        body.push(size.to_le_bytes()[0]);
        for piece in message.chunks(1 << 16) {
            body.push(61 << 2);
            body.extend(u16::try_from(piece.len() - 1).unwrap().to_le_bytes());
            body.extend_from_slice(piece);
        }
        let head = format!(
            "POST /prometheus/api/v1/write HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/x-protobuf\r\nContent-Encoding: snappy\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        [head.as_bytes(), &body].concat()
    }

    /// Prometheus would lose data for good if they were refused as too large.
    #[tokio::test]
    async fn full_requests_wait_while_memory_is_short() {
        const SENDERS: usize = 8;
        let server = Server::start().await;
        server.monitor.pressure.fix_level(2);
        let started = Instant::now();
        let mut streams = Vec::new();
        for sender in 0..SENDERS {
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            let request = full_request(sender);
            assert!(request.len() > 512 * 1024, "{}", request.len());
            streams.push(tokio::spawn(async move {
                stream.write_all(&request).await.unwrap();
                rest(&mut stream, started).await.0
            }));
        }
        let mut most = 0;
        while !streams.iter().all(tokio::task::JoinHandle::is_finished) {
            most = most.max(reserved(&server));
            sleep(Duration::from_millis(1)).await;
        }
        for stream in streams {
            let answer = stream.await.unwrap();
            assert!(answer.starts_with("HTTP/1.1 204 "), "{answer}");
        }
        assert_eq!(server.engine.series_count(), SENDERS * 2_000);
        // A quarter of all.
        assert!((1..=2 * 1024 * 1024).contains(&most), "{most}");
    }

    /// Queries that wait for their turn hold their text, and nothing that isn't counted.
    #[tokio::test]
    async fn the_text_of_a_query_counts_until_it_is_its_turn() {
        const QUERIES: usize = 20;
        let limits = ServerLimits {
            max_concurrent_queries: Some(1),
            ..ServerLimits::default()
        };
        let server = Server::start_with(limits).await;
        server.write("cpu", 1).await;
        let turns = Arc::clone(server.monitor.turns.get().unwrap());
        let turn = turns.acquire().await.unwrap();

        let started = Instant::now();
        let mut streams = Vec::new();
        let mut sent = 0;
        for number in 0..QUERIES {
            let text = format!("cpu{{{}n}} 0 10", "n,".repeat(1_000 * (number + 1)));
            sent += text.len();
            let head = "POST /v1/query HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n";
            // Also those that don't say how long they are.
            let request = if number % 2 == 0 {
                format!("{head}Content-Length: {}\r\n\r\n{text}", text.len())
            } else {
                let length = text.len();
                format!("{head}Transfer-Encoding: chunked\r\n\r\n{length:x}\r\n{text}\r\n0\r\n\r\n")
            };
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            streams.push(stream);
        }
        let held = || reserved(&server);
        let is_counted = async {
            while held() != sent {
                sleep(Duration::from_millis(1)).await;
            }
        };
        let is_counted = timeout(Duration::from_secs(20), is_counted).await;
        assert!(is_counted.is_ok(), "{} of {sent}", held());
        // It stays like that for as long as they wait.
        sleep(Duration::from_millis(100)).await;
        assert_eq!(held(), sent);

        // A mistake is answered without a turn.
        let mut wrong = TcpStream::connect(server.address).await.unwrap();
        let request = "POST /v1/query HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                       Content-Length: 8\r\n\r\ncpu 10 0";
        wrong.write_all(request.as_bytes()).await.unwrap();
        let (answer, _) = rest(&mut wrong, started).await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");

        drop(turn);
        for mut stream in streams {
            let (answer, _) = rest(&mut stream, started).await;
            assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
            assert!(answer.contains("[1,1"), "{answer}");
        }
        assert_eq!(held(), 0);
    }

    /// A query of a user that may only use some metrics keeps the metrics with which it arrived while it waits for its
    /// turn, in both of its readings, also if the users file is read again with others meanwhile. The next one has the
    /// new ones.
    #[tokio::test]
    async fn a_query_that_waits_keeps_the_metrics_with_which_it_arrived() {
        const ADMIN: &str = "Authorization: Basic YWRtaW46dGhlLXBhc3N3b3JkLW9mLWFkbWlu\r\n";
        const TEAM: &str = "Authorization: Basic dGVhbTp0aGUtcGFzc3dvcmQtb2YtdGVhbQ==\r\n";
        let directory = tempdir().unwrap();
        let users = |team: &str| {
            let user = |name: &str, rights: &[Right], settings: &str| {
                let password = crate::Password::new(format!("the-password-of-{name}")).unwrap();
                crate::users::describe_user(name, rights, &password).unwrap() + settings
            };
            let file = directory.path().join("users.toml");
            let all = [Right::Read, Right::Write, Right::Admin];
            let text = user("admin", &all, "") + &user("team", &[Right::Read], team);
            std::fs::write(&file, text).unwrap();
            Users::new(None).with_file(&file).unwrap()
        };
        let access = Access::new(&users("metrics = [\"team_*\"]\n")).unwrap();
        let limits = ServerLimits {
            max_concurrent_queries: Some(1),
            ..ServerLimits::default()
        };
        let server = Server::start_for(limits, access.clone()).await;
        let started = Instant::now();
        let ask = async |path: &str, login: &str, body: &str| {
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{login}\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            stream
        };
        let (written, _) = rest(
            &mut ask("/v1/write", ADMIN, "team_cpu 1 1\n").await,
            started,
        )
        .await;
        assert!(written.starts_with("HTTP/1.1 200 "), "{written}");
        let turns = Arc::clone(server.monitor.turns.get().unwrap());
        let turn = turns.acquire().await.unwrap();
        let (text, form) = ("team_cpu 0 10", "query=team_cpu&time=0.005");
        let query = ask("/v1/query", TEAM, text).await;
        let promql = ask("/prometheus/api/v1/query", TEAM, form).await;
        // Both wait for the turn, with their text.
        let waiting = async {
            while reserved(&server) < text.len() + form.len() {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(Duration::from_secs(20), waiting).await.unwrap();
        access.replace(&users("metrics = [\"other_*\"]\n")).unwrap();
        drop(turn);
        for (mut stream, expected) in [(query, "[1,1"), (promql, "\"1\"")] {
            let (answer, _) = rest(&mut stream, started).await;
            assert!(
                answer.starts_with("HTTP/1.1 200 ") && answer.contains(expected),
                "{answer}"
            );
        }
        let (answer, _) = rest(&mut ask("/v1/query", TEAM, "team_cpu 0 10").await, started).await;
        assert!(answer.contains("NOPERM"), "{answer}");
    }

    /// Requests for Prometheus wait with the text of their parameters, however wide or deep these are. What is made of
    /// the text counts as well, which for many short parameters is many times as much.
    #[tokio::test]
    async fn parameters_for_prometheus_count_until_it_is_their_turn() {
        let limits = ServerLimits {
            max_concurrent_queries: Some(1),
            ..ServerLimits::default()
        };
        let server = Server::start_with(limits).await;
        server.write("cpu", 1).await;
        let turns = Arc::clone(server.monitor.turns.get().unwrap());
        let turn = turns.acquire().await.unwrap();
        let started = Instant::now();
        let ask = async |path: &str, form: &str| {
            let mut stream = TcpStream::connect(server.address).await.unwrap();
            let request = format!(
                "POST /prometheus/api/v1/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
                form.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            stream
        };
        let nested = |depth: usize| {
            let (open, close) = ("(".repeat(depth), ")".repeat(depth));
            format!("time=1&query={open}cpu{close}")
        };
        let forms = [
            ("labels", "match[]=cpu&".repeat(5_000), "200"),
            (
                "query",
                format!("time=1&query=cpu{}", "%2Bcpu".repeat(20)),
                "200",
            ),
            ("query", nested(64), "200"),
            ("query", nested(65), "400"),
        ];
        let mut streams = Vec::new();
        for (path, form, _) in &forms {
            streams.push(ask(path, form).await);
        }
        let sent = forms
            .iter()
            .map(|(_, form, _)| form.len() + super::text::parsed_bytes(form));
        let sent: usize = sent.sum();
        let held = || reserved(&server);
        let is_counted = async {
            while held() != sent {
                sleep(Duration::from_millis(1)).await;
            }
        };
        let is_counted = timeout(Duration::from_secs(20), is_counted).await;
        assert!(is_counted.is_ok(), "{} of {sent}", held());

        // A mistake in the parameters is answered without a turn.
        let mut wrong = ask("query", "time=never&query=cpu").await;
        let (answer, _) = rest(&mut wrong, started).await;
        assert!(answer.starts_with("HTTP/1.1 400 "), "{answer}");

        drop(turn);
        for (mut stream, (_, _, status)) in streams.into_iter().zip(&forms) {
            let (answer, _) = rest(&mut stream, started).await;
            assert!(
                answer.starts_with(&format!("HTTP/1.1 {status} ")),
                "{answer}"
            );
        }
        assert_eq!(held(), 0);
    }

    #[tokio::test]
    async fn a_request_that_waits_too_long_can_come_again() {
        let mut limits = ServerLimits::default();
        limits.query.timeout = Duration::from_millis(300);
        let server = Server::start_with(limits).await;
        server.monitor.pressure.fix_level(2);
        // More than there is now, so nothing else has room until this is too slow.
        let head = "POST /v1/write HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4194304\r\n\r\n";
        let start = head.to_owned() + &"x".repeat(64 * 1024 + 1);
        let mut slow = TcpStream::connect(server.address).await.unwrap();
        slow.write_all(start.as_bytes()).await.unwrap();
        sleep(Duration::from_millis(100)).await;
        let (answer, time) = server.write("a", 1).await;
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
        assert!(answer.contains("retry-after: 1\r\n"), "{answer}");
        assert!(answer.contains("\"code\":\"MEMORY_LIMIT\""), "{answer}");
        assert!((290..800).contains(&time.as_millis()), "{time:?}");
        let text = server.monitor.describe();
        let line = "\nhttp_bodies: 4194304 bytes of 2097152 for bodies, 1 found no room, 1 given up, 0 bytes of ";
        assert!(text.contains(line), "{text}");
        let (answer, _) = rest(&mut slow, Instant::now()).await;
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        let (answer, _) = server.write("a", 1).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
    }
}
