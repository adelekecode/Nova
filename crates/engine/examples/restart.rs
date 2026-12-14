//! Fills a database with many series, and shows what takes the time when it is opened again.
//!
//! ```text
//! cargo run --release -p nova-engine --example restart fill <directory> <series> <points> <logs|segments>
//! cargo run --release -p nova-engine --example restart open <directory>
//! ```
//!
//! `fill` writes a number of points for each series, which stay in one log or move to segments as usual. `open` does the
//! parts of a start one by one, and then all of it. `scripts/restart.py` measures the real server with this.

use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs,
    hint::black_box,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nova_engine::{
    Durability, Engine, EngineLimits, EngineOptions, IndexLimits, MemoryLimits, PreparedWrite,
};
use nova_index::SeriesIndex;
use nova_storage::{LogEnd, SegmentStore, Wal, WalRecord};
use nova_types::{Point, SeriesKey};

const METRICS: usize = 50;
/// About as many as the default limit of 64 MiB allows for a segment in which every series has one point.
const SEGMENT_POINTS: usize = 250_000;
const START: i64 = 1_700_000_000_000;

fn main() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<_> = env::args().skip(1).collect();
    let arguments: Vec<_> = arguments.iter().map(String::as_str).collect();
    match arguments[..] {
        ["fill", directory, series, points, "logs"] => {
            fill(directory.as_ref(), series.parse()?, points.parse()?, true)
        }
        ["fill", directory, series, points, "segments"] => {
            fill(directory.as_ref(), series.parse()?, points.parse()?, false)
        }
        ["open", directory] => open(directory.as_ref()),
        _ => Err("see the beginning of this file for the arguments".into()),
    }
}

/// Every host has each metric, so a million series belong to 20,000 hosts.
fn key(number: usize) -> SeriesKey {
    let host = number / METRICS;
    let text = format!(
        r#"system.metric_{:02}{{host="web-{host:05}.example",region="region-{}",service="service-{}",version="1.{}.0"}}"#,
        number % METRICS,
        host % 8,
        host % 40,
        host % 5,
    );
    text.parse().expect("the series is valid")
}

fn fill(
    directory: &Path,
    series: usize,
    points: usize,
    keep_in_log: bool,
) -> Result<(), Box<dyn Error>> {
    let segment_points = if keep_in_log {
        usize::MAX
    } else {
        SEGMENT_POINTS.min(series * points)
    };
    let options = EngineOptions {
        limits: EngineLimits {
            series: IndexLimits::NONE,
            memory: MemoryLimits {
                total_bytes: 8 << 30,
                segment_points,
                segment_bytes: usize::MAX,
            },
        },
        durability: Durability::Unsafe,
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory, options)?;
    let numbers: Vec<_> = (0..series).collect();
    for round in (0..).take(points) {
        // Once a minute, with values that all differ a little.
        let timestamp = START + round * 60_000;
        for numbers in numbers.chunks(10_000) {
            let writes = numbers.chunks(50).map(|numbers| {
                PreparedWrite::batch(numbers.iter().map(|&number| {
                    let value = f64::from(u32::try_from(number % 1_000).unwrap_or(0)) / 10.0;
                    (key(number), Point::new(timestamp, value))
                }))
            });
            engine.commit(writes.collect::<Result<_, _>>()?)?;
        }
    }
    let mut last_change = Instant::now();
    let mut segments = engine.status().disk_segments;
    // Until everything is on disk and nothing is merged any more. The largest merges here take a few seconds.
    while last_change.elapsed() < Duration::from_secs(15) {
        let status = engine.status();
        if status.sealed_segments > 0 || status.disk_segments != segments {
            segments = status.disk_segments;
            last_change = Instant::now();
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn open(directory: &Path) -> Result<(), Box<dyn Error>> {
    let store = measure("read the segments", || {
        SegmentStore::open(directory.join("segments"))
    })?;
    let segments = store.segments();
    let entries: usize = segments.iter().map(|segment| segment.series().len()).sum();
    let mut index = SeriesIndex::new(IndexLimits::NONE);
    measure("create their index", || {
        for segment in segments {
            for series in segment.series() {
                index.get_or_create(series.key())?;
            }
        }
        Ok::<_, nova_index::IndexError>(())
    })?;

    // Keeping all records would take more memory than a start does, so this reads the logs twice.
    let logs = logs(directory)?;
    let reading = Instant::now();
    for log in &logs {
        Wal::replay_each(log, LogEnd::Open, |record| {
            black_box(record);
        })?;
    }
    let reading = reading.elapsed();
    show("read the logs", reading);
    let both = Instant::now();
    for log in &logs {
        Wal::replay_each(log, LogEnd::Open, |WalRecord { series, .. }| {
            let _ = black_box(index.get_or_create(&series));
        })?;
    }
    show("create their index", both.elapsed().saturating_sub(reading));
    println!(
        "{:>10} series, {} segments with {entries} entries, {} logs",
        index.len(),
        segments.len(),
        logs.len(),
    );
    drop((index, store));

    let engine = measure("open the engine", || Engine::open(directory))?;
    let status = engine.status();
    println!(
        "{:>10} points, {} MiB in use by the engine's own estimate",
        status.points,
        status.memory_bytes / 1024 / 1024,
    );
    Ok(())
}

fn logs(directory: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut logs = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        // A marker replaces log 0 once its points are in a segment.
        if path.extension() == Some(OsStr::new("wal")) && !Wal::is_moved(&path)? {
            logs.push(path);
        }
    }
    logs.sort_unstable();
    Ok(logs)
}

fn measure<T>(name: &str, part: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = part();
    show(name, started.elapsed());
    result
}

fn show(name: &str, duration: Duration) {
    println!("{:>10.1} ms  {name}", duration.as_secs_f64() * 1_000.0);
}
