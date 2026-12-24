//! Sends one combination of load settings to a server and measures the responses.
//!
//! Without a rate, each client sends its next requests as soon as the previous ones are answered.
//! With a rate, every request has a time at which it should be sent, and its latency counts from
//! then. Requests held up behind a slow response are therefore measured as slow too, instead of
//! quietly being sent later ("coordinated omission").

use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, ensure};
use nova_client::{Batch, Client, Point, SeriesKey};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch, task::JoinSet, time};

use crate::{
    client::Server,
    dataset::{Dataset, Generator, Order, Written},
    raw::{Command, Connection, MRANGE_LABEL, MRANGE_SERIES, RANGE_POINTS},
    report::{Flood, LongestWaits, Measurement, ScenarioResult},
};

/// Timers are only accurate to a millisecond and fire late, so they are set this much early.
const TIMER_LEAD: Duration = Duration::from_millis(1);

/// New series in each request of a client that floods the server with them.
const FLOOD_BATCH: usize = 50;

/// What is sent, and when. Results are only comparable if these settings are equal.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Workload {
    pub dataset: Dataset,
    pub order: Order,
    pub seed: u64,
    /// Write requests per second across all clients, or `None` to send them back to back.
    pub rate: Option<u32>,
    /// How many requests of `rate` are due at the same moment.
    pub burst: u32,
    /// Clients that read while the others write.
    pub readers: usize,
    /// What each request does.
    #[serde(default)]
    pub command: Command,
    /// How many requests each client keeps in flight.
    #[serde(default = "one")]
    pub pipeline: usize,
}

const fn one() -> usize {
    1
}

impl Workload {
    /// Whether the client library sends the requests, one after the other, as before other commands and pipelines
    /// could be chosen.
    pub const fn uses_client(&self) -> bool {
        self.command.has_client() && self.pipeline == 1
    }
}

/// What every run did before workloads were recorded.
impl Default for Workload {
    fn default() -> Self {
        Self {
            dataset: Dataset::default(),
            order: Order::default(),
            seed: 0,
            rate: None,
            burst: 1,
            readers: 0,
            command: Command::Write,
            pipeline: 1,
        }
    }
}

/// One combination of load settings.
#[derive(Clone, Copy)]
pub struct Scenario {
    pub clients: usize,
    pub batch_size: usize,
    /// Clients that create new series as fast as they can while the others write.
    pub flooders: usize,
    pub warmup: Duration,
    pub duration: Duration,
    pub workload: Workload,
}

/// When a run starts, and the part of it that is measured.
#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    from: Instant,
    until: Instant,
}

impl Window {
    fn contains(&self, instant: Instant) -> bool {
        (self.from..self.until).contains(&instant)
    }
}

/// What one writing client observed.
#[derive(Default)]
struct Writes {
    /// Latency of each measured request, including a lower bound for each unsent one.
    latencies: Vec<Duration>,
    /// The longest of these for each second of the measurement window in which a request was due.
    longest: Vec<Duration>,
    /// Requests acknowledged inside the measurement window.
    measured: usize,
    /// Requests acknowledged over the whole run, including warm-up.
    acknowledged: usize,
    /// Points that the server holds because of this client.
    points: usize,
    /// Requests that were due inside the measurement window, but were still held up at its end.
    unsent: usize,
}

impl Writes {
    /// Counts the latency of a request that was due, or sent if there is no schedule, at some time.
    fn add(&mut self, window: Window, started: Instant, latency: Duration) {
        self.latencies.push(latency);
        // One that was sent during the warm-up counts if it was answered later.
        let second = started.saturating_duration_since(window.from).as_secs();
        let second = usize::try_from(second).unwrap_or(usize::MAX);
        if self.longest.len() <= second {
            self.longest.resize(second + 1, Duration::ZERO);
        }
        self.longest[second] = self.longest[second].max(latency);
    }
}

