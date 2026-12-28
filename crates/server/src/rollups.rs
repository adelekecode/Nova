//! The command `ROLLUP`, which shows, adds, and removes rollups.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nova_engine::{Engine, EngineError, Rollup, RollupFunctions, RollupOutput, RollupStatus};
use nova_metrics::{Exposition, Labels};
use nova_protocol::timeseries::Rule;
use nova_protocol::{
    ListedRollup, RollupCommand, RollupDefinition, resp::Reply, write_rollup_list,
};
use nova_query::Function;
use nova_types::{Retention, SeriesKey};

use crate::{Services, commands::Refusal, users::View};

/// Each function that a rollup can keep, with what stands for it in the engine.
const FUNCTIONS: [(Function, RollupFunctions); 4] = [
    (Function::Min, RollupFunctions::MIN),
    (Function::Max, RollupFunctions::MAX),
    (Function::Sum, RollupFunctions::SUM),
    (Function::Count, RollupFunctions::COUNT),
];

/// Returns whether a user with a view sees a rollup: one from a metric that it may use, into one that it may use.
fn is_seen(rollup: &Rollup, view: &View) -> bool {
    let into = match rollup.output {
        RollupOutput::Named => Some(rollup.name.clone()),
        // The name is the key of a series, whose labels are no metric.
        RollupOutput::Series => rollup
            .name
            .parse::<SeriesKey>()
            .ok()
            .map(|key| key.metric.to_string()),
    };
    into.is_some_and(|into| view.allows(&into)) && view.allows(rollup.selector.metric.as_str())
}

/// Carries out a `ROLLUP` command.
pub async fn execute(
    command: RollupCommand,
    services: &Services,
    view: Option<&View>,
) -> Result<Reply, Refusal> {
    if command == RollupCommand::List {
        let rollups = services.engine.rollups().into_iter();
        // A user that may only use some metrics sees the rollups of those, whose names it may use too.
        let rollups =
            rollups.filter(|status| view.is_none_or(|view| is_seen(&status.rollup, view)));
        let listed = rollups.map(listed).map(|mut listed| {
            // The files have the points of all series.
            if view.is_some() {
                listed.waiting_segments = None;
            }
            listed
        });
        let listed: Vec<_> = listed.collect();
        return Ok(Reply::Bulk(write_rollup_list(&listed)));
    }
    let change = match command {
        RollupCommand::List => return Ok(Reply::ok()),
        RollupCommand::Set { definition, name } => Ok(rollup(definition, name)?),
        RollupCommand::Remove { name } => Err(name),
    };
    // Rules are stored before they apply, which blocks on the disk.
    let work = |engine: &Engine, change: Result<Rollup, String>| match change {
        Ok(rollup) => engine.set_rollup(rollup),
        Err(name) => engine.remove_rollup(&name),
    };
    let database = (&services.engine, &*services.monitor);
    let changed = services.changes.change_rule(change, database, work);
    changed.await?.map_err(Refusal::for_admin)?;
    Ok(Reply::ok())
}

/// Carries out `TS.CREATERULE` and `TS.DELETERULE`, and answers as Redis does.
pub async fn execute_rule(command: RuleCommand, services: &Services) -> Result<Reply, Refusal> {
    // Rules are stored before they apply, which blocks on the disk.
    let work = |engine: &Engine, command| match command {
        RuleCommand::Create(rule) => {
            let function = match rule.function {
                Function::Avg => RollupFunctions::AVG,
                Function::Min => RollupFunctions::MIN,
                Function::Max => RollupFunctions::MAX,
                Function::Sum => RollupFunctions::SUM,
                Function::Count | Function::Rate => RollupFunctions::COUNT,
            };
            engine.create_rule(&rule.source, &rule.destination, function, rule.width_ms)
        }
        RuleCommand::Delete {
            source,
            destination,
        } => engine.delete_rule(&source, &destination),
    };
    let database = (&services.engine, &*services.monitor);
    let result = services.changes.change_rule(command, database, work);
    match result.await? {
        Ok(()) => Ok(Reply::ok()),
        Err(EngineError::InvalidRollup(reason)) => {
            Err(Refusal::new("ERR", format!("TSDB: {reason}")))
        }
        Err(EngineError::UnknownRollup(_)) => {
            Err(Refusal::new("ERR", "TSDB: compaction rule does not exist"))
        }
        Err(error) => Err(Refusal::for_admin(error)),
    }
}

/// A command about a rule from one series into another.
pub enum RuleCommand {
    Create(Rule),
    Delete {
        source: SeriesKey,
        destination: SeriesKey,
    },
}

/// Writes the metrics of rollups.
pub fn write_metrics(engine: &Engine, text: &mut Exposition) {
    let metrics = engine.metrics();
    text.counter(
        "nova_rollup_points",
        "Values of rollups that were stored, also if they were the same as before.",
        metrics.rollup_points.get(),
    );
    text.counter(
        "nova_rollup_late_points",
        "Points that arrived after something of their period was deleted, so that no rollup has them.",
        metrics.rollup_late_points.get(),
    );
    text.counter(
        "nova_rollup_skipped_periods",
        "Periods that a rollup left as they were, because a block of their points is damaged.",
        metrics.rollup_skipped_periods.get(),
    );
    let now = unix_millis();
    let lags: Vec<_> = engine
        .rollups()
        .into_iter()
        .filter_map(|status| {
            let lag = now.saturating_sub(status.complete?).max(0);
            Some((
                status.rollup.name,
                Duration::from_millis(lag.unsigned_abs()),
            ))
        })
        .collect();
    let labels: Vec<_> = lags
        .iter()
        .map(|(name, _)| [("rollup", name.as_str())])
        .collect();
    text.gauges(
        "nova_rollup_lag_seconds",
        "Age of the time before which every point is in the rollup.",
        labels
            .iter()
            .zip(&lags)
            .map(|(labels, (_, lag))| (labels as Labels, lag.as_secs_f64())),
    );
}

