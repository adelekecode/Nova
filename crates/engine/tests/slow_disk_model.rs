//! A model of a slow disk, to see how long writes with `always` wait for merges.
//!
//! The watchers of `nova_wal::sync` take the place of the disk: one queue, in which every synchronization and every
//! write-back takes its bytes divided by the speed, and a synchronization also one operation. A synchronization waits
//! for everything in the queue before it, as on a disk. Merges run as they do, with three ways of writing a part:
//!
//! - **parts**: write-backs are ignored, so each 4 MiB reach the queue only with the part's synchronization.
//! - **started**: each piece joins the queue as soon as it is written, without waiting, as `posix_fadvise` does.
//! - **two**: as `started`, but each piece then waits for the one before it, as Redis does with `sync_file_range`.
//!
//! It leaves out the journal of a file system, the cache of the disk, and the system's own limits on how much is on
//! its way, such as Linux's throttling of write-back. Linux decides with `scripts/slow_disk.sh`.
//!
//! Run it with `cargo test --release -p nova-engine --test slow_disk_model -- --ignored --nocapture`.
//! `NOVA_MODEL_SECONDS` sets the length of a run (40), and `NOVA_MODEL_ROUNDS` the rounds (3).

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nova_engine::{Durability, Engine, EngineLimits, EngineOptions};
use nova_types::{Point, SeriesKey};
use nova_wal::sync::watch::{Synced, watch, watch_write_back};
use tempfile::tempdir;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Parts,
    Started,
    Two,
}

/// One queue for all of the disk.
struct Disk {
    bytes_per_second: f64,
    operation: Duration,
    mode: Mode,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    busy_until: Option<Instant>,
    files: HashMap<u64, Queued>,
    busy: Duration,
    bytes: u64,
    pieces: u64,
    syncs: u64,
    /// The most bytes that were in the queue in front of a synchronization.
    deepest: f64,
}

/// What of a file is in the queue.
#[derive(Default)]
struct Queued {
    /// The bytes from the start that are in the queue or written.
    bytes: u64,
    /// When the last pieces leave the queue.
    pieces: VecDeque<Instant>,
}

impl Disk {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds bytes and operations to the queue, and returns when they are done.
    fn queue(&self, state: &mut State, bytes: u64, operations: u32) -> Instant {
        let now = Instant::now();
        let start = state.busy_until.map_or(now, |busy| busy.max(now));
        #[expect(clippy::cast_precision_loss, reason = "bytes of a test")]
        let takes = Duration::from_secs_f64(bytes as f64 / self.bytes_per_second)
            + self.operation * operations;
        state.busy_until = Some(start + takes);
        state.busy += takes;
        state.bytes += bytes;
        start + takes
    }

    /// Bytes in the queue now.
    fn depth(&self, state: &State) -> f64 {
        let now = Instant::now();
        state.busy_until.map_or(0.0, |busy| {
            busy.saturating_duration_since(now).as_secs_f64() * self.bytes_per_second
        })
    }

    fn sync_file(&self, file: &File) {
        let Ok(metadata) = file.metadata() else {
            return;
        };
        let done = {
            let mut state = self.lock();
            let depth = self.depth(&state);
            state.deepest = state.deepest.max(depth);
            state.syncs += 1;
            let queued = state.files.entry(metadata.ino()).or_default();
            // A new file with the number of one that was removed.
            if metadata.len() < queued.bytes {
                queued.bytes = 0;
            }
            let dirty = metadata.len() - queued.bytes;
            queued.bytes = metadata.len();
            queued.pieces.clear();
            self.queue(&mut state, dirty, 1)
        };
        wait_until(done);
    }

    fn sync_directory(&self) {
        let done = {
            let mut state = self.lock();
            state.syncs += 1;
            self.queue(&mut state, 0, 1)
        };
        wait_until(done);
    }

