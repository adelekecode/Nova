//! What the server knows about itself: what it counted and timed, and whether it works.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};

use nova_engine::{
    DiskStatus, Durability, Engine, EngineMetrics, EngineStatus, GivenUpSegment, SegmentWait,
    UtcTime,
};
use nova_metrics::{Counter, Durations, Exposition, Gauge, Labels};
use nova_protocol::Command;

use crate::{
    Certificate, GIT_SHA, PROFILE, RUSTC_VERSION, ServerLimits, SharedEngine, VERSION,
    admin::{Audit, AuditSettings},
    backups,
    commands::one_line,
    connection::Unsent,
    incoming::Incoming,
    logins::{Account, Logins},
    pressure::Pressure,
    problems::Problem,
    replication::{Hub, Report, two_primaries_text},
    rollups,
    slots::Slots,
    waiting::WaitingReads,
};

/// Observes a server from before it opens its database until it has stopped.
///
/// Give it to [`crate::serve_monitored`] and to [`crate::serve_status`].
#[derive(Debug)]
pub struct Monitor {
    started: Instant,
    started_at: SystemTime,
    phase: Mutex<Phase>,
    /// What the server serves now. A replica serves another engine once it put a copy in place.
    serving: Mutex<Option<Arc<Serving>>>,
    /// What all clients share. Nothing until the server serves them.
    clients: Mutex<Option<ClientLimits>>,
    /// Whether the task that stores writes has ended. Each start of serving has its own, so that the end of an earlier
    /// one, as when a replica starts again with a copy, doesn't count.
    writer: Mutex<WriterEnd>,
    /// Why changed files with passwords or certificates can't be used.
    reload_failure: Mutex<Option<String>>,
    /// What the server listens on. Nothing until it does.
    addresses: OnceLock<ShownAddresses>,
    /// Why the start waits for room on the disk, while it does.
    room: Mutex<Option<String>>,
    pub(crate) metrics: ServerMetrics,
    /// What was done with administrative commands.
    pub(crate) audit: Arc<Audit>,
    /// How short memory is.
    pub(crate) pressure: Pressure,
    /// The memory of reads that wait for their turn.
    pub(crate) waiting_reads: WaitingReads,
    /// The turns of queries, so that tests can take them.
    #[cfg(test)]
    pub(crate) turns: OnceLock<Arc<tokio::sync::Semaphore>>,
}

/// Set once the task that stores writes has ended, also when a panic ended it.
#[derive(Clone, Debug, Default)]
pub(crate) struct WriterEnd(Arc<AtomicBool>);

impl WriterEnd {
    pub(crate) fn report(&self) {
        self.0.store(true, Relaxed);
    }

    fn has_happened(&self) -> bool {
        self.0.load(Relaxed)
    }
}

/// The limits that all clients share, with what counts how often they took effect.
#[derive(Clone, Debug)]
pub(crate) struct ClientLimits {
    /// The memory for answers that wait for clients.
    pub answers: Arc<Unsent>,
    /// The memory for requests that have only partly arrived.
    pub incoming: Arc<Incoming>,
    /// The places for connections.
    pub slots: Arc<Slots>,
    /// The memory for requests over HTTP, if there is an address for them.
    #[cfg(feature = "http")]
    pub requests: Option<crate::http::RequestMemory>,
}

/// Which addresses there are, and whether connections to them are encrypted.
#[derive(Debug)]
pub struct ShownAddresses {
    pub is_plain: bool,
    pub is_encrypted: bool,
    /// Whether HTTP is encrypted, if there is an address for it.
    pub http: Option<bool>,
    /// The certificate for all that are encrypted.
    pub certificate: Option<Certificate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Starting,
    Running,
    Stopping,
}

#[derive(Debug)]
struct Serving {
    /// Weak, so that monitoring never keeps the database open.
    engine: Weak<Engine>,
    limits: ServerLimits,
    /// Who may connect, if not everyone may.
    logins: Option<Arc<Logins>>,
    /// Weak, so that monitoring never keeps it either.
    replication: Option<Weak<Hub>>,
}

/// Writes how many users there are, what those with limits hold, and which names each one can learn exist, although
/// it may not read them.
fn describe_users(
    logins: &Logins,
    engine: &nova_engine::Engine,
    line: &mut impl FnMut(&str, &dyn std::fmt::Display),
) {
    line("users", &logins.users());
    // Only those with a limit, so that a file with many users doesn't make this long.
    for account in logins
        .accounts()
        .iter()
        .filter(|account| account.is_limited())
    {
        line(
            &format!("user_{}", account.name()),
            &describe_account(account),
        );
    }
    for account in logins.accounts() {
        if let Some(hidden) = account.view(engine).as_deref().and_then(describe_hidden) {
            line(&format!("user_{}_hidden", account.name()), &hidden);
        }
    }
}

/// Describes for people how clients reach the server.
fn describe_addresses(
    addresses: &ShownAddresses,
    line: &mut impl FnMut(&str, &dyn std::fmt::Display),
) {
    let encryption = match (addresses.is_plain, addresses.is_encrypted) {
        (true, true) => "on one of two addresses",
        (false, true) => "always",
        (_, false) => "none",
    };
    line("encryption", &encryption);
    let certificate = addresses.certificate.as_ref();
    if let Some(until) = certificate.and_then(Certificate::valid_until) {
        line("certificate", &certificate_validity(until, now_seconds()));
    }
    let http = match addresses.http {
        Some(true) => "on, encrypted",
        Some(false) => "on, not encrypted",
        None => "off",
    };
    line("http", &http);
}

/// Says how short memory is, for the status.
const fn memory_level(level: u8) -> &'static str {
    match level {
        0 => "no",
        1 => "a little, so queries use less",
        2 => "yes, so no series are created and large requests are refused",
        _ => "very, so the oldest queries are stopped and slow clients closed",
    }
}

impl Default for Monitor {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            started_at: SystemTime::now(),
            phase: Mutex::new(Phase::Starting),
            serving: Mutex::default(),
            clients: Mutex::default(),
            writer: Mutex::default(),
            reload_failure: Mutex::default(),
            addresses: OnceLock::new(),
            room: Mutex::default(),
            metrics: ServerMetrics::default(),
            audit: Arc::default(),
            pressure: Pressure::default(),
            waiting_reads: WaitingReads::default(),
            #[cfg(test)]
            turns: OnceLock::new(),
        }
    }
}

impl Monitor {
    /// Remembers administrative commands as the settings say. If there is a file for them, a thread that writes it
    /// starts.
    #[must_use]
    pub fn new(audit: &AuditSettings) -> Self {
        Self {
            audit: Arc::new(Audit::new(audit)),
            ..Self::default()
        }
    }

    pub(crate) fn start(
        &self,
        engine: &SharedEngine,
        limits: ServerLimits,
        logins: Option<Arc<Logins>>,
        replication: Option<&Arc<Hub>>,
    ) {
        if let Some(hub) = replication {
            hub.record_in(&self.audit);
        }
        *self.lock_serving() = Some(Arc::new(Serving {
            engine: SharedEngine::downgrade(engine),
            limits,
            logins,
            replication: replication.map(Arc::downgrade),
        }));
        *self.lock_phase() = Phase::Running;
    }

    fn lock_serving(&self) -> MutexGuard<'_, Option<Arc<Serving>>> {
        self.serving.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serving(&self) -> Option<Arc<Serving>> {
        self.lock_serving().clone()
    }

    fn replication(&self) -> Option<Arc<Hub>> {
        self.serving()?.replication.as_ref()?.upgrade()
    }

    /// Shows the limits that all clients share from now on.
    pub(crate) fn watch_clients(&self, clients: ClientLimits) {
        *self.lock_clients() = Some(clients);
    }

