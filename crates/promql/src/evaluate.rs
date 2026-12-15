//! Computes a query, one series after the other.
//!
//! The values of a series at all steps are a [`Row`]. It is passed from the selector it was read for through
//! every calculation, up to an aggregation or the answer. Only these and one side of an operator between two series
//! keep anything, so the memory doesn't grow with the points that are read.
//!
//! # Series in parts
//!
//! When the name of the metric is dropped, two series can have the same labels. Prometheus makes one of them, and
//! only fails if both have a value at the same step. Here they stay apart: **rows with the same labels can come
//! more than once, but never with a value at the same step.** Aggregations get the same result from them, and everything
//! that keeps rows puts them together.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    error::Error,
    fmt,
    sync::Arc,
};

use nova_types::Point;

use crate::{
    Aggregation, Data, Expression, Function, Grouping, Labels, Matching, Node, Operator, Query,
    Selector, ValueType,
    labels::{can_collide, is_of_the_metric},
    numbers::{Total, Window, operate, seconds},
    query::Wanted,
    row::{Row, StepSet, is_stale_marker},
};

/// The complete answer to a query. All values are in the order of its steps.
#[derive(Clone, Debug)]
pub enum Answer {
    /// One number for each step, without labels.
    Numbers(Vec<f64>),
    /// Series with at least one value, sorted by their labels. None has the same labels as another.
    Series(Vec<Series>),
}

/// One series of an answer.
#[derive(Clone, Debug)]
pub struct Series {
    /// What distinguishes it from the others. There can be none.
    pub labels: Labels,
    row: Row,
}

impl Series {
    /// Its value at a step, if it has one there.
    ///
    /// # Panics
    ///
    /// If the query has no such step.
    #[must_use]
    pub fn get(&self, step: usize) -> Option<f64> {
        self.row.get(step)
    }

    /// Its values, each with the number of the step.
    pub fn values(&self) -> impl Iterator<Item = (usize, f64)> {
        self.row.iter()
    }
}

/// Why a query has no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvaluationError<E> {
    /// The data can't be read, or a limit was exceeded.
    Data(E),
    /// Two series of a result have these labels and a value at the same step.
    SameLabels(Labels),
    /// Several series on one side of an operator belong to the same ones on the other.
    SeveralPartners {
        /// How the operator is written.
        operator: &'static str,
        /// Which side has several.
        side: Side,
        /// The labels that are compared.
        labels: Labels,
    },
}

/// A side of an operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// What is before it.
    Left,
    /// What is after it.
    Right,
}

impl<E> From<E> for EvaluationError<E> {
    fn from(error: E) -> Self {
        Self::Data(error)
    }
}

impl<E: fmt::Display> fmt::Display for EvaluationError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Data(error) => error.fmt(formatter),
            Self::SameLabels(labels) => write!(
                formatter,
                "several series of the result have the same labels {labels}, because the name of the metric \
                 is dropped"
            ),
            Self::SeveralPartners {
                operator,
                side,
                labels,
            } => {
                let side = match side {
                    Side::Left => "left",
                    Side::Right => "right",
                };
                write!(
                    formatter,
                    "several series on the {side} of {operator} have the same labels {labels}. Use on(…) or \
                     ignoring(…) so that each has one partner, or an aggregation"
                )
            }
        }
    }
}

impl<E: Error + 'static> Error for EvaluationError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Data(error) => Some(error),
            Self::SameLabels(_) | Self::SeveralPartners { .. } => None,
        }
    }
}

