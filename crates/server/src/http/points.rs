//! Points that were sent in one request, which can be more than one record of the log holds.

use std::{
    collections::{HashMap, VecDeque},
    fmt::Write as _,
    ops::Range,
    time::Duration,
};

use nova_engine::PreparedWrite;
use nova_protocol::{ParseError, parse_point};
use nova_types::{Point, SeriesKey};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

use crate::{
    Services,
    commands::Refusal,
    logins::Origin,
    new_series::NewSeries,
    writer::{Commit, CommitError, Parts, Payment},
};

/// Most parts of one request that wait to be stored at the same time. Each is at most as large as a record.
const MAX_WAITING: usize = 64;

/// How long one request waits in all because its address creates many series. Its body takes memory that others need,
/// and many clients don't wait much longer for an answer.
const MAX_SERIES_WAIT: Duration = Duration::from_secs(10);

/// Most texts for which the series is remembered while lines are read. The others are read again each time.
const MAX_KNOWN: usize = 4096;

/// Points of several series.
///
/// A series with many short labels would take far more memory than the request had. So there is only its text, until a
/// part with it is stored.
#[derive(Debug, Default)]
pub struct Points {
    /// The names of all series, without anything between them.
    names: String,
    series: Vec<Series>,
    /// Those of a series are next to each other, in the order of their times. No time is there twice.
    all: Vec<(u32, Point)>,
}

#[derive(Debug)]
struct Series {
    /// Where its name ends. It starts where that of the one before ends.
    end: usize,
    /// How many bytes of a record one of its points takes.
    size: u32,
}

/// Estimates how much memory it takes to read points from a text, and to keep them.
pub fn memory_for(text: &str, is_json: bool) -> usize {
    /// What [`Builder::finish`] needs for one, if each is the only one of its series and half of the space of a vector
    /// isn't used.
    const POINT: usize = 2 * size_of::<(u32, Point)>() + size_of::<Series>() + 16;
    let count = |byte| text.bytes().filter(|&other| other == byte).count();
    // There is a comma in each point, and one between two of them.
    let points = if is_json {
        count(b',') / 2
    } else {
        count(b'\n')
    };
    2 * text.len() + (points + 1) * POINT
}

/// Why nothing of a request can be stored.
#[derive(Debug)]
pub struct Malformed {
    pub refusal: Refusal,
    /// Counted from 1.
    pub line: usize,
}

/// Reads one point from each line. Empty lines are ignored.
pub fn parse_lines(text: &str) -> Result<Points, Malformed> {
    let mut builder = Builder::default();
    // Often, many points in a row have the same series.
    let mut written: HashMap<&str, u32> = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim_ascii().is_empty() {
            continue;
        }
        let mut read = || -> Result<(), Refusal> {
            let (text, point) = parse_point(line)?;
            let series = if let Some(&series) = written.get(text) {
                series
            } else {
                let series = text.parse().map_err(ParseError::from)?;
                let series = builder.series(&series)?;
                if written.len() == MAX_KNOWN {
                    written.clear();
                }
                written.insert(text, series);
                series
            };
            builder.add(series, point);
            Ok(())
        };
        read().map_err(|refusal| Malformed {
            refusal,
            line: index + 1,
        })?;
    }
    Ok(builder.finish())
}

/// Collects points in any order.
#[derive(Default)]
pub struct Builder(Points);

impl Builder {
    /// Returns a number for a series, which can have several. Fails if no point of it can be stored.
    pub fn series(&mut self, key: &SeriesKey) -> Result<u32, Refusal> {
        PreparedWrite::point(key.clone(), Point::new(0, 0.0))?;
        let Points { names, series, .. } = &mut self.0;
        let number = u32::try_from(series.len()).unwrap_or(u32::MAX);
        write!(names, "{key}").expect("writing to a string never fails");
        series.push(Series {
            end: names.len(),
            size: u32::try_from(PreparedWrite::point_size(key)).unwrap_or(u32::MAX),
        });
        Ok(number)
    }

    /// Adds a point to the series with a number from [`Self::series`].
    pub fn add(&mut self, series: u32, point: Point) {
        self.0.all.push((series, point));
    }

