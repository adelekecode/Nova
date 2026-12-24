//! Why a request has no result.

use std::{fmt, io, sync::Arc};

use nova_protocol::Feature;
use thiserror::Error;

/// Why a request failed.
///
/// [`Error::is_uncertain`] tells whether it may have been carried out anyway.
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// No connection could be opened, or the server closed it and said that it did not read the request.
    #[error("could not connect to Nova at {address}")]
    Connect {
        /// The address from the options.
        address: String,
        /// What went wrong.
        #[source]
        source: Arc<io::Error>,
    },
    /// All connections were in use for too long, so nothing was sent.
    #[error("every connection is in use")]
    Busy,
    /// [`Client::close`](crate::Client::close) was called, so nothing was sent.
    #[error("the client is closed")]
    Closed,
    /// The request can't be written in Nova's protocol, so it was not sent.
    #[error("{0}")]
    Invalid(&'static str),
    /// The request is longer than the server accepts, so it was not sent.
    #[error("the request needs more than {limit} bytes")]
    TooLarge {
        /// The limit that it exceeds.
        limit: usize,
    },
    /// The server answered that it can't carry out the request.
    #[error("{code}: {message}{}", note(.code, .message))]
    Refused {
        /// What is wrong. It stays the same across releases, unlike the message.
        code: String,
        /// The same for people.
        message: String,
    },
    /// The server doesn't know this request, because it is older than this library or was built without a part of Nova.
    #[error("this needs a server with {feature}; this one has version {version}")]
    MissingFeature {
        /// What the server lacks. [`Client::hello`](crate::Client::hello) returns what it has.
        feature: Feature,
        /// The version of Nova that the server has.
        version: String,
    },
    /// The connection was lost before the answer arrived.
    #[error("the connection was lost before the server answered")]
    Lost(#[source] Arc<io::Error>),
    /// Nothing arrived from the server for too long.
    #[error("the server did not answer in time")]
    Timeout,
    /// The answer is not one that Nova gives to this request.
    #[error("the server sent an unexpected answer: {0}")]
    Unexpected(String),
}

/// Codes with which a server refuses a write because it isn't the primary, or can't be sure that it still is.
/// Another server can take over within seconds.
const NOT_PRIMARY: [&str; 3] = ["READ_ONLY", "REPLACED", "NO_MAJORITY"];
/// The code of a primary that can't reach a majority of the voters. It checks that again before it answers, so
/// a write with this answer may have been stored.
const NO_MAJORITY: &str = "NO_MAJORITY";

impl Error {
    /// Whether the server may have carried out the request although there is no confirmation.
    ///
    /// If this is false, the request had no effect. Requests for
    /// [`write_many`](crate::Client::write_many) are the exception, because it can send several.
    #[must_use]
    pub fn is_uncertain(&self) -> bool {
        match self {
            Self::Lost(_) | Self::Timeout | Self::Unexpected(_) => true,
            Self::Refused { code, .. } => code == NO_MAJORITY,
            _ => false,
        }
    }

    /// Whether the server refused this because another one is or may become the primary.
    pub(crate) fn is_not_primary(&self) -> bool {
        matches!(self, Self::Refused { code, .. } if NOT_PRIMARY.contains(&code.as_str()))
    }

    /// Reads an answer that starts with `ERR`.
    pub(crate) fn from_answer(answer: &str) -> Option<Self> {
        let error = answer.strip_prefix("ERR ")?;
        let (code, message) = error.split_once(' ').unwrap_or((error, ""));
        Some(Self::Refused {
            code: code.to_owned(),
            message: message.to_owned(),
        })
    }

    /// An answer can be very long, so only its beginning is kept.
    pub(crate) fn unexpected(answer: &impl fmt::Display) -> Self {
        const MAX_CHARACTERS: usize = 100;
        Self::Unexpected(answer.to_string().chars().take(MAX_CHARACTERS).collect())
    }
}

/// Says what [`Error::is_uncertain`] says, unless the server did already.
fn note(code: &str, message: &str) -> &'static str {
    if code == NO_MAJORITY && !message.contains("may have been") {
        ". It may have been carried out anyway: a write may have been stored"
    } else {
        ""
    }
}
