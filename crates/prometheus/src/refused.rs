//! What can't be stored, and why.

use std::fmt::{self, Write as _};

use nova_types::{MAX_LABELS, MAX_WRITTEN_SERIES_BYTES, MetricName};

/// How many characters of a name an error shows.
const SHOWN_CHARACTERS: usize = 100;

/// Why Nova can't store a part of a request, although it can read it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reason {
    /// A series has too many labels.
    Labels,
    /// A name or a value is too long.
    TooLong,
    /// The name of a label has characters that Nova doesn't allow.
    LabelName,
    /// The value of a label has characters that Nova doesn't allow.
    LabelValue,
    /// The metric has no name, or one with characters that Nova doesn't allow.
    MetricName,
    /// A series has two labels with the same name.
    Malformed,
    /// The database has too many series already.
    SeriesLimit,
    /// Histograms of the new kind, which have all buckets in one value.
    Histogram,
    /// Links from samples to something else, such as a trace.
    Exemplar,
    /// The metric is one that the user who sends it may not use.
    NotAllowed,
}

impl Reason {
    /// All reasons, in the order of the variants.
    pub const ALL: [Self; 10] = [
        Self::Labels,
        Self::TooLong,
        Self::LabelName,
        Self::LabelValue,
        Self::MetricName,
        Self::Malformed,
        Self::SeriesLimit,
        Self::Histogram,
        Self::Exemplar,
        Self::NotAllowed,
    ];

    /// Returns a short name that never changes, for metrics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Labels => "labels",
            Self::TooLong => "too_long",
            Self::LabelName => "label_name",
            Self::LabelValue => "label_value",
            Self::MetricName => "metric_name",
            Self::Malformed => "malformed",
            Self::SeriesLimit => "series_limit",
            Self::Histogram => "histogram",
            Self::Exemplar => "exemplar",
            Self::NotAllowed => "not_allowed",
        }
    }

    /// What this counts, if there is one, and if there are several.
    const fn unit(self) -> [&'static str; 2] {
        match self {
            Self::Histogram => ["histogram", "histograms"],
            Self::Exemplar => ["exemplar", "exemplars"],
            _ => ["sample", "samples"],
        }
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Labels => return write!(formatter, "more than {MAX_LABELS} labels"),
            Self::TooLong => {
                return write!(
                    formatter,
                    "more than {MAX_WRITTEN_SERIES_BYTES} bytes of names and labels together, where each label counts \
                     two more"
                );
            }
            Self::LabelName => "a label with an empty name",
            Self::LabelValue => "a label with an empty value",
            Self::MetricName => {
                "a metric without a name, or with one that has other characters than letters, digits, and _ . - :"
            }
            Self::Malformed => "two labels with the same name",
            Self::SeriesLimit => "the database has too many series already",
            Self::Histogram => {
                "Nova can't store native histograms, so turn off send_native_histograms in prometheus.yml"
            }
            Self::Exemplar => {
                "Nova can't store exemplars, so turn off send_exemplars in prometheus.yml"
            }
            Self::NotAllowed => "a metric that the user may not use, as `metrics` in users_file says",
        })
    }
}

/// What was refused for one reason.
#[derive(Clone, Debug, Default)]
struct Entry {
    /// Samples, histograms, or exemplars.
    values: usize,
    series: usize,
    /// The metric of the first of them.
    example: Option<String>,
}

/// Everything of a request that can't be stored. It takes little memory, however much that is.
#[derive(Clone, Debug, Default)]
pub struct Refused([Entry; Reason::ALL.len()]);

impl Refused {
    /// Adds a series, and how many of its samples, histograms, or exemplars aren't stored. Does nothing if there are none.
    pub fn add(&mut self, reason: Reason, metric: Option<&str>, values: usize) {
        if values == 0 {
            return;
        }
        let entry = &mut self.0[reason as usize];
        entry.values += values;
        entry.series += 1;
        entry
            .example
            .get_or_insert_with(|| metric.map_or_else(|| "one without a name".to_owned(), shown));
    }

    /// Returns whether everything could be stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|entry| entry.values == 0)
    }

    /// Returns the reasons that there are, with the number of samples, histograms, or exemplars.
    pub fn counts(&self) -> impl Iterator<Item = (Reason, usize)> {
        Reason::ALL
            .into_iter()
            .zip(&self.0)
            .filter(|(_, entry)| entry.values > 0)
            .map(|(reason, entry)| (reason, entry.values))
    }

    /// Says what was refused, for whoever looks into the log of Prometheus. That only has the first 1,024 bytes, so the
    /// numbers come first.
    #[must_use]
    pub fn explain(&self, stored: usize, samples: usize) -> String {
        let mut text = format!("Nova stored {stored} of {samples} samples. Refused: ");
        for (index, (reason, _)) in self.counts().enumerate() {
            let Entry {
                values,
                series,
                example,
            } = &self.0[reason as usize];
            let separator = if index == 0 { "" } else { "; " };
            let unit = reason.unit()[usize::from(*values != 1)];
            let example = example.as_deref().unwrap_or_default();
            let _ = write!(
                text,
                "{separator}{values} {unit} in {series} series, such as {example} ({reason})"
            );
        }
        text.push('.');
        text
    }
}

/// Writes the name of a metric so that it can't be mistaken for anything else, and can't add a line.
fn shown(metric: &str) -> String {
    if MetricName::new(metric).is_ok() && metric.len() <= SHOWN_CHARACTERS {
        return metric.to_owned();
    }
    let mut text = String::from('"');
    let mut characters = metric.chars();
    text.extend(
        characters
            .by_ref()
            .take(SHOWN_CHARACTERS)
            .flat_map(char::escape_debug),
    );
    text.push_str(if characters.next().is_some() {
        "…\""
    } else {
        "\""
    });
    text
}
