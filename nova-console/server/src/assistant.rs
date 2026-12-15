//! Turns questions in plain words into commands, with Claude.
//!
//! Claude sees the question, the names in the database, and a summary of the result that somebody is looking at.
//! It can't run anything: the website runs the command as this person, and only commands that read get that far.

use std::{fmt::Write, sync::Arc, time::Duration};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    command,
    config::Claude,
    databases,
    error::{ApiError, ApiResult, Body},
    instances::{Instance, QUERIES_AT_ONCE},
    limits::LIMITS,
    time,
    together::together,
};

const MODEL: &str = "claude-sonnet-5-5";
/// What every question has in common. It comes first and never changes, so Claude can reuse it cheaply.
const GUIDE: &str = include_str!("assistant.md");
const MAX_TURNS: usize = 16;
const MAX_TEXT: usize = 2000;
const MAX_RESULT: usize = 8000;
/// Metrics whose labels are described. The names of others are listed.
const DESCRIBED: usize = 25;

#[derive(Deserialize)]
pub struct Asked {
    /// The conversation so far. The last turn is the new question.
    turns: Vec<Turn>,
    /// What the person is looking at, in a few lines.
    result: Option<String>,
    /// Their time and time zone, for words such as "yesterday".
    clock: Option<String>,
}

#[derive(Deserialize)]
struct Turn {
    is_person: bool,
    text: String,
    command: Option<String>,
}

/// What Claude writes.
#[derive(Deserialize, Serialize)]
struct Reply {
    reply: String,
    command: Option<String>,
    view: String,
    next: Vec<String>,
}

pub async fn ask(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(asked): Body<Asked>,
) -> ApiResult<Json<Value>> {
    let claude = app.config.claude.as_ref().ok_or_else(|| {
        let message = "The assistant isn't set up on this server.";
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "NO_ASSISTANT", message)
    })?;
    check(&asked)?;
    let instance = databases::find_running(&app, &user, id).await?;
    let database = describe(&instance).await?;
    let left = count_question(&app, &user, claude.questions_per_day).await?;
    match answer(&app, claude, asked, &database).await {
        Ok(reply) => Ok(Json(json!({
            "reply": reply.reply,
            "command": reply.command,
            "view": reply.view,
            "next": reply.next,
            "left": left,
        }))),
        Err(problem) => {
            // A question without an answer shouldn't count.
            let client = app.postgres.get().await?;
            let query = "UPDATE assistant_questions SET asked = asked - 1
                 WHERE day = current_date AND user_id = $1 AND asked > 0";
            client.execute(query, &[&user.id]).await?;
            Err(problem)
        }
    }
}

fn check(asked: &Asked) -> ApiResult<()> {
    let is_short = |text: &str, most: usize| text.chars().count() <= most;
    let Some(question) = asked.turns.last().filter(|turn| turn.is_person) else {
        return Err(ApiError::invalid("The last turn has to be a question."));
    };
    if question.text.trim().is_empty() {
        return Err(ApiError::invalid("The question is empty."));
    }
    let fits = asked.turns.len() <= MAX_TURNS
        && asked.turns.iter().all(|turn| {
            let most = if turn.is_person { MAX_TEXT } else { MAX_RESULT };
            is_short(&turn.text, most)
                && turn
                    .command
                    .as_deref()
                    .is_none_or(|text| is_short(text, MAX_RESULT))
        })
        && asked
            .result
            .as_deref()
            .is_none_or(|text| is_short(text, MAX_RESULT))
        && asked
            .clock
            .as_deref()
            .is_none_or(|text| is_short(text, 100));
    if fits {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "A question has at most {MAX_TEXT} characters. Start a new conversation if this one is long."
        )))
    }
}

/// Counts one question, and returns how many are left today.
async fn count_question(app: &App, user: &User, of_everybody: i64) -> ApiResult<i32> {
    let client = app.postgres.get().await?;
    let row = client
        .query_opt(
            "INSERT INTO assistant_questions (user_id, asked)
             SELECT $1::uuid, 1 WHERE (
                 SELECT coalesce(sum(asked), 0) FROM assistant_questions WHERE day = current_date
             ) < $2
             ON CONFLICT (day, user_id) DO UPDATE SET asked = assistant_questions.asked + 1
                 WHERE assistant_questions.asked < $3
             RETURNING asked",
            &[&user.id, &of_everybody, &LIMITS.assistant_questions],
        )
        .await?;
    let asked: i32 = row
        .ok_or_else(|| {
            let message = "The assistant has answered as many questions as it can today. It is back tomorrow, \
                           and commands work as always.";
            ApiError::new(StatusCode::TOO_MANY_REQUESTS, "ASSISTANT_LIMIT", message)
        })?
        .get(0);
    Ok(LIMITS.assistant_questions - asked)
}

