//! Everything that the first page of a database shows, in one answer.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
};
use nova_client::{Aggregation, Function, Operation, Point, Selector, SeriesResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    databases::find_running,
    error::{ApiError, ApiResult},
    instances::{Instance, QUERIES_AT_ONCE, SYSTEM},
    time,
    together::together,
    usage,
};

/// More would take long, and nobody looks at that many charts at once.
const METRICS: usize = 12;
/// A metric with more series than this shows its lowest, average, and highest value instead.
const LINES: usize = 6;

/// Judging each series of a metric with more than this would take too long for a page that is open all day.
const JUDGED: usize = 1000;
/// How many of the series that stopped are named. The others are counted.
const NAMED: usize = 5;

#[derive(Deserialize)]
pub struct Period {
    range: String,
}

type Points = Vec<(i64, f64)>;

#[derive(Serialize)]
struct Line {
    labels: Vec<(String, String)>,
    points: Points,
    /// The newest point itself. All others are averages.
    latest: Option<(i64, f64)>,
}

/// Which series still report. Each is measured by its own usual distance between points.
#[derive(Serialize)]
struct Health {
    reporting: usize,
    /// Those that stopped within the last day. If it is longer ago, somebody has probably taken them away.
    stopped: usize,
    named: Vec<(Vec<(String, String)>, i64)>,
    newest: Option<i64>,
}

#[derive(Serialize)]
struct Metric {
    name: String,
    series: usize,
    /// Whether the values say how fast a total grows, per second.
    is_rate: bool,
    /// One for each series, or a single one for all together if there are too many.
    lines: Vec<Line>,
    /// The lowest and the highest value of all series, if `lines` is their average.
    low: Option<Points>,
    high: Option<Points>,
    /// How many points arrived for each period. Where there are none, something didn't report.
    counts: Points,
    health: Option<Health>,
}

pub async fn show(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Query(period): Query<Period>,
) -> ApiResult<Json<Value>> {
    let instance = find_running(&app, &user, id).await?;
    let (length, width) = match period.range.as_str() {
        "1h" => (time::HOUR, time::MINUTE),
        "24h" => (time::DAY, 15 * time::MINUTE),
        "7d" => (7 * time::DAY, 2 * time::HOUR),
        _ => return Err(ApiError::invalid("The range is 1h, 24h, or 7d.")),
    };
    let to = time::now();
    // Whole periods, because an average of a part of one would be a false first value.
    let from = (to - length).div_euclid(width) * width + width;
    let range = Range { from, to, width };
    let system = app
        .instances
        .get(SYSTEM)
        .ok_or_else(|| ApiError::unavailable("Usage isn't available at the moment."))?;
    let read =
        async |metric, function| usage::read(&system, metric, function, id, from..=to, width).await;
    // What arrives at the moment doesn't depend on the range. The minute that isn't over would look like a fall.
    let minute = to.div_euclid(time::MINUTE) * time::MINUTE;
    let recent = minute - 5 * time::MINUTE..=minute - 1;
    let recent = usage::read(
        &system,
        usage::POINTS,
        Function::Sum,
        id,
        recent,
        time::MINUTE,
    );
    let (
        (metrics, has_more),
        recent,
        written,
        asked,
        answer_us,
        slowest_us,
        disk_bytes,
        memory_bytes,
    ) = tokio::try_join!(
        metrics(&instance, &range),
        recent,
        read(usage::POINTS, Function::Sum),
        read(usage::QUERIES, Function::Sum),
        read(usage::ANSWER_US, Function::Sum),
        read(usage::SLOWEST_US, Function::Max),
        read(usage::DISK_BYTES, Function::Max),
        read(usage::MEMORY_BYTES, Function::Max),
    )?;
    Ok(Json(json!({
        "from": from,
        "to": to,
        "width": width,
        "recent": recent,
        "metrics": metrics,
        "has_more": has_more,
        "written": written,
        "asked": asked,
        "answer_us": answer_us,
        "slowest_us": slowest_us,
        "disk_bytes": disk_bytes,
        "memory_bytes": memory_bytes,
    })))
}

struct Range {
    from: i64,
    to: i64,
    width: i64,
}

