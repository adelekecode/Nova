use std::fmt::{self, Display, Formatter, Write as _};

use crate::{Pattern, Position};

/// A part of a query, with everything that belongs to it.
///
/// Only the left side of a [`Node::Binary`] can be deep, up to [`Limits::parts`](crate::Limits::parts), because
/// `1 + 2 + 3` is a chain. **Follow it with a loop.** Everything else is at most as deep as
/// [`Limits::nesting`](crate::Limits::nesting), so functions that call themselves are safe there.
///
/// Its [`Display`] form has the same meaning as what was written, and can be read again.
#[derive(Clone, Debug, PartialEq)]
pub struct Expression {
    /// What it is.
    pub node: Node,
    /// Where it starts in the query, in bytes. [`Expression::position`] turns it into a line and a column.
    pub offset: usize,
}

/// What an [`Expression`] is.
///
/// The types always fit, as [`ValueType`] says: a function over a window has a [`Node::Window`].
#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    /// A number.
    Number(f64),
    /// The newest value of each series.
    Selector(Selector),
    /// The values of each series in the time before each step, such as `cpu[5m]`.
    Window {
        /// Which series.
        selector: Selector,
        /// The length in milliseconds, which is at least 1.
        milliseconds: i64,
    },
    /// A minus in front.
    Negate(Box<Expression>),
    /// A function, with as many arguments as it needs.
    Call(Function, Vec<Expression>),
    /// An aggregation over series.
    Aggregate {
        /// How values are combined.
        aggregation: Aggregation,
        /// Which series are combined with each other.
        grouping: Grouping,
        /// The series.
        argument: Box<Expression>,
    },
    /// An operator between two expressions.
    Binary {
        /// Which one.
        operator: Operator,
        /// Whether a comparison returns 0 or 1, instead of leaving out what isn't true.
        returns_bool: bool,
        /// Which series on both sides belong together. It is [`Matching::AllLabels`] unless both are series.
        matching: Matching,
        /// The left side.
        left: Box<Expression>,
        /// The right side.
        right: Box<Expression>,
    },
}

/// What an expression results in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    /// One number for each step.
    Scalar,
    /// One number for each series and step. Prometheus calls it an instant vector.
    Vector,
    /// Many numbers for each series and step. Prometheus calls it a range vector.
    Window,
}

/// Which series to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selector {
    /// All of them have to be true. The name of the metric is the label `__name__`.
    ///
    /// At least one isn't fulfilled by a missing label, so a selector never finds everything by mistake.
    pub conditions: Vec<Condition>,
    /// How far back to read, in milliseconds. Below zero, it is the time after each step.
    pub offset_milliseconds: i64,
}

/// What has to be true for a label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    /// The name of the label.
    pub label: String,
    /// What its value is compared with. A missing label has an empty value.
    pub test: Test,
}

/// How a label is compared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Test {
    /// `=`
    Equal(String),
    /// `!=`
    NotEqual(String),
    /// `=~`
    Matches(Pattern),
    /// `!~`
    DoesNotMatch(Pattern),
}

/// Which series an aggregation combines. No label is there twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Grouping {
    /// Those with the same values for these labels. Without any label, all of them.
    By(Vec<String>),
    /// Those with the same values for all labels except these and the name of the metric.
    Without(Vec<String>),
}

/// Which series belong together in an operation between series. No label is there twice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Matching {
    /// Those with the same labels, without the name of the metric.
    AllLabels,
    /// Those with the same values for these labels.
    On(Vec<String>),
    /// Those with the same values for all labels except these and the name of the metric.
    Ignoring(Vec<String>),
}

