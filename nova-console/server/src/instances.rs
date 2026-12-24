//! Starts, watches, and stops one Nova server for each database.
//!
//! Every server only listens on this machine and has a password that nobody but the console knows. All
//! requests of users go through the console, which checks whose they are.

use std::{
    collections::{HashMap, VecDeque},
    io,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use futures_util::future::join_all;
use nova_client::{Client, Options};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, Take},
    net::TcpStream,
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::{sleep, timeout},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    limits::{Limits, Plan, RateLimit},
    live::Live,
    secret,
    time::DAY,
};

/// The database in which the console stores its own numbers.
pub const SYSTEM: Uuid = Uuid::nil();
/// How long a server can take to read its log before it counts as failed.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How many queries each database answers at the same time. Pages don't ask for more at once, as those would only wait.
pub const QUERIES_AT_ONCE: usize = 4;
/// Nova gives clients five seconds to finish, and then writes everything to disk.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESTARTS: u32 = 5;
const MAX_ANSWER_BYTES: u64 = 16 * 1024 * 1024;

pub struct Instance {
    pub client: Client,
    address: String,
    password: String,
    data_dir: PathBuf,
    disk: Mutex<(u64, Option<Instant>)>,
    pub writes: RateLimit,
    pub reads: RateLimit,
    /// Of the plan its owner had when it started. A new plan starts it again.
    pub limits: &'static Limits,
    pub live: Live,
    /// Counted since the last time that they were stored.
    pub points_written: AtomicU64,
    pub queries: AtomicU64,
    /// Microseconds of all answers together, and of the slowest one.
    pub answer_us: AtomicU64,
    pub slowest_us: AtomicU64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Stopped,
    Starting,
    Running,
    Failed(String),
    /// Its files are missing, and a backup is on its way. The text says why that takes longer.
    Restoring(Option<String>),
}

struct Slot {
    state: State,
    instance: Option<Arc<Instance>>,
    stop: Option<oneshot::Sender<oneshot::Sender<()>>>,
    restarts: u32,
    started: Instant,
}

pub struct Instances {
    nova_server: PathBuf,
    root: PathBuf,
    slots: Mutex<HashMap<Uuid, Slot>>,
    /// Databases without their files, and what is in the way of a backup. None of them starts, because what is written
    /// into an empty one would be in the way of its backup.
    lost: Mutex<HashMap<Uuid, Option<String>>>,
    /// Held while a database starts or stops, so that only one thing happens to it at a time.
    changes: Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>,
    crashed: mpsc::UnboundedSender<Uuid>,
    /// Which plan the owner of a database has. Set once, when everything else is ready.
    plans: std::sync::OnceLock<Box<dyn Fn(Uuid) -> Plan + Send + Sync>>,
}

impl Instances {
    pub async fn new(nova_server: &Path, root: &Path) -> anyhow::Result<Arc<Self>> {
        let help = Command::new(nova_server)
            .arg("--help")
            .output()
            .await
            .with_context(|| {
                format!(
                    "can't run {}. NOVA_SERVER has to name the program nova-server",
                    nova_server.display()
                )
            })?;
        if !String::from_utf8_lossy(&help.stdout).contains("--password-file") {
            bail!(
                "{} is too old. Build nova-server from the same version as this console",
                nova_server.display()
            );
        }
        tokio::fs::create_dir_all(root).await?;
        let (crashed, mut crashes) = mpsc::unbounded_channel();
        let instances = Arc::new(Self {
            nova_server: nova_server.canonicalize()?,
            root: root.canonicalize()?,
            slots: Mutex::default(),
            lost: Mutex::default(),
            changes: Mutex::default(),
            crashed,
            plans: std::sync::OnceLock::new(),
        });
        let supervisor = Arc::downgrade(&instances);
        tokio::spawn(async move {
            while let Some(id) = crashes.recv().await {
                let Some(instances) = supervisor.upgrade() else {
                    return;
                };
                tokio::spawn(async move { instances.restart(id).await });
            }
        });
        Ok(instances)
    }

