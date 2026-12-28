//! A client for [Nova](https://github.com/adelekecode/Nova), a time-series database.
//!
//! ```no_run
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use nova_client::{Client, Operation, Point};
//!
//! let client = Client::connect("127.0.0.1:7422").await?;
//! let series = r#"cpu{host="web-01"}"#.parse()?;
//! client.write(&series, Point::new(1_000, 0.5)).await?;
//!
//! let points = client.range(&series, 0..=2_000).await?;
//! let newest = client.query(&"cpu".parse()?, 0..=2_000, Operation::Last(1)).await?;
//! # Ok(())
//! # }
//! ```
//!
//! Timestamps are in milliseconds since 1970.
//!
//! # Connections
//!
//! A [`Client`] keeps its connections open and uses them again. Clones share them, so a program needs only
//! one client for each server. Every request has a connection for itself until it is answered.
//! [`Options`] sets how many there can be, and how long to wait.
//!
//! Any request can be given up by dropping its future, for example with `tokio::time::timeout`. This closes
//! its connection. A write that was sent may still be stored.
//!
//! # Many points
//!
//! | | Use it for | The result says |
//! | --- | --- | --- |
//! | [`Client::write`] | Single points | Whether this point is stored |
//! | [`Client::write_many`] | Points that are there already | Whether all of them are stored |
//! | [`Client::write_batch`] | Points that belong together, up to a limit | Whether all or none of them are stored |
//! | [`Writer`] | Points that arrive one by one | With each [`flush`](Writer::flush), whether all are stored |
//!
//! [`Client::write_many`] and [`Writer`] divide points into batches that the server accepts. The server stores
//! each batch completely or not at all, but this doesn't hold for several batches.
//!
//! # Failures
//!
//! A client connects again by itself when the server was restarted. What happens to a request depends on
//! what the server may have done with it:
//!
//! | What failed | Reads | Writes |
//! | --- | --- | --- |
//! | No connection could be opened | Repeated | Repeated |
//! | The server closed the connection because it needed the place, and says that it did not read the request | Repeated | Repeated |
//! | The connection was lost before the answer arrived | Repeated | [`Error::Lost`], or repeated with [`Options::repeat_writes`] |
//! | No answer arrived in time | [`Error::Timeout`] | [`Error::Timeout`] |
//! | The server isn't the primary: `READ_ONLY` or `REPLACED` | [`Error::Refused`] | Repeated for up to 10 seconds |
//! | The server can't confirm that it is still the primary: `NO_MAJORITY` | [`Error::Refused`] | [`Error::Refused`], or repeated for up to 10 seconds with [`Options::repeat_writes`] |
//! | The server refused the request, or the password | [`Error::Refused`] | [`Error::Refused`] |
//!
//! Requests without an answer in time aren't repeated, because the server may still be busy with the first
//! one. Changes of how long points are kept are never repeated once they were sent. [`Options::reconnect`] can
//! turn all repetitions off, and so can 0 [`Options::retries`]. [`Error::is_uncertain`] tells whether a failed
//! write may have been stored, which is the case after `NO_MAJORITY`.
//!
//! Replication and automatic failover in Nova are still being worked on, so don't rely on them yet. After one of
//! their refusals, the connection is closed, and a write is repeated on a new one, with pauses that grow to a
//! second. Choosing another primary takes about 5 seconds, so an address that always leads to the primary, such
//! as a name or a load balancer that asks the servers' `/ready?role=primary`, then reaches the new one. Other
//! failures keep their own number of [retries](Options::retries).
//!
//! # Older servers
//!
//! A server that is older than this library may not know every request. The error is
//! [`Error::MissingFeature`] then, which says what is missing. [`Client::hello`] tells before.
//!
//! # Security
//!
//! [`Options::password`] logs in to a server that has one. **Connections are only encrypted with the feature `tls` and
//! `Options::encryption`,** which takes an `Encryption` that says which servers to trust. Without it, others in the same
//! network can read the password and the data, so use such connections only in a network that you trust.

mod batch;
mod connection;
#[cfg(feature = "tls")]
mod encryption;
mod error;
mod options;
mod pool;
mod requests;
mod writer;

use std::{
    borrow::Borrow,
    fmt,
    io::{self, ErrorKind},
    ops::RangeInclusive,
    sync::Arc,
    time::{Duration, Instant},
};

