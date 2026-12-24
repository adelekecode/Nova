use std::fmt::{self, Display, Write};

use crate::Distribution;

/// Label names with their values.
pub type Labels<'a> = &'a [(&'a str, &'a str)];

/// Writes metrics in the [OpenMetrics] 1.0 text format, which Prometheus and most other monitoring
/// systems read.
///
/// All values of one metric have to be written together, and each metric only once. Names are used as they
/// are, and everything else is escaped.
///
/// [OpenMetrics]: https://prometheus.io/docs/specs/om/open_metrics_spec/
#[derive(Debug, Default)]
pub struct Exposition(String);

impl Exposition {
    /// The media type of the finished text.
    pub const CONTENT_TYPE: &'static str =
        "application/openmetrics-text; version=1.0.0; charset=utf-8";

    /// Writes a number that only grows. `_total` is added to the name.
    pub fn counter(&mut self, name: &str, help: &str, value: impl Display) {
        self.counters(name, help, [(&[] as Labels, value)]);
    }

    /// Writes a counter that has a value for each of several sets of labels.
    pub fn counters<'a>(
        &mut self,
        name: &str,
        help: &str,
        values: impl IntoIterator<Item = (Labels<'a>, impl Display)>,
    ) {
        debug_assert!(!name.ends_with("_total"), "{name} would end with it twice");
        self.describe(name, "counter", help);
        for (labels, value) in values {
            self.sample(name, "_total", labels, None, value);
        }
    }

    /// Writes a number that can go up and down.
    pub fn gauge(&mut self, name: &str, help: &str, value: impl Display) {
        self.gauges(name, help, [(&[] as Labels, value)]);
    }

    /// Writes a gauge that has a value for each of several sets of labels.
    pub fn gauges<'a>(
        &mut self,
        name: &str,
        help: &str,
        values: impl IntoIterator<Item = (Labels<'a>, impl Display)>,
    ) {
        self.describe(name, "gauge", help);
        for (labels, value) in values {
            self.sample(name, "", labels, None, value);
        }
    }

    /// Writes facts that don't change while the program runs. `_info` is added to the name.
    pub fn info(&mut self, name: &str, help: &str, facts: Labels) {
        self.describe(name, "info", help);
        self.sample(name, "_info", facts, None, 1);
    }

    /// Writes how values are distributed.
    pub fn histogram(&mut self, name: &str, help: &str, values: &impl Distribution) {
        self.histograms(name, help, [(&[] as Labels, values)]);
    }

    /// Writes a histogram for each of several sets of labels.
    pub fn histograms<'a, D: Distribution + 'a>(
        &mut self,
        name: &str,
        help: &str,
        values: impl IntoIterator<Item = (Labels<'a>, &'a D)>,
    ) {
        self.describe(name, "histogram", help);
        for (labels, values) in values {
            let (buckets, count, sum) = values.cumulative();
            for (bound, count) in buckets {
                // This keeps the `.0` of whole numbers, as the format asks for.
                let bound = format!("{bound:?}");
                self.sample(name, "_bucket", labels, Some(&bound), count);
            }
            self.sample(name, "_bucket", labels, Some("+Inf"), count);
            self.sample(name, "_count", labels, None, count);
            self.sample(name, "_sum", labels, None, sum);
        }
    }

    /// Returns the complete text.
    #[must_use]
    pub fn finish(mut self) -> String {
        self.0.push_str("# EOF\n");
        self.0
    }

    fn describe(&mut self, name: &str, kind: &str, help: &str) {
        self.write(format_args!("# TYPE {name} {kind}\n# HELP {name} "));
        self.escape(help);
        self.0.push('\n');
    }

    fn sample(
        &mut self,
        name: &str,
        suffix: &str,
        labels: Labels,
        bound: Option<&str>,
        value: impl Display,
    ) {
        self.write(format_args!("{name}{suffix}"));
        let mut separator = '{';
        for (label, text) in labels
            .iter()
            .copied()
            .chain(bound.map(|bound| ("le", bound)))
        {
            self.write(format_args!("{separator}{label}=\""));
            self.escape(text);
            self.0.push('"');
            separator = ',';
        }
        if separator == ',' {
            self.0.push('}');
        }
        self.write(format_args!(" {value}\n"));
    }

