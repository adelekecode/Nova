//! Series identity: a metric name plus a canonical set of labels.

use std::{
    borrow::Cow,
    collections::HashMap,
    fmt,
    hash::{BuildHasherDefault, Hasher},
    str::FromStr,
    sync::Arc,
};

use crate::{InvalidMetricName, MetricName};

/// Maximum accepted label-name length, in bytes.
pub const MAX_LABEL_NAME_BYTES: usize = 64;
/// Maximum accepted label-value length, in bytes.
pub const MAX_LABEL_VALUE_BYTES: usize = 255;
/// Maximum number of labels on one series.
pub const MAX_LABELS: usize = 32;
/// The label that stands for the metric name in Prometheus, so new points can't have it. Databases from before
/// this rule can, so only writes are checked.
pub const RESERVED_LABEL: &str = "__name__";

/// Most bytes that the names and values of one series may have together when a client writes it, with
/// [`STORED_LABEL_BYTES`] more for each label.
///
/// Nothing accepts that much yet. The limits above are still the ones that apply.
pub const MAX_WRITTEN_SERIES_BYTES: usize = 12_288;
/// How much longer Nova itself may make the names of a series, as in `cpu:1m:count` for a summary of `cpu`.
pub const ADDED_SERIES_BYTES: usize = 512;
/// Most bytes that the names and values of one series can have together in a file, counted like
/// [`MAX_WRITTEN_SERIES_BYTES`]. Everything that reads has to accept this much. See [`SeriesKey::from_stored`].
pub const MAX_STORED_SERIES_BYTES: usize = MAX_WRITTEN_SERIES_BYTES + ADDED_SERIES_BYTES;
/// Most labels that one series can have in a file.
pub const MAX_STORED_LABELS: usize = 256;
/// What each label counts in addition to its name and value, for the `=` and `,` around them.
pub const STORED_LABEL_BYTES: usize = 2;

/// Identifies a series inside one database. Identifiers are never reused.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SeriesId(pub u64);

/// A table of series by their identifiers, with a fast [`IdHasher`].
pub type IdMap<V> = HashMap<SeriesId, V, BuildHasherDefault<IdHasher>>;

/// Hashes identifiers of series fast. Nova picks them itself, one after another, so nobody can choose ones that fall
/// into the same place of a table. That is why text that clients send needs a slower hash, but identifiers don't.
///
/// Different identifiers get different lowest bits, and all bits of an identifier change the highest ones.
#[derive(Clone, Copy, Debug, Default)]
pub struct IdHasher(u64);

impl IdHasher {
    /// An odd number, so that multiplying by it gives each number of lowest bits once.
    const FACTOR: u64 = 0x9E37_79B9_7F4A_7C15;
}

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(byte)).wrapping_mul(Self::FACTOR);
        }
    }

    fn write_u64(&mut self, number: u64) {
        self.0 = (self.0 ^ number).wrapping_mul(Self::FACTOR);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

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
    /// A series to write has a label called [`RESERVED_LABEL`].
    Reserved,
}

impl fmt::Display for InvalidLabels {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Name => "invalid label name",
            Self::Value => "invalid label value",
            Self::Duplicate => "duplicate label name",
            Self::TooMany => "too many labels",
            Self::Reserved => {
                "the label name __name__ is reserved, because it stands for the name of the metric in Prometheus"
            }
        })
    }
}

impl std::error::Error for InvalidLabels {}

