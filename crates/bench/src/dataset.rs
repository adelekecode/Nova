//! Deterministic data that resembles common time-series workloads.

use std::fmt::Write as _;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// First timestamp of the realistic datasets.
const START: i64 = 1_700_000_000_000;
/// Roughly how many points a read covers.
const POINTS_PER_READ: i64 = 100;
const HOST_METRICS: [&str; 4] = ["cpu.usage", "mem.used", "net.rx_bytes", "http.errors"];
const SENSOR_METRICS: [&str; 2] = ["temperature", "battery"];
/// Metrics of the dataset with many series, so that many clients stay within the server's limit on
/// series per metric.
const SERVICE_METRICS: usize = 10;

/// The shape of the generated data. Each client writes its own series, taking turns between them.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Dataset {
    /// One series with a fixed value and consecutive timestamps.
    #[default]
    Constant,
    /// 20 hosts reporting gauges, a growing counter, and mostly-zero errors every 10 seconds.
    Infrastructure,
    /// 500 sensors reporting slowly drifting readings about once a minute, at irregular times.
    Iot,
    /// 50 symbols trading at irregular intervals, with prices moving in steps of 0.01.
    Financial,
    /// 10,000 counters spread over 10 services, each updated every 15 seconds.
    ManySeries,
}

impl Dataset {
    const fn series_count(self) -> usize {
        match self {
            Self::Constant => 1,
            Self::Infrastructure => 20 * HOST_METRICS.len(),
            Self::Iot => 500 * SENSOR_METRICS.len(),
            Self::Financial => 50,
            Self::ManySeries => 10_000,
        }
    }

    /// Returns points per request that fit in one atomic write with this dataset's series.
    pub const fn default_batch_sizes(self) -> [usize; 3] {
        match self {
            Self::Constant => [1, 10, 37],
            _ => [1, 10, 20],
        }
    }

    /// Returns how far back a read of one series goes, in milliseconds.
    pub const fn read_span(self) -> i64 {
        let typical_interval = match self {
            Self::Constant => 1,
            Self::Infrastructure => 10_000,
            Self::Iot => 60_000,
            Self::Financial => 250,
            Self::ManySeries => 15_000,
        };
        typical_interval * POINTS_PER_READ
    }

    fn series(self, client: usize, series: usize) -> String {
        match self {
            Self::Constant => format!("bench.{client:03}"),
            Self::Infrastructure => {
                let (host, kind) = (series / HOST_METRICS.len(), series % HOST_METRICS.len());
                format!(
                    r#"{}{{host="web-{client:03}-{host:02}",region="eu-{}"}}"#,
                    HOST_METRICS[kind],
                    host % 3
                )
            }
            Self::Iot => {
                let (device, kind) = (series / SENSOR_METRICS.len(), series % SENSOR_METRICS.len());
                format!(
                    r#"{}{{device="{client:03}-{device:03}"}}"#,
                    SENSOR_METRICS[kind]
                )
            }
            Self::Financial => format!(r#"price{{symbol="S{client:03}-{series:02}"}}"#),
            Self::ManySeries => {
                let metric = series % SERVICE_METRICS;
                format!(r#"service-{metric}.requests{{cluster="{client:03}",pod="{series:04}"}}"#)
            }
        }
    }

    /// Returns the state before the first point. Its level is in the unit that `advance` uses.
    fn initial(self, series: usize) -> Series {
        let (timestamp, level) = match self {
            Self::Constant => (-1, 0.0),
            Self::Infrastructure => (START, [300.0, 1_000_000.0, 0.0, 0.0][series % 4]),
            Self::Iot => (START, [210.0, 3_300.0][series % 2]),
            Self::Financial => (START, 10_000.0),
            Self::ManySeries => (START, 0.0),
        };
        Series {
            timestamp,
            level,
            late: None,
        }
    }

    /// Moves a series to its next point. Levels are whole numbers, so that values keep the few
    /// decimal places that real measurements have.
    fn advance(self, index: usize, series: &mut Series, random: &mut Random) -> (i64, f64) {
        series.timestamp += match self {
            Self::Constant => 1,
            Self::Infrastructure => 10_000,
            Self::Iot => 59_500 + i64::from(random.below(1_000)),
            Self::Financial => 1 + i64::from(random.below(500)),
            Self::ManySeries => 15_000,
        };
        let level = &mut series.level;
        let value = match self {
            Self::Constant => 42.5,
            Self::Infrastructure => match index % HOST_METRICS.len() {
                // A percentage, in tenths.
                0 => random.walk(level, 20, 0.0, 1_000.0) / 10.0,
                // Bytes, in pages of 4 KiB.
                1 => random.walk(level, 500, 0.0, 4_000_000.0) * 4_096.0,
                2 => random.grow(level, 1_000_000),
                _ if random.below(50) == 0 => f64::from(1 + random.below(20)),
                _ => 0.0,
            },
            // Degrees, in tenths.
            Self::Iot if index.is_multiple_of(SENSOR_METRICS.len()) => {
                random.walk(level, 1, -400.0, 850.0) / 10.0
            }
            // Volts, in thousandths. Batteries only run down.
            Self::Iot => {
                if random.below(100) == 0 {
                    *level = (*level - 1.0).max(0.0);
                }
                *level / 1_000.0
            }
            Self::Financial => random.walk(level, 3, 1.0, 1_000_000.0) / 100.0,
            Self::ManySeries => random.grow(level, 1_000),
        };
        (series.timestamp, value)
    }
}

/// The order in which the points of each series are sent.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Order {
    /// Ascending timestamps.
    #[default]
    Ordered,
    /// About one point in 18 arrives late, after several newer points of its series.
    OutOfOrder,
}

struct Series {
    timestamp: i64,
    level: f64,
    /// A point held back to be sent out of order.
    late: Option<(i64, f64)>,
}

/// A point that was written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Written {
    pub series: String,
    pub timestamp: i64,
}