/// Computes a query.
///
/// # Errors
///
/// Returns an error if the data can't be read, a limit is exceeded, or it isn't clear which series belong
/// together. There is no partial answer.
pub fn evaluate<D: Data>(query: &Query, data: &mut D) -> Result<Answer, EvaluationError<D::Error>> {
    let mut evaluator = Evaluator { query, data };
    if query.expression.value_type() == ValueType::Scalar {
        evaluator.data.answer(query.steps.len() as u64)?;
        return Ok(Answer::Numbers(evaluator.numbers(query.expression)?));
    }

    let mut answer: BTreeMap<Labels, Row> = BTreeMap::new();
    evaluator.series(query.expression, &mut |this, labels, row| {
        this.data.answer(row.iter().count() as u64)?;
        match answer.entry(labels) {
            Entry::Vacant(place) => {
                this.data.hold(place.key().bytes() + this.row_bytes())?;
                place.insert(row.clone());
            }
            Entry::Occupied(mut earlier) => {
                for (step, value) in row.iter() {
                    earlier.get_mut().set(step, Some(value));
                }
            }
        }
        Ok(())
    })?;
    let series = answer.into_iter();
    let series = series.map(|(labels, row)| Series { labels, row });
    Ok(Answer::Series(series.collect()))
}

struct Evaluator<'a, D> {
    query: &'a Query<'a>,
    data: &'a mut D,
}

type Result_<D> = Result<(), EvaluationError<<D as Data>::Error>>;

/// Receives the series of a result. It may change the row, which is only valid during the call.
type Receiver<'r, 'a, D> = &'r mut dyn FnMut(&mut Evaluator<'a, D>, Labels, &mut Row) -> Result_<D>;

/// A calculation that takes each series by itself.
enum Stage {
    Negate(Parts),
    WithNumbers {
        operator: Operator,
        returns_bool: bool,
        numbers: Vec<f64>,
        /// Which side the numbers are on.
        side: Side,
        parts: Parts,
    },
    WithSeries(Pairs),
}

/// An operator between two series. The right side is complete when the left one starts.
struct Pairs {
    operator: Operator,
    returns_bool: bool,
    matching: Matching,
    /// The right side, by the labels that are compared.
    right: BTreeMap<Labels, Partner>,
    /// The steps at which any series on the left has a value.
    left: StepSet,
    /// Only if the labels that are compared can be dropped from the result.
    parts: Option<Parts>,
}

struct Partner {
    row: Row,
    /// The steps at which it found its partner.
    found: StepSet,
    /// The steps at which another series on the right has the same labels.
    repeated: Option<StepSet>,
}

/// Which steps have a value for each labels, to find out whether two series would become the same.
#[derive(Default)]
struct Parts(BTreeMap<Labels, StepSet>);

impl Parts {
    fn add<D: Data>(
        &mut self,
        data: &mut D,
        labels: &Labels,
        row: &Row,
        steps: usize,
    ) -> Result_<D> {
        if !self.0.contains_key(labels) {
            data.hold(labels.bytes() + StepSet::bytes(steps))?;
            self.0.insert(labels.clone(), StepSet::new(steps));
        }
        let taken = self.0.get_mut(labels).expect("it was just added");
        for (step, _) in row.iter() {
            if !taken.insert(step) {
                return Err(EvaluationError::SameLabels(labels.clone()));
            }
        }
        Ok(())
    }

    fn bytes(&self, steps: usize) -> u64 {
        let labels = self.0.keys().map(Labels::bytes);
        labels.sum::<u64>() + self.0.len() as u64 * StepSet::bytes(steps)
    }
}

impl<'a, D: Data> Evaluator<'a, D> {
    const fn steps(&self) -> usize {
        self.query.steps.len()
    }

    const fn row_bytes(&self) -> u64 {
        Row::bytes(self.steps())
    }