    /// Tells how to find the plan of each database. Until then, every database starts with the limits of Free.
    pub fn find_plans_with(&self, plan_of: impl Fn(Uuid) -> Plan + Send + Sync + 'static) {
        let _ = self.plans.set(Box::new(plan_of));
    }

    /// Starts a running database again, so that it gets the limits of its owner's new plan.
    pub async fn take_new_plan(&self, id: Uuid) {
        self.while_still(id, async |_| ()).await;
    }

    pub fn state(&self, id: Uuid) -> State {
        if let Some(problem) = lock(&self.lost).get(&id) {
            return State::Restoring(problem.clone());
        }
        self.slots()
            .get(&id)
            .map_or(State::Stopped, |slot| slot.state.clone())
    }

    pub fn get(&self, id: Uuid) -> Option<Arc<Instance>> {
        self.slots().get(&id)?.instance.clone()
    }

    pub fn running(&self) -> Vec<(Uuid, Arc<Instance>)> {
        let slots = self.slots();
        let running = slots
            .iter()
            .filter_map(|(id, slot)| Some((*id, slot.instance.clone()?)));
        running.collect()
    }

    /// Starts a database, or does nothing if it is running.
    pub async fn start(&self, id: Uuid) -> anyhow::Result<Arc<Instance>> {
        let change = self.change(id);
        let _change = change.lock().await;
        self.slots().entry(id).and_modify(|slot| slot.restarts = 0);
        self.start_locked(id).await
    }

    /// Keeps a database from starting until it is settled where its data comes from.
    pub fn set_lost(&self, id: Uuid, problem: Option<String>) {
        lock(&self.lost).insert(id, problem);
    }

    /// Says what is in the way of a backup, unless the wait is over.
    pub fn set_problem(&self, id: Uuid, problem: &str) {
        if let Some(found) = lock(&self.lost).get_mut(&id) {
            *found = Some(problem.to_owned());
        }
    }

    pub fn is_lost(&self, id: Uuid) -> bool {
        lock(&self.lost).contains_key(&id)
    }

    /// Runs `work`, which puts the folder of a lost database in place, and lets it start from then on. Returns `None`
    /// if somebody else settled that before, or deleted the database.
    pub async fn settle<T>(
        &self,
        id: Uuid,
        work: impl AsyncFnOnce(&Path) -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let change = self.change(id);
        let _change = change.lock().await;
        if !self.is_lost(id) {
            return Ok(None);
        }
        let result = work(&self.directory(id)).await?;
        lock(&self.lost).remove(&id);
        Ok(Some(result))
    }

