//! A model of a slow disk, to see how long a synchronization of the log waits behind a merged file that is written.
//!
//! The watchers of `nova_wal::sync` take the place of the disk: one queue, in which every synchronization and every
//! write-back takes its bytes divided by the speed. A synchronization also takes one operation, which delays what comes
//! after it, as a limit on operations per second does. A synchronization waits for everything in the queue before it,
//! as on a disk.
//!
//! The merged file is written with [`UnpublishedFile`], as merges write theirs, at a set speed or as fast as it can.
//! Four threads take turns with a lock, as writes with `always` take the log: each adds 2 KiB to a file and synchronizes
//! it, 100 times per second in all. There are three ways of writing a part:
//!
//! - **parts**: write-backs are ignored, so each 4 MiB reach the queue only with the part's synchronization.
//! - **started**: each piece joins the queue as soon as it is written, without waiting, as `posix_fadvise` does.
//! - **two**: as `started`, but each piece then waits for the one before it, as Redis does with `sync_file_range`.
//!
//! It leaves out the journal of a file system, the cache of the disk, and the system's own limits on how much is on
//! its way, such as Linux's throttling of write-back. Linux decides with `scripts/slow_disk.sh`.
//!
//! Run it with `cargo test --release -p nova-storage --lib slow_disk_model -- --ignored --nocapture`.
//! `NOVA_MODEL_SECONDS` sets the length of a run (20), and `NOVA_MODEL_ROUNDS` the rounds (3). The normal tests only
//! check with short runs that the model works.

use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, Metadata},
    io::Write,
    os::unix::fs::{DirEntryExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nova_wal::sync::{
    self,
    watch::{Synced, watch, watch_write_back},
};
use tempfile::tempdir;

use crate::files::UnpublishedFile;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Parts,
    Started,
    Two,
}

/// One queue for all of the disk.
struct Disk {
    /// Files elsewhere aren't on this disk. They belong to tests that run at the same time.
    directory: PathBuf,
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
    /// The most bytes that were in the queue in front of a synchronization of the log.
    deepest: f64,
    /// How long the synchronizations of the log waited in the queue.
    log_syncs: Vec<Duration>,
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
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds bytes and operations to the queue, and returns when the bytes are done. An operation doesn't make itself
    /// wait, only what comes after it.
    fn queue(&self, state: &mut State, bytes: u64, operations: u32) -> Instant {
        let now = Instant::now();
        let start = state.busy_until.map_or(now, |busy| busy.max(now));
        #[expect(clippy::cast_precision_loss, reason = "bytes of a test")]
        let writing = Duration::from_secs_f64(bytes as f64 / self.bytes_per_second);
        let taken = writing + self.operation * operations;
        state.busy_until = Some(start + taken);
        state.busy += taken;
        start + writing
    }

    /// The queue of a file, which starts again if a new file got the number of a removed one. That depends on the
    /// file system, so it is one statement, which every call runs.
    fn queued(state: &mut State, number: u64, len: u64) -> &mut Queued {
        state
            .files
            .retain(|&file, queued| file != number || len >= queued.bytes);
        state.files.entry(number).or_default()
    }

    /// Returns what the system knows about a file, if it is on this disk.
    fn metadata(&self, file: &File) -> Option<Metadata> {
        let metadata = file.metadata().ok()?;
        let mut files = fs::read_dir(&self.directory).ok()?.flatten();
        files
            .any(|entry| entry.ino() == metadata.ino())
            .then_some(metadata)
    }

    /// Returns whether the file is on this disk. Other tests synchronize theirs at any time, so a file elsewhere takes
    /// no line of its own, which only some runs would reach.
    fn sync_file(&self, file: &File) -> bool {
        let metadata = self.metadata(file);
        if let Some(metadata) = &metadata {
            self.sync_file_here(metadata);
        }
        metadata.is_some()
    }

    fn sync_file_here(&self, metadata: &Metadata) {
        let is_log = thread::current()
            .name()
            .is_some_and(|name| name.starts_with("log"));
        let done = {
            let mut state = self.lock();
            let now = Instant::now();
            let depth = state.busy_until.map_or(0.0, |busy| {
                busy.saturating_duration_since(now).as_secs_f64() * self.bytes_per_second
            });
            let queued = Self::queued(&mut state, metadata.ino(), metadata.len());
            let dirty = metadata.len() - queued.bytes;
            queued.bytes = metadata.len();
            queued.pieces.clear();
            let done = self.queue(&mut state, dirty, 1);
            if is_log {
                state.deepest = state.deepest.max(depth);
                state.log_syncs.push(done.saturating_duration_since(now));
            }
            done
        };
        wait_until(done);
    }

