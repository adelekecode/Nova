//! Work that takes longer than a request should, such as Claude's answers. It runs in the background, whatever the
//! website does meanwhile, and the website asks for the result. So nothing is cut off by a proxy that waits at most
//! 100 seconds, and somebody can go to another page and come back.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    error::{ApiError, ApiResult},
};

/// How long a result waits to be picked up.
const KEPT: Duration = Duration::from_secs(15 * 60);
/// Jobs of one person at the same time, so that nobody can keep Claude busy for everybody.
const PER_PERSON: usize = 4;

#[derive(Default)]
pub struct Jobs(Mutex<HashMap<Uuid, Job>>);

struct Job {
    user: Uuid,
    finished: Option<Instant>,
    state: Stage,
}

#[derive(Clone)]
enum Stage {
    /// What it is doing at the moment.
    Running(String),
    Done(Value),
    Failed(StatusCode, String, String),
}

impl Jobs {
    /// Starts `work` in the background and returns its id at once.
    pub fn start<F>(
        app: &Arc<App>,
        user: Uuid,
        work: impl FnOnce(Arc<App>, Uuid) -> F,
    ) -> ApiResult<Uuid>
    where
        F: Future<Output = ApiResult<Value>> + Send + 'static,
    {
        let id = Uuid::new_v4();
        {
            let mut jobs = app.jobs.lock();
            jobs.retain(|_, job| job.finished.is_none_or(|at| at.elapsed() < KEPT));
            let running = jobs
                .values()
                .filter(|job| job.user == user && job.finished.is_none())
                .count();
            if running >= PER_PERSON {
                return Err(ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "STILL_WORKING",
                    "The assistant is still working on your other questions. Wait for one of them.",
                ));
            }
            let state = Stage::Running("Thinking".to_owned());
            jobs.insert(
                id,
                Job {
                    user,
                    finished: None,
                    state,
                },
            );
        }
        let work = tokio::spawn(work(Arc::clone(app), id));
        let app = Arc::clone(app);
        tokio::spawn(async move {
            // A panic ends the work, and then the job, instead of leaving it running forever.
            let result = work.await.unwrap_or_else(|_| {
                Err(ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL",
                    "Something went wrong. Please try again.",
                ))
            });
            let state = match result {
                Ok(value) => Stage::Done(value),
                Err(error) => Stage::Failed(error.status, error.code, error.message),
            };
            if let Some(job) = app.jobs.lock().get_mut(&id) {
                job.state = state;
                job.finished = Some(Instant::now());
            }
        });
        Ok(id)
    }

    /// Says what a job does at the moment.
    pub fn say(&self, id: Uuid, step: String) {
        if let Some(job) = self.lock().get_mut(&id)
            && job.finished.is_none()
        {
            job.state = Stage::Running(step);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Job>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// Where a job is. Those of others look as if they didn't exist.
pub async fn show(State(app): State<Arc<App>>, user: User, Path(id): Path<Uuid>) -> Response {
    let state = app
        .jobs
        .lock()
        .get(&id)
        .filter(|job| job.user == user.id)
        .map(|job| job.state.clone());
    match state {
        None => ApiError::not_found().into_response(),
        Some(Stage::Running(step)) => {
            Json(json!({ "state": "running", "step": step })).into_response()
        }
        Some(Stage::Done(result)) => {
            Json(json!({ "state": "done", "result": result })).into_response()
        }
        Some(Stage::Failed(status, code, message)) => {
            ApiError::new(status, &code, message).into_response()
        }
    }
}
