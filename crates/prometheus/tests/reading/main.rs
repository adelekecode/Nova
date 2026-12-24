//! Messages as Prometheus writes them, and others that it never would.

mod properties;
mod write;

use nova_prometheus::{Reason, Refused, Totals, WriteRequest, expand};
use nova_types::{MAX_LABELS, MAX_WRITTEN_SERIES_BYTES, STALE_MARKER};
use write::{Message, field, number, series};

/// Returns the series with their samples, as Nova would write them, or why not.
fn read(message: &[u8]) -> Vec<Result<String, Reason>> {
    let request = WriteRequest::read(message).unwrap();
    let series = request.series().map(|series| {
        let key = series.key()?;
        let samples = series
            .samples()
            .map(|point| format!(" {}={}", point.timestamp, point.value));
        Ok(format!("{key}{}", samples.collect::<String>()))
    });
    series.collect()
}

#[test]
fn reads_what_prometheus_sends() {
    // Written by hand from the description of the format, so that a mistake in `write.rs` can't hide one here.
    let message = [
        &b"\x0a\x2f"[..],
        b"\x0a\x0e\x0a\x08__name__\x12\x02up",
        b"\x0a\x0b\x0a\x03job\x12\x04node",
        b"\x12\x10\x09\x00\x00\x00\x00\x00\x00\xf0\x3f\x10\x80\xd0\x95\xff\xbc\x31",
    ]
    .concat();
    assert_eq!(
        read(&message),
        [Ok("up{job=\"node\"} 1700000000000=1".to_owned())]
    );
    // The same, compressed as one literal.
    let length = u8::try_from(message.len()).unwrap();
    let body = [&[length, (length - 1) << 2], &message[..]].concat();
    assert_eq!(expand(&body), Ok(message));
}

#[test]
fn the_order_of_labels_and_fields_does_not_matter() {
    let label = |name, value| field(1, &[field(1, name), field(2, value)].concat());
    let sample = |value: f64, time: i64| {
        let value = [&[0x09][..], &value.to_le_bytes()].concat();
        field(2, &[value, number(2, time.cast_unsigned())].concat())
    };
    let parts = [
        sample(1.0, 5),
        label(b"z", b"1"),
        number(99, 7),
        label(b"__name__", b"cpu"),
        sample(-2.5, -5),
        field(98, b"something new"),
        label(b"a", b"2"),
        // Not there, as Prometheus sees it.
        label(b"empty", b""),
    ];
    let message = [field(3, b"a description"), field(1, &parts.concat())].concat();
    let expected = "cpu{a=\"2\",z=\"1\"} 5=1 -5=-2.5";
    assert_eq!(read(&message), [Ok(expected.to_owned())]);
}

#[test]
fn missing_and_repeated_fields_mean_what_the_format_says() {
    // A value of 0 is left out, and the last one counts.
    let name = [field(1, b"x"), field(2, b"cpu"), field(1, b"__name__")].concat();
    let message = field(1, &[field(1, &name), field(2, b"")].concat());
    assert_eq!(read(&message), [Ok("cpu 0=0".to_owned())]);
    assert_eq!(read(b""), []);
}

#[test]
fn every_bit_of_a_value_is_kept() {
    let values = [
        STALE_MARKER,
        0x7ff8_0000_0000_0001,
        0xffff_ffff_ffff_ffff,
        (-0.0_f64).to_bits(),
        f64::INFINITY.to_bits(),
        1,
    ];
    let samples = (0..).zip(values.map(f64::from_bits)).collect();
    let message = Message(vec![series("cpu", &[], samples)]).encode();
    let request = WriteRequest::read(&message).unwrap();
    let found: Vec<_> = request
        .series()
        .flat_map(|series| series.samples())
        .map(|point| point.value.to_bits())
        .collect();
    assert_eq!(found, values);
}

#[test]
fn series_that_nova_cannot_store_have_a_reason() {
    // "cpu", "a", and two bytes for the label: the rest is the value.
    let longest = "x".repeat(MAX_WRITTEN_SERIES_BYTES - 3 - 1 - 2);
    let long = "x".repeat(MAX_WRITTEN_SERIES_BYTES - 3 - 1 - 2 + 1);
    let metric = "x".repeat(MAX_WRITTEN_SERIES_BYTES + 1);
    let names: Vec<_> = (0..=MAX_LABELS)
        .map(|number| format!("label_{number}"))
        .collect();
    let labels: Vec<_> = names.iter().map(|name| (name.as_str(), "1")).collect();
    for (name, labels, expected) in [
        ("cpu", &labels[..MAX_LABELS], None),
        ("cpu", &labels, Some(Reason::Labels)),
        ("cpu", &[("a", longest.as_str())], None),
        ("cpu", &[("a", &long)], Some(Reason::TooLong)),
        ("cpu", &[(&long, "a")], Some(Reason::TooLong)),
        (&metric, &[], Some(Reason::TooLong)),
        ("http.requests:rate-5m", &[], None),
        ("http requests", &[], Some(Reason::MetricName)),
        ("", &[("a", "b")], Some(Reason::MetricName)),
        // Any text is a name or a value.
        ("cpu", &[("http.method", "b"), ("1 x", "y")], None),
        ("cpu", &[("", "b")], Some(Reason::LabelName)),
        ("cpu", &[("a", "b\nc\0")], None),
        ("cpu", &[("a", "é \"\\ 漢")], None),
        ("cpu", &[("a", "b"), ("a", "b")], Some(Reason::Malformed)),
        ("cpu", &[("__name__", "memory")], Some(Reason::Malformed)),
        // Without a value, it is as if the label weren't there.
        ("cpu", &[("a", "b"), ("a", ""), ("", "")], None),
    ] {
        let message = Message(vec![series(name, labels, vec![(1, 1.0)])]).encode();
        let request = WriteRequest::read(&message).unwrap();
        let found = request.series().next().unwrap();
        assert_eq!(found.key().err(), expected, "{name} {labels:?}");
    }
}

