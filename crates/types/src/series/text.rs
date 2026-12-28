//! Series named by borrowed text, such as the names in a file, so that a series that is known already is found
//! without making a key for it.

use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    sync::Arc,
};

use super::SeriesKey;

/// A series as text: a metric name, and labels in the order of a key.
pub trait SeriesText {
    /// Returns the metric name.
    fn metric(&self) -> &str;
    /// Returns the number of labels.
    fn label_count(&self) -> usize;
    /// Returns a label's name and value. `index` is below [`SeriesText::label_count`].
    fn label(&self, index: usize) -> (&str, &str);
}

impl SeriesText for SeriesKey {
    fn metric(&self) -> &str {
        self.metric.as_str()
    }

    fn label_count(&self) -> usize {
        self.labels.0.len()
    }

    fn label(&self, index: usize) -> (&str, &str) {
        let (name, value) = &self.labels.0[index];
        (name, value)
    }
}

/// A series as names that are borrowed, with labels in the order of a key.
#[derive(Clone, Copy, Debug)]
pub struct StoredText<'a> {
    pub metric: &'a str,
    pub labels: &'a [(&'a str, &'a str)],
}

impl SeriesText for StoredText<'_> {
    fn metric(&self) -> &str {
        self.metric
    }

    fn label_count(&self) -> usize {
        self.labels.len()
    }

    fn label(&self, index: usize) -> (&str, &str) {
        self.labels[index]
    }
}

impl Hash for dyn SeriesText + '_ {
    /// Hashes as [`SeriesKey`] does, which hashes its metric and then its labels as a slice of pairs: their number,
    /// then each name and value. Then a table of keys finds one by its text.
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.metric().hash(state);
        let count = self.label_count();
        // What a slice's length is hashed as.
        count.hash(state);
        for index in 0..count {
            let (name, value) = self.label(index);
            name.hash(state);
            value.hash(state);
        }
    }
}

impl PartialEq for dyn SeriesText + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.metric() == other.metric()
            && self.label_count() == other.label_count()
            && (0..self.label_count()).all(|index| self.label(index) == other.label(index))
    }
}

impl Eq for dyn SeriesText + '_ {}

impl<'a> Borrow<dyn SeriesText + 'a> for Arc<SeriesKey> {
    fn borrow(&self) -> &(dyn SeriesText + 'a) {
        &**self
    }
}

/// Decides which key is kept for each series that is read, so that all who keep one series share its key.
pub trait ShareKeys {
    /// Returns the key that is kept for a series that is known already, or `None`. Equal text means the same series.
    fn known(&mut self, text: &dyn SeriesText) -> Option<Arc<SeriesKey>>;

    /// Returns the key to keep for a series, which is this one if it isn't known yet.
    fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey>;

    /// Returns whether no series is known yet, so that all series of the next segment are new.
    fn knows_none(&self) -> bool {
        false
    }

    /// Makes room for this many new series, which a segment has. Called only if [`ShareKeys::knows_none`].
    fn reserve(&mut self, _series: usize) {}
}

impl<S: ShareKeys + ?Sized> ShareKeys for &mut S {
    fn known(&mut self, text: &dyn SeriesText) -> Option<Arc<SeriesKey>> {
        (**self).known(text)
    }

    fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
        (**self).share(key)
    }

    fn knows_none(&self) -> bool {
        (**self).knows_none()
    }

    fn reserve(&mut self, series: usize) {
        (**self).reserve(series);
    }
}

/// Keeps what a function returns for each key, and knows no series before.
#[derive(Clone, Copy, Debug)]
pub struct Keep<F>(pub F);

impl<F: FnMut(SeriesKey) -> Arc<SeriesKey>> ShareKeys for Keep<F> {
    fn known(&mut self, _text: &dyn SeriesText) -> Option<Arc<SeriesKey>> {
        None
    }

    fn share(&mut self, key: SeriesKey) -> Arc<SeriesKey> {
        (self.0)(key)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, hash::BuildHasher, sync::Arc};

    use super::{SeriesText, StoredText};
    use crate::SeriesKey;

    /// The text of a series hashes as its key does, with the random seed of the table, and finds it.
    #[test]
    fn text_finds_its_key() {
        let keys: Vec<SeriesKey> = [
            "cpu",
            r#"cpu{host="a"}"#,
            r#"cpu{host="a",zone="b"}"#,
            r#"cpu{host="ab"}"#,
            r#"cpu{hos="ta"}"#,
            r#"mem{host="a",zone="b"}"#,
        ]
        .iter()
        .map(|text| text.parse().unwrap())
        .collect();
        let table: HashMap<Arc<SeriesKey>, usize> = keys
            .iter()
            .enumerate()
            .map(|(number, key)| (Arc::new(key.clone()), number))
            .collect();
        for (number, key) in keys.iter().enumerate() {
            let labels: Vec<(&str, &str)> = key.labels.iter().collect();
            let text = StoredText {
                metric: key.metric.as_str(),
                labels: &labels,
            };
            let text: &dyn SeriesText = &text;
            assert_eq!(table.hasher().hash_one(text), table.hasher().hash_one(key));
            assert_eq!(table.get(text), Some(&number));
        }
        let unknown = StoredText {
            metric: "cpu",
            labels: &[("host", "b")],
        };
        assert_eq!(table.get(&unknown as &dyn SeriesText), None);
        // The same names in another order aren't the same series.
        let reversed = StoredText {
            metric: "cpu",
            labels: &[("zone", "b"), ("host", "a")],
        };
        assert_eq!(table.get(&reversed as &dyn SeriesText), None);
    }
}
