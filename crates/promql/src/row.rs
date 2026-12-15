//! The values of one series at all steps.

/// What Prometheus writes as the value of a series that ended, which makes it a stale marker.
///
/// It is a NaN that no calculation results in, because a processor sets another bit in each NaN it makes.
const STALE_MARKER: u64 = 0x7ff0_0000_0000_0002;

/// Whether a value says that a series ended, instead of being a value.
pub const fn is_stale_marker(value: f64) -> bool {
    value.to_bits() == STALE_MARKER
}

/// A value or nothing for each step.
///
/// Where there is nothing, it has a stale marker. These are never values, so eight bytes for each step are
/// enough.
#[derive(Clone, Debug)]
pub struct Row(Vec<f64>);

impl Row {
    pub fn new(steps: usize) -> Self {
        Self(vec![f64::from_bits(STALE_MARKER); steps])
    }

    /// How many bytes of memory the values take.
    pub const fn bytes(steps: usize) -> u64 {
        (steps * size_of::<f64>()) as u64
    }

    pub fn clear(&mut self) {
        self.0.fill(f64::from_bits(STALE_MARKER));
    }

    pub fn get(&self, step: usize) -> Option<f64> {
        Some(self.0[step]).filter(|value| !is_stale_marker(*value))
    }

    pub fn set(&mut self, step: usize, value: Option<f64>) {
        self.0[step] = match value {
            // Changing the sign of a stored NaN can make a marker out of it.
            Some(value) if is_stale_marker(value) => f64::NAN,
            Some(value) => value,
            None => f64::from_bits(STALE_MARKER),
        };
    }

    /// The steps that have a value, with it.
    pub fn iter(&self) -> impl Iterator<Item = (usize, f64)> {
        let values = self.0.iter().copied().enumerate();
        values.filter(|(_, value)| !is_stale_marker(*value))
    }

    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }

    /// Replaces each value, or removes it. Steps without one stay as they are.
    pub fn change(&mut self, mut change: impl FnMut(usize, f64) -> Option<f64>) {
        for step in 0..self.0.len() {
            if let Some(value) = self.get(step) {
                self.set(step, change(step, value));
            }
        }
    }
}

/// A set of steps.
#[derive(Clone, Debug)]
pub struct StepSet(Vec<u64>);

impl StepSet {
    pub fn new(steps: usize) -> Self {
        Self(vec![0; steps.div_ceil(64)])
    }

    pub const fn bytes(steps: usize) -> u64 {
        (steps.div_ceil(64) * size_of::<u64>()) as u64
    }

    /// Adds a step, and returns whether it is new.
    pub fn insert(&mut self, step: usize) -> bool {
        let (word, bit) = (&mut self.0[step / 64], 1 << (step % 64));
        let is_new = *word & bit == 0;
        *word |= bit;
        is_new
    }

    /// Whether some step is in both.
    pub fn overlaps(&self, other: &Self) -> bool {
        let mut words = self.0.iter().zip(&other.0);
        words.any(|(one, other)| one & other != 0)
    }
}