/// The metrics of a database with their labels and some values of each.
async fn describe(instance: &Instance) -> ApiResult<String> {
    let answer = instance.ask("TOP METRICS LIMIT 200").await?;
    let metrics = nova_protocol::parse_top_answer(&answer)
        .map_err(|_| anyhow::anyhow!("Nova answered TOP in an unknown form"))?;
    if metrics.is_empty() {
        return Ok("There is nothing in this database yet.".to_owned());
    }
    let labels = metrics
        .iter()
        .take(DESCRIBED)
        .map(|(metric, _)| databases::labels_of(instance, metric, 8, 20));
    let mut labels = together(QUERIES_AT_ONCE, labels.collect())
        .await
        .into_iter();
    let mut text = String::new();
    for (metric, numbers) in &metrics {
        let series = numbers.first().copied().unwrap_or(0);
        let _ = write!(text, "{metric} ({series} series)");
        for label in labels.next().transpose()?.unwrap_or_default() {
            let more = if label.has_more { ", and more" } else { "" };
            let _ = write!(text, "\n  {}: {}{more}", label.name, json!(label.values));
        }
        text.push('\n');
    }
    Ok(text)
}

async fn answer(app: &App, claude: &Claude, asked: Asked, database: &str) -> ApiResult<Reply> {
    let Asked {
        turns,
        result,
        clock,
    } = asked;
    let last = turns.len() - 1;
    let mut messages = Vec::new();
    for (index, turn) in turns.into_iter().enumerate() {
        // Claude expects a person to speak first.
        if messages.is_empty() && !turn.is_person {
            continue;
        }
        let (role, text) = if !turn.is_person {
            let said = json!({ "reply": turn.text, "command": turn.command });
            ("assistant", said.to_string())
        } else if index == last {
            let mut text = format!("<database>\n{database}</database>\n");
            if let Some(result) = &result {
                let _ = writeln!(text, "<result>\n{result}\n</result>");
            }
            let clock = clock.as_deref().unwrap_or("unknown");
            let _ = write!(
                text,
                "Their clock: {clock}. Now is {} in milliseconds.\n\n{}",
                time::now(),
                turn.text
            );
            ("user", text)
        } else {
            ("user", turn.text)
        };
        messages.push(json!({ "role": role, "content": text }));
    }
    let mut written = send(app, claude, &messages).await?;
    let Some(problem) = problem_of(&written) else {
        return Ok(written);
    };
    // Nova's own words about a mistake are usually all that is needed to correct it.
    messages.push(json!({ "role": "assistant", "content": json!(written).to_string() }));
    messages.push(json!({
        "role": "user",
        "content": format!("This command can't run: {problem} Answer my question again with one that works."),
    }));
    written = send(app, claude, &messages).await?;
    if problem_of(&written).is_some() {
        written.command = None;
        written.reply = "I couldn't turn this into a command that works. Try to say it in another way, or ask for \
                         one thing at a time."
            .to_owned();
    }
    Ok(written)
}

fn problem_of(reply: &Reply) -> Option<String> {
    let command = reply.command.as_deref()?;
    command::check_reading(command)
        .err()
        .map(|error| error.message)
}

