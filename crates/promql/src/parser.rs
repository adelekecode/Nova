//! Reads a query from left to right, and checks every part as soon as it is complete.
//!
//! The order in which operators bind, and what may stand where, is that of the grammar of Prometheus. Each
//! function here that can end up calling itself goes through [`Parser::nested`], which stops at a fixed depth.

use std::borrow::Cow;

use crate::{
    Aggregation, Condition, Expression, Function, Grouping, Kind, Known, Matching, Node, Operator,
    ParseError, Pattern, Position, Problem, Selector, Test, ValueType,
    error::quote,
    lexer::{Lexer, MAX_DURATION_MS, Token},
    names,
    pattern::MAX_PATTERNS,
};

/// How large a query may be. Each limit is checked before anything is stored for what exceeds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Longest text, in bytes.
    pub text_bytes: usize,
    /// Deepest nesting of brackets, functions, signs, and powers. The stack of a thread bounds it, so
    /// this should not be more than a few times the default.
    pub nesting: usize,
    /// Most functions, operators, selectors, conditions, and labels together.
    pub parts: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            text_bytes: 256 * 1024,
            nesting: 64,
            parts: 1_000,
        }
    }
}

/// How strongly the operators bind, from the weakest to the strongest.
const COMPARISON: u8 = 1;
const ADDITION: u8 = 2;
const MULTIPLICATION: u8 = 3;
const POWER: u8 = 4;

/// The words that are never the name of a metric, unless they are quoted.
const RESERVED: &[&str] = &[
    "atan2",
    "bool",
    "group_left",
    "group_right",
    "ignoring",
    "on",
];
/// The operators that are words.
const WORD_OPERATORS: &[&str] = &["and", "or", "unless", "atan2", "bitand", "bitor", "bitxor"];
/// The words that calculate a duration.
const DURATION_WORDS: &[&str] = &["max_of", "min_of", "range", "step"];

const SUBQUERIES: &str = "subqueries";
const CALCULATED_DURATIONS: &str = "calculated durations";
const STRINGS: &str = "strings as values";
const NAME: &str = "__name__";

/// Reads a query.
///
/// # Errors
///
/// The first problem, and where it is. A query that Prometheus refuses is refused too, and one that uses
/// something that Nova doesn't support says what that is.
pub fn parse(query: &str, limits: &Limits) -> Result<Expression, ParseError> {
    let error = |offset, problem| ParseError {
        position: Position::of(query, offset),
        problem,
    };
    if query.len() > limits.text_bytes {
        let message = format!(
            "the query has {} bytes, and at most {} are allowed",
            query.len(),
            limits.text_bytes
        );
        return Err(error(0, Problem::TooLarge(message)));
    }
    let mut parser = Parser {
        lexer: Lexer::new(query),
        token: Token::End,
        start: 0,
        limits,
        depth: 0,
        parts: 0,
        patterns: 0,
    };
    parser
        .query()
        .map_err(|(offset, problem)| error(offset, problem))
}

type Failure = (usize, Problem);

struct Parser<'a> {
    lexer: Lexer<'a>,
    /// The next token, which hasn't been used yet.
    token: Token<'a>,
    /// Where it starts.
    start: usize,
    limits: &'a Limits,
    depth: usize,
    parts: usize,
    patterns: usize,
}

/// An expression, and whether it is in brackets. `(x)` isn't a selector any more, so it can't have a window.
struct Operand {
    expression: Expression,
    in_brackets: bool,
}

impl<'a> Parser<'a> {
    fn query(&mut self) -> Result<Expression, Failure> {
        self.advance()?;
        if self.token == Token::End {
            return Err((0, Problem::Invalid("the query is empty".to_owned())));
        }
        let expression = self.expression(COMPARISON)?;
        match self.token {
            Token::End => Ok(expression),
            _ => Err(self.unexpected("an operator or the end")),
        }
    }