    fn lock_clients(&self) -> MutexGuard<'_, Option<ClientLimits>> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn clients(&self) -> Option<ClientLimits> {
        self.lock_clients().clone()
    }

    pub(crate) fn show_addresses(&self, addresses: ShownAddresses) {
        let _ = self.addresses.set(addresses);
    }

    pub(crate) fn stop(&self) {
        *self.lock_phase() = Phase::Stopping;
    }

    /// Says that the server will start serving again, as a replica does once it received a copy.
    pub(crate) fn start_again(&self) {
        *self.lock_serving() = None;
        *self.lock_phase() = Phase::Starting;
    }

    /// Says why changed files with passwords or certificates can't be used, or that they are.
    pub(crate) fn report_reload(&self, failure: Option<String>) {
        *self.lock_reload() = failure;
    }

    #[cfg(test)]
    pub(crate) fn reload_failure(&self) -> Option<String> {
        self.lock_reload().clone()
    }

    fn lock_reload(&self) -> MutexGuard<'_, Option<String>> {
        let failure = self.reload_failure.lock();
        failure.unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns what a new task that stores writes reports its end to. From now on, only its end counts.
    pub(crate) fn writer_starts(&self) -> WriterEnd {
        let end = WriterEnd::default();
        *self.writer.lock().unwrap_or_else(PoisonError::into_inner) = end.clone();
        end
    }

    fn writer_has_ended(&self) -> bool {
        let end = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        end.has_happened()
    }

    #[cfg(test)]
    pub(crate) fn report_writer_stopped(&self) {
        self.writer.lock().unwrap().report();
    }

    fn lock_phase(&self) -> MutexGuard<'_, Phase> {
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn engine(&self) -> Option<SharedEngine> {
        self.serving()?.engine.upgrade()
    }

    /// Says why the start waits for room on the disk, or with `None` that it doesn't anymore. A restart wouldn't help,
    /// so the server stays healthy meanwhile, but isn't ready.
    pub fn wait_for_room(&self, why: Option<String>) {
        *self.room.lock().unwrap_or_else(PoisonError::into_inner) = why;
    }

    fn room(&self) -> Option<String> {
        self.room
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Fails if only a restart can make the server work again.
    pub(crate) fn health(&self) -> Result<(), &'static str> {
        self.fatal_problem().map_or(Ok(()), |(_, text)| Err(text))
    }

    /// Returns what only a restart can repair.
    fn fatal_problem(&self) -> Option<(Problem, &'static str)> {
        if *self.lock_phase() != Phase::Running {
            return None;
        }
        if self.writer_has_ended() {
            return Some((Problem::WriterStopped, WRITER_STOPPED));
        }
        let engine = self.engine();
        // Never the whole status, which waits for the memory: an orchestrator restarts a server whose check doesn't answer.
        let is_stopped = engine.is_some_and(|engine| !engine.is_background_running());
        is_stopped.then_some((Problem::BackgroundStopped, BACKGROUND_STOPPED))
    }

    /// Fails unless the server accepts commands.
    ///
    /// A full disk doesn't count. Reads still work then, and clients that stopped writing wouldn't find out
    /// when there is space again.
    pub(crate) fn readiness(&self) -> Result<(), &'static str> {
        match *self.lock_phase() {
            Phase::Starting if self.room().is_some() => return Err("waiting for room on the disk"),
            Phase::Starting => return Err("starting"),
            Phase::Stopping => return Err("stopping"),
            Phase::Running => {}
        }
        self.health()?;
        self.replication().map_or(Ok(()), |hub| hub.readiness())
    }

    /// Like [`Self::readiness`], and fails unless this server is the primary, with a lease if failover is on.
    pub(crate) fn primary_readiness(&self) -> Result<(), &'static str> {
        self.readiness()?;
        self.replication()
            .map_or(Ok(()), |hub| hub.primary_readiness())
    }

    /// Describes the server for people.
    pub(crate) fn describe(&self) -> String {
        let mut text = String::new();
        let mut line = |name: &str, value: &dyn std::fmt::Display| {
            // Some of it comes from other servers, or names files.
            text.push_str(&one_line(format!("{name}: {value}")));
            text.push('\n');
        };
        line("state", &self.readiness().err().unwrap_or("ready"));
        line("version", &VERSION);
        line("build", &format_args!("{GIT_SHA} ({PROFILE})"));
        line("rustc", &RUSTC_VERSION);
        line("uptime_seconds", &self.started.elapsed().as_secs());
        if let Some(why) = self.room() {
            line("waiting_for_room", &why);
        }

        if let (Some(serving), Some(engine)) = (self.serving(), self.engine()) {
            let limits = &serving.limits;
            let metrics = &self.metrics;
            let status = engine.status();
            let connections = metrics.connections.get();
            line(
                "connections",
                &format_args!("{connections} of {}", limits.max_connections),
            );
            line(
                "connections_before_login",
                &metrics.connections_before_login.get(),
            );
            if let Some(clients) = self.clients() {
                clients.describe(&self.pressure, &mut line);
            }
            let password = serving.logins.as_ref().map_or("none", |_| "needed");
            line("password", &password);
            if let Some(logins) = &serving.logins {
                describe_users(logins, &engine, &mut line);
            }
            if let Some(addresses) = self.addresses.get() {
                describe_addresses(addresses, &mut line);
            }
            #[cfg(feature = "http")]
            if let Some((ago, refused)) = metrics.prometheus.describe() {
                let ago = ago.as_secs();
                line(
                    "prometheus",
                    &format_args!("last request {ago} seconds ago, {refused} samples refused"),
                );
            }
            let queries = metrics.queries_running.get();
            line(
                "queries_running",
                &format_args!(
                    "{queries} of {}",
                    self.pressure
                        .concurrent_queries(limits.concurrent_queries().number)
                ),
            );
            line("memory_level", &memory_level(self.pressure.level()));
            let engine_limits = engine.limits();
            line(
                "series",
                &format_args!("{} of {}", status.series, engine_limits.series.series),
            );
            line(
                "memory_bytes",
                &format_args!(
                    "{} of {}",
                    status.memory_bytes, engine_limits.memory.total_bytes
                ),
            );
            line("memory_allocator", &crate::heaps::describe());
            if let Some(usage) = crate::heaps::allocated() {
                line(
                    "memory_allocator_bytes",
                    &format_args!(
                        "{} allocated, {} active, {} resident",
                        usage.allocated, usage.active, usage.resident
                    ),
                );
            }
            line("durability", &engine.durability());
            if engine.durability() == Durability::Fast {
                let (age, limit) = (status.unsynced_for, engine.max_unsynced());
                line(
                    "unsynced_ms",
                    &format_args!("{} of {}", age.as_millis(), limit.as_millis()),
                );
            }
            self.describe_data(&engine, &status, &mut line);
            if let Some(hub) = self.replication() {
                for (name, value) in hub.report().describe() {
                    line(&name, &value);
                }
            }
        }
        text
    }

    /// Describes the data and the disk, for [`Monitor::describe`].
    fn describe_data(
        &self,
        engine: &SharedEngine,
        status: &EngineStatus,
        line: &mut impl FnMut(&str, &dyn std::fmt::Display),
    ) {
        line("retention", &engine.default_retention());
        line("retention_rules", &engine.retention_rules().len());
        for rollup in rollups::describe(engine) {
            line("rollup", &rollup);
        }
        line("deletions_waiting", &status.waiting_deletions);
        line("points", &status.points);
        line("segments_waiting", &status.sealed_segments);
        line("segments_on_disk", &status.disk_segments);
        line("merges_waiting", &status.merges_waiting);
        line("merge_waiting_bytes", &status.merge_waiting_bytes);
        line("segments_unusable", &status.unusable_segments);
        line("gaps", &status.gaps);
        line("points_missing", &status.missing_points);
        line("segment_file_bytes", &status.disk_bytes);
        if !status.damaged_logs.is_empty() {
            let kept: u64 = status.damaged_logs.iter().map(|log| log.kept_bytes).sum();
            line("damaged_logs", &status.damaged_logs.len());
            line("damaged_log_file_bytes", &kept);
        }
        if let Some(disk) = &status.disk {
            line("log_file_bytes", &disk.log_bytes);
            if disk.kept_log_bytes > 0 {
                line("kept_log_file_bytes", &disk.kept_log_bytes);
            }
            line(
                "disk_free_bytes",
                &format_args!("{} of {}", disk.free_bytes, disk.size_bytes),
            );
        }
        let mut problems = self.problems(status);
        if let Some(hub) = self.replication() {
            let report = hub.report();
            problems.extend(replica_problem(&report));
            problems.extend(
                report
                    .old_primary_writes
                    .as_deref()
                    .map(|old| (Problem::TwoPrimaries, two_primaries_text(old))),
            );
            problems.extend(report.unstored.map(|why| (Problem::StateUnstored, why)));
        }
        if engine.backup_directory().is_some() {
            let backups = engine.backup_status();
            for (name, value) in backups::describe(&backups) {
                line(name, &value);
            }
            problems.extend(backups::problems(&backups));
        }
        for (problem, text) in problems {
            line("problem", &format_args!("{text}; see {}", problem.page()));
        }
    }

    fn problems(&self, status: &EngineStatus) -> Vec<(Problem, String)> {
        let mut problems = Vec::new();
        if let Some((problem, text)) = self.fatal_problem() {
            problems.push((problem, text.to_owned()));
        }
        if let Some(failure) = &*self.lock_reload() {
            let text = format!(
                "changed passwords or certificates can't be used, so the old ones still are: {}",
                failure.replace('\n', " ")
            );
            problems.push((Problem::ReloadFailed, text));
        }
        if let Some(text) = self.audit.problem() {
            problems.push((Problem::AuditFileFailed, text));
        }
        for (problem, what, failure) in [
            (
                Problem::WriteFailed,
                "the last write failed",
                &status.log_failure,
            ),
            (
                Problem::SyncFailed,
                "acknowledged writes are not durable, and new ones are refused",
                &status.sync_failure,
            ),
            (
                Problem::CheckpointFailed,
                "points cannot be moved from memory to disk",
                &status.checkpoint_failure,
            ),
            (
                Problem::MergeFailed,
                "segments cannot be merged, or expired or deleted points cannot be removed",
                &status.merge_failure,
            ),
            (
                Problem::RollupFailed,
                "the values of rollups cannot be calculated or stored, so the points that they need don't expire",
                &status.rollup_failure,
            ),
            (
                Problem::DiskUnknown,
                "the space left on the disk is unknown",
                &status.disk_failure,
            ),
        ] {
            if let Some(failure) = failure {
                let text = format!("{what}: {}", failure.replace('\n', " "));
                problems.push((problem, text));
            }
        }
        if let Some(usage) = &status.memory_shortage {
            let text = format!(
                "writes are refused or may be soon, because points have too little memory: of {} bytes, series take {}, \
                 the indexes of segments {}, and points {}. Raise max_memory_bytes, or shorten the retention",
                usage.limit, usage.series, usage.segment_indexes, usage.points
            );
            problems.push((Problem::MemoryShort, text));
        }
        if let Some(warning) = &status.series_warning {
            problems.push((Problem::ManySeries, warning.clone()));
        }
        problems.extend(missing_segments(status).map(|text| (Problem::SegmentsMissing, text)));
        // A replica may still have the points of the primary's segments.
        let has_replicas = self
            .replication()
            .is_some_and(|hub| !hub.replicas().is_empty());
        problems.extend(given_up_problems(status, has_replicas));
        problems.extend(damaged_blocks(status).map(|text| (Problem::DamagedBlocks, text)));
        for log in &status.damaged_logs {
            // A missing log has nothing that could be kept.
            let text = if log.writes == 0 && log.kept_bytes == 0 {
                format!("the writes in {} are lost, because {}", log.log, log.reason)
            } else {
                format!(
                    "writes can be missing from {}, because {}. Its {} intact writes with {} points are in the \
                     database, and its files are kept with {} bytes",
                    log.log, log.reason, log.writes, log.points, log.kept_bytes
                )
            };
            problems.push((Problem::DamagedLog, text));
        }
        let certificate = self.addresses.get().and_then(|it| it.certificate.as_ref());
        let certificate = certificate.and_then(Certificate::problem);
        problems.extend(certificate.map(|text| (Problem::Certificate, text)));
        if status.is_waiting_for_room {
            problems.push((Problem::WaitingForRoom, WAITING_FOR_ROOM.to_owned()));
        }
        if let Some(disk) = &status.disk {
            problems.extend(disk_problem(disk));
            let age = disk.checked_at.elapsed();
            if age > DISK_STATUS_MAX_AGE {
                let text = format!(
                    "the disk doesn't answer: its free space is from {} seconds ago",
                    age.as_secs()
                );
                problems.push((Problem::DiskNotAnswering, text));
            }
        }
        problems
    }

    /// Returns every metric in the format named by [`Exposition::CONTENT_TYPE`].
    pub(crate) fn exposition(&self) -> String {
        let mut text = Exposition::default();
        text.info(
            "nova_build",
            "The running program.",
            &[
                ("version", VERSION),
                ("commit", GIT_SHA),
                ("rustc", RUSTC_VERSION),
                ("profile", PROFILE),
            ],
        );
        let started = self.started_at.duration_since(SystemTime::UNIX_EPOCH);
        text.gauge(
            "nova_start_time_seconds",
            "When the server started, as a Unix timestamp.",
            started.unwrap_or(Duration::ZERO).as_secs_f64(),
        );
        text.gauge(
            "nova_ready",
            "Whether the server accepts commands.",
            u8::from(self.readiness().is_ok()),
        );
        if let Some(usage) = crate::heaps::allocated() {
            text.gauge(
                "nova_allocator_allocated_bytes",
                "Memory in blocks that Nova uses now, as jemalloc counts it.",
                usage.allocated,
            );
            text.gauge(
                "nova_allocator_active_bytes",
                "Memory in pages that hold blocks in use. Above the allocated bytes by the free room between them.",
                usage.active,
            );
            text.gauge(
                "nova_allocator_resident_bytes",
                "Memory in pages that jemalloc has from the system, with freed pages that it hasn't given back yet.",
                usage.resident,
            );
            text.gauge(
                "nova_allocator_retained_bytes",
                "Memory that jemalloc has given back to the system, but keeps as addresses for later.",
                usage.retained,
            );
        }
        text.gauge(
            "nova_memory_level",
            "How short memory is on the machine: 0 if it isn't, up to 3. Nova uses less at each level.",
            self.pressure.level(),
        );
        let certificate = self.addresses.get().and_then(|it| it.certificate.as_ref());
        if let Some(until) = certificate.and_then(Certificate::valid_until) {
            text.gauge(
                "nova_certificate_expiry_timestamp_seconds",
                "Until when clients accept the certificate of the server, as a Unix timestamp.",
                until,
            );
        }
        self.metrics.write(&mut text);
        if let Some(serving) = self.serving() {
            write_query_limits(serving.limits, &self.pressure, &mut text);
            let limit = WaitingReads::share(serving.limits.max_waiting_bytes);
            self.waiting_reads
                .write_metrics(self.pressure.shared_bytes(limit), &mut text);
        }
        if let Some(clients) = self.clients() {
            clients.write(&self.pressure, &mut text);
        }
        if let Some(logins) = self.serving().and_then(|serving| serving.logins.clone()) {
            write_user_metrics(&logins.accounts(), &mut text);
        }
        if let Some(engine) = self.engine() {
            let report = self.replication().map(|hub| hub.report());
            write_engine_metrics(engine.metrics(), &mut text);
            let failing = Failing {
                reload: self.lock_reload().is_some(),
                audit_file: (self.audit.has_file()).then(|| self.audit.problem().is_some()),
                replication: report.as_ref().map(Report::is_failing),
                failover: report.as_ref().and_then(Report::is_failover_failing),
            };
            write_engine_status(&engine, failing, &mut text);
            if let Some(report) = &report {
                report.write_metrics(&mut text);
            }
            rollups::write_metrics(&engine, &mut text);
            if engine.backup_directory().is_some() {
                write_backup_metrics(&engine, &mut text);
            }
        }
        text.finish()
    }
}

