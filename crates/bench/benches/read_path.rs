//! Times each stage of reading history separately, and whole queries, to show which stage is worth making faster.
//!
//! Everything is in the cache of the operating system, so this doesn't show how fast the disk is.

use std::{
    fs::File,
    hint::black_box,
    io::{Read as _, Seek as _, SeekFrom},
    path::Path,
    sync::Arc,
    thread,
    time::Duration,
};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nova_compression::{
    TimestampCodec, ValueCodec, decode_timestamps, decode_timestamps_into, decode_values,
    decode_values_into,
};
use nova_engine::{Durability, Engine, EngineLimits, EngineOptions, MemoryLimits};
use nova_query::{
    Aggregation, Cancellation, Function, Limits, Operation, Query, Statistics, TimeRange,
};
use nova_storage::{MAX_BLOCK_POINTS, OpenFiles, Segment, SegmentStore};
use nova_types::{Bounds, Point, Selector, SeriesKey, is_strictly_ascending};
use tempfile::TempDir;

/// The time between two points of a series.
const STEP: i64 = 10_000;

/// How the values of a series change.
#[derive(Clone, Copy)]
enum Shape {
    /// Never.
    Constant,
    /// Once in 20 points.
    Rarely,
    /// Each time, with one decimal place.
    Decimals,
    /// Each time, with no short decimal form.
    Precise,
}

impl Shape {
    const ALL: [(&str, Self); 4] = [
        ("constant", Self::Constant),
        ("rarely", Self::Rarely),
        ("decimals", Self::Decimals),
        ("precise", Self::Precise),
    ];

    fn value(self, index: i64) -> f64 {
        let index = i32::try_from(index).unwrap();
        let wave = (index.wrapping_mul(7919)) % 211;
        match self {
            Self::Constant => 42.5,
            Self::Rarely => f64::from(index / 20 % 50),
            Self::Decimals => f64::from(wave) / 10.0,
            Self::Precise => f64::from(wave) / 30.0,
        }
    }

    fn points(self, count: i64) -> impl Iterator<Item = Point> {
        (0..count).map(move |index| Point::new(index * STEP, self.value(index)))
    }
}

/// On the same device as the checkout, since the system's own temporary directory can be in memory.
fn scratch_directory() -> TempDir {
    tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
}

/// Writes a segment with one full block.
fn one_block(directory: &Path, shape: Shape) -> Segment {
    one_series(directory, shape, i64::try_from(MAX_BLOCK_POINTS).unwrap())
}

/// Writes a segment with one series of this many points.
fn one_series(directory: &Path, shape: Shape, count: i64) -> Segment {
    let mut store = SegmentStore::open(directory).unwrap();
    let mut writer = store.create_segment().unwrap();
    let key: Arc<SeriesKey> = Arc::new("cpu".parse().unwrap());
    writer.add_series(&key, shape.points(count)).unwrap();
    writer.finish().unwrap()
}

/// Ways to read the blocks of a long series from its file, which is in the cache of the operating system.
///
/// Mapping the file into memory would need `unsafe` code, which Nova forbids, so it isn't measured here. It would save
/// at most what `read_each_block` takes, the copy from the cache, and add a fault for each page instead.
fn files(criterion: &mut Criterion) {
    for (name, shape) in [Shape::ALL[2], Shape::ALL[3]] {
        let directory = scratch_directory();
        let segment = one_series(directory.path(), shape, 1_000_000);
        let series = segment.series().next().unwrap();
        let blocks: Vec<_> = series.blocks(i64::MIN, i64::MAX).collect();
        let ranges: Vec<_> = blocks
            .iter()
            .map(nova_storage::SegmentBlock::file_range)
            .collect();
        let (start, end) = (ranges[0].start, ranges[ranges.len() - 1].end);
        let mut group = criterion.benchmark_group(format!("files/{name}"));
        group.throughput(Throughput::Elements(1_000_000));
        // What a query does: read each block's bytes, check them and decode them into the memory of the last block.
        group.bench_function("read_and_decode_each_block", |bencher| {
            let mut files = OpenFiles::default();
            let mut columns = (Vec::new(), Vec::new());
            bencher.iter(|| {
                for block in &blocks {
                    columns = block
                        .read_columns_into(&mut files, std::mem::take(&mut columns))
                        .unwrap();
                }
            });
        });
        let file = File::open(segment.path()).unwrap();
        let mut buffer = vec![0; usize::try_from(end - start).unwrap()];
        // Only the copies from the cache, one system call for each block, as queries make them.
        group.bench_function("read_each_block", |bencher| {
            bencher.iter(|| {
                for range in &ranges {
                    let len = usize::try_from(range.end - range.start).unwrap();
                    read_exact_at(&file, &mut buffer[..len], range.start);
                }
            });
        });
        // The same bytes with one system call.
        group.bench_function("read_all_at_once", |bencher| {
            bencher.iter(|| read_exact_at(&file, &mut buffer, start));
        });
        // Through a buffer of the standard library, which copies the bytes once more.
        group.bench_function("buffered_reader", |bencher| {
            bencher.iter(|| {
                let mut reader = std::io::BufReader::with_capacity(64 * 1024, &file);
                reader.seek(SeekFrom::Start(start)).unwrap();
                for range in &ranges {
                    let len = usize::try_from(range.end - range.start).unwrap();
                    reader.read_exact(&mut buffer[..len]).unwrap();
                }
            });
        });
        group.finish();
    }
}