    /// Moves to the next token, and returns the one before.
    fn advance(&mut self) -> Result<Token<'a>, Failure> {
        let (token, start, _) = self
            .lexer
            .next()
            .map_err(|(offset, message)| (offset, Problem::Invalid(message)))?;
        self.start = start;
        Ok(std::mem::replace(&mut self.token, token))
    }

    fn is(&self, symbol: &str) -> bool {
        matches!(self.token, Token::Symbol(next) if next == symbol)
    }

    fn take(&mut self, symbol: &str) -> Result<bool, Failure> {
        let found = self.is(symbol);
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn expect(&mut self, symbol: &str) -> Result<(), Failure> {
        if self.take(symbol)? {
            Ok(())
        } else {
            Err(self.unexpected(symbol))
        }
    }

    /// The next token as a keyword, which can be written in any case.
    fn keyword(&self) -> Option<String> {
        match self.token {
            Token::Word(word) => Some(word.to_ascii_lowercase()),
            _ => None,
        }
    }

    fn take_keyword(&mut self, keyword: &str) -> Result<bool, Failure> {
        let found = matches!(self.token, Token::Word(word) if word.eq_ignore_ascii_case(keyword));
        if found {
            self.advance()?;
        }
        Ok(found)
    }

    fn unexpected(&self, expected: &str) -> Failure {
        let found: Cow<'_, str> = match &self.token {
            Token::End => "the end of the query".into(),
            Token::Word(word) => quote(word).into(),
            Token::Text(text) => format!("the text {}", quote(text)).into(),
            Token::Number(_) => "a number".into(),
            Token::Duration(_) => "a duration".into(),
            Token::Symbol(symbol) => (*symbol).into(),
        };
        self.invalid(format!("expected {expected}, but found {found}"))
    }

    const fn invalid(&self, message: String) -> Failure {
        (self.start, Problem::Invalid(message))
    }

    /// Counts a part of the query before it is stored.
    fn count_part(&mut self) -> Result<(), Failure> {
        self.parts += 1;
        if self.parts <= self.limits.parts {
            return Ok(());
        }
        let message = format!(
            "the query has more than {} functions, operators, selectors, conditions, and labels",
            self.limits.parts
        );
        Err((self.start, Problem::TooLarge(message)))
    }

    /// Reads something that can contain itself.
    fn nested<T>(
        &mut self,
        read: impl FnOnce(&mut Self) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        if self.depth == self.limits.nesting {
            let message = format!("the query is nested more than {} levels deep", self.depth);
            return Err((self.start, Problem::TooLarge(message)));
        }
        self.depth += 1;
        let result = read(self);
        self.depth -= 1;
        result
    }

    /// Reads operands and the operators between them, as long as these bind at least as strongly as `weakest`.
    fn expression(&mut self, weakest: u8) -> Result<Expression, Failure> {
        let mut left = self.operand()?;
        while let Some((operator, strength)) = self.operator()? {
            if strength < weakest {
                break;
            }
            self.count_part()?;
            let offset = self.start;
            self.advance()?;
            let returns_bool = self.take_keyword("bool")?;
            if returns_bool && !operator.is_comparison() {
                let message = "bool is only possible with a comparison, such as == or >".to_owned();
                return Err((offset, Problem::Invalid(message)));
            }
            let matching = self.matching()?;
            let right = if operator == Operator::Power {
                // `2 ^ 3 ^ 2` starts at the right, so this calls itself for each further one.
                self.nested(|parser| parser.expression(POWER))?
            } else {
                self.expression(strength + 1)?
            };
            left = combine(left, (operator, offset), returns_bool, matching, right)?;
        }
        Ok(left)
    }

    /// The operator that comes next, and how strongly it binds.
    fn operator(&self) -> Result<Option<(Operator, u8)>, Failure> {
        let name = match &self.token {
            Token::Symbol(symbol) => Cow::Borrowed(*symbol),
            Token::Word(_) => match self.keyword() {
                Some(word) if WORD_OPERATORS.contains(&word.as_str()) => Cow::Owned(word),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(operator) = Operator::find(&name) else {
            return names::find(Kind::Operator, &name)
                .map_or(Ok(None), |known| Err(self.unsupported(known)));
        };
        let strength = match operator {
            Operator::Add | Operator::Subtract => ADDITION,
            Operator::Multiply | Operator::Divide | Operator::Remainder => MULTIPLICATION,
            Operator::Power => POWER,
            _ => COMPARISON,
        };
        Ok(Some((operator, strength)))
    }

    const fn unsupported(&self, known: &'static Known) -> Failure {
        (self.start, Problem::Unsupported(known))
    }

    fn unsupported_form(&self, name: &str) -> Failure {
        self.unsupported(names::find(Kind::Form, name).expect("the name is in the list"))
    }

    fn unsupported_modifier(&self, name: &str) -> Failure {
        self.unsupported(names::find(Kind::Modifier, name).expect("the name is in the list"))
    }

    /// Reads `on(…)` or `ignoring(…)` after an operator.
    fn matching(&mut self) -> Result<Matching, Failure> {
        let matching = if self.take_keyword("on")? {
            Matching::On(self.labels()?)
        } else if self.take_keyword("ignoring")? {
            Matching::Ignoring(self.labels()?)
        } else {
            return Ok(Matching::AllLabels);
        };
        for join in ["group_left", "group_right"] {
            if self.keyword().is_some_and(|word| word == join) {
                return Err(self.unsupported_modifier(join));
            }
        }
        Ok(matching)
    }

    /// Reads a list of labels in brackets. Repeating one changes nothing.
    fn labels(&mut self) -> Result<Vec<String>, Failure> {
        self.expect("(")?;
        let mut labels: Vec<String> = Vec::new();
        while !self.is(")") {
            let label: Cow<'a, str> = match &self.token {
                // These two are always numbers.
                Token::Word(word) if named_number(word).is_none() => (*word).into(),
                Token::Text(text) if !text.is_empty() => text.clone(),
                _ => return Err(self.unexpected("the name of a label or )")),
            };
            self.count_part()?;
            if !labels.iter().any(|known| *known == label) {
                labels.push(label.into_owned());
            }
            self.advance()?;
            if !self.take(",")? {
                break;
            }
        }
        self.expect(")")?;
        Ok(labels)
    }

    /// Reads a single value with the signs before it, and the modifiers after it.
    fn operand(&mut self) -> Result<Expression, Failure> {
        let start = self.start;
        let is_negative = self.is("-");
        if is_negative || self.is("+") {
            self.count_part()?;
            self.advance()?;
            // A sign binds like a multiplication, so `-2 ^ 2` is −4.
            let inner = self.nested(|parser| parser.expression(POWER))?;
            if inner.value_type() == ValueType::Window {
                return Err((inner.offset, window_without_function()));
            }
            let node = if !is_negative {
                inner.node
            } else if let Node::Number(number) = inner.node {
                Node::Number(-number)
            } else {
                Node::Negate(Box::new(inner))
            };
            return Ok(Expression {
                node,
                offset: start,
            });
        }
        let mut operand = self.value()?;
        loop {
            if self.is("[") {
                self.window(&mut operand)?;
            } else if self.is("@") {
                return Err(self.unsupported_modifier("@"));
            } else {
                match self.keyword().as_deref() {
                    Some("offset") => self.offset(&mut operand)?,
                    Some(word @ ("anchored" | "smoothed")) => {
                        return Err(self.unsupported_modifier(word));
                    }
                    _ => return Ok(operand.expression),
                }
            }
        }
    }

    /// Reads a value without what is before and after it.
    fn value(&mut self) -> Result<Operand, Failure> {
        let offset = self.start;
        let node = match &self.token {
            Token::Number(number) => {
                let number = *number;
                self.advance()?;
                Node::Number(number)
            }
            Token::Duration(milliseconds) => {
                let seconds = seconds(*milliseconds);
                self.advance()?;
                Node::Number(seconds)
            }
            Token::Text(_) => return Err(self.unsupported_form(STRINGS)),
            Token::Symbol("{") => Node::Selector(self.selector(None)?),
            Token::Symbol("(") => {
                self.advance()?;
                let expression = self.nested(|parser| parser.expression(COMPARISON))?;
                self.expect(")")?;
                return Ok(Operand {
                    expression,
                    in_brackets: true,
                });
            }
            Token::Word(word) => {
                let word = *word;
                if let Some(number) = named_number(word) {
                    self.advance()?;
                    Node::Number(number)
                } else {
                    self.named(word)?
                }
            }
            _ => return Err(self.unexpected("a value")),
        };
        Ok(Operand {
            expression: Expression { node, offset },
            in_brackets: false,
        })
    }

    /// Reads what starts with a name: a function, an aggregation, or a selector.
    fn named(&mut self, word: &'a str) -> Result<Node, Failure> {
        // An error about the name has to point at it, and not at what follows.
        let start = self.start;
        let at_name = |(_, problem): Failure| (start, problem);
        self.advance()?;
        let keyword = word.to_ascii_lowercase();
        let is_call = self.is("(");
        let is_aggregation = is_call
            || self
                .keyword()
                .is_some_and(|next| matches!(next.as_str(), "by" | "without"));
        if is_aggregation && let Some(known) = names::find(Kind::Aggregation, &keyword) {
            let Some(aggregation) = Aggregation::find(&keyword) else {
                return Err(at_name(self.unsupported(known)));
            };
            return self.aggregate(aggregation, start);
        }
        if is_call {
            if let Some(function) = Function::find(word) {
                return self.call(function, start);
            }
            let known = names::find(Kind::Function, word)
                .or_else(|| names::find(Kind::Modifier, &keyword).filter(|known| !known.supported))
                .or_else(|| names::find(Kind::Operator, &keyword));
            return Err(match known {
                Some(known) => at_name(self.unsupported(known)),
                None => (
                    start,
                    Problem::Invalid(format!("unknown function {}", quote(word))),
                ),
            });
        }
        if RESERVED.contains(&keyword.as_str()) {
            let message = format!("expected a value, but found {}", quote(word));
            return Err((start, Problem::Invalid(message)));
        }
        self.selector(Some((word, start))).map(Node::Selector)
    }

    /// Reads the arguments of a function, from the opening bracket on.
    fn call(&mut self, function: Function, start: usize) -> Result<Node, Failure> {
        self.count_at(start)?;
        let expected = function.arguments();
        let wrong_number = || {
            let count = match expected.len() {
                0 => "no arguments".to_owned(),
                1 => "one argument".to_owned(),
                count => format!("{count} arguments"),
            };
            (
                start,
                Problem::Invalid(format!("the function {} has {count}", function.name())),
            )
        };
        self.expect("(")?;
        let mut arguments = Vec::new();
        while !self.is(")") {
            let expected = expected.get(arguments.len()).ok_or_else(wrong_number)?;
            let argument = self.nested(|parser| parser.expression(COMPARISON))?;
            let found = argument.value_type();
            if found != *expected {
                let name = function.name();
                let needs = match expected {
                    ValueType::Scalar => "a number".to_owned(),
                    ValueType::Vector => "series".to_owned(),
                    ValueType::Window => format!("a window, such as {name}(x[5m])"),
                };
                let message = format!(
                    "the function {name} needs {needs} here, not {}",
                    what(found)
                );
                return Err((argument.offset, Problem::Invalid(message)));
            }
            arguments.push(argument);
            if !self.take(",")? {
                break;
            }
            if self.is(")") {
                return Err(self.unexpected("another argument after the comma"));
            }
        }
        self.expect(")")?;
        if arguments.len() < expected.len() {
            return Err(wrong_number());
        }
        Ok(Node::Call(function, arguments))
    }

    /// Reads the labels and the argument of an aggregation. The labels can also come last.
    fn aggregate(&mut self, aggregation: Aggregation, start: usize) -> Result<Node, Failure> {
        self.count_at(start)?;
        let before = self.grouping()?;
        self.expect("(")?;
        let argument = self.nested(|parser| parser.expression(COMPARISON))?;
        let name = aggregation.name();
        if self.is(",") {
            return Err(self.invalid(format!("the aggregation {name} has one argument")));
        }
        self.expect(")")?;
        let found = argument.value_type();
        if found != ValueType::Vector {
            let message = format!("the aggregation {name} needs series, not {}", what(found));
            return Err((argument.offset, Problem::Invalid(message)));
        }
        let grouping = match before {
            Some(grouping) => grouping,
            None => self.grouping()?.unwrap_or_else(|| Grouping::By(Vec::new())),
        };
        Ok(Node::Aggregate {
            aggregation,
            grouping,
            argument: Box::new(argument),
        })
    }

    fn grouping(&mut self) -> Result<Option<Grouping>, Failure> {
        Ok(if self.take_keyword("by")? {
            Some(Grouping::By(self.labels()?))
        } else if self.take_keyword("without")? {
            Some(Grouping::Without(self.labels()?))
        } else {
            None
        })
    }

    /// Counts a part whose name has already been read.
    fn count_at(&mut self, start: usize) -> Result<(), Failure> {
        self.count_part().map_err(|(_, problem)| (start, problem))
    }

    /// Reads the conditions of a selector in braces. They can be left out after a name.
    fn selector(&mut self, name: Option<(&str, usize)>) -> Result<Selector, Failure> {
        let start = name.map_or(self.start, |(_, start)| start);
        self.count_at(start)?;
        let mut conditions = Vec::new();
        if let Some((name, _)) = name {
            conditions.push(Condition {
                label: NAME.to_owned(),
                test: Test::Equal(name.to_owned()),
            });
        }
        if self.take("{")? {
            while !self.is("}") {
                let position = self.start;
                let condition = self.condition()?;
                if name.is_some() && condition.label == NAME {
                    let message = "the name of the metric is given twice".to_owned();
                    return Err((position, Problem::Invalid(message)));
                }
                conditions.push(condition);
                if !self.take(",")? {
                    break;
                }
            }
            self.expect("}")?;
        }
        if name.is_none() && conditions.iter().all(Condition::accepts_missing) {
            let message = "this selects every series. It needs a name, or a condition that isn't \
                           true for a missing label"
                .to_owned();
            return Err((start, Problem::Invalid(message)));
        }
        Ok(Selector {
            conditions,
            offset_milliseconds: 0,
        })
    }

    /// Reads a condition such as `host="a"`, or the name of a metric in quotes.
    fn condition(&mut self) -> Result<Condition, Failure> {
        self.count_part()?;
        let (label, is_quoted) = match &self.token {
            Token::Word(word) => ((*word).to_owned(), false),
            Token::Text(text) => (text.clone().into_owned(), true),
            _ => return Err(self.unexpected("a label or }")),
        };
        self.advance()?;
        let operator = match self.token {
            Token::Symbol(symbol @ ("=" | "!=" | "=~" | "!~")) => symbol,
            _ if is_quoted => {
                return Ok(Condition {
                    label: NAME.to_owned(),
                    test: Test::Equal(label),
                });
            }
            _ => return Err(self.unexpected("=, !=, =~, or !~")),
        };
        self.advance()?;
        let Token::Text(value) = &self.token else {
            return Err(self.unexpected("a text in quotes"));
        };
        let test = match operator {
            "=" => Test::Equal(value.clone().into_owned()),
            "!=" => Test::NotEqual(value.clone().into_owned()),
            _ => {
                let pattern = Pattern::new(value).map_err(|problem| (self.start, problem))?;
                self.patterns += usize::from(pattern.values().is_none());
                if self.patterns > MAX_PATTERNS {
                    let message = format!("the query has more than {MAX_PATTERNS} patterns");
                    return Err((self.start, Problem::TooLarge(message)));
                }
                if operator == "=~" {
                    Test::Matches(pattern)
                } else {
                    Test::DoesNotMatch(pattern)
                }
            }
        };
        self.advance()?;
        Ok(Condition { label, test })
    }

    /// Reads a window such as `[5m]`.
    fn window(&mut self, operand: &mut Operand) -> Result<(), Failure> {
        let start = self.start;
        self.advance()?;
        let milliseconds = self.duration("the length of the window")?;
        if self.is(":") {
            return Err((start, self.unsupported_form(SUBQUERIES).1));
        }
        if matches!(self.token, Token::Symbol("+" | "-" | "*" | "/" | "%" | "^")) {
            return Err(self.unsupported_form(CALCULATED_DURATIONS));
        }
        if milliseconds < 1 {
            let message = "a window has to be at least one millisecond long".to_owned();
            return Err((start, Problem::Invalid(message)));
        }
        self.expect("]")?;
        let problem = match &mut operand.expression.node {
            Node::Selector(selector) if !operand.in_brackets => {
                if selector.offset_milliseconds == 0 {
                    let offset_milliseconds = 0;
                    operand.expression.node = Node::Window {
                        selector: Selector {
                            conditions: std::mem::take(&mut selector.conditions),
                            offset_milliseconds,
                        },
                        milliseconds,
                    };
                    return Ok(());
                }
                "the window has to come before offset"
            }
            _ => "a window is only possible directly after a selector, such as x[5m]",
        };
        Err((start, Problem::Invalid(problem.to_owned())))
    }

    /// Reads a modifier such as `offset 5m`.
    fn offset(&mut self, operand: &mut Operand) -> Result<(), Failure> {
        let start = self.start;
        self.advance()?;
        let milliseconds = self.duration("how far to go back")?;
        let problem = match &mut operand.expression.node {
            Node::Selector(selector) | Node::Window { selector, .. } if !operand.in_brackets => {
                if selector.offset_milliseconds == 0 {
                    selector.offset_milliseconds = milliseconds;
                    return Ok(());
                }
                "offset is given twice"
            }
            _ => "offset is only possible directly after a selector or its window",
        };
        Err((start, Problem::Invalid(problem.to_owned())))
    }

    /// Reads a duration such as `5m`, or a number of seconds, in milliseconds.
    fn duration(&mut self, expected: &str) -> Result<i64, Failure> {
        let start = self.start;
        let mut is_negative = false;
        while self.is("-") || self.is("+") {
            is_negative ^= self.is("-");
            self.advance()?;
        }
        let milliseconds = match &self.token {
            Token::Duration(milliseconds) => Some(*milliseconds),
            Token::Number(seconds) => milliseconds(*seconds),
            Token::Symbol("(") => return Err(self.unsupported_form(CALCULATED_DURATIONS)),
            Token::Word(word) if named_number(word).is_some() => None,
            Token::Word(word) if DURATION_WORDS.contains(&word.to_ascii_lowercase().as_str()) => {
                return Err(self.unsupported_form(CALCULATED_DURATIONS));
            }
            _ => return Err(self.unexpected(expected)),
        };
        let Some(milliseconds) = milliseconds else {
            return Err((
                start,
                Problem::Invalid("the duration is too long".to_owned()),
            ));
        };
        self.advance()?;
        Ok(if is_negative {
            -milliseconds
        } else {
            milliseconds
        })
    }
}