    /// Returns whether the directory is on this disk.
    fn sync_directory(&self, directory: &Path) -> bool {
        let is_here = directory == self.directory;
        if is_here {
            let done = self.queue(&mut self.lock(), 0, 1);
            wait_until(done);
        }
        is_here
    }

    fn write_back(&self, file: &File, offset: u64, len: u64) {
        if self.mode == Mode::Parts {
            return;
        }
        if let Some(metadata) = self.metadata(file) {
            self.write_back_here(&metadata, offset, len);
        }
    }

    fn write_back_here(&self, metadata: &Metadata, offset: u64, len: u64) {
        let before = {
            let mut state = self.lock();
            let queued = Self::queued(&mut state, metadata.ino(), metadata.len());
            let new = (offset + len).saturating_sub(queued.bytes);
            queued.bytes = queued.bytes.max(offset + len);
            let before = queued.pieces.back().copied();
            let done = self.queue(&mut state, new, 0);
            let queued = Self::queued(&mut state, metadata.ino(), metadata.len());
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

/// Writes merged files of `file_bytes` one after the other, in blocks of 64 KiB, at most at a speed, until it is
/// told to stop. Returns the bytes written.
fn merge(
    directory: &Path,
    file_bytes: usize,
    bytes_per_second: Option<f64>,
    stop: &AtomicBool,
) -> u64 {
    const BLOCK: usize = 64 << 10;
    let block = vec![7; BLOCK];
    let started = Instant::now();
    let mut written: u64 = 0;
    let mut number = 0;
    loop {
        number += 1;
        let path = directory.join(format!("{number}.seg"));
        let mut file = UnpublishedFile::create(path.clone()).unwrap();
        for _ in 0..file_bytes / BLOCK {
            if stop.load(Ordering::Relaxed) {
                return written;
            }
            file.write(&block).unwrap();
            written += BLOCK as u64;
            if let Some(speed) = bytes_per_second {
                #[expect(clippy::cast_precision_loss, reason = "bytes of a test")]
                let due = started + Duration::from_secs_f64(written as f64 / speed);
                wait_until(due);
            }
        }
        file.publish().unwrap();
        fs::remove_file(path).unwrap();
    }
}

/// The bytes and the operations per second of a disk.
type Speed = (f64, f64);

/// What one run measured.
struct Measured {
    waits: Vec<Duration>,
    log_syncs: Vec<Duration>,
    deepest: f64,
    busy: f64,
    merged: f64,
}

/// How a run goes: the speed of the merge, if it is limited, the size of its files, and the length of the run.
#[derive(Clone, Copy)]
struct Run {
    merge_speed: Option<f64>,
    merged_file_bytes: usize,
    length: Duration,
}

fn run(
    speed: Speed,
    mode: Mode,
    Run {
        merge_speed,
        merged_file_bytes,
        length,
    }: Run,
) -> Measured {
    let directory = tempdir().unwrap();
    let disk = Arc::new(Disk {
        directory: directory.path().to_owned(),
        bytes_per_second: speed.0,
        operation: Duration::from_secs_f64(1.0 / speed.1),
        mode,
        state: Mutex::default(),
    });
    let syncs = Arc::clone(&disk);
    let watch_syncs = watch(move |synced| {
        let is_here = match synced {
            Synced::File(file) => syncs.sync_file(file),
            Synced::Directory(directory) => syncs.sync_directory(directory),
        };
        is_here.then_some(Ok(()))
    });
    let pieces = Arc::clone(&disk);
    let watch_pieces =
        watch_write_back(move |file, offset, len| pieces.write_back(file, offset, len));

    let stop = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let merging = {
        let (stop, directory) = (Arc::clone(&stop), directory.path().to_owned());
        thread::spawn(move || merge(&directory, merged_file_bytes, merge_speed, &stop))
    };
    let log = Arc::new(Mutex::new(
        File::create(directory.path().join("1.wal")).unwrap(),
    ));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (stop, log) = (Arc::clone(&stop), Arc::clone(&log));
            let thread = thread::Builder::new().name(format!("log{writer}"));
            thread
                .spawn(move || {
                    let frame = vec![1; 2 << 10];
                    let mut waits = Vec::new();
                    let mut next = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        let write = Instant::now();
                        {
                            let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
                            log.write_all(&frame).unwrap();
                            sync::file(&log).unwrap();
                        }
                        waits.push(write.elapsed());
                        next += Duration::from_millis(40);
                        wait_until(next);
                    }
                    waits
                })
                .unwrap()
        })
        .collect();
    thread::sleep(length);
    stop.store(true, Ordering::Relaxed);
    let mut waits: Vec<_> = writers
        .into_iter()
        .flat_map(|writer| writer.join().unwrap())
        .collect();
    let merged = merging.join().unwrap();
    let elapsed = started.elapsed().as_secs_f64();
    drop((watch_syncs, watch_pieces));
    let mut state = std::mem::take(&mut *disk.lock());
    waits.sort_unstable();
    state.log_syncs.sort_unstable();
    #[expect(clippy::cast_precision_loss, reason = "bytes of a test")]
    let merged = merged as f64 / 1e6 / elapsed;
    Measured {
        waits,
        log_syncs: state.log_syncs,
        deepest: state.deepest / f64::from(1 << 20),
        busy: state.busy.as_secs_f64() / elapsed * 100.0,
        merged,
    }
}

