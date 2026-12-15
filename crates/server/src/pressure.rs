//! Makes Nova smaller while memory is short on the machine or in its container.
//!
//! The limits from the start assume that Nova has the memory that it found then. Other programs can take some of it
//! later. Linux says how much is left, and how long programs wait for memory. From that, Nova chooses a level, and
//! each level takes more away from what isn't needed for writes. A level starts at once, and ends after a calm time.
//! Systems without these signals stay at level 0, where nothing changes.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use nova_query::Limits;
use tokio::{
    task,
    time::{MissedTickBehavior, interval},
};
use tracing::{info, warn};

use crate::{
    Monitor, SharedEngine, concurrency::usable_memory, connection::Unsent, queries::Queries,
};

/// How often the signals are read. Each time takes a few small files, which costs microseconds.
const PERIOD: Duration = Duration::from_millis(250);
/// How long it has to be calm before a level ends.
const CALM: Duration = Duration::from_secs(30);
/// How long the largest step of level 3 waits before it is taken again.
const REPEAT: Duration = Duration::from_secs(5);
/// From level 2 on, longer requests are refused.
const SHORT_REQUEST_BYTES: usize = 64 * 1024;
/// At level 3, a client that takes no bytes of its answers for this long loses its connection.
const SHORT_STALL: Duration = Duration::from_secs(5);
/// The highest level.
pub const CRITICAL: u8 = 3;

/// The level, which others read to choose their limits.
#[derive(Debug, Default)]
pub struct Pressure {
    level: AtomicU8,
    /// By how much Nova got smaller when memory that the allocator kept was given back, in bytes.
    given_back: AtomicU64,
    /// Set while memory is given back, so that it doesn't happen twice at once.
    giving_back: AtomicBool,
}

impl Pressure {
    /// 0 if memory isn't short, up to [`CRITICAL`].
    pub fn level(&self) -> u8 {
        self.level.load(Relaxed)
    }

    /// By how much Nova got smaller, all together, when memory that the allocator kept was given back, in bytes.
    pub fn given_back(&self) -> u64 {
        self.given_back.load(Relaxed)
    }

    /// What one query may use: half at level 1, and a quarter from level 2 on.
    pub fn query_limits(&self, limits: Limits) -> Limits {
        let shift = self.level().min(2);
        Limits {
            max_memory_bytes: (limits.max_memory_bytes >> shift).max(1),
            ..limits
        }
    }

    /// The longest request, which is at most 64 KiB from level 2 on.
    pub fn max_request_bytes(&self, bytes: usize) -> usize {
        if self.level() >= 2 {
            bytes.min(SHORT_REQUEST_BYTES)
        } else {
            bytes
        }
    }

    /// How long a client can take no bytes of its answers, which is at most 5 seconds at level 3.
    pub fn stall_timeout(&self, timeout: Duration) -> Duration {
        if self.level() >= CRITICAL {
            timeout.min(SHORT_STALL)
        } else {
            timeout
        }
    }
}

/// What Linux says about memory. Each part is `None` where the system doesn't say it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reading {
    /// What is left for this process, as a share of what it can use at all.
    room: Option<f64>,
    /// The share of time in which some programs, or all, waited for memory over the last 10 seconds, in percent.
    some: Option<f64>,
    full: Option<f64>,
    /// Whether the group reached its limit, or the kernel ended a process in it, since the last reading.
    hit_limit: bool,
}

impl Reading {
    /// The level that this reading needs at least.
    fn needs(&self) -> u8 {
        let room = self.room.unwrap_or(1.0);
        if room < 0.05 || self.full.unwrap_or(0.0) > 5.0 || self.hit_limit {
            3
        } else if room < 0.10 || self.some.unwrap_or(0.0) > 10.0 {
            2
        } else {
            u8::from(room < 0.25)
        }
    }

    /// Whether a level can end. The thresholds are higher than those that start it, so that Nova doesn't swing.
    fn is_calm_for(&self, level: u8) -> bool {
        let room = self.room.unwrap_or(1.0);
        match level {
            0 => false,
            1 => room >= 0.35,
            2 => room >= 0.20 && self.some.unwrap_or(0.0) < 2.0,
            _ => room >= 0.10 && self.full.unwrap_or(0.0) <= 5.0 && !self.hit_limit,
        }
    }
}

/// Chooses the level from readings.
#[derive(Debug, Default)]
struct Levels {
    level: u8,
    calm_since: Option<Instant>,
}

