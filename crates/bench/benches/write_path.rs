//! Times each stage of a durable write separately, to show which one limits throughput.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs::{File, OpenOptions},
    hint::black_box,
    io::Write as _,
    path::Path,
    time::Duration,
};

use criterion::{
    BatchSize, BenchmarkId, Criterion, SamplingMode, Throughput, criterion_group, criterion_main,
};
use nova_engine::{Durability, Engine, EngineOptions, PreparedWrite};
use nova_protocol::parse;
use nova_storage::{WalFrame, WalRecord};
use nova_types::{Point, SeriesKey};
use tempfile::TempDir;

/// Cargo's scratch directory inside `target`, so files are on the same device as the checkout.
/// The system temporary directory can be memory-backed, which would hide the cost of syncing.
fn scratch_directory() -> TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

fn open_log(directory: &Path) -> File {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("raw.log"))
        .unwrap()
}

fn series() -> SeriesKey {
    "bench.000".parse().unwrap()
}

/// Stages that only use the CPU.
fn cpu_stages(criterion: &mut Criterion) {
    let single = "WRITE bench.000 1700000000000 42.5";
    let batch = (0..37).fold("BATCH".to_owned(), |mut command, index| {
        write!(command, " bench.000 {} 42.5", 1_700_000_000_000_i64 + index).unwrap();
        command
    });
    criterion.bench_function("parse/1_point", |bencher| {
        bencher.iter(|| parse(black_box(single)).unwrap());
    });
    criterion.bench_function("parse/37_points", |bencher| {
        bencher.iter(|| parse(black_box(&batch)).unwrap());
    });
    let records: Vec<_> = (0..37)
        .map(|index| WalRecord {
            series: series(),
            point: Point::new(1_700_000_000_000 + index, 42.5),
        })
        .collect();
    criterion.bench_function("wal_encode/1_point", |bencher| {
        let record = &records[0];
        bencher.iter(|| WalFrame::record(black_box(&record.series), &record.point).unwrap());
    });
    criterion.bench_function("wal_encode/37_points", |bencher| {
        bencher.iter(|| WalFrame::batch(black_box(&records)).unwrap());
    });
    criterion.bench_function("checksum/1024_bytes", |bencher| {
        let payload = [7_u8; 1024];
        bencher.iter(|| crc32fast::hash(black_box(&payload)));
    });
    // The same per-metric structure the engine keeps in memory.
    criterion.bench_function("memory_insert/ordered", |bencher| {
        let mut series = BTreeMap::new();
        let mut timestamp = 0_i64;
        bencher.iter(|| {
            series.insert(timestamp, black_box(42.5_f64));
            timestamp += 1;
        });
    });
}

/// Appends of one 39-byte single-point record, or the bytes of many records combined.
fn log_stages(criterion: &mut Criterion) {
    let directory = scratch_directory();
    let mut file = open_log(directory.path());
    criterion.bench_function("log/append_without_sync", |bencher| {
        let record = [7_u8; 39];
        bencher.iter(|| file.write_all(black_box(&record)).unwrap());
    });

    let mut group = criterion.benchmark_group("log/append_and_sync");
    group.sampling_mode(SamplingMode::Flat);
    for records in [1_usize, 10, 100, 1_000, 10_000] {
        let bytes = vec![7_u8; records * 39];
        group.throughput(Throughput::Elements(records as u64));
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{records}_records")),
            &bytes,
            |bencher, bytes| {
                let directory = scratch_directory();
                let mut file = open_log(directory.path());
                bencher.iter(|| {
                    file.write_all(bytes).unwrap();
                    file.sync_data().unwrap();
                });
            },
        );
    }
    group.finish();
}

/// Complete durable writes through the engine, without networking.
fn engine_writes(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("engine/durable_write");
    group.sampling_mode(SamplingMode::Flat);
    for points in [1_i64, 37] {
        group.throughput(Throughput::Elements(points.unsigned_abs()));
        group.bench_function(
            BenchmarkId::from_parameter(format!("{points}_points")),
            |bencher| {
                let directory = scratch_directory();
                let engine = Engine::open(directory.path()).unwrap();
                let metric = series();
                let mut timestamp = 0;
                bencher.iter(|| {
                    if points == 1 {
                        engine
                            .write(metric.clone(), &Point::new(timestamp, 42.5))
                            .unwrap();
                    } else {
                        engine
                            .write_batch(
                                (timestamp..timestamp + points)
                                    .map(|timestamp| (metric.clone(), Point::new(timestamp, 42.5))),
                            )
                            .unwrap();
                    }
                    timestamp += points;
                });
            },
        );
    }
    group.finish();
}

/// What the single writer does for groups of writes when it doesn't wait for the disk. This is the most
/// that one of them can store, whatever the number of clients.
fn single_writer(criterion: &mut Criterion) {
    const SERIES: usize = 64;
    let mut group = criterion.benchmark_group("engine/unsafe_commit");
    for (writes, points) in [(1, 1), (64, 1), (1_024, 1), (64, 37)] {
        group.throughput(Throughput::Elements(writes * points));
        group.bench_function(
            BenchmarkId::from_parameter(format!("{writes}_writes_of_{points}")),
            |bencher| {
                let directory = scratch_directory();
                let options = EngineOptions {
                    durability: Durability::Unsafe,
                    ..EngineOptions::default()
                };
                let engine = Engine::open_with_options(directory.path(), options).unwrap();
                let series: Vec<SeriesKey> = (0..SERIES)
                    .map(|index| format!("bench.{index:03}").parse().unwrap())
                    .collect();
                let mut timestamps = 0..;
                // Connections prepare their writes themselves.
                let mut prepare = || {
                    let write = |series: &SeriesKey| {
                        let points = timestamps.by_ref().take(usize::try_from(points).unwrap());
                        let points = points.map(|time| (series.clone(), Point::new(time, 42.5)));
                        PreparedWrite::batch(points).unwrap()
                    };
                    let series = series.iter().cycle().take(usize::try_from(writes).unwrap());
                    series.map(write).collect()
                };
                bencher.iter_batched(
                    &mut prepare,
                    |writes| engine.commit(writes).unwrap(),
                    BatchSize::SmallInput,
                );
            },
        );
    }
    group.finish();
}

criterion_group! {
    name = write_path;
    config = Criterion::default()
        .sample_size(50)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(5));
    targets = cpu_stages, log_stages, engine_writes, single_writer
}
criterion_main!(write_path);
