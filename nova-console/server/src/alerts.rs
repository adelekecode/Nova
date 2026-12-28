//! Alerts: conditions on the values of a metric, checked every minute for each of its series.
//!
//! A rule says, for example, "the average of `temperature{room="kitchen"}` over 5 minutes is above 30, for 10
//! minutes", or "a series of `heartbeat` stops reporting for 15 minutes". Each series is judged on its own, so one
//! rule can fire for the kitchen and not for the cellar. A series whose condition holds is pending at first, and
//! fires once it has held for the rule's time. People are told when it fires and when it resolves, never in between.
//!
//! Rules of databases that are stopped wait. Nothing is started to check them.

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use deadpool_postgres::Transaction;
use nova_client::{Aggregation, Function, Operation, Selector, SeriesResult};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    App,
    activity::Event,
    auth::User,
    channels::{self, Change, Notice},
    databases::{check_name, check_owner, find_running},
    error::{ApiError, ApiResult, Body},
    instances::Instance,
    time::{self, DAY, MINUTE},
    together::together,
};

/// How often every rule is checked.
const EVERY: Duration = Duration::from_secs(60);
/// Rules checked at the same time. Each asks one database one question.
const AT_ONCE: usize = 8;
/// Series of one rule that are judged. More would be a mistake in the rule, such as no filter on a large metric.
const MOST_SERIES: usize = 1000;
/// What a rule tells about at most in one message. The rest are counted.
const NAMED: usize = 10;
const HISTORY_DAYS: i32 = 30;
/// Of each rule, however often its series change. The page shows the newest 100 of all rules.
const HISTORY_ENTRIES: i64 = 1000;
/// Channels that one rule notifies.
const MOST_CHANNELS: usize = 5;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum How {
    Avg,
    Min,
    Max,
    Sum,
    Count,
    Rate,
    /// The newest point.
    Last,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Condition {
    Above,
    Below,
    /// The series has sent nothing for the window.
    Missing,
}

/// A rule as people write it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rule {
    pub name: String,
    pub selector: String,
    pub function: How,
    pub window_ms: i64,
    pub condition: Condition,
    #[serde(default)]
    pub threshold: f64,
    #[serde(default)]
    pub for_ms: i64,
    #[serde(default)]
    pub channel_ids: Vec<Uuid>,
    #[serde(default = "yes")]
    pub is_enabled: bool,
}

const fn yes() -> bool {
    true
}

impl Rule {
    fn check(&self) -> ApiResult<Selector> {
        check_name(&self.name)?;
        if self.selector.chars().any(char::is_control) {
            return Err(ApiError::invalid("A metric and its labels are one line."));
        }
        let selector = self.selector.trim().parse::<Selector>().map_err(|_| {
            ApiError::invalid(
                "Choose a metric, such as temperature or temperature{room=\"kitchen\"}.",
            )
        })?;
        if !(MINUTE..=DAY).contains(&self.window_ms) {
            return Err(ApiError::invalid(
                "The time to look back is 1 minute to 1 day.",
            ));
        }
        if !(0..=DAY).contains(&self.for_ms) {
            return Err(ApiError::invalid(
                "The time a condition has to hold is at most 1 day.",
            ));
        }
        if !self.threshold.is_finite() {
            return Err(ApiError::invalid("The threshold has to be a number."));
        }
        if self.channel_ids.len() > MOST_CHANNELS {
            return Err(ApiError::invalid(format!(
                "A rule can notify {MOST_CHANNELS} channels at most."
            )));
        }
        Ok(selector)
    }

    /// The condition in words, as messages and the page say it.
    pub fn sentence(&self) -> String {
        let window = minutes(self.window_ms);
        match self.condition {
            Condition::Missing => format!("{} sends nothing for {window}", self.selector),
            Condition::Above | Condition::Below => {
                let how = match self.function {
                    How::Avg => "average",
                    How::Min => "lowest",
                    How::Max => "highest",
                    How::Sum => "sum",
                    How::Count => "number of points",
                    How::Rate => "rate per second",
                    How::Last => "newest value",
                };
                let side = if self.condition == Condition::Above {
                    "above"
                } else {
                    "below"
                };
                format!(
                    "the {how} of {} over {window} is {side} {}",
                    self.selector,
                    number(self.threshold)
                )
            }
        }
    }
}

