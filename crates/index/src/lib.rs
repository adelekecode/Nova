//! Finds the series that match label conditions without scanning every series.
//!
//! A [`SeriesIndex`] gives every [`SeriesKey`](nova_types::SeriesKey) a
//! [`SeriesId`](nova_types::SeriesId) that never changes, and records which series have each metric name and label
//! value. [`IndexLimits`] bound how many series it accepts. It lives only in memory.
//!
//! ```
//! use nova_index::{IndexLimits, SeriesIndex};
//! use nova_types::{LabelMatcher, LabelSet, MatchKind, MetricName, Selector, SeriesKey};
//!
//! let metric = MetricName::new("cpu.usage")?;
//! let labels = LabelSet::new([("host", "web-01"), ("region", "lagos")])?;
//! let mut index = SeriesIndex::new(IndexLimits::default());
//! let id = index.get_or_create(&SeriesKey::new(metric.clone(), labels))?;
//!
//! let web_servers = LabelMatcher {
//!     name: "host".into(),
//!     kind: MatchKind::Regex,
//!     value: "web-.*".into(),
//! };
//! let selector = Selector { metric, matchers: vec![web_servers] };
//! assert_eq!(index.select(&selector)?, [id]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod discovery;
mod error;
mod index;
mod memory;
mod pattern;
mod postings;
mod select;

pub use discovery::Part;
pub use error::IndexError;
pub use index::{IndexLimits, SeriesIndex};
pub use memory::{key_bytes, most_series_bytes};
pub use pattern::{MAX_COMPILED_PATTERN_BYTES, MAX_PATTERN_BYTES, MAX_PATTERNS};
pub use select::{Matcher, Patterns};
