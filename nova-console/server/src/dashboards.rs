//! Queries with a name, and pages of charts that are asked again and again.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use deadpool_postgres::Transaction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    command::{self, Access},
    databases::{check_name, check_owner, find_running},
    error::{ApiError, ApiResult, Body},
    instances::{Instance, QUERIES_AT_ONCE},
    limits::LIMITS,
    time::{self, DAY, MINUTE},
    together::together,
};

/// More can't be seen in a chart, and all charts of a page come in one answer.
const MAX_POINTS: usize = 20_000;

#[derive(Deserialize)]
pub struct NewQuery {
    name: String,
    command: String,
}

pub async fn saved(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let query = "SELECT id, name, command FROM saved_queries WHERE database_id = $1
         ORDER BY lower(name), name";
    let rows = client.query(query, &[&id]).await?;
    let queries = rows.iter().map(|row| {
        json!({
            "id": row.get::<_, Uuid>(0),
            "name": row.get::<_, String>(1),
            "command": row.get::<_, String>(2),
        })
    });
    Ok(Json(queries.collect()))
}

/// Saves a query. One with the same name is replaced.
pub async fn save(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(new): Body<NewQuery>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let name = check_name(&new.name)?;
    let command = new.command.trim();
    command::check_reading(command)?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    lock(&transaction, id).await?;
    let saved = transaction
        .execute(
            "INSERT INTO saved_queries (database_id, name, command)
             SELECT $1::uuid, $2::text, $3::text WHERE (
                 SELECT count(*) FROM saved_queries WHERE database_id = $1 AND name <> $2
             ) < $4
             ON CONFLICT (database_id, name) DO UPDATE SET command = excluded.command",
            &[&id, &name, &command, &most(LIMITS.saved_queries)],
        )
        .await?;
    if saved == 0 {
        return Err(too_many("saved queries", LIMITS.saved_queries));
    }
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn forget(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, query)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let delete = "DELETE FROM saved_queries WHERE id = $1 AND database_id = $2";
    changed(client.execute(delete, &[&query, &id]).await?)
}

#[derive(Deserialize, Serialize)]
pub struct Chart {
    title: String,
    /// Its times should be relative, so that it always shows the newest points.
    command: String,
    view: View,
    is_wide: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum View {
    Chart,
    Number,
    Table,
}

#[derive(Deserialize)]
pub struct Contents {
    name: String,
    charts: Vec<Chart>,
}

impl Contents {
    /// Returns the name and the charts as they are stored.
    fn check(&self) -> ApiResult<(&str, String)> {
        if self.charts.len() > LIMITS.charts {
            return Err(too_many("charts on a dashboard", LIMITS.charts));
        }
        for chart in &self.charts {
            check_name(&chart.title)?;
            command::check_reading(&chart.command)?;
        }
        Ok((check_name(&self.name)?, json!(self.charts).to_string()))
    }
}

pub async fn list(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let query = "SELECT id, name, charts::text FROM dashboards WHERE database_id = $1
         ORDER BY created_at";
    let rows = client.query(query, &[&id]).await?;
    let dashboards = rows.iter().map(|row| {
        Ok(json!({
            "id": row.get::<_, Uuid>(0),
            "name": row.get::<_, String>(1),
            "charts": read_charts(row.get(2))?,
        }))
    });
    Ok(Json(Value::Array(dashboards.collect::<ApiResult<_>>()?)))
}

fn read_charts(text: &str) -> ApiResult<Vec<Chart>> {
    Ok(serde_json::from_str(text).map_err(|error| anyhow::anyhow!("stored charts: {error}"))?)
}

pub async fn create(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(new): Body<Contents>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_owner(&app, &user, id).await?;
    let (name, charts) = new.check()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    lock(&transaction, id).await?;
    let row = transaction
        .query_opt(
            "INSERT INTO dashboards (database_id, name, charts)
             SELECT $1::uuid, $2::text, $3::text::jsonb WHERE (
                 SELECT count(*) FROM dashboards WHERE database_id = $1
             ) < $4
             RETURNING id",
            &[&id, &name, &charts, &most(LIMITS.dashboards)],
        )
        .await?;
    let row = row.ok_or_else(|| too_many("dashboards", LIMITS.dashboards))?;
    let dashboard: Uuid = row.get(0);
    transaction.commit().await?;
    Ok((StatusCode::CREATED, Json(json!({ "id": dashboard }))))
}

pub async fn change(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, dashboard)): Path<(Uuid, Uuid)>,
    Body(new): Body<Contents>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let (name, charts) = new.check()?;
    let client = app.postgres.get().await?;
    let update = "UPDATE dashboards SET name = $3, charts = $4::text::jsonb
         WHERE id = $1 AND database_id = $2";
    changed(
        client
            .execute(update, &[&dashboard, &id, &name, &charts])
            .await?,
    )
}

pub async fn delete(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, dashboard)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let delete = "DELETE FROM dashboards WHERE id = $1 AND database_id = $2";
    changed(client.execute(delete, &[&dashboard, &id]).await?)
}

#[derive(Deserialize)]
pub struct Period {
    /// A length such as `24h`, in place of what each chart says.
    range: Option<String>,
}

/// Answers all charts at once, so that an open page needs few requests. A chart that fails doesn't stop others.
pub async fn answers(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, dashboard)): Path<(Uuid, Uuid)>,
    Query(period): Query<Period>,
) -> ApiResult<Json<Value>> {
    let instance = find_running(&app, &user, id).await?;
    let length = period
        .range
        .map(|range| {
            time::parse_length(&range)
                .filter(|length| (MINUTE..=31 * DAY).contains(length))
                .ok_or_else(|| ApiError::invalid("\"range\" is a length such as 24h."))
        })
        .transpose()?;
    let client = app.postgres.get().await?;
    let query = "SELECT charts::text FROM dashboards WHERE id = $1 AND database_id = $2";
    let row = client.query_opt(query, &[&dashboard, &id]).await?;
    drop(client);
    let charts = read_charts(row.ok_or_else(ApiError::not_found)?.get(0))?;
    let answers = charts.iter().map(|chart| answer(&instance, chart, length));
    let answers = together(QUERIES_AT_ONCE, answers.collect()).await;
    Ok(Json(Value::Array(answers)))
}

async fn answer(instance: &Instance, chart: &Chart, length: Option<i64>) -> Value {
    let asked = match length {
        Some(length) => command::with_period(&chart.command, length),
        None => chart.command.clone(),
    };
    let problem = match command::run(instance, &asked, Access::Read).await {
        Ok(answer) if answer.points() > MAX_POINTS => {
            "These are too many points for a chart. Add steps to the query, such as AVG EVERY 5m."
                .to_owned()
        }
        Ok(answer) => return json!({ "command": chart.command, "answer": answer }),
        Err(error) => error.message,
    };
    json!({ "command": chart.command, "error": problem })
}

/// Counting only works if nothing is added to the same database at the same time.
async fn lock(transaction: &Transaction<'_>, database: Uuid) -> ApiResult<()> {
    let query = "SELECT 1 FROM databases WHERE id = $1 FOR UPDATE";
    transaction.execute(query, &[&database]).await?;
    Ok(())
}

fn most(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn too_many(what: &str, limit: usize) -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "TOO_MANY",
        format!("There can be {limit} {what}. Delete one to make room."),
    )
}

fn changed(rows: u64) -> ApiResult<StatusCode> {
    match rows {
        0 => Err(ApiError::not_found()),
        _ => Ok(StatusCode::NO_CONTENT),
    }
}
