//! How much each database is used, stored in a Nova database of the console's own.

use std::{
    collections::HashMap, ops::RangeInclusive, sync::Arc, sync::atomic::Ordering, time::Duration,
};

use nova_client::{Aggregation, Function, LabelSet, MetricName, Operation, Point, SeriesKey};
use uuid::Uuid;

use crate::{
    App, damage,
    error::ApiResult,
    instances::{Instance, Instances, SYSTEM},
    time,
    together::together,
};

pub const POINTS: &str = "console.points";
pub const QUERIES: &str = "console.queries";
/// How long all answers together took, and the slowest one.
pub const ANSWER_US: &str = "console.answer_us";
pub const SLOWEST_US: &str = "console.slowest_us";
pub const DISK_BYTES: &str = "console.disk_bytes";
pub const MEMORY_BYTES: &str = "console.memory_bytes";
const INTERVAL: Duration = Duration::from_secs(5);
/// How often the size of each database is stored, in intervals.
const SIZES_EVERY: u32 = 12;

fn series(metric: &str, database: Uuid) -> anyhow::Result<SeriesKey> {
    Ok(SeriesKey {
        metric: MetricName::new(metric)?,
        labels: LabelSet::new([("database", database.to_string())])?,
    })
}

/// Stores what was counted, again and again. Nothing is written for databases that nobody used.
pub async fn record(app: Arc<App>) {
    let mut interval = tokio::time::interval(INTERVAL);
    for round in (0..SIZES_EVERY).cycle() {
        interval.tick().await;
        let mut result = store(&app.instances).await;
        if round == 0 {
            result = result.and(store_sizes(&app).await);
        }
        if let Err(error) = result {
            tracing::warn!(error = format!("{error:#}"), "usage wasn't stored");
        }
    }
}

/// Also notes which databases are damaged, as their status says both.
async fn store_sizes(app: &App) -> anyhow::Result<()> {
    let Some(system) = app.instances.get(SYSTEM) else {
        return Ok(());
    };
    let running = app.instances.running().into_iter();
    let sizes = running
        .filter(|(id, _)| *id != SYSTEM)
        .map(|(id, instance)| async move {
            let (disk, status) = tokio::join!(instance.disk_bytes(), instance.client.info());
            (id, disk, status.ok())
        });
    let mut points = Vec::new();
    let (mut damaged, mut whole) = (Vec::new(), Vec::new());
    for (id, disk, status) in together(8, sizes.collect()).await {
        // Nothing is known about one that doesn't answer.
        if let Some(status) = &status {
            match damage::is_in(status) {
                Some(true) => damaged.push(id),
                Some(false) => whole.push(id),
                None => {}
            }
        }
        let memory = status.as_deref().and_then(memory_bytes).unwrap_or(0);
        for (metric, bytes) in [(DISK_BYTES, disk), (MEMORY_BYTES, memory)] {
            #[allow(clippy::cast_precision_loss)]
            let point = Point::new(time::now(), bytes as f64);
            if bytes > 0 {
                points.push((series(metric, id)?, point));
            }
        }
    }
    if !points.is_empty() {
        system.client.write_many(points).await?;
    }
    damage::note(app, &damaged, &whole).await
}

fn memory_bytes(status: &[(String, String)]) -> Option<u64> {
    let fact = status.iter().find(|(name, _)| name == "memory_bytes");
    fact?.1.parse().ok()
}

pub async fn store(instances: &Instances) -> anyhow::Result<()> {
    let Some(system) = instances.get(SYSTEM) else {
        return Ok(());
    };
    let now = time::now();
    let mut points = Vec::new();
    for (id, instance) in instances.running() {
        for (metric, counter) in [
            (POINTS, &instance.points_written),
            (QUERIES, &instance.queries),
            (ANSWER_US, &instance.answer_us),
            (SLOWEST_US, &instance.slowest_us),
        ] {
            #[allow(clippy::cast_precision_loss)]
            let count = counter.swap(0, Ordering::Relaxed) as f64;
            if count > 0.0 && id != SYSTEM {
                points.push((series(metric, id)?, Point::new(now, count)));
            }
        }
    }
    if !points.is_empty() {
        system.client.write_many(points).await?;
    }
    Ok(())
}

/// Returns one value of all databases together for each period of `width` milliseconds.
pub async fn read_all(
    system: &Instance,
    metric: &str,
    function: Function,
    range: RangeInclusive<i64>,
    width: i64,
) -> ApiResult<Vec<(i64, f64)>> {
    let selector = metric.parse();
    let selector = selector.map_err(|error| anyhow::anyhow!("{error}"))?;
    let operation = Operation::Aggregate(Aggregation {
        function,
        bucket_width: Some(width),
        group_by: Some(Vec::new()),
    });
    let results = system.client.query(&selector, range, operation).await?;
    let points = results.into_iter().flat_map(|series| series.points);
    Ok(points.map(|point| (point.timestamp, point.value)).collect())
}

/// Returns one value of the whole range for each database. Those that nobody used are left out.
pub async fn read_each(
    system: &Instance,
    metric: &str,
    function: Function,
    range: RangeInclusive<i64>,
) -> ApiResult<HashMap<Uuid, f64>> {
    let selector = metric.parse();
    let selector = selector.map_err(|error| anyhow::anyhow!("{error}"))?;
    let operation = Operation::Aggregate(Aggregation {
        function,
        bucket_width: None,
        group_by: None,
    });
    let results = system.client.query(&selector, range, operation).await?;
    let each = results.into_iter().filter_map(|series| {
        let mut labels = series.key.labels.iter();
        let (_, id) = labels.find(|(name, _)| *name == "database")?;
        Some((id.parse().ok()?, series.points.first()?.value))
    });
    Ok(each.collect())
}

/// Returns one value for each period of `width` milliseconds. Periods without any use are left out.
pub async fn read(
    system: &Instance,
    metric: &str,
    function: Function,
    database: Uuid,
    range: RangeInclusive<i64>,
    width: i64,
) -> ApiResult<Vec<(i64, f64)>> {
    let selector = format!("{metric}{{database=\"{database}\"}}").parse();
    let selector = selector.map_err(|error| anyhow::anyhow!("{error}"))?;
    let operation = Operation::Aggregate(Aggregation {
        function,
        bucket_width: Some(width),
        group_by: None,
    });
    let results = system.client.query(&selector, range, operation).await?;
    let points = results.into_iter().flat_map(|series| series.points);
    Ok(points.map(|point| (point.timestamp, point.value)).collect())
}