/// An immutable set of validated labels, sorted by name.
///
/// Two sets with the same labels are equal whatever order they were given in. A copy shares the labels, so that it
/// takes no allocation.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LabelSet(Arc<[(String, String)]>);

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
        Self::sorted(sorted)
    }

    fn sorted(mut labels: Vec<(String, String)>) -> Result<Self, InvalidLabels> {
        labels.sort_unstable();
        if labels.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err(InvalidLabels::Duplicate);
        }
        Ok(Self(labels.into()))
    }

    /// Returns only the labels with some names.
    #[must_use]
    pub fn only(&self, is_kept: impl Fn(&str) -> bool) -> Self {
        let labels = self.0.iter().filter(|(name, _)| is_kept(name));
        Self(labels.cloned().collect())
    }

    /// Returns the value of a label.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .binary_search_by(|(candidate, _)| candidate.as_str().cmp(name))
            .ok()
            .map(|index| self.0[index].1.as_str())
    }

    /// Checks whether points can be written to a series with these labels.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLabels::Reserved`] if one is called [`RESERVED_LABEL`].
    pub fn check_writable(&self) -> Result<(), InvalidLabels> {
        match self.get(RESERVED_LABEL) {
            Some(_) => Err(InvalidLabels::Reserved),
            None => Ok(()),
        }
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
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns whether there are no labels.
    #[must_use]
    pub fn is_empty(&self) -> bool {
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

    /// Creates a key from a file, with a more generous rule than [`MetricName::new`] and [`LabelSet::new`] have
    /// for what clients send. So a later version can accept longer names without a new format of the file.
    ///
    /// - The metric name, all label names, and all values have at most [`MAX_STORED_SERIES_BYTES`] together.
    ///   Each label counts [`STORED_LABEL_BYTES`] more.
    /// - There are at most [`MAX_STORED_LABELS`] labels.
    /// - Names and values of labels can be any text that isn't empty. Metric names have the same characters as
    ///   always.
    ///
    /// Nothing is copied before all of this is known, except if a name is used twice.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidSeries`] if the key doesn't follow this rule.
    pub fn from_stored(metric: &str, labels: &[(&str, &str)]) -> Result<Self, InvalidSeries> {
        if labels.len() > MAX_STORED_LABELS {
            return Err(InvalidSeries::Labels(InvalidLabels::TooMany));
        }
        if stored_bytes(metric, labels.iter().copied()) > MAX_STORED_SERIES_BYTES {
            return Err(InvalidSeries::TooLong);
        }
        if !MetricName::has_valid_characters(metric) {
            return Err(InvalidSeries::Metric(InvalidMetricName));
        }
        if labels.iter().any(|(name, _)| name.is_empty()) {
            return Err(InvalidSeries::Labels(InvalidLabels::Name));
        }
        if labels.iter().any(|(_, value)| value.is_empty()) {
            return Err(InvalidSeries::Labels(InvalidLabels::Value));
        }
        let copied = labels
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        let labels = LabelSet::sorted(copied.collect()).map_err(InvalidSeries::Labels)?;
        Ok(Self::new(MetricName(metric.into()), labels))
    }

    /// Returns the size that [`MAX_STORED_SERIES_BYTES`] limits.
    #[must_use]
    pub fn stored_bytes(&self) -> usize {
        stored_bytes(self.metric.as_str(), self.labels.iter())
    }
}

fn stored_bytes<'a>(metric: &str, labels: impl Iterator<Item = (&'a str, &'a str)>) -> usize {
    let labels = labels.map(|(name, value)| name.len() + value.len() + STORED_LABEL_BYTES);
    metric.len() + labels.sum::<usize>()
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
    /// All names and values together are longer than [`MAX_STORED_SERIES_BYTES`].
    TooLong,
}

impl fmt::Display for InvalidSeries {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metric(error) => error.fmt(formatter),
            Self::Syntax => formatter.write_str(r#"labels must be written as {name="value",...}"#),
            Self::Labels(error) => error.fmt(formatter),
            Self::TooLong => formatter.write_str("the names and labels of the series are too long"),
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
            write!(formatter, "{separator}{name}=\"{}\"", escape(value))?;
        }
        formatter.write_str("}")
    }
}

/// Writes any text as one word: as it is if it only has characters that a metric name can have, and
/// otherwise in quotes, like the value of a label.
#[must_use]
pub fn quote(text: &str) -> Cow<'_, str> {
    if MetricName::new(text).is_ok() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("\"{}\"", escape(text)))
    }
}

/// Reads a word that [`quote`] wrote. Returns `None` if it starts with a quote and isn't written correctly.
#[must_use]
pub fn unquote(word: &str) -> Option<String> {
    let Some(quoted) = word.strip_prefix('"') else {
        return Some(word.to_owned());
    };
    let (text, rest) = parse_value(quoted).ok()?;
    rest.is_empty().then_some(text)
}

fn escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// How a label matcher compares values.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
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
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct LabelMatcher {
    /// The label name.
    pub name: String,
    /// The comparison.
    pub kind: MatchKind,
    /// The value or regular expression to compare with.
    pub value: String,
}

/// A condition on one label, for finding series of any metric.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LabelFilter {
    /// The label's name, which can be any text.
    pub name: String,
    /// The label must have one of these values. If there are none, it must not exist.
    pub values: Vec<String>,
    /// Whether the opposite must be true.
    pub is_negated: bool,
}

impl LabelFilter {
    /// Returns whether a series satisfies this, given its value for the label.
    #[must_use]
    pub fn matches(&self, value: Option<&str>) -> bool {
        let is_met = match value {
            Some(value) => self.values.iter().any(|expected| expected == value),
            None => self.values.is_empty(),
        };
        is_met != self.is_negated
    }

