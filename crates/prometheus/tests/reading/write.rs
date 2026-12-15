//! Writes messages, for tests.

/// A series as a test describes it.
#[derive(Clone, Debug)]
pub struct Series {
    pub labels: Vec<(String, String)>,
    pub samples: Vec<(i64, f64)>,
}

pub fn series(name: &str, labels: &[(&str, &str)], samples: Vec<(i64, f64)>) -> Series {
    let labels = [("__name__", name)]
        .into_iter()
        .chain(labels.iter().copied());
    Series {
        labels: labels
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        samples,
    }
}

#[derive(Debug)]
pub struct Message(pub Vec<Series>);

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        let series = self.0.iter().map(|series| field(1, &series.encode()));
        series.collect::<Vec<_>>().concat()
    }
}

impl Series {
    pub fn encode(&self) -> Vec<u8> {
        let labels = self.labels.iter().map(|(name, value)| {
            let label = [field(1, name.as_bytes()), field(2, value.as_bytes())];
            field(1, &label.concat())
        });
        let samples = self.samples.iter().map(|(time, value)| {
            let value = [&[0x09][..], &value.to_le_bytes()].concat();
            field(2, &[value, number(2, time.cast_unsigned())].concat())
        });
        labels.chain(samples).collect::<Vec<_>>().concat()
    }
}

/// A field that has bytes, such as a text or another message.
pub fn field(id: u64, bytes: &[u8]) -> Vec<u8> {
    let mut written = varint(id << 3 | 2);
    written.extend(varint(bytes.len() as u64));
    written.extend_from_slice(bytes);
    written
}

/// A field that has a number.
pub fn number(id: u64, value: u64) -> Vec<u8> {
    [varint(id << 3), varint(value)].concat()
}

fn varint(mut number: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while number >= 0x80 {
        bytes.push(number.to_le_bytes()[0] | 0x80);
        number >>= 7;
    }
    bytes.push(number.to_le_bytes()[0]);
    bytes
}
