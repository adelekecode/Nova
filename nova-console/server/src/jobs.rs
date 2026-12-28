//! Work that takes longer than a request should, such as Claude's answers. It runs in the background, whatever the
//! website does meanwhile, and the website asks for the result. So nothing is cut off by a proxy that waits at most
//! 100 seconds, and somebody can go to another page and come back.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use serde_json::json;
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    error::{ApiError, ApiResult},
};

/// How long a result waits to be picked up.
const KEPT: Duration = Duration::from_secs(15 * 60);
/// How much text of results is kept for one person, and for all together. The oldest go first.
const KEPT_BYTES: usize = 16 * 1024 * 1024;
const ALL_KEPT_BYTES: usize = 128 * 1024 * 1024;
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
    /// The text of the result in JSON.
    Done(Bytes),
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
        F: Future<Output = ApiResult<String>> + Send + 'static,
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
                Ok(text) => Stage::Done(text.into()),
                Err(error) => Stage::Failed(error.status, error.code, error.message),
            };
            let mut jobs = app.jobs.lock();
            if let Some(job) = jobs.get_mut(&id) {
                job.state = state;
                job.finished = Some(Instant::now());
            }
            forget_oldest(&mut jobs, Some(user), KEPT_BYTES);
            forget_oldest(&mut jobs, None, ALL_KEPT_BYTES);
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

/// Forgets results until the rest fit, of one person or of all. The newest one always stays.
fn forget_oldest(jobs: &mut HashMap<Uuid, Job>, of: Option<Uuid>, most: usize) {
    let kept = jobs
        .iter()
        .filter(|(_, job)| of.is_none_or(|user| job.user == user));
    let mut kept: Vec<_> = kept
        .filter_map(|(id, job)| match &job.state {
            Stage::Done(text) => Some((job.finished, *id, text.len())),
            _ => None,
        })
        .collect();
    kept.sort_unstable_by(|a, b| b.cmp(a));
    let mut bytes = 0;
    for (index, (_, id, length)) in kept.into_iter().enumerate() {
        bytes += length;
        if index > 0 && bytes > most {
            jobs.remove(&id);
        }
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
            // However often somebody asks for it, there is one copy.
            let parts = [
                Bytes::from_static(b"{\"state\":\"done\",\"result\":"),
                result,
                Bytes::from_static(b"}"),
            ];
            let body = Body::from_stream(stream::iter(parts.map(Ok::<_, Infallible>)));
            ([(header::CONTENT_TYPE, "application/json")], body).into_response()
        }
        Some(Stage::Failed(status, code, message)) => {
            ApiError::new(status, &code, message).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_results_are_forgotten_first() {
        let (ada, bola) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let start = Instant::now();
        let done = |user, at, length| Job {
            user,
            finished: Some(start + Duration::from_secs(at)),
            state: Stage::Done("x".repeat(length).into()),
        };
        let running = Job {
            user: ada,
            finished: None,
            state: Stage::Running(String::new()),
        };
        let mut jobs: HashMap<Uuid, Job> = [
            (Uuid::from_u128(10), done(ada, 1, 40)),
            (Uuid::from_u128(11), done(bola, 2, 90)),
            (Uuid::from_u128(12), done(ada, 3, 40)),
            (Uuid::from_u128(13), done(ada, 4, 40)),
            (Uuid::from_u128(14), running),
        ]
        .into();
        let left = |jobs: &HashMap<Uuid, Job>| {
            let mut left: Vec<_> = jobs.keys().map(Uuid::as_u128).collect();
            left.sort_unstable();
            left
        };
        forget_oldest(&mut jobs, Some(ada), 100);
        assert_eq!(left(&jobs), [11, 12, 13, 14]);
        forget_oldest(&mut jobs, None, 100);
        assert_eq!(left(&jobs), [12, 13, 14]);
        // Whoever asked for something large still gets it.
        forget_oldest(&mut jobs, None, 1);
        assert_eq!(left(&jobs), [13, 14]);
    }
}