/// A write command and the last point in it.
pub struct Request {
    pub command: String,
    pub last: Written,
}

/// Generates one client's writes. Equal arguments give equal data, and no point is sent twice.
pub struct Generator {
    dataset: Dataset,
    order: Order,
    client: usize,
    random: Random,
    series: Vec<Series>,
    turn: usize,
}

impl Generator {
    pub fn new(dataset: Dataset, order: Order, seed: u64, client: usize) -> Self {
        Self {
            dataset,
            order,
            client,
            random: Random(seed.wrapping_add(client as u64)),
            series: (0..dataset.series_count())
                .map(|series| dataset.initial(series))
                .collect(),
            turn: 0,
        }
    }

    /// Builds the next `WRITE`, or a `BATCH` for more than one point.
    ///
    /// # Panics
    ///
    /// Panics if `points` is zero.
    pub fn next_request(&mut self, points: usize) -> Request {
        assert!(points > 0, "a request needs at least one point");
        let mut command = String::from(if points == 1 { "WRITE" } else { "BATCH" });
        let mut last = None;
        for _ in 0..points {
            let (series, timestamp, value) = self.next_point();
            let series = self.dataset.series(self.client, series);
            write!(command, " {series} {timestamp} {value}").expect("write to string");
            last = Some(Written { series, timestamp });
        }
        command.push('\n');
        Request {
            command,
            last: last.expect("at least one point"),
        }
    }

    fn next_point(&mut self) -> (usize, i64, f64) {
        let index = self.turn;
        self.turn = (self.turn + 1) % self.series.len();
        let series = &mut self.series[index];
        let random = &mut self.random;

        if self.order == Order::OutOfOrder {
            if let Some((timestamp, value)) = series.late.take_if(|_| random.below(8) == 0) {
                return (index, timestamp, value);
            }
            if series.late.is_none() && random.below(10) == 0 {
                series.late = Some(self.dataset.advance(index, series, random));
            }
        }
        let (timestamp, value) = self.dataset.advance(index, series, random);
        (index, timestamp, value)
    }
}

