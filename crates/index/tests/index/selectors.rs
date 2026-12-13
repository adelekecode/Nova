//! Selector behavior that is worth spelling out, next to the comparison in `model.rs`.

use nova_index::{MAX_PATTERNS, SeriesIndex};
use nova_types::MatchKind;

use crate::{key, selector};

#[test]
fn missing_labels_satisfy_only_negative_matchers() {
    let mut index = SeriesIndex::default();
    let plain = index.get_or_create(&key("cpu", &[])).unwrap();
    let eu = index
        .get_or_create(&key("cpu", &[("region", "eu")]))
        .unwrap();
    index
        .get_or_create(&key("mem", &[("region", "eu")]))
        .unwrap();

    for (kind, value, expected) in [
        (MatchKind::Equal, "eu", vec![eu]),
        (MatchKind::Equal, "", vec![]),
        (MatchKind::NotEqual, "eu", vec![plain]),
        (MatchKind::NotEqual, "", vec![plain, eu]),
        (MatchKind::Regex, ".*", vec![eu]),
        (MatchKind::NotRegex, ".*", vec![plain]),
        (MatchKind::NotRegex, "e", vec![plain, eu]),
        (MatchKind::Exists, "ignored", vec![eu]),
        (MatchKind::Missing, "ignored", vec![plain]),
    ] {
        let found = index.select(&selector("cpu", &[("region", kind, value)]));
        assert_eq!(found.unwrap(), expected, "{kind:?} {value:?}");
    }
    assert_eq!(index.select(&selector("cpu", &[])).unwrap(), [plain, eu]);
    assert!(index.select(&selector("disk", &[])).unwrap().is_empty());
}

#[test]
fn malformed_expressions_are_errors_even_if_nothing_could_match() {
    let index = SeriesIndex::default();
    for kind in [MatchKind::Regex, MatchKind::NotRegex] {
        let error = index
            .select(&selector("cpu", &[("host\n", kind, "web-(")]))
            .unwrap_err();
        assert_eq!(error.code(), "INVALID_REGEX");
        assert_eq!(
            error.to_string(),
            r#"invalid regular expression for label "host\n": unclosed group"#
        );
    }
    // Only regular expressions are compiled.
    let literal = selector("cpu", &[("host", MatchKind::Equal, "web-(")]);
    assert!(index.select(&literal).unwrap().is_empty());
}

#[test]
fn the_number_of_expressions_is_limited() {
    let mut index = SeriesIndex::default();
    let web = index
        .get_or_create(&key("cpu", &[("host", "web")]))
        .unwrap();
    let mut matchers = vec![("host", MatchKind::Regex, "w.*"); MAX_PATTERNS];
    matchers.push(("host", MatchKind::NotEqual, "db"));
    assert_eq!(index.select(&selector("cpu", &matchers)).unwrap(), [web]);

    matchers.push(("rack", MatchKind::NotRegex, "a"));
    let error = index.select(&selector("cpu", &matchers)).unwrap_err();
    assert_eq!(
        error.to_string(),
        r#"invalid regular expression for label "rack": a selector can have at most 16 regular expressions"#
    );
}