    fn write_back(&self, file: &File, offset: u64, len: u64) {
        if self.mode == Mode::Parts {
            return;
        }
        let Ok(metadata) = file.metadata() else {
            return;
        };
        let before = {
            let mut state = self.lock();
            state.pieces += 1;
            let queued = state.files.entry(metadata.ino()).or_default();
            if metadata.len() < queued.bytes {
                queued.bytes = 0;
            }
            let new = (offset + len).saturating_sub(queued.bytes);
            queued.bytes = queued.bytes.max(offset + len);
            let before = queued.pieces.back().copied();
            let done = self.queue(&mut state, new, 0);
            let queued = state.files.entry(metadata.ino()).or_default();
            queued.pieces.push_back(done);
            if queued.pieces.len() > 2 {
                queued.pieces.pop_front();
            }
            before
        };
        if self.mode == Mode::Two
            && let Some(before) = before
        {
            wait_until(before);
        }
    }
}

fn wait_until(time: Instant) {
    let left = time.saturating_duration_since(Instant::now());
    if !left.is_zero() {
        thread::sleep(left);
    }
}

/// What the engine logs, to find its merges.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Lines {
    fn take(&self) -> String {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Reads a duration as `Debug` writes it.
fn duration(text: &str) -> Duration {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: f64 = number.parse().unwrap_or(0.0);
    let seconds = match unit {
        "ns" => number / 1e9,
        "µs" | "us" => number / 1e6,
        "ms" => number / 1e3,
        _ => number,
    };
    Duration::from_secs_f64(seconds)
}

fn field<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let start = line.find(&format!("{name}="))? + name.len() + 1;
    line[start..].split_whitespace().next()
}

/// Merges in the log: how many, their bytes, and how long they took.
fn merges(log: &str) -> (usize, u64, Duration) {
    let lines = log.lines().filter(|line| line.contains("merged segments"));
    lines.fold((0, 0, Duration::ZERO), |(count, bytes, took), line| {
        let more = field(line, "bytes")
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or(0);
        let longer = field(line, "took").map_or(Duration::ZERO, duration);
        (count + 1, bytes + more, took + longer)
    })
}

fn percentile(sorted: &[Duration], share: f64) -> Duration {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "an index of a test"
    )]
    let index = ((sorted.len() as f64 * share) as usize).min(sorted.len() - 1);
    sorted[index]
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Values that don't compress much, so that segments have a realistic size.
struct Values(u64);

impl Values {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        #[expect(clippy::cast_precision_loss, reason = "a random value")]
        let value = (self.0 % 1_000_000) as f64 / 100.0;
        value
    }
}

/// 100,000 points per second, in 10 writes to 1,000 series, so that segments and merges run all the time.
fn bulk_writer(engine: &Arc<Engine>, stop: &Arc<AtomicBool>) -> thread::JoinHandle<()> {
    let (engine, stop) = (Arc::clone(engine), Arc::clone(stop));
    thread::spawn(move || {
        let mut values = Values(7);
        let mut time: i64 = 0;
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            let points: Vec<_> = (0..10_000_i64)
                .map(|index| {
                    let series: SeriesKey = format!("bulk{}", index % 1_000).parse().unwrap();
                    (series, Point::new(time + index / 1_000, values.next()))
                })
                .collect();
            time += 10;
            engine.write_batch(points).unwrap();
            next += Duration::from_millis(100);
            wait_until(next);
        }
    })
}

/// 100 small writes per second in all, whose waits count.
fn small_writers(
    engine: &Arc<Engine>,
    stop: &Arc<AtomicBool>,
) -> Vec<thread::JoinHandle<Vec<Duration>>> {
    (0..4_u64)
        .map(|writer| {
            let (engine, stop) = (Arc::clone(engine), Arc::clone(stop));
            thread::spawn(move || {
                let mut values = Values(writer + 11);
                let mut waits = Vec::new();
                let mut time: i64 = 0;
                let mut next = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let points: Vec<_> = (0..20)
                        .map(|index| {
                            let series: SeriesKey =
                                format!("small{writer}x{index}").parse().unwrap();
                            (series, Point::new(time, values.next()))
                        })
                        .collect();
                    time += 1;
                    let write = Instant::now();
                    engine.write_batch(points).unwrap();
                    waits.push(write.elapsed());
                    next += Duration::from_millis(40);
                    wait_until(next);
                }
                waits
            })
        })
        .collect()
}