/// The `SplitMix64` generator: small, fast, and the same on every platform.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mixed = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    /// Returns a whole number from zero up to, but not including, `limit`.
    fn below(&mut self, limit: u32) -> u32 {
        let scaled = (self.next() >> 32) * u64::from(limit);
        u32::try_from(scaled >> 32).expect("smaller than the limit")
    }

    /// Moves a level up or down by at most `step`, staying between `min` and `max`.
    fn walk(&mut self, level: &mut f64, step: u32, min: f64, max: f64) -> f64 {
        let change = f64::from(self.below(2 * step + 1)) - f64::from(step);
        *level = (*level + change).clamp(min, max);
        *level
    }

    /// Raises a level by less than `limit`.
    fn grow(&mut self, level: &mut f64, limit: u32) -> f64 {
        *level += f64::from(self.below(limit));
        *level
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use clap::ValueEnum;
    use nova_protocol::{Command, parse};
    use nova_storage::{WalFrame, WalRecord};
    use nova_types::Point;

    use super::{Dataset, Generator, Order};

    fn generator(dataset: Dataset, order: Order, seed: u64) -> Generator {
        Generator::new(dataset, order, seed, 2)
    }

    #[test]
    fn builds_single_and_batch_commands() {
        let mut constant = generator(Dataset::Constant, Order::Ordered, 0);
        assert_eq!(constant.next_request(1).command, "WRITE bench.002 0 42.5\n");
        let batch = constant.next_request(2);
        assert_eq!(batch.command, "BATCH bench.002 1 42.5 bench.002 2 42.5\n");
        assert_eq!(batch.last.series, "bench.002");
        assert_eq!(batch.last.timestamp, 2);
    }

    #[test]
    fn data_depends_only_on_the_seed() {
        for &dataset in Dataset::value_variants() {
            let commands = |seed| {
                let mut generator = generator(dataset, Order::OutOfOrder, seed);
                (0..50)
                    .map(|_| generator.next_request(20).command)
                    .collect::<String>()
            };
            assert_eq!(commands(1), commands(1), "{dataset:?}");
            if dataset != Dataset::Constant {
                assert_ne!(commands(1), commands(9), "{dataset:?}");
            }
        }
    }

    #[test]
    fn no_point_is_generated_twice() {
        for &dataset in Dataset::value_variants() {
            for order in [Order::Ordered, Order::OutOfOrder] {
                let mut generator = generator(dataset, order, 3);
                let mut seen = HashSet::new();
                for _ in 0..30_000 {
                    let (series, timestamp, value) = generator.next_point();
                    assert!(value.is_finite());
                    assert!(seen.insert((series, timestamp)), "{dataset:?} {order:?}");
                }
            }
        }
    }

    #[test]
    fn only_out_of_order_data_has_late_points() {
        let late_points = |dataset, order| {
            let mut generator = generator(dataset, order, 4);
            let mut newest = vec![i64::MIN; generator.series.len()];
            (0..20_000)
                .filter(|_| {
                    let (series, timestamp, _) = generator.next_point();
                    let late = timestamp < newest[series];
                    newest[series] = newest[series].max(timestamp);
                    late
                })
                .count()
        };
        for dataset in [
            Dataset::Constant,
            Dataset::Infrastructure,
            Dataset::Financial,
        ] {
            assert_eq!(late_points(dataset, Order::Ordered), 0, "{dataset:?}");
            let late = late_points(dataset, Order::OutOfOrder);
            assert!((600..1_600).contains(&late), "{dataset:?}: {late} late");
        }
    }

    /// The default batch sizes must not be refused for being too large.
    #[test]
    fn default_batches_fit_in_one_log_frame() {
        for &dataset in Dataset::value_variants() {
            let mut generator = Generator::new(dataset, Order::OutOfOrder, 5, 999);
            let points = *dataset.default_batch_sizes().last().unwrap();
            for _ in 0..200 {
                let request = generator.next_request(points);
                let Command::Batch { writes } = parse(&request.command).unwrap() else {
                    panic!("expected a batch");
                };
                assert_eq!(writes.len(), points);
                let records: Vec<_> = writes
                    .into_iter()
                    .map(|write| WalRecord {
                        series: write.series,
                        point: Point::new(write.timestamp, write.value),
                    })
                    .collect();
                WalFrame::batch(&records).unwrap();
            }
        }
    }
}
