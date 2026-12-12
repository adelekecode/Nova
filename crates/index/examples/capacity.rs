//! Reports the memory use and lookup times of a large index.
//!
//! ```text
//! cargo run --release -p nova-index --example capacity [series]
//! ```
//!
//! Without an argument, it creates 100,000 series. Every series has a host, region, and path, which
//! other series share, and a pod of its own, which is the worst case for an index.

use std::{
    env,
    error::Error,
    fs,
    process::{self, Command},
    time::{Duration, Instant},
};

use nova_index::{IndexLimits, SeriesIndex};
use nova_types::{LabelMatcher, LabelSet, MatchKind, MetricName, Selector, SeriesKey};

const METRICS: usize = 20;
const HOSTS: usize = 1000;
const REGIONS: usize = 10;
const ROUNDS: usize = 21;

/// Matchers of each measured selector.
const LOOKUPS: &[&[(&str, MatchKind, &str)]] = &[
    &[],
    &[("pod", MatchKind::Equal, "pod-4242")],
    &[("host", MatchKind::Equal, "host-42")],
    &[
        ("region", MatchKind::Equal, "region-2"),
        ("path", MatchKind::Equal, "/api/0"),
    ],
    &[("region", MatchKind::NotEqual, "region-2")],
    &[("pod", MatchKind::Exists, "")],
    &[("pod", MatchKind::Missing, "")],
    &[("region", MatchKind::Regex, "region-[2-4]")],
    &[("host", MatchKind::Regex, "host-4.*")],
    &[("pod", MatchKind::Regex, "pod-.*7")],
    &[
        ("host", MatchKind::Equal, "host-42"),
        ("pod", MatchKind::NotRegex, "pod-.*7"),
    ],
];

fn main() -> Result<(), Box<dyn Error>> {
    let count = env::args()
        .nth(1)
        .map_or(Ok(100_000), |count| count.parse::<usize>())?;
    let limits = IndexLimits {
        series: count,
        series_per_metric: count,
        values_per_label: count,
    };

    let before = resident_kib()?;
    let mut index = SeriesIndex::new(limits);
    let start = Instant::now();
    for number in 0..count {
        index.get_or_create(&series(number)?)?;
    }
    println!("{count} series created in {:?}", start.elapsed());
    let resident = resident_kib()?.saturating_sub(before);
    let estimate = index.memory_bytes() / 1024;
    println!("memory: {resident} KiB resident, {estimate} KiB estimated");

    println!("\nmedian lookup time over {ROUNDS} rounds:");
    for matchers in LOOKUPS {
        let name = matchers
            .iter()
            .map(|(name, kind, value)| format!("{name} {kind:?} {value}"))
            .collect::<Vec<_>>()
            .join(", ");
        report(&index, &format!("[{name}]"), matchers)?;
    }

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("index");
    let start = Instant::now();
    index.save(&path)?;
    let size = fs::metadata(&path)?.len() / 1024;
    println!("\nsnapshot: {size} KiB, saved in {:?}", start.elapsed());
    let start = Instant::now();
    let loaded = SeriesIndex::load(&path, limits)?;
    println!("{} series loaded in {:?}", loaded.len(), start.elapsed());
    Ok(())
}

fn series(number: usize) -> Result<SeriesKey, Box<dyn Error>> {
    let metric = MetricName::new(format!("service.metric_{}", number % METRICS))?;
    let host = number / METRICS % HOSTS;
    let labels = LabelSet::new([
        ("host", format!("host-{host}")),
        ("region", format!("region-{}", host % REGIONS)),
        ("path", format!("/api/{}", number / METRICS / HOSTS)),
        ("pod", format!("pod-{number}")),
    ])?;
    Ok(SeriesKey::new(metric, labels))
}

/// Prints how long a selector takes on the metric that holds series 4242.
fn report(
    index: &SeriesIndex,
    name: &str,
    matchers: &[(&str, MatchKind, &str)],
) -> Result<(), Box<dyn Error>> {
    let matchers = matchers
        .iter()
        .map(|(name, kind, value)| LabelMatcher {
            name: (*name).to_owned(),
            kind: *kind,
            value: (*value).to_owned(),
        })
        .collect();
    let selector = Selector {
        metric: MetricName::new(format!("service.metric_{}", 4242 % METRICS))?,
        matchers,
    };
    let mut found = 0;
    let mut times = [Duration::ZERO; ROUNDS];
    for time in &mut times {
        let start = Instant::now();
        found = index.select(&selector)?.len();
        *time = start.elapsed();
    }
    times.sort_unstable();
    println!("  {:>10.1?}  {found:>6} series  {name}", times[ROUNDS / 2]);
    Ok(())
}

/// Returns how much physical memory this process uses, in KiB.
fn resident_kib() -> Result<usize, Box<dyn Error>> {
    let pid = process::id().to_string();
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().parse()?)
}