impl Levels {
    /// A level starts at once. It ends one at a time, each once the readings were calm for [`CALM`].
    fn next(&mut self, reading: &Reading, now: Instant) -> u8 {
        let needed = reading.needs();
        if needed > self.level {
            self.level = needed;
            self.calm_since = None;
        } else if reading.is_calm_for(self.level) {
            let since = *self.calm_since.get_or_insert(now);
            if now.duration_since(since) >= CALM {
                self.level -= 1;
                // The calm time of the next level starts now.
                self.calm_since = reading.is_calm_for(self.level).then_some(now);
            }
        } else {
            self.calm_since = None;
        }
        self.level
    }
}

/// Reads the signals of Linux, under `root`.
#[derive(Debug)]
struct Signals {
    root: PathBuf,
    /// The directory of this process's group in version 2 of control groups, if there is one.
    group: Option<PathBuf>,
    /// The counters of the group's memory events at the last reading.
    events: Option<u64>,
}

impl Signals {
    fn new(root: &Path) -> Self {
        let groups = fs::read_to_string(root.join("proc/self/cgroup")).unwrap_or_default();
        let hierarchy = root.join("sys/fs/cgroup");
        // In a container, the path can be that of the machine, which doesn't exist inside. Its group is then the root.
        let group = groups
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .map(|path| {
                let directory = hierarchy.join(path.trim().trim_start_matches('/'));
                if directory.is_dir() {
                    directory
                } else {
                    hierarchy.clone()
                }
            });
        let group = group.filter(|group| group.join("memory.current").exists());
        Self {
            root: root.to_path_buf(),
            group,
            events: None,
        }
    }

    fn read(&mut self) -> Reading {
        let Some(usable) = usable_memory(&self.root).filter(|&usable| usable > 0) else {
            return Reading::default();
        };
        let meminfo = fs::read_to_string(self.root.join("proc/meminfo")).unwrap_or_default();
        let available = field(&meminfo, "MemAvailable:").map(|kib| kib.saturating_mul(1024));
        let in_group = self
            .group
            .as_deref()
            .and_then(|group| self.room_in_group(group));
        let room = [available, in_group].into_iter().flatten().min();
        let pressure = (self.group.as_deref())
            .and_then(|group| fs::read_to_string(group.join("memory.pressure")).ok())
            .or_else(|| fs::read_to_string(self.root.join("proc/pressure/memory")).ok())
            .unwrap_or_default();
        let events = (self.group.as_deref())
            .and_then(|group| fs::read_to_string(group.join("memory.events")).ok())
            .map(|events| {
                ["max", "oom_kill"]
                    .iter()
                    .filter_map(|name| field(&events, name))
                    .sum()
            });
        let hit_limit = matches!((self.events, events), (Some(before), Some(now)) if now > before);
        self.events = events;
        #[expect(
            clippy::cast_precision_loss,
            reason = "a share needs no more precision"
        )]
        let room = room.map(|room| room as f64 / usable as f64);
        Reading {
            room,
            some: average(&pressure, "some"),
            full: average(&pressure, "full"),
            hit_limit,
        }
    }

    /// What the group and those around it have left before the kernel holds them back or ends a process. Files that
    /// the kernel can drop at once count as left.
    fn room_in_group(&self, group: &Path) -> Option<u64> {
        let number = |path: PathBuf| fs::read_to_string(path).ok()?.trim().parse::<u64>().ok();
        let hierarchy = self.root.join("sys/fs/cgroup");
        let limit = (group.ancestors())
            .take_while(|directory| directory.starts_with(&hierarchy))
            .flat_map(|directory| {
                ["memory.high", "memory.max"].map(|file| number(directory.join(file)))
            })
            .flatten()
            .min()?;
        let used = number(group.join("memory.current"))?;
        let stat = fs::read_to_string(group.join("memory.stat")).unwrap_or_default();
        let droppable = field(&stat, "inactive_file").unwrap_or(0);
        Some(limit.saturating_sub(used.saturating_sub(droppable)))
    }
}

