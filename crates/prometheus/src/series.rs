//! One series with its samples.

use nova_types::{
    InvalidLabels, LabelSet, MAX_LABELS, MAX_WRITTEN_SERIES_BYTES, MetricName, Point,
    RESERVED_LABEL, STORED_LABEL_BYTES, SeriesKey,
};

use crate::{
    Malformed, Reason, Totals,
    message::{Fields, Value},
};

/// A series in a message that can be read without errors.
#[derive(Clone, Copy, Debug)]
pub struct Series<'a>(Fields<'a>);

impl<'a> Series<'a> {
    /// For bytes that [`Self::read`] has read.
    pub(crate) const fn new(bytes: &'a [u8]) -> Self {
        Self(Fields(bytes))
    }

    /// Reads all of a series, and returns how much is in it.
    pub(crate) fn read(bytes: &[u8]) -> Result<Totals, Malformed> {
        let mut totals = Totals::default();
        let mut fields = Fields(bytes);
        while let Some((number, value)) = fields.next()? {
            match number {
                1 => {
                    read_label(value.bytes()?)?;
                }
                2 => {
                    read_sample(value.bytes()?)?;
                    totals.samples += 1;
                }
                3 => {
                    value.bytes()?;
                    totals.exemplars += 1;
                }
                4 => {
                    value.bytes()?;
                    totals.histograms += 1;
                }
                _ => {}
            }
        }
        Ok(totals)
    }

    /// Returns how much is in it. The number of series is always 0.
    #[must_use]
    pub fn totals(&self) -> Totals {
        Self::read(self.0.0).unwrap_or_default()
    }

    /// Returns the samples as they were written, in any order.
    ///
    /// The bits of each value are the same, also those of values that aren't a number.
    #[must_use]
    pub const fn samples(&self) -> Samples<'a> {
        Samples(self.0)
    }

    /// Returns the labels with a value, also the name of the metric. For Prometheus, a label without a value is the same
    /// as none.
    fn labels(&self) -> impl Iterator<Item = (&'a str, &'a str)> + Clone + use<'a> {
        let mut fields = self.0;
        std::iter::from_fn(move || next_message(&mut fields, 1))
            .map(|bytes| read_label(bytes).unwrap_or_default())
            .filter(|(_, value)| !value.is_empty())
    }

    /// Returns the name of the metric as it was sent, if there is one.
    #[must_use]
    pub fn metric(&self) -> Option<&'a str> {
        let mut labels = self.labels();
        labels
            .find(|(name, _)| *name == RESERVED_LABEL)
            .map(|(_, value)| value)
    }

    /// Returns the series as Nova knows it.
    ///
    /// # Errors
    ///
    /// Returns a reason if Nova can't store such a series. Nothing large is copied before that is known.
    pub fn key(&self) -> Result<SeriesKey, Reason> {
        let others = self.labels().filter(|(name, _)| *name != RESERVED_LABEL);
        if others.clone().nth(MAX_LABELS).is_some() {
            return Err(Reason::Labels);
        }
        let metric = self.metric().ok_or(Reason::MetricName)?;
        let sizes = others
            .clone()
            .map(|(name, value)| name.len() + value.len() + STORED_LABEL_BYTES);
        if metric.len() + sizes.sum::<usize>() > MAX_WRITTEN_SERIES_BYTES {
            return Err(Reason::TooLong);
        }
        if self.labels().count() > others.clone().count() + 1 {
            // It has two names.
            return Err(Reason::Malformed);
        }
        let metric = MetricName::new(metric).map_err(|_| Reason::MetricName)?;
        let labels = LabelSet::new(others).map_err(|error| match error {
            InvalidLabels::Name | InvalidLabels::Reserved => Reason::LabelName,
            InvalidLabels::Value => Reason::LabelValue,
            InvalidLabels::Duplicate => Reason::Malformed,
            InvalidLabels::TooMany => Reason::Labels,
            InvalidLabels::TooLong { .. } => Reason::TooLong,
        })?;
        Ok(SeriesKey::new(metric, labels))
    }
}

/// The samples of a series that weren't read yet. Copying this remembers the place.
#[derive(Clone, Debug)]
pub struct Samples<'a>(Fields<'a>);

impl Iterator for Samples<'_> {
    type Item = Point;

    fn next(&mut self) -> Option<Point> {
        let bytes = next_message(&mut self.0, 2)?;
        let (value, timestamp) = read_sample(bytes).unwrap_or_default();
        Some(Point::new(timestamp, value))
    }
}

/// Returns the next field that has a number, and skips the others.
fn next_message<'a>(fields: &mut Fields<'a>, wanted: u32) -> Option<&'a [u8]> {
    while let Some((number, value)) = fields.next_again() {
        if let Value::Bytes(bytes) = value
            && number == wanted
        {
            return Some(bytes);
        }
    }
    None
}

fn read_label(bytes: &[u8]) -> Result<(&str, &str), Malformed> {
    let mut label = ("", "");
    let mut fields = Fields(bytes);
    while let Some((number, value)) = fields.next()? {
        match number {
            1 => label.0 = value.text()?,
            2 => label.1 = value.text()?,
            _ => {}
        }
    }
    Ok(label)
}

fn read_sample(bytes: &[u8]) -> Result<(f64, i64), Malformed> {
    let mut sample = (0.0, 0);
    let mut fields = Fields(bytes);
    while let Some((number, value)) = fields.next()? {
        match number {
            1 => sample.0 = value.float()?,
            2 => sample.1 = value.signed()?,
            _ => {}
        }
    }
    Ok(sample)
}
