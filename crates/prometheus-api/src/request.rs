use std::{collections::BTreeSet, time::Duration};

use nova_engine::{Engine, Metrics, Reading};
use nova_promql::{
    Condition, Expression, LOOK_BACK_MS, PROMETHEUS_VERSION, Query, Selector, Steps, evaluate,
    parse,
};
use nova_query::{Cancellation, Execution, Incomplete, Limits, SystemClock, TimeRange};
use nova_types::{MetricName, RESERVED_LABEL, SeriesKey};

use crate::{
    Failure,
    data::EngineData,
    json::{self, write_text},
    lists::{self, List, Listed},
    parameters::Parameters,
    selection::with_filters,
};

/// Something that can be asked for, named by its path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// A query at one time.
    Query,
    /// A query at several times.
    QueryRange,
    /// The names of labels.
    Labels,
    /// The values of a label with this name.
    Values(String),
    /// The labels of series.
    Series,
    /// Which server this is.
    BuildInfo,
    /// Descriptions of metrics, which Nova doesn't have.
    Metadata,
    /// Recording and alerting rules, which Nova doesn't have.
    Rules,
}

impl Endpoint {
    /// Finds out what a path means, without `/prometheus` at its start.
    #[must_use]
    pub fn find(path: &str) -> Option<Self> {
        Some(match path.strip_prefix("/api/v1/")? {
            "query" => Self::Query,
            "query_range" => Self::QueryRange,
            "labels" => Self::Labels,
            "series" => Self::Series,
            "status/buildinfo" => Self::BuildInfo,
            "metadata" => Self::Metadata,
            "rules" => Self::Rules,
            path => {
                let name = path.strip_prefix("label/")?.strip_suffix("/values")?;
                let name = decode_path(name).filter(|name| !name.is_empty())?;
                Self::Values(unescape(&name).unwrap_or(name))
            }
        })
    }

    /// The methods that can be used, separated by commas.
    #[must_use]
    pub const fn methods(&self) -> &'static str {
        match self {
            Self::Query | Self::QueryRange | Self::Labels | Self::Series => "GET, POST",
            Self::Values(_) | Self::BuildInfo | Self::Metadata | Self::Rules => "GET",
        }
    }

    /// Whether this computes something, and doesn't only list what there is.
    #[must_use]
    pub const fn is_query(&self) -> bool {
        matches!(self, Self::Query | Self::QueryRange)
    }
}

/// What a request may use.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    /// Where the data is.
    pub engine: &'a Engine,
    /// What a query may use. A request can ask for less time.
    pub limits: &'a Limits,
    /// Stops the work if nobody waits for it any more.
    pub cancellation: &'a Cancellation,
    /// The longest text of a query.
    pub max_text_bytes: usize,
    /// The only metrics whose series the request may find, if there is a limit. Others are as if they weren't there.
    pub metrics: Option<Metrics<'a>>,
}

/// An answer without problems.
#[derive(Clone, Debug)]
pub struct Answer {
    /// The body, as JSON.
    pub body: String,
    /// How many points were read for it.
    pub points_scanned: u64,
    /// Points that could be in the answer, but can't be read. Its warnings name them.
    pub incomplete: Vec<Incomplete>,
    /// Whether series may be missing too, since a segment that had them can't be read, and nobody knows which ones they
    /// were. Where the metric is known, `incomplete` has it instead.
    pub lacks_series: bool,
}

/// A request with parameters that were checked. The text of a query isn't, because that can take longer.
#[derive(Clone, Debug)]
pub struct Request {
    work: Work,
    timeout: Option<Duration>,
}

#[derive(Clone, Debug)]
enum Work {
    Compute {
        text: String,
        steps: Steps,
        is_range: bool,
        look_back_ms: i64,
        limit: usize,
    },
    List(List),
    /// An answer that is always the same.
    Constant(String),
}

