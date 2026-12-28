//! Series identity: a metric name plus a canonical set of labels.

use std::{
    borrow::Cow,
    collections::HashMap,
    fmt::{self, Write as _},
    hash::{BuildHasherDefault, Hasher},
    str::FromStr,
    sync::Arc,
};

use crate::{InvalidMetricName, MetricName};

mod text;

pub use text::{Keep, SeriesText, ShareKeys, StoredText};

/// Maximum number of labels on one series.
pub const MAX_LABELS: usize = MAX_STORED_LABELS;
/// The label that stands for the metric name in Prometheus, so new points can't have it. Databases from before
/// this rule can, so only writes are checked.
pub const RESERVED_LABEL: &str = "__name__";

/// Most bytes that the names and values of one series may have together when a client writes it, with
/// [`STORED_LABEL_BYTES`] more for each label. Names and values have no limit of their own.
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
    /// A name is empty, or one without quotes isn't of the form `[A-Za-z_][A-Za-z0-9_.]*`.
    Name,
    /// A value is empty.
    Value,
    /// The same name appears more than once.
    Duplicate,
    /// There are more than [`MAX_LABELS`] labels.
    TooMany,
    /// A series to write has a label called [`RESERVED_LABEL`].
    Reserved,
    /// The names and values have more bytes than the limit, counted as [`SeriesKey::stored_bytes`] does.
    TooLong {
        /// How many they have.
        bytes: usize,
        /// How many are allowed.
        limit: usize,
    },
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
            Self::TooLong { bytes, limit } => {
                return write!(
                    formatter,
                    "the series has {} bytes of names and labels, and at most {} are allowed",
                    thousands(*bytes),
                    thousands(*limit)
                );
            }
        })
    }
}

/// Writes a number with commas between groups of three digits, as people read sizes.
fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

impl std::error::Error for InvalidLabels {}

/// An immutable set of validated labels, sorted by name.
///
/// Two sets with the same labels are equal whatever order they were given in. A copy shares the labels, so that it
/// takes no allocation.
#[derive(Clone, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct LabelSet(Arc<[(String, String)]>);