use nova_protocol::{Command, QueryCommand, RetentionCommand, parse_result, parse_retention_list};
use tokio::time::sleep;

pub use batch::Batch;
pub use connection::Switched;
#[cfg(feature = "tls")]
pub use encryption::Encryption;
pub use error::Error;
pub use nova_protocol::{Feature, Hello, MAX_INCOMPLETE, QueryAnswer, RetentionList};
pub use nova_query::{Aggregation, Function, Incomplete, Operation, SeriesResult, TimeRange};
pub use nova_types::{
    LabelMatcher, LabelSet, MatchKind, MetricName, Point, Retention, Selector, SeriesKey,
};
pub use options::Options;
pub use writer::Writer;

use connection::{Connection, Interrupted, UNKNOWN_COMMAND};
use pool::Pool;
use requests::{EncodedPoint, Requests};

/// Most requests that are sent before their answers are read. This limits memory, and what has to be sent
/// again after a lost connection.
const MAX_REQUESTS_AHEAD: usize = 64;
/// How long to wait before the first repetition.
const FIRST_PAUSE: Duration = Duration::from_millis(100);
/// How long writes are repeated while servers answer that they aren't the primary, or can't be sure that they
/// still are. Another server takes over in about 5 seconds.
const FAILOVER_WAIT: Duration = Duration::from_secs(10);
/// The longest pause between such repetitions.
const MAX_FAILOVER_PAUSE: Duration = Duration::from_secs(1);

/// A connection pool for one Nova server. Clones share it.
#[derive(Clone)]
pub struct Client(Arc<Inner>);

struct Inner {
    options: Options,
    pool: Pool,
}

/// What can happen if a request is carried out twice.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Effect {
    /// Nothing.
    Read,
    /// Nothing, unless something else changed the same points in between.
    Write,
    /// Anything.
    Other,
}

impl Client {
    /// Connects to a server at `host:port`, with default [`Options`]. If that fails, it is
    /// [tried again](Options::retries) like any request.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Connect`] if the server can't be reached, has no place for another connection, or
    /// is not Nova.
    pub async fn connect(address: impl Into<String>) -> Result<Self, Error> {
        Options::new(address).connect().await
    }

    pub(crate) async fn with_options(options: Options) -> Result<Self, Error> {
        let pool = Pool::new(options.max_connections);
        let client = Self(Arc::new(Inner { options, pool }));
        client.ping().await?;
        Ok(client)
    }

    pub(crate) fn options(&self) -> &Options {
        &self.0.options
    }

    /// Checks that the server answers.
    ///
    /// # Errors
    ///
    /// Returns an error if it doesn't.
    pub async fn ping(&self) -> Result<(), Error> {
        let request = self.command("PING", &Command::Ping)?;
        let answer = self.ask(&request, Effect::Read).await?;
        expect(&answer, "PONG")
    }

    /// Returns which version of Nova the server has and what it can do, or `None` if it is older than this question.
    ///
    /// ```no_run
    /// # async fn example(client: nova_client::Client) -> Result<(), nova_client::Error> {
    /// use nova_client::Feature;
    ///
    /// let hello = client.hello().await?;
    /// let has_rollups = hello.is_some_and(|hello| hello.has(Feature::Rollups));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Every connection asks when it is opened, so this can change after a restart of the server.
    ///
    /// # Errors
    ///
    /// Returns an error if the server can't be reached.
    pub async fn hello(&self) -> Result<Option<Hello>, Error> {
        // This connects again if necessary, and leaves an open connection behind.
        self.ping().await?;
        let mut lease = self.0.pool.take(self.options()).await?;
        let hello = lease.connection().hello.clone();
        lease.give_back(self.options());
        Ok(hello)
    }

    /// Writes one point. A point of the same series with the same timestamp is replaced.
    ///
    /// # Errors
    ///
    /// Returns an error if the server did not confirm that the point is stored.
    /// [The documentation of this crate](crate#failures) says when it may be stored anyway.
    pub async fn write(&self, series: &SeriesKey, point: Point) -> Result<(), Error> {
        let point = EncodedPoint::new(series, &point);
        self.send_writes(&Requests::write(&point, self.options().max_request_bytes)?)
            .await
    }