    /// Computes a number for each step. The memory for the result is held, and belongs to the caller.
    fn numbers(&mut self, expression: &Expression) -> Result<Vec<f64>, EvaluationError<D::Error>> {
        // From the last to the first, because the left side of a chain can be deep.
        let mut pending = Vec::new();
        let mut first = expression;
        while let Node::Negate(next) | Node::Binary { left: next, .. } = &first.node {
            pending.push(&first.node);
            first = next;
        }

        self.data.hold(self.row_bytes())?;
        let mut numbers: Vec<f64> = match &first.node {
            Node::Number(number) => vec![*number; self.steps()],
            Node::Call(Function::Time, _) => {
                let times = self.query.steps.times();
                times.map(|time| seconds(time.into())).collect()
            }
            _ => unreachable!("nothing else is a number"),
        };
        for node in pending.into_iter().rev() {
            self.data.work(self.steps() as u64)?;
            match node {
                Node::Binary {
                    operator, right, ..
                } => {
                    let right = self.numbers(right)?;
                    for (left, right) in numbers.iter_mut().zip(right) {
                        // Comparisons between numbers always return 0 or 1.
                        let result = operate(*operator, true, (*left, right), *left);
                        *left = result.expect("only a comparison of series leaves something out");
                    }
                    self.data.release(self.row_bytes());
                }
                _ => numbers.iter_mut().for_each(|number| *number = -*number),
            }
        }
        Ok(numbers)
    }

    /// Computes series, and hands over each as soon as it is complete.
    fn series(&mut self, expression: &Expression, receiver: Receiver<'_, 'a, D>) -> Result_<D> {
        // What happens to each series, from the last to the first.
        let mut stages = Vec::new();
        let mut source = expression;
        loop {
            source = match &source.node {
                Node::Negate(inner) => {
                    stages.push(Stage::Negate(Parts::default()));
                    inner
                }
                Node::Binary {
                    operator,
                    returns_bool,
                    matching,
                    left,
                    right,
                } => {
                    let (numbers, side, series) = match (left.value_type(), right.value_type()) {
                        (ValueType::Scalar, _) => (left, Side::Left, right),
                        (_, ValueType::Scalar) => (right, Side::Right, left),
                        _ => {
                            let pairs = self.pairs(*operator, *returns_bool, matching, right)?;
                            stages.push(Stage::WithSeries(pairs));
                            source = left;
                            continue;
                        }
                    };
                    stages.push(Stage::WithNumbers {
                        operator: *operator,
                        returns_bool: *returns_bool,
                        numbers: self.numbers(numbers)?,
                        side,
                        parts: Parts::default(),
                    });
                    series
                }
                _ => break,
            };
        }

        let mut through_stages = |this: &mut Self, mut labels: Labels, row: &mut Row| {
            for stage in stages.iter_mut().rev() {
                this.data.work(this.steps() as u64)?;
                stage.apply(this, &mut labels, row)?;
                if row.is_empty() {
                    return Ok(());
                }
            }
            receiver(this, labels, row)
        };
        match &source.node {
            Node::Selector(selector) => self.read(selector, None, &mut through_stages)?,
            Node::Call(function, arguments) => {
                let (quantiles, window) = match arguments.as_slice() {
                    [quantile, window] => (Some(self.numbers(quantile)?), window),
                    [window] => (None, window),
                    _ => unreachable!("every function over a window has one or two arguments"),
                };
                let Node::Window { selector, .. } = &window.node else {
                    unreachable!("the types fit");
                };
                let held = quantiles.as_ref().map_or(0, |_| self.row_bytes());
                let function = (*function, quantiles.as_deref());
                self.read(selector, Some(function), &mut through_stages)?;
                self.data.release(held);
            }
            Node::Aggregate {
                aggregation,
                grouping,
                argument,
            } => self.aggregate(*aggregation, grouping, argument, &mut through_stages)?,
            _ => unreachable!("only these are series that aren't computed from others"),
        }
        for stage in stages.into_iter().rev() {
            stage.finish(self)?;
        }
        Ok(())
    }