/// Fills a buffer from a position in a file, with one system call where the system has one for that, as Nova reads.
#[cfg(unix)]
fn read_exact_at(file: &File, buffer: &mut [u8], offset: u64) {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset).unwrap();
}

#[cfg(not(unix))]
fn read_exact_at(mut file: &File, buffer: &mut [u8], offset: u64) {
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.read_exact(buffer).unwrap();
}

/// What happens to one block, in the order in which it happens.
fn stages(criterion: &mut Criterion) {
    for (name, shape) in Shape::ALL {
        let directory = scratch_directory();
        let segment = one_block(directory.path(), shape);
        let block = segment.series().next().unwrap();
        let block = block.blocks(i64::MIN, i64::MAX).next().unwrap();
        let range = block.file_range();
        let count = i64::try_from(MAX_BLOCK_POINTS).unwrap();
        let (times, values): (Vec<i64>, Vec<f64>) = shape
            .points(count)
            .map(|point| (point.timestamp, point.value))
            .unzip();
        let encoded_times = TimestampCodec::smallest_for(&times).encode(&times);
        let encoded_values = ValueCodec::smallest_for(&values).encode(&values);

        let mut group = criterion.benchmark_group(format!("block/{name}"));
        group.throughput(Throughput::Elements(MAX_BLOCK_POINTS as u64));
        group.bench_function("1_open_file", |bencher| {
            bencher.iter(|| File::open(segment.path()).unwrap());
        });
        // Mapping the file into memory can save this stage at most.
        let mut file = File::open(segment.path()).unwrap();
        let mut bytes = vec![0; usize::try_from(range.end - range.start).unwrap()];
        group.bench_function("2_read_file", |bencher| {
            bencher.iter(|| {
                file.seek(SeekFrom::Start(range.start)).unwrap();
                file.read_exact(&mut bytes).unwrap();
            });
        });
        group.bench_function("3_checksum", |bencher| {
            bencher.iter(|| crc32fast::hash(black_box(&bytes)));
        });
        let (mut to_times, mut to_values) = (vec![0; times.len()], vec![0.0; values.len()]);
        group.bench_function("4_times_into_buffer", |bencher| {
            bencher.iter(|| decode_timestamps_into(black_box(&encoded_times), &mut to_times));
        });
        group.bench_function("4_times", |bencher| {
            bencher.iter(|| decode_timestamps(black_box(&encoded_times), times.len()));
        });
        group.bench_function("5_values_into_buffer", |bencher| {
            bencher.iter(|| decode_values_into(black_box(&encoded_values), &mut to_values));
        });
        group.bench_function("5_values", |bencher| {
            bencher.iter(|| decode_values(black_box(&encoded_values), values.len()));
        });
        group.bench_function("6_min_max_and_sum", |bencher| {
            bencher.iter(|| Statistics::of(black_box(&values)));
        });
        // Stages 2 to 5, and comparing the points with what the index says about them.
        group.bench_function("all_until_5", |bencher| {
            let mut files = OpenFiles::default();
            bencher.iter(|| block.read_columns(&mut files).unwrap());
        });
        // The same, into the memory of the columns of the block before, as queries read.
        group.bench_function("all_until_5_into_buffer", |bencher| {
            let mut files = OpenFiles::default();
            let mut columns = (Vec::new(), Vec::new());
            bencher.iter(|| {
                columns = block
                    .read_columns_into(&mut files, std::mem::take(&mut columns))
                    .unwrap();
            });
        });
        group.finish();
    }
}

/// Whether each timestamp is later than the one before, comparing `N` pairs at a time without stopping in between.
fn ascending_by<const N: usize>(timestamps: &[i64]) -> bool {
    let Some(pairs) = timestamps.len().checked_sub(1) else {
        return true;
    };
    let (earlier, later) = (&timestamps[..pairs], &timestamps[1..]);
    let (chunks, rest) = (earlier.chunks_exact(N), later.chunks_exact(N));
    let (earlier_rest, later_rest) = (chunks.remainder(), rest.remainder());
    for (earlier, later) in chunks.zip(rest) {
        if !earlier
            .iter()
            .zip(later)
            .fold(true, |all, (earlier, later)| all & (earlier < later))
        {
            return false;
        }
    }
    earlier_rest
        .iter()
        .zip(later_rest)
        .all(|(earlier, later)| earlier < later)
}