/// The last hour of each database at a glance, for the list of databases: what arrived, what was asked, and the
/// course of the largest metric. Databases that are stopped stay stopped, and show what usage remembers.
pub async fn glance(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Vec<Value>>> {
    let system = app
        .instances
        .get(SYSTEM)
        .ok_or_else(|| ApiError::unavailable("Usage isn't available at the moment."))?;
    let width = GLANCE_WIDTH;
    let to = time::now();
    let from = (to - time::HOUR).div_euclid(width) * width + width;
    let range = Range { from, to, width };
    let databases = app.cache.databases_of(user.id).into_iter().map(|id| {
        let (system, range) = (&system, &range);
        let app = &app;
        async move {
            let read = async |metric, function| {
                usage::read(system, metric, function, id, range.from..=range.to, width)
                    .await
                    .unwrap_or_default()
            };
            let top = async {
                match app.instances.get(id) {
                    Some(instance) => largest(&instance, range).await,
                    None => None,
                }
            };
            let (written, asked, top) = tokio::join!(
                read(usage::POINTS, Function::Sum),
                read(usage::QUERIES, Function::Sum),
                top
            );
            json!({ "id": id, "written": written, "asked": asked, "top": top })
        }
    });
    Ok(Json(together(QUERIES_AT_ONCE, databases.collect()).await))
}

/// Columns of two minutes: thirty for the hour, enough to see a shape without noise.
const GLANCE_WIDTH: i64 = 2 * time::MINUTE;

/// The metrics with the most series, and the course of the first of them, all series together.
async fn largest(instance: &Instance, range: &Range) -> Option<Value> {
    let answer = instance.ask("TOP METRICS LIMIT 3").await.ok()?;
    let found = nova_protocol::parse_top_answer(&answer).ok()?;
    let (name, numbers) = found.first()?;
    let is_rate = name.ends_with("_total");
    let function = if is_rate {
        Function::Rate
    } else {
        Function::Avg
    };
    let selector = name.parse::<Selector>().ok()?;
    let operation = range.by_period(function, Some(Vec::new()));
    let course = instance
        .client
        .query(&selector, range.from..=range.to, operation)
        .await
        .ok()
        .and_then(|mut results| results.series.pop())
        .map(|result| points_of(&result))
        .unwrap_or_default();
    let metrics: Vec<Value> = found
        .iter()
        .map(|(name, numbers)| json!([name, numbers.first().copied().unwrap_or(0)]))
        .collect();
    Some(json!({
        "name": name,
        "series": numbers.first().copied().unwrap_or(0),
        "is_rate": is_rate,
        "course": course,
        "metrics": metrics,
    }))
}

async fn metrics(instance: &Instance, range: &Range) -> ApiResult<(Vec<Metric>, bool)> {
    let command = format!("TOP METRICS LIMIT {}", METRICS + 1);
    let answer = instance.ask(&command).await?;
    let mut found = nova_protocol::parse_top_answer(&answer)
        .map_err(|_| anyhow::anyhow!("Nova answered TOP in an unknown form"))?;
    let has_more = found.len() > METRICS;
    found.truncate(METRICS);
    found.sort_unstable();
    let metrics = found.into_iter().map(|(name, numbers)| {
        let series = numbers.first().copied().unwrap_or(0);
        metric(instance, range, name, series)
    });
    Ok((together(QUERIES_AT_ONCE, metrics.collect()).await, has_more))
}

/// A question can fail because there is too much to read. The others are still worth showing.
async fn metric(instance: &Instance, range: &Range, name: String, series: usize) -> Metric {
    let is_rate = name.ends_with("_total");
    let selector = name.parse::<Selector>().ok();
    let ask_since = async |from, operation| -> Option<Vec<SeriesResult>> {
        let Some(selector) = &selector else {
            return None;
        };
        let answer = instance.client.query(selector, from..=range.to, operation);
        answer.await.ok().map(|answer| answer.series)
    };
    let ask = async |operation| ask_since(range.from, operation).await.unwrap_or_default();
    let combined = async |function| -> Option<Points> {
        let mut results = ask(range.by_period(function, Some(Vec::new()))).await;
        Some(points_of(&results.pop()?))
    };
    let course = if is_rate {
        Function::Rate
    } else {
        Function::Avg
    };
    let (has_lines, has_limits) = (series <= LINES, series > LINES && !is_rate);
    let combined_if = async |is_wanted: bool, function| {
        if is_wanted {
            combined(function).await
        } else {
            None
        }
    };
    let newest = async {
        if series <= JUDGED {
            ask_since(range.to - 7 * time::DAY, Operation::Last(10)).await
        } else {
            None
        }
    };
    let each = async {
        if has_lines {
            ask(range.by_period(course, None)).await
        } else {
            Vec::new()
        }
    };
    let (counts, newest, each, average, low, high) = tokio::join!(
        combined(Function::Count),
        newest,
        each,
        combined_if(!has_lines, course),
        combined_if(has_limits, Function::Min),
        combined_if(has_limits, Function::Max),
    );
    let health = newest.as_deref().map(|newest| health_of(newest, range.to));
    let mut lines = Vec::new();
    if has_lines {
        let newest = newest.unwrap_or_default();
        for result in each {
            let last = newest.iter().find(|newest| newest.key == result.key);
            lines.push(Line {
                points: points_of(&result),
                latest: last.and_then(|last| points_of(last).pop()),
                labels: labels_of(&result),
            });
        }
    } else if let Some(points) = average {
        lines.push(Line {
            labels: Vec::new(),
            points,
            latest: None,
        });
    }
    Metric {
        name,
        series,
        is_rate,
        lines,
        low,
        high,
        counts: counts.unwrap_or_default(),
        health,
    }
}

fn health_of(newest: &[SeriesResult], now: i64) -> Health {
    let mut health = Health {
        reporting: 0,
        stopped: 0,
        named: Vec::new(),
        newest: None,
    };
    for series in newest {
        let Some(last) = series.points.iter().map(|point| point.timestamp).max() else {
            continue;
        };
        health.newest = health.newest.max(Some(last));
        let silence = now - last;
        if silence <= patience(&series.points) {
            health.reporting += 1;
        } else if silence <= time::DAY {
            health.stopped += 1;
            health.named.push((labels_of(series), last));
        }
    }
    health
        .named
        .sort_by_key(|(_, last)| std::cmp::Reverse(*last));
    health.named.truncate(NAMED);
    health
}

/// How long a series can be silent before something is probably wrong. A single point says nothing about the next.
fn patience(points: &[Point]) -> i64 {
    let mut times: Vec<i64> = points.iter().map(|point| point.timestamp).collect();
    times.sort_unstable();
    let mut distances: Vec<i64> = times.windows(2).map(|pair| pair[1] - pair[0]).collect();
    distances.sort_unstable();
    match distances.get(distances.len() / 2) {
        Some(usual) => (5 * usual).max(3 * time::MINUTE),
        None => i64::MAX,
    }
}

fn labels_of(result: &SeriesResult) -> Vec<(String, String)> {
    let labels = result.key.labels.iter();
    labels
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

impl Range {
    fn by_period(&self, function: Function, group_by: Option<Vec<String>>) -> Operation {
        Operation::Aggregate(Aggregation {
            function,
            // A rate needs several points, and many programs report a total once a minute.
            bucket_width: Some(match function {
                Function::Rate => self.width.max(2 * time::MINUTE),
                _ => self.width,
            }),
            group_by,
        })
    }
}

fn points_of(result: &SeriesResult) -> Points {
    let points = result.points.iter();
    points.map(|point| (point.timestamp, point.value)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every(distance: i64, until: i64) -> Vec<Point> {
        (0..10)
            .map(|back| Point::new(until - back * distance, 1.0))
            .collect()
    }

    #[test]
    fn a_series_is_measured_by_its_own_rhythm() {
        // Nobody should be warned because one reading came late.
        assert_eq!(patience(&every(time::SECOND, 0)), 3 * time::MINUTE);
        assert_eq!(patience(&every(7 * time::MINUTE, 0)), 35 * time::MINUTE);
        assert_eq!(patience(&every(time::HOUR, 0)[..1]), i64::MAX);
        assert_eq!(patience(&[]), i64::MAX);
    }
}