    /// Reads the series of a selector. Without a function, each has its newest value.
    fn read(
        &mut self,
        selector: &Selector,
        function: Option<(Function, Option<&[f64]>)>,
        receiver: Receiver<'_, 'a, D>,
    ) -> Result_<D> {
        let number = self.query.number_of(selector);
        let wanted = self.query.wanted()[number];
        let drops_metric = !matches!(function, None | Some((Function::LastOverTime, _)));
        let keys = self.data.series(number).iter().map(|key| &**key);
        let mut parts = can_collide(keys).then(Parts::default);

        self.data.hold(self.row_bytes())?;
        let mut row = Row::new(self.steps());
        let mut points = Points::default();
        for series in 0..self.data.series(number).len() {
            let key = Arc::clone(&self.data.series(number)[series]);
            self.data.work(self.steps() as u64)?;
            self.data.open(number, series)?;
            row.clear();
            match function {
                None => self.newest_values(&wanted, &mut row)?,
                Some((function, quantiles)) => {
                    self.windows(&wanted, function, quantiles, &mut points, &mut row)?;
                }
            }
            self.data.close();
            if row.is_empty() {
                continue;
            }
            let mut labels = Labels::of(&key);
            if drops_metric {
                labels.drop_metric();
            }
            if let Some(parts) = &mut parts {
                parts.add(self.data, &labels, &row, self.query.steps.len())?;
            }
            receiver(self, labels, &mut row)?;
        }
        let parts = parts.map_or(0, |parts| parts.bytes(self.steps()));
        let held = self.row_bytes() + points.bytes() + parts;
        self.data.release(held);
        Ok(())
    }

    /// Finds the newest value of the open series at each step.
    fn newest_values(&mut self, wanted: &Wanted, row: &mut Row) -> Result_<D> {
        let mut next = self.data.next(wanted.start)?;
        let mut newest: Option<Point> = None;
        for (step, time) in self.query.steps.times().enumerate() {
            let Some((first, last)) = wanted.times(time) else {
                continue;
            };
            while let Some(point) = next.take_if(|point| point.timestamp <= last) {
                newest = Some(point);
                next = self.data.next(first)?;
            }
            match &newest {
                Some(point) if point.timestamp >= first => {
                    // If the newest is a marker, the series has ended, and older points don't count.
                    let value = Some(point.value).filter(|value| !is_stale_marker(*value));
                    row.set(step, value);
                }
                _ if next.is_none() => break,
                _ => (),
            }
        }
        Ok(())
    }

    /// Computes a function over the window of each step, for the open series.
    fn windows(
        &mut self,
        wanted: &Wanted,
        function: Function,
        quantiles: Option<&[f64]>,
        points: &mut Points,
        row: &mut Row,
    ) -> Result_<D> {
        points.clear();
        let mut next = self.data.next(wanted.start)?;
        for (step, time) in self.query.steps.times().enumerate() {
            let Some((first, last)) = wanted.times(time) else {
                continue;
            };
            points.remove_before(first);
            while let Some(point) = next.take_if(|point| point.timestamp <= last) {
                if point.timestamp >= first && !is_stale_marker(point.value) {
                    points.push(point, self.data)?;
                }
                next = self.data.next(first)?;
            }
            let points = points.as_slice();
            if points.is_empty() {
                if next.is_none() {
                    break;
                }
                continue;
            }
            self.data.work(points.len() as u64)?;
            let window = Window {
                points,
                end: wanted.end_of(time),
                milliseconds: wanted.milliseconds,
            };
            let copied = if quantiles.is_some() {
                size_of_val(points) as u64
            } else {
                0
            };
            self.data.hold(copied)?;
            let quantile = quantiles.map_or(0.0, |quantiles| quantiles[step]);
            row.set(step, window.compute(function, quantile));
            self.data.release(copied);
        }
        Ok(())
    }

