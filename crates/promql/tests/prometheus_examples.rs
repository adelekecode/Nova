//! Reads the examples of Prometheus's own parser, and compares what Nova understands.
//!
//! Each example has to be read as the same tree, or be refused. If Prometheus accepts it, the only reason to
//! refuse it is something that is on the list of what Nova doesn't support. The examples are written in Go, so
//! this has a small reader for the part of Go that they use. Anything it doesn't know stops the test.

use std::{panic::catch_unwind, str::Chars};

use nova_promql::{
    Condition, Expression, Grouping, KNOWN, Kind, Limits, Matching, Node, Problem, Selector, Test,
    parse,
};

const EXAMPLES: &str = include_str!("prometheus/parse_test.go");

/// A value in Go, as far as the examples need it.
#[derive(Clone, Debug, PartialEq)]
enum Go {
    /// A name such as `nil`, `true`, or `SUM`.
    Name(String),
    /// Text can be something else than UTF-8.
    Text(Vec<u8>),
    Number(f64),
    Call(String, Vec<Go>),
    /// A type with its fields or its elements. Elements have no name.
    Literal(String, Vec<(String, Go)>),
}

impl Go {
    /// The value of a field, if it is there.
    fn get(&self, name: &str) -> Option<&Go> {
        let Self::Literal(_, fields) = self else {
            panic!("{self:?} has no fields");
        };
        fields
            .iter()
            .find(|(field, _)| field == name)
            .map(|(_, value)| value)
    }

    fn elements(&self) -> impl Iterator<Item = &Go> {
        let fields = match self {
            Self::Literal(_, fields) => fields.as_slice(),
            Self::Name(name) if name == "nil" => &[],
            _ => panic!("{self:?} has no elements"),
        };
        fields.iter().map(|(_, value)| value)
    }

    fn is_true(value: Option<&Go>) -> bool {
        value.is_some_and(|value| *value == Self::Name("true".to_owned()))
    }

    fn text(&self) -> String {
        let Self::Text(bytes) = self else {
            panic!("{self:?} isn't a text");
        };
        String::from_utf8(bytes.clone()).unwrap()
    }

    fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            _ => panic!("{self:?} isn't a name"),
        }
    }

    fn number(&self) -> f64 {
        match self {
            Self::Number(number) => *number,
            _ => panic!("{self:?} isn't a number"),
        }
    }
}

struct Reader<'a> {
    rest: &'a str,
}