/// Returns the time now, in seconds since 1970.
fn now_seconds() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

/// Says how long a certificate that is valid until a time, in seconds since 1970, is valid still.
fn certificate_validity(until: u64, now: u64) -> String {
    if until <= now {
        return "expired".to_owned();
    }
    match (until - now) / (24 * 60 * 60) {
        0 => "valid for less than a day".to_owned(),
        1 => "valid for 1 more day".to_owned(),
        days => format!("valid for {days} more days"),
    }
}

/// Says that segments can't be read, if there are any whose points are still needed.
fn missing_segments(status: &EngineStatus) -> Option<String> {
    let missing = status.missing_segments;
    if missing == 0 {
        return None;
    }
    let mut text = format!(
        "{} can't be read, so answers lack {} points",
        backups::segments(missing as u64),
        if missing == 1 { "its" } else { "their" }
    );
    match status.unlisted_segments {
        0 => {}
        1 if missing == 1 => text.push_str(". Nothing says which series it had"),
        unlisted => {
            let _ = write!(text, ". Nothing says which series {unlisted} of them had");
        }
    }
    Some(text)
}

/// Says, for each segment that can't be read, when it is given up, and which segments were given up.
fn given_up_problems(
    status: &EngineStatus,
    has_replicas: bool,
) -> impl Iterator<Item = (Problem, String)> + '_ {
    let waits = status
        .waiting_segments
        .iter()
        .map(move |wait| describe_wait(wait, has_replicas));
    let given_up = status.given_up_segments.iter().map(describe_given_up);
    waits
        .chain(given_up)
        .map(|text| (Problem::SegmentsMissing, text))
}

