//! Series identity: a metric name plus a canonical set of labels.

use std::{fmt, str::FromStr};

use crate::{InvalidMetricName, MetricName};

/// Maximum accepted label-name length, in bytes.
pub const MAX_LABEL_NAME_BYTES: usize = 64;
/// Maximum accepted label-value length, in bytes.
pub const MAX_LABEL_VALUE_BYTES: usize = 255;
/// Maximum number of labels on one series.
pub const MAX_LABELS: usize = 32;

/// Identifies a series inside one database. Identifiers are never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SeriesId(pub u64);

/// Why a set of labels was rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidLabels {
    /// A name is empty, too long, or not of the form `[A-Za-z_][A-Za-z0-9_]*`.
    Name,
    /// A value is empty, too long, or contains control characters.
    Value,
    /// The same name appears more than once.
    Duplicate,
    /// There are more than [`MAX_LABELS`] labels.
    TooMany,
}

impl fmt::Display for InvalidLabels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Name => "invalid label name",
            Self::Value => "invalid label value",
            Self::Duplicate => "duplicate label name",
            Self::TooMany => "too many labels",
        })
    }
}

impl std::error::Error for InvalidLabels {}

/// An immutable set of validated labels, sorted by name.
///
/// Two sets with the same labels are equal whatever order they were given in.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LabelSet(Box<[(String, String)]>);

impl LabelSet {
    /// Validates and sorts labels.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLabels`] when a label is invalid or repeated, or there are too many.
    pub fn new<N: Into<String>, V: Into<String>>(
        labels: impl IntoIterator<Item = (N, V)>,
    ) -> Result<Self, InvalidLabels> {
        let mut sorted = Vec::new();
        for (name, value) in labels {
            if sorted.len() == MAX_LABELS {
                return Err(InvalidLabels::TooMany);
            }
            let (name, value) = (name.into(), value.into());
            if !is_valid_label_name(&name) {
                return Err(InvalidLabels::Name);
            }
            if value.is_empty()
                || value.len() > MAX_LABEL_VALUE_BYTES
                || value.chars().any(char::is_control)
            {
                return Err(InvalidLabels::Value);
            }
            sorted.push((name, value));
        }
        sorted.sort_unstable();
        if sorted.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(InvalidLabels::Duplicate);
        }
        Ok(Self(sorted.into_boxed_slice()))
    }

    /// Returns the value of a label.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(name))
            .ok()
            .map(|index| self.0[index].1.as_str())
    }

    /// Returns the labels in ascending name order.
    #[must_use]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, &str)> {
        self.0
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// Returns the number of labels.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether there are no labels.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Returns whether a string can name a label.
#[must_use]
pub fn is_valid_label_name(name: &str) -> bool {
    name.len() <= MAX_LABEL_NAME_BYTES
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// What distinguishes one series from another.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SeriesKey {
    /// The metric name.
    pub metric: MetricName,
    /// The labels, which may be empty.
    pub labels: LabelSet,
}

impl SeriesKey {
    /// Creates a key.
    #[must_use]
    pub const fn new(metric: MetricName, labels: LabelSet) -> Self {
        Self { metric, labels }
    }
}

impl From<MetricName> for SeriesKey {
    fn from(metric: MetricName) -> Self {
        Self::new(metric, LabelSet::default())
    }
}

/// Why text does not name a series.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidSeries {
    /// The metric name is invalid.
    Metric(InvalidMetricName),
    /// The labels are not written as `{name="value",...}`.
    Syntax,
    /// The labels are written correctly but are not valid.
    Labels(InvalidLabels),
}

impl fmt::Display for InvalidSeries {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metric(error) => error.fmt(formatter),
            Self::Syntax => formatter.write_str(r#"labels must be written as {name="value",...}"#),
            Self::Labels(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for InvalidSeries {}

/// Parses the format that [`SeriesKey`] displays as. Labels can be in any order, and whitespace is
/// allowed around names, `=`, and quoted values.
impl FromStr for SeriesKey {
    type Err = InvalidSeries;

    fn from_str(text: &str) -> Result<Self, InvalidSeries> {
        let (metric, labels) = match text.split_once('{') {
            Some((metric, labels)) => (metric, parse_labels(labels)?),
            None => (text, LabelSet::default()),
        };
        let metric = MetricName::new(metric).map_err(InvalidSeries::Metric)?;
        Ok(Self::new(metric, labels))
    }
}

/// Parses everything after the opening brace.
fn parse_labels(text: &str) -> Result<LabelSet, InvalidSeries> {
    let mut rest = text.trim_start();
    let mut labels = Vec::new();
    if let Some(after) = rest.strip_prefix('}') {
        rest = after;
    } else {
        loop {
            let (name, after) = rest.split_once('=').ok_or(InvalidSeries::Syntax)?;
            let quoted = after
                .trim_start()
                .strip_prefix('"')
                .ok_or(InvalidSeries::Syntax)?;
            let (value, after) = parse_value(quoted)?;
            labels.push((name.trim(), value));
            let after = after.trim_start();
            if let Some(after) = after.strip_prefix(',') {
                rest = after;
            } else {
                rest = after.strip_prefix('}').ok_or(InvalidSeries::Syntax)?;
                break;
            }
        }
    }
    if !rest.is_empty() {
        return Err(InvalidSeries::Syntax);
    }
    LabelSet::new(labels).map_err(InvalidSeries::Labels)
}

/// Parses a value up to its closing quote, and returns it with the text after the quote.
fn parse_value(text: &str) -> Result<(String, &str), InvalidSeries> {
    let mut value = String::new();
    let mut characters = text.chars();
    loop {
        match characters.next().ok_or(InvalidSeries::Syntax)? {
            '"' => return Ok((value, characters.as_str())),
            '\\' => match characters.next() {
                Some(escaped @ ('"' | '\\')) => value.push(escaped),
                _ => return Err(InvalidSeries::Syntax),
            },
            character => value.push(character),
        }
    }
}

/// Formats as `metric{name="value",...}`, escaping `"` and `\` in values. The braces are left out
/// when there are no labels.
impl fmt::Display for SeriesKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.metric)?;
        if self.labels.is_empty() {
            return Ok(());
        }
        for (index, (name, value)) in self.labels.iter().enumerate() {
            let separator = if index == 0 { '{' } else { ',' };
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            write!(formatter, "{separator}{name}=\"{value}\"")?;
        }
        formatter.write_str("}")
    }
}