impl LabelSet {
    /// Validates and sorts labels. Names and values can be any text that isn't empty. Together they have at most
    /// [`MAX_STORED_SERIES_BYTES`], counted as [`SeriesKey::stored_bytes`] does, which is what readers accept. A
    /// series to write has a lower limit, which [`SeriesKey::check_written`] checks with its metric.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLabels`] when a label is invalid or repeated, or there are too many or too long ones.
    pub fn new<N: Into<String>, V: Into<String>>(
        labels: impl IntoIterator<Item = (N, V)>,
    ) -> Result<Self, InvalidLabels> {
        let mut sorted = Vec::new();
        let mut bytes = 0;
        for (name, value) in labels {
            if sorted.len() == MAX_LABELS {
                return Err(InvalidLabels::TooMany);
            }
            let (name, value) = (name.into(), value.into());
            if !is_valid_label_name(&name) {
                return Err(InvalidLabels::Name);
            }
            if value.is_empty() {
                return Err(InvalidLabels::Value);
            }
            bytes += name.len() + value.len() + STORED_LABEL_BYTES;
            sorted.push((name, value));
        }
        if bytes > MAX_STORED_SERIES_BYTES {
            // Only what a client sends can be this long, so the error names its limit.
            return Err(InvalidLabels::TooLong {
                bytes,
                limit: MAX_WRITTEN_SERIES_BYTES,
            });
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

/// Returns whether a string can name a label: any text that isn't empty. See [`is_plain_label_name`] for those that
/// need no quotes.
#[must_use]
pub const fn is_valid_label_name(name: &str) -> bool {
    !name.is_empty()
}

/// Returns whether the name of a label is written without quotes: it starts with a letter from `a` to `z` or `A` to
/// `Z`, or with `_`, and only digits, dots, and more of those follow.
#[must_use]
pub fn is_plain_label_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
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

    /// Checks that a client may write points of this series: its names and labels have at most
    /// [`MAX_WRITTEN_SERIES_BYTES`] together. Readers accept more, for the names that Nova itself makes longer.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidLabels::TooLong`] with the size if it has more.
    pub fn check_written(&self) -> Result<(), InvalidLabels> {
        let bytes = self.stored_bytes();
        if bytes > MAX_WRITTEN_SERIES_BYTES {
            return Err(InvalidLabels::TooLong {
                bytes,
                limit: MAX_WRITTEN_SERIES_BYTES,
            });
        }
        Ok(())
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
            let (name, after) = parse_label_name(rest)?;
            let quoted = after
                .trim_start()
                .strip_prefix('=')
                .map(str::trim_start)
                .and_then(|after| after.strip_prefix('"'))
                .ok_or(InvalidSeries::Syntax)?;
            let (value, after) = parse_value(quoted)?;
            labels.push((name, value));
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

/// Parses the name of a label, in quotes or without, and returns it with the text after it. One without quotes ends
/// before `=`, and must be [plain](is_plain_label_name).
fn parse_label_name(text: &str) -> Result<(String, &str), InvalidSeries> {
    let text = text.trim_start();
    if let Some(quoted) = text.strip_prefix('"') {
        return parse_value(quoted);
    }
    let end = text.find('=').ok_or(InvalidSeries::Syntax)?;
    let name = text[..end].trim_end();
    if !is_plain_label_name(name) {
        return Err(InvalidSeries::Labels(InvalidLabels::Name));
    }
    Ok((name.to_owned(), &text[end..]))
}

/// Parses a value up to its closing quote, and returns it with the text after the quote. It knows the escapes that
/// [`escape`] writes.
///
/// The value takes no more memory than its text needs, because a series keeps it for as long as it exists.
fn parse_value(text: &str) -> Result<(String, &str), InvalidSeries> {
    // Both are ASCII, so they are never a part of another character.
    let mut bytes = text.bytes();
    let end = bytes.position(|byte| matches!(byte, b'"' | b'\\'));
    let (plain, rest) = text.split_at(end.ok_or(InvalidSeries::Syntax)?);
    let mut value = plain.to_owned();
    if let Some(rest) = rest.strip_prefix('"') {
        return Ok((value, rest));
    }
    let mut characters = rest.chars();
    loop {
        match characters.next().ok_or(InvalidSeries::Syntax)? {
            '"' => {
                value.shrink_to_fit();
                return Ok((value, characters.as_str()));
            }
            '\\' => value.push(match characters.next().ok_or(InvalidSeries::Syntax)? {
                escaped @ ('"' | '\\') => escaped,
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => parse_code(&mut characters).ok_or(InvalidSeries::Syntax)?,
                _ => return Err(InvalidSeries::Syntax),
            }),
            character => value.push(character),
        }
    }
}

/// Parses the rest of `\u{1b}`: a character by its number, with 1 to 6 hexadecimal digits in braces.
fn parse_code(characters: &mut std::str::Chars<'_>) -> Option<char> {
    let rest = characters.as_str().strip_prefix('{')?;
    let end = rest.find('}')?;
    let digits = &rest[..end];
    if digits.is_empty() || digits.len() > 6 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let character = char::from_u32(u32::from_str_radix(digits, 16).ok()?)?;
    *characters = rest[end + 1..].chars();
    Some(character)
}

/// Formats as `metric{name="value",...}`, with the escapes of [`escape`] in values, and names in quotes if they aren't
/// [plain](is_plain_label_name). So it is always one line. The braces are left out when there are no labels.
impl fmt::Display for SeriesKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.metric)?;
        if self.labels.is_empty() {
            return Ok(());
        }
        for (index, (name, value)) in self.labels.iter().enumerate() {
            let separator = if index == 0 { '{' } else { ',' };
            write!(
                formatter,
                "{separator}{}=\"{}\"",
                label_name(name),
                escape(value)
            )?;
        }
        formatter.write_str("}")
    }
}

/// Writes the name of a label as it is if it is [plain](is_plain_label_name), and otherwise in quotes, like a value.
#[must_use]
pub fn label_name(name: &str) -> Cow<'_, str> {
    if is_plain_label_name(name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("\"{}\"", escape(name)))
    }
}

/// Reads names of labels with commas between them, such as `host,"http route"`: each as it is if it is
/// [plain](is_plain_label_name), and otherwise in quotes, as [`label_name`] writes it. Returns `None` if one is empty
/// or isn't written correctly.
#[must_use]
pub fn parse_label_names(mut text: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    loop {
        let (name, rest) = if let Some(quoted) = text.strip_prefix('"') {
            parse_value(quoted).ok()?
        } else {
            let end = text.find(',').unwrap_or(text.len());
            let name = &text[..end];
            if !is_plain_label_name(name) {
                return None;
            }
            (name.to_owned(), &text[end..])
        };
        if name.is_empty() {
            return None;
        }
        names.push(name);
        match rest.strip_prefix(',') {
            Some(after) => text = after,
            None if rest.is_empty() => return Some(names),
            None => return None,
        }
    }
}

