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
    broken()
}

fn broken() -> ApiError {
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

/// The status for each code with which Nova refuses what a client asked for. All others mean that something is wrong on
/// our side. With 400 and 422, sending the same again doesn't help.
const STATUSES: [(StatusCode, &[&str]); 3] = [
    (
        StatusCode::BAD_REQUEST,
        &[
            "UNKNOWN_COMMAND",
            "WRONG_ARITY",
            "INVALID_ARGUMENT",
            "INVALID_METRIC",
            "INVALID_LABELS",
            "INVALID_NAME",
            "INVALID_NUMBER",
            "INVALID_RANGE",
            "INVALID_MATCHER",
            "INVALID_REGEX",
            "INVALID_OPERATION",
            "INVALID_LAST",
            "INVALID_BUCKET",
            "INVALID_GROUPING",
            "INVALID_RETENTION",
            "INVALID_ROLLUP",
            "INVALID_TEXT",
            "NOT_IN_ROLLUP",
        ],
    ),
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        &[
            "SERIES_LIMIT",
            "SERIES_MEMORY_LIMIT",
            "METRIC_SERIES_LIMIT",
            "LABEL_VALUES_LIMIT",
            "SCAN_LIMIT",
            "RESULT_LIMIT",
            "COUNT_OVERFLOW",
            "BATCH_TOO_LARGE",
            "MEMORY_LIMIT",
            "DEADLINE_EXCEEDED",
        ],
    ),
    (
        StatusCode::SERVICE_UNAVAILABLE,
        &["MEMORY_SHORT", "DISK_FULL", "IO"],
    ),
];
/// Nova refuses the console itself with these, whose password or rights are wrong.
const NOT_LET_IN: [&str; 4] = ["NOAUTH", "WRONGPASS", "NOPERM", "TOO_MANY_ATTEMPTS"];
/// How Nova ends the message of a question that had no room, if that passes by itself.
const PASSES: &str = "try again later";

/// Whether a database doesn't let the console in, so that nobody reaches it.
pub fn is_not_let_in(code: &str) -> bool {
    NOT_LET_IN.contains(&code)
}

impl ApiError {
    /// What Nova answered to a question. Its code stays, and so does its message, unless only an operator can use that.
    pub fn refused(code: &str, message: &str) -> Self {
        let found = STATUSES.iter().find(|(_, codes)| codes.contains(&code));
        let Some((status, _)) = found else {
            return Self::unexpected(code, message);
        };
        let has_no_room = code == "MEMORY_LIMIT" && message.ends_with(PASSES);
        let status = if has_no_room {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            *status
        };
        let message = match code {
            "SERIES_MEMORY_LIMIT" => {
                "The series of this database and their names fill its memory, so no new series can begin. Points for \
                 those that exist are still stored. Use fewer series, or shorter names."
            }
            "MEMORY_SHORT" => {
                "Our server has little memory left at the moment, so no new series can begin. Points for those that \
                 exist are still stored. Please try again later."
            }
            "UNKNOWN_COMMAND" if message.contains("docs/") => {
                "Nova doesn't have this command. The page \"All commands\" of the documentation lists those that it has."
            }
            // The messages have paths of files.
            "DISK_FULL" => {
                tracing::warn!(code, message, "a database has no room on the disk");
                "The disk of our server is almost full, so nothing can be stored for now. Please try again later."
            }
            "IO" => {
                tracing::warn!(code, message, "a database can't use its files");
                "The database couldn't use its files on our server. Please try again in a moment."
            }
            _ => message,
        };
        Self::new(status, code, message)
    }

    /// The same for a write. Memory that is full of points has room again once they are on disk, which takes seconds.
    pub fn refused_write(error: nova_client::Error) -> Self {
        match error {
            nova_client::Error::Refused { code, .. } if code == "MEMORY_LIMIT" => Self::new(
                StatusCode::SERVICE_UNAVAILABLE,
                &code,
                "The memory of this database is full at the moment. Please send this again a little later. If it stays \
                 like this, use fewer series.",
            ),
            _ => error.into(),
        }
    }

    /// Nobody has looked at what the message of such a code may tell, so it goes to the log only.
    fn unexpected(code: &str, message: &str) -> Self {
        if is_not_let_in(code) {
            tracing::error!(
                code,
                message,
                "a database doesn't let the console in, so nobody reaches it"
            );
        } else {
            tracing::error!(code, message, "Nova refused with an unexpected code");
        }
        broken()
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

    /// Codes of Nova that nobody who asks the console can get, so one would mean that something is wrong here.
    const NOT_FOR_CLIENTS: [&str; 45] = [
        "TLS_NEEDED",
        "INVALID_RULE",
        "PROTOCOL_VERSION",
        "NO_PASSWORD_SET",
        "REPLICATION_OFF",
        "REPLICATION_VERSION",
        "REPLICA_TOO_OLD",
        "FAILOVER_OFF",
        "FAILOVER_ON",
        "WITNESS",
        "NOT_REPLICA",
        "CHANGES_LOST",
        "COPY_INCOMPLETE",
        "INVALID_INPUT",
        "ROLLUP_NAME",
        "SERIES_REFUSED",
        "FORBIDDEN_ORIGIN",
        "UNKNOWN_RULE",
        "UNKNOWN_ROLLUP",
        "TIMEOUT",
        "IDLE_TIMEOUT",
        "REQUEST_TOO_LARGE",
        "SERIES_EXISTS",
        "RULE_LIMIT",
        "NO_BACKUP_DIRECTORY",
        "BACKUP_EXISTS",
        "ROLLUP_EXISTS",
        "ROLLUP_OUTPUT",
        "ROLLUP_FROZEN",
        "TOO_MANY_CONNECTIONS",
        "USER_CONNECTION_LIMIT",
        "DELETION_LIMIT",
        "CHECKPOINT_FAILED",
        "BACKUP_RUNNING",
        "BACKUP_DISK_FULL",
        "BACKUP_FAILED",
        "BACKUP_STOPPED",
        "READ_ONLY",
        "NO_MAJORITY",
        "NOT_PRIMARY",
        "TOO_MANY_REPLICAS",
        "REPLACED",
        "PRIMARY_UNREACHABLE",
        "PROMOTE_FAILED",
        "REPLICA_OF_FAILED",
    ];

    /// Every code that Nova's own HTTP knows.
    fn codes_of_nova() -> Vec<&'static str> {
        let source = include_str!("../../../crates/server/src/http/mod.rs");
        let (_, table) = source.split_once("\nconst STATUSES: ").unwrap();
        let (table, _) = table.split_once("\n];").unwrap();
        table.split('"').skip(1).step_by(2).collect()
    }

