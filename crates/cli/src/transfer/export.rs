//! Reading points from the server and writing them to a file.

use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
};

use anyhow::{Context, bail, ensure};
use nova_query::SeriesResult;

use super::{STANDARD, jsonl, progress::Progress};
use crate::{
    connection::Client,
    data::{Answer, Value, csv_field},
    output::{describe_incomplete, without_controls},
    times::now,
};

/// How many points are read at once. This bounds the memory of both sides.
const PAGE_POINTS: u64 = 50_000;

/// Writes every point of a time range, which includes both of its ends, and returns how many.
pub async fn export(
    client: &mut Client,
    file: &str,
    as_json: bool,
    selector: &str,
    range: (i64, i64),
) -> anyhow::Result<u64> {
    if file == STANDARD {
        let mut output = BufWriter::new(io::stdout().lock());
        let points = write_all(client, &mut output, as_json, selector, range).await?;
        output.flush()?;
        return Ok(points);
    }

    ensure!(
        !fs::exists(file)?,
        "{file} exists already. Choose another name, or delete it first"
    );
    // The file only gets its name when it is complete.
    let partial = Partial(format!("{file}.partial"));
    let created =
        File::create(&partial.0).with_context(|| format!("could not create {}", partial.0))?;
    let mut output = BufWriter::new(created);
    let points = write_all(client, &mut output, as_json, selector, range).await?;
    output.into_inner()?.sync_all()?;
    fs::rename(&partial.0, file)?;
    Ok(points)
}

/// The name of a file that isn't complete. It is deleted unless it was renamed, also if the user stops
/// the export.
struct Partial(String);

impl Drop for Partial {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn write_all(
    client: &mut Client,
    output: &mut impl Write,
    as_json: bool,
    selector: &str,
    (start, end): (i64, i64),
) -> anyhow::Result<u64> {
    if !as_json {
        writeln!(output, "series,timestamp,value")?;
    }
    let mut points = 0;
    let mut progress = Progress::new();
    let mut ranges = first_ranges(start, end, now());
    // The last range is always the earliest that is left.
    while let Some((start, end)) = ranges.pop() {
        let Some(series) = read_page(client, selector, start, end).await? else {
            let (first, second) = halves(start, end);
            ranges.push(second);
            ranges.push(first);
            continue;
        };
        for result in &series {
            let key = csv_field(&result.key.to_string());
            for point in &result.points {
                if as_json {
                    writeln!(output, "{}", jsonl::write(&result.key, point))?;
                } else {
                    writeln!(output, "{key},{},{}", point.timestamp, Value(point.value))?;
                }
            }
            points += result.points.len() as u64;
        }
        progress.show(points);
    }
    Ok(points)
}

/// Reads all points of a range, or returns `None` if there are too many for one page.
async fn read_page(
    client: &mut Client,
    selector: &str,
    start: i64,
    end: i64,
) -> anyhow::Result<Option<Vec<SeriesResult>>> {
    let can_split = start < end;
    if can_split {
        let count = format!("QUERY {selector} {start} {end} COUNT COMBINED");
        let Some(counts) = query(client, &count, can_split).await? else {
            return Ok(None);
        };
        let points: f64 = counts
            .iter()
            .flat_map(|result| &result.points)
            .map(|point| point.value)
            .sum();
        if points == 0.0 {
            return Ok(Some(Vec::new()));
        }
        #[expect(clippy::cast_precision_loss, reason = "the number is small")]
        if points > PAGE_POINTS as f64 {
            return Ok(None);
        }
    }
    query(
        client,
        &format!("QUERY {selector} {start} {end}"),
        can_split,
    )
    .await
}

/// Runs a query. Returns `None` if it needs more than the server allows, and a shorter range can help.
async fn query(
    client: &mut Client,
    command: &str,
    can_split: bool,
) -> anyhow::Result<Option<Vec<SeriesResult>>> {
    let answer = client.send(command).await?;
    match Answer::parse(&answer) {
        Answer::Series(answer) => {
            // The file gets what there is, and the person learns what it lacks.
            if answer.is_incomplete() {
                eprintln!(
                    "{}",
                    without_controls(&describe_incomplete(&answer.incomplete))
                );
            }
            Ok(Some(answer.series))
        }
        Answer::Error {
            code: "SCAN_LIMIT" | "RESULT_LIMIT" | "MEMORY_LIMIT" | "DEADLINE_EXCEEDED",
            ..
        } if can_split => Ok(None),
        Answer::Error {
            code: "SERIES_LIMIT",
            message,
        } => bail!(
            "{}. Export fewer at once, with conditions on their labels",
            without_controls(message)
        ),
        _ => bail!("the server answered {}", without_controls(&answer)),
    }
}

/// Splits where there are usually no points on one side, which saves many steps of halving. The last
/// range is the earliest.
fn first_ranges(start: i64, end: i64, now: i64) -> Vec<(i64, i64)> {
    let parts = [(now.max(0), i64::MAX), (0, now.max(0) - 1), (i64::MIN, -1)];
    parts
        .into_iter()
        .map(|(first, last)| (first.max(start), last.min(end)))
        .filter(|(first, last)| first <= last)
        .collect()
}

/// Splits a range with more than one timestamp.
fn halves(start: i64, end: i64) -> ((i64, i64), (i64, i64)) {
    let middle = start.saturating_add_unsigned(end.abs_diff(start) / 2);
    ((start, middle), (middle + 1, end))
}

#[cfg(test)]
mod tests {
    use super::{first_ranges, halves};

    #[test]
    fn ranges_cover_everything_once() {
        for (start, end) in [
            (i64::MIN, i64::MAX),
            (-5, 5),
            (3, 3),
            (10, 20),
            (-9, -1),
            (0, 99),
        ] {
            for now in [-7, 0, 1, 15, i64::MAX] {
                let mut ranges = first_ranges(start, end, now);
                let mut next = Some(start);
                while let Some((first, last)) = ranges.pop() {
                    assert_eq!(Some(first), next, "{start} {end} {now}");
                    assert!(first <= last);
                    next = last.checked_add(1);
                }
                assert_eq!(next, end.checked_add(1), "{start} {end} {now}");
            }
        }
    }

    #[test]
    fn halving_always_ends() {
        for (start, end) in [
            (-1, 0),
            (0, 1),
            (i64::MIN, i64::MAX),
            (i64::MAX - 1, i64::MAX),
        ] {
            let (first, second) = halves(start, end);
            assert_eq!((first.0, second.1), (start, end));
            assert_eq!(first.1 + 1, second.0);
            assert!(first.1 < end && second.0 > start);
        }
    }
}