/// Defines an enumeration whose values are written with a name in a query.
macro_rules! named {
    ($(#[$outer:meta])* $type:ident { $($(#[$inner:meta])* $variant:ident = $name:literal,)* }) => {
        $(#[$outer])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $type {
            $($(#[$inner])* $variant,)*
        }

        impl $type {
            /// All of them.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// How it is written in a query.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Finds one by its name.
            pub(crate) fn find(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|one| one.name() == name)
            }
        }
    };
}

named! {
    /// A function that Nova supports.
    Function {
        /// The increase of a counter per second.
        Rate = "rate",
        /// The increase of a counter.
        Increase = "increase",
        /// The increase of a counter per second, between the last two points.
        Irate = "irate",
        /// The difference between the end and the start.
        Delta = "delta",
        /// The average.
        AvgOverTime = "avg_over_time",
        /// The smallest value.
        MinOverTime = "min_over_time",
        /// The largest value.
        MaxOverTime = "max_over_time",
        /// The sum.
        SumOverTime = "sum_over_time",
        /// The number of points.
        CountOverTime = "count_over_time",
        /// The newest value.
        LastOverTime = "last_over_time",
        /// 1 if there are points.
        PresentOverTime = "present_over_time",
        /// The standard deviation.
        StddevOverTime = "stddev_over_time",
        /// The variance.
        StdvarOverTime = "stdvar_over_time",
        /// A quantile between 0 and 1, which is the first argument.
        QuantileOverTime = "quantile_over_time",
        /// The time of the step, in seconds since 1970.
        Time = "time",
    }
}

named! {
    /// An aggregation that Nova supports.
    Aggregation {
        /// The sum.
        Sum = "sum",
        /// The average.
        Avg = "avg",
        /// The smallest value.
        Min = "min",
        /// The largest value.
        Max = "max",
        /// The number of series.
        Count = "count",
    }
}

named! {
    /// An operator that Nova supports.
    Operator {
        /// Addition.
        Add = "+",
        /// Subtraction.
        Subtract = "-",
        /// Multiplication.
        Multiply = "*",
        /// Division.
        Divide = "/",
        /// The remainder of a division, with the sign of the left side.
        Remainder = "%",
        /// The left side to the power of the right.
        Power = "^",
        /// Comparison.
        Equal = "==",
        /// Comparison.
        NotEqual = "!=",
        /// Comparison.
        Greater = ">",
        /// Comparison.
        Less = "<",
        /// Comparison.
        GreaterOrEqual = ">=",
        /// Comparison.
        LessOrEqual = "<=",
    }
}

impl Function {
    /// The types of its arguments, in order.
    #[must_use]
    pub const fn arguments(self) -> &'static [ValueType] {
        match self {
            Self::Time => &[],
            Self::QuantileOverTime => &[ValueType::Scalar, ValueType::Window],
            _ => &[ValueType::Window],
        }
    }
}

impl Operator {
    /// Whether it compares, so that it can have `bool`.
    #[must_use]
    pub const fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Equal
                | Self::NotEqual
                | Self::Greater
                | Self::Less
                | Self::GreaterOrEqual
                | Self::LessOrEqual
        )
    }
}

impl Expression {
    /// What it results in.
    #[must_use]
    pub fn value_type(&self) -> ValueType {
        // A chain of operators is deep on its left side only, so this follows it without calling itself.
        let mut expression = self;
        loop {
            expression = match &expression.node {
                Node::Number(_) | Node::Call(Function::Time, _) => return ValueType::Scalar,
                Node::Selector(_) | Node::Call(..) | Node::Aggregate { .. } => {
                    return ValueType::Vector;
                }
                Node::Window { .. } => return ValueType::Window,
                Node::Negate(inner) => inner,
                Node::Binary { left, right, .. } => match right.value_type() {
                    ValueType::Scalar => left,
                    other => return other,
                },
            }
        }
    }

    /// Where it starts in `query`, which has to be the text that it was read from.
    ///
    /// # Panics
    ///
    /// If `query` is another text that doesn't have a character at this place.
    #[must_use]
    pub fn position(&self, query: &str) -> Position {
        Position::of(query, self.offset)
    }
}

impl Selector {
    /// The name of the metric, if it is given exactly.
    #[must_use]
    pub fn metric(&self) -> Option<&str> {
        self.conditions
            .iter()
            .find_map(|condition| match &condition.test {
                Test::Equal(value) if condition.label == "__name__" => Some(value.as_str()),
                _ => None,
            })
    }
}

impl Condition {
    /// Whether a series without this label fits.
    #[must_use]
    pub fn accepts_missing(&self) -> bool {
        match &self.test {
            Test::Equal(value) => value.is_empty(),
            Test::NotEqual(value) => !value.is_empty(),
            Test::Matches(pattern) => pattern.compile().matches(""),
            Test::DoesNotMatch(pattern) => !pattern.compile().matches(""),
        }
    }
}

