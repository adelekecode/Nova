//! Passes requests for `/prometheus/` on to the crate that answers them.
//!
//! The login, the limits, and the queue for queries are those of all others, so this can't be a way around them.

use std::sync::Arc;

use hyper::{Method, Response, StatusCode, http::request::Parts};
use nova_prometheus_api::{Context, Endpoint, Request};
use nova_protocol::times::now;

use super::{
    Action, Answer, Failure, RequestBody, Route, Session, json_response,
    text::{parse_parameters, parsed_bytes},
};
use crate::{
    commands::Refusal,
    queries::{Answered, Measured},
    users::{Right, View},
};

const AREA: &str = "/prometheus";

/// Whether a path belongs to this area. Then errors look like those of Prometheus too.
pub fn has(path: &str) -> bool {
    path.strip_prefix(AREA)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

pub fn find_route(path: &str) -> Option<Route> {
    let endpoint = Endpoint::find(path.strip_prefix(AREA)?)?;
    Some(Route {
        path: AREA,
        methods: endpoint.methods(),
        right: Some(Right::Read),
        action: Action::Promql(endpoint),
    })
}

pub fn unknown_path() -> Refusal {
    let message = "Nova doesn't answer this request, which is meant for Prometheus. docs/PROMQL.md lists those that it \
                   answers";
    Refusal::new("UNKNOWN_COMMAND", message)
}

/// Returns the status and the body of an error as Prometheus writes them: the error that the request got from it, or
/// else one made of the refusal and its usual status. Prometheus has other statuses for some errors.
pub fn write_failure(
    promql: Option<nova_prometheus_api::Failure>,
    refusal: &Refusal,
    status: StatusCode,
) -> (StatusCode, String) {
    let refused = || {
        nova_prometheus_api::Failure::new(status.as_u16(), refusal.code, refusal.message.clone())
    };
    let failure = promql.unwrap_or_else(refused);
    let status = StatusCode::from_u16(failure.status);
    let status = status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, failure.body())
}

/// Reads a text as a path, and parameters for everything that can be asked.
pub fn read_everything(path: &str, parameters: &[(String, String)]) {
    let endpoints = [
        Endpoint::find(path),
        Some(Endpoint::Query),
        Some(Endpoint::QueryRange),
        Some(Endpoint::Series),
    ];
    for endpoint in endpoints.into_iter().flatten() {
        let _ = Request::read(endpoint, parameters, 0);
    }
}

impl From<nova_prometheus_api::Failure> for Failure {
    fn from(failure: nova_prometheus_api::Failure) -> Self {
        let status = StatusCode::from_u16(failure.status);
        let status = status.unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let code = failure.code.unwrap_or_else(|| failure.kind());
        Self {
            promql: Some(failure.clone()),
            ..Self::new(status, Refusal::new(code, failure.message))
        }
    }
}

impl Session<'_> {
    pub async fn ask_promql(
        &self,
        head: &Parts,
        body: &mut RequestBody,
        endpoint: Endpoint,
        view: Option<&Arc<View>>,
    ) -> Result<Response<Answer>, Failure> {
        let (form, received) = if head.method == Method::POST {
            // In a form, each byte can take up to three.
            let max_bytes = self.limits.max_request_bytes.saturating_mul(3);
            let (form, mut received) = self.read(head, body, max_bytes).await?;
            // What the form becomes takes memory as well, as long as its text does.
            let memory = &self.http.memory.bodies;
            let (wait, pressure) = (self.limits.query.timeout, &self.services.monitor.pressure);
            received
                .grow(parsed_bytes(&form), memory, wait, pressure)
                .await?;
            (form, Some(received))
        } else {
            (String::new(), None)
        };
        let (address, now) = (head.uri.clone(), now());
        let read = move |form: &str| {
            let malformed = || Refusal::new("INVALID_ARGUMENT", "the parameters are malformed");
            let mut parameters = parse_parameters(form).ok_or_else(malformed)?;
            let address = address.query().unwrap_or_default();
            parameters.extend(parse_parameters(address).ok_or_else(malformed)?);
            Ok::<_, Failure>(Request::read(endpoint.clone(), &parameters, now)?)
        };
        // What is wrong with the parameters is said at once, but only their text is kept until it is this request's turn.
        // Many short ones take several times as much memory.
        let timeout = read(&form)?.timeout();

        let user = self.user_waiting();
        let queries = self.services.queries.for_user(user.as_ref(), view);
        let queries = match timeout {
            Some(timeout) => queries.within(timeout),
            None => queries.into_owned(),
        };
        let max_text_bytes = self.limits.max_request_bytes;
        let answer = queries.run((), move |runner, ()| {
            let request = read(&form).map_err(|failure| failure.refusal)?;
            // Once the text is gone, its memory is free for others.
            drop(form);
            drop(received);
            // The metrics of the user when the request arrived.
            let allows = |metric: &str| runner.allows(metric);
            let answer = request.answer(&Context {
                engine: &runner.engine,
                limits: &runner.limits,
                cancellation: &runner.cancellation,
                max_text_bytes,
                metrics: runner.view.is_some().then_some(&allows),
            });
            if let Ok(answer) = &answer {
                runner.count_scanned(answer.points_scanned);
                runner.check_found(&answer.incomplete, answer.lacks_series)?;
            }
            Ok(answer)
        });
        let Answered { answer, room } = answer.await.map_err(Failure::from_answer)?;
        if let Err(nova_prometheus_api::Failure {
            unsupported: Some(name),
            ..
        }) = &answer
        {
            self.services.monitor.metrics.count_unsupported(name);
        }
        Ok(json_response(answer?.body, room, self.progress.clone()))
    }
}

impl Measured for Result<nova_prometheus_api::Answer, nova_prometheus_api::Failure> {
    fn answer_bytes(&self) -> usize {
        match self {
            Ok(answer) => answer.body.len(),
            Err(failure) => failure.body().len(),
        }
    }
}