    /// Writes points of any series, in as many batches as necessary. If several have the same series and
    /// timestamp, the last one counts.
    ///
    /// ```no_run
    /// # async fn example(client: nova_client::Client) -> Result<(), Box<dyn std::error::Error>> {
    /// use nova_client::Point;
    ///
    /// let series = "temperature".parse()?;
    /// let points = (0..100_000).map(|second| (&series, Point::new(second * 1000, 21.5)));
    /// client.write_many(points).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the first error. **Any part of the points may be stored then**, whatever the error is.
    /// Writing all of them again is harmless under [the same condition](Options::repeat_writes) as
    /// repeating a write.
    pub async fn write_many<S: Borrow<SeriesKey>>(
        &self,
        points: impl IntoIterator<Item = (S, Point)>,
    ) -> Result<(), Error> {
        let mut requests = Requests::new(self.options().max_request_bytes);
        let mut encoded = EncodedPoint::default();
        for (series, point) in points {
            encoded.set(series.borrow(), &point);
            if requests.len() >= MAX_REQUESTS_AHEAD && !requests.has_room_for(&encoded) {
                self.send_writes(&requests).await?;
                requests.clear();
            }
            requests.add(&encoded)?;
        }
        if requests.is_empty() {
            return Ok(());
        }
        self.send_writes(&requests).await
    }

    /// Starts an empty [`Batch`] for this server.
    #[must_use]
    pub fn batch(&self) -> Batch {
        Batch::new(self.options().max_request_bytes)
    }

    /// Writes the points of a batch. The server stores all of them or none. If several have the same series
    /// and timestamp, the last one counts. An empty batch changes nothing.
    ///
    /// ```no_run
    /// # async fn example(client: nova_client::Client) -> Result<(), Box<dyn std::error::Error>> {
    /// use nova_client::Point;
    ///
    /// // Nobody ever sees only one of these.
    /// let mut batch = client.batch();
    /// batch.add(&r#"balance{account="1"}"#.parse()?, Point::new(1_000, 50.0))?;
    /// batch.add(&r#"balance{account="2"}"#.parse()?, Point::new(1_000, 150.0))?;
    /// client.write_batch(&batch).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the server did not confirm that the points are stored.
    /// [The documentation of this crate](crate#failures) says when they may be stored anyway.
    pub async fn write_batch(&self, batch: &Batch) -> Result<(), Error> {
        if batch.requests().is_empty() {
            return Ok(());
        }
        self.send_writes(batch.requests()).await
    }

    /// Starts to collect points and write them in batches. This needs a Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics if it is called outside of a Tokio runtime.
    #[must_use]
    pub fn writer(&self) -> Writer {
        Writer::start(self.clone())
    }

    /// Reads the points of one series whose timestamps are in a range, with the oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error if the range ends before it starts, or the server can't be reached.
    pub async fn range(
        &self,
        series: &SeriesKey,
        timestamps: RangeInclusive<i64>,
    ) -> Result<Vec<Point>, Error> {
        let (start, end) = timestamps.into_inner();
        let command = Command::Range {
            series: series.clone(),
            start,
            end,
        };
        let request = self.command(&format!("RANGE {series} {start} {end}"), &command)?;
        let answer = self.ask(&request, Effect::Read).await?;
        parse_points(&answer).ok_or_else(|| Error::unexpected(&answer))
    }

    /// Reads or aggregates every series that matches a selector. Iterating over the answer gives its series.
    ///
    /// If points that the answer needs can't be read on the server, it comes without them, and
    /// [`QueryAnswer::incomplete`] says for which series and times. A server can be set to refuse such queries with
    /// the error `INCOMPLETE` instead.
    ///
    /// ```no_run
    /// # async fn example(client: nova_client::Client) -> Result<(), Box<dyn std::error::Error>> {
    /// use nova_client::{Aggregation, Function, Operation};
    ///
    /// // The average of each region per minute.
    /// let operation = Operation::Aggregate(Aggregation {
    ///     function: Function::Avg,
    ///     bucket_width: Some(60_000),
    ///     group_by: Some(vec!["region".to_owned()]),
    /// });
    /// let selector = r#"cpu{host=~"web-.*"}"#.parse()?;
    /// for series in client.query(&selector, 0..=3_600_000, operation).await? {
    ///     println!("{} has {} values", series.key, series.points.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error if the query is invalid or needs more than the server's limits allow, or the server
    /// can't be reached.
    pub async fn query(
        &self,
        selector: &Selector,
        timestamps: RangeInclusive<i64>,
        operation: Operation,
    ) -> Result<QueryAnswer, Error> {
        let (start, end) = timestamps.into_inner();
        let text = format!("QUERY {selector} {start} {end}{}", words_of(&operation));
        let command = Command::Query(QueryCommand {
            selector: selector.clone(),
            start,
            end,
            operation,
        });
        let request = self.command(&text, &command)?;
        let answer = self.ask(&request, Effect::Read).await?;
        parse_result(&answer).map_err(|_| Error::unexpected(&answer))
    }