    /// Why nobody can use a database at the moment, for the programs that try.
    pub fn absence(&self, id: Uuid) -> &'static str {
        if self.is_lost(id) {
            "The database is being restored from its backup. Try again in a minute."
        } else {
            "The database isn't running. Start it in the console."
        }
    }

    async fn start_locked(&self, id: Uuid) -> anyhow::Result<Arc<Instance>> {
        if self.is_lost(id) {
            bail!("{id} is being restored");
        }
        if let Some(instance) = self.get(id) {
            return Ok(instance);
        }
        {
            let mut slots = self.slots();
            let slot = slots.entry(id).or_insert_with(|| Slot {
                state: State::Starting,
                instance: None,
                stop: None,
                restarts: 0,
                started: Instant::now(),
            });
            slot.state = State::Starting;
            slot.started = Instant::now();
        }
        match self.launch(id).await {
            Ok((instance, stop)) => {
                let mut slots = self.slots();
                if let Some(slot) = slots.get_mut(&id) {
                    slot.state = State::Running;
                    slot.instance = Some(Arc::clone(&instance));
                    slot.stop = Some(stop);
                }
                Ok(instance)
            }
            Err(error) => {
                warn!(database = %id, error = format!("{error:#}"), "a database didn't start");
                if let Some(slot) = self.slots().get_mut(&id) {
                    slot.state = State::Failed("The database didn't start.".to_owned());
                }
                Err(error)
            }
        }
    }

    /// Stops a database cleanly and waits until it has written everything to disk.
    pub async fn stop(&self, id: Uuid) {
        let change = self.change(id);
        let _change = change.lock().await;
        self.stop_locked(id).await;
    }

    /// Returns whether it was running.
    async fn stop_locked(&self, id: Uuid) -> bool {
        let slot = self.slots().remove(&id);
        let Some(stop) = slot.and_then(|slot| slot.stop) else {
            return false;
        };
        let (done, wait) = oneshot::channel();
        if stop.send(done).is_ok() {
            let _ = wait.await;
        }
        true
    }

    /// Runs `work` while the files of a database don't change. A running database stops for that time and starts
    /// again afterwards, and nobody can start, stop, or delete it meanwhile.
    pub async fn while_still<T>(&self, id: Uuid, work: impl AsyncFnOnce(&Path) -> T) -> T {
        let change = self.change(id);
        let _change = change.lock().await;
        let was_running = self.stop_locked(id).await;
        let result = work(&self.directory(id)).await;
        if was_running {
            let _ = self.start_locked(id).await;
        }
        result
    }

    /// The folder that holds every database.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn stop_all(&self) {
        let ids: Vec<_> = self.slots().keys().copied().collect();
        // They mostly wait for other processes, so one after the other would only take longer.
        join_all(ids.into_iter().map(|id| self.stop(id))).await;
    }

    /// Stops a database and deletes all its data.
    pub async fn delete(&self, id: Uuid) -> io::Result<()> {
        // So that no backup comes back for it.
        lock(&self.lost).remove(&id);
        self.stop(id).await;
        match tokio::fs::remove_dir_all(self.directory(id)).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Starts a server that ended by itself, a little later each time.
    async fn restart(&self, id: Uuid) {
        let restarts = {
            let mut slots = self.slots();
            let Some(slot) = slots.get_mut(&id) else {
                return;
            };
            slot.instance = None;
            slot.stop = None;
            slot.state = State::Starting;
            if slot.started.elapsed() > Duration::from_secs(600) {
                slot.restarts = 0;
            }
            slot.restarts += 1;
            slot.restarts
        };
        if restarts > MAX_RESTARTS {
            if let Some(slot) = self.slots().get_mut(&id) {
                slot.state =
                    State::Failed("The database stopped several times by itself.".to_owned());
            }
            return;
        }
        sleep(Duration::from_millis(250) * 2_u32.pow(restarts - 1)).await;
        let change = self.change(id);
        let _change = change.lock().await;
        // It may have been stopped or deleted in the meantime.
        if self.slots().contains_key(&id) {
            let _ = self.start_locked(id).await;
        }
    }

    async fn launch(
        &self,
        id: Uuid,
    ) -> anyhow::Result<(Arc<Instance>, oneshot::Sender<oneshot::Sender<()>>)> {
        let plan = self.plans.get().map_or(Plan::Free, |plan_of| plan_of(id));
        let limits = plan.limits();
        let directory = self.directory(id);
        tokio::fs::create_dir_all(&directory).await?;
        end_leftover(&directory).await;
        let password_file = directory.join("password");
        let password = match tokio::fs::read_to_string(&password_file).await {
            Ok(password) => password,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let password = secret::random()?;
                write_private(&password_file, &password).await?;
                password
            }
            Err(error) => return Err(error.into()),
        };
        // The port could be taken before Nova uses it. Then Nova ends, and the start fails cleanly.
        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?.to_string();
        let data_dir = directory.join("data");
        let mut child = Command::new(&self.nova_server)
            .arg("--no-banner")
            .args(["--listen", &address])
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--password-file")
            .arg(&password_file)
            .args(["--max-memory-bytes", &limits.memory_bytes.to_string()])
            .args(["--max-segment-points", "250000"])
            .args(["--max-segment-bytes", "16777216"])
            .args(["--max-series", &limits.series.to_string()])
            .args(["--max-series-per-metric", &limits.series.to_string()])
            .args(["--max-values-per-label", &limits.series.to_string()])
            .args(["--retention", &format!("{}d", limits.retention_ms / DAY)])
            .args(["--max-connections", "64"])
            .args(["--max-concurrent-queries", &QUERIES_AT_ONCE.to_string()])
            .args(["--max-query-series", &limits.query_series.to_string()])
            .args([
                "--max-query-scanned-points",
                &limits.query_points_read.to_string(),
            ])
            .args([
                "--max-query-result-points",
                &limits.query_points_returned.to_string(),
            ])
            .args(["--max-query-memory-bytes", "67108864"])
            .args(["--query-timeout-ms", &limits.query_ms.to_string()])
            // The console's own environment holds secrets that a database has no use for.
            .env_clear()
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(process) = child.id() {
            tokio::fs::write(directory.join("pid"), process.to_string()).await?;
        }
        let log = Arc::new(Mutex::new(VecDeque::new()));
        collect_log(child.stdout.take(), &log);
        collect_log(child.stderr.take(), &log);

        let client = match timeout(START_TIMEOUT, connect(&mut child, &address, &password)).await {
            Ok(Ok(client)) => client,
            failure => {
                let _ = child.kill().await;
                let log: Vec<String> = lock(&log).iter().cloned().collect();
                let reason = match failure {
                    Ok(Err(error)) => error.to_string(),
                    _ => "it took too long".to_owned(),
                };
                bail!("{reason}: {}", log.join(" | "));
            }
        };
        info!(database = %id, %address, "a database is running");
        let instance = Arc::new(Instance {
            client,
            address,
            password,
            data_dir,
            disk: Mutex::new((0, None)),
            writes: RateLimit::new(limits.writes_per_second),
            reads: RateLimit::new(limits.reads_per_second),
            limits,
            live: Live::default(),
            points_written: AtomicU64::new(0),
            queries: AtomicU64::new(0),
            answer_us: AtomicU64::new(0),
            slowest_us: AtomicU64::new(0),
        });
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(self.watch(id, child, stopped, log));
        Ok((instance, stop))
    }

    /// Waits until a server ends by itself, or ends it when asked to.
    fn watch(
        &self,
        id: Uuid,
        mut child: Child,
        stopped: oneshot::Receiver<oneshot::Sender<()>>,
        log: Arc<Mutex<VecDeque<String>>>,
    ) -> impl Future<Output = ()> + use<> {
        let crashed = self.crashed.clone();
        async move {
            tokio::select! {
                status = child.wait() => {
                    let log: Vec<String> = lock(&log).iter().cloned().collect();
                    warn!(database = %id, ?status, log = log.join(" | "), "a database ended by itself");
                    let _ = crashed.send(id);
                }
                Ok(done) = stopped => {
                    terminate(&child);
                    if timeout(STOP_TIMEOUT, child.wait()).await.is_err() {
                        warn!(database = %id, "a database didn't stop in time");
                        let _ = child.kill().await;
                    }
                    let _ = done.send(());
                }
            }
        }
    }

    fn directory(&self, id: Uuid) -> PathBuf {
        self.root.join(id.to_string())
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<Uuid, Slot>> {
        lock(&self.slots)
    }

    fn change(&self, id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(lock(&self.changes).entry(id).or_default())
    }
}

