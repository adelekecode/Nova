//! What this server can do, as `HELLO` shows it.

use nova_protocol::Feature;

/// Returns what this build can do. A witness has no data, so it only knows replication.
pub fn features(is_witness: bool) -> Vec<Feature> {
    let can = |feature: &Feature| match feature {
        Feature::Replication => true,
        Feature::Http => !is_witness && cfg!(feature = "http"),
        _ => !is_witness,
    };
    Feature::ALL.into_iter().filter(can).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::redis::{Request, parse_request};

    /// The feature that a request belongs to, or `None` if every server has it.
    ///
    /// Every request is named here and in the two functions that this calls, so that nobody can add a command without
    /// deciding this.
    fn feature_of(request: &Request) -> Option<Feature> {
        match request {
            Request::Info | Request::Login(_) | Request::Connection(_) | Request::Hello => None,
            Request::Replicate(..) | Request::Vote(..) | Request::Replica(_) => {
                Some(Feature::Replication)
            }
            Request::Nova(command) => command.feature(),
            Request::TimeSeries(command) => Some(command.feature()),
        }
    }

    /// What follows here is what a client can rely on without asking, and what each name stands for.
    #[test]
    fn every_command_belongs_to_a_feature_or_to_all_servers() {
        let basic = [
            "PING",
            "WRITE cpu 1 1",
            "RANGE cpu 0 9",
            "INFO",
            "AUTH secret",
            "HELLO",
        ];
        let others = [
            ("AUDIT", Feature::Audit),
            ("AUDIT 5", Feature::Audit),
            ("BACKUP STATUS", Feature::Backup),
            ("BACKUP START", Feature::Backup),
            ("BATCH cpu 1 1", Feature::Batch),
            ("DELETE cpu ALL", Feature::Delete),
            ("TS.CREATE cpu", Feature::Describe),
            ("TS.ADD cpu 1 1 LABELS room hall", Feature::Describe),
            ("LIST METRICS", Feature::Lists),
            ("TOP METRICS", Feature::Lists),
            ("MEMORY", Feature::Lists),
            ("QUERY cpu 0 9", Feature::Query),
            ("EXPLAIN QUERY cpu 0 9", Feature::Query),
            ("EXPLAIN DELETE cpu ALL", Feature::Previews),
            ("EXPLAIN RETENTION SET cpu 1d", Feature::Previews),
            ("EXPLAIN RETENTION REMOVE cpu", Feature::Previews),
            ("EXPLAIN MERGE", Feature::Previews),
            ("REPLICA", Feature::Replication),
            ("RETENTION", Feature::Retention),
            ("RETENTION SET cpu 1d", Feature::Retention),
            ("ROLLUP", Feature::Rollups),
            ("TS.INFO cpu", Feature::Rules),
            (
                "TS.CREATERULE cpu cpu_min AGGREGATION min 60000",
                Feature::Rules,
            ),
            ("TS.DELETERULE cpu cpu_min", Feature::Rules),
            ("TS.ADD cpu 1 1", Feature::TimeSeries),
            ("TS.MADD cpu 1 1", Feature::TimeSeries),
            ("TS.GET cpu", Feature::TimeSeries),
            ("TS.RANGE cpu - +", Feature::TimeSeries),
            ("TS.MGET FILTER room=hall", Feature::TimeSeries),
            ("TS.MRANGE - + FILTER room=hall", Feature::TimeSeries),
        ];
        let find = |line: &str| {
            let words: Vec<_> = line.split(' ').map(str::as_bytes).collect();
            feature_of(&parse_request(&words).unwrap())
        };
        for line in basic {
            assert_eq!(find(line), None, "{line}");
        }
        for (line, feature) in others {
            assert_eq!(find(line), Some(feature), "{line}");
        }
        // A name that no command has must stand for something else. `QUERY` also belongs to servers that find nothing
        // for the name of a rollup.
        let found: BTreeSet<_> = others.into_iter().map(|(_, feature)| feature).collect();
        let without: Vec<_> = Feature::ALL
            .into_iter()
            .filter(|feature| !found.contains(feature))
            .collect();
        assert_eq!(without, [Feature::Http, Feature::RollupNames]);
    }

    #[test]
    fn a_server_only_names_what_it_can_do() {
        let has_http = features(false).contains(&Feature::Http);
        assert_eq!(has_http, cfg!(feature = "http"));
        assert_eq!(
            features(false).len(),
            Feature::ALL.len() - usize::from(!has_http)
        );
        assert_eq!(features(true), [Feature::Replication]);
    }
}
