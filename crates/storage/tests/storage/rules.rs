//! Random retention rules: what was stored is read again, and damage is never accepted.

use std::fs;

use nova_storage::{
    RollupFunctions, RollupOutput, StoredRollup, StoredRule, StoredRules, load_rules, store_rules,
};
use proptest::{collection::vec, prelude::*, sample::Index};
use tempfile::tempdir;

fn text() -> impl Strategy<Value = String> {
    vec(any::<char>(), 0..40).prop_map(String::from_iter)
}

fn rollup() -> impl Strategy<Value = StoredRollup> {
    let functions = [
        RollupFunctions::MIN,
        RollupFunctions::MAX,
        RollupFunctions::SUM,
        RollupFunctions::COUNT,
    ];
    let named = prop::sample::subsequence(functions.to_vec(), 1..=4).prop_map(|functions| {
        let none = RollupFunctions::default();
        let functions = functions.into_iter().fold(none, RollupFunctions::with);
        (functions, RollupOutput::Named)
    });
    // A rollup into one series has exactly one function, which can be the average.
    let mut one = functions.to_vec();
    one.push(RollupFunctions::AVG);
    let series = prop::sample::select(one).prop_map(|function| (function, RollupOutput::Series));
    let functions = prop_oneof![named, series];
    (
        text(),
        text(),
        functions,
        1..=u64::MAX,
        any::<(u64, i64, u64, bool)>(),
    )
        .prop_map(
            |(
                selector,
                name,
                (functions, output),
                width_ms,
                (retention_ms, created, set_at, is_removed),
            )| {
                StoredRollup {
                    number: 0,
                    is_removed,
                    width_ms,
                    retention_ms,
                    created,
                    set_at,
                    functions,
                    output,
                    selector,
                    name,
                }
            },
        )
}

/// Rollups with numbers in order, and the next number.
fn rollups() -> impl Strategy<Value = (Vec<StoredRollup>, u64)> {
    vec((1_u64..1 << 60, rollup()), 0..4).prop_map(|rollups| {
        let mut next = 0;
        let rollups = rollups.into_iter().map(|(distance, rollup)| {
            let number = next + distance - 1;
            next += distance;
            StoredRollup { number, ..rollup }
        });
        (rollups.collect(), next)
    })
}

fn rules() -> impl Strategy<Value = StoredRules> {
    let rule = (text(), any::<u64>()).prop_map(|(selector, retention_ms)| StoredRule {
        selector,
        retention_ms,
    });
    let default = proptest::option::of(any::<u64>());
    (vec(rule, 0..8), rollups(), default).prop_map(
        |(limits, (rollups, next_rollup), default_ms)| StoredRules {
            limits,
            rollups,
            next_rollup,
            default_ms,
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn rules_round_trip_and_damage_is_found(
        before in rules(),
        rules in rules(),
        position in any::<Index>(),
        // A checksum notices all damage within four consecutive bytes.
        masks in vec(any::<u8>(), 1..=4),
        cut in any::<Index>(),
    ) {
        let directory = tempdir().unwrap();
        store_rules(directory.path(), &before).unwrap();
        store_rules(directory.path(), &rules).unwrap();
        prop_assert_eq!(load_rules(directory.path()).unwrap(), rules);

        let path = directory.path().join("RULES");
        let intact = fs::read(&path).unwrap();
        let mut damaged = intact.clone();
        for (byte, mask) in damaged[position.index(intact.len())..].iter_mut().zip(masks) {
            *byte ^= mask;
        }
        prop_assume!(damaged != intact);
        // The same damage in both copies.
        for contents in [damaged, intact[..cut.index(intact.len())].to_vec()] {
            fs::write(&path, &contents).unwrap();
            fs::write(directory.path().join("RULES.2"), &contents).unwrap();
            prop_assert!(load_rules(directory.path()).is_err());
            prop_assert_eq!(fs::read(&path).unwrap(), contents);
        }
    }
}