fn run(
    bytes_per_second: f64,
    operations_per_second: f64,
    mode: Mode,
    seconds: u64,
    lines: &Lines,
) -> String {
    let directory = tempdir().unwrap();
    let mut limits = EngineLimits::default();
    limits.memory.segment_points = 250_000;
    let options = EngineOptions {
        durability: Durability::Always,
        ..EngineOptions::from(limits)
    };
    let engine =
        Arc::new(Engine::open_with_options(directory.path().join("data"), options).unwrap());
    let disk = Arc::new(Disk {
        bytes_per_second,
        operation: Duration::from_secs_f64(1.0 / operations_per_second),
        mode,
        state: Mutex::default(),
    });
    let syncs = Arc::clone(&disk);
    let watch_syncs = watch(move |synced| {
        match synced {
            Synced::File(file) => syncs.sync_file(file),
            Synced::Directory(_) => syncs.sync_directory(),
        }
        Some(Ok(()))
    });
    let pieces = Arc::clone(&disk);
    let watch_pieces =
        watch_write_back(move |file, offset, len| pieces.write_back(file, offset, len));
    lines.take();

    let stop = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let bulk = bulk_writer(&engine, &stop);
    let writers = small_writers(&engine, &stop);
    thread::sleep(Duration::from_secs(seconds));
    stop.store(true, Ordering::Relaxed);
    let mut waits: Vec<_> = writers
        .into_iter()
        .flat_map(|writer| writer.join().unwrap())
        .collect();
    bulk.join().unwrap();
    let elapsed = started.elapsed();
    let state = std::mem::take(&mut *disk.lock());
    drop((watch_syncs, watch_pieces));
    let (count, merged, took) = merges(&lines.take());
    drop(engine);

    waits.sort_unstable();
    #[expect(clippy::cast_precision_loss, reason = "bytes of a test")]
    let merged_mib = merged as f64 / f64::from(1 << 20);
    let deepest_mib = state.deepest / f64::from(1 << 20);
    format!(
        "{:>4} MB/s  {:<7}  writes {:>5}  50% {:>7.2}  99% {:>7.2}  longest {:>7.1} ms  disk busy {:>3.0}%  \
         deepest queue {:>5.1} MiB  merges {:>3}  {:>7.1} MiB in {:>6.1} s  pieces {:>5}  syncs {:>6}",
        bytes_per_second / 1e6,
        format!("{mode:?}").to_lowercase(),
        waits.len(),
        milliseconds(percentile(&waits, 0.5)),
        milliseconds(percentile(&waits, 0.99)),
        milliseconds(*waits.last().unwrap()),
        state.busy.as_secs_f64() / elapsed.as_secs_f64() * 100.0,
        deepest_mib,
        count,
        merged_mib,
        took.as_secs_f64(),
        state.pieces,
        state.syncs,
    )
}

#[test]
#[ignore = "takes minutes; run it by name"]
fn writes_with_always_wait_for_merges_on_a_slow_disk() {
    let seconds =
        std::env::var("NOVA_MODEL_SECONDS").map_or(40, |seconds| seconds.parse().unwrap());
    let rounds = std::env::var("NOVA_MODEL_ROUNDS").map_or(3, |rounds| rounds.parse().unwrap());
    let lines = Lines::default();
    let writer = lines.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .init();
    for round in 1..=rounds {
        for (bytes_per_second, operations_per_second) in [(20e6, 200.0), (125e6, 3_000.0)] {
            // In turns, so that a machine that gets slower affects all alike.
            for mode in [Mode::Parts, Mode::Started, Mode::Two] {
                let line = run(
                    bytes_per_second,
                    operations_per_second,
                    mode,
                    seconds,
                    &lines,
                );
                println!("round {round}  {line}");
            }
        }
    }
}