impl Instance {
    /// Sends one line and returns the line that Nova answers. For commands that Nova's client doesn't have.
    pub async fn ask(&self, command: &str) -> Result<String, nova_client::Error> {
        // Whatever follows a line break would be a command of its own, with all rights. Nothing that is sent here has one.
        if command.contains(['\n', '\r']) {
            let error = io::Error::new(io::ErrorKind::InvalidInput, "a command is one line");
            return Err(nova_client::Error::Lost(Arc::new(error)));
        }
        let exchange = async {
            let stream = TcpStream::connect(&self.address).await.map_err(lost)?;
            exchange(stream, &self.password, command).await
        };
        timeout(Duration::from_secs(15), exchange)
            .await
            .unwrap_or(Err(nova_client::Error::Timeout))
    }

    /// The size of all files, measured at most every two seconds.
    pub async fn disk_bytes(&self) -> u64 {
        const MAX_AGE: Duration = Duration::from_secs(2);
        let (bytes, measured) = *lock(&self.disk);
        if measured.is_some_and(|at| at.elapsed() < MAX_AGE) {
            return bytes;
        }
        let directory = self.data_dir.clone();
        let bytes = tokio::task::spawn_blocking(move || size_of(&directory))
            .await
            .unwrap_or(bytes);
        *lock(&self.disk) = (bytes, Some(Instant::now()));
        bytes
    }

