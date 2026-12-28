//! Receiving data from Prometheus, as RFC 0017 describes. `docs/PROMETHEUS.md` is for those who set it up.
//!
//! The crate `nova-prometheus` reads the messages. This decides how much memory they take, stores what is in them, and
//! counts it.

use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use hyper::{
    HeaderMap, Response, StatusCode,
    header::{self, HeaderName, HeaderValue},
    http::request::Parts,
};
use nova_engine::PreparedWrite;
use nova_metrics::{Counter, Exposition};
use nova_prometheus::{
    Malformed, Reason, Refused, SIZE_BYTES, Samples, Series, SeriesList, WriteRequest,
    announced_size, check_size, expand, max_compressed,
};
use nova_types::{Point, SeriesKey};
use tokio::task;

use super::{
    Failure, MAX_BYTES_AT_ONCE, Session, TEXT,
    body::{Answer, Patience, RequestBody, too_large},
    refuse_parameters,
    store::{Outcome, Piece, Source, Writer},
};
use crate::{
    commands::Refusal,
    users::{View, as_seen_with},
};

/// What the header `Accept` says if a request has another type.
const ACCEPTED: &str = "application/x-protobuf;proto=prometheus.WriteRequest";
/// How many samples were stored. Prometheus counts the others as failed.
const SAMPLES_WRITTEN: HeaderName =
    HeaderName::from_static("x-prometheus-remote-write-samples-written");
const GUIDE: &str = "https://github.com/adelekecode/Nova/blob/main/docs/PROMETHEUS.md";

impl Session<'_> {
    /// Stores what Prometheus sends. Series that Nova can't store are left out, and the answer says so, since nobody
    /// would send the others again. A user that may only use some metrics stores the series of those, and the others
    /// are refused with a reason of their own.
    pub(super) async fn receive(
        &self,
        head: &Parts,
        body: &mut RequestBody,
        view: Option<&View>,
    ) -> Result<Response<Answer>, Failure> {
        let counted = &self.services.monitor.metrics.prometheus;
        counted.begin();
        refuse_parameters(head)?;
        check_headers(&head.headers).map_err(|message| {
            let refusal = Refusal::new("INVALID_ARGUMENT", message);
            let mut failure = Failure::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, refusal);
            failure.header = Some((header::ACCEPT, HeaderValue::from_static(ACCEPTED)));
            failure
        })?;

        let wait = self.limits.query.timeout;
        let start = body.start(SIZE_BYTES).await?;
        let expanded_size = announced_size(start.bytes())
            .and_then(|size| size.ok_or(Malformed("it is empty or ends too early")))
            .map_err(refuse_body)?;
        if expanded_size > self.http.max_body_bytes {
            return Err(too_large(self.http.max_body_bytes));
        }
        let compressed_size = match body.announced() {
            Some(size) => {
                check_size(size, expanded_size).map_err(refuse_body)?;
                size
            }
            None => max_compressed(expanded_size),
        };
        // Both at once. Otherwise, many clients could have half of what they need, and wait for each other.
        let memory = &self.http.memory.bodies;
        let pressure = &self.services.monitor.pressure;
        let mut for_both = memory
            .reserve(compressed_size + expanded_size, wait, pressure)
            .await?;
        let for_compressed = for_both.split_off(expanded_size);
        let patience = pressure.stall_timeout(self.limits.client_idle_timeout);
        let patience = Patience::new(memory, patience);
        let too_long = || {
            refuse_body(Malformed(
                "it is longer than it can be with the size that it announces",
            ))
        };
        let compressed = body
            .rest(start, compressed_size, too_long, &patience)
            .await?;
        check_size(compressed.len(), expanded_size).map_err(refuse_body)?;

        // This goes on if the client leaves, and then still needs the memory.
        let read = move || {
            let expanded = expand(&compressed);
            drop((compressed, for_compressed));
            (expanded.and_then(WriteRequest::read), for_both)
        };
        let (request, _memory) = if expanded_size <= MAX_BYTES_AT_ONCE {
            read()
        } else {
            task::spawn_blocking(read)
                .await
                .unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
        };
        let request = request.map_err(refuse_body)?;

        let mut samples = Unstored::new(&request, view);
        let writer = Writer::new(self.services);
        let outcome = writer.store(&mut samples).await;
        let Outcome {
            stored, failure, ..
        } = outcome;
        counted.stored.add(stored as u64);
        if let Some(refusal) = failure {
            // All of it comes again, and what was refused is only counted then.
            return Err(as_seen_with(refusal, view).into());
        }
        let refused = samples.refused;
        counted.refuse(&refused);
        if !refused.is_empty() {
            let text = refused.explain(stored, request.totals().samples);
            let refusal = Refusal::new("SERIES_REFUSED", format_args!("{text} See {GUIDE}"));
            let mut failure = Failure::from(refusal);
            failure.header = Some((SAMPLES_WRITTEN, HeaderValue::from(stored)));
            return Err(failure);
        }
        let mut response = self.response(StatusCode::NO_CONTENT, TEXT, String::new());
        let headers = response.headers_mut();
        headers.remove(header::CONTENT_TYPE);
        headers.insert(SAMPLES_WRITTEN, HeaderValue::from(stored));
        Ok(response)
    }
}