/// Says how long a segment has been tried, and when it is given up, with the ways to keep its points.
fn describe_wait(wait: &SegmentWait, has_replicas: bool) -> String {
    let path = format!("the segment {}", wait.path.display());
    let tried = match wait.hours {
        0 => String::new(),
        1 => ", tried for 1 hour".to_owned(),
        hours => format!(", tried for {hours} hours"),
    };
    let text = match (&wait.not_counted, wait.gives_up_at_ms) {
        (Some(reason), _) => format!("{path}{tried}: it isn't given up, since {reason}"),
        (None, _) if wait.is_held => format!(
            "{path}{tried}: it isn't given up, since this server follows a primary. A new copy from there brings its \
             points back"
        ),
        (None, Some(at)) => format!(
            "{path}{tried}: given up at about {} unless it can be read by then, and its points then count as lost. \
             To keep them, put the file back, or restore a backup",
            UtcTime::from_millis(at)
        ),
        (None, None) => {
            format!("{path}{tried}: never given up, since give_up_lost_files_days is 0")
        }
    };
    if has_replicas && !wait.is_held {
        return format!(
            "{text}. A replica may still have the points: REPLICA PROMOTE on it saves them"
        );
    }
    text
}

/// Says that a segment was given up since the start, and where its files are kept.
fn describe_given_up(segment: &GivenUpSegment) -> String {
    let kept: Vec<_> = segment
        .kept
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let kept = match &kept[..] {
        [] => "Nothing was left of its files".to_owned(),
        kept => format!(
            "What was left of its files is kept as {}",
            kept.join(" and ")
        ),
    };
    format!(
        "segment {} was given up after {} hours of failed tries, so answers lack up to {} of its points. {kept}",
        segment.number, segment.hours, segment.points
    )
}

/// Says which blocks of segments in use are damaged. Once `nova-server repair` has taken them out, their notes stay,
/// and answers still say that points are missing, but there is nothing left to do.
fn damaged_blocks(status: &EngineStatus) -> Option<String> {
    let (blocks, points) = status.damaged_blocks;
    match blocks {
        0 => None,
        1 => Some(format!(
            "a block of a segment is damaged, so answers lack up to {points} points"
        )),
        _ => Some(format!(
            "{blocks} blocks of segments are damaged, so answers lack up to {points} points"
        )),
    }
}

/// How long a replica may not follow before it is a problem. A restart or an update of the primary takes less, and so
/// does a vote for a new one with failover, so these never show a line. The metric `nova_failing` shows it at once.
const NOT_FOLLOWING_PROBLEM: Duration = Duration::from_secs(60);

/// Says why a replica hasn't followed its primary for a while.
fn replica_problem(report: &Report) -> Option<(Problem, String)> {
    let primary = report.primary.as_ref()?;
    let ms = primary.not_following_ms?;
    if u128::from(ms) < NOT_FOLLOWING_PROBLEM.as_millis() {
        return None;
    }
    let why = match (&primary.failure, &primary.room) {
        (_, Some(room)) => format!(
            "its copy needs {} bytes on the disk, which has {} free",
            room.needed, room.free
        ),
        (Some(failure), None) => failure.replace('\n', " "),
        (None, None) => "it hears nothing from the primary".to_owned(),
    };
    let text = format!(
        "this replica hasn't followed its primary {} for {} seconds: {why}. It tries again by itself",
        primary.address,
        ms / 1000
    );
    Some((Problem::ReplicaNotFollowing, text))
}

/// Says how little space the disk has, if it has too little.
fn disk_problem(disk: &DiskStatus) -> Option<(Problem, String)> {
    let free = disk.free_bytes;
    if disk.minimum.is_reached {
        let resume = disk.minimum.ends_at();
        let text = format!(
            "writes are refused because the disk is almost full: {free} bytes are left, and it takes {resume} \
             (min_free_disk_bytes and a quarter)"
        );
        Some((Problem::DiskFull, text))
    } else if disk.warning.is_reached {
        let limit = disk.warning.bytes;
        let text = format!(
            "the disk is filling up: {free} bytes are left, and the warning starts at {limit} \
             (warn_free_disk_bytes)"
        );
        Some((Problem::DiskFillingUp, text))
    } else {
        None
    }
}

/// The disk is looked at every second, unless it hangs.
const DISK_STATUS_MAX_AGE: Duration = Duration::from_secs(30);

const WAITING_FOR_ROOM: &str = "the disk has too little space to merge segments or to clean them of expired or \
                                deleted points; segments without any points left are still deleted";
const WRITER_STOPPED: &str = "the task that stores writes has ended; restart the server";
const BACKGROUND_STOPPED: &str = "a background thread has ended; restart the server";

/// A kind of request, as it appears in metrics.
#[derive(Clone, Copy, Debug)]
pub enum RequestKind {
    Ping,
    Write,
    Batch,
    Range,
    Query,
    Explain,
    Retention,
    List,
    Top,
    Memory,
    Delete,
    Backup,
    Audit,
    Rollup,
    Info,
    /// `REPLICA`, which shows or changes the role in replication.
    Replica,
    /// A series was created without points.
    Create,
    /// `HELLO`, and what clients of Redis ask about the connection itself.
    Connection,
    /// A login, also as a part of `HELLO`.
    Auth,
    /// The request could not be parsed.
    Invalid,
    /// Points that came over HTTP.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    HttpWrite,
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    HttpQuery,
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    PrometheusWrite,
    /// A query in the language of Prometheus.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    PromqlQuery,
    /// What programs for Prometheus ask besides queries.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    PromqlList,
}

impl RequestKind {
    /// The names, in the order of the variants.
    const NAMES: [&str; 25] = [
        "ping",
        "write",
        "batch",
        "range",
        "query",
        "explain",
        "retention",
        "list",
        "top",
        "memory",
        "delete",
        "backup",
        "audit",
        "rollup",
        "info",
        "replica",
        "create",
        "connection",
        "auth",
        "invalid",
        "http_write",
        "http_query",
        "prometheus_write",
        "promql_query",
        "promql_list",
    ];

    const fn name(self) -> &'static str {
        Self::NAMES[self as usize]
    }
}

impl From<&Command> for RequestKind {
    fn from(command: &Command) -> Self {
        match command {
            Command::Ping => Self::Ping,
            Command::Write { .. } => Self::Write,
            Command::Batch { .. } => Self::Batch,
            Command::Range { .. } => Self::Range,
            Command::Query(_) => Self::Query,
            Command::Explain(_) | Command::Preview(_) => Self::Explain,
            Command::Retention(_) => Self::Retention,
            Command::Rollup(_) => Self::Rollup,
            Command::List(_) => Self::List,
            Command::Top(_) => Self::Top,
            Command::Memory(_) => Self::Memory,
            Command::Delete(_) => Self::Delete,
            Command::Backup(_) => Self::Backup,
            Command::Audit(_) => Self::Audit,
            Command::Info => Self::Info,
        }
    }
}

/// What the server counted and timed since it started.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    pub connections: Gauge,
    /// Those that still have to log in.
    pub connections_before_login: Gauge,
    /// Those that use HTTP. They are connections too.
    pub http_connections: Gauge,
    #[cfg(feature = "http")]
    pub prometheus: crate::http::PrometheusMetrics,
    pub connections_accepted: Counter,
    /// Writes that their connection stored, because no other write was waiting.
    pub writes_without_writer: Counter,
    #[cfg(feature = "tls")]
    pub tls_failures: crate::tls::Failures,
    pub queries_running: Gauge,
    /// Time that queries waited for others before they ran.
    pub query_wait: Durations,
    /// Points that successful queries read.
    pub query_points_scanned: Counter,
    /// Queries whose answers lack points that can't be read, also if they were refused because of that.
    pub incomplete_answers: Counter,
    /// Indexed by [`RequestKind`].
    requests: [RequestMetrics; RequestKind::NAMES.len()],
    /// By the name of the request and the error's code, which both have few different values.
    errors: Mutex<BTreeMap<(&'static str, &'static str), u64>>,
    /// What was used in queries of Prometheus and isn't supported. The names are from a fixed list.
    unsupported: Mutex<BTreeMap<&'static str, u64>>,
}

#[derive(Debug, Default)]
pub struct RequestMetrics {
    pub duration: Durations,
    pub running: Gauge,
}

impl ServerMetrics {
    pub const fn request(&self, kind: RequestKind) -> &RequestMetrics {
        &self.requests[kind as usize]
    }

