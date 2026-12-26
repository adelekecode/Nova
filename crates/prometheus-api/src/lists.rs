//! The names and values that programs offer for completion.

use std::{collections::BTreeSet, ops::ControlFlow, sync::Arc};

use nova_engine::key_bytes;
use nova_promql::{Condition, Labels, MAX_PATTERNS, NAME, Node, Selector, Test, parse};
use nova_query::{Execution, QueryError, SystemClock};
use nova_types::{NameKind, SeriesKey};

use crate::{
    Context, Failure,
    json::{write_labels, write_list, write_text},
    parameters::Parameters,
    request::parse_limits,
    selection::with_filters,
};

/// What to list.
#[derive(Clone, Debug)]
pub enum Listed {
    /// The names of labels.
    Labels,
    /// The values of this label.
    Values(String),
    /// Series with all their labels.
    Series,
}

/// A request for a list.
#[derive(Clone, Debug)]
pub struct List {
    listed: Listed,
    /// Only series that fit one of these count, unless there are none.
    matches: Vec<String>,
    limit: Option<usize>,
}

impl List {
    pub fn read(listed: Listed, parameters: &Parameters) -> Result<Self, Failure> {
        // These only have to be right. Prometheus itself calls them approximate, and may list more.
        let (start, end) = (parameters.time("start")?, parameters.time("end")?);
        if let (Some(start), Some(end)) = (start, end)
            && end < start
        {
            return Err(Failure::bad_data("the end is before the start".into()));
        }
        let matches: Vec<_> = parameters.all("match[]").map(str::to_owned).collect();
        if matches.is_empty() && matches!(listed, Listed::Series) {
            return Err(Failure::bad_data("the parameter match[] is missing".into()));
        }
        Ok(Self {
            listed,
            matches,
            limit: parameters.limit()?,
        })
    }
}

/// Writes a list, and returns whether something is missing in it because of a limit.
pub fn answer(list: &List, context: &Context, text: &mut String) -> Result<bool, Failure> {
    let max = context.limits.max_series;
    let limit = list.limit.map_or(max, |limit| limit.min(max));
    let selectors = read_selectors(&list.matches, context)?;
    let label = match &list.listed {
        Listed::Series => return write_series(&selectors, limit, context, text),
        Listed::Labels => None,
        Listed::Values(label) => Some(label.as_str()),
    };
    let names = if selectors.is_empty() {
        stored_names(label, limit, context)?
    } else {
        names_of(&selectors, label, context)?
    };
    write_list(text, names.iter().take(limit), |text, name| {
        write_text(text, name);
    });
    Ok(names.len() > limit)
}