/// Fails unless a request has a message that Nova reads, compressed as it has to be.
///
/// The error says why.
fn check_headers(headers: &HeaderMap) -> Result<(), &'static str> {
    let text = |name| {
        let value: Option<&HeaderValue> = headers.get(name);
        value.and_then(|value| value.to_str().ok()).unwrap_or("")
    };
    let mut parts = text(header::CONTENT_TYPE).split(';').map(str::trim_ascii);
    let is_message = parts
        .next()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("application/x-protobuf"));
    if !is_message {
        return Err("this path only takes what Prometheus sends with remote_write");
    }
    let mut kinds = parts.filter_map(|part| {
        let (name, value) = part.split_once('=')?;
        let is_kind = name.trim_ascii().eq_ignore_ascii_case("proto");
        is_kind.then(|| value.trim_ascii().trim_matches('"'))
    });
    match kinds.next() {
        None | Some("prometheus.WriteRequest") => {}
        Some("io.prometheus.write.v2.Request") => {
            return Err(
                "Nova doesn't support remote write 2.0 yet. Remove protobuf_message from remote_write in prometheus.yml.",
            );
        }
        Some(_) => {
            return Err("Nova only understands prometheus.WriteRequest, of remote write 1.0");
        }
    }
    if !text(header::CONTENT_ENCODING).eq_ignore_ascii_case("snappy") {
        return Err("the request has to be compressed with Snappy, and say so in Content-Encoding");
    }
    Ok(())
}

fn refuse_body(Malformed(reason): Malformed) -> Failure {
    let message = format_args!("the body of the request is malformed: {reason}");
    Refusal::new("INVALID_ARGUMENT", message).into()
}

/// What was counted since the server started.
#[derive(Debug, Default)]
pub struct Metrics {
    last_request: Mutex<Option<Instant>>,
    stored: Counter,
    /// In the order of [`Reason::ALL`].
    refused: [Counter; Reason::ALL.len()],
}

impl Metrics {
    fn begin(&self) {
        *self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    fn refuse(&self, refused: &Refused) {
        for (reason, count) in refused.counts() {
            self.refused[reason as usize].add(count as u64);
        }
    }

    fn refused_samples(&self) -> u64 {
        let counts = Reason::ALL.into_iter().zip(&self.refused);
        counts
            .filter(|(reason, _)| !matches!(reason, Reason::Histogram | Reason::Exemplar))
            .map(|(_, count)| count.get())
            .sum()
    }

    /// Returns how long ago the last request came, and how many samples were refused. There is nothing to say if
    /// Prometheus never sent anything.
    pub fn describe(&self) -> Option<(Duration, u64)> {
        let last = *self
            .last_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some((last?.elapsed(), self.refused_samples()))
    }

    pub fn write(&self, text: &mut Exposition) {
        text.counters(
            "nova_prometheus_samples",
            "Samples that Prometheus sent, and what became of them.",
            [
                (&[("result", "stored")][..], self.stored.get()),
                (&[("result", "refused")][..], self.refused_samples()),
            ],
        );
        let labels = Reason::ALL.map(|reason| [("reason", reason.name())]);
        let counts = labels.iter().zip(&self.refused);
        text.counters(
            "nova_prometheus_refused",
            "Samples, native histograms, and exemplars from Prometheus that can't be stored.",
            counts.map(|(labels, count)| (&labels[..], count.get())),
        );
    }
}

/// The samples of a request that aren't stored yet.
///
/// They are read from the request when their turn comes, and once more if there would be too many series. If one series is
/// in a request twice, with different values for the same time, the last of them stays. Only if a part of them is refused
/// and stored again, it can be another.
struct Unstored<'a> {
    place: Place<'a>,
    refused: Refused,
}

