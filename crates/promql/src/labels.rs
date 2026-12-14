use std::fmt::{self, Display, Formatter, Write as _};

use nova_types::SeriesKey;

use crate::{Grouping, Matching, tree::write_text};

/// The label that stands for the name of a metric.
pub const NAME: &str = "__name__";

/// The labels that describe the metric itself. A calculation drops them, because its result isn't that
/// metric any more.
const OF_THE_METRIC: [&str; 3] = [NAME, "__type__", "__unit__"];

/// The labels of a series in an answer, sorted by name. The name of the metric is one of them.
///
/// No value is empty, because an empty one means the same as none at all.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Labels(Vec<(String, String)>);

impl Labels {
    /// The labels of a stored series.
    pub(crate) fn of(series: &SeriesKey) -> Self {
        let mut labels = Vec::with_capacity(series.labels.len() + 1);
        labels.push((NAME.to_owned(), series.metric.as_str().to_owned()));
        // A label could have been stored under the reserved name before it was reserved.
        let others = series.labels.iter();
        let others = others.filter(|(name, value)| *name != NAME && !value.is_empty());
        labels.extend(others.map(|(name, value)| (name.to_owned(), value.to_owned())));
        labels.sort_unstable();
        Self(labels)
    }

    /// The value of a label, or `None` if it is missing.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let found = self
            .0
            .binary_search_by(|(label, _)| label.as_str().cmp(name));
        found.ok().map(|index| self.0[index].1.as_str())
    }

    /// All names with their values, sorted by name.
    #[must_use]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        let labels = self.0.iter();
        labels.map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Estimates how many bytes of memory they take.
    pub(crate) fn bytes(&self) -> u64 {
        let texts = self.0.iter().map(|(name, value)| name.len() + value.len());
        let pairs = self.0.len() * size_of::<(String, String)>();
        (size_of::<Self>() + pairs + texts.sum::<usize>()) as u64
    }

    /// Removes the name of the metric, and what else describes it.
    pub(crate) fn drop_metric(&mut self) {
        self.0.retain(|(label, _)| !is_of_the_metric(label));
    }

    /// The labels of the group that a series belongs to.
    pub(crate) fn group(&self, grouping: &Grouping) -> Self {
        match grouping {
            Grouping::By(names) => self.with(|label| contains(names, label)),
            Grouping::Without(names) => {
                self.with(|label| !contains(names, label) && !is_of_the_metric(label))
            }
        }
    }

    /// The labels that have to be equal on the other side of an operator.
    pub(crate) fn compared(&self, matching: &Matching) -> Self {
        match matching {
            Matching::AllLabels => self.with(|label| !is_of_the_metric(label)),
            Matching::On(names) => self.with(|label| contains(names, label)),
            Matching::Ignoring(names) => {
                self.with(|label| !contains(names, label) && !is_of_the_metric(label))
            }
        }
    }

    /// Leaves only the labels of the result of an operator between two series. The name of the metric has to be
    /// dropped before, if it doesn't stay.
    pub(crate) fn keep_compared(&mut self, matching: &Matching) {
        match matching {
            Matching::AllLabels => (),
            Matching::On(names) => self.0.retain(|(label, _)| contains(names, label)),
            Matching::Ignoring(names) => self.0.retain(|(label, _)| !contains(names, label)),
        }
    }

    fn with(&self, is_kept: impl Fn(&str) -> bool) -> Self {
        let kept = self.0.iter().filter(|(label, _)| is_kept(label));
        Self(kept.cloned().collect())
    }
}

/// Whether two of these series could have the same labels after the name of the metric is dropped.
pub fn can_collide<'a>(mut series: impl Iterator<Item = &'a SeriesKey>) -> bool {
    let Some(first) = series.next() else {
        return false;
    };
    let has_reserved =
        |key: &SeriesKey| key.labels.iter().any(|(label, _)| is_of_the_metric(label));
    has_reserved(first) || series.any(|key| key.metric != first.metric || has_reserved(key))
}

/// Whether a label describes the metric, so that a calculation drops it.
pub fn is_of_the_metric(label: &str) -> bool {
    OF_THE_METRIC.contains(&label)
}

fn contains(names: &[String], label: &str) -> bool {
    names.iter().any(|name| name == label)
}

/// Writes them as in a query, such as `cpu{host="a"}`.
impl Display for Labels {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        let metric = self.get(NAME).filter(|metric| is_plain(metric));
        formatter.write_str(metric.unwrap_or_default())?;
        formatter.write_char('{')?;
        let mut is_first = true;
        for (name, value) in self.iter() {
            if metric.is_some() && name == NAME {
                continue;
            }
            if !is_first {
                formatter.write_str(", ")?;
            }
            is_first = false;
            if is_plain(name) {
                formatter.write_str(name)?;
            } else {
                write_text(formatter, name)?;
            }
            formatter.write_char('=')?;
            write_text(formatter, value)?;
        }
        formatter.write_char('}')
    }
}

/// Whether a name can be written without quotes everywhere.
fn is_plain(name: &str) -> bool {
    let is_letter = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
    name.bytes().next().is_some_and(is_letter)
        && name
            .bytes()
            .all(|byte| is_letter(byte) || byte.is_ascii_digit())
}