    /// Of several points with the same time, the last one stays.
    pub fn finish(self) -> Points {
        let mut points = self.0;
        // Each series gets the first of its numbers.
        let mut numbers: Vec<u32> = (0..).take(points.series.len()).collect();
        let mut order = numbers.clone();
        order.sort_unstable_by_key(|&number| (points.name(number), number));
        for same in order.chunk_by(|&one, &next| points.name(one) == points.name(next)) {
            for &number in same {
                numbers[number as usize] = same[0];
            }
        }
        for (series, _) in &mut points.all {
            *series = numbers[*series as usize];
        }
        let place = |(series, point): &(u32, Point)| (*series, point.timestamp);
        points.all.sort_by_key(place);
        points.all.dedup_by(|later, earlier| {
            let is_same = place(later) == place(earlier);
            if is_same {
                std::mem::swap(later, earlier);
            }
            is_same
        });
        points
    }
}

/// Passes on the writes of one request.
pub struct Writer<'a> {
    services: &'a Services,
    origin: Origin,
    shutdown: watch::Receiver<bool>,
    /// How much longer it can wait for new series.
    wait_left: Duration,
}

impl<'a> Writer<'a> {
    pub const fn new(
        services: &'a Services,
        origin: Origin,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            services,
            origin,
            shutdown,
            wait_left: MAX_SERIES_WAIT,
        }
    }

    /// Queues a write, once its address can create the series in it.
    async fn submit(&mut self, write: PreparedWrite) -> Result<Commit, Refusal> {
        let Services {
            engine,
            queue,
            new_series,
            monitor,
            ..
        } = self.services;
        let (series, due) = new_series.pay_for(engine, self.origin, &write);
        let mut paid = Paid {
            new_series,
            payment: Payment {
                origin: self.origin,
                series,
            },
            is_queued: false,
        };
        let mut parts = Parts::Ready(vec![write]);
        // The server only stops once this write is stored, which doesn't take long.
        let is_stopping = *self.shutdown.borrow();
        if let Some(due) = due.filter(|_| !is_stopping) {
            let started = Instant::now();
            let wait = due.saturating_duration_since(started);
            let Some(left) = self.wait_left.checked_sub(wait) else {
                let message = "this address creates more series than max_new_series_per_second; \
                               send everything again later";
                return Err(Refusal::new("DEADLINE_EXCEEDED", message));
            };
            self.wait_left = left;
            parts = parts.pack();
            tokio::select! {
                () = sleep_until(due) => {}
                _ = self.shutdown.wait_for(|stop| *stop) => {}
            }
            monitor.metrics.new_series_wait.add(started.elapsed());
        }
        let mut commits = queue.submit(parts, vec![paid.payment]).await;
        let commit = commits.pop().unwrap_or(Err(CommitError::Stopped))?;
        paid.is_queued = true;
        Ok(commit)
    }
}

/// Gives back what was taken from the budget of an address if the write is never queued, for example because the client
/// leaves.
struct Paid<'a> {
    new_series: &'a NewSeries,
    payment: Payment,
    is_queued: bool,
}

impl Drop for Paid<'_> {
    fn drop(&mut self) {
        if !self.is_queued {
            let Payment { origin, series } = self.payment;
            self.new_series.settle(origin, series, 0);
        }
    }
}

/// What became of some points.
#[derive(Debug, Default)]
pub struct Outcome {
    /// How many are stored.
    pub stored: usize,
    /// Why others aren't.
    pub refusal: Option<Refusal>,
}

impl Points {
    /// Returns the name of a series.
    fn name(&self, number: u32) -> &str {
        let number = number as usize;
        let start = number
            .checked_sub(1)
            .map_or(0, |before| self.series[before].end);
        &self.names[start..self.series[number].end]
    }

    /// Returns what [`parse_lines`] could have read these from.
    pub fn to_lines(&self) -> Vec<String> {
        let all = self.all.iter().map(|(series, point)| {
            let name = self.name(*series);
            format!("{name} {} {}", point.timestamp, point.value)
        });
        all.collect()
    }

