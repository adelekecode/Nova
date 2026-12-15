//! Answers requests as Prometheus does, so that Grafana and other programs for it can use Nova.
//!
//! This is the area `/prometheus/` of RFC 0015, and RFC 0018 describes it. It connects [`nova_promql`], which knows
//! the language, with [`nova_engine`], which has the data. Neither of them knows the other, and no other part of Nova
//! depends on this one, except for the list of paths in the server.
//!
//! It knows nothing about connections. The server checks who may ask, decides when it is the turn of a request, and
//! passes on its path and its parameters. What it gets back is the body of an answer, or a [`Failure`].

mod data;
mod failure;
mod json;
mod lists;
mod parameters;
mod request;
mod selection;
mod time;

pub use failure::Failure;
pub use request::{Answer, Context, Endpoint, Request};
