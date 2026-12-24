//! Errors as clients see them: a status, a code that stays the same, and a sentence that says what to do.

use axum::{
    Json,
    extract::{FromRequest, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::de::DeserializeOwned;
use serde_json::json;

pub type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "INVALID_REQUEST", message)
    }

    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "There is nothing here, or it isn't yours.",
        )
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "DATABASE_UNAVAILABLE",
            message,
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = json!({ "error": { "code": self.code, "message": self.message } });
        (self.status, Json(body)).into_response()
    }
}

/// A body in JSON. Unlike with axum's own type, a mistake in it is answered like every other error.
pub struct Body<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> ApiResult<Self> {
        match Json::from_request(request, state).await {
            Ok(Json(body)) => Ok(Self(body)),
            Err(rejection) => {
                let (status, message) = (rejection.status(), rejection.body_text());
                Err(ApiError::new(status, "INVALID_REQUEST", message))
            }
        }
    }
}

/// For failures that aren't the client's fault. The details go to the log only.
fn internal(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "request failed");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL",
        "Something went wrong on our side. Please try again.",
    )
}

impl From<tokio_postgres::Error> for ApiError {
    fn from(error: tokio_postgres::Error) -> Self {
        internal(format!("{error}: {:?}", error.as_db_error()))
    }
}

impl From<deadpool_postgres::PoolError> for ApiError {
    fn from(error: deadpool_postgres::PoolError) -> Self {
        internal(error)
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        internal(format!("{error:#}"))
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        internal(error)
    }
}

impl From<nova_client::Error> for ApiError {
    fn from(error: nova_client::Error) -> Self {
        use nova_client::Error;
        match error {
            Error::Refused { code, message } => Self::refused(&code, &message),
            Error::Invalid(message) => Self::invalid(message),
            Error::TooLarge { .. } => Self::invalid(error.to_string()),
            Error::Connect { .. }
            | Error::Busy
            | Error::Closed
            | Error::Lost(_)
            | Error::Timeout => {
                Self::unavailable("The database didn't answer. Please try again in a moment.")
            }
            _ => internal(error),
        }
    }
}

impl ApiError {
    /// Keeps Nova's own code and message.
    pub fn refused(code: &str, message: &str) -> Self {
        let status = match code {
            "SERIES_LIMIT"
            | "SERIES_MEMORY_LIMIT"
            | "METRIC_SERIES_LIMIT"
            | "LABEL_VALUES_LIMIT"
            | "SCAN_LIMIT"
            | "RESULT_LIMIT"
            | "DEADLINE_EXCEEDED" => StatusCode::UNPROCESSABLE_ENTITY,
            "MEMORY_LIMIT" | "DISK_FULL" | "IO" | "CORRUPT" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::BAD_REQUEST,
        };
        Self::new(status, code, message)
    }
}

impl From<nova_protocol::ParseError> for ApiError {
    fn from(error: nova_protocol::ParseError) -> Self {
        Self::refused(error.code(), &error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_on_series_is_never_called_a_mistake_in_the_request() {
        for code in [
            "SERIES_LIMIT",
            "SERIES_MEMORY_LIMIT",
            "METRIC_SERIES_LIMIT",
            "LABEL_VALUES_LIMIT",
        ] {
            let error = ApiError::refused(code, "too many");
            assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY, "{code}");
            assert_eq!(
                (error.code.as_str(), error.message.as_str()),
                (code, "too many")
            );
        }
    }
}
