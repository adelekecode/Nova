//! Reads `PromQL`, the query language of Prometheus, into a tree, and computes it.
//!
//! [`parse`] follows the rules of Prometheus [`PROMETHEUS_VERSION`]. It accepts a part of the language, and
//! refuses everything else with an error that names what is missing and where. It never reads an expression
//! in another way than Prometheus does. `docs/PROMQL.md` lists the part, and `docs/rfcs/0018-promql.md`
//! explains why it was chosen.
//!
//! [`evaluate`] computes a [`Query`], which is such a tree at some [`Steps`], on whatever implements [`Data`].
//!
//! This crate knows neither storage nor HTTP, and the rest of Nova doesn't depend on it.

mod data;
mod error;
mod evaluate;
mod labels;
mod lexer;
mod names;
mod numbers;
mod parser;
mod pattern;
mod query;
mod row;
mod selection;
mod steps;
mod tree;

pub use data::Data;
pub use error::{ParseError, Position, Problem};
pub use evaluate::{Answer, EvaluationError, Series, Side, evaluate};
pub use labels::{Labels, NAME};
pub use lexer::parse_duration;
pub use names::{KNOWN, Kind, Known, PROMETHEUS_VERSION};
pub use parser::{Limits, parse};
pub use pattern::{
    CompiledPattern, MAX_COMPILED_PATTERN_BYTES, MAX_PATTERN_BYTES, MAX_PATTERNS, Pattern,
};
pub use query::{LOOK_BACK_MS, Query, Wanted, WindowWithoutFunction};
pub use selection::CompiledSelector;
pub use steps::{InvalidSteps, MAX_STEPS, Steps};
pub use tree::{
    Aggregation, Condition, Expression, Function, Grouping, Matching, Node, Operator, Selector,
    Test, ValueType,
};