/// Measures each way of writing with each disk and each speed of the merge, and prints a line for each.
fn compare(length: Duration, rounds: u32, merged_file_bytes: usize) -> Vec<Measured> {
    println!(
        "round  disk  merge  mode     writes: 50%, 99%, longest (ms)  log syncs in the queue: 99%, longest (ms)  \
         deepest queue  disk busy  merged"
    );
    let mut all = Vec::new();
    for round in 1..=rounds {
        for speed in [(20e6, 200.0), (125e6, 3_000.0)] {
            for merge_speed in [Some(40e6), None] {
                // In turns, so that a machine that gets slower affects all alike.
                for mode in [Mode::Parts, Mode::Started, Mode::Two] {
                    let measured = run(
                        speed,
                        mode,
                        Run {
                            merge_speed,
                            merged_file_bytes,
                            length,
                        },
                    );
                    let merge =
                        merge_speed.map_or("all".to_owned(), |speed| format!("{:.0}", speed / 1e6));
                    println!(
                        "{round:>5}  {:>4}  {merge:>5}  {:<7}  {:>7.2} {:>7.2} {:>7.1}  {:>7.2} {:>7.1}  {:>5.1} MiB  \
                         {:>4.0}%  {:>5.1} MB/s",
                        speed.0 / 1e6,
                        format!("{mode:?}").to_lowercase(),
                        milliseconds(percentile(&measured.waits, 0.5)),
                        milliseconds(percentile(&measured.waits, 0.99)),
                        milliseconds(*measured.waits.last().unwrap()),
                        milliseconds(percentile(&measured.log_syncs, 0.99)),
                        milliseconds(*measured.log_syncs.last().unwrap()),
                        measured.deepest,
                        measured.busy,
                        measured.merged,
                    );
                    all.push(measured);
                }
            }
        }
    }
    all
}

#[test]
#[ignore = "takes minutes; run it by name"]
fn a_synchronization_of_the_log_waits_behind_a_merge() {
    let number = |name, default| std::env::var(name).map_or(default, |text| text.parse().unwrap());
    let seconds = Duration::from_secs(number("NOVA_MODEL_SECONDS", 20).into());
    compare(seconds, number("NOVA_MODEL_ROUNDS", 3), 64 << 20);
}

/// Such short runs say nothing about the disk, only that the model sees every write to the log and nothing of others.
/// Their merged files are small, so that each run puts some in place and deletes them, as a long run does.
#[test]
fn the_model_sees_every_write_to_the_log() {
    let all = compare(Duration::from_millis(100), 1, 1 << 20);
    assert_eq!(all.len(), 12);
    for measured in all {
        assert_eq!(measured.log_syncs.len(), measured.waits.len());
        assert!(measured.merged > 0.0);
        // A write takes at least as long as its synchronization, and both are in order.
        let mut pairs = measured.waits.iter().zip(&measured.log_syncs);
        assert!(pairs.all(|(write, sync)| write >= sync));
    }
}
