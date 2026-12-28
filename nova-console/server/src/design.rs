//! Dashboards that Claude designs from what somebody describes, typed or spoken.
//!
//! Claude looks at the data and proposes charts. Then every chart is tried, all at the same time, and one that fails
//! goes back to Claude once, with Nova's reason. The website gets the charts with what they show, so people see them
//! before they keep them. It all happens in a job in the background.

use std::{fmt::Write, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    answers::{Shown, limit_charts},
    assistant::{count_question, describe, finish, no_assistant},
    auth::User,
    claude::{Talk, converse, unavailable},
    dashboards::{self, Chart},
    databases,
    error::{ApiError, ApiResult, Body},
    instances::{Instance, QUERIES_AT_ONCE},
    jobs::Jobs,
    time,
    together::together,
};

const GUIDE: &str = concat!(include_str!("design.md"), "\n", include_str!("nova.md"));
const MAX_TURNS: usize = 16;
const MAX_TEXT: usize = 2000;
const MAX_CHARTS: usize = 8;
/// What the charts show, all together. It is kept until the website asks for it.
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
pub struct Asked {
    /// The conversation so far. The last turn is the new request.
    turns: Vec<Turn>,
    /// The charts of the dashboard that is open, if any.
    #[serde(default)]
    dashboard: Vec<Chart>,
    /// Their time and time zone, for words such as "yesterday".
    clock: Option<String>,
}

#[derive(Deserialize)]
struct Turn {
    is_person: bool,
    text: String,
    /// What Claude proposed in this turn.
    #[serde(default)]
    charts: Vec<Chart>,
}

#[derive(Deserialize)]
struct Design {
    reply: String,
    name: String,
    charts: Vec<Chart>,
    next: Vec<String>,
}

pub async fn design(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(asked): Body<Asked>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let claude = app.config.claude.as_ref().ok_or_else(no_assistant)?;
    check(&asked)?;
    let instance = databases::find_running(&app, &user, id).await?;
    let (question, left) = count_question(&app, &user, claude.questions_per_day).await?;
    let (person, asked_one) = (user.id, question.clone());
    let started = Jobs::start(&app, user.id, move |app, job| async move {
        let result = async {
            let claude = app.config.claude.as_ref().ok_or_else(no_assistant)?;
            let progress = |step: String| app.jobs.say(job, step);
            progress("Reading what is in the database".to_owned());
            let database = describe(&instance).await?;
            let mut messages = messages_of(asked, &database)?;
            let talk = Talk {
                user: person,
                guide: GUIDE,
                schema: schema(),
                instance: &instance,
                progress: &progress,
            };
            let mut design = read(converse(&app, claude, &talk, &mut messages).await?)?;
            progress("Trying every chart".to_owned());
            let mut tried = try_all(&instance, &design.charts).await;
            let problems = problems_of(&design.charts, &tried);
            if !problems.is_empty() {
                // Nova's own words about a mistake are usually all that is needed to correct it.
                messages.push(json!({
                    "role": "user",
                    "content": format!("These charts can't be shown:\n{problems}\nAnswer again with charts that work."),
                }));
                progress("Correcting the charts that didn't work".to_owned());
                design = read(converse(&app, claude, &talk, &mut messages).await?)?;
                progress("Trying every chart".to_owned());
                tried = try_all(&instance, &design.charts).await;
            }
            // What still fails is left out, rather than shown broken.
            let mut charts = Vec::new();
            for (chart, shown) in design.charts.iter().zip(tried) {
                if shown.found.is_ok() {
                    let (chart, answer) = (json!(chart), shown.to_json().await?);
                    charts.push(format!("{{\"chart\":{chart},\"answer\":{answer}}}"));
                }
            }
            let rest = json!({
                "reply": design.reply,
                "name": design.name,
                "next": design.next,
                "left": left,
            })
            .to_string();
            // In the same object as the rest.
            let rest = rest.strip_prefix('{').unwrap_or_default();
            Ok(format!("{{\"charts\":[{}],{rest}", charts.join(",")))
        }
        .await;
        finish(&app, asked_one, result).await
    });
    match started {
        Ok(job) => Ok((StatusCode::ACCEPTED, Json(json!({ "job": job })))),
        Err(problem) => {
            question.uncount(&app).await;
            Err(problem)
        }
    }
}

