//! What each kind of expression is read as, and where errors point.

use std::thread;

use nova_promql::{Expression, Kind, Limits, MAX_PATTERNS, Problem, ValueType, parse};
use proptest::prelude::*;

fn read(query: &str) -> Expression {
    parse(query, &Limits::default()).unwrap_or_else(|error| panic!("{query}: {error}"))
}

/// Reads a query, and writes it with a single way to say everything.
fn meaning(query: &str) -> String {
    let written = read(query).to_string();
    assert_eq!(read(&written).to_string(), written, "{query}");
    written
}

fn refusal(query: &str) -> String {
    match parse(query, &Limits::default()) {
        Ok(expression) => panic!("{query} was read as {expression}"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn selectors() {
    for (query, expected) in [
        ("cpu", r#"{"__name__"="cpu"}"#),
        (
            "job:cpu.total:rate5m",
            r#"{"__name__"="job:cpu.total:rate5m"}"#,
        ),
        ("größe", r#"{"__name__"="größe"}"#),
        ("cpu{}", r#"{"__name__"="cpu"}"#),
        (
            r#"cpu { host = "a" , } "#,
            r#"{"__name__"="cpu", "host"="a"}"#,
        ),
        (
            r#"{"cpu-usage", host='a'}"#,
            r#"{"__name__"="cpu-usage", "host"="a"}"#,
        ),
        (r#"{"a.b"!=`c\d`, x="y"}"#, r#"{"a.b"!="c\\d", "x"="y"}"#),
        // A name with dots or letters of another alphabet needs no quotes.
        (
            r#"cpu{service.name="shop", _.größe_2!="x", a..=~"b|c"}"#,
            r#"{"__name__"="cpu", "service.name"="shop", "_.größe_2"!="x", "a.."=~"b|c"}"#,
        ),
        (
            r#"{"http route"="/", "1a"="b", "a:b"="c"}"#,
            r#"{"http route"="/", "1a"="b", "a:b"="c"}"#,
        ),
        (
            r#"{__name__=~"a.*", b!~"c|d"}"#,
            r#"{"__name__"=~"a.*", "b"!~"c|d"}"#,
        ),
        (r#"{a="", b="c"}"#, r#"{"a"="", "b"="c"}"#),
        (r#"{a!=""}"#, r#"{"a"!=""}"#),
        (r#"{a=~".+"}"#, r#"{"a"=~".+"}"#),
        (
            r#"{a!~".*", sum="x", by="y", inf="z"}"#,
            r#"{"a"!~".*", "sum"="x", "by"="y", "inf"="z"}"#,
        ),
        (
            "{a=\"x\" # the first }\n , b=\"y\"}",
            r#"{"a"="x", "b"="y"}"#,
        ),
        (r#"{"a", "b"}"#, r#"{"__name__"="a", "__name__"="b"}"#),
        ("cpu[5m]", r#"{"__name__"="cpu"}[300000ms]"#),
        ("cpu [ 1h30m ]", r#"{"__name__"="cpu"}[5400000ms]"#),
        ("cpu[300]", r#"{"__name__"="cpu"}[300000ms]"#),
        ("cpu[0.5]", r#"{"__name__"="cpu"}[500ms]"#),
        ("cpu[+5m]", r#"{"__name__"="cpu"}[300000ms]"#),
        ("cpu offset 1h", r#"{"__name__"="cpu"} offset 3600000ms"#),
        ("cpu OFFSET -1.5", r#"{"__name__"="cpu"} offset -1500ms"#),
        (
            "cpu[5m] offset 1h",
            r#"{"__name__"="cpu"}[300000ms] offset 3600000ms"#,
        ),
        ("offset offset 5s", r#"{"__name__"="offset"} offset 5000ms"#),
        ("cpu offset --5s", r#"{"__name__"="cpu"} offset 5000ms"#),
        // It is a subtraction of the number, and not a longer offset.
        (
            "cpu offset 5s - 1",
            r#"({"__name__"="cpu"} offset 5000ms) - (1)"#,
        ),
        (
            "cpu offset 2^2",
            r#"({"__name__"="cpu"} offset 2000ms) ^ (2)"#,
        ),
    ] {
        assert_eq!(meaning(query), expected, "{query}");
    }
    assert_eq!(
        read(r#"{a="b", __name__="cpu"}"#).value_type(),
        ValueType::Vector
    );
    assert_eq!(read("cpu[5m]").value_type(), ValueType::Window);
}

/// Most keywords can also be the name of a metric.
#[test]
fn keywords_as_names() {
    for word in [
        "and",
        "or",
        "unless",
        "bitand",
        "by",
        "without",
        "offset",
        "sum",
        "topk",
        "start",
        "end",
        "step",
        "range",
        "anchored",
        "fill",
        "fill_left",
        "SUM",
        "rate",
        "time",
        "max_of",
    ] {
        assert_eq!(meaning(word), format!(r#"{{"__name__"="{word}"}}"#));
        let expected = format!(r#"({{"__name__"="{word}"}}) + (1)"#);
        assert_eq!(meaning(&format!("{word} + 1")), expected);
    }
    for word in [
        "bool",
        "on",
        "ignoring",
        "group_left",
        "GROUP_RIGHT",
        "atan2",
    ] {
        assert_eq!(
            refusal(word),
            format!("at 1:1: expected a value, but found {word:?}")
        );
        assert_eq!(
            meaning(&format!("{{{word:?}}}")),
            format!(r#"{{"__name__"="{word}"}}"#)
        );
    }
}

#[test]
fn numbers() {
    for (query, expected) in [
        ("1", "1"),
        ("-1", "-1"),
        ("+1.5", "1.5"),
        ("0x1F", "31"),
        ("010", "8"),
        ("5m", "300"),
        ("1.5e300", "1.5e300"),
        ("1e-9", "1e-9"),
        ("Inf", "Inf"),
        ("-iNf", "-Inf"),
        ("NaN", "NaN"),
        ("1500ms", "1.5"),
        ("(2)", "2"),
        ("--2", "2"),
    ] {
        assert_eq!(meaning(query), expected, "{query}");
        assert_eq!(read(query).value_type(), ValueType::Scalar);
    }
}

#[test]
fn operators_bind_as_in_prometheus() {
    for (query, expected) in [
        ("1+2*3", "(1) + ((2) * (3))"),
        ("1*2+3", "((1) * (2)) + (3)"),
        ("1-2-3", "((1) - (2)) - (3)"),
        ("1/2%3", "((1) / (2)) % (3)"),
        ("2^3^2", "(2) ^ ((3) ^ (2))"),
        ("-1^2", "-((1) ^ (2))"),
        ("2^-1*3", "((2) ^ (-1)) * (3)"),
        ("2^-1^2", "(2) ^ (-((1) ^ (2)))"),
        ("(1+2)*3", "((1) + (2)) * (3)"),
        ("1 + 2 > bool 3 * 4", "((1) + (2)) > bool ((3) * (4))"),
        ("1 < bool 2 == bool 3", "((1) < bool (2)) == bool (3)"),
        ("-1*2", "(-1) * (2)"),
    ] {
        assert_eq!(meaning(query), expected, "{query}");
    }
    let a = r#"{"__name__"="a"}"#;
    let b = r#"{"__name__"="b"}"#;
    for (query, expected) in [
        ("-a", format!("-({a})")),
        ("+a", a.to_owned()),
        ("-a*b", format!("(-({a})) * ({b})")),
        ("a-b", format!("({a}) - ({b})")),
        ("a>1", format!("({a}) > (1)")),
        ("a != BOOL b", format!("({a}) != bool ({b})")),
        ("a / on(x, y,) b", format!(r#"({a}) / on ("x", "y") ({b})"#)),
        (
            "a / ignoring(x, x) b",
            format!(r#"({a}) / ignoring ("x") ({b})"#),
        ),
        (
            "a <= bool on(by, \"d-e\", a:b) b",
            format!(r#"({a}) <= bool on ("by", "d-e", "a:b") ({b})"#),
        ),
        ("a * on() b", format!("({a}) * on () ({b})")),
        // Without series on both sides, this has no meaning, and Prometheus ignores it.
        ("a * on() 1", format!("({a}) * (1)")),
    ] {
        assert_eq!(meaning(query), expected, "{query}");
    }
}

#[test]
fn functions_and_aggregations() {
    let x = r#"{"__name__"="x"}"#;
    for (query, expected) in [
        ("rate(x[5m])", format!("rate({x}[300000ms])")),
        (
            "quantile_over_time ( .9 , x[1m] offset 1s )",
            format!("quantile_over_time(0.9, {x}[60000ms] offset 1000ms)"),
        ),
        ("time()", "time()".to_owned()),
        ("rate((x[5m]))", format!("rate({x}[300000ms])")),
        ("sum(x)", format!("sum by () ({x})")),
        ("SUM by (a) (x)", format!(r#"sum by ("a") ({x})"#)),
        ("avg(x) By (a, b)", format!(r#"avg by ("a", "b") ({x})"#)),
        (
            "count without (a) (x)",
            format!(r#"count without ("a") ({x})"#),
        ),
        (
            "sum by (service.name, \"http route\", größe) (x)",
            format!(r#"sum by ("service.name", "http route", "größe") ({x})"#),
        ),
        (
            "sum without (service.name) (x)",
            format!(r#"sum without ("service.name") ({x})"#),
        ),
        ("min(x) without ()", format!("min without () ({x})")),
        (
            "max by (on, sum, \"a b\") (x > 1)",
            format!(r#"max by ("on", "sum", "a b") (({x}) > (1))"#),
        ),
        (
            "sum(rate(x[5m])) by (a) / sum(x)",
            format!(r#"(sum by ("a") (rate({x}[300000ms]))) / (sum by () ({x}))"#),
        ),
    ] {
        assert_eq!(meaning(query), expected, "{query}");
    }
    assert_eq!(read("time() * 2").value_type(), ValueType::Scalar);
    assert_eq!(read("2 * -rate(x[1m]) ^ 2").value_type(), ValueType::Vector);
    assert_eq!(read("sum(x) + 1").value_type(), ValueType::Vector);
}

#[test]
fn expressions_know_where_they_start() {
    let query = "sum(\n  rate(x[5m])\n)";
    let nova_promql::Node::Aggregate { argument, .. } = read(query).node else {
        panic!("this is an aggregation");
    };
    assert_eq!(argument.position(query).to_string(), "2:3");
}

/// What Nova leaves out is named, with the place where it stands.
#[test]
fn what_is_not_supported_is_named() {
    for (query, position, kind, name) in [
        (
            "histogram_quantile(0.9, x)",
            "1:1",
            Kind::Function,
            "histogram_quantile",
        ),
        ("1 +\n  abs(x)", "2:3", Kind::Function, "abs"),
        ("start()", "1:1", Kind::Function, "start"),
        ("topk(5, x)", "1:1", Kind::Aggregation, "topk"),
        ("TOPK by (a) (5, x)", "1:1", Kind::Aggregation, "topk"),
        ("a and b", "1:3", Kind::Operator, "and"),
        ("a OR b", "1:3", Kind::Operator, "or"),
        ("a unless on(x) b", "1:3", Kind::Operator, "unless"),
        ("a atan2 b", "1:3", Kind::Operator, "atan2"),
        ("a bitxor b", "1:3", Kind::Operator, "bitxor"),
        ("a </ 1", "1:3", Kind::Operator, "</"),
        ("a >/ 1", "1:3", Kind::Operator, ">/"),
        (
            "a * on(x) group_left(y) b",
            "1:11",
            Kind::Modifier,
            "group_left",
        ),
        (
            "a * ignoring(x) Group_Right b",
            "1:17",
            Kind::Modifier,
            "group_right",
        ),
        ("a + fill(0) b", "1:5", Kind::Modifier, "fill"),
        (
            "a + on(x) fill_left (0) b",
            "1:11",
            Kind::Modifier,
            "fill_left",
        ),
        ("a @ 1", "1:3", Kind::Modifier, "@"),
        ("a[5m] @ end()", "1:7", Kind::Modifier, "@"),
        ("a[5m] anchored", "1:7", Kind::Modifier, "anchored"),
        ("a smoothed", "1:3", Kind::Modifier, "smoothed"),
        ("a[5m:]", "1:2", Kind::Form, "subqueries"),
        (
            "max_over_time(rate(a[1m])[1h:1m])",
            "1:26",
            Kind::Form,
            "subqueries",
        ),
        ("a[5m*2]", "1:5", Kind::Form, "calculated durations"),
        ("a[(5m)]", "1:3", Kind::Form, "calculated durations"),
        ("a[step()]", "1:3", Kind::Form, "calculated durations"),
        (
            "a offset -max_of(1m, 2m)",
            "1:11",
            Kind::Form,
            "calculated durations",
        ),
        ("\"text\"", "1:1", Kind::Form, "strings as values"),
        (r#"a{b=~"\\Qc\\E"}"#, "1:6", Kind::Form, "patterns with \\Q"),
        (
            r#"a{b=~"\\p{Greek}"}"#,
            "1:6",
            Kind::Form,
            "patterns with \\p",
        ),
    ] {
        let error = parse(query, &Limits::default()).unwrap_err();
        let known = error
            .unsupported()
            .unwrap_or_else(|| panic!("{query}: {error}"));
        assert_eq!((known.kind, known.name), (kind, name), "{query}");
        assert_eq!(error.position.to_string(), position, "{query}");
    }
    assert_eq!(
        refusal("histogram_quantile(0.9, x)"),
        "at 1:1: the function histogram_quantile isn't supported by Nova. \
         See https://github.com/adelekecode/Nova/blob/main/docs/PROMQL.md"
    );
    let error = refusal("x[1h:1m]");
    assert!(
        error.starts_with("at 1:2: subqueries aren't supported by Nova. "),
        "{error}"
    );
}

#[test]
#[expect(clippy::too_many_lines)]
fn mistakes_are_explained() {
    for (query, expected) in [
        ("", "1:1: the query is empty"),
        (" # only a comment", "1:1: the query is empty"),
        ("rat(x[5m])", "1:1: unknown function \"rat\""),
        ("RATE(x[5m])", "1:1: unknown function \"RATE\""),
        (
            "x +",
            "1:4: expected a value, but found the end of the query",
        ),
        (
            "x y",
            "1:3: expected an operator or the end, but found \"y\"",
        ),
        ("x = 1", "1:3: expected an operator or the end, but found ="),
        ("(x", "1:3: expected ), but found the end of the query"),
        ("x)", "1:2: expected an operator or the end, but found )"),
        (
            "x{",
            "1:3: expected a label or }, but found the end of the query",
        ),
        ("x{a}", "1:4: expected =, !=, =~, or !~, but found }"),
        ("x{a=}", "1:5: expected a text in quotes, but found }"),
        ("x{a=b}", "1:5: expected a text in quotes, but found \"b\""),
        ("x{,}", "1:3: expected a label or }, but found ,"),
        ("x{a=\"b\" c=\"d\"}", "1:9: expected }, but found \"c\""),
        (
            "x{a:b=\"c\"}",
            "1:4: expected =, !=, =~, or !~, but found :",
        ),
        (
            "x{__name__=\"y\"}",
            "1:3: the name of the metric is given twice",
        ),
        ("x{\"y\"}", "1:3: the name of the metric is given twice"),
        ("{a=\"b", "1:4: this text has no end. A \" is missing"),
        (
            "{a=~\"(\"}",
            "1:5: the pattern \"(\" isn't valid: a ) is missing",
        ),
        ("x[5m", "1:5: expected ], but found the end of the query"),
        ("x[]", "1:3: expected the length of the window, but found ]"),
        (
            "x[0]",
            "1:2: a window has to be at least one millisecond long",
        ),
        (
            "x[-5m]",
            "1:2: a window has to be at least one millisecond long",
        ),
        ("x[Inf]", "1:3: the duration is too long"),
        ("x[1e11]", "1:3: the duration is too long"),
        ("x[5x]", "1:3: \"5x\" isn't a number or a duration"),
        ("x offset 1m offset 1m", "1:13: offset is given twice"),
        (
            "x offset 1m [5m]",
            "1:13: the window has to come before offset",
        ),
        (
            "x offset y",
            "1:10: expected how far to go back, but found \"y\"",
        ),
        (
            "1 offset 1m",
            "1:3: offset is only possible directly after a selector or its window",
        ),
        (
            "(x) offset 1m",
            "1:5: offset is only possible directly after a selector or its window",
        ),
        (
            "(x)[5m]",
            "1:4: a window is only possible directly after a selector, such as x[5m]",
        ),
        (
            "x[5m][5m]",
            "1:6: a window is only possible directly after a selector, such as x[5m]",
        ),
        (
            "rate(x)",
            "1:6: the function rate needs a window, such as rate(x[5m]) here, not series without a window",
        ),
        (
            "rate(1)",
            "1:6: the function rate needs a window, such as rate(x[5m]) here, not a number",
        ),
        (
            "quantile_over_time(x, x[5m])",
            "1:20: the function quantile_over_time needs a number here, not series without a window",
        ),
        ("rate()", "1:1: the function rate has one argument"),
        ("rate(x[5m], 1)", "1:1: the function rate has one argument"),
        (
            "quantile_over_time(1)",
            "1:1: the function quantile_over_time has 2 arguments",
        ),
        ("time(1)", "1:1: the function time has no arguments"),
        (
            "rate(x[5m],)",
            "1:12: expected another argument after the comma, but found )",
        ),
        ("sum()", "1:5: expected a value, but found )"),
        ("sum(x, x)", "1:6: the aggregation sum has one argument"),
        (
            "sum(1)",
            "1:5: the aggregation sum needs series, not a number",
        ),
        (
            "sum(x[5m])",
            "1:5: the aggregation sum needs series, not a window",
        ),
        (
            "sum by (a) (x) by (b)",
            "1:16: expected an operator or the end, but found \"by\"",
        ),
        ("sum by a (x)", "1:8: expected (, but found \"a\""),
        ("sum by (a b) (x)", "1:11: expected ), but found \"b\""),
        (
            "sum by (,) (x)",
            "1:9: expected the name of a label or ), but found ,",
        ),
        (
            "sum by (\"\") (x)",
            "1:9: expected the name of a label or ), but found the text \"\"",
        ),
        (
            "sum by (inf) (x)",
            "1:9: expected the name of a label or ), but found \"inf\"",
        ),
        (
            "1 == 2",
            "1:3: a comparison between two numbers needs bool, such as 1 == bool 2",
        ),
        (
            "1 + bool 2",
            "1:3: bool is only possible with a comparison, such as == or >",
        ),
        (
            "x + on(a) 1",
            "1:3: on and ignoring are only possible between series",
        ),
        (
            "x[5m] + 1",
            "1:1: a window needs a function that reads it, such as rate(x[5m])",
        ),
        (
            "-x[5m]",
            "1:2: a window needs a function that reads it, such as rate(x[5m])",
        ),
        ("1 ! 2", "1:3: unexpected character \"!\""),
        ("é + ½", "1:5: unexpected character \"½\""),
    ] {
        assert_eq!(refusal(query), format!("at {expected}"), "{query}");
    }
}

/// A selector must not find everything because of a spelling mistake.
#[test]
fn a_selector_needs_a_condition_that_a_missing_label_fails() {
    for query in [
        "{}",
        r#"{a=""}"#,
        r#"{a=~".*"}"#,
        r#"{a!="b"}"#,
        r#"{a!~"b|c"}"#,
        r#"{a=~"b|"}"#,
        r#"{""}"#,
        r#"{a="", b!="c"}"#,
    ] {
        assert!(
            refusal(query).contains("this selects every series"),
            "{query}"
        );
        // Next to a name, all of these are useful.
        read(&format!(
            "x{}",
            if query == r#"{""}"# { "{}" } else { query }
        ));
    }
}

#[test]
fn long_parts_of_a_query_are_cut_in_errors() {
    let error = refusal(&format!("{}(x)", "é".repeat(1000)));
    assert_eq!(
        error,
        format!("at 1:1: unknown function \"{}\"…", "é".repeat(64))
    );
    let error = refusal("\"\\x\n\"(x)");
    assert!(!error.contains('\n'), "{error}");
}

#[test]
fn the_text_has_a_longest_length() {
    let limits = Limits {
        text_bytes: 10,
        ..Limits::default()
    };
    assert!(parse("1234567890", &limits).is_ok());
    let error = parse("12345678901", &limits).unwrap_err();
    assert_eq!(
        error.to_string(),
        "at 1:1: the query has 11 bytes, and at most 10 are allowed"
    );
    assert!(matches!(error.problem, Problem::TooLarge(_)));
    assert_eq!(Limits::default().text_bytes, 262_144);
}

/// Every way in which a query can contain itself stops at the same depth.
#[test]
fn nesting_has_a_limit() {
    let limit = Limits::default().nesting;
    assert_eq!(limit, 64);
    let repeated = |before: &str, middle: &str, after: &str, times: usize| {
        format!("{}{middle}{}", before.repeat(times), after.repeat(times))
    };
    for (before, middle, after) in [
        ("(", "1", ")"),
        ("sum(", "x", ")"),
        ("-", "x", ""),
        ("2^", "2", ""),
        ("2*(1+", "1", ")"),
        ("1 + sum by (a) (x * ", "x", ")"),
    ] {
        read(&repeated(before, middle, after, limit));
        let query = repeated(before, middle, after, limit + 1);
        let error = parse(&query, &Limits::default()).unwrap_err();
        assert!(
            matches!(error.problem, Problem::TooLarge(_)),
            "{query}: {error}"
        );
        assert!(
            error
                .to_string()
                .ends_with("nested more than 64 levels deep"),
            "{error}"
        );
        // The brackets don't have to be complete, and there can be as many as fit.
        assert!(parse(&before.repeat(20_000), &Limits::default()).is_err());
    }
}

#[test]
fn the_number_of_parts_has_a_limit() {
    let chain = |operators: usize| format!("1{}", "+1".repeat(operators));
    read(&chain(1000));
    let error = parse(&chain(1001), &Limits::default()).unwrap_err();
    assert!(
        error.to_string().contains("more than 1000 functions"),
        "{error}"
    );
    assert_eq!(error.position.column, 2002);
    for (start, part, end) in [
        ("sum by (", "a,", ") (x)"),
        ("x{", "a=\"b\",", "}"),
        ("x + on (", "a,", ") x"),
        ("1", "+x", ""),
        ("1", "+time()", ""),
        ("sum by () (x", "+x", ")"),
    ] {
        let query = format!("{start}{}{end}", part.repeat(1001));
        let error = parse(&query, &Limits::default()).unwrap_err();
        assert!(
            matches!(error.problem, Problem::TooLarge(_)),
            "{part}: {error}"
        );
    }
}

#[test]
fn the_number_of_patterns_has_a_limit() {
    let query = |count: usize| format!("x{{{}}}", "a=~\"b.\",".repeat(count));
    read(&query(MAX_PATTERNS));
    let error = parse(&query(MAX_PATTERNS + 1), &Limits::default()).unwrap_err();
    assert!(
        error.to_string().ends_with("more than 100 patterns"),
        "{error}"
    );
    // Lists of values don't count, because nothing is compiled for them.
    read(&query(500).replace("b.", "b|c"));
}

/// The server reads queries on threads with 2 MiB, and an unoptimized build needs the most.
#[test]
fn the_largest_query_fits_on_a_small_stack() {
    let query = format!(
        "{}x{}{}",
        "1 + 2 * -(1 + 2 * 2^".repeat(21),
        ")".repeat(21),
        "+1".repeat(800)
    );
    thread::Builder::new()
        .stack_size(1024 * 1024)
        .spawn(move || {
            let expression = read(&query);
            assert_eq!(expression.value_type(), ValueType::Vector);
            assert_eq!(expression.clone().to_string(), expression.to_string());
        })
        .unwrap()
        .join()
        .unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Whatever is accepted can be written and read again, and errors are one short line inside of the query.
    #[test]
    fn any_combination_is_read_or_explained(parts in prop::collection::vec(prop::sample::select(vec![
        "x", "rate", "sum", "time", "(", ")", "{", "}", "[", "]", ",", "a", "=", "=~", "!=", "\"b.\"", "'c|d'",
        "5m", "1.5", "0x1f", "+", "-", "*", "^", ">", "==", "bool", "on", "by", "without", "offset", " ",
        "\n", "#", "[5m]", "(x[5m])", "{a=\"b\"}", "\\", "é", "inf", ":", "@", "and", "topk", "`",
    ]), 0..12)) {
        for separator in ["", " "] {
            let query = parts.join(separator);
            match parse(&query, &Limits::default()) {
                Ok(expression) => {
                    let written = expression.to_string();
                    prop_assert_eq!(read(&written).to_string(), written);
                }
                Err(error) => {
                    let line = query.split('\n').nth(error.position.line - 1).unwrap();
                    prop_assert!(error.position.column <= line.chars().count() + 1);
                    prop_assert!(!error.to_string().contains('\n'));
                    prop_assert!(error.to_string().len() < 1000);
                }
            }
        }
    }
}