impl Reader<'_> {
    fn skip(&mut self) {
        loop {
            self.rest = self.rest.trim_start();
            let Some(comment) = self.rest.strip_prefix("//") else {
                return;
            };
            self.rest = comment.split_once('\n').map_or("", |(_, rest)| rest);
        }
    }

    fn take(&mut self, expected: &str) -> bool {
        self.skip();
        let rest = self.rest.strip_prefix(expected);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn word(&mut self) -> String {
        self.skip();
        let end = self
            .rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
            .unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        word.to_owned()
    }

    /// Reads sums and products, such as `1*time.Hour + 5*time.Minute`.
    fn value(&mut self) -> Go {
        let mut sum = self.product();
        loop {
            let sign = if self.take("+") {
                1.0
            } else if self.take("-") {
                -1.0
            } else {
                return sum;
            };
            sum = match (sum, self.product()) {
                (Go::Number(a), Go::Number(b)) => Go::Number(a + sign * b),
                (Go::Text(a), Go::Text(b)) => Go::Text([a, b].concat()),
                (a, b) => panic!("{a:?} + {b:?}"),
            };
        }
    }

    fn product(&mut self) -> Go {
        let mut product = self.single();
        while self.take("*") {
            product = Go::Number(product.number() * self.single().number());
        }
        product
    }

    fn single(&mut self) -> Go {
        self.skip();
        match self.rest.chars().next().unwrap() {
            '"' => self.quoted(),
            '`' => {
                let (text, rest) = self.rest[1..].split_once('`').unwrap();
                self.rest = rest;
                Go::Text(text.into())
            }
            '-' => {
                self.take("-");
                Go::Number(-self.single().number())
            }
            '&' => {
                self.take("&");
                self.single()
            }
            '{' => self.literal(String::new()),
            '[' => {
                assert!(self.take("[]"));
                self.take("*");
                let name = self.word();
                self.literal(format!("[]{name}"))
            }
            '0'..='9' => self.read_number(),
            _ => self.named(),
        }
    }

    fn read_number(&mut self) -> Go {
        let word = self.word();
        if let Some(hex) = word.strip_prefix("0x") {
            #[expect(clippy::cast_precision_loss)]
            return Go::Number(u64::from_str_radix(hex, 16).unwrap() as f64);
        }
        // The sign of an exponent isn't a part of a word.
        if word.ends_with('e') && self.rest.starts_with(['-', '+']) {
            let sign = &self.rest[..1];
            self.rest = &self.rest[1..];
            return Go::Number(format!("{word}{sign}{}", self.word()).parse().unwrap());
        }
        Go::Number(word.parse().unwrap())
    }

    fn named(&mut self) -> Go {
        let name = self.word();
        assert!(!name.is_empty(), "unknown Go: {}", &self.rest[..50]);
        match name.as_str() {
            "time.Nanosecond" => return Go::Number(1.0),
            "time.Millisecond" => return Go::Number(1e6),
            "time.Second" => return Go::Number(1e9),
            "time.Minute" => return Go::Number(60e9),
            "time.Hour" => return Go::Number(3600e9),
            "math.MaxInt64" => return Go::Number(9_223_372_036_854_775_807.0),
            "math.MinInt64" => return Go::Number(-9_223_372_036_854_775_808.0),
            _ => {}
        }
        if self.rest.starts_with('{') {
            return self.literal(name);
        }
        if !self.take("(") {
            return Go::Name(name);
        }
        let mut arguments = Vec::new();
        while !self.take(")") {
            arguments.push(self.value());
            self.take(",");
        }
        match (name.as_str(), arguments.as_slice()) {
            ("math.Inf", [sign]) => Go::Number(f64::INFINITY.copysign(sign.number())),
            ("math.NaN", []) => Go::Number(f64::NAN),
            ("float64", [number]) => number.clone(),
            ("strings.Repeat", [Go::Text(text), Go::Number(times)]) =>
            {
                #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Go::Text(text.repeat(*times as usize))
            }
            ("fmt.Sprintf", [format, Go::Number(number)]) => {
                Go::Text(format.text().replace("%f", &format!("{number:.6}")).into())
            }
            _ => Go::Call(name, arguments),
        }
    }

    fn literal(&mut self, name: String) -> Go {
        assert!(self.take("{"), "unknown Go: {}", &self.rest[..50]);
        let mut fields = Vec::new();
        while !self.take("}") {
            let value = self.value();
            if self.take(":") {
                fields.push((value.name().to_owned(), self.value()));
            } else {
                fields.push((String::new(), value));
            }
            self.take(",");
        }
        Go::Literal(name, fields)
    }

    fn quoted(&mut self) -> Go {
        let mut bytes = Vec::new();
        let mut characters = self.rest[1..].chars();
        loop {
            match characters.next().unwrap() {
                '"' => break,
                '\\' => match characters.next().unwrap() {
                    'n' => bytes.push(b'\n'),
                    't' => bytes.push(b'\t'),
                    'r' => bytes.push(b'\r'),
                    'a' => bytes.push(7),
                    'b' => bytes.push(8),
                    'v' => bytes.push(11),
                    'f' => bytes.push(12),
                    'x' => bytes.push(code(&mut characters, 2, 16).try_into().unwrap()),
                    size @ ('u' | 'U') => {
                        let digits = if size == 'u' { 4 } else { 8 };
                        let character = char::from_u32(code(&mut characters, digits, 16));
                        bytes.extend(character.unwrap().to_string().bytes());
                    }
                    first @ '0'..='3' => {
                        let first = first.to_digit(8).unwrap() * 64;
                        bytes.push((first + code(&mut characters, 2, 8)).try_into().unwrap());
                    }
                    other => {
                        assert!(other == '"' || other == '\\', "unknown escape \\{other}");
                        bytes.push(other.try_into().unwrap());
                    }
                },
                other => bytes.extend(other.to_string().bytes()),
            }
        }
        self.rest = characters.as_str();
        Go::Text(bytes)
    }
}

/// Reads the digits of an escaped character.
fn code(characters: &mut Chars<'_>, digits: usize, radix: u32) -> u32 {
    let digits: String = characters.take(digits).collect();
    u32::from_str_radix(&digits, radix).unwrap()
}

/// Checks that a tree of Prometheus has only fields that are compared here.
fn expect_fields(expected: &Go, known: &[&str]) {
    let Go::Literal(_, fields) = expected else {
        panic!("{expected:?} isn't a part of a tree");
    };
    for (field, value) in fields {
        assert!(
            known.contains(&field.as_str()),
            "the field {field} isn't compared: {value:?}"
        );
    }
}

