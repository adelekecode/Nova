use nova_engine::text_for_clients;
use nova_promql::{EvaluationError, ParseError, WindowWithoutFunction};
use nova_query::QueryError;

use crate::json::write_text;

/// Why a request has no answer.
///
/// Grafana only reads the text if the status is 400, 422, or 503. For others, it shows the start of the body as it is.
/// So queries have one of these, unless the data can't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The status in HTTP.
    pub status: u16,
    /// Nova's own code, if there is one.
    pub code: Option<&'static str>,
    /// What is wrong, for people.
    pub message: String,
    /// What Nova would have to support for this query. It is from a fixed list.
    pub unsupported: Option<&'static str>,
}

impl Failure {
    /// Something that the server refused for all protocols, such as a wrong password.
    #[must_use]
    pub const fn new(status: u16, code: &'static str, message: String) -> Self {
        Self {
            status: match status {
                // The text of the query is too long, or it is compressed.
                413 | 415 => 400,
                status => status,
            },
            code: Some(code),
            message,
            unsupported: None,
        }
    }

    /// A request that has to be changed.
    pub(crate) const fn bad_data(message: String) -> Self {
        Self {
            status: 400,
            code: None,
            message,
            unsupported: None,
        }
    }

    /// Something that the data or the limits don't allow.
    pub(crate) fn execution(message: String) -> Self {
        Self {
            status: 422,
            ..Self::bad_data(message)
        }
    }

    /// What Prometheus calls such an error.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match (self.status, self.code) {
            (404, _) => "not_found",
            (422, _) => "execution",
            (503, Some("DEADLINE_EXCEEDED")) => "timeout",
            (503, _) => "unavailable",
            (500.., _) => "internal",
            _ => "bad_data",
        }
    }

    /// Returns the body of the answer, as JSON.
    #[must_use]
    pub fn body(&self) -> String {
        let mut text = format!(
            r#"{{"status":"error","errorType":"{}","error":"#,
            self.kind()
        );
        let code = self.code.map(|code| format!("{code} "));
        let code = code.as_deref().unwrap_or_default();
        write_text(&mut text, &format!("{code}{}", self.message));
        text.push_str("}\n");
        text
    }
}

impl From<ParseError> for Failure {
    fn from(error: ParseError) -> Self {
        Self {
            unsupported: error.unsupported().map(|known| known.name),
            ..Self::bad_data(error.to_string())
        }
    }
}

impl From<WindowWithoutFunction> for Failure {
    fn from(error: WindowWithoutFunction) -> Self {
        Self::bad_data(error.to_string())
    }
}

impl From<QueryError> for Failure {
    fn from(error: QueryError) -> Self {
        let status = match &error {
            QueryError::SeriesLimit(_)
            | QueryError::ScanLimit(_)
            | QueryError::ResultLimit(_)
            | QueryError::MemoryLimit(_)
            | QueryError::CountOverflow => 422,
            QueryError::DeadlineExceeded(_) | QueryError::Cancelled => 503,
            // The data can't be read. All others are about queries in Nova's own language.
            _ => 500,
        };
        Self::new(status, error.code(), text_for_clients(&error))
    }
}

impl From<EvaluationError<QueryError>> for Failure {
    fn from(error: EvaluationError<QueryError>) -> Self {
        match error {
            EvaluationError::Data(error) => error.into(),
            error => Self::execution(error.to_string()),
        }
    }
}