    /// Returns what the server says about itself with `INFO`, such as `version` and `points`, as names and
    /// values in its order. Later versions can have more of them.
    ///
    /// # Errors
    ///
    /// Returns an error if the server can't be reached.
    pub async fn info(&self) -> Result<Vec<(String, String)>, Error> {
        let request = self.command("INFO", &Command::Info)?;
        let answer = self.ask(&request, Effect::Read).await?;
        parse_info(&answer).ok_or_else(|| Error::unexpected(&answer))
    }

    /// Returns how long points are kept.
    ///
    /// # Errors
    ///
    /// Returns an error if the server can't be reached.
    pub async fn retention(&self) -> Result<RetentionList, Error> {
        let command = Command::Retention(RetentionCommand::List);
        let request = self.command("RETENTION", &command)?;
        let answer = self.ask(&request, Effect::Read).await?;
        parse_retention_list(&answer).map_err(|_| Error::unexpected(&answer))
    }

    /// Sets how long the points of the series that match a selector are kept. **Points that are older
    /// disappear at once, and are deleted soon after.**
    ///
    /// # Errors
    ///
    /// Returns an error if the server did not confirm the change.
    pub async fn set_retention(
        &self,
        selector: &Selector,
        retention: Retention,
    ) -> Result<(), Error> {
        let text = format!("RETENTION SET {selector} {retention}");
        let command = Command::Retention(RetentionCommand::Set {
            selector: selector.clone(),
            retention,
        });
        let request = self.command(&text, &command)?;
        let answer = self.ask(&request, Effect::Other).await?;
        expect(&answer, "OK")
    }