    /// Returns whether only series that have the label can satisfy this, with one of the values.
    #[must_use]
    pub const fn requires_value(&self) -> bool {
        !self.is_negated && !self.values.is_empty()
    }
}

/// What to list. Labels and values include those that a series was described with when it was created, and
/// conditions can be on them too.
#[derive(Clone, Debug, PartialEq)]
pub enum Listed {
    /// The names of metrics.
    Metrics,
    /// The names of labels, of all series or of those that match.
    Labels(Option<Selector>),
    /// The values of a label, of all series or of those that match.
    Values {
        /// The label's name.
        label: String,
        /// Which series to look at.
        selector: Option<Selector>,
    },
    /// Series that match.
    Series(Selector),
}

/// A kind of name that series have.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NameKind {
    /// The names of metrics.
    Metric,
    /// The names of labels.
    Label,
    /// The values of the label with this name.
    ValueOf(String),
}

/// A name that some series have.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Counted {
    /// The name.
    pub name: String,
    /// How many series have it.
    pub series: usize,
    /// How many different values a label has. For other kinds of names, this is 0.
    pub values: usize,
}

/// Selects the series of one metric that satisfy every matcher.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selector {
    /// The metric name.
    pub metric: MetricName,
    /// Conditions that must all hold.
    pub matchers: Vec<LabelMatcher>,
}

/// Why text is not a selector.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidSelector {
    /// The metric name is invalid.
    Metric(InvalidMetricName),
    /// The conditions are not written correctly.
    Syntax,
}

impl fmt::Display for InvalidSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metric(error) => error.fmt(formatter),
            Self::Syntax => formatter.write_str(
                r#"conditions must be written as {name="value",...} with =, !=, =~, or !~, or as name or !name"#,
            ),
        }
    }
}

impl std::error::Error for InvalidSelector {}

/// Parses a metric name, optionally followed by conditions on labels in braces:
///
/// | Condition | Matches series |
/// | --- | --- |
/// | `name="value"` | with this value |
/// | `name!="value"` | with another value, or without the label |
/// | `name=~"regex"` | whose whole value matches |
/// | `name!~"regex"` | whose value doesn't match, or without the label |
/// | `name` | with the label |
/// | `!name` | without the label |
///
/// Values are written as in a [`SeriesKey`]. Label names are not checked, which is left to the query.
impl FromStr for Selector {
    type Err = InvalidSelector;

    fn from_str(text: &str) -> Result<Self, InvalidSelector> {
        let (metric, matchers) = match text.split_once('{') {
            Some((metric, matchers)) => (metric, parse_matchers(matchers)?),
            None => (text, Vec::new()),
        };
        let metric = MetricName::new(metric).map_err(InvalidSelector::Metric)?;
        Ok(Self { metric, matchers })
    }
}

impl Selector {
    /// Puts the conditions in a fixed order and removes repeated ones, so that selectors with the
    /// same conditions are equal.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.matchers.sort_unstable();
        self.matchers.dedup();
        self
    }
}

/// Formats in the syntax that a selector is parsed from. The braces are left out when there are no
/// conditions.
impl fmt::Display for Selector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.metric)?;
        if self.matchers.is_empty() {
            return Ok(());
        }
        for (index, LabelMatcher { name, kind, value }) in self.matchers.iter().enumerate() {
            formatter.write_str(if index == 0 { "{" } else { "," })?;
            let operator = match kind {
                MatchKind::Equal => "=",
                MatchKind::NotEqual => "!=",
                MatchKind::Regex => "=~",
                MatchKind::NotRegex => "!~",
                MatchKind::Exists => {
                    formatter.write_str(name)?;
                    continue;
                }
                MatchKind::Missing => {
                    write!(formatter, "!{name}")?;
                    continue;
                }
            };
            write!(formatter, "{name}{operator}\"{}\"", escape(value))?;
        }
        formatter.write_str("}")
    }
}

/// Parses everything after the opening brace.
fn parse_matchers(text: &str) -> Result<Vec<LabelMatcher>, InvalidSelector> {
    let mut rest = text.trim_start();
    let mut matchers = Vec::new();
    if let Some(after) = rest.strip_prefix('}') {
        rest = after;
    } else {
        loop {
            let (matcher, after) = parse_matcher(rest)?;
            matchers.push(matcher);
            let after = after.trim_start();
            if let Some(after) = after.strip_prefix(',') {
                rest = after;
            } else {
                rest = after.strip_prefix('}').ok_or(InvalidSelector::Syntax)?;
                break;
            }
        }
    }
    if !rest.is_empty() {
        return Err(InvalidSelector::Syntax);
    }
    Ok(matchers)
}