impl Writes {
    /// Adds up what all writing clients observed.
    async fn join(mut writes: JoinSet<anyhow::Result<Self>>) -> anyhow::Result<Self> {
        let mut total = Self::default();
        while let Some(client) = writes.join_next().await {
            let client = client??;
            total.latencies.extend(client.latencies);
            let seconds = total.longest.len().max(client.longest.len());
            total.longest.resize(seconds, Duration::ZERO);
            for (longest, latency) in total.longest.iter_mut().zip(client.longest) {
                *longest = latency.max(*longest);
            }
            total.measured += client.measured;
            total.acknowledged += client.acknowledged;
            total.points += client.points;
            total.unsent += client.unsent;
        }
        Ok(total)
    }
}

/// What one reading client observed.
#[derive(Default)]
struct Reads {
    latencies: Vec<Duration>,
    points: usize,
}

/// How many requests were answered in a scenario, including the warm-up, and how many points the server holds.
pub struct Totals {
    pub requests: usize,
    pub points: usize,
}

/// Runs one scenario.
///
/// If there are several shards, each client only uses one of them. A real sharded server would also
/// have to split up batches, so this shows the most that sharding can gain.
pub async fn run(
    shards: &[Server],
    scenario: Scenario,
) -> anyhow::Result<(ScenarioResult, Totals)> {
    let Workload {
        dataset,
        order,
        seed,
        command,
        ..
    } = scenario.workload;
    let mut generators: Vec<_> = (0..scenario.clients)
        .map(|client| Generator::new(dataset, order, seed, client))
        .collect();
    let senders = open(shards, scenario.workload, &mut generators).await?;
    let read_clients = connect(shards, scenario.workload.readers).await?;
    let flood_clients = connect(shards, scenario.flooders).await?;
    // Series that no earlier run created, also on a server that was already running.
    let run = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();

    let start = Instant::now();
    let measured_from = SystemTime::now() + scenario.warmup;
    let from = start + scenario.warmup;
    let window = Window {
        start,
        from,
        until: from + scenario.duration,
    };

    let (latest, acknowledged) = watch::channel(None);
    let mut writes = JoinSet::new();
    for (number, (sender, generator)) in senders.into_iter().zip(generators).enumerate() {
        match sender {
            Sender::Library(client) => {
                let latest = (scenario.workload.readers > 0).then(|| latest.clone());
                writes.spawn(write(client, number, generator, scenario, window, latest));
            }
            Sender::Raw(connection, series) => {
                writes.spawn(send(connection, series, generator, scenario, window));
            }
            Sender::Connect(server) => {
                writes.spawn(connect_again(server, window));
            }
        }
    }
    drop(latest);
    let mut floods = JoinSet::new();
    for (number, client) in flood_clients.into_iter().enumerate() {
        floods.spawn(flood(client, format!("{run}-{number}"), window));
    }
    let mut reads = JoinSet::new();
    for client in read_clients {
        let span = dataset.read_span();
        reads.spawn(read(client, span, acknowledged.clone(), window));
    }

    let total = Writes::join(writes).await?;
    let total_flood = Flooding::join(floods).await?;
    let mut total_reads = Reads::default();
    while let Some(client) = reads.join_next().await {
        let client = client??;
        total_reads.latencies.extend(client.latencies);
        total_reads.points += client.points;
    }

    let flood_points = total_flood.acknowledged_points;
    let flood = (scenario.flooders > 0).then(|| total_flood.result(window, scenario.duration));
    let result = ScenarioResult {
        clients: scenario.clients,
        batch_size: scenario.batch_size,
        flooders: scenario.flooders,
        flood,
        writes: Measurement::new(
            scenario.duration,
            total.measured,
            total.measured * points_per_request(command, scenario.batch_size),
            total.latencies,
        )
        .context("no request was measured")?,
        unsent_requests: total.unsent,
        reads: (scenario.workload.readers > 0)
            .then(|| {
                Measurement::new(
                    scenario.duration,
                    total_reads.latencies.len(),
                    total_reads.points,
                    total_reads.latencies,
                )
                .context("no read was measured")
            })
            .transpose()?,
        server_usage: None,
        client_usage: None,
        longest_waits: LongestWaits {
            from: Some(measured_from),
            seconds: total.longest,
        },
    };
    let totals = Totals {
        requests: total.acknowledged,
        points: total.points + flood_points,
    };
    Ok((result, totals))
}