/// Returns the first number after a name at the start of a line.
fn field(text: &str, name: &str) -> Option<u64> {
    let line = text
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Returns `avg10` from the line of a file of pressure that starts with `kind`.
fn average(text: &str, kind: &str) -> Option<f64> {
    let line = text.lines().find(|line| line.starts_with(kind))?;
    let value = line
        .split_whitespace()
        .find_map(|part| part.strip_prefix("avg10="))?;
    value.parse().ok()
}

/// What Nova can make smaller.
pub struct Parts {
    pub engine: SharedEngine,
    pub queries: Queries,
    pub unsent: Arc<Unsent>,
    pub monitor: Arc<Monitor>,
}

/// Watches memory until the server stops, and applies each level. Does nothing on systems other than Linux.
pub async fn watch(parts: Parts) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let mut signals = Signals::new(Path::new("/"));
    let mut levels = Levels::default();
    let mut repeated: Option<Instant> = None;
    let mut trim = Trim::default();
    let limit = parts.engine.limits().memory.total_bytes;
    let mut ticks = interval(PERIOD);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        let reading = signals.read();
        let now = Instant::now();
        let level = levels.next(&reading, now);
        let before = parts.monitor.pressure.level.swap(level, Relaxed);
        if level != before {
            apply(&parts, level);
            if level > before {
                warn!(level, ?reading, "memory is short, so Nova uses less");
            } else {
                info!(level, "memory is less short, so Nova uses more again");
            }
        }
        if level >= CRITICAL && repeated.is_none_or(|last| now.duration_since(last) >= REPEAT) {
            repeated = Some(now);
            parts.engine.seal_now();
            parts.queries.stop_oldest();
        } else if level < CRITICAL {
            repeated = None;
        }
        parts.queries.keep_concurrency();
        if nova_trim::AVAILABLE
            && trim.is_due(level > before, parts.engine.memory_bytes(), limit, now)
        {
            give_back(&parts.monitor);
        }
    }
}

/// Decides when memory that the allocator kept is given back to the system.
#[derive(Debug, Default)]
struct Trim {
    /// The most that Nova counted since the last time, in bytes.
    highest: usize,
    /// When it happened last.
    last: Option<Instant>,
}

impl Trim {
    /// When a level rises, or when what Nova counts fell by an eighth of its limit, but not more often than every
    /// [`REPEAT`] for the second reason.
    fn is_due(&mut self, rose: bool, counted: usize, limit: usize, now: Instant) -> bool {
        self.highest = self.highest.max(counted);
        let fell = self.highest - counted >= limit / 8;
        let rested = self
            .last
            .is_none_or(|last| now.duration_since(last) >= REPEAT);
        if !(rose || (fell && rested)) {
            return false;
        }
        self.highest = counted;
        self.last = Some(now);
        true
    }
}

/// Gives memory back on a thread that may wait, and counts by how much Nova got smaller.
fn give_back(monitor: &Arc<Monitor>) {
    if monitor.pressure.giving_back.swap(true, Relaxed) {
        return;
    }
    let monitor = Arc::clone(monitor);
    drop(task::spawn_blocking(move || {
        let before = resident_bytes();
        let gave = nova_trim::give_back();
        let smaller = before.saturating_sub(resident_bytes());
        monitor.pressure.given_back.fetch_add(smaller, Relaxed);
        monitor.pressure.giving_back.store(false, Relaxed);
        info!(gave, smaller, "gave memory back that the allocator kept");
    }));
}

/// The memory that Nova really uses, from Linux, in bytes, or 0 if it can't be read.
fn resident_bytes() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .map_or(0, |kib| kib * 1024)
}

