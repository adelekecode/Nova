//! Points as JSON: a list of series, as `series` holds them in the answer to a query.

use std::{borrow::Cow, fmt};

use nova_types::{InvalidLabels, LabelSet, MetricName, Point, SeriesKey};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeSeed, Error, IgnoredAny, IntoDeserializer, MapAccess, SeqAccess, Visitor},
};

use super::points::{Builder, Malformed, Points};
use crate::commands::Refusal;

/// Reads the points of several series. They can be in any order, and a series can be there more than once.
pub fn parse_json(text: &str) -> Result<Points, Malformed> {
    let mut reader = Reader {
        builder: Builder::default(),
        refusal: None,
    };
    let mut json = serde_json::Deserializer::from_str(text);
    let result = DeserializeSeed::deserialize(&mut reader, &mut json).and_then(|()| json.end());
    match result {
        Ok(()) => Ok(reader.builder.finish()),
        Err(error) => Err(Malformed {
            refusal: reader.refusal.unwrap_or_else(|| {
                let message = format!("the JSON is malformed: {error}");
                Refusal::new("INVALID_ARGUMENT", message)
            }),
            line: error.line().max(1),
        }),
    }
}

/// Passes on each series as soon as it is complete, so that the points aren't in memory twice.
struct Reader {
    builder: Builder,
    /// Why a series was refused that is fine as JSON.
    refusal: Option<Refusal>,
}

impl Reader {
    fn add(&mut self, series: Series<'_>) -> Result<(), Refusal> {
        let metric = MetricName::new(series.metric);
        let metric = metric.map_err(|error| Refusal::new("INVALID_METRIC", error))?;
        let labels = series.labels.0;
        let labels = labels.map_err(|error| Refusal::new("INVALID_LABELS", error))?;
        let number = self.builder.series(&SeriesKey { metric, labels })?;
        for Entry(point) in series.points {
            self.builder.add(number, point);
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for &mut Reader {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, json: D) -> Result<(), D::Error> {
        json.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for &mut Reader {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a list of series")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut all: A) -> Result<(), A::Error> {
        while let Some(series) = all.next_element::<Series<'_>>()? {
            if let Err(refusal) = self.add(series) {
                self.refusal = Some(refusal);
                return Err(Error::custom("a series can't be written"));
            }
        }
        Ok(())
    }
}

/// Other fields are refused, because a misspelled `labels` would write to another series.
#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a series with `metric`, `labels`, and `points`"
)]
struct Series<'a> {
    #[serde(borrow)]
    metric: Cow<'a, str>,
    #[serde(default)]
    labels: Labels,
    points: Vec<Entry>,
}

struct Labels(Result<LabelSet, InvalidLabels>);

impl Default for Labels {
    fn default() -> Self {
        Self(Ok(LabelSet::default()))
    }
}

impl<'de> Deserialize<'de> for Labels {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        struct Reader;

        impl<'de> Visitor<'de> for Reader {
            type Value = Labels;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("labels, such as {\"host\": \"web-01\"}")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut all: A) -> Result<Labels, A::Error> {
                // This also refuses names that are there twice, of which a map would keep one.
                let mut failure = None;
                let labels = std::iter::from_fn(|| match all.next_entry::<String, String>() {
                    Ok(label) => label,
                    Err(error) => {
                        failure = Some(error);
                        None
                    }
                });
                let labels = LabelSet::new(labels);
                if let Some(error) = failure {
                    return Err(error);
                }
                if labels.is_err() {
                    while all.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                }
                Ok(Labels(labels))
            }
        }

        json.deserialize_map(Reader)
    }
}

/// A time and a value, as `[1700000000000, 42.5]`.
struct Entry(Point);

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        let (timestamp, Value(value)) = <(i64, Value)>::deserialize(json)?;
        Ok(Self(Point::new(timestamp, value)))
    }
}

struct Value(f64);

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(json: D) -> Result<Self, D::Error> {
        struct Reader;

        impl Visitor<'_> for Reader {
            type Value = Value;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number, \"NaN\", \"inf\", or \"-inf\"")
            }

            fn visit_f64<E: Error>(self, value: f64) -> Result<Value, E> {
                Ok(Value(value))
            }

            fn visit_u64<E: Error>(self, value: u64) -> Result<Value, E> {
                f64::deserialize(value.into_deserializer()).map(Value)
            }

            fn visit_i64<E: Error>(self, value: i64) -> Result<Value, E> {
                f64::deserialize(value.into_deserializer()).map(Value)
            }

            fn visit_str<E: Error>(self, text: &str) -> Result<Value, E> {
                match text {
                    "NaN" => Ok(Value(f64::NAN)),
                    "inf" => Ok(Value(f64::INFINITY)),
                    "-inf" => Ok(Value(f64::NEG_INFINITY)),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(text), &self)),
                }
            }
        }

        json.deserialize_any(Reader)
    }
}

