//! Points that were sent in one request, which can be more than one record of the log holds.

use std::{collections::HashMap, ops::Range, sync::Arc};

use nova_engine::PreparedWrite;
use nova_protocol::{ParseError, parse_point};
use nova_types::{Point, SeriesKey};

use super::{
    known::{Known, KnownSeries},
    store::{Piece, Source},
};
use crate::commands::Refusal;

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
    /// Where series can be found without reading their names again.
    known: Option<Arc<KnownSeries>>,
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
    read_lines(text, None)
}

/// Reads one point from each line, and finds series in `known` that recent requests named. Empty lines are ignored.
pub fn read_lines(text: &str, known: Option<Arc<KnownSeries>>) -> Result<Points, Malformed> {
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
                let series = match &known {
                    Some(known) => known.read_with(text, |known| builder.known(known))?,
                    None => builder.known(&Known::read(text)?),
                };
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
    let mut points = builder.finish();
    points.known = known;
    Ok(points)
}

/// Collects points in any order.
#[derive(Default)]
pub struct Builder(Points);

impl Builder {
    /// Returns a number for a series, which can have several. Fails if no point of it can be stored.
    pub fn series(&mut self, key: &SeriesKey) -> Result<u32, Refusal> {
        Ok(self.known(&Known::of(key.clone())?))
    }

    /// Returns a number for a series that can be stored, which can have several.
    fn known(&mut self, known: &Known) -> u32 {
        let Points { names, series, .. } = &mut self.0;
        let number = u32::try_from(series.len()).unwrap_or(u32::MAX);
        names.push_str(&known.name);
        series.push(Series {
            end: names.len(),
            size: known.size,
        });
        number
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

    /// Returns the points in parts that can be stored.
    pub fn stored(&self) -> impl Source<Part = Range<usize>> {
        Stored {
            points: self,
            parts: self.parts(),
        }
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

    fn prepare(&self, part: Range<usize>) -> Result<PreparedWrite, Refusal> {
        let mut records = Vec::with_capacity(part.len());
        for points in self.all[part].chunk_by(|one, next| one.0 == next.0) {
            let name = self.name(points[0].0);
            let known = self.known.as_ref();
            let key = known.and_then(|known| known.with(name, |known| known.key.clone()));
            let key: SeriesKey = match key {
                Some(key) => key,
                None => name.parse().map_err(ParseError::from)?,
            };
            let points = points.iter().map(|(_, point)| (key.clone(), point.clone()));
            records.extend(points);
        }
        Ok(PreparedWrite::batch(records)?)
    }
}

struct Stored<'a, I> {
    points: &'a Points,
    parts: I,
}

impl<I: Iterator<Item = Range<usize>>> Source for Stored<'_, I> {
    type Part = Range<usize>;

    fn next(&mut self) -> Option<Piece<Range<usize>>> {
        self.parts.next().map(|part| self.piece(part))
    }

    fn series(&self, part: &Range<usize>) -> Vec<Piece<Range<usize>>> {
        let mut start = part.start;
        let series = self.points.all[part.clone()].chunk_by(|one, next| one.0 == next.0);
        let pieces = series.map(|series| {
            let range = start..start + series.len();
            start = range.end;
            self.piece(range)
        });
        pieces.collect()
    }
}

impl<I> Stored<'_, I> {
    fn piece(&self, part: Range<usize>) -> Piece<Range<usize>> {
        Piece {
            points: part.len(),
            write: self.points.prepare(part.clone()),
            part,
        }
    }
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
