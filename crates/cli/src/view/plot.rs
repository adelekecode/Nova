//! Reading series from the server, and charts of them.

use nova_types::SeriesKey;

use super::{chart, chart::Span, refused};
use crate::{
    connection::Client,
    data::{Answer, Value},
    output::{colorize, without_controls},
    times::{format_time, resolve},
};

/// Charts of more series would be too small to read.
const MAX_PLOTS: usize = 8;
/// A chart can't be lower than this.
const MIN_LINES: usize = 3;

/// What to read.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub selector: String,
    /// The words of the operation, such as `AVG`, `BY`, and `host`.
    pub operation: Vec<String>,
}

/// A series that is ready to be drawn.
#[derive(Debug)]
pub struct Plot {
    key: SeriesKey,
    /// The lowest and highest value for each column of dots.
    columns: Vec<Option<Span>>,
    /// The latest value.
    last: f64,
}

impl Source {
    /// Returns the queries for a range. Their results are drawn into the same charts.
    ///
    /// Each gives one value per column, or a few more, so that the answer is small however many points
    /// there are. Without an operation there is a lowest and a highest value, so that no peak is missing.
    fn queries(&self, (start, end): (i64, i64), columns: usize) -> Vec<String> {
        let selector = &self.selector;
        let period = end.abs_diff(start) / columns.max(2) as u64 + 1;
        let query = |operation: &str| {
            let command = format!("QUERY {selector} {start} {end} {operation}");
            // The operation can have a period with a unit.
            resolve(&command, 0)
        };
        let every = |function: &str, rest: &[String]| {
            let rest = rest.join(" ");
            query(format!("{function} EVERY {period} {rest}").trim_end())
        };
        match self.operation.as_slice() {
            [] => vec![every("MIN", &[]), every("MAX", &[]), query("LAST 1")],
            [function, ..] if is_count(function) => vec![query(&self.operation.join(" "))],
            [_, option, ..] if option.eq_ignore_ascii_case("EVERY") => {
                vec![query(&self.operation.join(" "))]
            }
            [function, rest @ ..] => vec![every(function, rest)],
        }
    }
}

/// Whether the function gives points as they are, and not one for each period.
fn is_count(function: &str) -> bool {
    ["FIRST", "LAST"]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(function))
}

/// Reads everything that is needed for charts of so many columns.
pub async fn read_plots(
    client: &mut Client,
    source: &Source,
    range: (i64, i64),
    columns: usize,
) -> anyhow::Result<Vec<Plot>> {
    let mut plots: Vec<Plot> = Vec::new();
    for query in source.queries(range, columns) {
        let answer = client.send(&query).await?;
        // The names of series are shown.
        let Answer::Series(series) = Answer::parse(&without_controls(&answer)) else {
            return Err(refused(&answer));
        };
        for result in series {
            let Some(last) = result.points.last() else {
                continue;
            };
            let index = plots
                .iter()
                .position(|plot| plot.key == result.key)
                .unwrap_or_else(|| {
                    plots.push(Plot {
                        key: result.key.clone(),
                        columns: vec![None; columns],
                        last: last.value,
                    });
                    plots.len() - 1
                });
            let plot = &mut plots[index];
            plot.last = last.value;
            for point in &result.points {
                let column = &mut plot.columns[column_of(point.timestamp, range, columns)];
                *column = Some(match *column {
                    Some((low, high)) => (low.min(point.value), high.max(point.value)),
                    None => (point.value, point.value),
                });
            }
        }
    }
    Ok(plots)
}

/// Returns where a time is drawn. A period can start before the range does.
fn column_of(timestamp: i64, (start, end): (i64, i64), columns: usize) -> usize {
    let since_start = timestamp.max(start).abs_diff(start);
    let column = u128::from(since_start) * columns as u128 / (u128::from(end.abs_diff(start)) + 1);
    usize::try_from(column).map_or(columns - 1, |column| column.min(columns - 1))
}

/// Draws a chart for each series, below each other, in at most so many lines.
pub fn frame(
    plots: &[Plot],
    (start, end): (i64, i64),
    (width, height): (usize, usize),
    color: bool,
) -> Vec<String> {
    // Every chart has a title. The axis has two lines, and one can say that there are more series.
    let room = height.saturating_sub(3);
    let shown = plots
        .len()
        .min(MAX_PLOTS)
        .min((room / (MIN_LINES + 1)).max(1));
    let mut lines = Vec::new();
    for plot in &plots[..shown] {
        lines.push(title(plot, color));
        let chart = chart::draw(
            &plot.columns,
            (room / shown).saturating_sub(1).max(MIN_LINES),
        );
        lines.extend(chart);
    }
    if plots.is_empty() {
        lines.push(colorize(color, "90", "There are no points in this time."));
    }
    // Milliseconds don't matter if a column is longer.
    let unit = if end.abs_diff(start) < 10_000 {
        1
    } else {
        1000
    };
    let text = |time: i64| format_time(time - time.rem_euclid(unit));
    lines.extend(chart::axis(&text(start), &text(end), width));
    if shown < plots.len() {
        let more = plots.len() - shown;
        let note =
            format!("{more} more series. Add conditions, or combine them with AVG BY <label>");
        lines.push(colorize(color, "90", &note));
    }
    lines
}

