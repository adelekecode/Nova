//! Plans and runs time-series queries, independently of wire protocols and storage.
//!
//! A [`Query`] describes what to compute, a [`Source`] provides stored data, and [`execute`] runs
//! one against the other within [`Limits`]. The exact meaning of every query is documented in
//! `docs/rfcs/0002-query-semantics.md`.

mod aggregate;
mod bucket;
mod budget;
mod error;
mod execute;
mod explain;
mod memory;
mod merge;
mod plan;
mod points;
mod query;
mod rollup;
mod runs;
mod source;
mod summarize;
mod within;

pub use budget::{Cancellation, Clock, Incomplete, Limits, SystemClock};
pub use error::{QueryError, SourceError};
pub use execute::{Execution, QueryResult, SeriesResult, execute};
pub use explain::Explain;
pub use memory::{WithChunk, WithPoints, WithSeries};
pub use points::SeriesPoints;
pub use query::{Aggregation, Function, Operation, Query, Selection, TimeRange};
pub use rollup::RollupRead;
pub use runs::Runs;
pub use source::{ChunkInfo, Columns, Contents, Source, Statistics};
pub use summarize::{PeriodSummary, SeriesSummaries, Summaries};
pub use within::without;