/// What one series is right now.
#[derive(Debug, Serialize)]
pub struct Reading {
    pub series: String,
    /// The value, or for a missing series the milliseconds since it last sent a point.
    pub value: f64,
    pub is_breached: bool,
}

/// Asks the database what each series is now.
async fn read(
    instance: &Instance,
    rule: &Rule,
    selector: &Selector,
    now: i64,
) -> anyhow::Result<Vec<Reading>> {
    let (from, operation) = match (rule.condition, rule.function) {
        // A day back, so that a series that stopped is still known.
        (Condition::Missing, _) => (now - DAY, Operation::Last(1)),
        (_, How::Last) => (now - rule.window_ms, Operation::Last(1)),
        (_, how) => {
            let function = match how {
                How::Avg => Function::Avg,
                How::Min => Function::Min,
                How::Max => Function::Max,
                How::Sum => Function::Sum,
                How::Count => Function::Count,
                How::Rate | How::Last => Function::Rate,
            };
            let operation = Operation::Aggregate(Aggregation {
                function,
                bucket_width: None,
                group_by: None,
            });
            (now - rule.window_ms, operation)
        }
    };
    let mut results = instance
        .client
        .query(selector, from..=now, operation)
        .await?
        .series;
    results.truncate(MOST_SERIES);
    Ok(results
        .iter()
        .filter_map(|result| reading(rule, result, now))
        .collect())
}

fn reading(rule: &Rule, result: &SeriesResult, now: i64) -> Option<Reading> {
    let point = result.points.last()?;
    let series = result.key.to_string();
    if rule.condition == Condition::Missing {
        let silent = (now - point.timestamp) as f64;
        return Some(Reading {
            series,
            value: silent,
            is_breached: silent >= rule.window_ms as f64,
        });
    }
    let value = point.value;
    if value.is_nan() {
        return None;
    }
    let is_breached = match rule.condition {
        Condition::Above => value > rule.threshold,
        Condition::Below => value < rule.threshold,
        Condition::Missing => false,
    };
    Some(Reading {
        series,
        value,
        is_breached,
    })
}

/// A rule as it is stored, with what is needed to check it.
struct Stored {
    id: Uuid,
    database: Uuid,
    database_name: String,
    owner: Uuid,
    rule: Rule,
}

const COLUMNS: &str = "alerts.id, alerts.database_id, databases.name, databases.user_id, alerts.name, alerts.selector,
    alerts.function, alerts.window_ms, alerts.condition, alerts.threshold, alerts.for_ms, alerts.channel_ids,
    alerts.is_enabled";

fn stored(row: &tokio_postgres::Row) -> Option<Stored> {
    let word = |index: usize| Value::String(row.get::<_, String>(index));
    Some(Stored {
        id: row.get(0),
        database: row.get(1),
        database_name: row.get(2),
        owner: row.get(3),
        rule: Rule {
            name: row.get(4),
            selector: row.get(5),
            function: serde_json::from_value(word(6)).ok()?,
            window_ms: row.get(7),
            condition: serde_json::from_value(word(8)).ok()?,
            threshold: row.get(9),
            for_ms: row.get(10),
            channel_ids: row.get(11),
            is_enabled: row.get(12),
        },
    })
}