fn title(plot: &Plot, color: bool) -> String {
    let spans = || plot.columns.iter().flatten();
    let low = spans().map(|(low, _)| *low).fold(f64::NAN, f64::min);
    let high = spans().map(|(_, high)| *high).fold(f64::NAN, f64::max);
    let key = colorize(color, "36", &plot.key.to_string());
    format!(
        "{key}  last {}, lowest {}, highest {}",
        Value(plot.last),
        Value(low),
        Value(high)
    )
}

#[cfg(test)]
mod tests {
    use super::{Plot, Source, column_of, frame, read_plots};
    use crate::connection::tests::{client_of, received};

    fn source(operation: &str) -> Source {
        Source {
            selector: "cpu".to_owned(),
            operation: operation
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect(),
        }
    }

    #[test]
    fn asks_for_one_value_per_column() {
        for (operation, expected) in [
            ("", vec!["MIN EVERY 11", "MAX EVERY 11", "LAST 1"]),
            ("avg", vec!["avg EVERY 11"]),
            ("AVG BY host", vec!["AVG EVERY 11 BY host"]),
            ("MAX EVERY 2m COMBINED", vec!["MAX EVERY 120000 COMBINED"]),
            ("LAST 9", vec!["LAST 9"]),
            ("first 9", vec!["first 9"]),
        ] {
            let queries = source(operation).queries((0, 1000), 100);
            let expected: Vec<_> = expected
                .into_iter()
                .map(|operation| format!("QUERY cpu 0 1000 {operation}"))
                .collect();
            assert_eq!(queries, expected);
        }
    }

    #[test]
    fn every_time_has_a_column() {
        for range in [(0, 99), (i64::MIN, i64::MAX), (-7, -6)] {
            assert_eq!(column_of(i64::MIN, range, 10), 0);
            assert_eq!(column_of(range.0, range, 10), 0);
            assert!(column_of(range.1, range, 10) >= 5);
            assert_eq!(column_of(i64::MAX, (0, 99), 10), 9);
        }
        assert_eq!(column_of(49, (0, 99), 10), 4);
        assert_eq!(column_of(50, (0, 99), 10), 5);
    }

    #[tokio::test]
    async fn combines_the_answers_for_a_chart() {
        let (mut client, commands) = client_of(&[&[
            "SERIES 2 cpu{a=\"1\"} 2 0 1 50 2 cpu{a=\"2\"} 1 0 7\n",
            "SERIES 2 cpu{a=\"1\"} 2 0 3 50 9 cpu{a=\"2\"} 1 0 7\n",
            "SERIES 2 cpu{a=\"1\"} 1 55 4 cpu{a=\"2\"} 1 3 7\n",
        ]])
        .await;
        let plots = read_plots(&mut client, &source(""), (0, 99), 10)
            .await
            .unwrap();
        assert_eq!(received(commands).len(), 3);
        assert_eq!(plots.len(), 2);
        assert_eq!(plots[0].columns[0], Some((1.0, 3.0)));
        assert_eq!(plots[0].columns[5], Some((2.0, 9.0)));

        let frame = frame(&plots, (0, 99), (60, 12), false);
        assert_eq!(frame[0], "cpu{a=\"1\"}  last 4, lowest 1, highest 9");
        assert_eq!(frame[4], "cpu{a=\"2\"}  last 7, lowest 7, highest 7");
        assert!(frame.len() <= 12);
    }

    #[tokio::test]
    async fn says_why_there_is_no_chart() {
        let (mut client, _commands) = client_of(&[&["ERR INVALID_OPERATION \x1b[2J\n"]]).await;
        let result = read_plots(&mut client, &source("FOO"), (0, 99), 10).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(error, "the server answered ERR INVALID_OPERATION ␛[2J");
    }

    #[test]
    fn says_if_there_are_more_series_than_fit() {
        let plots: Vec<_> = (0..30)
            .map(|index| Plot {
                key: format!("cpu{{a=\"{index}\"}}").parse().unwrap(),
                columns: vec![Some((1.0, 2.0)); 20],
                last: 1.5,
            })
            .collect();
        for (height, shown) in [(0, 1), (24, 5), (100, 8)] {
            let lines = frame(&plots, (0, 9), (60, height), false);
            let titles = lines.iter().filter(|line| line.starts_with("cpu")).count();
            assert_eq!(titles, shown);
            assert!(
                lines
                    .last()
                    .unwrap()
                    .starts_with(&format!("{} more", 30 - shown))
            );
            assert!(lines.len() <= height.max(7), "{} > {height}", lines.len());
        }
        assert!(frame(&[], (0, 9), (60, 24), false)[0].contains("no points"));
    }
}