impl Request {
    /// Reads the parameters of a request that arrived at `now`, in milliseconds since 1970. Those of a form come
    /// before those of the address.
    ///
    /// # Errors
    ///
    /// Returns an error if one is missing or malformed. Those that aren't known are ignored, as in Prometheus.
    pub fn read(
        endpoint: Endpoint,
        parameters: &[(String, String)],
        now: i64,
    ) -> Result<Self, Failure> {
        let parameters = Parameters(parameters);
        let timeout = parameters.duration("timeout")?;
        let timeout = timeout.map(|timeout| Duration::from_millis(timeout.unsigned_abs()));
        let is_query = endpoint.is_query();
        let work = match endpoint {
            Endpoint::Query => {
                let steps = Steps::at(parameters.time("time")?.unwrap_or(now));
                compute(&parameters, steps, false)?
            }
            Endpoint::QueryRange => {
                let (start, end) = (
                    parameters.required_time("start")?,
                    parameters.required_time("end")?,
                );
                let step = parameters.duration("step")?;
                let step =
                    step.ok_or_else(|| Failure::bad_data("the parameter step is missing".into()))?;
                let steps = Steps::range(start, end, step);
                let steps = steps.map_err(|error| Failure::bad_data(error.to_string()))?;
                compute(&parameters, steps, true)?
            }
            Endpoint::Labels => Work::List(List::read(Listed::Labels, &parameters)?),
            Endpoint::Values(label) => Work::List(List::read(Listed::Values(label), &parameters)?),
            Endpoint::Series => Work::List(List::read(Listed::Series, &parameters)?),
            Endpoint::BuildInfo => Work::Constant(build_info()),
            Endpoint::Metadata => Work::Constant("{}".to_owned()),
            Endpoint::Rules => Work::Constant(r#"{"groups":[]}"#.to_owned()),
        };
        Ok(Self {
            work,
            // Only queries have one.
            timeout: timeout.filter(|_| is_query),
        })
    }

    /// How long the client wants to wait at most.
    #[must_use]
    pub const fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    /// Finds the answer. This can take as long as the limits allow.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is wrong or not supported, the data can't be read, or a limit is exceeded. There
    /// is no partial answer.
    pub fn answer(&self, context: &Context) -> Result<Answer, Failure> {
        let mut body = json::START.to_owned();
        let mut points_scanned = 0;
        let mut warnings = Vec::new();
        let mut incomplete = Vec::new();
        let mut lacks_series = false;
        let is_truncated = match &self.work {
            Work::Constant(data) => {
                body.push_str(data);
                false
            }
            Work::List(list) => lists::answer(list, context, &mut body)?,
            Work::Compute {
                text,
                steps,
                is_range,
                look_back_ms,
                limit,
            } => {
                let limits = parse_limits(context);
                let expression = parse(text, &limits)?;
                let found = run(&expression, *steps, *look_back_ms, context)?;
                let answer = found.answer;
                warnings = found.warnings;
                points_scanned = found.points_scanned;
                incomplete = found.incomplete;
                lacks_series = found.lacks_series;
                if *is_range {
                    json::write_range(&mut body, &answer, *limit, steps);
                } else {
                    json::write_instant(&mut body, &answer, *limit, steps.first());
                }
                matches!(&answer, nova_promql::Answer::Series(series) if series.len() > *limit)
            }
        };
        json::finish(&mut body, is_truncated, warnings, &incomplete, lacks_series);
        Ok(Answer {
            body,
            points_scanned,
            incomplete,
            lacks_series,
        })
    }
}

/// How large the text of a query or of a selector can be.
pub fn parse_limits(context: &Context) -> nova_promql::Limits {
    nova_promql::Limits {
        text_bytes: context.max_text_bytes,
        ..nova_promql::Limits::default()
    }
}

fn compute(parameters: &Parameters, steps: Steps, is_range: bool) -> Result<Work, Failure> {
    Ok(Work::Compute {
        text: parameters.get("query").unwrap_or_default().to_owned(),
        steps,
        is_range,
        look_back_ms: parameters
            .duration("lookback_delta")?
            .unwrap_or(LOOK_BACK_MS),
        limit: parameters.limit()?.unwrap_or(usize::MAX),
    })
}

/// What the engine found for a query.
struct Found {
    answer: nova_promql::Answer,
    points_scanned: u64,
    warnings: Vec<String>,
    incomplete: Vec<Incomplete>,
    lacks_series: bool,
}

/// Says where the values of rollups are that selectors name. Only `QUERY` reads a rollup by its name, so such a
/// selector finds nothing, as one does in Prometheus with a name that doesn't exist. With `metrics`, it says nothing of
/// the others.
fn warn_of_rollups(
    selectors: &[&Selector],
    engine: &Engine,
    metrics: Option<Metrics<'_>>,
) -> Vec<String> {
    let allowed = |name: &str| metrics.is_none_or(|metrics| metrics(name));
    let conditions = selectors.iter().flat_map(|selector| &selector.conditions);
    let names = conditions.filter(|condition| condition.is_of_metric());
    let names: BTreeSet<&str> = names.filter_map(Condition::values).flatten().collect();
    let warnings = names
        .into_iter()
        .filter(|name| allowed(name))
        .filter_map(|name| {
            let metrics = engine.metrics_of_rollup(name);
            let metrics = metrics.iter().map(MetricName::as_str);
            let metrics: Vec<_> = metrics.filter(|metric| allowed(metric)).collect();
            (!metrics.is_empty()).then(|| {
                format!(
                    "{name} is a rollup, which PromQL can't read by its name. Its values are in {}",
                    metrics.join(", ")
                )
            })
        });
    warnings.collect()
}

fn run(
    expression: &Expression,
    steps: Steps,
    look_back_ms: i64,
    context: &Context,
) -> Result<Found, Failure> {
    let query = Query::new(expression, steps, look_back_ms)?;
    let mut execution = Execution::new(context.limits, &SystemClock, context.cancellation);
    let selectors: Vec<_> = query
        .wanted()
        .iter()
        .map(|wanted| wanted.selector)
        .collect();
    let snapshot = with_filters(&selectors, context.metrics, |filters| {
        let readings = filters.iter().zip(query.wanted()).map(|(filter, wanted)| {
            Ok(Reading {
                filter: *filter,
                range: TimeRange::new(wanted.start, wanted.end)?,
            })
        });
        let readings: Vec<_> = readings.collect::<Result<_, nova_query::QueryError>>()?;
        context.engine.snapshot(&readings, &mut execution)
    })?;
    for selector in 0..selectors.len() {
        let mut series = snapshot.series(selector).iter();
        if let Some(series) = series.find(|series| has_reserved_label(series)) {
            return Err(Failure::execution(format!(
                "the series {series} has a label named {RESERVED_LABEL}, which is the name of the metric in PromQL"
            )));
        }
    }
    let reader = snapshot.reader();
    let answer = evaluate(
        &query,
        &mut EngineData::new(&snapshot, &reader, &mut execution),
    )?;
    Ok(Found {
        answer,
        points_scanned: execution.explain().points_scanned,
        warnings: warn_of_rollups(&selectors, context.engine, context.metrics),
        incomplete: execution.incomplete().to_vec(),
        lacks_series: snapshot.lacks_series(),
    })
}

/// Whether a series was stored before this name was reserved.
fn has_reserved_label(series: &SeriesKey) -> bool {
    series.labels.get(RESERVED_LABEL).is_some()
}

/// Says that this is Nova, and whose rules it follows. Programs decide by the version what they can send.
///
/// There must be no field `features`. Grafana would take that for the sign of another server.
fn build_info() -> String {
    let mut text = format!(r#"{{"version":"{PROMETHEUS_VERSION}","revision":"#);
    write_text(&mut text, concat!("Nova ", env!("CARGO_PKG_VERSION")));
    text.push_str(r#","branch":"","buildUser":"","buildDate":"","goVersion":""}"#);
    text
}

/// Reads a part of a path, in which some characters are written as `%` and two digits.
fn decode_path(text: &str) -> Option<String> {
    let mut parts = text.split('%');
    let mut bytes = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let (code, rest) = part.split_at_checked(2)?;
        if !code.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(code, 16).ok()?);
        bytes.extend(rest.as_bytes());
    }
    String::from_utf8(bytes).ok()
}

/// Reads a name that a client wrote with letters, digits, and `_` only, because not all servers understand others.
/// It starts with `U__`. After that, `__` stands for `_`, and `_2e_` for the character with this number.
///
/// Returns `None` if it isn't written like this, and then means itself.
fn unescape(name: &str) -> Option<String> {
    let mut rest = name.strip_prefix("U__")?;
    let mut read = String::with_capacity(rest.len());
    while let Some((before, after)) = rest.split_once('_') {
        read.push_str(before);
        let (code, after) = after.split_once('_')?;
        if code.is_empty() {
            read.push('_');
        } else {
            let is_code = code.len() <= 6 && code.bytes().all(|byte| byte.is_ascii_hexdigit());
            let number = u32::from_str_radix(is_code.then_some(code)?, 16).ok()?;
            read.push(char::from_u32(number)?);
        }
        rest = after;
    }
    read.push_str(rest);
    Some(read)
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, unescape};