/// Checks every rule each minute, for as long as the server runs.
pub async fn keep(app: Arc<App>) {
    let mut ticks = tokio::time::interval(EVERY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rounds = 0_u64;
    loop {
        ticks.tick().await;
        if let Err(error) = check_all(&app).await {
            warn!(error = format!("{error:#}"), "alerts weren't checked");
        }
        rounds += 1;
        if rounds.is_multiple_of(60) {
            let forget = async {
                let client = app.postgres.get().await?;
                let query = "DELETE FROM alert_events WHERE at < now() - make_interval(days => $1)";
                client.execute(query, &[&HISTORY_DAYS]).await?;
                anyhow::Ok(())
            };
            if let Err(error) = forget.await {
                warn!(error = format!("{error:#}"), "old alert history stayed");
            }
        }
    }
}

async fn check_all(app: &Arc<App>) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = format!(
        "SELECT {COLUMNS} FROM alerts JOIN databases ON databases.id = alerts.database_id WHERE alerts.is_enabled"
    );
    let rows = client.query(&query, &[]).await?;
    drop(client);
    let now = time::now();
    let checks = rows
        .iter()
        .filter_map(stored)
        .map(|stored| check(app, stored, now));
    together(AT_ONCE, checks.collect()).await;
    Ok(())
}

async fn check(app: &Arc<App>, stored: Stored, now: i64) {
    // A stopped database isn't woken. Its alerts keep their state until it runs again.
    let Some(instance) = app.instances.get(stored.database) else {
        return;
    };
    let Ok(selector) = stored.rule.selector.parse::<Selector>() else {
        return;
    };
    let readings = match read(&instance, &stored.rule, &selector, now).await {
        Ok(readings) => readings,
        Err(error) => {
            warn!(alert = %stored.id, %error, "an alert couldn't be checked");
            return;
        }
    };
    let changes = match judge(app, &stored, &readings, now).await {
        Ok(changes) => changes,
        Err(error) => {
            warn!(alert = %stored.id, error = format!("{error:#}"), "an alert's state wasn't stored");
            return;
        }
    };
    if changes.is_empty() || stored.rule.channel_ids.is_empty() {
        return;
    }
    let notice = Notice {
        alert: stored.id,
        name: stored.rule.name.clone(),
        sentence: stored.rule.sentence(),
        condition: stored.rule.condition,
        database: stored.database,
        database_name: stored.database_name.clone(),
        changes,
        named: NAMED,
    };
    // Slow receivers don't hold up the next round.
    let app = Arc::clone(app);
    tokio::spawn(async move {
        channels::notify(&app, stored.owner, &stored.rule.channel_ids, &notice).await;
    });
}

const EVENT: &str =
    "INSERT INTO alert_events (alert_id, series, is_firing, value) VALUES ($1, $2, $3, $4)";

const FORGET_EVENTS: &str = "DELETE FROM alert_events WHERE id IN (
         SELECT id FROM alert_events WHERE alert_id = $1 ORDER BY at DESC, id DESC OFFSET $2
     )";

/// A series whose condition holds.
struct Judged<'a> {
    alert: Uuid,
    reading: &'a Reading,
    is_firing: bool,
    was_firing: bool,
    since: i64,
}

impl Judged<'_> {
    async fn store(&self, transaction: &Transaction<'_>) -> Result<(), tokio_postgres::Error> {
        let Reading { series, value, .. } = self.reading;
        transaction
            .execute(
                "INSERT INTO alert_states (alert_id, series, is_firing, since, value)
                 VALUES ($1, $2, $3, to_timestamp($4::bigint / 1000.0), $5)
                 ON CONFLICT (alert_id, md5(series)) DO UPDATE SET is_firing = excluded.is_firing, value = excluded.value",
                &[&self.alert, series, &self.is_firing, &self.since, value],
            )
            .await?;
        if self.is_firing && !self.was_firing {
            transaction
                .execute(EVENT, &[&self.alert, series, &true, value])
                .await?;
        }
        Ok(())
    }
}