    /// Removes the rule with exactly the conditions of a selector. Returns whether there was one.
    ///
    /// # Errors
    ///
    /// Returns an error if the server did not confirm the change.
    pub async fn remove_retention(&self, selector: &Selector) -> Result<bool, Error> {
        let text = format!("RETENTION REMOVE {selector}");
        let command = Command::Retention(RetentionCommand::Remove {
            selector: selector.clone(),
        });
        let request = self.command(&text, &command)?;
        match self.ask(&request, Effect::Other).await {
            Ok(answer) => expect(&answer, "OK").map(|()| true),
            Err(Error::Refused { code, .. }) if code == "UNKNOWN_RULE" => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Waits for the requests that were sent before this, and closes all connections. Later requests of any
    /// clone fail with [`Error::Closed`].
    ///
    /// Call [`Writer::flush`] first, or points that are waiting in a writer are not sent. Without calling
    /// this, connections are closed when the last clone is dropped.
    pub async fn close(&self) {
        self.0.pool.close(self.options().max_connections).await;
    }

    fn command(&self, text: &str, command: &Command) -> Result<Requests, Error> {
        Requests::command(text, command, self.options().max_request_bytes)
    }

    /// Sends writes over one connection, so that they are stored in this order.
    pub(crate) async fn send_writes(&self, requests: &Requests) -> Result<(), Error> {
        for answer in self.send(requests, Effect::Write).await? {
            expect(&answer, "OK")?;
        }
        Ok(())
    }

    /// Sends a single request and returns the answer.
    async fn ask(&self, request: &Requests, effect: Effect) -> Result<String, Error> {
        let answers = self.send(request, effect).await?;
        Ok(answers.into_iter().next().unwrap_or_default())
    }

    /// Sends requests and returns the answers, unless one of them is an error. What is sent again after a
    /// failure starts with the first request that has no answer.
    async fn send(&self, requests: &Requests, effect: Effect) -> Result<Vec<String>, Error> {
        let mut answers = Vec::with_capacity(requests.len());
        // Why it is unknown whether something was stored.
        let mut uncertainty = None;
        let mut pause = FIRST_PAUSE;
        let options = self.options();
        let mut retries = if options.reconnect {
            options.retries
        } else {
            0
        };
        // Until when writes are repeated after a server answered that it isn't the primary.
        let mut failover_end = None;
        let mut failover_pause = FIRST_PAUSE;
        loop {
            let result = self.try_send(requests, &mut answers).await;
            if let Err(Failure::NotSent(error @ Error::MissingFeature { .. })) = result {
                return Err(error);
            }
            let mut refused = answers.iter().enumerate();
            let refusal =
                refused.find_map(|(index, answer)| Some((index, Error::from_answer(answer)?)));
            if let Some((index, refusal)) = refusal {
                let is_repeated = options.reconnect && options.retries > 0;
                if !(refusal.is_not_primary() && effect == Effect::Write && is_repeated) {
                    return Err(refusal);
                }
                // Nothing was stored, unless the answer was NO_MAJORITY. Requests are sent ahead of their
                // answers, so if the role changed in between, a later one may have been stored all the same.
                let mut is_uncertain = refusal.is_uncertain();
                if is_uncertain {
                    uncertainty = Some(refusal.clone());
                }
                for later in &answers[index + 1..] {
                    match Error::from_answer(later) {
                        Some(error) if !error.is_uncertain() => {}
                        Some(error) => {
                            is_uncertain = true;
                            uncertainty.get_or_insert(error);
                        }
                        None => is_uncertain = true,
                    }
                }
                let can_repeat = !is_uncertain || options.repeat_writes;
                let end = *failover_end.get_or_insert_with(|| Instant::now() + FAILOVER_WAIT);
                if !can_repeat || Instant::now() + failover_pause > end {
                    return Err(uncertainty.unwrap_or(refusal));
                }
                // The connection is closed, so the next one goes to the address again, which can lead to
                // the new primary. Later requests are sent again too, so that the order stays.
                answers.truncate(index);
                sleep(failover_pause).await;
                failover_pause = failover_pause.saturating_mul(2).min(MAX_FAILOVER_PAUSE);
                continue;
            }
            let (error, can_repeat) = match result {
                Ok(()) => return Ok(answers),
                Err(Failure::NotSent(error)) => {
                    let can_repeat = matches!(error, Error::Connect { .. });
                    (uncertainty.clone().unwrap_or(error), can_repeat)
                }
                Err(Failure::Sent(error)) => {
                    let can_repeat = matches!(error, Error::Lost(_))
                        && match effect {
                            Effect::Read => true,
                            Effect::Write => options.repeat_writes,
                            Effect::Other => false,
                        };
                    if effect != Effect::Read {
                        uncertainty = Some(error.clone());
                    }
                    (error, can_repeat)
                }
            };
            if !can_repeat || retries == 0 {
                return Err(error);
            }
            retries -= 1;
            sleep(pause).await;
            pause = pause.saturating_mul(2);
        }
    }

    /// Sends the requests that have no answer yet, once.
    async fn try_send(
        &self,
        requests: &Requests,
        answers: &mut Vec<String>,
    ) -> Result<(), Failure> {
        let options = self.options();
        let mut lease = self.0.pool.take(options).await.map_err(Failure::NotSent)?;
        let start = answers.len();
        let result = lease
            .connection()
            .exchange(
                requests.after(answers.len()),
                requests.len(),
                options.answer_timeout,
                answers,
            )
            .await;
        match result {
            Ok(()) => {
                let missing = missing_feature(lease.connection(), requests, &answers[start..]);
                let mut refusals = answers[start..]
                    .iter()
                    .filter_map(|answer| Error::from_answer(answer));
                let is_from_old_primary = refusals.any(|refusal| refusal.is_not_primary());
                // Another server may have taken over. A new connection to the same address can reach it.
                if !(is_from_old_primary && options.reconnect) {
                    lease.give_back(options);
                }
                missing.map_or(Ok(()), |error| Err(Failure::NotSent(error)))
            }
            Err(Interrupted::Unread) => {
                let source = io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "the server needed the connection for another client",
                );
                Err(Failure::NotSent(Error::Connect {
                    address: options.address.clone(),
                    source: Arc::new(source),
                }))
            }
            Err(Interrupted::Lost(error)) => Err(Failure::Sent(Error::Lost(Arc::new(error)))),
            Err(Interrupted::Timeout) => Err(Failure::Sent(Error::Timeout)),
        }
    }
}

/// Says what a server lacks that didn't know a request. The others wait for nothing, since the server has read them all.
fn missing_feature(
    connection: &Connection,
    requests: &Requests,
    answers: &[String],
) -> Option<Error> {
    let is_unknown = answers
        .iter()
        .any(|answer| answer.starts_with(UNKNOWN_COMMAND));
    let feature = requests.feature.filter(|_| is_unknown)?;
    let hello = connection.hello.as_ref()?;
    (!hello.has(feature)).then(|| Error::MissingFeature {
        feature,
        version: hello.version.clone(),
    })
}

/// The address, but not how many connections there are.
impl fmt::Debug for Client {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_tuple("Client");
        debug.field(&self.options().address).finish()
    }
}