    #[test]
    fn paths_are_found() {
        for (path, expected) in [
            ("/api/v1/query", Some(Endpoint::Query)),
            ("/api/v1/query_range", Some(Endpoint::QueryRange)),
            ("/api/v1/status/buildinfo", Some(Endpoint::BuildInfo)),
            (
                "/api/v1/label/job/values",
                Some(Endpoint::Values("job".into())),
            ),
            (
                "/api/v1/label/a%2eb%C3%A9/values",
                Some(Endpoint::Values("a.bé".into())),
            ),
            (
                "/api/v1/label/a+b/values",
                Some(Endpoint::Values("a+b".into())),
            ),
            (
                "/api/v1/label/U__a_2e_b/values",
                Some(Endpoint::Values("a.b".into())),
            ),
            ("/api/v1/label//values", None),
            ("/api/v1/label/a%2/values", None),
            ("/api/v1/label/a%+1/values", None),
            ("/api/v1/label/%ff/values", None),
            ("/api/v1/label/a%é/values", None),
            ("/api/v1/label/job", None),
            ("/api/v1/query/", None),
            ("/api/v1/", None),
            ("/api/v2/query", None),
            ("", None),
        ] {
            assert_eq!(Endpoint::find(path), expected, "{path}");
        }
    }

    #[test]
    fn names_can_be_escaped() {
        for (name, expected) in [
            ("U__a_2e_b", Some("a.b")),
            ("U__a__b", Some("a_b")),
            ("U___1F600_", Some("😀")),
            ("U__", Some("")),
            ("U__a_2e", None),
            ("U__a_", None),
            ("U__a_xy_", None),
            ("U__a_d800_", None),
            ("U__a_0000041_", None),
            ("a__b", None),
        ] {
            assert_eq!(unescape(name).as_deref(), expected, "{name}");
        }
    }
}
