//! Computing a query never panics, uses its data as promised, gives back all memory but that of its answer, and gives
//! the same answer whether or not points that it no longer needs are left out.

#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use nova_fuzz::Input;
use nova_promql::{Answer, Data, LOOK_BACK_MS, Labels, Limits, Query, Steps, evaluate, parse};
use nova_types::{LabelSet, MetricName, Point, SeriesKey};

/// What Prometheus writes when a series ends.
const MARKER: f64 = f64::from_bits(0x7ff0_0000_0000_0002);
const VALUES: [f64; 12] = [
    0.0,
    1.0,
    -1.0,
    2.5,
    100.0,
    1e300,
    -0.0,
    f64::NAN,
    f64::INFINITY,
    f64::NEG_INFINITY,
    MARKER,
    3.0,
];
const SERIES: [(&str, &[(&str, &str)]); 6] = [
    ("a", &[("job", "x"), ("instance", "1")]),
    ("a", &[("job", "x"), ("instance", "2")]),
    ("a", &[("job", "y")]),
    ("b", &[("job", "x"), ("instance", "1")]),
    ("b_total", &[("job", "x")]),
    ("c", &[]),
];

fuzz_target!(|input: &[u8]| {
    let mut input = Input(input);
    // Up to 20 steps of up to 64 s each, in the first ten minutes.
    let start = i64::from(input.byte()) * 2_500;
    let step = 1 + i64::from(input.byte()) * 250;
    let steps = Steps::range(start, start + step * i64::from(input.byte() % 20), step)
        .expect("these steps are allowed");
    let stored: Vec<_> = SERIES
        .iter()
        .map(|(metric, labels)| {
            let key = SeriesKey::new(
                MetricName::new(*metric).expect("a valid name"),
                LabelSet::new(labels.iter().copied()).expect("valid labels"),
            );
            let mut time = i64::from(input.byte()) * 1_000;
            let points = (0..input.byte() % 64).map(|_| {
                time += 1 + i64::from(input.byte()) * 500;
                (time, VALUES[usize::from(input.byte()) % VALUES.len()])
            });
            (key, points.collect::<Vec<_>>())
        })
        .collect();
    let limited = input.byte();
    let Ok(text) = std::str::from_utf8(input.0) else {
        return;
    };
    let Ok(expression) = parse(text, &Limits::default()) else {
        return;
    };
    let row = steps.len() as u64 * 8;
    let Ok(query) = Query::new(&expression, steps, LOOK_BACK_MS) else {
        return;
    };

    let found = [false, true].map(|skips| run(&query, row, &stored, skips, Allowed::EVERYTHING));
    let [all, skipped] =
        found.map(|found| format!("{:?}", found.map_err(|error| error.to_string())));
    assert_eq!(all, skipped, "{text}");

    // Limits stop it with an error.
    let allowed = Allowed {
        memory: u64::from(limited) * 64,
        work: u64::from(limited),
        answer: u64::from(limited % 16),
    };
    let _ = run(&query, row, &stored, limited % 2 == 0, allowed);
});

/// Computes the query, and checks what is left once it is done. A row of its answer holds `row` bytes.
fn run(
    query: &Query,
    row: u64,
    stored: &[(SeriesKey, Vec<(i64, f64)>)],
    skips: bool,
    allowed: Allowed,
) -> Result<Answer, String> {
    let mut data = Memory::new(stored, query, skips, allowed);
    let answer = evaluate(query, &mut data).map_err(|error| error.to_string())?;
    assert!(data.open.is_none());
    let (held, values) = match &answer {
        Answer::Numbers(numbers) => (row, numbers.len()),
        Answer::Series(series) => (
            series
                .iter()
                .map(|series| row + labels_bytes(&series.labels))
                .sum(),
            series.iter().map(|series| series.values().count()).sum(),
        ),
    };
    assert_eq!(data.held, held);
    assert_eq!(data.answered, values as u64);
    Ok(answer)
}

/// The memory that the answer holds for the labels of a series.
fn labels_bytes(labels: &Labels) -> u64 {
    let texts: usize = labels
        .iter()
        .map(|(name, value)| name.len() + value.len() + 48)
        .sum();
    (texts + 24) as u64
}

#[derive(Clone, Copy)]
struct Allowed {
    memory: u64,
    work: u64,
    answer: u64,
}

impl Allowed {
    const EVERYTHING: Self = Self {
        memory: u64::MAX,
        work: u64::MAX,
        answer: u64::MAX,
    };
}

/// The series of each selector, the place of each in the stored ones, and the times that are wanted.
type Selected = (Vec<Arc<SeriesKey>>, Vec<usize>, (i64, i64));

/// Data in memory that checks how it is used.
struct Memory<'a> {
    stored: &'a [(SeriesKey, Vec<(i64, f64)>)],
    selected: Vec<Selected>,
    open: Option<&'a [(i64, f64)]>,
    end: i64,
    skips: bool,
    allowed: Allowed,
    held: u64,
    worked: u64,
    answered: u64,
}

impl<'a> Memory<'a> {
    fn new(
        stored: &'a [(SeriesKey, Vec<(i64, f64)>)],
        query: &Query,
        skips: bool,
        allowed: Allowed,
    ) -> Self {
        let select = |wanted: &nova_promql::Wanted| {
            let selector = wanted.selector.compile();
            let fitting = stored.iter().enumerate();
            let fitting = fitting.filter(|(_, (key, _))| selector.matches(key));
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
        self.open = Some(&points[points.partition_point(|(time, _)| time < start)..]);
        self.end = *end;
        Ok(())
    }

    fn next(&mut self, from: i64) -> Result<Option<Point>, Self::Error> {
        let mut rest = self.open.expect("a series is open");
        if self.skips {
            // Stale markers are never left out.
            let skipped = rest.partition_point(|(time, _)| *time < from);
            let marker = rest[..skipped]
                .iter()
                .position(|(_, value)| value.to_bits() == MARKER.to_bits());
            rest = &rest[marker.unwrap_or(skipped)..];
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
        if self.held.saturating_add(bytes) > self.allowed.memory {
            return Err("memory");
        }
        self.held += bytes;
        Ok(())
    }

    fn release(&mut self, bytes: u64) {
        self.held = self
            .held
            .checked_sub(bytes)
            .expect("more was released than held");
    }

    fn work(&mut self, values: u64) -> Result<(), Self::Error> {
        self.worked = self.worked.saturating_add(values);
        if self.worked > self.allowed.work {
            Err("time")
        } else {
            Ok(())
        }
    }

    fn answer(&mut self, values: u64) -> Result<(), Self::Error> {
        self.answered = self.answered.saturating_add(values);
        if self.answered > self.allowed.answer {
            Err("answer")
        } else {
            Ok(())
        }
    }
}
