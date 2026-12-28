//! Talking with Claude, who can look at a database while it thinks.
//!
//! Claude can run commands that only read, as the owner of the database, to see what the data looks like before it
//! answers. When it asks for several at once, they run at the same time. What it finally writes has the form of a
//! JSON schema, so the website can rely on it.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tracing::{error, warn};
use uuid::Uuid;

use crate::{
    App,
    assistant::{self, Counted},
    command::{self, Access},
    config::Claude,
    error::{ApiError, ApiResult},
    instances::{Instance, QUERIES_AT_ONCE},
    together::together,
};

/// Fast and capable enough for questions about data, at half the price of Opus.
const MODEL: &str = "claude-sonnet-5-5";
/// Rounds of looking at the data before Claude has to answer.
pub const STEPS: usize = 6;
/// Thinking counts towards this, too.
const MAX_TOKENS: u32 = 24_000;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(180);

/// Why a question has no answer, and whether it still counts for the person who asked.
pub struct Failure {
    pub error: ApiError,
    /// It does if the question was too much, and not if the assistant or the console failed.
    pub counts: bool,
}

impl From<ApiError> for Failure {
    fn from(error: ApiError) -> Self {
        Self {
            error,
            counts: false,
        }
    }
}

impl Failure {
    fn that_counts(error: ApiError) -> Self {
        Self {
            error,
            counts: true,
        }
    }
}

/// What one conversation needs.
pub struct Talk<'a> {
    pub user: Uuid,
    /// Comes first and never changes, so Claude can reuse it cheaply.
    pub guide: &'static str,
    pub schema: Value,
    pub instance: &'a Instance,
    /// Told what Claude looks at, so that people see that something happens.
    pub progress: &'a (dyn Fn(String) + Send + Sync),
}