/// Parses one condition, and returns it with the text after it.
fn parse_matcher(text: &str) -> Result<(LabelMatcher, &str), InvalidSelector> {
    let text = text.trim_start();
    let (is_negated, text) = match text.strip_prefix('!') {
        Some(after) => (true, after),
        None => (false, text),
    };
    let end = text
        .find(['=', '!', ',', '}', '"'])
        .ok_or(InvalidSelector::Syntax)?;
    let (name, rest) = text.split_at(end);
    let name = name.trim();
    if name.is_empty() {
        return Err(InvalidSelector::Syntax);
    }
    let matcher = |kind, value| LabelMatcher {
        name: name.to_owned(),
        kind,
        value,
    };
    if is_negated {
        return Ok((matcher(MatchKind::Missing, String::new()), rest));
    }

    let operators = [
        ("=~", MatchKind::Regex),
        ("!~", MatchKind::NotRegex),
        ("!=", MatchKind::NotEqual),
        ("=", MatchKind::Equal),
    ];
    let found = operators
        .into_iter()
        .find_map(|(operator, kind)| Some((kind, rest.strip_prefix(operator)?)));
    let Some((kind, rest)) = found else {
        return Ok((matcher(MatchKind::Exists, String::new()), rest));
    };
    let quoted = rest.trim_start().strip_prefix('"');
    let (value, rest) = quoted
        .and_then(|quoted| parse_value(quoted).ok())
        .ok_or(InvalidSelector::Syntax)?;
    Ok((matcher(kind, value), rest))
}

#[cfg(test)]
mod tests {
    use super::{
        InvalidLabels, InvalidSelector, InvalidSeries, LabelSet, MAX_LABEL_NAME_BYTES,
        MAX_LABEL_VALUE_BYTES, MAX_LABELS, MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES,
        MAX_WRITTEN_SERIES_BYTES, MatchKind, STORED_LABEL_BYTES, Selector, SeriesKey,
    };
    use crate::{InvalidMetricName, MAX_METRIC_NAME_BYTES, MetricName};

    #[test]
    fn files_can_have_everything_that_clients_can_send() {
        let longest_label = MAX_LABEL_NAME_BYTES + MAX_LABEL_VALUE_BYTES + STORED_LABEL_BYTES;
        let longest = MAX_METRIC_NAME_BYTES + MAX_LABELS * longest_label;
        assert!(longest <= MAX_WRITTEN_SERIES_BYTES && MAX_LABELS <= MAX_STORED_LABELS);
        // Files depend on these numbers, so they can't be lowered.
        assert_eq!(MAX_WRITTEN_SERIES_BYTES, 12_288);
        assert_eq!(MAX_STORED_SERIES_BYTES, 12_800);
        assert_eq!(MAX_STORED_LABELS, 256);

        let key: SeriesKey = r#"cpu{region="lagos",host="web-01"}"#.parse().unwrap();
        let labels = [("region", "lagos"), ("host", "web-01")];
        assert_eq!(SeriesKey::from_stored("cpu", &labels), Ok(key.clone()));
        assert_eq!(key.stored_bytes(), 3 + (6 + 5 + 2) + (4 + 6 + 2));
    }