/// Moves each series between nothing, pending, and firing, and returns what fired or resolved.
async fn judge(
    app: &App,
    stored: &Stored,
    readings: &[Reading],
    now: i64,
) -> anyhow::Result<Vec<Change>> {
    let mut client = app.postgres.get().await?;
    let mut transaction = client.transaction().await?;
    let rows = transaction
        .query(
            "SELECT series, is_firing, (extract(epoch FROM since) * 1000)::bigint FROM alert_states
             WHERE alert_id = $1",
            &[&stored.id],
        )
        .await?;
    let mut before: HashMap<String, (bool, i64)> = rows
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect();
    let mut changes = Vec::new();
    for reading in readings {
        let known = before.remove(&reading.series);
        if !reading.is_breached {
            if let Some((was_firing, _)) = known {
                transaction
                    .execute(
                        "DELETE FROM alert_states WHERE alert_id = $1 AND series = $2",
                        &[&stored.id, &reading.series],
                    )
                    .await?;
                if was_firing {
                    transaction
                        .execute(
                            EVENT,
                            &[&stored.id, &reading.series, &false, &reading.value],
                        )
                        .await?;
                    changes.push(Change::new(reading, false));
                }
            }
            continue;
        }
        let since = known.map_or(now, |(_, since)| since);
        let was_firing = known.is_some_and(|(firing, _)| firing);
        let is_firing = was_firing || now - since >= stored.rule.for_ms;
        let state = Judged {
            alert: stored.id,
            reading,
            is_firing,
            was_firing,
            since,
        };
        if known.is_some() {
            state.store(&transaction).await?;
        } else {
            // Programs choose the names of series. If one can't be stored, the others are stored and told all the same,
            // and the next round tries it again.
            let part = transaction.transaction().await?;
            if let Err(error) = state.store(&part).await {
                part.rollback().await?;
                warn!(alert = %stored.id, %error, "the state of a series wasn't stored");
                continue;
            }
            part.commit().await?;
        }
        if is_firing && !was_firing {
            changes.push(Change::new(reading, true));
        }
    }
    // Series that no longer answer: their condition can't hold any more. A series that stopped reporting
    // is the exception: it drops out of the day that is looked at, and is still silent.
    if stored.rule.condition == Condition::Missing {
        before.clear();
    }
    for (series, (was_firing, _)) in before {
        transaction
            .execute(
                "DELETE FROM alert_states WHERE alert_id = $1 AND series = $2",
                &[&stored.id, &series],
            )
            .await?;
        if was_firing {
            let value: Option<f64> = None;
            transaction
                .execute(EVENT, &[&stored.id, &series, &false, &value])
                .await?;
            changes.push(Change {
                series,
                value: None,
                is_firing: false,
            });
        }
    }
    if !changes.is_empty() {
        transaction
            .execute(FORGET_EVENTS, &[&stored.id, &HISTORY_ENTRIES])
            .await?;
    }
    transaction.commit().await?;
    if !changes.is_empty() {
        info!(alert = %stored.id, changes = changes.len(), "an alert changed");
    }
    Ok(changes)
}

/// The rules of a database with their state, and what happened lately.
pub async fn list(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let query = format!(
        "SELECT {COLUMNS} FROM alerts JOIN databases ON databases.id = alerts.database_id
         WHERE alerts.database_id = $1 ORDER BY lower(alerts.name), alerts.name"
    );
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 1] = [&id];
    let (rows, states, events) = tokio::try_join!(
        client.query(&query, &params),
        client.query(
            "SELECT alert_id, series, is_firing, (extract(epoch FROM since) * 1000)::bigint, value
             FROM alert_states JOIN alerts ON alerts.id = alert_states.alert_id
             WHERE alerts.database_id = $1 ORDER BY since",
            &params,
        ),
        client.query(
            "SELECT alert_events.alert_id, alerts.name, series, alert_events.is_firing, value,
                 (extract(epoch FROM at) * 1000)::bigint
             FROM alert_events JOIN alerts ON alerts.id = alert_events.alert_id
             WHERE alerts.database_id = $1 ORDER BY at DESC, alert_events.id DESC LIMIT 100",
            &params,
        ),
    )?;
    let mut by_alert: HashMap<Uuid, Vec<Value>> = HashMap::new();
    for row in &states {
        by_alert.entry(row.get(0)).or_default().push(json!({
            "series": row.get::<_, String>(1),
            "is_firing": row.get::<_, bool>(2),
            "since": row.get::<_, i64>(3),
            "value": row.get::<_, Option<f64>>(4),
        }));
    }
    let alerts: Vec<Value> = rows
        .iter()
        .filter_map(stored)
        .map(|stored| {
            json!({
                "id": stored.id,
                "rule": stored.rule,
                "sentence": stored.rule.sentence(),
                "states": by_alert.remove(&stored.id).unwrap_or_default(),
            })
        })
        .collect();
    let events: Vec<Value> = events
        .iter()
        .map(|row| {
            json!({
                "alert": row.get::<_, Uuid>(0),
                "name": row.get::<_, String>(1),
                "series": row.get::<_, String>(2),
                "is_firing": row.get::<_, bool>(3),
                "value": row.get::<_, Option<f64>>(4),
                "at": row.get::<_, i64>(5),
            })
        })
        .collect();
    Ok(Json(json!({ "alerts": alerts, "events": events })))
}

