//! Points on their way to whoever is looking, at the moment they are stored.
//!
//! Every write goes through the console, so nothing has to be asked again and again to see what is new.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode},
    response::Response,
};
use nova_types::{Point, SeriesKey};
use serde::Deserialize;
use serde_json::json;
use tokio::{
    sync::broadcast::{self, error::RecvError},
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};
use uuid::Uuid;

use crate::{
    App,
    answers::name_bytes,
    auth::{self, User},
    databases,
    error::{ApiError, ApiResult},
};

type Points = Vec<(SeriesKey, Point)>;

/// Writes that can wait for somebody whose connection is slow.
const WAITING_WRITES: usize = 16;
const MAX_WATCHERS: usize = 10;
/// Nobody can read faster than this, and it keeps the number of messages low.
const STEP: Duration = Duration::from_millis(250);
/// What fits into one message. Of more, the newest are shown and the others counted.
const MAX_POINTS: usize = 1000;
/// The names of the series in one message, which has them for each point.
const MAX_NAME_BYTES: usize = 512 * 1024;
/// The website only listens.
const MAX_RECEIVED_BYTES: usize = 1024;
/// Companies between here and the browser end connections that are quiet for longer.
const QUIET: Duration = Duration::from_secs(20);
/// Then the website connects again, which checks again whether somebody is signed in.
const LONGEST: Duration = Duration::from_secs(30 * 60);

pub struct Live(broadcast::Sender<Arc<Points>>);

impl Default for Live {
    fn default() -> Self {
        Self(broadcast::Sender::new(WAITING_WRITES))
    }
}

impl Live {
    /// A copy to send later, or nothing while nobody looks.
    pub fn copy(&self, points: &Points) -> Option<Arc<Points>> {
        (self.0.receiver_count() > 0).then(|| Arc::new(points.clone()))
    }

    pub fn send(&self, points: Option<Arc<Points>>) {
        if let Some(points) = points {
            // It only fails if everybody has left in the meantime.
            let _ = self.0.send(points);
        }
    }
}

#[derive(Deserialize)]
pub struct Wanted {
    metric: Option<String>,
}

/// Opens a WebSocket that gets all new points of a database, or those of one metric.
pub async fn watch(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Query(wanted): Query<Wanted>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> ApiResult<Response> {
    // Browsers let every website open a WebSocket with somebody's cookie, so this is checked here.
    app.config.check_origin(&headers)?;
    let instance = databases::find_running(&app, &user, id).await?;
    if instance.live.0.receiver_count() >= MAX_WATCHERS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "TOO_MANY_WATCHERS",
            format!("{MAX_WATCHERS} pages are watching this database already. Close one of them."),
        ));
    }
    let session = auth::session_hash(&headers).unwrap_or_default();
    // Without the instance itself, so that this ends by itself when the database stops.
    let arrivals = instance.live.0.subscribe();
    Ok(upgrade
        .max_message_size(MAX_RECEIVED_BYTES)
        .max_frame_size(MAX_RECEIVED_BYTES)
        .on_upgrade(move |socket| async move {
            let is_signed_in = || app.cache.has_session(&session);
            pass_on(socket, arrivals, wanted.metric, is_signed_in).await;
        }))
}

async fn pass_on(
    mut socket: WebSocket,
    mut arrivals: broadcast::Receiver<Arc<Points>>,
    metric: Option<String>,
    is_signed_in: impl Fn() -> bool,
) {
    let (mut waiting, mut left_out, mut is_behind) = (Points::new(), 0, false);
    let mut steps = interval(STEP);
    steps.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_sent = Instant::now();
    let end = sleep(LONGEST);
    tokio::pin!(end);
    loop {
        tokio::select! {
            arrived = arrivals.recv() => match arrived {
                Ok(points) => {
                    let wanted = points.iter().filter(|(series, _)| {
                        metric.as_deref().is_none_or(|metric| series.metric.as_str() == metric)
                    });
                    waiting.extend(wanted.cloned());
                    left_out += drop_oldest(&mut waiting);
                }
                Err(RecvError::Lagged(_)) => is_behind = true,
                Err(RecvError::Closed) => break,
            },
            message = socket.recv() => {
                if !matches!(message, Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_)))) {
                    return;
                }
            }
            _ = steps.tick() => {
                // Somebody can sign out in another window, or delete the account.
                if !is_signed_in() {
                    break;
                }
                if waiting.is_empty() && !is_behind && last_sent.elapsed() < QUIET {
                    continue;
                }
                left_out += drop_too_long(&mut waiting);
                let points: Vec<_> = waiting.drain(..).map(|(series, point)| {
                    let labels: Vec<_> = series.labels.iter().collect();
                    json!({
                        "key": series.to_string(),
                        "metric": series.metric.as_str(),
                        "labels": labels,
                        "time": point.timestamp,
                        "value": point.value,
                    })
                }).collect();
                let news = json!({ "points": points, "left_out": left_out, "is_behind": is_behind });
                (left_out, is_behind, last_sent) = (0, false, Instant::now());
                let sent = socket.send(Message::Text(news.to_string().into()));
                if !matches!(timeout(Duration::from_secs(10), sent).await, Ok(Ok(()))) {
                    return;
                }
            }
            () = &mut end => break,
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

/// Keeps as many points as a message can have, and returns how many are gone.
fn drop_oldest(points: &mut Points) -> usize {
    let too_many = points.len().saturating_sub(MAX_POINTS);
    points.drain(..too_many);
    too_many
}

/// Keeps the newest points whose names fit into a message, and returns how many are gone.
fn drop_too_long(points: &mut Points) -> usize {
    let mut bytes = 0;
    let fitting = points.iter().rev().take_while(|(series, _)| {
        bytes += name_bytes(series);
        bytes <= MAX_NAME_BYTES
    });
    let too_many = points.len() - fitting.count();
    points.drain(..too_many);
    too_many
}

#[cfg(test)]
mod tests {
    use super::*;

    fn points(count: usize) -> Points {
        let series: SeriesKey = r#"cpu{host="a"}"#.parse().unwrap();
        (0..count)
            .map(|time| {
                (
                    series.clone(),
                    Point::new(i64::try_from(time).unwrap(), 1.0),
                )
            })
            .collect()
    }

    #[test]
    fn nothing_is_copied_while_nobody_looks() {
        let live = Live::default();
        assert!(live.copy(&points(3)).is_none());
        let mut arrivals = live.0.subscribe();
        live.send(live.copy(&points(3)));
        assert_eq!(arrivals.try_recv().unwrap().len(), 3);
    }

    #[test]
    fn the_newest_points_stay() {
        let mut waiting = points(MAX_POINTS + 5);
        assert_eq!(drop_oldest(&mut waiting), 5);
        assert_eq!(waiting.len(), MAX_POINTS);
        assert_eq!(waiting[0].1.timestamp, 5);
        assert_eq!(drop_oldest(&mut waiting), 0);
        assert_eq!(drop_too_long(&mut waiting), 0);

        // Long names, of which only some fit.
        let long = format!("cpu{{host=\"{}\"}}", "h".repeat(12_000));
        let long: SeriesKey = long.parse().unwrap();
        for (series, _) in &mut waiting {
            *series = long.clone();
        }
        assert_eq!(drop_too_long(&mut waiting), MAX_POINTS - 43);
        assert_eq!(waiting[0].1.timestamp, 5 + 1000 - 43);
    }
}
