//! A message from Prometheus is read without panicking, or refused as a whole. Nothing in it disappears without being
//! counted, and every series that is accepted is one that Nova can store.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_prometheus::{Refused, Totals, WriteRequest};
use nova_types::SeriesKey;

fuzz_target!(|message: &[u8]| {
    let Ok(request) = WriteRequest::read(message) else {
        return;
    };
    let mut found = Totals::default();
    let mut refused = Refused::default();
    for (series, again) in request.series().zip(request.series()) {
        let Totals {
            samples,
            histograms,
            exemplars,
            ..
        } = series.totals();
        assert_eq!(series.samples().count(), samples);
        found.series += 1;
        found.samples += samples;
        found.histograms += histograms;
        found.exemplars += exemplars;
        assert!(
            series
                .samples()
                .zip(again.samples())
                .all(|(one, other)| one.timestamp == other.timestamp
                    && one.value.to_bits() == other.value.to_bits())
        );
        assert_eq!(series.key(), again.key());
        match series.key() {
            Ok(key) => {
                assert_eq!(key.labels.check_writable(), Ok(()));
                assert_eq!(key.to_string().parse::<SeriesKey>(), Ok(key));
            }
            Err(reason) => refused.add(reason, series.metric(), samples),
        }
    }
    assert_eq!(found, request.totals());
    let text = refused.explain(0, found.samples);
    assert!(!text.contains(char::is_control) && text.len() < 12_000);
});