/// Describes each rollup for `/status`, and how far it is.
pub fn describe(engine: &Engine) -> Vec<String> {
    let time = |time: Option<i64>| time.map_or_else(|| "-".to_owned(), |time| time.to_string());
    let rollups = engine.rollups().into_iter();
    rollups
        .map(|status| {
            format!(
                "{} complete={} frozen={} waiting_segments={}",
                status.rollup.name,
                time(status.complete),
                time(status.frozen),
                status.waiting_segments
            )
        })
        .collect()
}

fn unix_millis() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// Returns what the engine keeps for a definition, with the usual name if there is none.
fn rollup(definition: RollupDefinition, name: Option<String>) -> Result<Rollup, Refusal> {
    let RollupDefinition {
        selector,
        width,
        functions,
        limit,
    } = definition;
    let width_ms = width
        .millis()
        .and_then(|width| i64::try_from(width.get()).ok());
    let width_ms = width_ms.ok_or_else(|| {
        Refusal::new("INVALID_ROLLUP", "invalid rollup: the periods are too long")
    })?;
    let functions = FUNCTIONS
        .iter()
        .filter(|(function, _)| functions.contains(function))
        .fold(RollupFunctions::default(), |all, (_, one)| all.with(*one));
    let name = name.unwrap_or_else(|| Rollup::default_name(&selector.metric, width_ms));
    Ok(Rollup {
        name,
        selector,
        width_ms,
        functions,
        retention: limit,
        output: RollupOutput::Named,
    })
}

/// Returns what clients see of a rollup.
fn listed(status: RollupStatus) -> ListedRollup {
    let RollupStatus {
        rollup,
        complete,
        frozen,
        waiting_segments,
    } = status;
    let average = (Function::Avg, RollupFunctions::AVG);
    let functions = FUNCTIONS.iter().chain([&average]);
    let functions = functions.filter(|(_, one)| rollup.functions.contains(*one));
    ListedRollup {
        name: rollup.name,
        definition: RollupDefinition {
            selector: rollup.selector,
            width: Retention::from_millis(rollup.width_ms.unsigned_abs()),
            functions: functions.map(|(function, _)| *function).collect(),
            limit: rollup.retention,
        },
        complete,
        frozen,
        waiting_segments: Some(waiting_segments as u64),
    }
}

#[cfg(test)]
mod tests {
    use nova_engine::{Rollup, RollupFunctions, RollupStatus};
    use nova_protocol::{RollupDefinition, parse_rollup_list, write_rollup_list};
    use nova_query::Function;
    use nova_types::Retention;

    use super::{is_seen, listed, rollup};
    use crate::users::View;

    /// A rule from one series into another is seen by its metrics, never by the labels of the series that it makes.
    #[test]
    fn a_rule_into_a_series_is_seen_by_its_metrics() {
        let rule = |source: &str, destination: &str| {
            Rollup::into_series(
                &source.parse().unwrap(),
                &destination.parse().unwrap(),
                RollupFunctions::SUM,
                1_000,
                Retention::from_millis(0),
            )
        };
        let view = View::of(&["*cpu*"]);
        assert!(!is_seen(
            &rule("cpu_total", "mem_total{host=\"cpu-1\"}"),
            &view
        ));
        assert!(is_seen(&rule("cpu_total", "cpu_sum{host=\"a\"}"), &view));
        assert!(!is_seen(
            &rule("mem_total{host=\"cpu-1\"}", "cpu_sum"),
            &view
        ));
    }

    #[test]
    fn a_definition_without_a_name_gets_the_usual_one() {
        let definition = RollupDefinition {
            selector: "cpu{host=\"a\"}".parse().unwrap(),
            width: Retention::from_millis(300_000),
            functions: vec![Function::Min, Function::Count],
            limit: Retention::from_millis(86_400_000),
        };
        let made = rollup(definition.clone(), None).unwrap();
        assert_eq!(
            made.name,
            Rollup::default_name(&made.selector.metric, 300_000)
        );
        assert_eq!(made.width_ms, 300_000);
        assert_eq!(
            made.functions,
            RollupFunctions::MIN.with(RollupFunctions::COUNT)
        );
        let named = rollup(definition, Some("cpu_short".to_owned())).unwrap();
        assert_eq!(named.name, "cpu_short");
    }

    #[test]
    fn a_listed_rollup_has_the_definition_that_made_it() {
        let definition = RollupDefinition {
            selector: "cpu".parse().unwrap(),
            width: Retention::from_millis(60_000),
            functions: vec![Function::Max, Function::Sum],
            limit: Retention::FOREVER,
        };
        let status = RollupStatus {
            rollup: rollup(definition.clone(), None).unwrap(),
            complete: Some(5),
            frozen: None,
            waiting_segments: 2,
        };
        let shown = listed(status);
        assert_eq!(shown.definition, definition);
        let text = write_rollup_list(std::slice::from_ref(&shown));
        assert_eq!(parse_rollup_list(&text), Ok(vec![shown]));
    }
}
