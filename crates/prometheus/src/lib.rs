//! Reads what Prometheus sends to databases that keep its data, which it calls *remote write*.
//!
//! This is version 1.0 of the format. `docs/rfcs/0017-receive-data-from-prometheus.md` explains why Nova reads it
//! like this. A body is read in these steps, so that its memory is known before it is used:
//!
//! 1. [`announced_size`] looks at the first bytes, and [`check_size`] compares them with the length of the body.
//! 2. [`expand`] undoes the compression.
//! 3. [`WriteRequest::read`] checks the whole message without keeping anything of it.
//! 4. [`WriteRequest::series`] reads it again, and hands over one series after the other as Nova's own types.
//!
//! This crate knows neither HTTP nor storage, and the rest of Nova doesn't depend on it.

mod compression;
mod message;
mod refused;
mod series;

use std::fmt;

pub use compression::{SIZE_BYTES, announced_size, check_size, expand, max_compressed};
pub use message::{SeriesList, Totals, WriteRequest};
pub use refused::{Reason, Refused};
pub use series::{Samples, Series};

/// Why a body can't be read at all, so that nothing of it can be stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Malformed(pub &'static str);

impl fmt::Display for Malformed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "the body is malformed: {}", self.0)
    }
}

impl std::error::Error for Malformed {}