    /// Counts an error response to a request.
    pub fn count_error(&self, kind: RequestKind, code: &'static str) {
        self.count(kind.name(), code);
    }

    /// Counts an error response that ended a connection.
    pub fn count_connection_error(&self, code: &'static str) {
        self.count("none", code);
    }

    /// Counts a query that was refused because Nova doesn't support something in it.
    #[cfg_attr(not(feature = "http"), allow(dead_code))]
    pub fn count_unsupported(&self, name: &'static str) {
        *self.lock_unsupported().entry(name).or_default() += 1;
    }

    fn lock_unsupported(&self) -> MutexGuard<'_, BTreeMap<&'static str, u64>> {
        self.unsupported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn count(&self, request: &'static str, code: &'static str) {
        *self.lock_errors().entry((request, code)).or_default() += 1;
    }

    fn lock_errors(&self) -> MutexGuard<'_, BTreeMap<(&'static str, &'static str), u64>> {
        self.errors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, text: &mut Exposition) {
        text.gauge(
            "nova_connections",
            "Open client connections.",
            self.connections.get(),
        );
        text.gauge(
            "nova_connections_before_login",
            "Open client connections that still have to log in.",
            self.connections_before_login.get(),
        );
        text.gauge(
            "nova_http_connections",
            "Open client connections that use HTTP.",
            self.http_connections.get(),
        );
        #[cfg(feature = "http")]
        self.prometheus.write(text);
        text.counter(
            "nova_connections_accepted",
            "Client connections that were accepted.",
            self.connections_accepted.get(),
        );
        text.counter(
            "nova_writes_without_writer",
            "Writes that their connection stored, because no other write was waiting.",
            self.writes_without_writer.get(),
        );

        let labels = RequestKind::NAMES.map(|name| [("command", name)]);
        let requests = || labels.iter().map(|label| &label[..]).zip(&self.requests);
        text.histograms(
            "nova_command_duration_seconds",
            "Time from reading a command to having its response.",
            requests().map(|(labels, request)| (labels, &request.duration)),
        );
        text.gauges(
            "nova_commands_in_progress",
            "Commands being executed, including those that wait.",
            requests().map(|(labels, request)| (labels, request.running.get())),
        );
        let errors = self.lock_errors().clone();
        let errors: Vec<_> = errors
            .into_iter()
            .map(|((command, code), count)| ([("command", command), ("code", code)], count))
            .collect();
        text.counters(
            "nova_errors",
            "Error responses.",
            errors
                .iter()
                .map(|(labels, count)| (labels as Labels, count)),
        );

        let unsupported = self.lock_unsupported().clone();
        let unsupported: Vec<_> = unsupported
            .into_iter()
            .map(|(name, count)| ([("name", name)], count))
            .collect();
        text.counters(
            "nova_promql_unsupported",
            "Queries in PromQL that were refused because Nova doesn't support something in them.",
            unsupported
                .iter()
                .map(|(labels, count)| (labels as Labels, count)),
        );

        text.gauge(
            "nova_queries_running",
            "Queries that run and no longer wait for others.",
            self.queries_running.get(),
        );
        text.histogram(
            "nova_query_wait_seconds",
            "Time that queries waited for others before they ran.",
            &self.query_wait,
        );
        text.counter(
            "nova_query_points_scanned",
            "Points that successful queries read.",
            self.query_points_scanned.get(),
        );
        text.counter(
            "nova_incomplete_answers",
            "Queries whose answers lack points that can't be read, also if they were refused because of that.",
            self.incomplete_answers.get(),
        );
    }
}

impl ClientLimits {
    /// Says how close clients are to the limits, and how often these took effect.
    fn describe(&self, pressure: &Pressure, line: &mut impl FnMut(&str, &dyn std::fmt::Display)) {
        let Self { answers, slots, .. } = self;
        line(
            "connections_over_limit",
            &format_args!(
                "{} refused, {} closed to make room, {} closed before login",
                slots.refused(),
                slots.evicted(),
                slots.evicted_guests()
            ),
        );
        line(
            "answers_waiting",
            &format_args!(
                "{} bytes of {}, {} found no room, {} given up",
                answers.bytes(),
                answers.limit(),
                answers.without_room(),
                answers.refused()
            ),
        );
        line("request_buffers", &self.incoming.describe(pressure));
        #[cfg(feature = "http")]
        if let Some(requests) = &self.requests {
            line("http_bodies", &requests.describe(pressure));
        }
    }

    fn write(&self, pressure: &Pressure, text: &mut Exposition) {
        let Self { answers, slots, .. } = self;
        text.gauge(
            "nova_max_connections",
            "How many client connections can be open at once: max_connections, or fewer if the system allows fewer open \
             files.",
            slots.max(),
        );
        text.counter(
            "nova_connections_refused",
            "Client connections that were refused because there were as many as nova_max_connections, and none was idle.",
            slots.refused(),
        );
        let evicted = [
            ([("limit", "max_connections")], slots.evicted()),
            ([("limit", "before_login")], slots.evicted_guests()),
        ];
        text.counters(
            "nova_connections_evicted",
            "Client connections that were closed to make room for others: idle ones, and ones that hadn't logged in.",
            evicted.iter().map(|(labels, count)| (labels as Labels, *count)),
        );
        text.gauge(
            "nova_waiting_bytes",
            "Memory for answers that wait for clients, without the first 64 KiB of each connection.",
            answers.bytes(),
        );
        text.gauge(
            "nova_max_waiting_bytes",
            "How much memory answers may take that wait for clients. Less while memory is short on the machine.",
            answers.limit(),
        );
        text.counter(
            "nova_answers_without_room",
            "Answers that didn't fit into nova_max_waiting_bytes, and waited for room or for their turn to go on without.",
            answers.without_room(),
        );
        text.counter(
            "nova_answers_refused",
            "Answers that didn't fit into nova_max_waiting_bytes in time, so their query was refused or their connection \
             closed.",
            answers.refused(),
        );
        self.incoming.write(text, pressure);
        #[cfg(feature = "http")]
        if let Some(requests) = &self.requests {
            requests.write(text, pressure);
        }
    }
}

/// Says what the connections of a user hold, and what it may.
fn describe_account(account: &Account) -> String {
    let limit =
        |max: Option<usize>| max.map_or_else(|| "no limit".to_owned(), |max| format!("of {max}"));
    let (connections, waiting) = (account.connections(), account.waiting().bytes());
    format!(
        "{connections} connections {}, {} refused, {waiting} bytes waiting {}, {} answers found no room, {} given up",
        limit(account.max_connections()),
        account.refused(),
        limit(account.max_waiting_bytes()),
        account.waiting().without_room(),
        account.waiting().refused(),
    )
}

/// Says which names fit the metrics of a user but are calculated from others, at most ten of them, or nothing if there
/// are none.
fn describe_hidden(view: &crate::users::View) -> Option<String> {
    let (count, text) = crate::logins::some_names(view.hidden().iter());
    if count == 0 {
        return None;
    }
    Some(format!(
        "{text}: fit its metrics, but are calculated from others, so it is refused them and can learn only that they exist"
    ))
}

/// Writes what the users with limits hold. Users without any are left out, so that many of them don't make it long.
fn write_user_metrics(accounts: &[Arc<Account>], text: &mut Exposition) {
    let limited: Vec<_> = accounts
        .iter()
        .filter(|account| account.is_limited())
        .collect();
    if limited.is_empty() {
        return;
    }
    let names: Vec<_> = limited
        .iter()
        .map(|account| [("user", account.name())])
        .collect();
    let each = || names.iter().map(|labels| &labels[..]).zip(&limited);
    text.gauges(
        "nova_user_connections",
        "Connections that are logged in as a user with a limit.",
        each().map(|(labels, account)| (labels, account.connections())),
    );
    text.gauges(
        "nova_user_max_connections",
        "How many connections a user may have at once, its max_connections. Users without it are left out.",
        each().filter_map(|(labels, account)| Some((labels, account.max_connections()?))),
    );
    text.counters(
        "nova_user_connections_refused",
        "Logins that were refused because their user had as many connections as its max_connections allows.",
        each().map(|(labels, account)| (labels, account.refused())),
    );
    text.gauges(
        "nova_user_waiting_bytes",
        "Memory for answers that wait for the clients of a user with a limit, counted as for max_waiting_bytes.",
        each().map(|(labels, account)| (labels, account.waiting().bytes())),
    );
    text.gauges(
        "nova_user_max_waiting_bytes",
        "How much memory answers may take that wait for the clients of a user, its max_waiting_bytes. Users without it \
         are left out.",
        each().filter_map(|(labels, account)| Some((labels, account.max_waiting_bytes()?))),
    );
    text.counters(
        "nova_user_answers_without_room",
        "Answers that didn't fit into the max_waiting_bytes of their user, and waited for room or for their turn to go \
         on without.",
        each().map(|(labels, account)| (labels, account.waiting().without_room())),
    );
    text.counters(
        "nova_user_answers_refused",
        "Answers that didn't fit into the max_waiting_bytes of their user in time, so their query was refused or their \
         connection closed.",
        each().map(|(labels, account)| (labels, account.waiting().refused())),
    );
}