impl Display for Expression {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match &self.node {
            Node::Number(number) => write_number(formatter, *number),
            Node::Selector(selector) => {
                write_conditions(formatter, selector)?;
                write_offset(formatter, selector)
            }
            Node::Window {
                selector,
                milliseconds,
            } => {
                write_conditions(formatter, selector)?;
                write!(formatter, "[{milliseconds}ms]")?;
                write_offset(formatter, selector)
            }
            Node::Negate(inner) => write!(formatter, "-({inner})"),
            Node::Call(function, arguments) => {
                write!(formatter, "{}(", function.name())?;
                for (index, argument) in arguments.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{argument}")?;
                }
                formatter.write_char(')')
            }
            Node::Aggregate {
                aggregation,
                grouping,
                argument,
            } => {
                let (word, labels) = match grouping {
                    Grouping::By(labels) => ("by", labels),
                    Grouping::Without(labels) => ("without", labels),
                };
                write!(formatter, "{} {word} ", aggregation.name())?;
                write_labels(formatter, labels)?;
                write!(formatter, " ({argument})")
            }
            Node::Binary { .. } => write_chain(formatter, self),
        }
    }
}

/// Writes a chain such as `1 + 2 + 3`, which can be as deep as it is long, without calling itself for each part.
fn write_chain(formatter: &mut Formatter<'_>, expression: &Expression) -> fmt::Result {
    let mut operations = Vec::new();
    let mut first = expression;
    while let Node::Binary { left, .. } = &first.node {
        operations.push(&first.node);
        formatter.write_char('(')?;
        first = left;
    }
    write!(formatter, "{first}")?;
    for operation in operations.into_iter().rev() {
        let Node::Binary {
            operator,
            returns_bool,
            matching,
            right,
            ..
        } = operation
        else {
            unreachable!("only operations were collected");
        };
        write!(formatter, ") {} ", operator.name())?;
        if *returns_bool {
            formatter.write_str("bool ")?;
        }
        let labels = match matching {
            Matching::AllLabels => None,
            Matching::On(labels) => Some(("on", labels)),
            Matching::Ignoring(labels) => Some(("ignoring", labels)),
        };
        if let Some((word, labels)) = labels {
            write!(formatter, "{word} ")?;
            write_labels(formatter, labels)?;
            formatter.write_char(' ')?;
        }
        write!(formatter, "({right})")?;
    }
    Ok(())
}

fn write_number(formatter: &mut Formatter<'_>, number: f64) -> fmt::Result {
    if number.is_infinite() {
        formatter.write_str(if number > 0.0 { "Inf" } else { "-Inf" })
    } else if number == 0.0 || (1e-6..1e16).contains(&number.abs()) {
        write!(formatter, "{number}")
    } else {
        // All digits of a very large or small number would be several hundred characters.
        write!(formatter, "{number:e}")
    }
}

fn write_conditions(formatter: &mut Formatter<'_>, selector: &Selector) -> fmt::Result {
    formatter.write_char('{')?;
    for (index, condition) in selector.conditions.iter().enumerate() {
        if index > 0 {
            formatter.write_str(", ")?;
        }
        write_text(formatter, &condition.label)?;
        let (operator, value) = match &condition.test {
            Test::Equal(value) => ("=", value.as_str()),
            Test::NotEqual(value) => ("!=", value.as_str()),
            Test::Matches(pattern) => ("=~", pattern.as_str()),
            Test::DoesNotMatch(pattern) => ("!~", pattern.as_str()),
        };
        formatter.write_str(operator)?;
        write_text(formatter, value)?;
    }
    formatter.write_char('}')
}

fn write_offset(formatter: &mut Formatter<'_>, selector: &Selector) -> fmt::Result {
    let milliseconds = selector.offset_milliseconds;
    if milliseconds == 0 {
        return Ok(());
    }
    let sign = if milliseconds < 0 { "-" } else { "" };
    write!(formatter, " offset {sign}{}ms", milliseconds.unsigned_abs())
}

fn write_labels(formatter: &mut Formatter<'_>, labels: &[String]) -> fmt::Result {
    formatter.write_char('(')?;
    for (index, label) in labels.iter().enumerate() {
        if index > 0 {
            formatter.write_str(", ")?;
        }
        write_text(formatter, label)?;
    }
    formatter.write_char(')')
}

/// Writes a text in quotes, with the escapes of Prometheus.
pub fn write_text(formatter: &mut Formatter<'_>, text: &str) -> fmt::Result {
    formatter.write_char('"')?;
    for character in text.chars() {
        match character {
            '"' | '\\' => write!(formatter, "\\{character}")?,
            '\n' => formatter.write_str("\\n")?,
            _ if character.is_control() => write!(formatter, "\\u{:04x}", u32::from(character))?,
            _ => formatter.write_char(character)?,
        }
    }
    formatter.write_char('"')
}
