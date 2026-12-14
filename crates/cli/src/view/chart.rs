//! Charts made of characters.
//!
//! Every character of braille has two columns of four dots, so a chart is finer than the text around it.

use std::iter;

/// The lowest and the highest value at one position from left to right.
pub type Span = (f64, f64);

const DOTS_ACROSS: usize = 2;
const DOTS_DOWN: usize = 4;
/// How wide the labels of the vertical axis are.
const LABEL_WIDTH: usize = 10;
/// What is left of the curve: the label, a space, and the axis.
pub const LEFT: usize = LABEL_WIDTH + 2;
const FIRST_BRAILLE: u32 = 0x2800;

/// How many columns of dots fit into a line of so many characters.
pub fn columns(width: usize) -> usize {
    width.saturating_sub(LEFT).max(1) * DOTS_ACROSS
}

/// Draws what is known for each column of dots, in so many lines.
///
/// A line connects neighbors, also over columns without a value, since there are none between two points.
/// Values that aren't a number are left out, and infinite ones are at the edge.
pub fn draw(columns: &[Option<Span>], lines: usize) -> Vec<String> {
    let lines = lines.max(2);
    let finite = || {
        let values = columns
            .iter()
            .flatten()
            .flat_map(|(low, high)| [*low, *high]);
        values.filter(|value| value.is_finite())
    };
    let scale = Scale::new(
        finite().fold(f64::INFINITY, f64::min),
        finite().fold(f64::NEG_INFINITY, f64::max),
        lines * DOTS_DOWN,
    );

    let mut dots = Dots::new(columns.len(), lines);
    let mut previous: Option<(usize, usize, usize)> = None;
    for (x, span) in columns.iter().enumerate() {
        let Some((low, high)) = span.filter(|(low, high)| !low.is_nan() && !high.is_nan()) else {
            continue;
        };
        let (low, high) = (scale.position(low), scale.position(high));
        dots.vertical(x, low, high);
        if let Some((start, last_low, last_high)) = previous {
            // From the nearest end of the one to the nearest end of the other.
            let (from, to) = if low > last_high {
                (last_high, low)
            } else if high < last_low {
                (last_low, high)
            } else {
                let shared = low.max(last_low);
                (shared, shared)
            };
            dots.line((start, from), (x, to));
        }
        previous = Some((x, low, high));
    }

    let labels = scale.labels();
    let curve = dots.lines();
    let last = lines - 1;
    let label_of = |line| match line {
        0 => Some(&labels[1]),
        line if line == last => Some(&labels[0]),
        _ => None,
    };
    curve
        .enumerate()
        .map(|(line, curve)| match label_of(line) {
            Some(label) => format!("{label:>LABEL_WIDTH$} ┤{}", curve.trim_end()),
            None => format!("{:>LABEL_WIDTH$} │{}", "", curve.trim_end()),
        })
        .collect()
}

/// Draws the horizontal axis, with text at both of its ends.
pub fn axis(start: &str, end: &str, width: usize) -> [String; 2] {
    let length = width.saturating_sub(LEFT).max(1);
    let gap = length.saturating_sub(start.chars().count() + end.chars().count());
    let line = format!("{:LABEL_WIDTH$} └{}", "", "─".repeat(length));
    // Without room for both, the end is still known from the command.
    let text = if gap == 0 {
        String::new()
    } else {
        format!("{:gap$}{end}", "")
    };
    [line, format!("{:LEFT$}{start}{text}", "")]
}

/// Turns values into heights.
struct Scale {
    low: f64,
    high: f64,
    /// The highest position.
    top: usize,
}

impl Scale {
    fn new(low: f64, high: f64, dots: usize) -> Self {
        let (low, high) = if low < high {
            (low, high)
        } else if low.is_finite() && low != 0.0 {
            // A single value is in the middle.
            let room = low.abs() / 10.0;
            ((low - room).max(f64::MIN), (low + room).min(f64::MAX))
        } else {
            (0.0, 1.0)
        };
        Self {
            low,
            high,
            top: dots - 1,
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "it is between 0 and the height of a terminal"
    )]
    fn position(&self, value: f64) -> usize {
        // Half of each, since the difference of two numbers can be too large for one.
        let share = (value / 2.0 - self.low / 2.0) / (self.high / 2.0 - self.low / 2.0);
        (share.clamp(0.0, 1.0) * self.top as f64).round() as usize
    }

    /// The numbers at the lower and at the upper end, with as many digits as tell them apart.
    fn labels(&self) -> [String; 2] {
        // Again, the difference itself can be too large. The last part is for inexact differences.
        let half = self.high / 2.0 - self.low / 2.0;
        let magnitude = (half.log10() + 2_f64.log10() + 1e-6).floor();
        let decimals = iter::successors(Some(0_u8), |count| Some(count + 1))
            .take(7)
            .find(|decimals| f64::from(*decimals) >= 1.0 - magnitude);
        [self.low, self.high].map(|value| {
            let text = decimals.map(|decimals| format!("{value:.*}", usize::from(decimals)));
            text.filter(|text| text.len() <= LABEL_WIDTH)
                .unwrap_or_else(|| format!("{value:.2e}"))
        })
    }
}