/// Joins two sides with an operator, if their types allow it.
fn combine(
    left: Expression,
    (operator, offset): (Operator, usize),
    returns_bool: bool,
    matching: Matching,
    right: Expression,
) -> Result<Expression, Failure> {
    let types = [left.value_type(), right.value_type()];
    for (side, value_type) in [&left, &right].into_iter().zip(types) {
        if value_type == ValueType::Window {
            return Err((side.offset, window_without_function()));
        }
    }
    let between_series = types == [ValueType::Vector; 2];
    let invalid = |message: &str| Err((offset, Problem::Invalid(message.to_owned())));
    if operator.is_comparison() && !returns_bool && types == [ValueType::Scalar; 2] {
        return invalid("a comparison between two numbers needs bool, such as 1 == bool 2");
    }
    let has_labels = match &matching {
        Matching::AllLabels => false,
        Matching::On(labels) | Matching::Ignoring(labels) => !labels.is_empty(),
    };
    if has_labels && !between_series {
        return invalid("on and ignoring are only possible between series");
    }
    Ok(Expression {
        offset: left.offset,
        node: Node::Binary {
            operator,
            returns_bool,
            matching: if between_series {
                matching
            } else {
                Matching::AllLabels
            },
            left: Box::new(left),
            right: Box::new(right),
        },
    })
}

