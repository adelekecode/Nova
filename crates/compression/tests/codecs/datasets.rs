//! Columns that resemble real ones, shared by the ratio test and the decoding benchmark. They are
//! the same on every run.

const POINTS: i32 = 4_096;
const START: i64 = 1_700_000_000_000;

pub struct Dataset {
    pub name: &'static str,
    pub timestamps: Vec<i64>,
    pub values: Vec<f64>,
}

pub fn datasets() -> [Dataset; 9] {
    [
        regular(),
        jittered(),
        constant(),
        slowly_changing(),
        one_decimal(),
        two_decimals(),
        counter(),
        full_precision(),
        random(),
    ]
}

/// A counter read exactly once per second.
fn regular() -> Dataset {
    Dataset {
        name: "regular",
        timestamps: (0..POINTS).map(second).collect(),
        values: (0..POINTS).map(|index| f64::from(index * 5)).collect(),
    }
}

/// A percentage that jumps around, read up to 20 ms late.
fn jittered() -> Dataset {
    let mut random = Random::new();
    let (timestamps, values) = (0..POINTS)
        .map(|index| {
            let late = i64::from(random.below(21));
            (second(index) + late, f64::from(random.below(101)))
        })
        .unzip();
    Dataset {
        name: "jittered",
        timestamps,
        values,
    }
}

/// Columns in which nothing changes.
fn constant() -> Dataset {
    Dataset {
        name: "constant",
        timestamps: (0..POINTS).map(|_| START).collect(),
        values: (0..POINTS).map(|_| 42.5).collect(),
    }
}

/// A temperature in steps of 0.25, read every 10 seconds with 1 reading in 100 missing.
fn slowly_changing() -> Dataset {
    let mut random = Random::new();
    let (mut timestamp, mut quarters) = (START, 80);
    let (timestamps, values) = (0..POINTS)
        .map(|_| {
            timestamp += if random.below(100) == 0 {
                20_000
            } else {
                10_000
            };
            if random.below(4) == 0 {
                quarters += random.below(3) - 1;
            }
            (timestamp, f64::from(quarters) / 4.0)
        })
        .unzip();
    Dataset {
        name: "slowly changing",
        timestamps,
        values,
    }
}

/// A sensor with one decimal place that changes a little each time.
fn one_decimal() -> Dataset {
    let mut random = Random::new();
    let mut tenths = 215;
    every_ten_seconds("one decimal", || {
        tenths += random.below(11) - 5;
        f64::from(tenths) / 10.0
    })
}

/// A price in cents that moves by up to 20 cents.
fn two_decimals() -> Dataset {
    let mut random = Random::new();
    let mut cents = 1_234_500;
    every_ten_seconds("two decimals", || {
        cents += random.below(41) - 20;
        f64::from(cents) / 100.0
    })
}

/// A count of requests that grows by a different number each time, and starts again once.
fn counter() -> Dataset {
    let mut random = Random::new();
    let (mut count, mut readings) = (5_000_000, 0);
    every_ten_seconds("counter", || {
        readings += 1;
        count = if readings == POINTS / 2 {
            0
        } else {
            count + random.below(51)
        };
        f64::from(count)
    })
}

/// An average of three readings, which has no short decimal form in most cases.
fn full_precision() -> Dataset {
    let mut random = Random::new();
    let mut sum = 645;
    every_ten_seconds("full precision", || {
        sum += random.below(11) - 5;
        f64::from(sum) / 30.0
    })
}

fn every_ten_seconds(name: &'static str, mut value: impl FnMut() -> f64) -> Dataset {
    Dataset {
        name,
        timestamps: (0..POINTS).map(|index| second(index * 10)).collect(),
        values: (0..POINTS).map(|_| value()).collect(),
    }
}

/// Bits that cannot be compressed.
fn random() -> Dataset {
    let mut random = Random::new();
    Dataset {
        name: "random",
        timestamps: (0..POINTS).map(|_| random.bits().cast_signed()).collect(),
        values: (0..POINTS).map(|_| f64::from_bits(random.bits())).collect(),
    }
}

fn second(index: i32) -> i64 {
    START + i64::from(index) * 1_000
}

/// A xorshift generator.
struct Random(u64);

impl Random {
    const fn new() -> Self {
        Self(0x9E37_79B9_7F4A_7C15)
    }

    const fn bits(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, limit: u64) -> i32 {
        i32::try_from(self.bits() % limit).unwrap()
    }
}