async fn connect(shards: &[Server], count: usize) -> anyhow::Result<Vec<Client>> {
    let mut clients = Vec::with_capacity(count);
    for server in shards.iter().cycle().take(count) {
        clients.push(server.options().connect().await?);
    }
    Ok(clients)
}

/// How many points one request writes or reads.
const fn points_per_request(command: Command, batch_size: usize) -> usize {
    match command {
        Command::Ping | Command::Connect => 0,
        Command::Range | Command::TsRange | Command::TsMrange => RANGE_POINTS,
        Command::Write | Command::TsAdd | Command::Latest => batch_size,
    }
}

/// Connects each client that sends requests.
async fn open(
    shards: &[Server],
    workload: Workload,
    generators: &mut [Generator],
) -> anyhow::Result<Vec<Sender>> {
    let mut senders = Vec::with_capacity(generators.len());
    for (server, generator) in shards.iter().cycle().zip(generators) {
        senders.push(if workload.uses_client() {
            Sender::Library(server.options().connect().await?)
        } else if workload.command == Command::Connect {
            Sender::Connect(server.clone())
        } else {
            let mut connection = Connection::open(server, workload.command).await?;
            let series = match workload.command {
                Command::Latest => write_once(&mut connection, generator).await?,
                Command::Range | Command::TsRange => {
                    let key = "nova_bench.range".parse()?;
                    fill(&mut connection, vec![key], RANGE_POINTS).await?
                }
                Command::TsMrange => {
                    let (name, value) = MRANGE_LABEL;
                    let keys = (0..MRANGE_SERIES).map(|part| {
                        format!("nova_bench.mrange{{{name}=\"{value}\",part=\"{part}\"}}").parse()
                    });
                    let keys = keys.collect::<Result<_, _>>()?;
                    fill(&mut connection, keys, RANGE_POINTS / MRANGE_SERIES).await?
                }
                Command::Write | Command::TsAdd | Command::Ping | Command::Connect => Vec::new(),
            };
            Sender::Raw(connection, series)
        });
    }
    Ok(senders)
}

/// How a client sends its requests.
enum Sender {
    /// With the client library, one at a time.
    Library(Client),
    /// As this program writes them, with the series to read.
    Raw(Connection, Vec<SeriesKey>),
    /// On a new connection each time.
    Connect(Server),
}

/// Writes so many points to each of some series that nothing else writes, so that each read returns a large answer
/// of the same size. Returns the series.
async fn fill(
    connection: &mut Connection,
    keys: Vec<SeriesKey>,
    each: usize,
) -> anyhow::Result<Vec<SeriesKey>> {
    // The same for every client and every run, so that the series never have more.
    let first = 1_700_000_000_000;
    let points: Vec<_> = keys
        .iter()
        .flat_map(|key| {
            (0..each).map(move |offset| {
                let offset = i64::try_from(offset).unwrap_or(i64::MAX);
                (key, Point::new(first + offset, 42.5))
            })
        })
        .collect();
    // A batch has to fit in one frame of the log.
    for batch in points.chunks(100) {
        connection.push_write(batch);
    }
    connection
        .send(|_| {})
        .await
        .context("failed to write the points to read")?;
    Ok(keys)
}

/// Opens a new connection for each request, one after the other, until the window ends.
async fn connect_again(server: Server, window: Window) -> anyhow::Result<Writes> {
    let mut result = Writes::default();
    loop {
        let sent = Instant::now();
        let mut connection = Connection::open(&server, Command::Connect)
            .await
            .context("failed to connect")?;
        connection.push_ping();
        let mut last = sent;
        connection
            .send(|received| {
                result.acknowledged += 1;
                if window.contains(received) {
                    result.measured += 1;
                    result.add(window, sent, received - sent);
                }
                last = received;
            })
            .await
            .context("a request failed")?;
        if last >= window.until {
            break;
        }
    }
    Ok(result)
}