fn write_engine_metrics(metrics: &EngineMetrics, text: &mut Exposition) {
    text.counter(
        "nova_points_written",
        "Points that were stored and acknowledged.",
        metrics.points_written.get(),
    );
    text.histogram(
        "nova_log_append_duration_seconds",
        "Time to write each group to the log, and to synchronize it unless the durability is fast.",
        &metrics.log_append_seconds,
    );
    text.histogram(
        "nova_log_append_writes",
        "Writes in each group that was stored together.",
        &metrics.log_append_writes,
    );
    text.counter(
        "nova_log_written_bytes",
        "Bytes added to logs.",
        metrics.log_bytes.get(),
    );
    text.counter(
        "nova_log_append_failures",
        "Groups of writes that could not be stored.",
        metrics.log_failures.get(),
    );
    text.histogram(
        "nova_log_sync_duration_seconds",
        "Time of each synchronization of writes that were acknowledged before it.",
        &metrics.log_sync_seconds,
    );
    text.counter(
        "nova_log_sync_failures",
        "Failed attempts to synchronize writes that were acknowledged before.",
        metrics.log_sync_failures.get(),
    );
    write_repair_metrics(metrics, text);
    text.counter(
        "nova_memory_wait_seconds",
        "Time that writes waited for points to move from memory to disk.",
        metrics.memory_wait.total().as_secs_f64(),
    );
    text.histogram(
        "nova_checkpoint_wait_seconds",
        "Time that each segment in memory waited until writing it to disk started.",
        &metrics.checkpoint_wait_seconds,
    );
    text.histogram(
        "nova_checkpoint_duration_seconds",
        "Time to write each segment from memory to disk.",
        &metrics.checkpoint_seconds,
    );
    text.counter(
        "nova_checkpoint_written_bytes",
        "Bytes of the segments written from memory.",
        metrics.checkpoint_bytes.get(),
    );
    text.counter(
        "nova_checkpoint_failures",
        "Failed attempts to move points from memory to disk.",
        metrics.checkpoint_failures.get(),
    );
    text.histogram(
        "nova_merge_duration_seconds",
        "Time to merge segments on disk into each new one.",
        &metrics.merge_seconds,
    );
    text.counter(
        "nova_merge_written_bytes",
        "Bytes of the segments written by merges.",
        metrics.merge_bytes.get(),
    );
    text.counter(
        "nova_merge_failures",
        "Failed attempts to merge segments.",
        metrics.merge_failures.get(),
    );
    write_removal_metrics(metrics, text);
    write_read_metrics(metrics, text);
}

/// Files that were damaged or missing, and what became of them.
fn write_repair_metrics(metrics: &EngineMetrics, text: &mut Exposition) {
    text.counter(
        "nova_copies_healed",
        "Copies of small files, such as the manifest, that were missing, damaged, or older at a start, and were written again from the other copy.",
        metrics.copies_healed.get(),
    );
    text.counter(
        "nova_segments_given_up",
        "Segments whose files stayed missing or damaged for so long that they were given up while the server ran.",
        metrics.segments_given_up.get(),
    );
    text.counter(
        "nova_log_cut_bytes",
        "Bytes that a start cut from the end of a log, because they were damaged and never synchronized.",
        metrics.log_bytes_cut.get(),
    );
    text.counter(
        "nova_damaged_logs_removed",
        "Damaged logs whose kept files Nova deleted, the oldest first, because the disk was full.",
        metrics.damaged_logs_removed.get(),
    );
    text.counter(
        "nova_index_copies_repaired",
        "Copies of the indexes of segments that were damaged, or of other segments, and were written again from the segments.",
        metrics.index_copies_repaired.get(),
    );
}

fn write_read_metrics(metrics: &EngineMetrics, text: &mut Exposition) {
    text.counter(
        "nova_blocks_read",
        "Blocks that reads needed from segments on disk.",
        metrics.blocks_read.get(),
    );
    text.counter(
        "nova_reads_repeated",
        "Blocks that were damaged when read, and were read again after the system forgot its cached copy.",
        metrics.reads_repeated.get(),
    );
}

fn write_backup_metrics(engine: &Engine, text: &mut Exposition) {
    text.counter(
        "nova_backup_bytes",
        "Bytes of complete backups.",
        engine.metrics().backup_bytes.get(),
    );
    text.counter(
        "nova_backup_failures",
        "Backups that failed.",
        engine.metrics().backup_failures.get(),
    );
    backups::write_metrics(&engine.backup_status(), text);
}

fn write_removal_metrics(metrics: &EngineMetrics, text: &mut Exposition) {
    text.counter(
        "nova_points_expired",
        "Points that were removed because their retention had passed.",
        metrics.expired_points.get(),
    );
    text.counter(
        "nova_series_expired",
        "Series that were removed because none of their points was left.",
        metrics.expired_series.get(),
    );
    text.counter(
        "nova_deletions",
        "Deletions that were accepted.",
        metrics.deletions.get(),
    );
    text.counter(
        "nova_points_deleted",
        "Points that were removed from memory and disk because they were deleted.",
        metrics.deleted_points.get(),
    );
    text.counter(
        "nova_series_deleted",
        "Series that were removed because the last of their points were deleted.",
        metrics.deleted_series.get(),
    );
}

/// Tasks of the server, not the engine, for `nova_failing`.
#[derive(Clone, Copy)]
struct Failing {
    reload: bool,
    /// Only with a file for the record of commands.
    audit_file: Option<bool>,
    /// Only with replication.
    replication: Option<bool>,
    /// Only with automatic failover.
    failover: Option<bool>,
}

/// Says how many segments may be given up, and how soon the first is.
fn write_give_up_status(status: &EngineStatus, text: &mut Exposition) {
    let left = status
        .waiting_segments
        .iter()
        .filter_map(|wait| wait.hours_left);
    text.gauge(
        "nova_segments_to_give_up",
        "Segments that can't be read, and whose failed tries count toward giving them up.",
        left.clone().count(),
    );
    text.gauge(
        "nova_give_up_hours_left",
        "The fewest hours of failed tries left before one of those segments is given up, or 0 if there are none.",
        left.min().unwrap_or(0),
    );
}

/// Writes how many queries may run, and what each may use, as it is now.
fn write_query_limits(limits: ServerLimits, pressure: &Pressure, text: &mut Exposition) {
    text.gauge(
        "nova_max_concurrent_queries",
        "How many queries may run at once. Fewer while memory is short on the machine.",
        pressure.concurrent_queries(limits.concurrent_queries().number),
    );
    text.gauge(
        "nova_max_query_memory_bytes",
        "How much memory one query may use. Less while memory is short on the machine.",
        pressure.query_limits(limits.query).max_memory_bytes,
    );
}

fn write_series_status(engine: &Engine, status: &EngineStatus, text: &mut Exposition) {
    text.gauge("nova_metric_names", "Distinct metrics.", status.metrics);
    text.gauge("nova_series", "Stored series.", status.series);
    text.gauge(
        "nova_max_series",
        "How many series there may be. max_memory_bytes can allow fewer.",
        engine.limits().series.series,
    );
    text.gauge(
        "nova_series_nearly_full",
        "Whether there are nearly as many series as max_series or max_memory_bytes allow.",
        u8::from(status.series_warning.is_some()),
    );
}

