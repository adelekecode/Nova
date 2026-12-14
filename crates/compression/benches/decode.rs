//! Measures how fast each codec decodes typical columns into a buffer that is already allocated,
//! as a scan does, and how long encoding values takes.

use std::{hint::black_box, time::Duration};

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nova_compression::{
    TimestampCodec, ValueCodec, compress_block, decode_strings, decode_timestamps_into,
    decode_values_into, decompress_block, encode_strings, encode_values,
};

#[path = "../tests/codecs/datasets.rs"]
mod datasets;

fn timestamps(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("decode/timestamps");
    for dataset in datasets::datasets() {
        group.throughput(Throughput::Elements(dataset.timestamps.len() as u64));
        for codec in TimestampCodec::ALL {
            let encoded = codec.encode(&dataset.timestamps);
            let mut decoded = vec![0; dataset.timestamps.len()];
            group.bench_function(
                BenchmarkId::new(format!("{codec:?}"), dataset.name),
                |bencher| {
                    bencher.iter(|| {
                        decode_timestamps_into(black_box(&encoded), &mut decoded).unwrap();
                        black_box(&decoded);
                    });
                },
            );
        }
    }
    group.finish();
}

fn values(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("decode/values");
    for dataset in datasets::datasets() {
        group.throughput(Throughput::Elements(dataset.values.len() as u64));
        for codec in ValueCodec::ALL {
            let encoded = codec.encode(&dataset.values);
            let mut decoded = vec![0.0; dataset.values.len()];
            group.bench_function(
                BenchmarkId::new(format!("{codec:?}"), dataset.name),
                |bencher| {
                    bencher.iter(|| {
                        decode_values_into(black_box(&encoded), &mut decoded).unwrap();
                        black_box(&decoded);
                    });
                },
            );
        }
    }
    group.finish();
}

/// Choosing a codec takes most of the time, since the size of each encoding is calculated.
fn encoding_values(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("encode/values");
    for dataset in datasets::datasets() {
        group.throughput(Throughput::Elements(dataset.values.len() as u64));
        for codec in ValueCodec::ALL {
            group.bench_function(
                BenchmarkId::new(format!("{codec:?} length"), dataset.name),
                |bencher| bencher.iter(|| codec.encoded_len(black_box(&dataset.values))),
            );
        }
        group.bench_function(BenchmarkId::new("smallest", dataset.name), |bencher| {
            bencher.iter(|| encode_values(black_box(&dataset.values)));
        });
    }
    group.finish();
}

fn strings_and_blocks(criterion: &mut Criterion) {
    let hosts: Vec<String> = (0..4_096)
        .map(|index| format!("web-{:02}", index % 50))
        .collect();
    let mut group = criterion.benchmark_group("decode/strings");
    group.throughput(Throughput::Elements(hosts.len() as u64));
    group.bench_function("Dictionary", |bencher| {
        let encoded = encode_strings(&hosts);
        bencher.iter(|| decode_strings(black_box(&encoded), hosts.len()).unwrap());
    });
    group.finish();

    let block = hosts.join(" ").into_bytes();
    let mut group = criterion.benchmark_group("decode/blocks");
    group.throughput(Throughput::Bytes(block.len() as u64));
    group.bench_function("Lz4", |bencher| {
        let encoded = compress_block(&block);
        bencher.iter(|| decompress_block(black_box(&encoded)).unwrap());
    });
    group.finish();
}

criterion_group! {
    name = decode;
    config = Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_secs(1));
    targets = timestamps, values, encoding_values, strings_and_blocks
}
criterion_main!(decode);
