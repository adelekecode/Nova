//! Data in memory that checks how it is used.

use std::sync::Arc;

use nova_promql::{
    Answer, Condition, Data, EvaluationError, LOOK_BACK_MS, Labels, Limits, Query, Selector, Steps,
    Test, evaluate, parse,
};
use nova_types::{LabelSet, MetricName, Point, SeriesKey};

/// What Prometheus writes when a series ends.
pub const MARKER: f64 = f64::from_bits(0x7ff0_0000_0000_0002);

pub type StoredSeries = (SeriesKey, Vec<(i64, f64)>);

pub fn key(metric: &str, labels: &[(&str, &str)]) -> SeriesKey {
    let labels = LabelSet::new(labels.iter().copied()).unwrap();
    SeriesKey::new(MetricName::new(metric).unwrap(), labels)
}

/// Whether a series fits a selector. A missing label is an empty one.
pub fn fits(selector: &Selector, key: &SeriesKey) -> bool {
    selector.conditions.iter().all(|Condition { label, test }| {
        let value = match label.as_str() {
            "__name__" => key.metric.as_str(),
            label => key.labels.get(label).unwrap_or(""),
        };
        match test {
            Test::Equal(expected) => value == expected,
            Test::NotEqual(expected) => value != expected,
            Test::Matches(pattern) => pattern.compile().matches(value),
            Test::DoesNotMatch(pattern) => !pattern.compile().matches(value),
        }
    })
}

/// What a query may use.
#[derive(Clone, Copy, Debug)]
pub struct Allowed {
    pub memory: u64,
    pub work: u64,
    pub answer: u64,
}

impl Allowed {
    pub const EVERYTHING: Self = Self {
        memory: u64::MAX,
        work: u64::MAX,
        answer: u64::MAX,
    };
}

/// What fits a selector, the place of each in the stored series, and the times that are wanted.
type Selected = (Vec<Arc<SeriesKey>>, Vec<usize>, (i64, i64));

pub struct Memory<'a> {
    stored: &'a [StoredSeries],
    /// One for each selector.
    selected: Vec<Selected>,
    /// The rest of the series that is open.
    open: Option<&'a [(i64, f64)]>,
    end: i64,
    /// Whether points that aren't needed any more are left out, which is allowed and not required.
    skips: bool,
    allowed: Allowed,
    pub held: u64,
    pub peak: u64,
    pub worked: u64,
    pub answered: u64,
}

impl<'a> Memory<'a> {
    pub fn new(stored: &'a [StoredSeries], query: &Query, skips: bool, allowed: Allowed) -> Self {
        let select = |wanted: &nova_promql::Wanted| {
            let fitting = stored.iter().enumerate();
            let fitting = fitting.filter(|(_, (key, _))| fits(wanted.selector, key));
            let (keys, places) = fitting
                .map(|(place, (key, _))| (Arc::new(key.clone()), place))
                .unzip();
            (keys, places, (wanted.start, wanted.end))
        };
        Self {
            stored,
            selected: query.wanted().iter().map(select).collect(),
            open: None,
            end: 0,
            skips,
            allowed,
            held: 0,
            peak: 0,
            worked: 0,
            answered: 0,
        }
    }
}

impl Data for Memory<'_> {
    type Error = &'static str;

    fn series(&self, selector: usize) -> &[Arc<SeriesKey>] {
        &self.selected[selector].0
    }

    fn open(&mut self, selector: usize, series: usize) -> Result<(), Self::Error> {
        let (_, places, (start, end)) = &self.selected[selector];
        assert!(start <= end);
        let points = &self.stored[places[series]].1;
        assert!(points.is_sorted_by(|(a, _), (b, _)| a < b));
        self.open = Some(&points[points.partition_point(|(time, _)| time < start)..]);
        self.end = *end;
        Ok(())
    }

    fn next(&mut self, from: i64) -> Result<Option<Point>, Self::Error> {
        let mut rest = self.open.expect("a series is open");
        if self.skips {
            rest = &rest[rest.partition_point(|(time, _)| *time < from)..];
        }
        let next = rest
            .split_first()
            .filter(|((time, _), _)| *time <= self.end);
        let Some((&(time, value), rest)) = next else {
            self.open = Some(&[]);
            return Ok(None);
        };
        self.open = Some(rest);
        Ok(Some(Point::new(time, value)))
    }

    fn close(&mut self) {
        self.open.take().expect("a series is open");
    }

    fn hold(&mut self, bytes: u64) -> Result<(), Self::Error> {
        if self.held + bytes > self.allowed.memory {
            return Err("memory");
        }
        self.held += bytes;
        self.peak = self.peak.max(self.held);
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.held = self
            .held
            .checked_sub(bytes)
            .expect("more was released than held");
    }

    fn work(&mut self, values: u64) -> Result<(), Self::Error> {
        self.worked += values;
        if self.worked > self.allowed.work {
            Err("time")
        } else {
            Ok(())
        }
    }

    fn answer(&mut self, values: u64) -> Result<(), Self::Error> {
        self.answered += values;
        if self.answered > self.allowed.answer {
            Err("answer")
        } else {
            Ok(())
        }
    }
}

pub type Found = Result<Answer, EvaluationError<&'static str>>;

/// Computes a query, and checks that all memory was given back except that of the answer.
pub fn run_with(
    text: &str,
    steps: Steps,
    stored: &[StoredSeries],
    skips: bool,
    allowed: Allowed,
) -> (Found, u64) {
    let expression =
        parse(text, &Limits::default()).unwrap_or_else(|error| panic!("{text}: {error}"));
    let query = Query::new(&expression, steps, LOOK_BACK_MS).unwrap();
    let mut data = Memory::new(stored, &query, skips, allowed);
    let found = evaluate(&query, &mut data);
    if let Ok(answer) = &found {
        assert!(data.open.is_none(), "{text}");
        let row = steps.len() as u64 * 8;
        let expected = match answer {
            Answer::Numbers(_) => row,
            Answer::Series(series) => series
                .iter()
                .map(|series| row + labels_bytes(&series.labels))
                .sum(),
        };
        assert_eq!(data.held, expected, "{text}");
        let values = match answer {
            Answer::Numbers(numbers) => numbers.len(),
            Answer::Series(series) => series.iter().map(|series| series.values().count()).sum(),
        };
        assert_eq!(data.answered, values as u64, "{text}");
    }
    (found, data.peak)
}

fn labels_bytes(labels: &Labels) -> u64 {
    let texts: usize = labels
        .iter()
        .map(|(name, value)| name.len() + value.len() + 48)
        .sum();
    (texts + 24) as u64
}

pub fn run(text: &str, steps: Steps, stored: &[StoredSeries]) -> Found {
    run_with(text, steps, stored, true, Allowed::EVERYTHING).0
}

/// The labels and values of an answer at a single time, or the numbers without labels.
pub fn at(text: &str, time: i64, stored: &[StoredSeries]) -> Vec<(String, f64)> {
    match run(text, Steps::at(time), stored) {
        Ok(Answer::Numbers(numbers)) => vec![(String::new(), numbers[0])],
        Ok(Answer::Series(series)) => {
            let value = |one: &nova_promql::Series| (one.labels.to_string(), one.get(0).unwrap());
            series.iter().map(value).collect()
        }
        Err(error) => panic!("{text}: {error}"),
    }
}