/// Changes the limits for a level. Those of the start are those of level 0.
fn apply(parts: &Parts, level: u8) {
    let memory = parts.engine.limits().memory;
    // Points move to disk sooner. Without pressure, they do once a segment is full.
    let base = memory.segment_bytes.min(memory.total_bytes / 8);
    let target = (level > 0).then(|| base >> level);
    parts.engine.set_memory_target(target);
    parts.engine.refuse_new_series(level >= 2);
    parts.unsent.set_share(level.min(2));
    parts.queries.set_concurrency(level.min(2));
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        time::{Duration, Instant},
    };

    use nova_query::Limits;
    use tempfile::tempdir;

    use super::{CALM, Levels, Pressure, REPEAT, Reading, Signals, Trim};

    fn reading(room: f64) -> Reading {
        Reading {
            room: Some(room),
            ..Reading::default()
        }
    }

    #[test]
    fn levels_start_at_once_and_end_slowly_one_at_a_time() {
        let mut levels = Levels::default();
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        assert_eq!(levels.next(&reading(0.5), at(0)), 0);
        assert_eq!(levels.next(&reading(0.2), at(1)), 1);
        assert_eq!(levels.next(&reading(0.01), at(2)), 3);
        // Calm enough for level 3 to end, but not for level 2.
        assert_eq!(levels.next(&reading(0.15), at(3)), 3);
        assert_eq!(levels.next(&reading(0.15), at(3) + CALM), 2);
        assert_eq!(levels.next(&reading(0.15), at(100)), 2);
        assert_eq!(levels.next(&reading(0.9), at(101)), 2);
        // A reading that isn't calm starts the time again.
        assert_eq!(levels.next(&reading(0.12), at(120)), 2);
        assert_eq!(levels.next(&reading(0.9), at(121)), 2);
        assert_eq!(levels.next(&reading(0.9), at(121) + CALM), 1);
        assert_eq!(levels.next(&reading(0.9), at(121) + 2 * CALM), 0);
    }

    #[test]
    fn programs_that_wait_for_memory_raise_the_level() {
        let waiting = |some, full| Reading {
            room: Some(0.5),
            some: Some(some),
            full: Some(full),
            hit_limit: false,
        };
        assert_eq!(waiting(1.0, 0.0).needs(), 0);
        assert_eq!(waiting(12.0, 0.0).needs(), 2);
        assert_eq!(waiting(12.0, 6.0).needs(), 3);
        let hit = Reading {
            hit_limit: true,
            ..reading(0.5)
        };
        assert_eq!(hit.needs(), 3);
        // Without signals, nothing changes.
        assert_eq!(Reading::default().needs(), 0);
    }

    #[test]
    fn limits_get_smaller_with_each_level() {
        let pressure = Pressure::default();
        let limits = Limits::default();
        let at = |level| {
            pressure
                .level
                .store(level, std::sync::atomic::Ordering::Relaxed);
            let memory = pressure.query_limits(limits).max_memory_bytes;
            (memory >> 20, pressure.max_request_bytes(256 << 10) >> 10)
        };
        assert_eq!(at(0), (256, 256));
        assert_eq!(at(1), (128, 256));
        assert_eq!(at(2), (64, 64));
        assert_eq!(at(3), (64, 64));
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn reads_what_linux_says() {
        let root = tempdir().unwrap();
        let root = root.path();
        write(
            root,
            "proc/meminfo",
            "MemTotal: 4194304 kB\nMemAvailable: 3145728 kB\n",
        );
        write(root, "proc/self/cgroup", "0::/nova\n");
        write(root, "sys/fs/cgroup/nova/memory.max", "1073741824\n");
        write(root, "sys/fs/cgroup/nova/memory.high", "max\n");
        write(root, "sys/fs/cgroup/nova/memory.current", "943718400\n");
        write(
            root,
            "sys/fs/cgroup/nova/memory.stat",
            "anon 1\ninactive_file 52428800\n",
        );
        write(
            root,
            "sys/fs/cgroup/nova/memory.events",
            "low 0\nhigh 0\nmax 2\noom 0\noom_kill 0\n",
        );
        write(
            root,
            "sys/fs/cgroup/nova/memory.pressure",
            "some avg10=12.50 avg60=1.00 avg300=0.00 total=1\nfull avg10=0.50 avg60=0.00 avg300=0.00 total=1\n",
        );
        let mut signals = Signals::new(root);
        let reading = signals.read();
        // 1 GiB, of which 900 MiB are used, and 50 MiB could be dropped at once.
        assert_eq!(reading.room, Some(0.169_921_875));
        assert_eq!((reading.some, reading.full), (Some(12.5), Some(0.5)));
        assert!(!reading.hit_limit);
        assert_eq!(reading.needs(), 2);

        write(
            root,
            "sys/fs/cgroup/nova/memory.events",
            "low 0\nhigh 0\nmax 3\noom 0\noom_kill 0\n",
        );
        assert!(signals.read().hit_limit);
        assert!(!signals.read().hit_limit);

        // Without control groups and pressure, there is still what the machine has left.
        let other = tempdir().unwrap();
        write(
            other.path(),
            "proc/meminfo",
            "MemTotal: 1048576 kB\nMemAvailable: 104857 kB\n",
        );
        let reading = Signals::new(other.path()).read();
        assert_eq!(
            (reading.some, reading.full, reading.hit_limit),
            (None, None, false)
        );
        assert_eq!(reading.needs(), 2);
        // And nothing at all without Linux's files.
        assert_eq!(
            Signals::new(&other.path().join("none")).read(),
            Reading::default()
        );
    }

    #[test]
    fn memory_is_given_back_when_a_level_rises_or_much_less_is_counted() {
        let (mut trim, start) = (Trim::default(), Instant::now());
        let limit = 800;
        assert!(!trim.is_due(false, 500, limit, start));
        assert!(trim.is_due(true, 500, limit, start), "a level rose");
        assert!(
            !trim.is_due(false, 401, limit, start),
            "less than an eighth fell"
        );
        assert!(
            !trim.is_due(false, 400, limit, start),
            "too soon after the last time"
        );
        let later = start + REPEAT;
        assert!(
            trim.is_due(false, 400, limit, later),
            "an eighth fell since the highest"
        );
        assert!(!trim.is_due(false, 390, limit, later + REPEAT));
        assert!(
            trim.is_due(true, 390, limit, later + REPEAT),
            "a level rose, however soon"
        );
    }
}