/// Writes one point to each series of a client, so that there is something to read. Returns the series.
async fn write_once(
    connection: &mut Connection,
    generator: &mut Generator,
) -> anyhow::Result<Vec<SeriesKey>> {
    let mut series = Vec::new();
    loop {
        let (index, point) = generator.next_point();
        // The generator takes the series in turn, so this is the first one again.
        if index < series.len() {
            break;
        }
        let key = generator.key(index).clone();
        connection.push_write(&[(&key, point)]);
        series.push(key);
    }
    connection
        .send(|_| {})
        .await
        .context("failed to write the points to read")?;
    Ok(series)
}

/// Sends requests that this program writes itself, as many at once as the pipeline holds, until the window ends.
async fn send(
    mut connection: Connection,
    series: Vec<SeriesKey>,
    mut generator: Generator,
    scenario: Scenario,
    window: Window,
) -> anyhow::Result<Writes> {
    let Workload {
        command, pipeline, ..
    } = scenario.workload;
    let mut result = Writes {
        points: match command {
            Command::Range | Command::TsRange => series.len() * RANGE_POINTS,
            Command::TsMrange => RANGE_POINTS,
            _ => series.len(),
        },
        ..Writes::default()
    };
    let mut reads = series.iter().cycle();
    loop {
        for _ in 0..pipeline {
            match command {
                Command::Write | Command::TsAdd => {
                    let points: Vec<_> = (0..scenario.batch_size)
                        .map(|_| generator.next_point())
                        .collect();
                    let points: Vec<_> = points
                        .into_iter()
                        .map(|(series, point)| (generator.key(series), point))
                        .collect();
                    connection.push_write(&points);
                }
                Command::Ping | Command::Connect => connection.push_ping(),
                Command::Latest => {
                    let series = reads.next().context("there is no series to read")?;
                    connection.push_latest(series);
                }
                Command::Range | Command::TsRange => {
                    let series = reads.next().context("there is no series to read")?;
                    connection.push_range(series);
                }
                Command::TsMrange => connection.push_mrange(),
            }
        }
        let sent = Instant::now();
        let mut last = sent;
        connection
            .send(|received| {
                result.acknowledged += 1;
                if window.contains(received) {
                    result.measured += 1;
                    result.add(window, sent, received - sent);
                }
                last = received;
            })
            .await
            .context("a request failed")?;
        if last >= window.until {
            break;
        }
    }
    if matches!(command, Command::Write | Command::TsAdd) {
        result.points += result.acknowledged * scenario.batch_size;
    }
    Ok(result)
}

/// A write that only has to be sent.
enum Request {
    One(SeriesKey, Point),
    Many(Batch),
}

impl Request {
    /// Prepares the next points, and returns where the last one is.
    fn next(
        client: &Client,
        generator: &mut Generator,
        points: usize,
    ) -> anyhow::Result<(Self, Written)> {
        let (mut series, mut point) = generator.next_point();
        let request = if points == 1 {
            Self::One(generator.key(series).clone(), point.clone())
        } else {
            let mut batch = client.batch();
            for left in (0..points).rev() {
                batch
                    .add(generator.key(series), point.clone())
                    .with_context(|| format!("{points} points don't fit in one request"))?;
                if left > 0 {
                    (series, point) = generator.next_point();
                }
            }
            Self::Many(batch)
        };
        let last = Written {
            series: generator.key(series).clone(),
            timestamp: point.timestamp,
        };
        Ok((request, last))
    }

    async fn send(&self, client: &Client) -> Result<(), nova_client::Error> {
        match self {
            Self::One(series, point) => client.write(series, point.clone()).await,
            Self::Many(batch) => client.write_batch(batch).await,
        }
    }
}

