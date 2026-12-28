//! The chart on the first page: the brightness of a star that erupts, written to Nova and read from it.
//!
//! The numbers are made up, but the database, the points, and the times are real.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::Response,
};
use nova_client::{Operation, Point, SeriesKey};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    App,
    answers::Page,
    command::{self, Access, Question},
    error::{ApiError, ApiResult},
    instances::{Instance, SYSTEM},
    limits::RateLimit,
    sample::{self, noise},
    time::{self, DAY, MINUTE, SECOND},
};

const SERIES: &str = r#"star.brightness{star="nova"}"#;
/// How much is shown.
const WINDOW: i64 = 3 * MINUTE;
const STEP: i64 = 200;
/// From one eruption to the next.
const CYCLE: i64 = 75 * SECOND;
/// However many people look at the page, the database is asked this often.
const MAX_AGE: Duration = Duration::from_millis(400);

/// What visitors can ask about, with the label of each.
const METRICS: &[(&str, Option<&str>)] = &[
    ("temperature", Some("room")),
    ("power_watts", Some("device")),
    ("visitors", None),
    ("web.latency_ms", Some("page")),
];

pub struct Demo {
    star: Mutex<Cache>,
    /// The last minute that has points of the café.
    cafe: Mutex<i64>,
    questions: RateLimit,
}

impl Default for Demo {
    fn default() -> Self {
        Self {
            star: Mutex::default(),
            cafe: Mutex::default(),
            // For all visitors together.
            questions: RateLimit::new(40.0),
        }
    }
}

#[derive(Default)]
struct Cache {
    /// The last moment that has a point.
    written: i64,
    answer: Option<(Instant, Value)>,
}

pub async fn show(State(app): State<Arc<App>>) -> ApiResult<Json<Value>> {
    let mut cache = app.demo.star.lock().await;
    if let Some((at, answer)) = &cache.answer
        && at.elapsed() < MAX_AGE
    {
        return Ok(Json(answer.clone()));
    }
    let system = app
        .instances
        .get(SYSTEM)
        .ok_or_else(|| ApiError::unavailable("The demo isn't running."))?;
    let now = time::now();
    write(&system, &mut cache.written, now).await?;
    let (from, to) = (now - WINDOW, now);
    let selector = SERIES.parse().map_err(|error| anyhow::anyhow!("{error}"))?;
    let started = Instant::now();
    let mut results = system
        .client
        .query(&selector, from..=to, Operation::Points)
        .await?;
    let took = started.elapsed();
    let points = results
        .series
        .pop()
        .map(|series| series.points)
        .unwrap_or_default();
    let answer = json!({
        "command": format!("QUERY {SERIES} -3m now"),
        "took_us": u64::try_from(took.as_micros()).unwrap_or(u64::MAX),
        "now": now,
        "points": points.iter().map(|point| (point.timestamp, point.value)).collect::<Vec<_>>(),
    });
    cache.answer = Some((Instant::now(), answer.clone()));
    Ok(Json(answer))
}

#[derive(Deserialize)]
pub struct Asked {
    metric: String,
    show: String,
    by: Option<String>,
    range: String,
}

/// Answers questions about a made-up café. Only what is listed here can be asked, because the console's own
/// numbers are in the same database.
pub async fn ask(State(app): State<Arc<App>>, Query(asked): Query<Asked>) -> ApiResult<Response> {
    let label = METRICS
        .iter()
        .find(|(metric, _)| *metric == asked.metric)
        .map(|(_, label)| *label);
    let label = label.ok_or_else(|| ApiError::invalid("The demo doesn't have this metric."))?;
    let is_known = matches!(asked.show.as_str(), "avg" | "min" | "max")
        && asked.by.as_deref().is_none_or(|by| Some(by) == label);
    let every = match asked.range.as_str() {
        "1h" => "1m",
        "6h" => "5m",
        "24h" => "15m",
        _ => return Err(ApiError::invalid("The range is 1h, 6h, or 24h.")),
    };
    if !is_known {
        return Err(ApiError::invalid("The demo can't answer this."));
    }
    app.demo.questions.take().map_err(|_| {
        let message = "Many people are asking the demo. Please try again in a moment.";
        ApiError::new(StatusCode::TOO_MANY_REQUESTS, "TOO_MANY_REQUESTS", message)
    })?;
    let system = app
        .instances
        .get(SYSTEM)
        .ok_or_else(|| ApiError::unavailable("The demo isn't running."))?;
    {
        let mut written = app.demo.cafe.lock().await;
        let now = time::now();
        let minutes = (*written).max(now - DAY) / MINUTE + 1..=now / MINUTE;
        system
            .client
            .write_many(minutes.flat_map(|minute| sample::at(minute * MINUTE)))
            .await?;
        *written = now / MINUTE * MINUTE;
    }
    let question: Question = serde_json::from_value(json!({
        "metric": asked.metric,
        "from": format!("-{}", asked.range),
        "show": asked.show,
        "every": every,
        "by": asked.by.iter().collect::<Vec<_>>(),
    }))
    .map_err(anyhow::Error::from)?;
    let answer = command::run(&system, &question.to_command()?, Access::Read).await?;
    Page::Answer(answer).send().await
}

/// Writes what is missing since the last time, so that nothing is written while nobody looks.
async fn write(system: &Instance, written: &mut i64, now: i64) -> ApiResult<()> {
    let series: SeriesKey = SERIES.parse().map_err(|error| anyhow::anyhow!("{error}"))?;
    let first = (*written).max(now - WINDOW) / STEP + 1;
    let last = now / STEP;
    let points =
        (first..=last).map(|step| (&series, Point::new(step * STEP, brightness(step * STEP))));
    system.client.write_many(points).await?;
    *written = last * STEP;
    Ok(())
}

/// A star that is quiet, erupts within two seconds, and fades slowly. No two eruptions are the same.
fn brightness(time: i64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    let seconds = |milliseconds: i64| milliseconds as f64 / SECOND as f64;
    let cycle = time.div_euclid(CYCLE);
    let mut light = 9.0 + 1.6 * noise(time, 1);
    for (cycle, age) in [
        (cycle, time.rem_euclid(CYCLE)),
        (cycle - 1, time.rem_euclid(CYCLE) + CYCLE),
    ] {
        let height = 72.0 + 18.0 * noise(cycle, 2);
        let age = seconds(age) - 14.0 - 5.0 * noise(cycle, 3);
        light += if age < 0.0 {
            0.0
        } else if age < 2.0 {
            height * (age / 2.0).powi(2)
        } else {
            let fading = height * (-(age - 2.0) / (13.0 + 3.0 * noise(cycle, 4))).exp();
            fading * (1.0 + 0.05 * (age * 1.7).sin()) + fading * 0.06 * noise(time, 5)
        };
    }
    (light * 100.0).round() / 100.0
}