    pub async fn memory_bytes(&self) -> Option<u64> {
        let info = self.client.info().await.ok()?;
        let fact = info.iter().find(|(name, _)| name == "memory_bytes");
        fact?.1.parse().ok()
    }

    pub fn count_query(&self, took_us: u64) {
        self.queries.fetch_add(1, Ordering::Relaxed);
        self.answer_us.fetch_add(took_us, Ordering::Relaxed);
        self.slowest_us.fetch_max(took_us, Ordering::Relaxed);
    }
}

fn lost(error: io::Error) -> nova_client::Error {
    nova_client::Error::Lost(Arc::new(error))
}

/// Logs in, sends one line, and returns the answer to it.
async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    password: &str,
    command: &str,
) -> Result<String, nova_client::Error> {
    let request = format!("AUTH {password}\n{command}\n");
    // A server without a place for this connection closes it at once, so sending can fail. What it said is still there.
    let sent = stream.write_all(request.as_bytes()).await;
    let mut answers = BufReader::new(stream.take(MAX_ANSWER_BYTES));
    let mut login = match (next_answer(&mut answers).await, sent) {
        (Ok(login), _) => login,
        (Err(_), Err(error)) => return Err(lost(error)),
        (Err(error), Ok(())) => return Err(error),
    };
    nova_protocol::read_first_line(&mut login);
    if login != "OK" {
        // Nothing is wrong with the command, so whoever sent it isn't told this as the answer to it.
        warn!(answer = login, "a database refused the console");
        return Err(lost(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            login,
        )));
    }
    let answer = next_answer(&mut answers).await?;
    match answer.strip_prefix("ERR ") {
        Some(error) => {
            let (code, message) = error.split_once(' ').unwrap_or((error, ""));
            Err(nova_client::Error::Refused {
                code: code.to_owned(),
                message: message.to_owned(),
            })
        }
        None => Ok(answer),
    }
}

/// Reads one line. One without its end isn't an answer: the rest of it could change what it says.
async fn next_answer<R: AsyncRead + Unpin>(
    answers: &mut BufReader<Take<R>>,
) -> Result<String, nova_client::Error> {
    let mut line = Vec::new();
    answers.read_until(b'\n', &mut line).await.map_err(lost)?;
    if line.pop_if(|last| *last == b'\n').is_none() {
        if answers.get_ref().limit() == 0 {
            return Err(nova_client::Error::Refused {
                code: "RESULT_LIMIT".to_owned(),
                message: "the answer is too long. Ask for less, for example with LIMIT".to_owned(),
            });
        }
        return Err(lost(io::ErrorKind::UnexpectedEof.into()));
    }
    line.pop_if(|last| *last == b'\r');
    String::from_utf8(line).map_err(|error| lost(io::Error::new(io::ErrorKind::InvalidData, error)))
}

/// Files can disappear while they are counted, because Nova merges them. Those count as nothing.
fn size_of(directory: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let sizes = entries.flatten().map(|entry| match entry.metadata() {
        Ok(metadata) if metadata.is_dir() => size_of(&entry.path()),
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    });
    sizes.sum()
}

async fn connect(child: &mut Child, address: &str, password: &str) -> anyhow::Result<Client> {
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("it ended with {status}");
        }
        let options = Options::new(address)
            .password(password)
            .retries(0)
            .answer_timeout(Duration::from_secs(15));
        if options.connect().await.is_ok() {
            // Points keep the time that the console gave them, so writing one twice changes nothing.
            let options = Options::new(address).password(password).repeat_writes(true);
            return Ok(options
                // An import takes six, and a page that asks many things at once should not wait for it.
                .max_connections(16)
                .answer_timeout(Duration::from_secs(15))
                .connect()
                .await?);
        }
        sleep(Duration::from_millis(20)).await;
    }
}