/// Writes until the window ends, announcing each acknowledged request to `latest` if given.
async fn write(
    client: Client,
    number: usize,
    mut generator: Generator,
    scenario: Scenario,
    window: Window,
    latest: Option<watch::Sender<Option<Written>>>,
) -> anyhow::Result<Writes> {
    let workload = scenario.workload;
    // Clients take turns sending the requests of the schedule.
    let mut schedule = (number as u64..)
        .step_by(scenario.clients)
        .map_while(|number| {
            Some(window.start + send_offset(workload.rate?, workload.burst, number))
        })
        .take_while(|&due| due < window.until);

    let mut result = Writes::default();
    let stopped = loop {
        let due = schedule.next();
        if due.is_none() && workload.rate.is_some() {
            return Ok(result);
        }
        let (request, last) = Request::next(&client, &mut generator, scenario.batch_size)?;
        if let Some(wake) = due.and_then(|due| due.checked_sub(TIMER_LEAD)) {
            time::sleep_until(wake.into()).await;
        }

        let sent = Instant::now();
        let response = request.send(&client).await;
        let received = Instant::now();
        response.context("a write failed")?;

        result.acknowledged += 1;
        result.points += scenario.batch_size;
        if window.contains(received) {
            result.measured += 1;
        }
        if window.contains(due.unwrap_or(received)) {
            // The timer can fire slightly early, which must not make the server look faster.
            let started = due.map_or(sent, |due| due.min(sent));
            result.add(window, started, received - started);
        }
        if let Some(latest) = &latest {
            latest.send_replace(Some(last));
        }
        if received >= window.until {
            break received;
        }
    };

    // These would have been sent by now if the server had kept up, so leaving them out would hide
    // how far behind it is.
    for due in schedule.filter(|&due| due >= window.from) {
        result.add(window, due, stopped - due);
        result.unsent += 1;
    }
    Ok(result)
}

/// What one client that floods the server with new series observed.
#[derive(Default)]
struct Flooding {
    /// Series created in the measured part of the run.
    created: usize,
    /// Points that the server holds because of this client, including the warm-up.
    acknowledged_points: usize,
    /// Requests refused in the measured part, by their code.
    refused: std::collections::BTreeMap<String, usize>,
    /// When a request was first refused in the measured part.
    first_refusal: Option<Instant>,
}

impl Flooding {
    /// Adds up what all clients that flooded the server observed.
    async fn join(mut floods: JoinSet<anyhow::Result<Self>>) -> anyhow::Result<Self> {
        let mut total = Self::default();
        while let Some(client) = floods.join_next().await {
            let client = client??;
            total.created += client.created;
            total.acknowledged_points += client.acknowledged_points;
            for (code, count) in client.refused {
                *total.refused.entry(code).or_default() += count;
            }
            total.first_refusal = match (total.first_refusal, client.first_refusal) {
                (Some(first), Some(other)) => Some(first.min(other)),
                (first, other) => first.or(other),
            };
        }
        Ok(total)
    }

    /// What the flood achieved in the measured part of the run.
    fn result(self, window: Window, duration: Duration) -> Flood {
        let created = f64::from(u32::try_from(self.created).unwrap_or(u32::MAX));
        Flood {
            created_series: self.created,
            series_per_second: created / duration.as_secs_f64(),
            refused: self.refused,
            first_refusal_s: self
                .first_refusal
                .map(|first| first.saturating_duration_since(window.from).as_secs_f64()),
        }
    }
}