/// A place between two samples.
#[derive(Clone)]
struct Place<'a> {
    /// The series that was begun.
    current: Option<(Series<'a>, Samples<'a>)>,
    rest: SeriesList<'a>,
    /// The only metrics that may be stored, if there is a limit.
    view: Option<&'a View>,
}

impl<'a> Unstored<'a> {
    fn new(request: &'a WriteRequest<'_>, view: Option<&'a View>) -> Self {
        let mut refused = Refused::default();
        let totals = request.totals();
        if totals.histograms + totals.exemplars > 0 {
            for series in request.series() {
                let totals = series.totals();
                refused.add(Reason::Histogram, series.metric(), totals.histograms);
                refused.add(Reason::Exemplar, series.metric(), totals.exemplars);
            }
        }
        Self {
            place: Place {
                current: None,
                rest: request.series(),
                view,
            },
            refused,
        }
    }
}

/// Samples of some series, as many as fit into one record.
struct Part<'a> {
    start: Place<'a>,
    samples: usize,
}

impl<'a> Place<'a> {
    /// Reads some samples of one series, and goes to the place behind them. There are none if the next series has none, or
    /// if it doesn't fit, and nothing at all at the end.
    ///
    /// `left` is the space in the record, and is less after this. A series that can't be stored is an error, and skipped.
    fn read(
        &mut self,
        left: &mut usize,
        records: &mut Vec<(SeriesKey, Point)>,
    ) -> Option<Result<(), (Series<'a>, Reason)>> {
        let (series, mut samples) = if let Some(current) = self.current.take() {
            current
        } else {
            let series = self.rest.next()?;
            (series, series.samples())
        };
        let key = match series.key() {
            Ok(key) => key,
            Err(reason) => return Some(Err((series, reason))),
        };
        if self
            .view
            .is_some_and(|view| !view.allows(key.metric.as_str()))
        {
            return Some(Err((series, Reason::NotAllowed)));
        }
        let size = PreparedWrite::point_size(&key);
        if size > PreparedWrite::MAX_BATCH_BYTES {
            return Some(Err((series, Reason::TooLong)));
        }
        while size <= *left
            && let Some(sample) = samples.next()
        {
            *left -= size;
            records.push((key.clone(), sample));
        }
        if samples.clone().next().is_some() {
            *left = 0;
            self.current = Some((series, samples));
        }
        Some(Ok(()))
    }
}

impl<'a> Source for Unstored<'a> {
    type Part = Part<'a>;

    fn next(&mut self) -> Option<Piece<Part<'a>>> {
        let start = self.place.clone();
        let mut left = PreparedWrite::MAX_BATCH_BYTES;
        let mut records = Vec::new();
        while left > 0
            && let Some(read) = self.place.read(&mut left, &mut records)
        {
            if let Err((series, reason)) = read {
                let samples = series.totals().samples;
                self.refused.add(reason, series.metric(), samples);
            }
        }
        (!records.is_empty()).then(|| piece(start, records))
    }

    fn series(&self, part: &Part<'a>) -> Vec<Piece<Part<'a>>> {
        let mut place = part.start.clone();
        let mut missing = part.samples;
        let mut left = PreparedWrite::MAX_BATCH_BYTES;
        let mut pieces = Vec::new();
        while missing > 0 {
            let start = place.clone();
            let mut records = Vec::new();
            let Some(read) = place.read(&mut left, &mut records) else {
                break;
            };
            if read.is_ok() && !records.is_empty() {
                missing = missing.saturating_sub(records.len());
                pieces.push(piece(start, records));
            }
        }
        pieces
    }

    fn refuse(&mut self, part: &Part<'a>, points: usize) {
        let Place {
            current, mut rest, ..
        } = part.start.clone();
        let series = current.map(|(series, _)| series).or_else(|| rest.next());
        let metric = series.and_then(|series| series.metric());
        self.refused.add(Reason::SeriesLimit, metric, points);
    }
}