/// Asks Claude, and adds what it said to `messages`, so that the conversation can go on. Returns the JSON it wrote.
pub async fn converse(
    app: &App,
    claude: &Claude,
    talk: &Talk<'_>,
    messages: &mut Vec<Value>,
) -> Result<Value, Failure> {
    let tools = json!([{
        "name": "run_query",
        "description": "Runs one Nova command that only reads, such as QUERY, LIST, or TOP, and returns a short \
            summary of what it found: for each series its points, or its lowest, highest, average, and latest \
            value. Use it to see which metrics, labels, and values exist and what the numbers look like, and to try \
            a command before you give it to the person. Ask for several at once when they don't depend on each other.",
        "input_schema": {
            "type": "object",
            "properties": { "command": { "type": "string", "description": "One command on one line." } },
            "required": ["command"],
            "additionalProperties": false,
        },
        "strict": true,
    }]);
    for step in 0..STEPS {
        let body = json!({
            "model": MODEL,
            "max_tokens": MAX_TOKENS,
            "system": [{ "type": "text", "text": talk.guide, "cache_control": { "type": "ephemeral" } }],
            "tools": tools,
            "messages": messages,
            // The conversation grows by a step each time, so all of it before is read from the cache.
            "cache_control": { "type": "ephemeral" },
            // Another model answers if this one wrongly takes a question for a dangerous one.
            "fallbacks": "default",
            "output_config": {
                "effort": "medium",
                "format": { "type": "json_schema", "schema": talk.schema },
            },
        });
        let answer = send(app, claude, talk.user, &body).await?;
        // Passed back unchanged, thinking included, as Claude needs it to go on.
        let content = answer["content"].clone();
        messages.push(json!({ "role": "assistant", "content": content }));
        if answer["stop_reason"] != "tool_use" {
            return Ok(written(&content)?);
        }
        let asked: Vec<(String, String)> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|part| part["type"] == "tool_use")
            .map(|part| {
                let id = part["id"].as_str().unwrap_or_default().to_owned();
                let command = part["input"]["command"].as_str().unwrap_or_default();
                (id, command.trim().to_owned())
            })
            .collect();
        if let Some((_, command)) = asked.first() {
            let more = match asked.len() {
                1 => String::new(),
                count => format!(" and {} more", count - 1),
            };
            (talk.progress)(format!("Looking at the data: {command}{more}"));
        }
        let looks = asked.iter().map(|(id, command)| async move {
            let (text, is_error) = match look(talk.instance, command).await {
                Ok(text) => (text, false),
                Err(problem) => (format!("It failed: {problem}"), true),
            };
            json!({ "type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error })
        });
        let mut results = together(QUERIES_AT_ONCE, looks.collect()).await;
        if step + 2 == STEPS {
            results.push(
                json!({ "type": "text", "text": "Answer now, without running more commands." }),
            );
        }
        messages.push(json!({ "role": "user", "content": results }));
        (talk.progress)("Thinking about what it found".to_owned());
    }
    Err(Failure::that_counts(unavailable(
        "The assistant needed too many steps. Try to ask for one thing at a time.",
    )))
}

async fn look(instance: &Instance, command: &str) -> Result<String, String> {
    command::check_reading(command).map_err(|error| error.message)?;
    let answer = command::run(instance, command, Access::Read).await;
    Ok(answer.map_err(|error| error.message)?.summary())
}

fn written(content: &Value) -> ApiResult<Value> {
    let text = content
        .as_array()
        .into_iter()
        .flatten()
        .rfind(|part| part["type"] == "text")
        .and_then(|part| part["text"].as_str())
        .unwrap_or_default();
    serde_json::from_str(text).map_err(|problem| {
        error!(%problem, "Claude answered in an unknown form");
        unavailable("The assistant gave an answer that can't be read. Please try again.")
    })
}

/// Asks Claude once.
async fn send(app: &App, claude: &Claude, user: Uuid, body: &Value) -> Result<Value, Failure> {
    // Before it is sent, so that requests at the same time can't be more than the limits allow.
    let request = match assistant::count_request(app, user, claude.questions_per_day).await? {
        Counted::Request(request) => request,
        Counted::TooManyOfPerson => return Err(Failure::that_counts(assistant::no_more())),
        Counted::TooManyOfAll => return Err(assistant::no_more().into()),
    };
    let answer = app
        .http
        .post(format!(
            "{}/v1/messages",
            claude.url.as_str().trim_end_matches('/')
        ))
        .header("x-api-key", &claude.key)
        .header("anthropic-version", "2026-10-21")
        .header("anthropic-beta", "server-side-fallback-2026-07-01")
        .timeout(ANSWER_TIMEOUT)
        .json(body)
        .send()
        .await;
    let answer = match answer {
        Ok(answer) => answer,
        Err(problem) => {
            // If it was sent, Claude may have worked on it, and that costs the same as an answer.
            if problem.is_connect() {
                request.uncount(app).await;
            }
            warn!(error = %problem.without_url(), "Claude can't be reached");
            return Err(
                unavailable("The assistant didn't answer in time. Please try again.").into(),
            );
        }
    };
    let status = answer.status();
    if status.is_success() {
        return read(answer.json().await);
    }
    // Claude did nothing for it.
    request.uncount(app).await;
    let body: Value = answer.json().await.unwrap_or_default();
    let reason = body["error"]["message"].as_str().unwrap_or("no reason");
    error!(%status, reason, "Claude refused a request");
    let error = match status.as_u16() {
        429 | 500.. => unavailable("The assistant is busy. Please try again in a moment."),
        _ => unavailable("The assistant doesn't work at the moment. Commands work as always."),
    };
    Err(error.into())
}

fn read(body: Result<Value, reqwest::Error>) -> Result<Value, Failure> {
    let body = body.map_err(|problem| {
        warn!(error = %problem.without_url(), "Claude's answer broke off");
        unavailable("The assistant didn't answer in time. Please try again.")
    })?;
    match body["stop_reason"].as_str() {
        Some("refusal") => Err(Failure::that_counts(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "ASSISTANT_REFUSED",
            "The assistant can't answer this. Try to ask about your data in another way.",
        ))),
        Some("max_tokens") => Err(Failure::that_counts(unavailable(
            "The answer became too long. Try to ask for one thing at a time.",
        ))),
        _ => Ok(body),
    }
}

pub fn unavailable(message: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "ASSISTANT_UNAVAILABLE",
        message,
    )
}