fn check(asked: &Asked) -> ApiResult<()> {
    let Some(request) = asked.turns.last().filter(|turn| turn.is_person) else {
        return Err(ApiError::invalid("The last turn has to be a request."));
    };
    if request.text.trim().is_empty() {
        return Err(ApiError::invalid("The request is empty."));
    }
    let fits = asked.turns.len() <= MAX_TURNS
        && asked
            .turns
            .iter()
            .all(|turn| turn.text.chars().count() <= MAX_TEXT && turn.charts.len() <= MAX_CHARTS)
        && asked.dashboard.len() <= crate::limits::MOST.charts
        && asked
            .clock
            .as_deref()
            .is_none_or(|clock| clock.chars().count() <= 100);
    if fits {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "A request has at most {MAX_TEXT} characters. Start a new conversation if this one is long."
        )))
    }
}

fn messages_of(asked: Asked, database: &str) -> ApiResult<Vec<Value>> {
    let Asked {
        turns,
        dashboard,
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
            let said = json!({ "reply": turn.text, "name": "", "charts": turn.charts, "next": [] });
            ("assistant", said.to_string())
        } else if index == last {
            let mut text = format!("<database>\n{database}</database>\n");
            if !dashboard.is_empty() {
                let charts = serde_json::to_string(&dashboard).map_err(anyhow::Error::from)?;
                // The same in JSON, but nothing in it can end the tag.
                let charts = charts.replace('<', "\\u003c");
                let _ = writeln!(text, "<dashboard>\n{charts}\n</dashboard>");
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
    Ok(messages)
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reply": { "type": "string" },
            "name": { "type": "string" },
            "charts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "command": { "type": "string" },
                        "also": { "type": "array", "items": { "type": "string" } },
                        "view": { "type": "string", "enum": ["chart", "area", "bars", "number", "table"] },
                        "is_wide": { "type": "boolean" },
                    },
                    "required": ["title", "command", "also", "view", "is_wide"],
                    "additionalProperties": false,
                },
            },
            "next": { "type": "array", "items": { "type": "string" } },
        },
        "required": ["reply", "name", "charts", "next"],
        "additionalProperties": false,
    })
}

fn read(written: Value) -> ApiResult<Design> {
    let mut design: Design = serde_json::from_value(written).map_err(|_| {
        unavailable("The assistant gave an answer that can't be read. Please try again.")
    })?;
    design.charts.truncate(MAX_CHARTS);
    design.name = design.name.trim().chars().take(60).collect();
    for chart in &mut design.charts {
        chart.command = chart.command.trim().to_owned();
        chart.also.retain(|command| !command.trim().is_empty());
    }
    design.next.truncate(3);
    Ok(design)
}

/// Every chart at the same time. A chart that isn't valid gets its problem as its answer.
async fn try_all(instance: &Instance, charts: &[Chart]) -> Vec<Shown> {
    let tries = charts.iter().map(|chart| async move {
        match chart.check() {
            Ok(()) => dashboards::answer(instance, chart, None).await,
            Err(problem) => Shown {
                command: chart.command.clone(),
                found: Err(problem.message),
            },
        }
    });
    let mut tried = together(QUERIES_AT_ONCE, tries.collect()).await;
    limit_charts(&mut tried, MAX_BYTES).await;
    tried
}

fn problems_of(charts: &[Chart], tried: &[Shown]) -> String {
    let mut problems = String::new();
    for (chart, answer) in charts.iter().zip(tried) {
        if let Err(error) = &answer.found {
            let _ = writeln!(problems, "- \"{}\": {error}", chart.title);
        }
    }
    problems
}