/// Ends a server that is still running because the console was killed.
async fn end_leftover(directory: &Path) {
    let pid_file = directory.join("pid");
    let Ok(pid) = tokio::fs::read_to_string(&pid_file).await else {
        return;
    };
    let Some(process) = pid
        .trim()
        .parse()
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let is_ours = async || {
        let arguments = ["-ww", "-o", "command=", "-p", pid.trim()];
        let output = Command::new("ps").args(arguments).output().await;
        // The number may belong to another program by now.
        output.is_ok_and(|output| {
            String::from_utf8_lossy(&output.stdout).contains(&*directory.to_string_lossy())
        })
    };
    if is_ours().await {
        let _ = rustix::process::kill_process(process, rustix::process::Signal::TERM);
        for _ in 0..300 {
            if !is_ours().await {
                break;
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}

fn terminate(child: &Child) {
    let process = child.id().and_then(|id| i32::try_from(id).ok());
    if let Some(process) = process.and_then(rustix::process::Pid::from_raw) {
        let _ = rustix::process::kill_process(process, rustix::process::Signal::TERM);
    }
}

/// Reads what a server says, so that it never waits for a reader, and keeps the last lines.
fn collect_log(
    output: Option<impl AsyncRead + Unpin + Send + 'static>,
    log: &Arc<Mutex<VecDeque<String>>>,
) {
    let Some(output) = output else { return };
    let log = Arc::clone(log);
    tokio::spawn(async move {
        let mut lines = BufReader::new(output).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut log = lock(&log);
            if log.len() == 10 {
                log.pop_front();
            }
            log.push_back(line);
        }
    });
}

async fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await?;
    file.write_all(text.as_bytes()).await?;
    file.sync_all().await
}

/// A panic elsewhere can't leave these values half changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use nova_client::Error;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{MAX_ANSWER_BYTES, exchange};

    /// Asks a server that sends this and then closes the connection.
    async fn ask(answers: &str) -> Result<String, Error> {
        let (console, mut server) = tokio::io::duplex(1024);
        let answers = answers.to_owned();
        let served = tokio::spawn(async move {
            server.write_all(answers.as_bytes()).await.ok();
            let mut asked = String::new();
            server.shutdown().await.ok();
            server.read_to_string(&mut asked).await.ok();
            asked
        });
        let answer = exchange(console, "secret", "LIST METRICS").await;
        assert_eq!(served.await.unwrap(), "AUTH secret\nLIST METRICS\n");
        answer
    }

    #[tokio::test]
    async fn the_answer_is_that_of_the_command() {
        assert_eq!(ask("OK\nNAMES 1 cpu\n").await.unwrap(), "NAMES 1 cpu");
        assert_eq!(ask("OK\r\nPONG\r\n").await.unwrap(), "PONG");
        let refused = ask("OK\nERR SCAN_LIMIT too much\n").await.unwrap_err();
        let Error::Refused { code, message } = refused else {
            panic!("{refused}");
        };
        assert_eq!((&*code, &*message), ("SCAN_LIMIT", "too much"));
    }

    /// Otherwise a full server looks like one that is gone, and a wrong password like a mistake in the command.
    #[tokio::test]
    async fn a_refused_login_is_no_answer_to_the_command() {
        for (answers, reason) in [
            (nova_protocol::NO_PLACE, "TOO_MANY_CONNECTIONS"),
            ("ERR WRONGPASS no\nERR NOAUTH log in\n", "WRONGPASS"),
            ("ERR WRONGPASS no\n", "WRONGPASS"),
            // Something else than Nova.
            ("HTTP/1.1 400 Bad Request\nOK\n", "HTTP/1.1"),
        ] {
            let error = ask(answers).await.unwrap_err();
            assert!(matches!(error, Error::Lost(_)), "{error:?}");
            assert!(format!("{error:?}").contains(reason), "{error:?}");
        }
    }

    #[tokio::test]
    async fn a_part_of_an_answer_is_none() {
        for answers in ["", "OK", "OK\n", "OK\nNAMES 2 cpu"] {
            let error = ask(answers).await.unwrap_err();
            assert!(matches!(error, Error::Lost(_)), "{answers}: {error:?}");
        }
        let long = format!("OK\n{}\n", "x".repeat(MAX_ANSWER_BYTES as usize));
        let error = ask(&long).await.unwrap_err();
        let Error::Refused { code, .. } = error else {
            panic!("{error:?}");
        };
        assert_eq!(code, "RESULT_LIMIT");
    }
}