/// Asks Claude once.
async fn send(app: &App, claude: &Claude, messages: &[Value]) -> ApiResult<Reply> {
    let unavailable = |message: &str| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ASSISTANT_UNAVAILABLE",
            message,
        )
    };
    let body = json!({
        "model": MODEL,
        "max_tokens": 8000,
        "system": [{ "type": "text", "text": GUIDE, "cache_control": { "type": "ephemeral" } }],
        "messages": messages,
        // Another model answers if this one wrongly takes a question for a dangerous one.
        "fallbacks": "default",
        "output_config": {
            "effort": "low",
            "format": { "type": "json_schema", "schema": {
                "type": "object",
                "properties": {
                    "reply": { "type": "string" },
                    "command": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
                    "view": { "type": "string", "enum": ["chart", "table"] },
                    "next": { "type": "array", "items": { "type": "string" } },
                },
                "required": ["reply", "command", "view", "next"],
                "additionalProperties": false,
            } },
        },
    });
    let answer = app
        .http
        .post(format!(
            "{}/v1/messages",
            claude.url.as_str().trim_end_matches('/')
        ))
        .header("x-api-key", &claude.key)
        .header("anthropic-version", "2026-10-21")
        .header("anthropic-beta", "server-side-fallback-2026-07-01")
        .timeout(Duration::from_secs(60))
        .json(&body)
        .send()
        .await
        .map_err(|problem| {
            warn!(error = %problem.without_url(), "Claude can't be reached");
            unavailable("The assistant didn't answer in time. Please try again.")
        })?;
    let status = answer.status();
    let body: Value = answer.json().await.unwrap_or_default();
    if !status.is_success() {
        let reason = body["error"]["message"].as_str().unwrap_or("no reason");
        error!(%status, reason, "Claude refused a request");
        return Err(match status.as_u16() {
            429 | 500.. => unavailable("The assistant is busy. Please try again in a moment."),
            _ => unavailable("The assistant doesn't work at the moment. Commands work as always."),
        });
    }
    match body["stop_reason"].as_str() {
        Some("refusal") => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "ASSISTANT_REFUSED",
                "The assistant can't answer this. Try to ask about your data in another way.",
            ));
        }
        Some("max_tokens") => {
            return Err(unavailable(
                "The answer became too long. Try to ask for one thing at a time.",
            ));
        }
        _ => {}
    }
    let text = body["content"]
        .as_array()
        .into_iter()
        .flatten()
        .rfind(|part| part["type"] == "text")
        .and_then(|part| part["text"].as_str())
        .unwrap_or_default();
    let mut reply: Reply = serde_json::from_str(text).map_err(|problem| {
        error!(%problem, "Claude answered in an unknown form");
        unavailable("The assistant gave an answer that can't be read. Please try again.")
    })?;
    reply.command = reply
        .command
        .map(|command| command.trim().to_owned())
        .filter(|command| !command.is_empty());
    reply.next.truncate(3);
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_commands_that_read_get_through() {
        let problem = |command: &str| {
            problem_of(&Reply {
                reply: String::new(),
                command: Some(command.to_owned()),
                view: "table".to_owned(),
                next: Vec::new(),
            })
        };
        for command in [
            "QUERY temperature -1h now LAST 1",
            r#"QUERY temperature{room=~"kitchen|cellar"} -24h now AVG EVERY 15m"#,
            "QUERY web.requests_total -6h now RATE EVERY 5m BY page",
            "QUERY power_watts -7d now MAX COMBINED",
            "LIST VALUES room temperature LIMIT 10",
            "TOP METRICS",
            "EXPLAIN QUERY temperature -1h now AVG",
        ] {
            assert_eq!(problem(command), None, "{command}");
        }
        for command in [
            "WRITE temperature now 5",
            "BATCH a now 1",
            "RETENTION SET temperature 1d",
            "SELECT * FROM temperature",
            "QUERY temperature -1h now\nWRITE a now 1",
            "QUERY temperature -1h now LAST 1 EVERY 5m",
        ] {
            assert!(problem(command).is_some(), "{command}");
        }
    }

    #[test]
    fn a_question_comes_last_and_is_short() {
        let asked = |turns: Value| serde_json::from_value(json!({ "turns": turns })).unwrap();
        let person = |text: &str| json!({ "is_person": true, "text": text });
        let claude = json!({ "is_person": false, "text": "Here it is.", "command": "INFO" });
        assert!(check(&asked(json!([person("How warm is it?")]))).is_ok());
        assert!(check(&asked(json!([person("a"), claude, person("b")]))).is_ok());
        assert!(check(&asked(json!([]))).is_err());
        assert!(check(&asked(json!([person(" ")]))).is_err());
        assert!(check(&asked(json!([person("a"), claude]))).is_err());
        assert!(check(&asked(json!([person(&"a".repeat(MAX_TEXT + 1))]))).is_err());
    }
}