/// Compares the trees of Prometheus and Nova.
fn compare(expected: &Go, found: &Expression) {
    let Go::Literal(kind, _) = expected else {
        panic!("{expected:?} isn't a tree");
    };
    let field = |name| {
        expected
            .get(name)
            .unwrap_or_else(|| panic!("{kind} has no {name}"))
    };
    if kind != "ParenExpr"
        && let Some(start) = start_of(expected)
    {
        assert_eq!(start, found.offset, "the position of {kind}");
    }
    match (kind.as_str(), &found.node) {
        // Brackets and a plus have no meaning once the tree is there.
        ("ParenExpr", _) => {
            expect_fields(expected, &["Expr", "PosRange"]);
            compare_inner(field("Expr"), found);
        }
        ("UnaryExpr", _) if field("Op").name() == "ADD" => {
            compare_inner(field("Expr"), found);
        }
        ("UnaryExpr", Node::Negate(inner)) => {
            expect_fields(expected, &["Op", "Expr", "StartPos"]);
            assert_eq!(field("Op").name(), "SUB");
            compare(field("Expr"), inner);
        }
        ("NumberLiteral", Node::Number(number)) => {
            expect_fields(expected, &["Val", "PosRange", "Duration"]);
            let value = expected.get("Val").map_or(0.0, Go::number);
            assert!(value.to_bits() == number.to_bits() || (value.is_nan() && number.is_nan()));
        }
        ("VectorSelector", Node::Selector(selector)) => compare_selector(expected, selector),
        (
            "MatrixSelector",
            Node::Window {
                selector,
                milliseconds,
            },
        ) => {
            expect_fields(expected, &["VectorSelector", "Range", "EndPos"]);
            compare_selector(field("VectorSelector"), selector);
            assert_eq!(milliseconds_of(field("Range")), *milliseconds);
        }
        ("Call", Node::Call(function, arguments)) => {
            expect_fields(expected, &["Func", "Args", "PosRange"]);
            let name = Go::Text(function.name().into());
            assert_eq!(
                *field("Func"),
                Go::Call("MustGetFunction".to_owned(), vec![name])
            );
            let expected: Vec<_> = expected
                .get("Args")
                .map_or(Vec::new(), |a| a.elements().collect());
            assert_eq!(expected.len(), arguments.len());
            for (expected, found) in expected.into_iter().zip(arguments) {
                compare(expected, found);
            }
        }
        (
            "AggregateExpr",
            Node::Aggregate {
                aggregation,
                grouping,
                argument,
            },
        ) => {
            expect_fields(expected, &["Op", "Expr", "Grouping", "Without", "PosRange"]);
            assert_eq!(field("Op").name().to_lowercase(), aggregation.name());
            let labels = texts(expected.get("Grouping"));
            let expected_grouping = if Go::is_true(expected.get("Without")) {
                Grouping::Without(labels)
            } else {
                Grouping::By(labels)
            };
            assert_eq!(expected_grouping, *grouping);
            compare(field("Expr"), argument);
        }
        (
            "BinaryExpr",
            Node::Binary {
                operator,
                returns_bool,
                matching,
                left,
                right,
            },
        ) => {
            expect_fields(
                expected,
                &["Op", "LHS", "RHS", "VectorMatching", "ReturnBool"],
            );
            assert_eq!(operator_name(field("Op").name()), operator.name());
            assert_eq!(Go::is_true(expected.get("ReturnBool")), *returns_bool);
            assert_eq!(expected_matching(expected.get("VectorMatching")), *matching);
            compare(field("LHS"), left);
            compare(field("RHS"), right);
        }
        _ => panic!("expected {expected:?}, but found {found:?}"),
    }
}

/// Where Prometheus says that something starts. It leaves out a 0 in some examples.
fn start_of(expected: &Go) -> Option<usize> {
    let range = expected.get("PosRange")?;
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(range.get("Start").map_or(0.0, Go::number) as usize)
}

/// Compares what is in brackets or after a plus. Nova's tree has neither, so it only has the place where they start.
fn compare_inner(expected: &Go, found: &Expression) {
    let inner = Expression {
        offset: start_of(expected).unwrap_or(found.offset),
        ..found.clone()
    };
    compare(expected, &inner);
}

fn compare_selector(expected: &Go, found: &Selector) {
    expect_fields(
        expected,
        &["Name", "LabelMatchers", "OriginalOffset", "PosRange"],
    );
    let offset = expected.get("OriginalOffset").map_or(0, milliseconds_of);
    assert_eq!(offset, found.offset_milliseconds);
    // Prometheus adds the name of the metric at the end, and Nova at the start.
    let mut expected_conditions: Vec<[String; 3]> = expected
        .get("LabelMatchers")
        .unwrap()
        .elements()
        .map(|matcher| {
            let Go::Call(function, arguments) = matcher else {
                panic!("unknown condition {matcher:?}");
            };
            assert_eq!(function, "MustLabelMatcher");
            let [operator, label, value] = arguments.as_slice() else {
                panic!("unknown condition {matcher:?}");
            };
            let label = match label {
                Go::Name(name) if name == "model.MetricNameLabel" => "__name__".to_owned(),
                label => label.text(),
            };
            [operator.name().to_owned(), label, value.text()]
        })
        .collect();
    let mut conditions: Vec<[String; 3]> = found.conditions.iter().map(describe).collect();
    expected_conditions.sort();
    conditions.sort();
    assert_eq!(expected_conditions, conditions);
    if let Some(name) = expected.get("Name") {
        assert_eq!(found.metric(), Some(name.text().as_str()));
    }
}

