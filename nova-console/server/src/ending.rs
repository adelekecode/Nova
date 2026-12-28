//! What is lost when Pro ends: Free keeps points for a shorter time, so older ones are removed from every database.
//!
//! People end Pro in Bachs' portal, which knows nothing of this. So the console counts these points before.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{Json, extract::State};
use nova_client::{Error, Feature, MetricName, Selector};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout_at;
use uuid::Uuid;

use crate::{
    App, auth::User, error::ApiResult, instances::Instance, limits::Plan, time, together::together,
};

/// How long one database may take to count. What isn't counted by then is left out, and the answer says so.
const TIME: Duration = Duration::from_secs(10);
/// Databases that count at the same time.
const AT_ONCE: usize = 4;

/// The points that a database has now and that would be removed.
#[derive(Debug, Default, PartialEq, Serialize)]
struct Lost {
    series: u64,
    points: u64,
    /// Whether everything was counted. Otherwise there are at least as many.
    is_complete: bool,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Outcome {
    Counted(Lost),
    /// Only running databases can count.
    Stopped,
    Failed,
}

/// When Pro ends at the earliest, and what every database of this person would lose then.
pub async fn show(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Value>> {
    if app.cache.plan(user.id) == Plan::Free {
        return Ok(Json(json!({ "ending": null })));
    }
    let client = app.postgres.get().await?;
    let databases = client
        .query(
            "SELECT id, name FROM databases WHERE user_id = $1 ORDER BY created_at",
            &[&user.id],
        )
        .await?;
    // Pro lasts as long as any subscription gives it.
    let end: Option<i64> = client
        .query_one(
            "SELECT (extract(epoch FROM max(current_period_end)) * 1000)::bigint FROM billing_subscriptions
             WHERE user_id = $1 AND status IN ('trialing', 'active', 'past_due')",
            &[&user.id],
        )
        .await?
        .get(0);
    drop(client);
    let now = time::now();
    // What was paid for stays until then. A payment that failed can end it at any time.
    let at = end.filter(|end| *end > now);
    let before = at.unwrap_or(now) - Plan::Free.limits().retention_ms;
    let counts = databases.iter().map(|row| {
        let (id, name): (Uuid, String) = (row.get(0), row.get(1));
        let instance = app.instances.get(id);
        async move {
            let outcome = match instance {
                Some(instance) => count(&instance, before).await,
                None => Outcome::Stopped,
            };
            json!({ "id": id, "name": name, "lost": outcome })
        }
    });
    let databases = together(AT_ONCE, counts.collect()).await;
    Ok(Json(json!({
        "ending": { "at": at, "before": before, "databases": databases },
    })))
}

/// Asks a database about each of its metrics, because Nova has no command for all of them together.
async fn count(instance: &Instance, before: i64) -> Outcome {
    if instance.reads.check().is_err() {
        return Outcome::Failed;
    }
    let deadline = (Instant::now() + TIME).into();
    let mut lost = Lost::default();
    let mut is_known = false;
    let counted = timeout_at(deadline, add_up(instance, before, &mut lost, &mut is_known)).await;
    match counted {
        Ok(Ok(is_complete)) => lost.is_complete = is_complete,
        Ok(Err(error)) => {
            tracing::warn!(%error, "the points that a plan's end removes weren't all counted");
        }
        Err(_) => {}
    }
    if is_known {
        Outcome::Counted(lost)
    } else {
        Outcome::Failed
    }
}

/// Adds to `lost` as it goes, so that a part of it is left if there is no time for all. Returns whether nothing was
/// left out, and sets `is_known` once a part of it is known.
async fn add_up(
    instance: &Instance,
    before: i64,
    lost: &mut Lost,
    is_known: &mut bool,
) -> Result<bool, Error> {
    let hello = instance.client.hello().await?;
    if !hello.is_some_and(|hello| hello.has(Feature::Previews)) {
        return Ok(false);
    }
    let mut is_complete = true;
    let mut after = String::new();
    loop {
        let answer = instance.ask(&format!("LIST METRICS{after}")).await?;
        let Ok(list) = nova_protocol::parse_list(&answer) else {
            return Ok(false);
        };
        *is_known |= list.names.is_empty() && !list.has_more;
        for name in &list.names {
            let Ok(metric) = MetricName::new(name.as_str()) else {
                is_complete = false;
                continue;
            };
            let matchers = Vec::new();
            let selector = Selector { metric, matchers };
            // Both ends belong to the range, and a point that is exactly as old as the limit stays.
            let command = format!("EXPLAIN DELETE MATCHING {selector} 0 {}", before - 1);
            match instance.ask(&command).await {
                Ok(answer) => {
                    let [series, points, damaged] =
                        ["series", "points", "blocks_lost"].map(|name| number(&answer, name));
                    lost.series += series.unwrap_or(0);
                    lost.points += points.unwrap_or(0);
                    is_complete &= points.is_some() && damaged == Some(0);
                    *is_known |= points.is_some();
                }
                // Such as one with more points than a query may read. The others can still be counted.
                Err(Error::Refused { .. }) => is_complete = false,
                Err(error) => return Err(error),
            }
        }
        match list.names.last() {
            Some(last) if list.has_more => {
                after = format!(" AFTER {}", nova_protocol::write_name(last));
            }
            _ => return Ok(is_complete),
        }
    }
}

/// Reads a number from `EXPLAIN name=1 other=2`.
fn number(answer: &str, wanted: &str) -> Option<u64> {
    let facts = answer.strip_prefix("EXPLAIN ")?;
    let mut facts = facts.split(' ').filter_map(|fact| fact.split_once('='));
    facts.find_map(|(name, value)| (name == wanted).then(|| value.parse().ok())?)
}

#[cfg(test)]
mod tests {
    use super::number;

    #[test]
    fn numbers_are_found_by_their_name() {
        let answer = "EXPLAIN series=2 points=30 segments=1 returning_points=4 blocks_lost=0";
        assert_eq!(number(answer, "points"), Some(30));
        assert_eq!(number(answer, "blocks_lost"), Some(0));
        assert_eq!(number(answer, "rollups"), None);
        assert_eq!(number("LIST points=1", "points"), None);
        assert_eq!(number("EXPLAIN points=x", "points"), None);
    }
}