/// Dots that are set or not, where the lowest row is 0.
struct Dots {
    /// For each line from the top, one number for each character. Its bits are the dots.
    characters: Vec<Vec<u8>>,
}

impl Dots {
    fn new(columns: usize, lines: usize) -> Self {
        Self {
            characters: vec![vec![0; columns.div_ceil(DOTS_ACROSS)]; lines],
        }
    }

    fn set(&mut self, x: usize, y: usize) {
        /// The bit of each dot, from the top to the bottom of the left and of the right column.
        const BITS: [[u8; DOTS_DOWN]; DOTS_ACROSS] =
            [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
        let from_top = self.characters.len() * DOTS_DOWN - 1 - y;
        self.characters[from_top / DOTS_DOWN][x / DOTS_ACROSS] |=
            BITS[x % DOTS_ACROSS][from_top % DOTS_DOWN];
    }

    fn vertical(&mut self, x: usize, from: usize, to: usize) {
        for y in from.min(to)..=from.max(to) {
            self.set(x, y);
        }
    }

    /// Draws a line without gaps to a position further right.
    fn line(&mut self, (start, from): (usize, usize), (end, to): (usize, usize)) {
        let length = end - start;
        let height = |step: usize| {
            let part = from.abs_diff(to) * step / length;
            if to > from { from + part } else { from - part }
        };
        for step in 1..=length {
            self.vertical(start + step, height(step - 1), height(step));
        }
    }

    fn lines(&self) -> impl Iterator<Item = String> {
        self.characters.iter().map(|line| {
            let characters = line.iter().map(|bits| match bits {
                0 => ' ',
                bits => char::from_u32(FIRST_BRAILLE + u32::from(*bits)).unwrap_or(' '),
            });
            characters.collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{LEFT, Span, axis, columns, draw};

    fn points(values: &[f64]) -> Vec<Option<Span>> {
        values.iter().map(|value| Some((*value, *value))).collect()
    }

    #[test]
    fn rises_from_the_lower_left_to_the_upper_right() {
        let columns = points(&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(draw(&columns, 2), ["       7.0 ┤  ⣠⠞", "       0.0 ┤⣠⠞⠁"],);
    }

    #[test]
    fn shows_the_lowest_and_highest_value_of_a_column() {
        let mut columns = points(&[0.0; 6]);
        columns[3] = Some((-10.0, 10.0));
        let chart = draw(&columns, 2);
        assert_eq!(chart, ["        10 ┤⣀⣸⣀", "       -10 ┤ ⢸"]);
    }

    #[test]
    fn connects_points_over_columns_without_any() {
        let mut columns = vec![None; 8];
        columns[0] = Some((1.0, 1.0));
        columns[7] = Some((1.0, 1.0));
        let chart = draw(&columns, 2);
        assert_eq!(chart, ["      1.10 ┤", "      0.90 ┤⠉⠉⠉⠉"]);
    }

    #[test]
    fn extreme_values_are_no_problem() {
        for values in [
            vec![],
            vec![f64::NAN],
            vec![f64::INFINITY, f64::NEG_INFINITY],
            vec![f64::MIN, f64::MAX],
            vec![f64::MAX, f64::MAX],
            vec![5e-324, 0.0],
            vec![-0.0],
            vec![1e300, f64::INFINITY, f64::NAN, 2e300],
        ] {
            for lines in [0, 1, 2, 9] {
                let chart = draw(&points(&values), lines);
                assert_eq!(chart.len(), lines.max(2), "{values:?}");
                for line in chart {
                    let width = line.chars().count();
                    assert!(width <= LEFT + values.len(), "{values:?}: {line}");
                }
            }
        }
    }

    #[test]
    fn labels_tell_close_values_apart() {
        let chart = draw(&points(&[100.001, 100.002]), 2);
        assert!(chart[0].starts_with("  100.0020 ┤"), "{}", chart[0]);
        assert!(chart[1].starts_with("  100.0010 ┤"), "{}", chart[1]);
    }

    #[test]
    fn the_axis_is_as_wide_as_the_chart() {
        let width = 40;
        assert_eq!(columns(width), 2 * (width - LEFT));
        let [line, text] = axis("a", "bc", width);
        assert_eq!(line.chars().count(), width);
        assert_eq!(text.chars().count(), width);
        assert!(
            text.trim_start().starts_with("a ") && text.ends_with(" bc"),
            "{text}"
        );
        // There is always something, however narrow the terminal is.
        assert_eq!(columns(0), 2);
        assert_eq!(axis("start", "end", 0)[1].trim_start(), "start");
    }
}