enum Failure {
    /// The server didn't receive the requests without an answer, or said that it didn't read them.
    NotSent(Error),
    /// The server may have received the requests without an answer.
    Sent(Error),
}

fn expect(answer: &str, expected: &str) -> Result<(), Error> {
    if answer == expected {
        Ok(())
    } else {
        Err(Error::unexpected(&answer))
    }
}

/// Formats an operation as in a `QUERY`, with a space before each word.
fn words_of(operation: &Operation) -> String {
    let aggregation = match operation {
        Operation::Points => return String::new(),
        Operation::First(count) => return format!(" FIRST {count}"),
        Operation::Last(count) => return format!(" LAST {count}"),
        Operation::Aggregate(aggregation) => aggregation,
    };
    let function = match aggregation.function {
        Function::Min => "MIN",
        Function::Max => "MAX",
        Function::Sum => "SUM",
        Function::Count => "COUNT",
        Function::Avg => "AVG",
        Function::Rate => "RATE",
    };
    let period = aggregation.bucket_width;
    let period = period.map_or(String::new(), |width| format!(" EVERY {width}"));
    let groups = match aggregation.group_by.as_deref() {
        None => String::new(),
        Some([]) => " COMBINED".to_owned(),
        Some(labels) => format!(
            " BY {}",
            nova_types::write_label_names(labels.iter().map(AsRef::as_ref))
        ),
    };
    format!(" {function}{period}{groups}")
}

/// Parses the answer to a `RANGE`: `POINTS <count> <timestamp> <value>;<timestamp> <value>;...`
fn parse_points(answer: &str) -> Option<Vec<Point>> {
    let (count, points) = answer
        .strip_prefix("POINTS ")?
        .split_once(' ')
        .unwrap_or((&answer["POINTS ".len()..], ""));
    let points = points.split_terminator(';').map(|point| {
        let (timestamp, value) = point.split_once(' ')?;
        Some(Point::new(timestamp.parse().ok()?, value.parse().ok()?))
    });
    let points: Vec<_> = points.collect::<Option<_>>()?;
    (count.parse() == Ok(points.len())).then_some(points)
}

/// Parses the answer to an `INFO`: `INFO <name>=<value> <name>=<value> ...`
fn parse_info(answer: &str) -> Option<Vec<(String, String)>> {
    let facts = answer.strip_prefix("INFO ")?.split(' ');
    let facts = facts.map(|fact| {
        let (name, value) = fact.split_once('=')?;
        Some((name.to_owned(), value.to_owned()))
    });
    facts.collect()
}

#[cfg(test)]
mod tests {
    use super::{Point, parse_points};

    #[test]
    fn only_complete_points_are_accepted() {
        assert_eq!(parse_points("POINTS 0 "), Some(vec![]));
        assert_eq!(parse_points("POINTS 0"), Some(vec![]));
        let two = vec![Point::new(-1, 1.5), Point::new(2, f64::INFINITY)];
        assert_eq!(parse_points("POINTS 2 -1 1.5;2 inf"), Some(two));
        for answer in [
            "OK",
            "POINTS",
            "POINTS ",
            "POINTS 2 1 1.5",
            "POINTS 1 1 1.5;2 2",
            "POINTS 1 1",
            "POINTS 1 x 1",
            "POINTS 1 1 x",
        ] {
            assert_eq!(parse_points(answer), None, "{answer}");
        }
    }
}
