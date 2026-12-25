//! Made-up data of a small café, so that people can look around before they send anything themselves.

use std::{
    collections::HashMap,
    f64::consts::TAU,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nova_client::{Point, SeriesKey};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::{command, instances::Instance, time};

/// New points arrive for this long.
const LIVE: Duration = Duration::from_secs(60 * 60);
const LIVE_STEP: i64 = 2 * time::SECOND;

#[derive(Default)]
pub struct Samples(Mutex<HashMap<Uuid, JoinHandle<()>>>);

impl Samples {
    /// Fills a database as soon as there is an `instance` of it.
    pub fn start(&self, id: Uuid, instance: impl Future<Output = Arc<Instance>> + Send + 'static) {
        let task = tokio::spawn(async move {
            if let Err(error) = fill(&*instance.await).await {
                tracing::warn!(database = %id, message = error.message, "sample data stopped");
            }
        });
        let previous = self.tasks().insert(id, task);
        if let Some(previous) = previous {
            previous.abort();
        }
    }

    pub fn stop(&self, id: Uuid) {
        if let Some(task) = self.tasks().remove(&id) {
            task.abort();
        }
    }

    pub fn is_running(&self, id: Uuid) -> bool {
        self.tasks()
            .get(&id)
            .is_some_and(|task| !task.is_finished())
    }

    fn tasks(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, JoinHandle<()>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

async fn fill(instance: &Instance) -> crate::error::ApiResult<()> {
    let now = time::now();
    // A point each minute, and lately as many as will follow, so that a chart of the last minutes is full at once.
    let recent = (now - 10 * time::MINUTE) / time::MINUTE * time::MINUTE;
    let minutes = (recent - time::DAY) / time::MINUTE..recent / time::MINUTE;
    // In the middle of its minute, so that a counter makes no step where the dense points begin.
    let moments = minutes.map(|minute| minute * time::MINUTE + time::MINUTE / 2);
    let moments =
        moments.chain((0..=(now - recent) / LIVE_STEP).map(|step| recent + step * LIVE_STEP));
    let points = moments.flat_map(at).collect();
    command::write(instance, points).await?;
    let began = Instant::now();
    let mut interval = tokio::time::interval(Duration::from_millis(LIVE_STEP.unsigned_abs()));
    while began.elapsed() < LIVE {
        interval.tick().await;
        command::write(instance, at(time::now()).collect()).await?;
    }
    Ok(())
}

/// All values at one moment. The same moment always has the same values.
pub fn at(time: i64) -> impl Iterator<Item = (SeriesKey, Point)> {
    #[allow(clippy::cast_precision_loss)]
    let hours = time as f64 / time::HOUR as f64;
    // 0 at night and 1 in the early afternoon.
    let day = (0.5 - 0.5 * ((hours - 1.0) / 24.0 * TAU).cos()).clamp(0.0, 1.0);
    let wave = move |period: f64, phase: f64| ((hours / period + phase) * TAU).sin();
    let noise = move |series: u64| noise(time, series);
    let oven_is_on = wave(0.75, 0.2) > 0.1 && day > 0.35;
    let visitors = 4.0 + 46.0 * day * day + 7.0 * wave(0.6, 0.0) + 3.0 * wave(0.17, 0.4);
    // A counter of everybody since a day long ago, so it only ever grows.
    let total = |share: f64, phase: f64| {
        let per_hour = 900.0 * share;
        ((hours - 490_000.0) * per_hour + 24.0 / TAU * per_hour * 0.8 * wave(24.0, phase)).floor()
    };
    let values = [
        (
            r#"temperature{room="kitchen"}"#,
            22.5 + 4.0 * day + 1.2 * wave(0.75, 0.1) + 0.25 * noise(1),
        ),
        (
            r#"temperature{room="dining"}"#,
            20.5 + 2.5 * day + 0.4 * wave(2.2, 0.3) + 0.15 * noise(2),
        ),
        (
            r#"temperature{room="cellar"}"#,
            12.5 + 0.3 * day + 0.2 * wave(5.0, 0.0) + 0.05 * noise(3),
        ),
        (
            r#"power_watts{device="oven"}"#,
            if oven_is_on {
                2100.0 + 60.0 * noise(4)
            } else {
                8.0 + noise(4)
            },
        ),
        (
            r#"power_watts{device="fridge"}"#,
            if wave(0.5, 0.0) > -0.2 {
                140.0 + 5.0 * noise(5)
            } else {
                12.0 + noise(5)
            },
        ),
        (
            r#"power_watts{device="coffee_machine"}"#,
            90.0 + 950.0 * day * (0.5 + 0.5 * wave(0.13, 0.0)) + 25.0 * noise(6),
        ),
        ("visitors", (visitors + 1.5 * noise(7)).max(0.0).round()),
        (r#"web.requests_total{page="menu"}"#, total(1.0, 0.45)),
        (r#"web.requests_total{page="booking"}"#, total(0.4, 0.5)),
        (
            r#"web.latency_ms{page="menu"}"#,
            38.0 + 14.0 * day + 5.0 * wave(0.4, 0.0) + 4.0 * noise(8).abs(),
        ),
        (
            r#"web.latency_ms{page="booking"}"#,
            85.0 + 40.0 * day + 12.0 * wave(0.3, 0.6) + 14.0 * noise(9).abs(),
        ),
    ];
    values.into_iter().filter_map(move |(series, value)| {
        Some((
            series.parse().ok()?,
            Point::new(time, (value * 100.0).round() / 100.0),
        ))
    })
}

/// A number from -1 to 1 that looks random, but only depends on the moment and the series.
pub fn noise(time: i64, series: u64) -> f64 {
    let mut bits = time.unsigned_abs().wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ series.wrapping_mul(0xd6e8_feb8_6659_fd93);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^= bits >> 31;
    #[allow(clippy::cast_precision_loss)]
    let fraction = (bits >> 11) as f64 / (1_u64 << 53) as f64;
    fraction * 2.0 - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_never_fall_and_every_series_is_valid() {
        let start = 1_797_000_000_000;
        let mut last = HashMap::new();
        for step in 0..3000 {
            let points: Vec<_> = at(start + step * time::MINUTE).collect();
            assert_eq!(points.len(), 11);
            for (series, point) in points {
                assert!(point.value.is_finite());
                if series.metric.to_string().ends_with("_total") {
                    let previous = last.insert(series.to_string(), point.value);
                    assert!(
                        previous.is_none_or(|previous| previous <= point.value),
                        "{series}"
                    );
                }
            }
        }
    }
}
