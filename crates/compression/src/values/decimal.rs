//! Values that were written with a few decimal places, such as 42.7. Their bits have little in common,
//! but as whole numbers of tenths or hundredths they are small and close together. They are stored
//! that way, as differences that take only as many bits as each group of them needs.
//!
//! A value is only stored as a whole number if that gives back exactly its bits. Others are stored in
//! full, as exceptions.

use crate::{
    CodecError,
    bits::{BitWriter, unpack},
    varint,
};

/// The powers of ten that a 64-bit float holds exactly. Dividing by them is therefore rounded only
/// once, and gives the float closest to the decimal number, as reading it from text does.
const POWERS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];
/// The largest whole number that writers use. Up to here, a float holds every whole number exactly.
const MAX_WHOLE: f64 = 9_007_199_254_740_992.0;
/// From here on, every float is a whole number.
const ALL_WHOLE: f64 = 4_503_599_627_370_496.0;
/// How many differences share a width and a smallest difference. Large enough for those to cost
/// little, and small enough that one jump doesn't make the whole column wider.
const GROUP: usize = 128;
/// The most bits that a difference can take. Writers need 56, because two whole numbers are at most
/// 2^54 apart, in either direction.
const MAX_WIDTH: usize = 56;
/// How many values decide whether the others are looked at.
const SAMPLE: usize = 64;
/// About how much an exception costs, in tenths of a bit, and how much one more decimal place costs
/// for every value.
const EXCEPTION_COST: usize = 800;
const PLACE_COST: usize = 33;

/// What each whole number is compared with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Base {
    /// The first one. Suits values that jump around in a range.
    First = 0,
    /// The one before. Suits values that change a little at a time, and counters.
    Previous = 1,
}

/// A column, ready to be written.
struct Plan {
    places: usize,
    /// One for each value. An exception repeats its neighbor, so that the difference is small.
    wholes: Vec<i64>,
    exceptions: Vec<(usize, u64)>,
}

impl Plan {
    fn new(values: &[f64]) -> Self {
        let places = decimal_places(values);
        let mut exceptions = Vec::new();
        let mut previous = None;
        let mut wholes = Vec::with_capacity(values.len());
        for (position, value) in values.iter().enumerate() {
            if let Some(whole) = to_whole(*value, places) {
                if previous.is_none() {
                    wholes.fill(whole);
                }
                previous = Some(whole);
            } else {
                exceptions.push((position, value.to_bits()));
            }
            wholes.push(previous.unwrap_or(0));
        }
        Self {
            places,
            wholes,
            exceptions,
        }
    }

    fn differences(&self, base: Base) -> Vec<i64> {
        let pairs = self.wholes.windows(2);
        match base {
            Base::First => pairs.map(|pair| pair[1] - self.wholes[0]).collect(),
            Base::Previous => pairs.map(|pair| pair[1] - pair[0]).collect(),
        }
    }

    /// Returns the base that needs the fewest bytes, with its differences and that number of bytes.
    fn smallest(&self) -> (Base, Vec<i64>, usize) {
        let [first, previous] = [Base::First, Base::Previous].map(|base| {
            let differences = self.differences(base);
            let bytes = differences
                .chunks(GROUP)
                .map(|group| Group::of(group).len());
            let bytes = bytes.sum();
            (base, differences, bytes)
        });
        if previous.2 < first.2 {
            previous
        } else {
            first
        }
    }

    /// Passes the distance of each exception from the one before, and its bits.
    fn gaps(&self) -> impl Iterator<Item = (u64, u64)> {
        let mut next = 0;
        self.exceptions.iter().map(move |(position, bits)| {
            let gap = position - next;
            next = position + 1;
            (gap as u64, *bits)
        })
    }
}

/// How the differences of one group are stored.
struct Group {
    count: usize,
    smallest: i64,
    width: usize,
}

impl Group {
    fn of(differences: &[i64]) -> Self {
        let smallest = differences.iter().copied().min().unwrap_or(0);
        let largest = differences.iter().copied().max().unwrap_or(0);
        Self {
            count: differences.len(),
            smallest,
            width: 64 - (largest - smallest).leading_zeros() as usize,
        }
    }

    const fn packed_len(&self) -> usize {
        (self.count * self.width).div_ceil(8)
    }

    fn len(&self) -> usize {
        1 + varint::len(varint::zigzag(self.smallest)) + self.packed_len()
    }
}

/// Returns the whole number that gives a value back exactly when it is divided by a power of ten.
fn to_whole(value: f64, places: usize) -> Option<i64> {
    let scaled = value * POWERS[places];
    if scaled.is_nan() || scaled.abs() > MAX_WHOLE {
        return None;
    }
    let rounded = if scaled.abs() < ALL_WHOLE {
        scaled + 0.5_f64.copysign(scaled)
    } else {
        scaled
    };
    #[expect(
        clippy::cast_possible_truncation,
        reason = "cutting off the fraction completes the rounding"
    )]
    let whole = rounded as i64;
    (from_whole(whole, POWERS[places]).to_bits() == value.to_bits()).then_some(whole)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "writers only use numbers that a float holds exactly"
)]
fn from_whole(whole: i64, power: f64) -> f64 {
    whole as f64 / power
}