    #[test]
    fn files_can_have_longer_names_up_to_a_limit() {
        let error = |metric: &str, labels: &[(&str, &str)]| {
            SeriesKey::from_stored(metric, labels).expect_err("the key is invalid")
        };
        let room = MAX_STORED_SERIES_BYTES;
        let text = "x".repeat(room + 1);
        assert!(SeriesKey::from_stored(&text[..room], &[]).is_ok());
        assert_eq!(error(&text, &[]), InvalidSeries::TooLong);
        // The metric, the name, and the value count alike, and the label two more.
        let key = SeriesKey::from_stored("m", &[("n", &text[..room - 4])]).unwrap();
        assert_eq!(key.stored_bytes(), room);
        for (metric, name, rest) in [("m", "n", 3), ("mm", "n", 4), ("m", "nn", 4)] {
            let labels = [(name, &text[..room - rest])];
            assert_eq!(error(metric, &labels), InvalidSeries::TooLong);
        }

        let names: Vec<_> = (0..=MAX_STORED_LABELS).map(|n| n.to_string()).collect();
        let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "v")).collect();
        let key = SeriesKey::from_stored("m", &labels[1..]).unwrap();
        assert_eq!(key.labels.len(), MAX_STORED_LABELS);
        let too_many = InvalidSeries::Labels(InvalidLabels::TooMany);
        assert_eq!(error("m", &labels), too_many);

        let any_text = [("service.name", "two\nlines\0"), ("\n", "\u{85}")];
        let key = SeriesKey::from_stored("m", &any_text).unwrap();
        assert_eq!(key.labels.get("service.name"), Some("two\nlines\0"));
        assert_eq!(key.labels.iter().next(), Some(("\n", "\u{85}")));
        for (metric, labels, expected) in [
            ("", &[][..], InvalidSeries::Metric(InvalidMetricName)),
            ("a b", &[], InvalidSeries::Metric(InvalidMetricName)),
            (
                "m",
                &[("", "v")],
                InvalidSeries::Labels(InvalidLabels::Name),
            ),
            (
                "m",
                &[("n", "")],
                InvalidSeries::Labels(InvalidLabels::Value),
            ),
            (
                "m",
                &[("n", "a"), ("n", "b")],
                InvalidSeries::Labels(InvalidLabels::Duplicate),
            ),
        ] {
            assert_eq!(error(metric, labels), expected);
        }
    }

    #[test]
    fn some_labels_can_be_taken_from_any_set() {
        let labels = [("a", "1"), ("b.c", "two\nlines"), ("d", "3")];
        let key = SeriesKey::from_stored("m", &labels).unwrap();
        let only = key.labels.only(|name| name != "a");
        assert_eq!(only.iter().collect::<Vec<_>>(), labels[1..]);
    }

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
    fn parses_every_kind_of_condition() {
        let text = r#"cpu{a="1", b != "x, }=" ,c=~"web-\\d+",d!~"",e , ! f,a="2"}"#;
        let selector = text.parse::<Selector>().unwrap();
        assert_eq!(selector.metric.as_str(), "cpu");
        let matchers: Vec<_> = selector
            .matchers
            .iter()
            .map(|matcher| (matcher.name.as_str(), matcher.kind, matcher.value.as_str()))
            .collect();
        assert_eq!(
            matchers,
            [
                ("a", MatchKind::Equal, "1"),
                ("b", MatchKind::NotEqual, "x, }="),
                ("c", MatchKind::Regex, r"web-\d+"),
                ("d", MatchKind::NotRegex, ""),
                ("e", MatchKind::Exists, ""),
                ("f", MatchKind::Missing, ""),
                ("a", MatchKind::Equal, "2"),
            ]
        );
        for text in ["cpu", "cpu{}", "cpu{ }"] {
            assert!(text.parse::<Selector>().unwrap().matchers.is_empty());
        }
    }

    #[test]
    fn selectors_parse_what_they_display() {
        for text in [
            "cpu",
            r#"cpu{a="1",b!="2",c=~"3|4",d!~"5.*",e,!f}"#,
            r#"cpu{a="web 1} \"x\" \\"}"#,
        ] {
            let selector: Selector = text.parse().unwrap();
            assert_eq!(selector.to_string(), text);
        }
        assert_eq!("cpu{}".parse::<Selector>().unwrap().to_string(), "cpu");
    }

    #[test]
    fn normalized_selectors_ignore_order_and_repetition() {
        let normalized = |text: &str| text.parse::<Selector>().unwrap().normalized();
        let one = normalized(r#"cpu{b="2",a="1",b="2"}"#);
        assert_eq!(one, normalized(r#"cpu{ a="1", b="2" }"#));
        assert_eq!(one.to_string(), r#"cpu{a="1",b="2"}"#);
        assert_ne!(one, normalized(r#"cpu{a="1",b!="2"}"#));
    }

    #[test]
    fn rejects_malformed_selectors() {
        for text in [
            "cpu{",
            "cpu{a",
            "cpu{a=1}",
            "cpu{a=}",
            r#"cpu{a="1}"#,
            r#"cpu{a="1""#,
            r#"cpu{a="1",}"#,
            r#"cpu{,a="1"}"#,
            r#"cpu{a="1" b="2"}"#,
            r#"cpu{a="1"}x"#,
            r#"cpu{a="\d"}"#,
            r#"cpu{a=="1"}"#,
            r#"cpu{a~"1"}"#,
            r#"cpu{!a="1"}"#,
            "cpu{!!a}",
            r#"cpu{"a"}"#,
            r#"cpu{="1"}"#,
            "cpu{a!}",
            "cpu{!}",
            "cpu{}}",
        ] {
            assert_eq!(
                text.parse::<Selector>(),
                Err(InvalidSelector::Syntax),
                "{text}"
            );
        }
        for text in ["", "{a}", "bad/name", "cpu "] {
            assert!(
                matches!(text.parse::<Selector>(), Err(InvalidSelector::Metric(_))),
                "{text}"
            );
        }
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