    fn escape(&mut self, text: &str) {
        for character in text.chars() {
            match character {
                '\\' => self.0.push_str(r"\\"),
                '"' => self.0.push_str(r#"\""#),
                '\n' => self.0.push_str(r"\n"),
                other => self.0.push(other),
            }
        }
    }

    fn write(&mut self, arguments: fmt::Arguments) {
        self.0
            .write_fmt(arguments)
            .expect("writing to a string never fails");
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::Exposition;
    use crate::{Durations, Sizes};

    #[test]
    fn every_kind_of_metric_is_written_in_the_standard_format() {
        let sizes = Sizes::default();
        sizes.record(1);
        sizes.record(700);
        let mut text = Exposition::default();
        text.info("app", "About the app.", &[("version", "1.2"), ("os", "x")]);
        text.counter("jobs", "Finished jobs.", 7);
        text.counters(
            "failures",
            "Failed jobs.",
            [(&[("code", "IO")][..], 2), (&[("code", "FULL")][..], 1)],
        );
        text.gauge("load_ratio", "Current load.", 0.5);
        text.histogram("group_jobs", "Jobs in each group.", &sizes);
        let expected = r#"# TYPE app info
# HELP app About the app.
app_info{version="1.2",os="x"} 1
# TYPE jobs counter
# HELP jobs Finished jobs.
jobs_total 7
# TYPE failures counter
# HELP failures Failed jobs.
failures_total{code="IO"} 2
failures_total{code="FULL"} 1
# TYPE load_ratio gauge
# HELP load_ratio Current load.
load_ratio 0.5
# TYPE group_jobs histogram
# HELP group_jobs Jobs in each group.
group_jobs_bucket{le="1.0"} 1
group_jobs_bucket{le="2.0"} 1
group_jobs_bucket{le="5.0"} 1
group_jobs_bucket{le="10.0"} 1
group_jobs_bucket{le="20.0"} 1
group_jobs_bucket{le="50.0"} 1
group_jobs_bucket{le="100.0"} 1
group_jobs_bucket{le="200.0"} 1
group_jobs_bucket{le="500.0"} 1
group_jobs_bucket{le="1000.0"} 2
group_jobs_bucket{le="+Inf"} 2
group_jobs_count 2
group_jobs_sum 701
# EOF
"#;
        assert_eq!(text.finish(), expected);
    }

    #[test]
    fn labels_come_before_the_bounds_of_buckets() {
        let durations = Durations::default();
        durations.record(Duration::from_micros(200));
        let mut text = Exposition::default();
        text.histograms("t_seconds", "T.", [(&[("job", "a")][..], &durations)]);
        let text = text.finish();
        for line in [
            "t_seconds_bucket{job=\"a\",le=\"0.0001\"} 0",
            "t_seconds_bucket{job=\"a\",le=\"0.00025\"} 1",
            "t_seconds_bucket{job=\"a\",le=\"60.0\"} 1",
            "t_seconds_count{job=\"a\"} 1",
            "t_seconds_sum{job=\"a\"} 0.0002",
        ] {
            assert!(text.lines().any(|found| found == line), "{line} in {text}");
        }
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "jobs_total would end with it twice")]
    fn a_counter_is_named_without_total() {
        Exposition::default().counter("jobs_total", "Finished jobs.", 7);
    }

    #[test]
    fn text_cannot_break_out_of_its_place() {
        let mut text = Exposition::default();
        text.gauges("g", "a\nb", [(&[("l", "q\"\\\n} 1")][..], 1)]);
        assert_eq!(
            text.finish(),
            "# TYPE g gauge\n# HELP g a\\nb\ng{l=\"q\\\"\\\\\\n} 1\"} 1\n# EOF\n"
        );
    }
}