/// Returns a name as an error or a log line shows it: with the escapes of [`escape`], so that it stays one line, and
/// cut after 100 characters, so that the message stays readable.
#[must_use]
pub fn shortened(name: &str) -> Cow<'_, str> {
    match name.char_indices().nth(SHOWN) {
        None => escape(name),
        Some((end, _)) => Cow::Owned(format!("{}...", escape(&name[..end]))),
    }
}

/// How many characters of a name an error shows.
const SHOWN: usize = 100;

/// Returns text that is on one line already, such as a series as it [is written](SeriesKey), cut after 100 characters
/// as [`shortened`] cuts a name.
#[must_use]
pub fn cut(text: &str) -> Cow<'_, str> {
    match text.char_indices().nth(SHOWN) {
        None => Cow::Borrowed(text),
        Some((end, _)) => Cow::Owned(format!("{}...", &text[..end])),
    }
}

/// Writes names of labels as [`parse_label_names`] reads them.
#[must_use]
pub fn write_label_names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let names: Vec<_> = names.into_iter().map(label_name).collect();
    names.join(",")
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

/// Writes text so that it can be put in quotes, and stays on one line: `\"` and `\\`, `\n`, `\r`, and `\t`, and every
/// other control character, also U+0080 to U+009F, and the line separators U+2028 and U+2029, by its number, as in
/// `\u{1b}`.
#[must_use]
pub fn escape(text: &str) -> Cow<'_, str> {
    let needs = |character: char| {
        matches!(character, '"' | '\\' | '\u{2028}' | '\u{2029}') || character.is_control()
    };
    if !text.contains(needs) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 8);
    for character in text.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            character if needs(character) => {
                write!(escaped, "\\u{{{:x}}}", u32::from(character))
                    .expect("writing to a string never fails");
            }
            character => escaped.push(character),
        }
    }
    Cow::Owned(escaped)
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
    /// A client wrote a name of a label without quotes that isn't [plain](is_plain_label_name).
    UnquotedName,
}

impl fmt::Display for InvalidSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Metric(error) => error.fmt(formatter),
            Self::Syntax => formatter.write_str(
                r#"conditions must be written as {name="value",...} with =, !=, =~, or !~, or as name or !name"#,
            ),
            Self::UnquotedName => formatter.write_str(
                r#"a name of a label that isn't of the form [A-Za-z_][A-Za-z0-9_.]* is written in quotes, as in {"http route"="/"}"#,
            ),
        }
    }
}

impl std::error::Error for InvalidSelector {}

/// Reads a selector as Nova stored it, in a file or a log, in the syntax of [`Selector::from_client`]. The one difference
/// is that a name of a label that isn't [plain](is_plain_label_name) can be without quotes there, as earlier builds took
/// such names from clients. Names aren't checked further, which is left to the query.
impl FromStr for Selector {
    type Err = InvalidSelector;

    fn from_str(text: &str) -> Result<Self, InvalidSelector> {
        parse_selector(text, false)
    }
}

fn parse_selector(text: &str, is_sent: bool) -> Result<Selector, InvalidSelector> {
    let (metric, matchers) = match text.split_once('{') {
        Some((metric, matchers)) => (metric, parse_matchers(matchers, is_sent)?),
        None => (text, Vec::new()),
    };
    let metric = MetricName::new(metric).map_err(InvalidSelector::Metric)?;
    Ok(Selector { metric, matchers })
}

impl Selector {
    /// Reads a selector that a client sent: a metric name, optionally followed by conditions on labels in braces.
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
    /// Values are written as in a [`SeriesKey`]. A name of a label is [plain](is_plain_label_name), or in quotes, as in
    /// `cpu{"http route"="/"}`. So `cpu{1a}` and `cpu{a b="1"}` are refused.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidSelector`] when the selector is malformed, or a name of a label without quotes isn't plain.
    pub fn from_client(text: &str) -> Result<Self, InvalidSelector> {
        parse_selector(text, true)
    }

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
                    formatter.write_str(&label_name(name))?;
                    continue;
                }
                MatchKind::Missing => {
                    write!(formatter, "!{}", label_name(name))?;
                    continue;
                }
            };
            write!(
                formatter,
                "{}{operator}\"{}\"",
                label_name(name),
                escape(value)
            )?;
        }
        formatter.write_str("}")
    }
}

