use std::{error::Error, fmt, ptr};

use crate::{Expression, Node, Selector, Steps, ValueType};

/// How old the value of a series without a window can be, in milliseconds, unless a query says otherwise.
pub const LOOK_BACK_MS: i64 = 5 * 60 * 1000;

/// An expression together with the times at which it is computed.
#[derive(Clone, Debug)]
pub struct Query<'a> {
    pub(crate) expression: &'a Expression,
    pub(crate) steps: Steps,
    wanted: Vec<Wanted<'a>>,
}

/// What one selector of a query reads.
#[derive(Clone, Copy, Debug)]
pub struct Wanted<'a> {
    /// Which series. Its offset is already in the times.
    pub selector: &'a Selector,
    /// The first time that can be needed.
    pub start: i64,
    /// The last time that can be needed.
    pub end: i64,
    /// How long before each step points count, in milliseconds.
    pub(crate) milliseconds: i64,
}

/// The query is a window such as `cpu[5m]`, which has many values for each step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowWithoutFunction;

impl<'a> Query<'a> {
    /// Prepares a query, and finds out what it has to read. Without a window, the newest value counts if it is
    /// less than `look_back_ms` old, which is usually [`LOOK_BACK_MS`].
    ///
    /// # Errors
    ///
    /// Returns an error if the result would be a window.
    ///
    /// # Panics
    ///
    /// If `look_back_ms` is below 1.
    pub fn new(
        expression: &'a Expression,
        steps: Steps,
        look_back_ms: i64,
    ) -> Result<Self, WindowWithoutFunction> {
        assert!(look_back_ms > 0, "nothing would ever be found");
        if expression.value_type() == ValueType::Window {
            return Err(WindowWithoutFunction);
        }
        let mut wanted = Vec::new();
        let mut add = |selector: &'a Selector, milliseconds| {
            wanted.push(Wanted::new(selector, &steps, milliseconds));
        };
        // A chain of operators is as deep as it is long, so this is no function that calls itself.
        let mut left = vec![expression];
        while let Some(expression) = left.pop() {
            match &expression.node {
                Node::Number(_) => (),
                Node::Selector(selector) => add(selector, look_back_ms),
                Node::Window {
                    selector,
                    milliseconds,
                } => add(selector, *milliseconds),
                Node::Negate(inner) => left.push(inner),
                Node::Aggregate { argument, .. } => left.push(argument),
                Node::Call(_, arguments) => left.extend(arguments.iter().rev()),
                Node::Binary {
                    left: first,
                    right: second,
                    ..
                } => left.extend([&**second, first]),
            }
        }
        Ok(Self {
            expression,
            steps,
            wanted,
        })
    }

    /// What to read, in the order in which the selectors are written. A selector that is written twice is in it
    /// twice.
    #[must_use]
    pub fn wanted(&self) -> &[Wanted<'a>] {
        &self.wanted
    }

    /// The times at which it is computed.
    #[must_use]
    pub const fn steps(&self) -> &Steps {
        &self.steps
    }

    /// Finds the number of a selector that belongs to the expression.
    pub(crate) fn number_of(&self, selector: &Selector) -> usize {
        let mut wanted = self.wanted.iter();
        let found = wanted.position(|wanted| ptr::eq(wanted.selector, selector));
        found.expect("every selector was found when the query was made")
    }
}

impl<'a> Wanted<'a> {
    fn new(selector: &'a Selector, steps: &Steps, milliseconds: i64) -> Self {
        let mut wanted = Self {
            selector,
            start: 0,
            end: 0,
            milliseconds,
        };
        wanted.start = closest(wanted.first_of(steps.first()));
        wanted.end = closest(wanted.end_of(steps.last()));
        wanted
    }

    /// The first and the last time that count at a step, unless no point can be that early or late.
    pub(crate) fn times(&self, step: i64) -> Option<(i64, i64)> {
        let (first, end) = (self.first_of(step), self.end_of(step));
        let is_possible = end >= i64::MIN.into() && first <= i64::MAX.into();
        is_possible.then(|| (closest(first), closest(end)))
    }

    fn first_of(&self, step: i64) -> i128 {
        // The start itself doesn't count.
        self.end_of(step) - i128::from(self.milliseconds) + 1
    }

    /// The end of the time that counts at a step, which can be beyond what a point can have.
    pub(crate) fn end_of(&self, step: i64) -> i128 {
        i128::from(step) - i128::from(self.selector.offset_milliseconds)
    }
}

/// The closest time that a point can have.
fn closest(time: i128) -> i64 {
    let time = time.clamp(i64::MIN.into(), i64::MAX.into());
    i64::try_from(time).expect("it was just made to fit")
}

impl fmt::Display for WindowWithoutFunction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "the result is a window, which has many values for each step. Use a function such as \
             last_over_time(…)",
        )
    }
}

impl Error for WindowWithoutFunction {}