fn describe(condition: &Condition) -> [String; 3] {
    let (operator, value) = match &condition.test {
        Test::Equal(value) => ("labels.MatchEqual", value.as_str()),
        Test::NotEqual(value) => ("labels.MatchNotEqual", value.as_str()),
        Test::Matches(pattern) => ("labels.MatchRegexp", pattern.as_str()),
        Test::DoesNotMatch(pattern) => ("labels.MatchNotRegexp", pattern.as_str()),
    };
    [operator, &condition.label, value].map(str::to_owned)
}

#[expect(clippy::cast_possible_truncation)]
fn milliseconds_of(nanoseconds: &Go) -> i64 {
    (nanoseconds.number() / 1e6) as i64
}

fn texts(list: Option<&Go>) -> Vec<String> {
    list.map_or(Vec::new(), |list| list.elements().map(Go::text).collect())
}

fn expected_matching(matching: Option<&Go>) -> Matching {
    let Some(matching) = matching else {
        return Matching::AllLabels;
    };
    expect_fields(matching, &["Card", "MatchingLabels", "On"]);
    let card = matching.get("Card").map_or("CardOneToOne", Go::name);
    assert_eq!(card, "CardOneToOne");
    let labels = texts(matching.get("MatchingLabels"));
    match (
        Go::is_true(matching.get("On")),
        matching.get("MatchingLabels"),
    ) {
        (true, _) => Matching::On(labels),
        (false, Some(_)) => Matching::Ignoring(labels),
        (false, None) => Matching::AllLabels,
    }
}

fn operator_name(name: &str) -> &'static str {
    match name {
        "ADD" => "+",
        "SUB" => "-",
        "MUL" => "*",
        "DIV" => "/",
        "MOD" => "%",
        "POW" => "^",
        "EQLC" => "==",
        "NEQ" => "!=",
        "GTR" => ">",
        "LSS" => "<",
        "GTE" => ">=",
        "LTE" => "<=",
        other => panic!("unknown operator {other}"),
    }
}

/// How an example ended.
#[derive(Clone, Copy)]
enum Outcome {
    Same,
    Unsupported,
    Invalid,
}

fn check(example: &Go) -> Outcome {
    let Some(Go::Text(query)) = example.get("input") else {
        panic!("{example:?} has no input");
    };
    let must_fail = Go::is_true(example.get("fail"));
    let Ok(query) = str::from_utf8(query) else {
        // Nova only gets queries that are UTF-8. The server refuses others earlier.
        assert!(must_fail);
        return Outcome::Invalid;
    };
    // This is shown only if an example fails.
    println!("{}", query.chars().take(200).collect::<String>());
    match parse(query, &Limits::default()) {
        Ok(found) => {
            assert!(!must_fail, "Prometheus refuses it, and Nova reads {found}");
            compare(example.get("expected").unwrap(), &found);
            Outcome::Same
        }
        Err(_) if must_fail => Outcome::Invalid,
        Err(error) => {
            let Problem::Unsupported(known) = error.problem else {
                // Prometheus accepts any bytes in a text, and Nova only UTF-8.
                let is_not_utf8 = query.contains(r"\xFF") && error.to_string().contains("UTF-8");
                assert!(is_not_utf8, "Prometheus accepts it, and Nova says: {error}");
                return Outcome::Unsupported;
            };
            assert!(KNOWN.contains(known) && !known.supported);
            if known.kind != Kind::Form {
                assert!(query.to_lowercase().contains(known.name), "{error}");
            }
            Outcome::Unsupported
        }
    }
}

#[test]
fn every_example_is_read_as_in_prometheus_or_refused_for_a_known_reason() {
    let (_, start) = EXAMPLES.split_once("var testExpr = []struct {").unwrap();
    let (_, start) = start.split_once("\n}").unwrap();
    let Go::Literal(_, examples) = Reader { rest: start }.literal(String::new()) else {
        unreachable!();
    };
    let mut counts = [0; 3];
    let mut failed = 0;
    for (_, example) in &examples {
        // So that one run shows every example that fails.
        match catch_unwind(|| check(example)) {
            Ok(outcome) => counts[outcome as usize] += 1,
            Err(_) => failed += 1,
        }
    }
    assert_eq!(failed, 0, "of {} examples", examples.len());
    // Fewer would mean that a part of the file wasn't read.
    assert_eq!(counts, [103, 108, 168], "same, unsupported, and invalid");
}