/// Parses everything after the opening brace.
fn parse_matchers(text: &str, is_sent: bool) -> Result<Vec<LabelMatcher>, InvalidSelector> {
    let mut rest = text.trim_start();
    let mut matchers = Vec::new();
    if let Some(after) = rest.strip_prefix('}') {
        rest = after;
    } else {
        loop {
            let (matcher, after) = parse_matcher(rest, is_sent)?;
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

/// Parses one condition, and returns it with the text after it. A name without quotes has to be plain if a client
/// sent it.
fn parse_matcher(text: &str, is_sent: bool) -> Result<(LabelMatcher, &str), InvalidSelector> {
    let text = text.trim_start();
    let (is_negated, text) = match text.strip_prefix('!') {
        Some(after) => (true, after),
        None => (false, text),
    };
    let (name, rest) = if let Some(quoted) = text.strip_prefix('"') {
        let (name, rest) = parse_value(quoted).map_err(|_| InvalidSelector::Syntax)?;
        (name, rest.trim_start())
    } else {
        let end = text
            .find(['=', '!', ',', '}', '"'])
            .ok_or(InvalidSelector::Syntax)?;
        let (name, rest) = text.split_at(end);
        let name = name.trim();
        if is_sent && !name.is_empty() && !is_plain_label_name(name) {
            return Err(InvalidSelector::UnquotedName);
        }
        (name.to_owned(), rest)
    };
    if name.is_empty() {
        return Err(InvalidSelector::Syntax);
    }
    let matcher = |kind, value| LabelMatcher {
        name: name.clone(),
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
        InvalidLabels, InvalidSelector, InvalidSeries, LabelSet, MAX_LABELS, MAX_STORED_LABELS,
        MAX_STORED_SERIES_BYTES, MAX_WRITTEN_SERIES_BYTES, MatchKind, STORED_LABEL_BYTES, Selector,
        SeriesKey, cut, escape, label_name, parse_label_names, parse_value, shortened,
        write_label_names,
    };
    use crate::{InvalidMetricName, MetricName};

    #[test]
    fn files_can_have_everything_that_clients_can_send() {
        // The longest series by the limits before: a metric of 255 bytes, and 32 labels with names of 64 bytes and
        // values of 255. No series that existed may become invalid.
        let longest_before = 255 + 32 * (64 + 255 + STORED_LABEL_BYTES);
        assert!(longest_before <= MAX_WRITTEN_SERIES_BYTES && MAX_LABELS <= MAX_STORED_LABELS);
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
        assert_eq!(error(&[("", "a")]), InvalidLabels::Name);
        assert_eq!(error(&[("host", "")]), InvalidLabels::Value);
        assert_eq!(
            error(&[("host", "a"), ("host", "b")]),
            InvalidLabels::Duplicate
        );
        let many = (0..=MAX_LABELS).map(|index| (format!("l{index}"), "v"));
        assert_eq!(LabelSet::new(many).unwrap_err(), InvalidLabels::TooMany);
        let most = (0..MAX_LABELS).map(|index| (format!("l{index}"), "v"));
        assert_eq!(LabelSet::new(most).unwrap().len(), 256);
        // Any text is a name or a value.
        let any = LabelSet::new([("1host", "a\nb\0"), ("service.name", "\u{85}")]).unwrap();
        assert_eq!(any.get("1host"), Some("a\nb\0"));
        let long = "v".repeat(MAX_STORED_SERIES_BYTES);
        assert_eq!(
            error(&[("n", &long)]),
            InvalidLabels::TooLong {
                bytes: MAX_STORED_SERIES_BYTES + 3,
                limit: MAX_WRITTEN_SERIES_BYTES
            }
        );
    }

    #[test]
    fn a_client_writes_at_most_12288_bytes_of_names() {
        // 3 bytes of metric, 1 of name, 2 for the label, and the rest is the value.
        let key = |value_bytes: usize| -> SeriesKey {
            format!(
                r#"cpu{{a="{}"}}"#,
                "é".repeat(value_bytes / 2) + &"x".repeat(value_bytes % 2)
            )
            .parse()
            .unwrap()
        };
        let most = key(MAX_WRITTEN_SERIES_BYTES - 6);
        assert_eq!(most.stored_bytes(), 12_288);
        assert_eq!(most.check_written(), Ok(()));
        let over = key(MAX_WRITTEN_SERIES_BYTES - 5);
        let error = over.check_written().unwrap_err();
        assert_eq!(
            error,
            InvalidLabels::TooLong {
                bytes: 12_289,
                limit: 12_288
            }
        );
        assert_eq!(
            error.to_string(),
            "the series has 12,289 bytes of names and labels, and at most 12,288 are allowed"
        );
        // A selector or a key that a query names can be as long as a rollup makes it.
        let rollup = format!(
            "cpu:1m:count{{a=\"{}\"}}",
            "x".repeat(MAX_WRITTEN_SERIES_BYTES)
        );
        assert!(rollup.parse::<SeriesKey>().is_ok());
        assert!(rollup.parse::<Selector>().is_ok());
    }

    #[test]
    fn clients_write_names_that_are_not_plain_in_quotes() {
        for (sent, quoted) in [
            ("cpu{1a}", r#"cpu{"1a"}"#),
            (r#"cpu{a b="1"}"#, r#"cpu{"a b"="1"}"#),
            ("cpu{!my-host}", r#"cpu{!"my-host"}"#),
        ] {
            assert_eq!(
                Selector::from_client(sent),
                Err(InvalidSelector::UnquotedName),
                "{sent}"
            );
            // Files and logs of earlier builds can have them without quotes.
            let stored: Selector = sent.parse().unwrap();
            assert_eq!(Selector::from_client(quoted).unwrap(), stored);
            assert_eq!(stored.to_string(), quoted);
        }
        let plain = r#"cpu{ a.b ="1",!_x,host=~"a|b"}"#;
        assert_eq!(
            Selector::from_client(plain).unwrap(),
            plain.parse().unwrap()
        );
    }

    #[test]
    fn errors_show_names_short_and_on_one_line() {
        assert_eq!(shortened("a\nb"), "a\\nb");
        let long = "é".repeat(101);
        assert_eq!(shortened(&long), format!("{}...", "é".repeat(100)));
        assert_eq!(shortened(&long[2..]), "é".repeat(100));
        assert_eq!(cut(&long), format!("{}...", "é".repeat(100)));
        assert_eq!(cut("a{b=\"c\\nd\"}"), "a{b=\"c\\nd\"}");
    }

    #[test]
    fn names_of_labels_in_a_list_can_have_any_text() {
        let names = [
            "host",
            "service.name",
            "http route",
            "a,b",
            "say \"hi\"\n",
            "_x9",
        ];
        let written = write_label_names(names);
        assert_eq!(
            written,
            r#"host,service.name,"http route","a,b","say \"hi\"\n",_x9"#
        );
        assert_eq!(parse_label_names(&written).unwrap(), names);
        let invalid = [
            "", "a,", ",a", "a,,b", "\"\"", "\"a\"b", "\"a", "9a", "a b", "a-b",
        ];
        for invalid in invalid {
            assert_eq!(parse_label_names(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn escapes_keep_any_text_on_one_line() {
        let text = "a\"b\\c\nd\re\tf\0g\u{1b}h\u{85}i\u{2028}j\u{2029}k é 字 😀";
        let escaped = escape(text);
        assert_eq!(
            escaped,
            r#"a\"b\\c\nd\re\tf\u{0}g\u{1b}h\u{85}i\u{2028}j\u{2029}k é 字 😀"#
        );
        assert!(!escaped.contains(char::is_control));
        let key = SeriesKey::new(
            MetricName::new("m").unwrap(),
            LabelSet::new([("service.name", text), ("http route", "/")]).unwrap(),
        );
        let written = key.to_string();
        assert_eq!(
            written,
            format!(r#"m{{"http route"="/",service.name="{escaped}"}}"#)
        );
        assert_eq!(written.parse::<SeriesKey>(), Ok(key));
        assert_eq!(escape("plain"), "plain");
        assert_eq!(label_name("_a.b9"), "_a.b9");
        assert_eq!(label_name("9a"), r#""9a""#);
        assert_eq!(label_name("a\nb"), r#""a\nb""#);
    }

    /// Reads a value one character after another, as a slow way to the same result.
    fn read_slowly(text: &str) -> Option<(String, &str)> {
        let mut value = String::new();
        let mut rest = text.chars();
        loop {
            match rest.next()? {
                '"' => return Some((value, rest.as_str())),
                '\\' => value.push(match rest.next()? {
                    escaped @ ('"' | '\\') => escaped,
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let (digits, after) = rest.as_str().strip_prefix('{')?.split_once('}')?;
                        let is_digit = |digit: char| digit.is_ascii_hexdigit();
                        if !(1..=6).contains(&digits.len()) || !digits.chars().all(is_digit) {
                            return None;
                        }
                        rest = after.chars();
                        char::from_u32(u32::from_str_radix(digits, 16).unwrap())?
                    }
                    _ => return None,
                }),
                character => value.push(character),
            }
        }
    }

    #[test]
    fn values_are_read_as_one_character_after_another_would_be() {
        let check = |text: &str| {
            let read = parse_value(text);
            assert_eq!(read.clone().ok(), read_slowly(text), "{text:?}");
            match read {
                Ok((value, _)) => assert_eq!(value.capacity(), value.len(), "{text:?}"),
                Err(error) => assert_eq!(error, InvalidSeries::Syntax, "{text:?}"),
            }
        };
        // Every text of up to six of these.
        let parts = ['"', '\\', 'u', '{', '1', '}', 'n', 'é'];
        let mut texts = vec![String::new()];
        for _ in 0..6 {
            for text in &texts {
                check(text);
            }
            let longer = texts.iter().flat_map(|text| {
                parts.map(|part| {
                    let mut longer = text.clone();
                    longer.push(part);
                    longer
                })
            });
            texts = longer.collect();
        }
        for text in &texts {
            check(text);
        }

        for text in [
            r"no end",
            r#"字é😀" and more"#,
            r#"字\t😀\"é\\" and "more"#,
            r"ends with a backslash\",
            r#"\u{1b}\u{0}\u{10ffff}""#,
            r#"\u{110000}""#,
            r#"\u{d800}""#,
            r#"\u{0000001}""#,
            r#"\u{+1}""#,
            r#"\u{1g}""#,
            r#"\u{é}""#,
            r#"\u{1""#,
            r#"\u1b""#,
            r#"\x""#,
            r#"\é""#,
        ] {
            check(text);
        }
        for length in 1..200 {
            check(&format!("{}\"", "x".repeat(length)));
            check(&format!(
                "{}\\n{}\"",
                "x".repeat(length),
                "é".repeat(length / 3)
            ));
        }
    }

    #[test]
    fn series_that_were_read_have_no_unused_memory() {
        let long = "x".repeat(9_000);
        let text =
            format!(r#"cpu{{host="web-01.lagos",path="{long}",a="\t{long}","http route"="1"}}"#);
        let text = text.replacen(&long, &long[..2_000], 1);
        let key: SeriesKey = text.parse().unwrap();
        assert_eq!(key.labels.len(), 4);
        for (name, value) in key.labels.0.iter() {
            assert_eq!(name.capacity(), name.len(), "{name}");
            assert_eq!(value.capacity(), value.len(), "{name}");
        }
    }

    #[test]
    fn parses_what_it_displays() {
        for text in [
            "cpu",
            r#"cpu{host="a b, c=d}{",region="Lagos é"}"#,
            r#"cpu{a="say \"hi\" \\"}"#,
            r#"cpu{"1 a"="\n\t\u{0}",_c="\u{9f}",a.b="1"}"#,
        ] {
            assert_eq!(text.parse::<SeriesKey>().unwrap().to_string(), text);
        }
        let quoted = r#"cpu{ "host" = "a" , "say \"hi\""="1" }"#.parse::<SeriesKey>().unwrap();
        assert_eq!(quoted.to_string(), r#"cpu{host="a","say \"hi\""="1"}"#);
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
            r#"cpu{host="\x"}"#,
            r#"cpu{host="\u{110000}"}"#,
            r#"cpu{host="\u{1234567}"}"#,
            r#"cpu{host="\u{}"}"#,
            r#"cpu{host="\u1b"}"#,
            r#"cpu{1host="a"}"#,
            r#"cpu{a b="1"}"#,
            r#"cpu{"a="1"}"#,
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
            r#"cpu{"http route"="/a\nb",service.name!="x","9",!"a b"}"#,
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
            r#"cpu{"a}"#,
            r#"cpu{""="1"}"#,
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
