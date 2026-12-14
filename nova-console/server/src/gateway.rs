//! The public API. An API key decides which database a request is for, and what it can do there.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::{StatusCode, header, request::Parts},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    command::{self, Access, Answer, NewPoint, Question},
    error::{ApiError, ApiResult, Body},
    instances::Instance,
    limits::{LIMITS, RateLimit},
    secret, time,
};

pub struct Key {
    database: Uuid,
    can_read: bool,
    can_write: bool,
}

impl FromRequestParts<Arc<App>> for Key {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        let refused = |message| ApiError::new(StatusCode::UNAUTHORIZED, "INVALID_KEY", message);
        let header = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        let key = header
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, key)| key.trim())
            .ok_or_else(|| {
                refused("Send your API key in the header \"Authorization: Bearer <key>\".")
            })?;
        let client = app.postgres.get().await?;
        let statement = client
            .prepare_cached(
                "SELECT id, database_id, can_read, can_write,
                     coalesce(last_used_at < now() - interval '1 minute', true)
                 FROM api_keys WHERE key_hash = $1",
            )
            .await?;
        let row = client.query_opt(&statement, &[&secret::hash(key)]).await?;
        let row = row.ok_or_else(|| refused("This API key doesn't exist or was deleted."))?;
        if row.get(4) {
            let query = "UPDATE api_keys SET last_used_at = now() WHERE id = $1";
            client.execute(query, &[&row.get::<_, Uuid>(0)]).await?;
        }
        Ok(Self {
            database: row.get(1),
            can_read: row.get(2),
            can_write: row.get(3),
        })
    }
}

impl Key {
    fn instance(
        &self,
        app: &App,
        is_allowed: bool,
        limit: impl Fn(&Instance) -> &RateLimit,
    ) -> ApiResult<Arc<Instance>> {
        if !is_allowed {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "NOT_ALLOWED",
                "This API key isn't allowed to do that.",
            ));
        }
        let instance = app.instances.get(self.database).ok_or_else(|| {
            ApiError::unavailable("The database isn't running. Start it in the console.")
        })?;
        limit(&instance).take().map_err(|wait| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "TOO_MANY_REQUESTS",
                format!(
                    "Too many requests. Wait {} ms, or send more points in each request.",
                    wait.as_millis().max(1)
                ),
            )
        })?;
        Ok(instance)
    }
}

/// Stores one point, or those in `points`.
pub async fn write(
    State(app): State<Arc<App>>,
    key: Key,
    Body(body): Body<Value>,
) -> ApiResult<Json<Value>> {
    let instance = key.instance(&app, key.can_write, |instance| &instance.writes)?;
    let points = match body {
        Value::Object(mut body) if body.contains_key("points") => {
            body.remove("points").unwrap_or_default()
        }
        Value::Array(points) => Value::Array(points),
        point => Value::Array(vec![point]),
    };
    let points: Vec<NewPoint> = serde_json::from_value(points).map_err(|error| {
        ApiError::invalid(format!(
            "{error}. A point looks like {{\"metric\": \"temperature\", \"labels\": {{\"room\": \
             \"kitchen\"}}, \"value\": 21.5}}."
        ))
    })?;
    if points.len() > LIMITS.points_per_request {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "TOO_MANY_POINTS",
            format!(
                "Send at most {} points in a request.",
                LIMITS.points_per_request
            ),
        ));
    }
    let now = time::now();
    let points = points
        .into_iter()
        .map(|point| point.read(now))
        .collect::<ApiResult<_>>()?;
    let written = command::write(&instance, points).await?;
    Ok(Json(json!({ "written": written })))
}

/// Answers a question in parts, or a command in `command`.
pub async fn query(
    State(app): State<Arc<App>>,
    key: Key,
    Body(body): Body<Value>,
) -> ApiResult<Json<Answer>> {
    let instance = key.instance(&app, key.can_read, |instance| &instance.reads)?;
    let command = match body.get("command") {
        Some(Value::String(command)) => command.clone(),
        Some(_) => return Err(ApiError::invalid("\"command\" has to be text.")),
        None => {
            let question: Question = serde_json::from_value(body)
                .map_err(|error| ApiError::invalid(format!("{error}.")))?;
            question.to_command()?
        }
    };
    Ok(Json(command::run(&instance, &command, Access::Read).await?))
}