fn write_engine_status(engine: &Engine, failing: Failing, text: &mut Exposition) {
    let status = engine.status();
    write_series_status(engine, &status, text);
    text.gauge(
        "nova_points",
        "Stored points. Replaced, expired, and deleted ones count until they are removed.",
        status.points,
    );
    text.gauge(
        "nova_memory_bytes",
        "Estimated memory for series, their descriptions, points, the indexes of segments, and segments that are written or merged.",
        status.memory_bytes,
    );
    text.gauge(
        "nova_memory_limit_bytes",
        "Memory at which writes have to wait.",
        engine.limits().memory.total_bytes,
    );
    text.gauge(
        "nova_memory_short",
        "Whether series and the indexes of segments leave too little memory for points.",
        u8::from(status.memory_shortage.is_some()),
    );
    text.gauge(
        "nova_segments_waiting",
        "Segments in memory that wait to be moved to disk.",
        status.sealed_segments,
    );
    text.gauge("nova_segments", "Segments on disk.", status.disk_segments);
    text.gauge(
        "nova_merges_waiting",
        "Merges of segments that would run one after the other if no new segments came.",
        status.merges_waiting,
    );
    text.gauge(
        "nova_merge_waiting_bytes",
        "Bytes of the segments that those merges would read.",
        status.merge_waiting_bytes,
    );
    text.gauge(
        "nova_unusable_segments",
        "Segments on disk that can't be read. Answers that need them say that they are incomplete.",
        status.unusable_segments,
    );
    text.gauge(
        "nova_gaps",
        "Blocks of points that can't be read, and that answers which need them leave out.",
        status.gaps,
    );
    text.gauge(
        "nova_points_missing",
        "Points in blocks that can't be read, as far as the indexes say.",
        status.missing_points,
    );
    write_give_up_status(&status, text);
    text.gauge(
        "nova_segment_file_bytes",
        "Size of the segments on disk.",
        status.disk_bytes,
    );
    text.gauge(
        "nova_damaged_logs",
        "Logs in which writes can be missing. Nova keeps them until someone deletes them.",
        status.damaged_logs.len(),
    );
    text.gauge(
        "nova_damaged_log_file_bytes",
        "Size of the files that are kept for damaged logs.",
        status
            .damaged_logs
            .iter()
            .map(|log| log.kept_bytes)
            .sum::<u64>(),
    );
    text.gauge(
        "nova_deletions_waiting",
        "Deletions with points that may still be in a file. Reads leave them out.",
        status.waiting_deletions,
    );
    text.gauge(
        "nova_unsynced_seconds",
        "Age of the oldest acknowledged write that losing power would undo.",
        status.unsynced_for.as_secs_f64(),
    );
    if engine.durability() == Durability::Fast {
        text.gauge(
            "nova_max_unsynced_seconds",
            "How old an acknowledged write may become before it is synchronized.",
            engine.max_unsynced().as_secs_f64(),
        );
    }
    if let Some(disk) = &status.disk {
        write_disk_status(disk, text);
    }
    write_failing(&status, failing, text);
}

fn write_failing(status: &EngineStatus, failing: Failing, text: &mut Exposition) {
    let tasks = [
        ("log", status.log_failure.is_some()),
        ("sync", status.sync_failure.is_some()),
        ("checkpoint", status.checkpoint_failure.is_some()),
        ("merge", status.merge_failure.is_some()),
        ("reload", failing.reload),
        ("rollup", status.rollup_failure.is_some()),
    ];
    let audit_file = failing
        .audit_file
        .map(|is_failing| ("audit_file", is_failing));
    let replication = failing
        .replication
        .map(|is_failing| ("replication", is_failing));
    let failover = failing.failover.map(|is_failing| ("failover", is_failing));
    let failing = tasks
        .into_iter()
        .chain(audit_file)
        .chain(replication)
        .chain(failover);
    let failing: Vec<_> = failing
        .map(|(task, is_failing)| ([("task", task)], u8::from(is_failing)))
        .collect();
    text.gauges(
        "nova_failing",
        "Whether the last attempt at a task failed.",
        failing
            .iter()
            .map(|(labels, is_failing)| (labels as Labels, is_failing)),
    );
}

