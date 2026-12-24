//! Sends one combination of load settings to a server and measures the responses.
//!
//! Without a rate, each client sends its next requests as soon as the previous ones are answered.
//! With a rate, every request has a time at which it should be sent, and its latency counts from
//! then. Requests held up behind a slow response are therefore measured as slow too, instead of
//! quietly being sent later ("coordinated omission").

use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, bail, ensure};
use nova_client::{Batch, Client, Point, SeriesKey};
use serde::{Deserialize, Serialize};
use tokio::{sync::watch, task::JoinSet, time};

use crate::{
    client::Server,
    dataset::{self, Dataset, Generator, Order, Random, Written},
    local_server::ProcessUsage,
    raw::{Command, Connection, MRANGE_LABEL, MRANGE_SERIES, RANGE_POINTS},
    report::{LongestWaits, Measurement, Phase, Phases, ScenarioResult, ServerMemory},
};

/// Timers are only accurate to a millisecond and fire late, so they are set this much early.
const TIMER_LEAD: Duration = Duration::from_millis(1);

/// New series in each request of a client that floods the server with them.
const FLOOD_BATCH: usize = 50;
/// Requests whose series share a metric name, so that the flood reaches the limits of memory and of all series rather
/// than that of series with one name.
const FLOOD_REQUESTS_PER_METRIC: u64 = 200;
/// Requests of `churn` whose series are kept, so few that they fit whatever the memory. Those of older ones are deleted.
const CHURN_REQUESTS: usize = 20;
/// How often the memory of the server's process is looked at during a flood.
const MEMORY_SAMPLE: Duration = Duration::from_millis(250);

/// What a client does that creates new series as fast as it can, in the middle third of the measurement, while the
/// others write to and read their own.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum FloodMode {
    /// There is no such client.
    #[default]
    None,
    /// It goes on after it is refused, with other new series.
    Keep,
    /// It stops at the first refusal, which leaves only what the series it created cost the others.
    Stop,
    /// It deletes the series of older requests, so that series come and go and only the newest 1,000 stay.
    Churn,
}

impl FloodMode {
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde passes a reference"
    )]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// The server's process, if this program started it, to look at its memory.
#[derive(Clone, Copy)]
pub struct Process {
    pub id: u32,
    /// What it may use for series and points, if this program set it.
    pub memory_limit_bytes: Option<u64>,
}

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
    /// Clients that read older points while the others write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_reads: Option<DiskReads>,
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

/// Clients that read points of data written before, such as by an earlier run, so that they come from the disk. Each
/// read is of a random series at a random time.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiskReads {
    pub readers: usize,
    /// The data that was written.
    pub dataset: Dataset,
    /// How many clients wrote it.
    pub clients: usize,
    /// How far after the first point every series of it has points, in milliseconds.
    pub span_ms: i64,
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
            disk_reads: None,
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
    /// What a client does that creates new series meanwhile.
    pub flood: FloodMode,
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

    /// The first, second, or third part of the measurement: before, during, and after a flood.
    fn third(&self, number: u32) -> Range<Instant> {
        let third = (self.until - self.from) / 3;
        self.from + third * number..self.from + third * (number + 1)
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
    /// When each of `latencies` was due or sent, with it.
    timed: Vec<(Instant, Duration)>,
}

impl Writes {
    /// Counts the latency of a request that was due, or sent if there is no schedule, at some time.
    fn add(&mut self, window: Window, started: Instant, latency: Duration) {
        self.latencies.push(latency);
        self.timed.push((started, latency));
        // One that was sent during the warm-up counts if it was answered later.
        let second = started.saturating_duration_since(window.from).as_secs();
        let second = usize::try_from(second).unwrap_or(usize::MAX);
        if self.longest.len() <= second {
            self.longest.resize(second + 1, Duration::ZERO);
        }
        self.longest[second] = self.longest[second].max(latency);
    }
}

impl Reads {
    /// Adds up what all reading clients observed.
    async fn join(mut reads: JoinSet<anyhow::Result<Self>>) -> anyhow::Result<Self> {
        let mut total = Self::default();
        while let Some(client) = reads.join_next().await {
            let client = client??;
            total.latencies.extend(client.latencies);
            total.timed.extend(client.timed);
            total.points += client.points;
        }
        Ok(total)
    }