/// Creates new series, as many in each request as fit easily, as fast as the server answers, until the window ends.
/// A refusal doesn't end it: the client tries again with other new series, as a client that floods a server would.
async fn flood(client: Client, run: String, window: Window) -> anyhow::Result<Flooding> {
    let mut result = Flooding::default();
    let mut next = 0_u64;
    loop {
        let mut batch = client.batch();
        for _ in 0..FLOOD_BATCH {
            let key: SeriesKey =
                format!(r#"nova_bench.flood{{run="{run}",series="{next}"}}"#).parse()?;
            next += 1;
            batch.add(&key, Point::new(1_700_000_000_000, 1.0))?;
        }
        let response = client.write_batch(&batch).await;
        let received = Instant::now();
        let measured = window.contains(received);
        match response {
            Ok(()) => {
                result.acknowledged_points += FLOOD_BATCH;
                if measured {
                    result.created += FLOOD_BATCH;
                }
            }
            Err(nova_client::Error::Refused { code, .. }) => {
                if measured {
                    *result.refused.entry(code).or_default() += 1;
                    result.first_refusal.get_or_insert(received);
                }
            }
            Err(error) => return Err(error).context("a write of new series failed"),
        }
        if received >= window.until {
            return Ok(result);
        }
    }
}

/// Returns when a request is due, counted from the start of the run. Requests are numbered from
/// zero across all clients.
fn send_offset(rate: u32, burst: u32, number: u64) -> Duration {
    let first_of_burst = number - number % u64::from(burst);
    Duration::from_nanos(first_of_burst.saturating_mul(1_000_000_000) / u64::from(rate))
}

/// Repeatedly reads the newest part of the series that was written last.
async fn read(
    client: Client,
    span: i64,
    mut latest: watch::Receiver<Option<Written>>,
    window: Window,
) -> anyhow::Result<Reads> {
    let mut result = Reads::default();
    loop {
        let written = latest
            .wait_for(Option::is_some)
            .await
            .context("writing stopped before anything could be read")?
            .clone()
            .context("no write to read")?;
        let end = written.timestamp;

        let sent = Instant::now();
        let response = client.range(&written.series, end - span..=end).await;
        let received = Instant::now();
        let points = response.context("a read failed")?.len();
        ensure!(
            points > 0,
            "an acknowledged point of {} at {end} is missing",
            written.series
        );
        if received >= window.until {
            return Ok(result);
        }
        if received >= window.from {
            result.latencies.push(received - sent);
            result.points += points;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::sleep,
    };

    use super::{Scenario, Workload, run, send_offset};
    use crate::{
        client::Server,
        raw::{Command, RANGE_POINTS},
    };

    /// Accepts any number of connections, and answers `PING`, writes, and `RANGE` at once.
    async fn quick_server() -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut requests = BufReader::new(reader).lines();
                    while let Ok(Some(request)) = requests.next_line().await {
                        let answer = match request.split(' ').next() {
                            Some("PING") => "PONG\n".to_owned(),
                            Some("RANGE") => format!("POINTS {RANGE_POINTS} 1 2\n"),
                            _ => "OK\n".to_owned(),
                        };
                        if writer.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Server {
            address,
            password: None,
            encryption: None,
        }
    }

    /// Serves one client, acknowledging each request after the delay that `delay` gives for its
    /// number.
    async fn slow_server(delay: impl Fn(usize) -> Duration + Send + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut requests = BufReader::new(reader).lines();
            let mut number = 0;
            while let Ok(Some(request)) = requests.next_line().await {
                // Every connection starts with this.
                if request == "PING" {
                    writer.write_all(b"PONG\n").await.unwrap();
                    continue;
                }
                sleep(delay(number)).await;
                number += 1;
                if writer.write_all(b"OK\n").await.is_err() {
                    return;
                }
            }
        });
        Server {
            address,
            password: None,
            encryption: None,
        }
    }

    /// 100 requests over one second, from one client.
    fn scenario() -> Scenario {
        Scenario {
            clients: 1,
            batch_size: 1,
            flooders: 0,
            warmup: Duration::ZERO,
            duration: Duration::from_secs(1),
            workload: Workload {
                rate: Some(100),
                ..Workload::default()
            },
        }
    }

    #[test]
    fn requests_are_spread_evenly_or_sent_in_bursts() {
        let offsets =
            |burst| [0, 1, 2, 3, 4].map(|number| send_offset(100, burst, number).as_millis());
        assert_eq!(offsets(1), [0, 10, 20, 30, 40]);
        assert_eq!(offsets(2), [0, 0, 20, 20, 40]);
        assert_eq!(send_offset(1, 1, u64::MAX).as_secs(), 18_446_744_073);
    }

    /// One stall delays every request that should have been sent during it. Measured from the actual
    /// send times, only a single request would look slow.
    #[tokio::test]
    async fn a_stall_counts_against_every_request_it_holds_up() {
        let server =
            slow_server(|number| Duration::from_millis(if number == 20 { 400 } else { 0 })).await;
        let (result, _) = run(&[server], scenario()).await.unwrap();
        assert!(result.writes.p95_ms > 200.0, "{result:?}");
    }

    /// A wait belongs to the second in which its request was due, not to the one in which it ended.
    #[tokio::test]
    async fn the_longest_wait_of_every_second_is_kept() {
        let delay = |number| Duration::from_millis(if number == 180 { 400 } else { 0 });
        let server = slow_server(delay).await;
        let scenario = Scenario {
            warmup: Duration::from_secs(1),
            duration: Duration::from_secs(2),
            ..scenario()
        };
        let before = SystemTime::now();
        let (result, _) = run(&[server], scenario).await.unwrap();
        let waits = &result.longest_waits;
        let [first, second] = waits.seconds[..] else {
            panic!("{waits:?}");
        };
        assert!(first.as_millis() >= 400, "{waits:?}");
        // The requests of this second that were due before the long one ended waited as well.
        assert!((100..400).contains(&second.as_millis()), "{waits:?}");
        let from = waits.from.unwrap().duration_since(before).unwrap();
        assert!((1000..1500).contains(&from.as_millis()), "{from:?}");
    }

    /// The requests of a pipeline are sent together, and the next ones once all are answered.
    #[tokio::test]
    async fn every_request_of_a_pipeline_is_counted() {
        let server = slow_server(|_| Duration::ZERO).await;
        let scenario = Scenario {
            duration: Duration::from_millis(200),
            workload: Workload {
                pipeline: 10,
                ..Workload::default()
            },
            ..scenario()
        };
        let (result, totals) = run(&[server], scenario).await.unwrap();
        assert!(totals.requests >= 10, "{result:?}");
        assert_eq!(totals.requests % 10, 0, "{result:?}");
        assert_eq!(totals.points, totals.requests, "{result:?}");
    }

    #[tokio::test]
    async fn each_request_of_connect_has_a_connection_of_its_own() {
        let scenario = Scenario {
            duration: Duration::from_millis(200),
            workload: Workload {
                command: Command::Connect,
                ..Workload::default()
            },
            ..scenario()
        };
        let (result, totals) = run(&[quick_server().await], scenario).await.unwrap();
        assert!(totals.requests >= 2, "{result:?}");
        assert_eq!(totals.points, 0, "{result:?}");
    }

    #[tokio::test]
    async fn every_point_that_range_reads_is_counted() {
        let scenario = Scenario {
            duration: Duration::from_millis(200),
            workload: Workload {
                command: Command::Range,
                pipeline: 2,
                ..Workload::default()
            },
            ..scenario()
        };
        let (result, totals) = run(&[quick_server().await], scenario).await.unwrap();
        let writes = &result.writes;
        assert!(writes.requests >= 2, "{result:?}");
        let points = writes.requests_per_second * f64::from(u32::try_from(RANGE_POINTS).unwrap());
        assert!(
            (writes.points_per_second - points).abs() < 1.0,
            "{result:?}"
        );
        assert_eq!(totals.points, RANGE_POINTS, "{result:?}");
    }

    #[tokio::test]
    async fn requests_an_overloaded_server_never_received_are_counted() {
        let server = slow_server(|_| Duration::from_millis(50)).await;
        let (result, totals) = run(&[server], scenario()).await.unwrap();
        assert!(totals.points <= 21, "{result:?}");
        assert!(result.unsent_requests >= 79, "{result:?}");
        assert!(result.writes.p50_ms > 200.0, "{result:?}");
    }
}