/// How a label matcher compares values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchKind {
    /// The label equals the value.
    Equal,
    /// The label is missing or differs from the value.
    NotEqual,
    /// The label's whole value matches the regular expression.
    Regex,
    /// The label is missing, or its whole value does not match the regular expression.
    NotRegex,
    /// The label exists. The value is ignored.
    Exists,
    /// The label does not exist. The value is ignored.
    Missing,
}

/// A condition on one label, as written by a client. Regular expressions are not yet compiled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabelMatcher {
    /// The label name.
    pub name: String,
    /// The comparison.
    pub kind: MatchKind,
    /// The value or regular expression to compare with.
    pub value: String,
}

/// Selects the series of one metric that satisfy every matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selector {
    /// The metric name.
    pub metric: MetricName,
    /// Conditions that must all hold.
    pub matchers: Vec<LabelMatcher>,
}

#[cfg(test)]
mod tests {
    use super::{InvalidLabels, InvalidSeries, LabelSet, MAX_LABELS, SeriesKey};
    use crate::MetricName;

    #[test]
    fn label_order_does_not_affect_identity() {
        let first = LabelSet::new([("region", "lagos"), ("host", "web-01")]).unwrap();
        let second = LabelSet::new([("host", "web-01"), ("region", "lagos")]).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.get("host"), Some("web-01"));
        assert_eq!(first.get("rack"), None);
    }

    #[test]
    fn rejects_invalid_labels() {
        let error = |labels: &[(&str, &str)]| LabelSet::new(labels.iter().copied()).unwrap_err();
        assert_eq!(error(&[("1host", "a")]), InvalidLabels::Name);
        assert_eq!(error(&[("", "a")]), InvalidLabels::Name);
        assert_eq!(error(&[("host", "")]), InvalidLabels::Value);
        assert_eq!(error(&[("host", "a\nb")]), InvalidLabels::Value);
        assert_eq!(
            error(&[("host", "a"), ("host", "b")]),
            InvalidLabels::Duplicate
        );
        let many = (0..=MAX_LABELS).map(|index| (format!("l{index}"), "v"));
        assert_eq!(LabelSet::new(many).unwrap_err(), InvalidLabels::TooMany);
    }

    #[test]
    fn parses_what_it_displays() {
        for text in [
            "cpu",
            r#"cpu{host="a b, c=d}{",region="Lagos é"}"#,
            r#"cpu{a="say \"hi\" \\"}"#,
        ] {
            assert_eq!(text.parse::<SeriesKey>().unwrap().to_string(), text);
        }
        let spaced = r#"cpu{ b = "2" , a="1" }"#.parse::<SeriesKey>().unwrap();
        assert_eq!(spaced.to_string(), r#"cpu{a="1",b="2"}"#);
        assert_eq!("cpu{}".parse::<SeriesKey>().unwrap().to_string(), "cpu");
    }

    #[test]
    fn rejects_malformed_series() {
        let error = |text: &str| text.parse::<SeriesKey>().unwrap_err();
        for text in [
            "cpu{",
            "cpu{host}",
            "cpu{host=a}",
            r#"cpu{host="a"#,
            r#"cpu{host="a""#,
            r#"cpu{host="a",}"#,
            r#"cpu{,host="a"}"#,
            r#"cpu{host="a" b="c"}"#,
            r#"cpu{host="a"}x"#,
            r#"cpu{host="\n"}"#,
            "cpu{}}",
        ] {
            assert!(
                matches!(
                    error(text),
                    InvalidSeries::Syntax | InvalidSeries::Labels(InvalidLabels::Name)
                ),
                "{text}"
            );
        }
        assert!(matches!(error("bad/name"), InvalidSeries::Metric(_)));
        assert!(matches!(error(r#"{a="1"}"#), InvalidSeries::Metric(_)));
        assert_eq!(
            error(r#"cpu{a="1",a="2"}"#),
            InvalidSeries::Labels(InvalidLabels::Duplicate)
        );
    }

    #[test]
    fn keys_display_canonically() {
        let metric = MetricName::new("cpu.usage").unwrap();
        assert_eq!(SeriesKey::from(metric.clone()).to_string(), "cpu.usage");
        let labels = LabelSet::new([("b", r#"say "hi" \"#), ("a", "1")]).unwrap();
        assert_eq!(
            SeriesKey::new(metric, labels).to_string(),
            r#"cpu.usage{a="1",b="say \"hi\" \\"}"#
        );
    }
}