/// What a rule would say right now, before it is saved.
pub async fn preview(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(mut rule): Body<Rule>,
) -> ApiResult<Json<Value>> {
    let instance = find_running(&app, &user, id).await?;
    // A rule is often tried before it has a name.
    if rule.name.trim().is_empty() {
        "Preview".clone_into(&mut rule.name);
    }
    let selector = rule.check()?;
    let readings = read(&instance, &rule, &selector, time::now())
        .await
        .map_err(|error| ApiError::invalid(format!("Nova couldn't answer: {error}")))?;
    let breached = readings
        .iter()
        .filter(|reading| reading.is_breached)
        .count();
    let mut shown: Vec<&Reading> = readings.iter().collect();
    // Those that would fire first, then the closest to the threshold.
    shown.sort_by(|a, b| {
        b.is_breached
            .cmp(&a.is_breached)
            .then(b.value.total_cmp(&a.value))
    });
    shown.truncate(20);
    Ok(Json(json!({
        "series": readings.len(),
        "breached": breached,
        "readings": shown,
        "sentence": rule.sentence(),
    })))
}

pub async fn create(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(rule): Body<Rule>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_owner(&app, &user, id).await?;
    rule.check()?;
    let most = app.cache.plan(user.id).limits().alerts;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    // Counting only works if the same person can't add another at the same time.
    transaction
        .execute("SELECT 1 FROM users WHERE id = $1 FOR UPDATE", &[&user.id])
        .await?;
    let count: i64 = transaction
        .query_one(
            "SELECT count(*) FROM alerts JOIN databases ON databases.id = alerts.database_id
             WHERE databases.user_id = $1",
            &[&user.id],
        )
        .await?
        .get(0);
    if usize::try_from(count).unwrap_or(usize::MAX) >= most {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "TOO_MANY",
            format!("Your plan has room for {most} alerts. Delete one to make room, or upgrade."),
        ));
    }
    let channels = own_channels(&transaction, user.id, &rule.channel_ids).await?;
    let alert: Uuid = transaction
        .query_one(
            "INSERT INTO alerts (database_id, name, selector, function, window_ms, condition, threshold, for_ms,
                 channel_ids, is_enabled)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
            &[
                &id,
                &rule.name.trim(),
                &rule.selector.trim(),
                &word(rule.function),
                &rule.window_ms,
                &word(rule.condition),
                &rule.threshold,
                &rule.for_ms,
                &channels,
                &rule.is_enabled,
            ],
        )
        .await?
        .get(0);
    transaction.commit().await?;
    let event = Event::AlertCreated(rule.name.trim().to_owned());
    app.activity.tell(id, Some(&user), event);
    Ok((StatusCode::CREATED, Json(json!({ "id": alert }))))
}

