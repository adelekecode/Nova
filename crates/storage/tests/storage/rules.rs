//! Random retention rules: what was stored is read again, and damage is never accepted.

use std::fs;

use nova_storage::{StoredRule, StoredRules, load_rules, store_rules};
use proptest::{collection::vec, prelude::*, sample::Index};
use tempfile::tempdir;

fn rules() -> impl Strategy<Value = StoredRules> {
    let selector = vec(any::<char>(), 0..40).prop_map(String::from_iter);
    let rule = (selector, any::<u64>()).prop_map(|(selector, retention_ms)| StoredRule {
        selector,
        retention_ms,
    });
    let default = proptest::option::of(any::<u64>());
    (vec(rule, 0..8), default).prop_map(|(limits, default_ms)| StoredRules { limits, default_ms })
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
