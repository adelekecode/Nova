use nova_types::SeriesKey;

use crate::{
    CompiledPattern, Condition, Selector, Test,
    labels::{Labels, NAME},
};

/// A [`Selector`] that is ready to be compared with many series.
#[derive(Debug)]
pub struct CompiledSelector<'a>(Vec<Compiled<'a>>);

#[derive(Debug)]
struct Compiled<'a> {
    label: &'a str,
    test: CompiledTest<'a>,
    /// The result that the test must have.
    expected: bool,
}

#[derive(Debug)]
enum CompiledTest<'a> {
    Equals(&'a str),
    Matches(CompiledPattern<'a>),
}

impl Selector {
    /// Prepares the selector for comparing it with series.
    #[must_use]
    pub fn compile(&self) -> CompiledSelector<'_> {
        let conditions = self.conditions.iter().map(|Condition { label, test }| {
            let (test, expected) = match test {
                Test::Equal(value) => (CompiledTest::Equals(value), true),
                Test::NotEqual(value) => (CompiledTest::Equals(value), false),
                Test::Matches(pattern) => (CompiledTest::Matches(pattern.compile()), true),
                Test::DoesNotMatch(pattern) => (CompiledTest::Matches(pattern.compile()), false),
            };
            Compiled {
                label,
                test,
                expected,
            }
        });
        CompiledSelector(conditions.collect())
    }
}

impl Condition {
    /// The only values that the label can have, if there is a list of them and the label can't be missing.
    ///
    /// Series with one of them can be looked up in an index. `None` means that they have to be compared.
    #[must_use]
    pub fn values(&self) -> Option<Vec<&str>> {
        let values = match &self.test {
            Test::Equal(value) => vec![value.as_str()],
            Test::Matches(pattern) => pattern.values()?.iter().map(AsRef::as_ref).collect(),
            Test::NotEqual(_) | Test::DoesNotMatch(_) => return None,
        };
        // A missing label has an empty value.
        (!values.contains(&"")).then_some(values)
    }

    /// Whether this is about the name of the metric.
    #[must_use]
    pub fn is_of_metric(&self) -> bool {
        self.label == NAME
    }
}

impl CompiledSelector<'_> {
    /// Whether a series fits.
    #[must_use]
    pub fn matches(&self, series: &SeriesKey) -> bool {
        self.0.iter().all(|condition| {
            let value = if condition.label == NAME {
                series.metric.as_str()
            } else {
                series.labels.get(condition.label).unwrap_or_default()
            };
            condition.matches(value)
        })
    }

    /// Whether a metric can have series that fit, going by its name.
    #[must_use]
    pub fn matches_metric(&self, name: &str) -> bool {
        let mut of_metric = self.0.iter().filter(|condition| condition.label == NAME);
        of_metric.all(|condition| condition.matches(name))
    }
}

impl Compiled<'_> {
    fn matches(&self, value: &str) -> bool {
        let found = match &self.test {
            CompiledTest::Equals(expected) => value == *expected,
            CompiledTest::Matches(pattern) => pattern.matches(value),
        };
        found == self.expected
    }
}

impl From<&SeriesKey> for Labels {
    fn from(series: &SeriesKey) -> Self {
        Self::of(series)
    }
}