/// Replaces a rule. What it found so far is forgotten, as it may no longer apply.
pub async fn change(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, alert)): Path<(Uuid, Uuid)>,
    Body(rule): Body<Rule>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    rule.check()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    let channels = own_channels(&transaction, user.id, &rule.channel_ids).await?;
    let changed = transaction
        .execute(
            "UPDATE alerts SET name = $3, selector = $4, function = $5, window_ms = $6, condition = $7,
                 threshold = $8, for_ms = $9, channel_ids = $10, is_enabled = $11
             WHERE id = $2 AND database_id = $1",
            &[
                &id,
                &alert,
                &rule.name.trim(),
                &rule.selector.trim(),
                &word(rule.function),
                &rule.window_ms,
                &word(rule.condition),
                &rule.threshold,
                &rule.for_ms,
                &channels,
                &rule.is_enabled,
            ],
        )
        .await?;
    if changed == 0 {
        return Err(ApiError::not_found());
    }
    transaction
        .execute("DELETE FROM alert_states WHERE alert_id = $1", &[&alert])
        .await?;
    transaction.commit().await?;
    let event = Event::AlertChanged(rule.name.trim().to_owned());
    app.activity.tell(id, Some(&user), event);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, alert)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let deleted = client
        .query_opt(
            "DELETE FROM alerts WHERE id = $2 AND database_id = $1 RETURNING name",
            &[&id, &alert],
        )
        .await?;
    match deleted {
        None => Err(ApiError::not_found()),
        Some(row) => {
            let event = Event::AlertDeleted(row.get(0));
            app.activity.tell(id, Some(&user), event);
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

/// The channels of the list that belong to this person. Others are refused, not ignored.
async fn own_channels(
    transaction: &Transaction<'_>,
    user: Uuid,
    wanted: &[Uuid],
) -> ApiResult<Vec<Uuid>> {
    let mut wanted = wanted.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let found: i64 = transaction
        .query_one(
            "SELECT count(*) FROM channels WHERE user_id = $1 AND id = ANY($2)",
            &[&user, &wanted],
        )
        .await?
        .get(0);
    if usize::try_from(found).unwrap_or(0) != wanted.len() {
        return Err(ApiError::invalid(
            "One of the channels doesn't exist any more.",
        ));
    }
    Ok(wanted)
}

fn word(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn minutes(ms: i64) -> String {
    match ms {
        ms if ms % DAY == 0 => plural(ms / DAY, "day"),
        ms if ms % time::HOUR == 0 => plural(ms / time::HOUR, "hour"),
        ms => plural(ms / MINUTE, "minute"),
    }
}

fn plural(count: i64, one: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {one}s")
    }
}

/// A number as people write it: no needless decimals.
pub fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.3}");
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(condition: Condition) -> Rule {
        Rule {
            name: "Hot kitchen".to_owned(),
            selector: "temperature{room=\"kitchen\"}".to_owned(),
            function: How::Avg,
            window_ms: 5 * MINUTE,
            condition,
            threshold: 30.0,
            for_ms: 0,
            channel_ids: Vec::new(),
            is_enabled: true,
        }
    }

    #[test]
    fn rules_read_as_sentences() {
        assert_eq!(
            rule(Condition::Above).sentence(),
            "the average of temperature{room=\"kitchen\"} over 5 minutes is above 30"
        );
        let mut missing = rule(Condition::Missing);
        missing.window_ms = time::HOUR;
        assert_eq!(
            missing.sentence(),
            "temperature{room=\"kitchen\"} sends nothing for 1 hour"
        );
        assert_eq!(number(0.25), "0.25");
        assert_eq!(number(-3.0), "-3");
    }

    #[test]
    fn rules_are_checked() {
        assert!(rule(Condition::Above).check().is_ok());
        let mut wrong = rule(Condition::Above);
        wrong.window_ms = 1000;
        assert!(wrong.check().is_err());
        wrong = rule(Condition::Below);
        wrong.selector = "not a metric!".to_owned();
        assert!(wrong.check().is_err());
        wrong.selector = "temperature{room=\"a\nb\"}".to_owned();
        assert!(wrong.check().is_err());
        wrong.selector = r#"temperature{"room no."="a\nb"}"#.to_owned();
        assert!(wrong.check().is_ok());
        wrong = rule(Condition::Above);
        wrong.threshold = f64::NAN;
        assert!(wrong.check().is_err());
    }
}
