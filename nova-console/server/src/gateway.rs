//! The public API. An API key decides which database a request is for, and what it can do there.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::{StatusCode, header, request::Parts},
    response::Response,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    answers::Page,
    command::{self, Access, Question},
    error::{ApiError, ApiResult, Body},
    instances::Instance,
    limits::RateLimit,
    secret,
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
        // From memory: a request with a key never waits for Postgres.
        let found = app.cache.key(&app.postgres, &secret::hash(key)).await?;
        let found = found.ok_or_else(|| refused("This API key doesn't exist or was deleted."))?;
        Ok(Self {
            database: found.database,
            can_read: found.can_read,
            can_write: found.can_write,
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
        let instance = app
            .instances
            .get(self.database)
            .ok_or_else(|| ApiError::unavailable(app.instances.absence(self.database)))?;
        limit(&instance).check()?;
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
    let points = command::read_points(body, instance.limits)?;
    let written = command::write(&instance, points).await?;
    Ok(Json(json!({ "written": written })))
}

/// Answers a question in parts, or a command in `command`. With `"format": "table"`, the answer is a plain list of
/// rows, as programs such as Grafana want it.
pub async fn query(
    State(app): State<Arc<App>>,
    key: Key,
    Body(mut body): Body<Value>,
) -> ApiResult<Response> {
    let instance = key.instance(&app, key.can_read, |instance| &instance.reads)?;
    let format = body.as_object_mut().and_then(|body| body.remove("format"));
    let is_table = match format.as_ref().map(Value::as_str) {
        None | Some(Some("series")) => false,
        Some(Some("table")) => true,
        Some(_) => return Err(ApiError::invalid("\"format\" is series or table.")),
    };
    let command = match body.get("command") {
        Some(Value::String(command)) => command.clone(),
        Some(_) => return Err(ApiError::invalid("\"command\" has to be text.")),
        None => {
            let question: Question = serde_json::from_value(body)
                .map_err(|error| ApiError::invalid(format!("{error}.")))?;
            question.to_command()?
        }
    };
    let answer = command::run(&instance, &command, Access::Read).await?;
    let page = if is_table {
        answer.into_table().await?
    } else {
        Page::Answer(answer)
    };
    page.send().await
}