/// Loops that run over every point of a block that is read.
fn loops(criterion: &mut Criterion) {
    let count = i64::try_from(MAX_BLOCK_POINTS).unwrap();
    let timestamps: Vec<i64> = (0..count).map(|index| index * STEP).collect();
    let mut group = criterion.benchmark_group("loops/ascending");
    group.throughput(Throughput::Elements(MAX_BLOCK_POINTS as u64));
    group.bench_function("is_sorted_by", |bencher| {
        bencher.iter(|| black_box(&timestamps).is_sorted_by(|earlier, later| earlier < later));
    });
    group.bench_function("all_pairs", |bencher| {
        bencher.iter(|| {
            let timestamps = black_box(&timestamps);
            timestamps
                .windows(2)
                .fold(true, |all, pair| all & (pair[0] < pair[1]))
        });
    });
    group.bench_function("nova", |bencher| {
        bencher.iter(|| is_strictly_ascending(black_box(&timestamps)));
    });
    group.bench_function("by_8", |bencher| {
        bencher.iter(|| ascending_by::<8>(black_box(&timestamps)));
    });
    group.bench_function("by_32", |bencher| {
        bencher.iter(|| ascending_by::<32>(black_box(&timestamps)));
    });
    group.finish();
    let mut group = criterion.benchmark_group("loops/bounds");
    group.throughput(Throughput::Elements(MAX_BLOCK_POINTS as u64));
    for (name, shape) in [Shape::ALL[2], Shape::ALL[3]] {
        let values: Vec<f64> = shape.points(count).map(|point| point.value).collect();
        group.bench_function(name, |bencher| {
            bencher.iter(|| Bounds::of(black_box(&values)));
        });
    }
    group.finish();
}

/// Returns a database with all of these points on disk.
fn database(directory: &Path, series: i64, points: i64, shape: Shape) -> Engine {
    let total = usize::try_from(series * points).unwrap();
    let options = EngineOptions {
        durability: Durability::Fast,
        limits: EngineLimits {
            memory: MemoryLimits {
                segment_points: total,
                ..MemoryLimits::default()
            },
            ..EngineLimits::default()
        },
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(directory, options).unwrap();
    for number in 0..series {
        let key: SeriesKey = format!("cpu{{host=\"{number}\"}}").parse().unwrap();
        let points: Vec<_> = shape.points(points).collect();
        // A batch has to fit in one frame of the log, 16 KiB, and each point takes about 40 bytes here.
        for points in points.chunks(250) {
            let points = points.iter().map(|point| (key.clone(), point.clone()));
            engine.write_batch(points).unwrap();
        }
    }
    while engine.status().disk_segments == 0 || engine.status().sealed_segments > 0 {
        thread::sleep(Duration::from_millis(1));
    }
    engine
}

fn aggregate(function: Function, bucket_width: Option<i64>, all: bool) -> Operation {
    Operation::Aggregate(Aggregation {
        function,
        bucket_width,
        group_by: all.then(Vec::new),
    })
}

/// Whole queries, as a connection runs them.
fn queries(criterion: &mut Criterion) {
    const HOUR: i64 = 3_600_000;
    let limits = Limits {
        max_result_points: 10_000_000,
        ..Limits::default()
    };
    // A long time of one series, and a short time of many.
    for (size, series, points) in [("1x1000000", 1, 1_000_000), ("1000x1000", 1_000, 1_000)] {
        // Values that rarely change are stored as runs, which aggregations add up without unpacking them.
        for (name, shape) in [Shape::ALL[0], Shape::ALL[1], Shape::ALL[2]] {
            let directory = scratch_directory();
            let engine = database(directory.path(), series, points, shape);
            let mut group = criterion.benchmark_group(format!("query/{size}/{name}"));
            group.sample_size(20);
            group.throughput(Throughput::Elements((series * points).cast_unsigned()));
            for (what, operation) in [
                ("points", Operation::Points),
                ("last_1", Operation::Last(1)),
                // Only the blocks at both ends are read, or none.
                ("sum", aggregate(Function::Sum, None, true)),
                // All blocks are read, because each is in many buckets.
                ("max_by_hour", aggregate(Function::Max, Some(HOUR), true)),
                ("avg_by_hour", aggregate(Function::Avg, Some(HOUR), true)),
                (
                    "avg_by_minute",
                    aggregate(Function::Avg, Some(HOUR / 60), true),
                ),
                // This always needs each point.
                ("rate", aggregate(Function::Rate, None, true)),
            ] {
                let selector: Selector = "cpu".parse().unwrap();
                let range = TimeRange::new(1, points * STEP).unwrap();
                let query = Query::new(selector, range, operation).unwrap();
                let cancellation = Cancellation::new();
                group.bench_function(BenchmarkId::from_parameter(what), |bencher| {
                    bencher.iter(|| engine.query(&query, &limits, &cancellation).unwrap());
                });
            }
            group.finish();
        }
    }
}

criterion_group! {
    name = read_path;
    config = Criterion::default()
        .sample_size(50)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2));
    targets = stages, loops, files, queries
}
criterion_main!(read_path);