#[test]
fn malformed_messages_are_refused_as_a_whole() {
    let good = Message(vec![series("cpu", &[("a", "b")], vec![(1, 1.0), (2, 2.0)])]).encode();
    for (what, message) in [
        ("a cut number", b"\x80".to_vec()),
        (
            "a number with 65 bits",
            [&[0x08][..], &[0xff; 9], &[0x02]].concat(),
        ),
        (
            "a number with 11 bytes",
            [&[0x08][..], &[0x80; 10], &[0x00]].concat(),
        ),
        ("a length beyond the end", b"\x0a\x05abcd".to_vec()),
        (
            "a length beyond everything",
            [&[0x0a][..], &[0xff; 9], &[0x01]].concat(),
        ),
        ("the field 0", b"\x00\x00".to_vec()),
        ("a group", b"\x0b\x0c".to_vec()),
        ("a kind that doesn't exist", b"\x0e\x00".to_vec()),
        (
            "a field number that is too large",
            b"\x82\x80\x80\x80\x80\x01\x00".to_vec(),
        ),
        ("a series that is a number", b"\x08\x01".to_vec()),
        ("a sample with a text", field(1, &field(2, &field(1, b"1")))),
        (
            "a time with a fraction",
            field(1, &field(2, b"\x11\0\0\0\0\0\0\0\0")),
        ),
        (
            "a name that isn't text",
            field(1, &field(1, &field(1, b"\xff"))),
        ),
        ("a histogram that is a number", field(1, &number(4, 1))),
    ] {
        // Nothing before it is read either.
        let message = [good.clone(), message].concat();
        assert!(WriteRequest::read(message).is_err(), "{what}");
    }
    // Whatever is skipped has to be whole as well.
    assert!(WriteRequest::read(field(3, b"\xff\xff")).is_ok());
    assert!(WriteRequest::read(&b"\x1a\x03\xff\xff"[..]).is_err());
}

#[test]
fn nothing_disappears_without_being_counted() {
    let histogram = [
        series("cpu", &[], vec![(1, 1.0)]).encode(),
        field(4, b"\x08\x01"),
    ]
    .concat();
    let exemplars = [field(3, b""), field(3, b"")].concat();
    let message = [field(1, &histogram), field(1, &exemplars)].concat();
    let request = WriteRequest::read(&message).unwrap();
    let expected = Totals {
        series: 2,
        samples: 1,
        histograms: 1,
        exemplars: 2,
    };
    assert_eq!(request.totals(), expected);
    let each: Vec<_> = request.series().map(|series| series.totals()).collect();
    assert_eq!((each[0].samples, each[0].histograms), (1, 1));
    assert_eq!((each[1].samples, each[1].exemplars), (0, 2));
}

#[test]
fn errors_start_with_numbers_and_stay_on_one_line() {
    let mut refused = Refused::default();
    assert!(refused.is_empty());
    refused.add(Reason::Labels, Some("kube_pod_labels"), 1);
    refused.add(Reason::Labels, Some("another"), 2);
    refused.add(Reason::MetricName, Some("http\nrequests \"x\""), 1);
    refused.add(Reason::MetricName, None, 1);
    refused.add(Reason::Exemplar, Some("cpu"), 0);
    assert!(!refused.is_empty());
    let text = refused.explain(1995, 2000);
    let expected = format!(
        "Nova stored 1995 of 2000 samples. Refused: 3 samples in 2 series, such as kube_pod_labels (more than \
         {MAX_LABELS} labels); 2 samples in 2 series, such as \"http\\nrequests \\\"x\\\"\" (a metric without a name, or \
         with one that has other characters than letters, digits, and _ . - :)."
    );
    assert_eq!(text, expected);
    let counts: Vec<_> = refused.counts().collect();
    assert_eq!(counts, [(Reason::Labels, 3), (Reason::MetricName, 2)]);

    // The numbers and the first reasons are within what Prometheus logs, however long the names are.
    let mut refused = Refused::default();
    for reason in Reason::ALL {
        refused.add(reason, Some(&"\u{1}".repeat(10_000)), usize::MAX / 2);
    }
    let text = refused.explain(0, usize::MAX);
    assert!(text.len() < 10_000 && !text.contains(char::is_control));
    let names = Reason::ALL.map(Reason::name);
    let expected = Reason::ALL.iter().enumerate();
    assert!(
        expected
            .clone()
            .all(|(index, reason)| *reason as usize == index)
    );
    assert!(names.iter().all(|name| name.len() < 20));
}

/// People look up the reason that a metric names.
#[test]
fn every_reason_is_documented() {
    let documentation = include_str!("../../../../docs/PROMETHEUS.md");
    for reason in Reason::ALL {
        let name = reason.name();
        assert!(documentation.contains(&format!("`{name}`")), "{name}");
    }
}