fn window_without_function() -> Problem {
    Problem::Invalid("a window needs a function that reads it, such as rate(x[5m])".to_owned())
}

const fn what(value_type: ValueType) -> &'static str {
    match value_type {
        ValueType::Scalar => "a number",
        ValueType::Vector => "series without a window",
        ValueType::Window => "a window",
    }
}

/// The numbers that are written as words.
fn named_number(word: &str) -> Option<f64> {
    if word.eq_ignore_ascii_case("inf") {
        Some(f64::INFINITY)
    } else if word.eq_ignore_ascii_case("nan") {
        Some(f64::NAN)
    } else {
        None
    }
}

/// The value of a duration that stands where a number is expected.
fn seconds(milliseconds: i64) -> f64 {
    // Whole seconds and the rest are converted separately, as Go does, to get the same last digit.
    #[expect(clippy::cast_precision_loss)]
    let [whole, rest] = [milliseconds / 1000, milliseconds % 1000].map(|part| part as f64);
    whole + rest / 1000.0
}

/// Reads a number of seconds as a duration. Prometheus rounds it to nanoseconds, and then leaves out what is
/// less than a millisecond.
fn milliseconds(seconds: f64) -> Option<i64> {
    let nanoseconds = (seconds * 1e9).round();
    #[expect(clippy::cast_precision_loss)]
    let is_valid = nanoseconds.abs() <= MAX_DURATION_MS as f64 * 1e6;
    #[expect(clippy::cast_possible_truncation)]
    is_valid.then_some(nanoseconds as i64 / 1_000_000)
}