#[cfg(test)]
mod tests {
    use super::parse_json;
    use crate::http::points::parse_lines;

    #[test]
    fn json_and_lines_have_the_same_meaning() {
        let json = r#" [
            {"points": [[5, 1], [4, -0.0], [5, 2.5e-3]], "metric": "cpu", "labels": {"b": "ü\"", "a": "1"}},
            {"metric": "mem", "points": [[-7, 12345678901234567890], [1, "NaN"], [2, "inf"], [3, "-inf"]]},
            {"metric": "cpu", "labels": {"a": "1", "b": "ü\""}, "points": [[4, 9007199254740993]]},
            {"metric": "none", "points": []}
        ] "#;
        let lines = "cpu{a=\"1\",b=\"ü\\\"\"} 5 0.0025\ncpu{a=\"1\",b=\"ü\\\"\"} 4 9007199254740993\n\
                     mem -7 12345678901234567890\nmem 1 NaN\nmem 2 inf\nmem 3 -inf";
        let (json, lines) = (parse_json(json).unwrap(), parse_lines(lines).unwrap());
        assert_eq!(json.to_lines(), lines.to_lines());
        assert_eq!(json.to_lines().len(), 6);
        assert!(parse_json("[]").unwrap().to_lines().is_empty());
    }

    #[test]
    fn nothing_is_guessed() {
        let labels = |text: &str| format!(r#"[{{"metric": "a", "labels": {text}, "points": []}}]"#);
        let points = |text: &str| format!(r#"[{{"metric": "a", "points": {text}}}]"#);
        let many: Vec<_> = (0..1000)
            .map(|number| format!("\"a{number}\": \"b\""))
            .collect();
        for (text, code) in [
            (r#"{"series": []}"#.to_owned(), "INVALID_ARGUMENT"),
            ("[] []".to_owned(), "INVALID_ARGUMENT"),
            ("[".to_owned(), "INVALID_ARGUMENT"),
            (r#"[{"metric": "a"}]"#.to_owned(), "INVALID_ARGUMENT"),
            (r#"[{"points": []}]"#.to_owned(), "INVALID_ARGUMENT"),
            (
                r#"[{"metric": "a", "lables": {}, "points": []}]"#.to_owned(),
                "INVALID_ARGUMENT",
            ),
            (
                r#"[{"metric": "a", "metric": "b", "points": []}]"#.to_owned(),
                "INVALID_ARGUMENT",
            ),
            (
                r#"[{"metric": "a b", "points": []}]"#.to_owned(),
                "INVALID_METRIC",
            ),
            (labels(r#"{"a": "1", "a": "1"}"#), "INVALID_LABELS"),
            (labels(r#"{"a": ""}"#), "INVALID_LABELS"),
            (labels(r#"{"a-b": "1"}"#), "INVALID_LABELS"),
            (labels(r#"{"__name__": "b"}"#), "INVALID_LABELS"),
            (labels(&format!("{{{}}}", many.join(","))), "INVALID_LABELS"),
            (labels(r#"{"a": 1}"#), "INVALID_ARGUMENT"),
            (labels("null"), "INVALID_ARGUMENT"),
            (points("[[1]]"), "INVALID_ARGUMENT"),
            (points("[[1, 2, 3]]"), "INVALID_ARGUMENT"),
            (points("[[1.5, 2]]"), "INVALID_ARGUMENT"),
            (points(r#"[["now", 2]]"#), "INVALID_ARGUMENT"),
            (points("[[9223372036854775808, 2]]"), "INVALID_ARGUMENT"),
            (points("[[1, null]]"), "INVALID_ARGUMENT"),
            (points(r#"[[1, "2"]]"#), "INVALID_ARGUMENT"),
            (points(r#"[[1, "nan"]]"#), "INVALID_ARGUMENT"),
            (points("[[1, 1e999]]"), "INVALID_ARGUMENT"),
        ] {
            let error = parse_json(&text).expect_err(&text);
            assert_eq!(error.refusal.code, code, "{text}");
            assert_eq!(error.line, 1, "{text}");
        }
        assert_eq!(parse_json("[\n\n{\"metric\": 5}]").unwrap_err().line, 3);
    }

    #[test]
    fn deep_lists_are_no_problem() {
        assert!(parse_json(&"[".repeat(1_000_000)).is_err());
    }
}