    /// What the reads took, or the error if there was none.
    fn measure(self, duration: Duration, error: &'static str) -> anyhow::Result<Measurement> {
        Measurement::new(duration, self.latencies.len(), self.points, self.latencies).context(error)
    }
}

impl Writes {
    /// Adds up what all writing clients observed.
    async fn join(mut writes: JoinSet<anyhow::Result<Self>>) -> anyhow::Result<Self> {
        let mut total = Self::default();
        while let Some(client) = writes.join_next().await {
            let client = client??;
            total.latencies.extend(client.latencies);
            total.timed.extend(client.timed);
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
    /// When each read was sent, with its latency and points.
    timed: Vec<(Instant, Duration, usize)>,
}

/// How many requests were answered in a scenario, including the warm-up, and how many points the server holds.
pub struct Totals {
    pub requests: usize,
    pub points: usize,
    /// Whether the server holds exactly `points`. Deleted points count until they are removed from the disk.
    pub is_exact: bool,
}

/// Runs one scenario.
///
/// If there are several shards, each client only uses one of them. A real sharded server would also
/// have to split up batches, so this shows the most that sharding can gain.
pub async fn run(
    shards: &[Server],
    scenario: Scenario,
    process: Option<Process>,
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
    let floods = start_flood(shards, scenario.flood, window, process).await?;
    let mut reads = JoinSet::new();
    for client in read_clients {
        let span = dataset.read_span();
        reads.spawn(read(client, span, acknowledged.clone(), window));
    }
    let from_disk = start_disk_reads(shards, scenario.workload.disk_reads, seed, window).await?;

    let total = Writes::join(writes).await?;
    let total_flood = Flooding::join(floods).await?;
    let total_reads = Reads::join(reads).await?;
    let total_disk_reads = Reads::join(from_disk).await?;

    let flood_points = total_flood.created - total_flood.deleted;
    let phases = (!scenario.flood.is_none()).then(|| {
        let points = points_per_request(command, scenario.batch_size);
        phases(window, &total.timed, points, &total_reads.timed)
    });
    let flood = (!scenario.flood.is_none()).then(|| total_flood.result(process));
    let result = ScenarioResult {
        clients: scenario.clients,
        batch_size: scenario.batch_size,
        flood_mode: scenario.flood,
        flood,
        phases,
        writes: Measurement::new(
            scenario.duration,
            total.measured,
            total.measured * points_per_request(command, scenario.batch_size),
            total.latencies,
        )
        .context("no request was measured")?,
        unsent_requests: total.unsent,
        reads: (scenario.workload.readers > 0)
            .then(|| total_reads.measure(scenario.duration, "no read was measured"))
            .transpose()?,
        disk_reads: (scenario.workload.disk_reads.is_some())
            .then(|| {
                total_disk_reads.measure(scenario.duration, "no read from the disk was measured")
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
        is_exact: scenario.flood != FloodMode::Churn,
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

/// Starts the client that floods the server with new series, if there is one, and what looks at the server's memory
/// meanwhile.
async fn start_flood(
    shards: &[Server],
    mode: FloodMode,
    window: Window,
    process: Option<Process>,
) -> anyhow::Result<JoinSet<anyhow::Result<Flooding>>> {
    let mut floods = JoinSet::new();
    let Some((client, deleter)) = connect_flood(shards, mode).await? else {
        return Ok(floods);
    };
    // Series that no earlier run created, also on a server that was already running.
    let run = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_nanos();
    let flood = Flooder {
        mode,
        run,
        window,
        process,
    };
    floods.spawn(flood.run(client, deleter));
    if let Some(process) = process {
        floods.spawn(sample_memory(process.id, window.until));
    }
    Ok(floods)
}

/// Connects the client that floods the server with new series, if there is one, and with [`FloodMode::Churn`] the
/// connection that deletes them.
async fn connect_flood(
    shards: &[Server],
    mode: FloodMode,
) -> anyhow::Result<Option<(Client, Option<Connection>)>> {
    if mode.is_none() {
        return Ok(None);
    }
    let deleter = match mode {
        FloodMode::Churn => Some(Connection::open(&shards[0], Command::Write).await?),
        _ => None,
    };
    Ok(Some((shards[0].options().connect().await?, deleter)))
}

/// Divides the others' writes and reads into the thirds of the measurement: before, during, and after a flood.
fn phases(
    window: Window,
    writes: &[(Instant, Duration)],
    points: usize,
    reads: &[(Instant, Duration, usize)],
) -> Phases {
    let writes: Vec<_> = writes
        .iter()
        .map(|&(at, latency)| (at, latency, points))
        .collect();
    let phase = |number| Phase {
        writes: measure_part(window.third(number), &writes),
        reads: measure_part(window.third(number), reads),
    };
    Phases {
        before: phase(0),
        during: phase(1),
        after: phase(2),
    }
}

/// Measures the requests that were due or sent in one part of the measurement, if there were any.
fn measure_part(part: Range<Instant>, timed: &[(Instant, Duration, usize)]) -> Option<Measurement> {
    let found = timed.iter().filter(|(at, ..)| part.contains(at));
    let (latencies, points): (Vec<_>, Vec<_>) =
        found.map(|&(_, latency, points)| (latency, points)).unzip();
    let requests = latencies.len();
    Measurement::new(
        part.end - part.start,
        requests,
        points.iter().sum(),
        latencies,
    )
    .ok()
}

/// A client that creates new series as fast as it can in the middle third of the measurement.
struct Flooder {
    mode: FloodMode,
    /// Tells the series of this run apart from those of earlier ones.
    run: u128,
    window: Window,
    process: Option<Process>,
}

/// What the client that floods the server with new series observed, and the memory of the server meanwhile.
#[derive(Default)]
struct Flooding {
    /// Series created.
    created: usize,
    /// Series of these that were deleted again.
    deleted: usize,
    /// Requests refused, by their code.
    refused: BTreeMap<String, usize>,
    /// Requests that deleted the series of an older one, and those of them that were refused.
    deletions: usize,
    refused_deletions: usize,
    /// When the flood began and ended, and when a request was first refused.
    began: Option<Instant>,
    ended: Option<Instant>,
    first_refusal: Option<Instant>,
    /// Memory of the server's process at the first refusal, at most, and at the end.
    memory_at_first_refusal: Option<u64>,
    most_memory: Option<u64>,
    last_memory: Option<u64>,
}

impl Flooding {
    /// Adds up what the flood and the samples of memory observed.
    async fn join(mut floods: JoinSet<anyhow::Result<Self>>) -> anyhow::Result<Self> {
        let mut total = Self::default();
        while let Some(part) = floods.join_next().await {
            let part = part??;
            total.created += part.created;
            total.deleted += part.deleted;
            for (code, count) in part.refused {
                *total.refused.entry(code).or_default() += count;
            }
            total.deletions += part.deletions;
            total.refused_deletions += part.refused_deletions;
            total.began = total.began.or(part.began);
            total.ended = total.ended.or(part.ended);
            total.first_refusal = total.first_refusal.or(part.first_refusal);
            total.memory_at_first_refusal = total
                .memory_at_first_refusal
                .or(part.memory_at_first_refusal);
            total.most_memory = total.most_memory.max(part.most_memory);
            total.last_memory = total.last_memory.or(part.last_memory);
        }
        Ok(total)
    }

    fn result(self, process: Option<Process>) -> crate::report::Flood {
        let began = self.began.unwrap_or_else(Instant::now);
        let seconds = self
            .ended
            .unwrap_or(began)
            .saturating_duration_since(began)
            .as_secs_f64();
        let created = f64::from(u32::try_from(self.created).unwrap_or(u32::MAX));
        crate::report::Flood {
            created_series: self.created,
            series_per_second: if seconds > 0.0 {
                created / seconds
            } else {
                0.0
            },
            refused: self.refused,
            first_refusal_s: self
                .first_refusal
                .map(|first| first.saturating_duration_since(began).as_secs_f64()),
            deletions: self.deletions,
            refused_deletions: self.refused_deletions,
            server_memory: ServerMemory {
                limit: process.and_then(|process| process.memory_limit_bytes),
                at_first_refusal: self.memory_at_first_refusal,
                most: self.most_memory,
                at_end: self.last_memory,
            },
        }
    }
}

impl Flooder {
    /// Creates series until the middle third of the measurement ends, or until the first refusal with
    /// [`FloodMode::Stop`]. With [`FloodMode::Churn`], `deleter` deletes those of older requests.
    async fn run(
        self,
        client: Client,
        mut deleter: Option<Connection>,
    ) -> anyhow::Result<Flooding> {
        let Self {
            mode,
            run,
            window,
            process,
        } = self;
        let during = window.third(1);
        time::sleep_until(during.start.into()).await;
        let mut result = Flooding {
            began: Some(Instant::now()),
            ..Flooding::default()
        };
        let mut kept = VecDeque::new();
        let mut number = 0_u64;
        while Instant::now() < during.end {
            let mut batch = client.batch();
            for series in 0..FLOOD_BATCH {
                let key: SeriesKey = format!(
                    r#"{}{{run="{run}",request="{number}",series="{series}"}}"#,
                    metric(number)
                )
                .parse()?;
                batch.add(&key, Point::new(1_700_000_000_000, 1.0))?;
            }
            match client.write_batch(&batch).await {
                Ok(()) => {
                    result.created += FLOOD_BATCH;
                    kept.push_back(number);
                }
                Err(nova_client::Error::Refused { code, .. }) => {
                    *result.refused.entry(code).or_default() += 1;
                    if result.first_refusal.is_none() {
                        result.first_refusal = Some(Instant::now());
                        result.memory_at_first_refusal = memory_of(process).await;
                    }
                    if mode == FloodMode::Stop {
                        break;
                    }
                }
                Err(error) => return Err(error).context("a write of new series failed"),
            }
            number += 1;
            if let Some(deleter) = &mut deleter
                && kept.len() > CHURN_REQUESTS
                && let Some(old) = kept.pop_front()
            {
                let selector = format!(r#"{}{{run="{run}",request="{old}"}}"#, metric(old));
                let answer = deleter
                    .ask(&["DELETE", "MATCHING", &selector, "ALL"])
                    .await?;
                result.deletions += 1;
                if answer == "OK" {
                    result.deleted += FLOOD_BATCH;
                } else if answer.starts_with("ERR ") {
                    result.refused_deletions += 1;
                    // Tried again with the next request.
                    kept.push_front(old);
                } else {
                    bail!("unexpected answer to a deletion: {answer}");
                }
            }
        }
        result.ended = Some(Instant::now());
        Ok(result)
    }
}

/// The metric of the series of a request of the flood.
fn metric(request: u64) -> String {
    format!("nova_bench.flood_{}", request / FLOOD_REQUESTS_PER_METRIC)
}

/// Returns what the server's process has in memory, as the system reports it.
async fn memory_of(process: Option<Process>) -> Option<u64> {
    let id = process?.id;
    let usage = tokio::task::spawn_blocking(move || ProcessUsage::of(id))
        .await
        .ok()?;
    usage.ok().map(|usage| usage.memory_bytes)
}

/// Looks at the memory of the server's process until the measurement ends.
async fn sample_memory(id: u32, until: Instant) -> anyhow::Result<Flooding> {
    let process = Some(Process {
        id,
        memory_limit_bytes: None,
    });
    let mut result = Flooding::default();
    loop {
        if let Some(bytes) = memory_of(process).await {
            result.most_memory = result.most_memory.max(Some(bytes));
            result.last_memory = Some(bytes);
        }
        if Instant::now() >= until {
            return Ok(result);
        }
        time::sleep(MEMORY_SAMPLE).await;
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
            result.timed.push((sent, received - sent, points));
        }
    }
}

/// Starts the clients that read older points, if there are any.
async fn start_disk_reads(
    shards: &[Server],
    reads: Option<DiskReads>,
    seed: u64,
    window: Window,
) -> anyhow::Result<JoinSet<anyhow::Result<Reads>>> {
    let mut from_disk = JoinSet::new();
    let Some(reads) = reads else {
        return Ok(from_disk);
    };
    let keys: std::sync::Arc<[SeriesKey]> = (0..reads.clients)
        .flat_map(|client| {
            let generator = Generator::new(reads.dataset, Order::default(), 0, client);
            (0..reads.dataset.series_count())
                .map(move |series| generator.key(series).clone())
                .collect::<Vec<_>>()
        })
        .collect();
    for (number, client) in connect(shards, reads.readers)
        .await?
        .into_iter()
        .enumerate()
    {
        let random = Random(seed.wrapping_add(number as u64));
        from_disk.spawn(read_disk(client, keys.clone(), reads, random, window));
    }
    Ok(from_disk)
}

/// Reads older points of a random series at a random time, again and again.
async fn read_disk(
    client: Client,
    keys: std::sync::Arc<[SeriesKey]>,
    reads: DiskReads,
    mut random: Random,
    window: Window,
) -> anyhow::Result<Reads> {
    let span = reads.dataset.read_span();
    let starts =
        u64::try_from(reads.span_ms - span).context("--disk-span-ms is shorter than one read")?;
    ensure!(
        starts > 0 && !keys.is_empty(),
        "nothing to read from the disk"
    );
    let mut result = Reads::default();
    loop {
        let index = usize::try_from(random.next() % keys.len() as u64)?;
        let start = dataset::START + i64::try_from(random.next() % starts)?;
        let sent = Instant::now();
        let response = client.range(&keys[index], start..=start + span).await;
        let received = Instant::now();
        let points = response.context("a read from the disk failed")?.len();
        if received >= window.until {
            return Ok(result);
        }
        if received >= window.from {
            result.latencies.push(received - sent);
            result.points += points;
            result.timed.push((sent, received - sent, points));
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

    use super::{DiskReads, FloodMode, Scenario, Workload, run, send_offset};
    use crate::dataset::Dataset;
    use crate::{
        client::Server,
        raw::{Command, RANGE_POINTS},
    };

    /// Accepts any number of connections, and answers `PING`, `HELLO`, writes, and `RANGE` at once.
    async fn quick_server() -> Server {
        answering(format!("POINTS {RANGE_POINTS} 1 2\n")).await
    }

    /// Does the same, and answers `RANGE` with this.
    async fn answering(range: String) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let range = range.clone();
                tokio::spawn(async move {
                    let (reader, mut writer) = stream.into_split();
                    let mut requests = BufReader::new(reader).lines();
                    while let Ok(Some(request)) = requests.next_line().await {
                        let answer = match request.split(' ').next() {
                            Some("PING") => "PONG\n".to_owned(),
                            Some("HELLO") => "ERR UNKNOWN_COMMAND x\n".to_owned(),
                            Some("RANGE") => range.clone(),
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
                // Every connection starts with these.
                if request == "PING" {
                    writer.write_all(b"PONG\n").await.unwrap();
                    continue;
                }
                if request.starts_with("HELLO") {
                    let answer = b"ERR UNKNOWN_COMMAND x\n";
                    writer.write_all(answer).await.unwrap();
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
            flood: FloodMode::None,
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
        let (result, _) = run(&[server], scenario(), None).await.unwrap();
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
        let (result, _) = run(&[server], scenario, None).await.unwrap();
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
        let (result, totals) = run(&[server], scenario, None).await.unwrap();
        assert!(totals.requests >= 10, "{result:?}");
        assert_eq!(totals.requests % 10, 0, "{result:?}");
        assert_eq!(totals.points, totals.requests, "{result:?}");
    }

    #[tokio::test]
    async fn older_points_are_read_while_the_others_write() {
        let scenario = Scenario {
            duration: Duration::from_millis(200),
            workload: Workload {
                disk_reads: Some(DiskReads {
                    readers: 2,
                    dataset: Dataset::Financial,
                    clients: 16,
                    span_ms: 200_000_000,
                }),
                ..Workload::default()
            },
            ..scenario()
        };
        let server = answering("POINTS 1 1700000000001 2\n".to_owned()).await;
        let (result, _) = run(&[server], scenario, None).await.unwrap();
        assert!(result.reads.is_none(), "{result:?}");
        let reads = result.disk_reads.expect("reads from the disk");
        assert!(reads.requests > 0, "{reads:?}");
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
        let (result, totals) = run(&[quick_server().await], scenario, None).await.unwrap();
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
        let (result, totals) = run(&[quick_server().await], scenario, None).await.unwrap();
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
        let (result, totals) = run(&[server], scenario(), None).await.unwrap();
        assert!(totals.points <= 21, "{result:?}");
        assert!(result.unsent_requests >= 79, "{result:?}");
        assert!(result.writes.p50_ms > 200.0, "{result:?}");
    }
}
