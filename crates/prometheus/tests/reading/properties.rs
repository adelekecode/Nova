//! The same for random messages and bytes.

use nova_prometheus::{WriteRequest, announced_size, check_size, expand};
use proptest::{collection::vec, num::f64::ANY, prelude::*};

use super::write::{Message, Series};

fn message() -> impl Strategy<Value = Message> {
    let label = ("[a-z_]{0,3}", "\\PC{0,4}");
    let series = (vec(label, 0..5), vec((any::<i64>(), ANY), 0..5));
    vec(
        series.prop_map(|(labels, samples)| Series { labels, samples }),
        0..6,
    )
    .prop_map(Message)
}

proptest! {
    #[test]
    fn what_was_written_is_read(message in message()) {
        let bytes = message.encode();
        let request = WriteRequest::read(&bytes).unwrap();
        prop_assert_eq!(request.totals().series, message.0.len());
        for (found, written) in request.series().zip(&message.0) {
            let samples: Vec<_> = found
                .samples()
                .map(|point| (point.timestamp, point.value.to_bits()))
                .collect();
            let expected: Vec<_> = written
                .samples
                .iter()
                .map(|(time, value)| (*time, value.to_bits()))
                .collect();
            prop_assert_eq!(samples, expected);
            if let Ok(key) = found.key() {
                let mut labels: Vec<_> = key.labels.iter().collect();
                labels.push(("__name__", key.metric.as_str()));
                labels.sort_unstable();
                let written = written.labels.iter().filter(|(_, value)| !value.is_empty());
                let mut expected: Vec<_> = written
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                expected.sort_unstable();
                prop_assert_eq!(labels, expected);
            }
        }
    }

    /// A message that was cut or changed is read or refused, and never causes a panic.
    #[test]
    fn damage_never_causes_a_panic(message in message(), changes in vec((any::<prop::sample::Index>(), any::<u8>()), 1..4)) {
        let mut bytes = message.encode();
        for (position, byte) in changes {
            if !bytes.is_empty() {
                let position = position.index(bytes.len());
                if byte == 0 {
                    bytes.truncate(position);
                } else {
                    bytes[position] ^= byte;
                }
            }
        }
        if let Ok(request) = WriteRequest::read(&bytes) {
            let mut samples = 0;
            for series in request.series() {
                samples += series.samples().count();
                let _ = series.key();
            }
            prop_assert_eq!(samples, request.totals().samples);
        }
    }

    #[test]
    fn bodies_are_expanded_or_refused(bytes in vec(any::<u8>(), 0..200)) {
        if let Ok(Some(size)) = announced_size(&bytes)
            && check_size(bytes.len(), size).is_ok()
            && let Ok(expanded) = expand(&bytes)
        {
            prop_assert_eq!(expanded.len(), size);
        }
    }
}
