//! Reports how long writes wait while somebody asks what a large database contains.
//!
//! ```text
//! cargo run --release -p nova-engine --example discovery [series] [metrics|values] [seconds]
//! ```
//!
//! Without arguments, there are 1,000,000 series, and each command runs for 5 seconds. With `values`, they
//! belong to 10 metrics, and one label has 100,000 values. With `metrics`, each series has a metric of its own.
//!
//! One thread repeats a command. Another tries to write a point to one series more than the limit allows, every 20
//! microseconds. Such a write is refused, but it waits for the same locks as any other, and never for the disk, which
//! would hide the difference.

use std::{
    env,
    error::Error,
    hint::{self, black_box},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use nova_engine::{
    Description, Engine, EngineError, EngineLimits, EngineOptions, IndexLimits, MemoryLimits,
    PreparedWrite,
};
use nova_query::{Cancellation, Limits};
use nova_types::{Listed, NameKind, Point, Selector, SeriesKey};

const METRICS: usize = 10;
const HOSTS: usize = 1_000;
/// Series that are described with a label, as `TS.CREATE` does.
const DESCRIBED: usize = 100_000;

/// How long to wait between two writes.
const PAUSE: Duration = Duration::from_micros(20);

type Command = (String, Box<dyn Fn(&Engine) + Sync>);

fn main() -> Result<(), Box<dyn Error>> {
    let mut arguments = env::args().skip(1);
    let series: usize = arguments
        .next()
        .map_or(Ok(1_000_000), |count| count.parse())?;
    let one_metric_each = arguments.next().is_some_and(|shape| shape == "metrics");
    let seconds = arguments.next().map_or(Ok(5), |count| count.parse())?;
    let time = Duration::from_secs(seconds);

    let directory = tempfile::tempdir()?;
    let engine = Engine::open_with_options(directory.path(), options(series))?;
    let started = Instant::now();
    fill(&engine, series, one_metric_each)?;
    let status = engine.status();
    println!(
        "{} series of {} metrics, {} MiB, written in {:.1?}\n",
        status.series,
        status.metrics,
        status.memory_bytes / 1024 / 1024,
        started.elapsed(),
    );

    println!(
        "{:>9} {:>9} {:>9} {:>9} {:>9}  command",
        "writes/s", "p50", "p99.9", "longest", "takes"
    );
    for (name, command) in commands(one_metric_each) {
        let (mut writes, duration) = measure(&engine, time, &*command);
        writes.sort_unstable();
        let at = |part: usize| writes[(writes.len() - 1) * part / 1_000];
        println!(
            "{:>9} {:>9.1?} {:>9.1?} {:>9.1?} {:>9.1?}  {name}",
            writes.len() / usize::try_from(seconds)?.max(1),
            at(500),
            at(999),
            at(1_000),
            duration,
        );
    }
    Ok(())
}

fn options(series: usize) -> EngineOptions {
    EngineOptions {
        limits: EngineLimits {
            series: IndexLimits {
                series,
                ..IndexLimits::NONE
            },
            memory: MemoryLimits {
                total_bytes: 8 << 30,
                ..MemoryLimits::default()
            },
        },
        ..EngineOptions::default()
    }
}

fn key(number: usize, one_metric_each: bool) -> SeriesKey {
    let metric = if one_metric_each {
        number
    } else {
        number % METRICS
    };
    let host = number / METRICS % HOSTS;
    let text = format!(
        r#"service.metric_{metric:07}{{host="host-{host}",pod="pod-{}",region="region-{}"}}"#,
        number / METRICS,
        host % 10,
    );
    text.parse().expect("the series is valid")
}

fn fill(engine: &Engine, series: usize, one_metric_each: bool) -> Result<(), Box<dyn Error>> {
    let numbers: Vec<_> = (0..series).collect();
    for numbers in numbers.chunks(10_000) {
        let writes = numbers.chunks(100).map(|numbers| {
            let points = numbers.iter();
            PreparedWrite::batch(
                points.map(|number| (key(*number, one_metric_each), Point::new(1, 1.0))),
            )
        });
        engine.commit(writes.collect::<Result<_, _>>()?)?;
    }
    let described = (0..DESCRIBED.min(series)).map(|number| {
        let labels = vec![("room".to_owned(), format!("room {number}"))];
        let description = Description {
            retention: None,
            labels,
        };
        let series = format!(r#"sensor{{id="{number}"}}"#);
        (series.parse().expect("the series is valid"), description)
    });
    for result in engine.create_many_series(described.collect()) {
        result?;
    }
    Ok(())
}

fn commands(one_metric_each: bool) -> Vec<Command> {
    let metric = key(0, one_metric_each).metric;
    let selector = move |conditions: &str| -> Selector {
        format!("{metric}{{{conditions}}}")
            .parse()
            .expect("the selector is valid")
    };
    let values = |label: &str, selector| Listed::Values {
        label: label.to_owned(),
        selector,
    };
    let list = |name: &str, listed: Listed, limit: usize| -> Command {
        let run = move |engine: &Engine| {
            let found = engine.list(
                &listed,
                None,
                limit,
                &Limits::default(),
                &Cancellation::new(),
            );
            black_box(found.expect("the list is short enough"));
        };
        (format!("LIST {name} LIMIT {limit}"), Box::new(run))
    };
    let top = |name: &str, kind: NameKind| -> Command {
        let run = move |engine: &Engine| {
            let found = engine.largest(&kind, 10, &Limits::default(), &Cancellation::new());
            black_box(found.expect("there are few names"));
        };
        (format!("TOP {name}"), Box::new(run))
    };
    let memory = |name: &str, selector: Option<Selector>| -> Command {
        let run = move |engine: &Engine| {
            let (limits, cancellation) = (Limits::default(), Cancellation::new());
            let used = engine.memory_use(selector.as_ref(), &limits, &cancellation);
            black_box(used.expect("there is enough time"));
        };
        (format!("MEMORY {name}"), Box::new(run))
    };
    let pod = || NameKind::ValueOf("pod".to_owned());
    let room = || NameKind::ValueOf("room".to_owned());
    vec![
        // For comparison.
        (
            "nothing".to_owned(),
            Box::new(|_: &Engine| thread::sleep(Duration::from_millis(1))),
        ),
        list("METRICS", Listed::Metrics, 10_000),
        list("LABELS", Listed::Labels(None), 10_000),
        list(
            "LABELS <metric>",
            Listed::Labels(Some(selector(""))),
            10_000,
        ),
        list("VALUES pod", values("pod", None), 10_000),
        list(
            "VALUES pod <metric>",
            values("pod", Some(selector(""))),
            10_000,
        ),
        list("SERIES <metric>", Listed::Series(selector("")), 10_000),
        list(
            r#"SERIES <metric>{pod=~".*7"}"#,
            Listed::Series(selector(r#"pod=~".*7""#)),
            10_000,
        ),
        list("VALUES room", values("room", None), 10_000),
        top("METRICS", NameKind::Metric),
        top("LABELS", NameKind::Label),
        top("VALUES pod", pod()),
        top("VALUES room", room()),
        memory("", None),
        memory("<metric>", Some(selector(""))),
    ]
}

/// Tries to write for some time while another thread repeats a command. Returns how long each write took, and
/// the median time of the command.
fn measure(
    engine: &Engine,
    time: Duration,
    command: &(dyn Fn(&Engine) + Sync),
) -> (Vec<Duration>, Duration) {
    let one_too_many: SeriesKey = "one.too.many".parse().expect("the series is valid");
    let is_done = AtomicBool::new(false);
    thread::scope(|scope| {
        let repeated = scope.spawn(|| {
            let mut times = Vec::new();
            while !is_done.load(Ordering::Relaxed) {
                let started = Instant::now();
                command(engine);
                times.push(started.elapsed());
            }
            times.sort_unstable();
            times[times.len() / 2]
        });
        let started = Instant::now();
        let mut writes = Vec::new();
        while started.elapsed() < time {
            let now = Instant::now();
            let result = engine.write(one_too_many.clone(), &Point::new(1, 1.0));
            writes.push(now.elapsed());
            assert!(matches!(result, Err(EngineError::Index(_))), "{result:?}");
            while now.elapsed() < PAUSE {
                hint::spin_loop();
            }
        }
        is_done.store(true, Ordering::Relaxed);
        (writes, repeated.join().expect("the command succeeds"))
    })
}