    /// Combines series, and hands over the groups once all are complete.
    fn aggregate(
        &mut self,
        aggregation: Aggregation,
        grouping: &Grouping,
        argument: &Expression,
        receiver: Receiver<'_, 'a, D>,
    ) -> Result_<D> {
        let steps = self.steps();
        let totals_bytes = (steps * size_of::<Total>()) as u64;
        let mut groups: BTreeMap<Labels, Vec<Total>> = BTreeMap::new();
        self.series(argument, &mut |this, labels, row| {
            let totals = match groups.entry(labels.group(grouping)) {
                Entry::Occupied(group) => group.into_mut(),
                Entry::Vacant(group) => {
                    this.data.hold(group.key().bytes() + totals_bytes)?;
                    group.insert(vec![Total::default(); steps])
                }
            };
            this.data.work(steps as u64)?;
            for (step, value) in row.iter() {
                totals[step].add(aggregation, value);
            }
            Ok(())
        })?;

        self.data.hold(self.row_bytes())?;
        let mut row = Row::new(steps);
        for (labels, totals) in groups {
            self.data.work(steps as u64)?;
            for (step, total) in totals.iter().enumerate() {
                row.set(step, total.result(aggregation));
            }
            let held = labels.bytes() + totals_bytes;
            receiver(self, labels, &mut row)?;
            self.data.release(held);
        }
        self.data.release(self.row_bytes());
        Ok(())
    }

    /// Computes the right side of an operator between two series.
    fn pairs(
        &mut self,
        operator: Operator,
        returns_bool: bool,
        matching: &Matching,
        right: &Expression,
    ) -> Result<Pairs, EvaluationError<D::Error>> {
        let steps = self.steps();
        let mut partners: BTreeMap<Labels, Partner> = BTreeMap::new();
        self.series(right, &mut |this, labels, row| {
            let partner = match partners.entry(labels.compared(matching)) {
                Entry::Vacant(place) => {
                    this.data.hold(partner_bytes(place.key(), steps))?;
                    place.insert(Partner {
                        row: row.clone(),
                        found: StepSet::new(steps),
                        repeated: None,
                    });
                    return Ok(());
                }
                Entry::Occupied(partner) => partner.into_mut(),
            };
            for (step, value) in row.iter() {
                if partner.row.get(step).is_none() {
                    partner.row.set(step, Some(value));
                    continue;
                }
                if partner.repeated.is_none() {
                    this.data.hold(StepSet::bytes(steps))?;
                }
                let repeated = partner.repeated.get_or_insert_with(|| StepSet::new(steps));
                repeated.insert(step);
            }
            Ok(())
        })?;

        self.data.hold(StepSet::bytes(steps))?;
        let can_drop = match matching {
            Matching::On(names) => names.iter().any(|name| is_of_the_metric(name)),
            Matching::AllLabels | Matching::Ignoring(_) => false,
        };
        Ok(Pairs {
            operator,
            returns_bool,
            matching: matching.clone(),
            right: partners,
            left: StepSet::new(steps),
            parts: can_drop.then(Parts::default),
        })
    }
}

/// How much memory a series on the right side of an operator takes.
fn partner_bytes(labels: &Labels, steps: usize) -> u64 {
    labels.bytes() + Row::bytes(steps) + StepSet::bytes(steps)
}

impl Stage {
    /// Changes a series. It is left out if the row has no values afterwards.
    fn apply<D: Data>(
        &mut self,
        evaluator: &mut Evaluator<D>,
        labels: &mut Labels,
        row: &mut Row,
    ) -> Result_<D> {
        let steps = evaluator.steps();
        match self {
            Self::Negate(parts) => {
                row.change(|_, value| Some(-value));
                labels.drop_metric();
                parts.add(evaluator.data, labels, row, steps)
            }
            Self::WithNumbers {
                operator,
                returns_bool,
                numbers,
                side,
                parts,
            } => {
                row.change(|step, value| {
                    let sides = match side {
                        Side::Left => (numbers[step], value),
                        Side::Right => (value, numbers[step]),
                    };
                    operate(*operator, *returns_bool, sides, value)
                });
                if operator.is_comparison() && !*returns_bool {
                    return Ok(());
                }
                labels.drop_metric();
                parts.add(evaluator.data, labels, row, steps)
            }
            Self::WithSeries(pairs) => pairs.apply(evaluator, labels, row),
        }
    }