fn write_disk_status(disk: &DiskStatus, text: &mut Exposition) {
    text.gauge(
        "nova_log_file_bytes",
        "Size of the logs on disk.",
        disk.log_bytes,
    );
    text.gauge(
        "nova_disk_free_bytes",
        "Bytes that Nova can still write to the disk with the database.",
        disk.free_bytes,
    );
    text.gauge(
        "nova_disk_size_bytes",
        "Size of the disk with the database.",
        disk.size_bytes,
    );
    let limits = [("warning", disk.warning), ("minimum", disk.minimum)]
        .map(|(name, limit)| ([("limit", name)], limit));
    text.gauges(
        "nova_disk_limit_bytes",
        "Free bytes below which the disk counts as low, or 0 for no limit.",
        limits
            .iter()
            .map(|(labels, limit)| (labels as Labels, limit.bytes)),
    );
    text.gauges(
        "nova_disk_low",
        "Whether less space is left than a limit.",
        limits
            .iter()
            .map(|(labels, limit)| (labels as Labels, u8::from(limit.is_reached))),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nova_engine::{DiskLimits, Engine, EngineOptions};
    use nova_types::Point;
    use tempfile::tempdir;

    use super::{BACKGROUND_STOPPED, Monitor, RequestKind, WRITER_STOPPED};
    use crate::{
        ServerLimits,
        writer::{Parts, WriteQueue},
    };

    #[test]
    fn the_status_says_when_a_segment_is_given_up_and_how_to_keep_it() {
        let mut wait = nova_engine::SegmentWait {
            number: 3,
            path: "segments/00000000000000000003.seg".into(),
            hours: 2,
            since_ms: Some(0),
            gives_up_at_ms: Some(7 * 24 * 60 * 60 * 1000),
            not_counted: None,
            is_held: false,
            hours_left: Some(166),
        };
        assert_eq!(
            super::describe_wait(&wait, false),
            "the segment segments/00000000000000000003.seg, tried for 2 hours: given up at about \
             1970-01-08 00:00:00 UTC unless it can be read by then, and its points then count as lost. To keep them, put \
             the file back, or restore a backup"
        );
        wait.not_counted = Some("the disk is out of reach".to_owned());
        wait.gives_up_at_ms = None;
        assert_eq!(
            super::describe_wait(&wait, false),
            "the segment segments/00000000000000000003.seg, tried for 2 hours: it isn't given up, since the disk is \
             out of reach"
        );
        wait.not_counted = None;
        wait.is_held = true;
        assert_eq!(
            super::describe_wait(&wait, false),
            "the segment segments/00000000000000000003.seg, tried for 2 hours: it isn't given up, since this server \
             follows a primary. A new copy from there brings its points back"
        );
        wait.is_held = false;
        wait.gives_up_at_ms = Some(0);
        assert!(super::describe_wait(&wait, true).ends_with("REPLICA PROMOTE on it saves them"));
        let given_up = nova_engine::GivenUpSegment {
            number: 3,
            kept: vec!["segments/00000000000000000003.index.lost-1".into()],
            hours: 168,
            points: 40,
            at_ms: 0,
        };
        assert_eq!(
            super::describe_given_up(&given_up),
            "segment 3 was given up after 168 hours of failed tries, so answers lack up to 40 of its points. What was \
             left of its files is kept as segments/00000000000000000003.index.lost-1"
        );
    }

    #[test]
    fn an_expired_certificate_isnt_valid_for_0_more_days() {
        const DAY: u64 = 24 * 60 * 60;
        let now = 1_800_000_000;
        assert_eq!(super::certificate_validity(now - 23 * DAY, now), "expired");
        assert_eq!(super::certificate_validity(now, now), "expired");
        assert_eq!(
            super::certificate_validity(now + 60, now),
            "valid for less than a day"
        );
        assert_eq!(
            super::certificate_validity(now + DAY + 60, now),
            "valid for 1 more day"
        );
        assert_eq!(
            super::certificate_validity(now + 30 * DAY, now),
            "valid for 30 more days"
        );
    }

    #[test]
    fn only_a_running_server_can_be_unhealthy() {
        let directory = tempdir().unwrap();
        // The disk that runs this test may be almost full.
        let options = EngineOptions {
            disk: DiskLimits::OFF,
            ..EngineOptions::default()
        };
        let engine = Engine::open_with_options(directory.path(), options);
        let engine = Arc::new(engine.unwrap());
        let monitor = Monitor::default();
        assert_eq!(
            (monitor.health(), monitor.readiness()),
            (Ok(()), Err("starting"))
        );
        monitor.start(&engine, ServerLimits::default(), None, None);
        assert_eq!((monitor.health(), monitor.readiness()), (Ok(()), Ok(())));
        assert!(!monitor.describe().contains("problem"));

        monitor.report_writer_stopped();
        assert_eq!(monitor.health(), Err(WRITER_STOPPED));
        assert_eq!(monitor.readiness(), Err(WRITER_STOPPED));
        assert!(monitor.describe().contains(&format!(
            "problem: {WRITER_STOPPED}; see docs/guides/problems/writer-stopped.md\n"
        )));
        assert_ne!(WRITER_STOPPED, BACKGROUND_STOPPED);

        // It also ends when the server stops, which is not a reason to kill it.
        monitor.stop();
        assert_eq!(
            (monitor.health(), monitor.readiness()),
            (Ok(()), Err("stopping"))
        );
    }

    /// An orchestrator restarts a server whose health check doesn't answer, so neither check waits for the memory, which
    /// a write or a merge can hold.
    #[test]
    fn health_and_readiness_answer_while_the_memory_is_held() {
        let directory = tempdir().unwrap();
        let options = EngineOptions {
            disk: DiskLimits::OFF,
            ..EngineOptions::default()
        };
        let engine = Arc::new(Engine::open_with_options(directory.path(), options).unwrap());
        let monitor = Monitor::default();
        monitor.start(&engine, ServerLimits::default(), None, None);
        let held = engine.hold_memory_for_writing();
        let (answer, answered) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let answers = (
                    monitor.health(),
                    monitor.readiness(),
                    monitor.primary_readiness(),
                );
                let _ = answer.send(answers);
            });
            let answers = answered.recv_timeout(std::time::Duration::from_secs(5));
            drop(held);
            assert_eq!(answers, Ok((Ok(()), Ok(()), Ok(()))));
        });
    }

    #[test]
    fn every_line_of_the_status_is_its_own() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Monitor::default();
        monitor.start(&engine, ServerLimits::default(), None, None);
        monitor.report_reload(Some("no file\nstate: made up\r\u{1b}[2J".to_owned()));
        let text = monitor.describe();
        assert!(text.contains(r"state: made up\r\u{1b}[2J"), "{text}");
        let states = text.lines().filter(|line| line.starts_with("state: "));
        assert_eq!(states.count(), 1, "{text}");
    }

    #[test]
    fn it_shows_when_there_are_nearly_too_many_series() {
        let directory = tempdir().unwrap();
        let mut limits = nova_engine::EngineLimits::default();
        limits.series.series = 1;
        let engine = Arc::new(Engine::open_with_limits(directory.path(), limits).unwrap());
        let monitor = Monitor::default();
        monitor.start(&engine, ServerLimits::default(), None, None);
        let is_shown = |is_full: u8| {
            let metrics = monitor.exposition();
            assert!(metrics.contains("\nnova_memory_short 0\n"), "{metrics}");
            assert!(!metrics.contains("_total_total"), "{metrics}");
            metrics.contains(&format!("\nnova_series_nearly_full {is_full}\n"))
        };
        assert!(is_shown(0) && !monitor.describe().contains("problem"));
        engine
            .write("cpu".parse().unwrap(), &Point::new(1, 1.0))
            .unwrap();
        assert!(is_shown(1));
        let text = monitor.describe();
        assert!(text.contains("problem: there are 1 series"), "{text}");
        // Nobody has to restart the server for this.
        assert_eq!((monitor.health(), monitor.readiness()), (Ok(()), Ok(())));
    }

    #[tokio::test]
    async fn the_end_of_the_write_task_is_noticed() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Arc::new(Monitor::default());
        monitor.start(&engine, ServerLimits::default(), None, None);
        let (queue, task) = WriteQueue::start(Arc::clone(&engine), Arc::clone(&monitor));
        let write = nova_engine::PreparedWrite::point("cpu".parse().unwrap(), Point::new(1, 1.0));
        let parts = Parts::Ready(vec![write.unwrap()]);
        for commit in queue.submit(parts).await {
            commit.unwrap().wait().await.unwrap();
        }
        assert!(monitor.health().is_ok());
        drop(queue);
        task.await.unwrap();
        assert_eq!(monitor.health(), Err(WRITER_STOPPED));
    }

    /// A replica that received a copy serves again in the same process, with another write task.
    #[tokio::test]
    async fn only_the_write_task_of_the_current_round_counts() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Arc::new(Monitor::default());
        let (first, first_task) = WriteQueue::start(Arc::clone(&engine), Arc::clone(&monitor));
        monitor.start(&engine, ServerLimits::default(), None, None);
        monitor.stop();
        monitor.start_again();
        assert_eq!(
            (monitor.health(), monitor.readiness()),
            (Ok(()), Err("starting"))
        );
        let (second, second_task) = WriteQueue::start(Arc::clone(&engine), Arc::clone(&monitor));
        monitor.start(&engine, ServerLimits::default(), None, None);
        // The first may even end after the second began.
        drop(first);
        first_task.await.unwrap();
        assert_eq!((monitor.health(), monitor.readiness()), (Ok(()), Ok(())));
        drop(second);
        second_task.await.unwrap();
        assert_eq!(monitor.health(), Err(WRITER_STOPPED));
    }

    #[test]
    fn monitoring_does_not_keep_the_database_open() {
        let directory = tempdir().unwrap();
        let engine = Arc::new(Engine::open(directory.path()).unwrap());
        let monitor = Monitor::default();
        monitor.start(&engine, ServerLimits::default(), None, None);
        assert!(monitor.exposition().contains("\nnova_series 0\n"));
        drop(engine);
        assert!(Engine::open(directory.path()).is_ok());
        assert!(!monitor.exposition().contains("nova_series"));
        assert!(monitor.describe().starts_with("state: ready\n"));
    }

    #[test]
    fn every_kind_of_request_has_its_own_name() {
        let kind = |text| RequestKind::from(&nova_protocol::parse(text).unwrap()).name();
        for (text, name) in [
            ("PING", "ping"),
            ("WRITE cpu 1 1", "write"),
            ("BATCH cpu 1 1", "batch"),
            ("RANGE cpu 1 1", "range"),
            ("QUERY cpu 1 1", "query"),
            ("EXPLAIN QUERY cpu 1 1", "explain"),
            ("RETENTION", "retention"),
            ("LIST METRICS", "list"),
            ("TOP METRICS", "top"),
            ("MEMORY", "memory"),
            ("DELETE cpu ALL", "delete"),
            ("INFO", "info"),
        ] {
            assert_eq!(kind(text), name);
        }
        assert_eq!(RequestKind::Connection.name(), "connection");
        assert_eq!(RequestKind::Invalid.name(), "invalid");
    }

    #[test]
    fn users_with_limits_are_shown() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("users.toml");
        let password = crate::Password::generate().unwrap();
        let rights = [crate::users::Right::Read];
        let user = |name| crate::users::describe_user(name, &rights, &password).unwrap();
        let text = format!(
            "{}max_connections = 3\n{}max_waiting_bytes = 1000\n{}",
            user("a"),
            user("b"),
            user("c")
        );
        std::fs::write(&file, text).unwrap();
        let users = crate::users::Users::new(None).with_file(&file).unwrap();
        let accounts = crate::logins::Logins::new(&users).unwrap().accounts();
        let _seat = accounts[0].take_seat().unwrap();
        let shown: Vec<_> = accounts
            .iter()
            .map(|account| super::describe_account(account))
            .collect();
        assert_eq!(
            shown,
            [
                "1 connections of 3, 0 refused, 0 bytes waiting no limit, 0 answers found no room, 0 given up",
                "0 connections no limit, 0 refused, 0 bytes waiting of 1000, 0 answers found no room, 0 given up",
                "0 connections no limit, 0 refused, 0 bytes waiting no limit, 0 answers found no room, 0 given up",
            ]
        );
        let mut text = nova_metrics::Exposition::default();
        super::write_user_metrics(&accounts, &mut text);
        let text = text.finish();
        for line in [
            "nova_user_connections{user=\"a\"} 1",
            "nova_user_connections{user=\"b\"} 0",
            "nova_user_max_connections{user=\"a\"} 3",
            "nova_user_connections_refused_total{user=\"a\"} 0",
            "nova_user_max_waiting_bytes{user=\"b\"} 1000",
            "nova_user_answers_without_room_total{user=\"b\"} 0",
            "nova_user_answers_refused_total{user=\"b\"} 0",
        ] {
            assert!(text.contains(&format!("{line}\n")), "{line}: {text}");
        }
        for missing in [
            "user=\"c\"",
            "nova_user_max_connections{user=\"b\"}",
            "nova_user_max_waiting_bytes{user=\"a\"}",
        ] {
            assert!(!text.contains(missing), "{missing}: {text}");
        }
        let mut text = nova_metrics::Exposition::default();
        super::write_user_metrics(&accounts[2..], &mut text);
        assert!(!text.finish().contains("nova_user"));
    }
}
