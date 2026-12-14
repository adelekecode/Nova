//! Reading a query must never panic, stay within its limits, and not depend on how the query is written.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nova_promql::{Condition, Expression, Limits, Node, Problem, Selector, Test, ValueType, parse};

fuzz_target!(|query: &str| {
    let limits = Limits::default();
    let expression = match parse(query, &limits) {
        Ok(expression) => expression,
        Err(error) => {
            let line = query
                .split('\n')
                .nth(error.position.line - 1)
                .expect("the line exists");
            assert!(error.position.column <= line.chars().count() + 1);
            let message = error.to_string();
            assert!(!message.contains('\n') && message.len() < 1000, "{message}");
            assert!(!matches!(error.problem, Problem::Unsupported(known) if known.supported));
            return;
        }
    };
    let mut parts = 0;
    check(&expression, &mut parts);
    assert!(parts <= limits.parts);

    // Written with all brackets, it can need more levels than before, but has the same meaning.
    let written = expression.to_string();
    let generous = Limits {
        text_bytes: usize::MAX,
        nesting: 2 * limits.parts,
        parts: 2 * limits.parts,
    };
    if depth(&written) < 100 {
        let again = parse(&written, &generous).expect("what was written can be read");
        assert_eq!(again.to_string(), written);
    }
});

/// Checks what the documentation of the tree promises, and counts its parts.
fn check(expression: &Expression, parts: &mut usize) {
    *parts += 1;
    match &expression.node {
        // A number isn't counted, because there is one at most for each of the others.
        Node::Number(_) => *parts -= 1,
        Node::Selector(selector) => check_selector(selector),
        Node::Window {
            selector,
            milliseconds,
        } => {
            assert!(*milliseconds > 0);
            check_selector(selector);
        }
        Node::Negate(inner) => {
            assert_ne!(inner.value_type(), ValueType::Window);
            check(inner, parts);
        }
        Node::Call(function, arguments) => {
            let types: Vec<_> = arguments.iter().map(Expression::value_type).collect();
            assert_eq!(types, function.arguments());
            for argument in arguments {
                check(argument, parts);
            }
        }
        Node::Aggregate { argument, .. } => {
            assert_eq!(argument.value_type(), ValueType::Vector);
            check(argument, parts);
        }
        Node::Binary {
            operator,
            returns_bool,
            left,
            right,
            ..
        } => {
            let types = [left.value_type(), right.value_type()];
            assert!(!types.contains(&ValueType::Window));
            assert!(operator.is_comparison() || !returns_bool);
            assert!(!operator.is_comparison() || *returns_bool || types != [ValueType::Scalar; 2]);
            check(left, parts);
            check(right, parts);
        }
    }
}

fn check_selector(selector: &Selector) {
    assert!(!selector.conditions.iter().all(Condition::accepts_missing));
    for condition in &selector.conditions {
        if let Test::Matches(pattern) | Test::DoesNotMatch(pattern) = &condition.test {
            // A list of values has to mean the same as the expression that it was written as.
            for value in pattern.values().unwrap_or_default() {
                assert!(pattern.compile().matches(value));
            }
        }
    }
}

/// How many brackets are open at once. Those in texts are counted too, which only skips some queries.
fn depth(written: &str) -> usize {
    let mut open = 0_usize;
    let mut deepest = 0;
    for byte in written.bytes() {
        match byte {
            b'(' => open += 1,
            b')' => open = open.saturating_sub(1),
            _ => {}
        }
        deepest = deepest.max(open);
    }
    deepest
}