    /// Stores all points, and waits for that.
    ///
    /// If some can't be stored because they would create too many series, all others are. After any other failure,
    /// nothing more is tried, since the client has to send everything again anyway.
    pub async fn store(&self, writer: &mut Writer<'_>) -> Outcome {
        let mut outcome = Outcome::default();
        let mut waiting: VecDeque<(Range<usize>, Commit)> = VecDeque::new();
        let mut parts = self.parts();
        loop {
            if waiting.len() < MAX_WAITING
                && let Some(part) = parts.next()
            {
                match self.submit(part.clone(), writer).await {
                    Ok(commit) => waiting.push_back((part, commit)),
                    Err(refusal) => {
                        outcome.refusal = Some(refusal);
                        break;
                    }
                }
                continue;
            }
            let Some((part, commit)) = waiting.pop_front() else {
                return outcome;
            };
            if !self.finish(part, commit, writer, &mut outcome).await {
                break;
            }
        }
        // Those that were submitted already count if they are stored.
        for (part, commit) in waiting {
            if commit.wait().await.is_ok() {
                outcome.stored += part.len();
            }
        }
        outcome
    }

    /// Waits for a part. Returns whether it makes sense to go on.
    async fn finish(
        &self,
        part: Range<usize>,
        commit: Commit,
        writer: &mut Writer<'_>,
        outcome: &mut Outcome,
    ) -> bool {
        match commit.wait().await {
            Ok(()) => {
                outcome.stored += part.len();
                return true;
            }
            Err(error) if !is_limit(&error) => {
                outcome.refusal = Some(error.into());
                return false;
            }
            Err(_) => {}
        }
        // Some of its series may exist already.
        let mut commits = Vec::new();
        let mut failure = None;
        let mut start = part.start;
        for series in self.all[part].chunk_by(|one, next| one.0 == next.0) {
            let range = start..start + series.len();
            start = range.end;
            match self.submit(range.clone(), writer).await {
                Ok(commit) => commits.push((range, commit)),
                Err(refusal) => {
                    failure = Some(refusal);
                    break;
                }
            }
        }
        for (range, commit) in commits {
            match commit.wait().await {
                Ok(()) => outcome.stored += range.len(),
                Err(error) if is_limit(&error) => {
                    outcome.refusal.get_or_insert_with(|| error.into());
                }
                Err(error) => {
                    failure.get_or_insert_with(|| error.into());
                }
            }
        }
        let is_fine = failure.is_none();
        outcome.refusal = failure.or(outcome.refusal.take());
        is_fine
    }

    /// Panics if these can't be stored, or if reading them from lines would give others.
    pub fn check(&self) {
        let lines = self.to_lines();
        let again = parse_lines(&lines.join("\n")).map(|points| points.to_lines());
        assert_eq!(again.ok(), Some(lines));
        let mut next = 0;
        for part in self.parts() {
            assert_eq!(part.start, next);
            next = part.end;
            assert!(self.prepare(part).is_ok());
        }
        assert_eq!(next, self.all.len());
    }

    /// Divides the points, so that each part fits into a record.
    fn parts(&self) -> impl Iterator<Item = Range<usize>> {
        let mut start = 0;
        std::iter::from_fn(move || {
            let mut left = PreparedWrite::MAX_BATCH_BYTES;
            let rest = self.all[start..].iter();
            let fitting = rest.take_while(|(series, _)| {
                let size = self.series[*series as usize].size as usize;
                let fits = size <= left;
                left = left.saturating_sub(size);
                fits
            });
            let part = start..start + fitting.count();
            start = part.end;
            (!part.is_empty()).then_some(part)
        })
    }

    async fn submit(&self, part: Range<usize>, writer: &mut Writer<'_>) -> Result<Commit, Refusal> {
        writer.submit(self.prepare(part)?).await
    }

    fn prepare(&self, part: Range<usize>) -> Result<PreparedWrite, Refusal> {
        let mut records = Vec::with_capacity(part.len());
        for points in self.all[part].chunk_by(|one, next| one.0 == next.0) {
            let key: SeriesKey = self.name(points[0].0).parse().map_err(ParseError::from)?;
            let points = points.iter().map(|(_, point)| (key.clone(), point.clone()));
            records.extend(points);
        }
        Ok(PreparedWrite::batch(records)?)
    }
}

/// Whether a write was refused only because of the series that it would create.
fn is_limit(error: &CommitError) -> bool {
    matches!(
        error.code(),
        "SERIES_LIMIT" | "METRIC_SERIES_LIMIT" | "LABEL_VALUES_LIMIT" | "SERIES_MEMORY_LIMIT"
    )
}