    /// Checks what can only be known after the last series, and gives back the memory.
    fn finish<D: Data>(self, evaluator: &mut Evaluator<D>) -> Result_<D> {
        let steps = evaluator.steps();
        let held = match self {
            Self::Negate(parts) => parts.bytes(steps),
            Self::WithNumbers { parts, .. } => parts.bytes(steps) + Row::bytes(steps),
            Self::WithSeries(pairs) => pairs.finish(steps)?,
        };
        evaluator.data.release(held);
        Ok(())
    }
}

impl Pairs {
    fn apply<D: Data>(
        &mut self,
        evaluator: &mut Evaluator<D>,
        labels: &mut Labels,
        row: &mut Row,
    ) -> Result_<D> {
        for (step, _) in row.iter() {
            self.left.insert(step);
        }
        let compared = labels.compared(&self.matching);
        let Some(partner) = self.right.get_mut(&compared) else {
            row.clear();
            return Ok(());
        };
        let mut is_repeated = false;
        row.change(|step, left| {
            let right = partner.row.get(step)?;
            is_repeated |= !partner.found.insert(step);
            operate(self.operator, self.returns_bool, (left, right), left)
        });
        if is_repeated {
            return Err(self.several(Side::Left, compared));
        }
        if !self.operator.is_comparison() || self.returns_bool {
            labels.drop_metric();
        }
        labels.keep_compared(&self.matching);
        match &mut self.parts {
            Some(parts) => parts.add(evaluator.data, labels, row, evaluator.query.steps.len()),
            None => Ok(()),
        }
    }

    /// Returns how much memory to give back.
    fn finish<E>(self, steps: usize) -> Result<u64, EvaluationError<E>> {
        let mut held = StepSet::bytes(steps);
        held += self.parts.as_ref().map_or(0, |parts| parts.bytes(steps));
        for (labels, partner) in &self.right {
            held += partner_bytes(labels, steps);
            if let Some(repeated) = &partner.repeated {
                held += StepSet::bytes(steps);
                // Where nothing is on the left, nothing is compared, so it doesn't matter there.
                if repeated.overlaps(&self.left) {
                    return Err(self.several(Side::Right, labels.clone()));
                }
            }
        }
        Ok(held)
    }

    const fn several<E>(&self, side: Side, labels: Labels) -> EvaluationError<E> {
        EvaluationError::SeveralPartners {
            operator: self.operator.name(),
            side,
            labels,
        }
    }
}

/// The points of the current window.
#[derive(Default)]
struct Points {
    points: Vec<Point>,
    /// How many at the start aren't in it any more.
    removed: usize,
}

impl Points {
    const LEAST: usize = 64;

    fn as_slice(&self) -> &[Point] {
        &self.points[self.removed..]
    }

    const fn bytes(&self) -> u64 {
        (self.points.capacity() * size_of::<Point>()) as u64
    }

    fn clear(&mut self) {
        self.points.clear();
        self.removed = 0;
    }

    fn remove_before(&mut self, time: i64) {
        let old = |point: &Point| point.timestamp < time;
        self.removed += self.as_slice().partition_point(old);
    }

    fn push<D: Data>(&mut self, point: Point, data: &mut D) -> Result_<D> {
        if self.points.len() == self.points.capacity() {
            if self.removed > self.points.len() / 2 {
                self.points.drain(..self.removed);
                self.removed = 0;
            } else {
                let more = self.points.capacity().max(Self::LEAST);
                data.hold((more * size_of::<Point>()) as u64)?;
                self.points.reserve_exact(more);
            }
        }
        self.points.push(point);
        Ok(())
    }
}
