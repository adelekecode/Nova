//! Reads `PromQL`, the query language of Prometheus, into a tree.
//!
//! [`parse`] follows the rules of Prometheus [`PROMETHEUS_VERSION`]. It accepts a part of the language, and
//! refuses everything else with an error that names what is missing and where. It never reads an expression
//! in another way than Prometheus does. `docs/PROMQL.md` lists the part, and `docs/rfcs/0018-promql.md`
//! explains why it was chosen.
//!
//! This crate knows neither storage nor HTTP, and the rest of Nova doesn't depend on it.

mod error;
mod lexer;
mod names;
mod parser;
mod pattern;
mod tree;

pub use error::{ParseError, Position, Problem};
pub use names::{KNOWN, Kind, Known, PROMETHEUS_VERSION};
pub use parser::{Limits, parse};
pub use pattern::{
    CompiledPattern, MAX_COMPILED_PATTERN_BYTES, MAX_PATTERN_BYTES, MAX_PATTERNS, Pattern,
};
pub use tree::{
    Aggregation, Condition, Expression, Function, Grouping, Matching, Node, Operator, Selector,
    Test, ValueType,
};
