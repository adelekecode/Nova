//! The list of names agrees with the code and with the documentation.

use std::collections::BTreeSet;

use nova_promql::{
    Aggregation, Function, KNOWN, Kind, Limits, Operator, PROMETHEUS_VERSION, Problem, parse,
};

const DOCUMENTATION: &str = include_str!("../../../docs/PROMQL.md");

fn names(kind: Kind, supported: bool) -> BTreeSet<&'static str> {
    let known = KNOWN
        .iter()
        .filter(|known| known.kind == kind && known.supported == supported);
    known.map(|known| known.name).collect()
}

#[test]
fn every_name_is_there_once() {
    let all: BTreeSet<_> = KNOWN
        .iter()
        .map(|known| (known.kind as u8, known.name))
        .collect();
    assert_eq!(all.len(), KNOWN.len());
    // These are the numbers in Prometheus 3.17.0.
    let count = |kind| names(kind, true).len() + names(kind, false).len();
    assert_eq!(count(Kind::Function), 91);
    assert_eq!(count(Kind::Aggregation), 14);
    assert_eq!(PROMETHEUS_VERSION, "3.17.0");
}

#[test]
fn what_is_marked_as_supported_is_what_the_code_knows() {
    let functions = Function::ALL
        .iter()
        .map(|function| function.name())
        .collect();
    assert_eq!(names(Kind::Function, true), functions);
    let aggregations = Aggregation::ALL
        .iter()
        .map(|aggregation| aggregation.name())
        .collect();
    assert_eq!(names(Kind::Aggregation, true), aggregations);
    let operators = Operator::ALL
        .iter()
        .map(|operator| operator.name())
        .collect();
    assert_eq!(names(Kind::Operator, true), operators);
    assert_eq!(names(Kind::Form, true), BTreeSet::new());
}

/// Every name is tried in a query, so that none is only in the list.
#[test]
fn every_name_is_treated_as_the_list_says() {
    for known in KNOWN {
        let name = known.name;
        let query = match known.kind {
            Kind::Function => match name {
                "time" => format!("{name}()"),
                "quantile_over_time" => format!("{name}(0.5, x[5m])"),
                _ => format!("{name}(x[5m])"),
            },
            Kind::Aggregation => format!("{name}(x)"),
            Kind::Operator => format!("x {name} x"),
            Kind::Modifier => match name {
                "by" | "without" => format!("sum {name} (a) (x)"),
                "on" | "ignoring" => format!("x + {name} (a) x"),
                "bool" => format!("x > {name} x"),
                "group_left" | "group_right" => format!("x + on (a) {name} x"),
                "fill" | "fill_left" | "fill_right" => format!("x + {name} (0) x"),
                _ => format!("x {name} 5"),
            },
            Kind::Form => match name {
                "subqueries" => "x[5m:1m]".to_owned(),
                "calculated durations" => "x[5m+1m]".to_owned(),
                "strings as values" => "'x'".to_owned(),
                _ => format!("x{{a=~`{}`}}", name.strip_prefix("patterns with ").unwrap()),
            },
        };
        match parse(&query, &Limits::default()) {
            Ok(_) => assert!(known.supported, "{query} works"),
            Err(error) => {
                assert_eq!(
                    error.problem,
                    Problem::Unsupported(known),
                    "{query}: {error}"
                );
                assert!(!known.supported, "{query}: {error}");
            }
        }
    }
}

/// Reads the first column of all tables below a heading. A cell can have several names.
fn documented(heading: &str) -> BTreeSet<String> {
    let (_, section) = DOCUMENTATION
        .split_once(&format!("\n## {heading}\n"))
        .unwrap_or_else(|| panic!("docs/PROMQL.md has no section {heading:?}"));
    let section = section.split("\n## ").next().unwrap();
    let mut names = BTreeSet::new();
    for cell in section
        .lines()
        .filter_map(|line| line.strip_prefix("| ")?.split(" | ").next())
    {
        if cell.contains('`') {
            // Every second part is between backticks.
            names.extend(cell.split('`').skip(1).step_by(2).map(str::to_owned));
        } else if !cell.starts_with("---") && cell != "Name" {
            names.insert(cell.to_lowercase());
        }
    }
    names
}

#[test]
fn the_documentation_has_the_same_names() {
    for (heading, supported) in [("What is supported", true), ("What isn't supported", false)] {
        let expected: BTreeSet<_> = KNOWN
            .iter()
            .filter(|known| known.supported == supported)
            .map(|known| match known.kind {
                Kind::Form => known.name.to_lowercase(),
                _ => known.name.to_owned(),
            })
            .collect();
        assert_eq!(documented(heading), expected, "{heading}");
    }
    let version = format!("Prometheus {PROMETHEUS_VERSION}");
    assert!(DOCUMENTATION.contains(&version));
}