/// Writes the labels of all series that fit.
fn write_series(
    selectors: &[Selector],
    limit: usize,
    context: &Context,
    text: &mut String,
) -> Result<bool, Failure> {
    let mut series: BTreeSet<Arc<SeriesKey>> = BTreeSet::new();
    let mut memory = Memory::new(context);
    visit(selectors, context, |key| {
        if !series.contains(key) {
            memory.hold(key_bytes(key))?;
            series.insert(Arc::clone(key));
        }
        Ok(if series.len() > limit {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })?;
    write_list(text, series.iter().take(limit), |text, key| {
        write_labels(text, &Labels::from(&**key));
    });
    Ok(series.len() > limit)
}

/// Returns the first names of all labels, or values of a label, and one more than the limit if there are more.
fn stored_names(
    label: Option<&str>,
    limit: usize,
    context: &Context,
) -> Result<BTreeSet<String>, Failure> {
    let list = |kind: &NameKind, limit| {
        let Context {
            engine,
            limits,
            cancellation,
            metrics,
            ..
        } = context;
        let found = match metrics {
            // Also those of series that were only created, which takes as long as listing the series.
            Some(metrics) => {
                let listed = match kind {
                    NameKind::Metric => nova_types::Listed::Metrics,
                    NameKind::Label => nova_types::Listed::Labels(None),
                    NameKind::ValueOf(label) => nova_types::Listed::Values {
                        label: label.clone(),
                        selector: None,
                    },
                };
                engine.list_of(&listed, None, limit, limits, cancellation, *metrics)?
            }
            None => engine.stored_names(kind, limit, limits, cancellation)?,
        };
        // One of them can be empty, which means the same as a missing one.
        Ok::<_, Failure>(found.names.into_iter().filter(|name| !name.is_empty()))
    };
    let more = limit.saturating_add(2);
    Ok(match label {
        Some(NAME) => list(&NameKind::Metric, more)?.collect(),
        Some(label) => list(&NameKind::ValueOf(label.to_owned()), more)?.collect(),
        None => {
            let mut names: BTreeSet<_> = list(&NameKind::Label, more)?.collect();
            if list(&NameKind::Metric, 1)?.next().is_some() {
                names.insert(NAME.to_owned());
            }
            names
        }
    })
}

/// Returns the names of the labels of all series that fit, or the values of one of them.
fn names_of(
    selectors: &[Selector],
    label: Option<&str>,
    context: &Context,
) -> Result<BTreeSet<String>, Failure> {
    let mut names = BTreeSet::new();
    let mut memory = Memory::new(context);
    let mut add = |name: &str| -> Result<(), QueryError> {
        if !names.contains(name) {
            memory.hold(name.len() + size_of::<String>())?;
            names.insert(name.to_owned());
        }
        Ok(())
    };
    visit(selectors, context, |key| {
        match label {
            Some(NAME) => add(key.metric.as_str())?,
            Some(label) => {
                let value = key.labels.get(label).filter(|value| !value.is_empty());
                value.map_or(Ok(()), &mut add)?;
            }
            None => {
                add(NAME)?;
                let mut labels = key.labels.iter().filter(|(_, value)| !value.is_empty());
                labels.try_for_each(|(name, _)| add(name))?;
            }
        }
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(names)
}

/// Calls a function for every series that fits one of the selectors, and more than once for those that fit several.
fn visit(
    selectors: &[Selector],
    context: &Context,
    mut found: impl FnMut(&Arc<SeriesKey>) -> Result<ControlFlow<()>, QueryError>,
) -> Result<(), Failure> {
    let execution = Execution::new(context.limits, &SystemClock, context.cancellation);
    let selectors: Vec<_> = selectors.iter().collect();
    Ok(with_filters(&selectors, context.metrics, |filters| {
        let mut filters = filters.iter();
        filters.try_for_each(|filter| {
            let engine = context.engine;
            engine.visit_series(filter, &execution, &mut found)
        })
    })?)
}

/// Counts the memory that a list needs.
struct Memory {
    bytes: u64,
    max_bytes: u64,
}

impl Memory {
    const fn new(context: &Context) -> Self {
        Self {
            bytes: 0,
            max_bytes: context.limits.max_memory_bytes,
        }
    }

    const fn hold(&mut self, bytes: usize) -> Result<(), QueryError> {
        self.bytes += bytes as u64;
        if self.bytes > self.max_bytes {
            return Err(QueryError::MemoryLimit(self.max_bytes));
        }
        Ok(())
    }
}

/// Reads selectors such as `cpu{host="a"}`.
fn read_selectors(matches: &[String], context: &Context) -> Result<Vec<Selector>, Failure> {
    let limits = parse_limits(context);
    let mut patterns = 0;
    let mut selectors = Vec::with_capacity(matches.len());
    for text in matches {
        let Node::Selector(selector) = parse(text, &limits)?.node else {
            let message =
                r#"match[] has to select series, as in cpu{host="a"}, and not compute something"#;
            return Err(Failure::bad_data(message.into()));
        };
        if selector.offset_milliseconds != 0 {
            return Err(Failure::bad_data("match[] can't have an offset".into()));
        }
        patterns += selector
            .conditions
            .iter()
            .filter(|condition| is_costly(condition))
            .count();
        if patterns > MAX_PATTERNS {
            return Err(Failure::bad_data(format!(
                "all match[] together can have at most {MAX_PATTERNS} patterns"
            )));
        }
        selectors.push(selector);
    }
    Ok(selectors)
}

/// Whether values have to be compared with a pattern, which then takes memory.
fn is_costly(condition: &Condition) -> bool {
    match &condition.test {
        Test::Matches(pattern) | Test::DoesNotMatch(pattern) => pattern.values().is_none(),
        Test::Equal(_) | Test::NotEqual(_) => false,
    }
}