/// Returns the fewest decimal places that give a value back exactly.
fn places_of(value: f64) -> Option<usize> {
    (0..POWERS.len())
        .take_while(|places| (value * POWERS[*places]).abs() <= MAX_WHOLE)
        .find(|places| to_whole(value, *places).is_some())
}

/// Returns the number of decimal places that should make a column smallest. It can be too low for some
/// values, if storing those in full is cheaper than one more digit for all.
fn decimal_places(values: &[f64]) -> usize {
    // Finding no places takes longest, and measurements in full precision are common.
    let sample = values.iter().step_by(values.len().div_ceil(SAMPLE).max(1));
    let count = sample.len();
    let decimals = sample.filter(|value| places_of(**value).is_some()).count();
    if decimals < count.div_ceil(2) {
        return 0;
    }
    let mut counts = [0; POWERS.len()];
    for places in values.iter().filter_map(|value| places_of(*value)) {
        counts[places] += 1;
    }
    let mut uncovered: usize = counts.iter().sum();
    let costs = counts.iter().enumerate().map(|(places, count)| {
        uncovered -= count;
        (
            places * PLACE_COST * values.len() + uncovered * EXCEPTION_COST,
            places,
        )
    });
    costs.min().map_or(0, |(_, places)| places)
}

pub fn encoded_len(values: &[f64]) -> usize {
    let plan = Plan::new(values);
    let Some(first) = plan.wholes.first() else {
        return 0;
    };
    let exceptions = plan
        .gaps()
        .map(|(gap, _)| varint::len(gap) + size_of::<u64>());
    1 + varint::len(plan.exceptions.len() as u64)
        + exceptions.sum::<usize>()
        + varint::len(varint::zigzag(*first))
        + plan.smallest().2
}

pub fn encode(values: &[f64], encoded: &mut Vec<u8>) {
    let plan = Plan::new(values);
    let Some(first) = plan.wholes.first() else {
        return;
    };
    let (base, differences, _) = plan.smallest();
    // Both this and the widths below are less than 128, so each takes one byte.
    varint::write((plan.places << 1) as u64 | base as u64, encoded);
    varint::write(plan.exceptions.len() as u64, encoded);
    for (gap, bits) in plan.gaps() {
        varint::write(gap, encoded);
        encoded.extend(bits.to_le_bytes());
    }
    varint::write(varint::zigzag(*first), encoded);
    for differences in differences.chunks(GROUP) {
        let group = Group::of(differences);
        varint::write(group.width as u64, encoded);
        varint::write(varint::zigzag(group.smallest), encoded);
        if group.width > 0 {
            let mut writer = BitWriter::new(encoded);
            for difference in differences {
                writer.write((difference - group.smallest).cast_unsigned(), group.width);
            }
            writer.finish();
        }
    }
}

pub fn decode(mut body: &[u8], values: &mut [f64]) -> Result<(), CodecError> {
    if values.is_empty() {
        return if body.is_empty() {
            Ok(())
        } else {
            Err(CodecError::Corrupt)
        };
    }
    let header = *body.split_off_first().ok_or(CodecError::Corrupt)?;
    let power = *POWERS
        .get(usize::from(header >> 1))
        .ok_or(CodecError::Corrupt)?;
    let base = if header & 1 == 0 {
        Base::First
    } else {
        Base::Previous
    };

    // The exceptions come first, but replace what the whole numbers give.
    let exceptions = body;
    read_exceptions(&mut body, values.len(), |_, _| {})?;
    let mut whole = varint::unzigzag(varint::read(&mut body)?);
    let first = whole;
    values[0] = from_whole(whole, power);
    for group in values[1..].chunks_mut(GROUP) {
        let width = usize::from(*body.split_off_first().ok_or(CodecError::Corrupt)?);
        if width > MAX_WIDTH {
            return Err(CodecError::Corrupt);
        }
        let smallest = varint::unzigzag(varint::read(&mut body)?);
        let mut differences = [0; GROUP];
        let differences = &mut differences[..group.len()];
        unpack(&mut body, width, differences)?;
        for (value, difference) in group.iter_mut().zip(differences) {
            let difference = smallest.wrapping_add(difference.cast_signed());
            whole = match base {
                Base::First => first.wrapping_add(difference),
                Base::Previous => whole.wrapping_add(difference),
            };
            *value = from_whole(whole, power);
        }
    }
    if !body.is_empty() {
        return Err(CodecError::Corrupt);
    }
    read_exceptions(&mut &exceptions[..], values.len(), |position, value| {
        values[position] = value;
    })
}

/// Reads the list of exceptions, and moves `body` past it.
fn read_exceptions(
    body: &mut &[u8],
    values: usize,
    mut found: impl FnMut(usize, f64),
) -> Result<(), CodecError> {
    let count = varint::read(body)?;
    let mut next = 0_usize;
    for _ in 0..count {
        let gap = usize::try_from(varint::read(body)?).map_err(|_| CodecError::Corrupt)?;
        let position = next.checked_add(gap).filter(|position| *position < values);
        let position = position.ok_or(CodecError::Corrupt)?;
        let (bits, rest) = body.split_first_chunk().ok_or(CodecError::Corrupt)?;
        *body = rest;
        found(position, f64::from_bits(u64::from_le_bytes(*bits)));
        next = position + 1;
    }
    Ok(())
}