fn piece(start: Place<'_>, records: Vec<(SeriesKey, Point)>) -> Piece<Part<'_>> {
    let samples = records.len();
    Piece {
        part: Part { start, samples },
        points: samples,
        write: PreparedWrite::batch(records).map_err(Refusal::from),
    }
}

#[cfg(test)]
#[path = "../../../prometheus/tests/reading/write.rs"]
pub mod write;

#[cfg(test)]
mod tests {
    use nova_engine::PreparedWrite;
    use nova_metrics::Exposition;
    use nova_prometheus::{Reason, Refused, WriteRequest};

    use super::{
        Metrics, Unstored,
        write::{Message, field, number, series},
    };
    use crate::{
        http::store::{Piece, Source},
        users::View,
    };

    #[test]
    fn every_sample_is_in_one_part() {
        let long = "x".repeat(200);
        let samples = |count: i32| (0..count).map(|time| (i64::from(time), f64::from(time)));
        let names: Vec<_> = (0..900).map(|name| name.to_string()).collect();
        let mut all = vec![
            series("none", &[], vec![]),
            series("a b", &[], samples(3).collect()),
            series("long", &[], samples(2_000).collect()),
            series("a b", &[], samples(4).collect()),
        ];
        for name in &names {
            let labels = [("a", name.as_str()), ("b", &long)];
            all.push(series("some", &labels, samples(3).collect()));
        }
        let mut message = Message(all).encode();
        let histogram = [series("h", &[], vec![]).encode(), field(4, &number(1, 5))];
        message.extend(field(1, &histogram.concat()));

        let request = WriteRequest::read(&message).unwrap();
        let mut unstored = Unstored::new(&request, None);
        let names_of = |pieces: &[Piece<_>]| -> Vec<String> {
            let writes = pieces.iter().map(|piece| piece.write.as_ref().unwrap());
            let series = writes.flat_map(PreparedWrite::series);
            series.map(ToString::to_string).collect()
        };
        let mut stored = Vec::new();
        while let Some(piece) = unstored.next() {
            // The same samples, if each series is stored for itself.
            let again = unstored.series(&piece.part);
            assert!(again.len() <= piece.points);
            assert_eq!(
                again.iter().map(|piece| piece.points).sum::<usize>(),
                piece.points
            );
            let names = names_of(&[piece]);
            assert_eq!(names_of(&again), names);
            stored.extend(names);
        }
        assert_eq!(stored.len(), 2_000 + 900 * 3);
        assert_eq!(stored.iter().filter(|name| *name == "long").count(), 2_000);
        let refused: Vec<_> = unstored.refused.counts().collect();
        assert_eq!(refused, [(Reason::MetricName, 7), (Reason::Histogram, 1)]);
    }

    #[test]
    fn samples_of_others_metrics_are_refused_and_the_rest_stored() {
        let samples = vec![(1, 1.0), (2, 2.0)];
        let all = vec![
            series("team_cpu", &[], samples.clone()),
            series("other_cpu", &[], samples.clone()),
            series("team_mem", &[("a", "b")], samples),
        ];
        let message = Message(all).encode();
        let request = WriteRequest::read(&message).unwrap();
        let view = View::of(&["team_*"]);
        let mut unstored = Unstored::new(&request, Some(&view));
        let mut stored = Vec::new();
        while let Some(piece) = unstored.next() {
            let series = piece.write.as_ref().unwrap().series();
            stored.extend(series.map(ToString::to_string));
        }
        stored.dedup();
        assert_eq!(stored, ["team_cpu", r#"team_mem{a="b"}"#]);
        let refused: Vec<_> = unstored.refused.counts().collect();
        assert_eq!(refused, [(Reason::NotAllowed, 2)]);
    }

    #[test]
    fn metrics_count_what_was_refused() {
        let metrics = Metrics::default();
        assert_eq!(metrics.describe(), None);
        metrics.begin();
        metrics.stored.add(10);
        let mut refused = Refused::default();
        refused.add(Reason::Labels, Some("a"), 2);
        refused.add(Reason::SeriesLimit, Some("a"), 3);
        refused.add(Reason::Exemplar, Some("a"), 4);
        metrics.refuse(&refused);
        assert_eq!(metrics.describe().unwrap().1, 5);
        let mut text = Exposition::default();
        metrics.write(&mut text);
        let text = text.finish();
        for line in [
            "nova_prometheus_samples_total{result=\"stored\"} 10\n",
            "nova_prometheus_samples_total{result=\"refused\"} 5\n",
            "nova_prometheus_refused_total{reason=\"labels\"} 2\n",
            "nova_prometheus_refused_total{reason=\"exemplar\"} 4\n",
            "nova_prometheus_refused_total{reason=\"histogram\"} 0\n",
        ] {
            assert!(text.contains(line), "{line}: {text}");
        }
    }
}