#[cfg(test)]
mod tests {
    use super::parse_lines;

    #[test]
    fn the_last_value_of_a_time_stays() {
        let text = "\ncpu 5 1\r\n mem{b=\"2\",a=\"1\"}  5 2 \n\n  \ncpu 4 3\ncpu 5 4\nmem{a=\"1\",b=\"2\"} 5 NaN\ncpu 5 6";
        let points = parse_lines(text).unwrap();
        let expected = ["cpu 4 3", "cpu 5 6", "mem{a=\"1\",b=\"2\"} 5 NaN"];
        assert_eq!(points.to_lines(), expected);
        assert!(parse_lines("\n \n").unwrap().all.is_empty());
    }

    /// Names are only remembered for some time, and their labels can be in any order.
    #[test]
    fn many_series_stay_apart() {
        let lines = |value: usize| {
            (0..2 * super::MAX_KNOWN).map(move |number| match value {
                0 => format!("cpu{{a=\"{number}\",b=\"1\"}} {number} 0\n"),
                _ => format!("cpu{{b=\"1\",a=\"{number}\"}} {number} {value}\n"),
            })
        };
        let text: String = lines(0).chain(lines(1)).chain(lines(2)).collect();
        let points = parse_lines(&text).unwrap();
        points.check();
        let expected = (0..2 * super::MAX_KNOWN)
            .map(|number| format!("cpu{{a=\"{number}\",b=\"1\"}} {number} 2"));
        assert!(points.to_lines().into_iter().eq(expected));
    }

    /// Otherwise, many requests could take far more memory than is meant for them.
    #[test]
    fn the_memory_for_points_is_estimated() {
        let labels: Vec<_> = ('a'..='z').map(|name| format!("{name}=\"1\"")).collect();
        let labels = labels.join(",");
        let lines = |count: usize, line: &dyn Fn(usize) -> String| -> String {
            let lines: Vec<_> = (0..count).map(line).collect();
            lines.join("\n")
        };
        let texts = [
            lines(10_000, &|number| format!("m{number} 1 1")),
            lines(1_000, &|number| format!("m{number}{{{labels}}} 1 1")),
            lines(10_000, &|time| format!("m {time} 1")),
            String::new(),
        ];
        for text in texts {
            let points = parse_lines(&text).unwrap();
            let memory = points.names.capacity()
                + points.series.capacity() * size_of::<super::Series>()
                + points.all.capacity() * size_of::<(u32, super::Point)>();
            let expected = super::memory_for(&text, false);
            assert!(memory <= expected, "{memory} {expected}");
            assert!(expected <= 2 * text.len() + 100 * (text.lines().count() + 1));
        }
    }

    #[test]
    fn errors_name_the_line() {
        for (text, code, line) in [
            ("cpu 1 2\n\ncpu 1", "WRONG_ARITY", 3),
            ("cpu 1 2 3", "WRONG_ARITY", 1),
            ("cpu now 2", "INVALID_NUMBER", 1),
            ("cpu 1 2\ncpu 1 x", "INVALID_NUMBER", 2),
            ("a/b 1 2", "INVALID_METRIC", 1),
            ("cpu{a=1} 1 2", "INVALID_LABELS", 1),
            ("cpu{__name__=\"a\"} 1 2", "INVALID_LABELS", 1),
        ] {
            let error = parse_lines(text).unwrap_err();
            assert_eq!((error.refusal.code, error.line), (code, line), "{text}");
        }
    }

    #[test]
    fn every_part_fits_into_a_record() {
        let long = "x".repeat(200);
        let labels: Vec<_> = ('a'..='z')
            .map(|name| format!("{name}=\"{long}\""))
            .collect();
        let many =
            (0..10_000).map(|time| format!("cpu {time} 1\nm{{host=\"{}\"}} {time} 2", time % 7));
        let large = (0..9).map(|time| format!("large{{{}}} {time} 3", labels.join(",")));
        let text: Vec<_> = many.chain(large).collect();
        let points = parse_lines(&text.join("\n")).unwrap();
        points.check();
        assert_eq!(points.all.len(), 20_009);
        assert!(points.parts().count() > 10);
    }
}