    fn refused(code: &str, message: &str) -> (u16, String, String) {
        let error = ApiError::refused(code, message);
        (error.status.as_u16(), error.code, error.message)
    }

    #[test]
    fn every_code_of_nova_has_a_place_here() {
        let of_nova = codes_of_nova();
        assert!(of_nova.len() > 70, "{of_nova:?}");
        let with_status: Vec<_> = STATUSES.iter().flat_map(|(_, codes)| *codes).collect();
        for code in &of_nova {
            let places = with_status.iter().filter(|known| **known == code).count()
                + NOT_LET_IN.iter().filter(|known| *known == code).count()
                + NOT_FOR_CLIENTS
                    .iter()
                    .filter(|known| *known == code)
                    .count();
            assert_eq!(
                places, 1,
                "{code}: if a client can get it, it needs a status in STATUSES and maybe a sentence of its own, and \
                 otherwise it belongs to NOT_FOR_CLIENTS"
            );
        }
        // Nova has no status of its own for this one, because it depends on who asks.
        for code in with_status.into_iter().filter(|code| **code != "IO") {
            assert!(of_nova.contains(code), "Nova doesn't have {code} any more");
        }
        for code in NOT_LET_IN.iter().chain(&NOT_FOR_CLIENTS) {
            assert!(of_nova.contains(code), "Nova doesn't have {code} any more");
        }
    }

    #[test]
    fn what_is_wrong_on_our_side_is_told_to_nobody() {
        for code in ["NEW_CODE", "CORRUPT", "INCOMPLETE"]
            .iter()
            .chain(&NOT_LET_IN)
            .chain(&NOT_FOR_CLIENTS)
        {
            let (status, shown, message) = refused(code, "/data/x/nova.wal is damaged");
            assert_eq!((status, &*shown), (500, "INTERNAL"), "{code}");
            assert!(!message.contains("/data"), "{message}");
        }
    }

    #[test]
    fn a_limit_is_never_called_a_mistake_in_the_request() {
        for code in [
            "SERIES_LIMIT",
            "METRIC_SERIES_LIMIT",
            "LABEL_VALUES_LIMIT",
            "SCAN_LIMIT",
            "COUNT_OVERFLOW",
            "BATCH_TOO_LARGE",
        ] {
            let expected = (422, code.to_owned(), "too many".to_owned());
            assert_eq!(refused(code, "too many"), expected);
        }
    }

    #[test]
    fn full_memory_is_worth_another_try_only_if_it_passes() {
        let too_large = "query needs more than the maximum of 8 bytes of memory";
        let (status, _, message) = refused("MEMORY_LIMIT", too_large);
        assert_eq!((status, &*message), (422, too_large));

        // Nova's own words for the two reasons that pass.
        let source = include_str!("../../../crates/server/src/queries.rs");
        for name in ["NO_ROOM", "STOPPED"] {
            let (_, rest) = source
                .split_once(&format!("pub const {name}: &str ="))
                .unwrap();
            let message = rest.split('"').nth(1).unwrap();
            assert_eq!(refused("MEMORY_LIMIT", message).0, 503, "{message}");
        }

        let full = nova_client::Error::Refused {
            code: "MEMORY_LIMIT".to_owned(),
            message: "the memory limit is reached. Raise max_memory_bytes".to_owned(),
        };
        let error = ApiError::refused_write(full);
        assert_eq!((error.status.as_u16(), &*error.code), (503, "MEMORY_LIMIT"));
        assert!(!error.message.contains("max_"), "{}", error.message);
    }

    #[test]
    fn nobody_is_told_of_settings_and_files_that_only_an_operator_has() {
        let unknown = nova_protocol::ParseError::UnknownCommand(None);
        for (status, code, message) in [
            (
                422,
                "SERIES_MEMORY_LIMIT",
                "Raise max_memory_bytes, or use fewer or shorter labels",
            ),
            (503, "MEMORY_SHORT", "memory is short on this machine/box"),
            (503, "IO", "I/O error on /data/7/nova.wal: denied"),
            (
                503,
                "DISK_FULL",
                "I/O error on /data/7/nova.wal: no space left",
            ),
            (400, "UNKNOWN_COMMAND", &unknown.to_string()),
        ] {
            let (found, shown, told) = refused(code, message);
            assert_eq!((found, &*shown), (status, code));
            for word in ["max_", "/", "docs"] {
                assert!(!told.contains(word), "{told}");
            }
        }
        let how = nova_protocol::ParseError::UnknownCommand(Some("LIST METRICS"));
        assert!(
            refused("UNKNOWN_COMMAND", &how.to_string())
                .2
                .contains("LIST METRICS")
        );
    }
}
