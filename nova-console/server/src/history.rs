//! How long the console remembers what alerts did: 30 days, and of each database only so many bytes.
//!
//! The names of series can be long, and one rule can have a thousand of them. When the history of a database is full,
//! its oldest entries go. Alerts themselves never wait for this, and a full history never keeps one from firing.

use std::{collections::HashMap, sync::LazyLock};

use tokio::sync::Mutex;
use tokio_postgres::types::ToSql;
use tracing::{info, warn};
use uuid::Uuid;

use crate::{App, channels::Change, limits::Plan};

pub const DAYS: i32 = 30;
const FREE: i64 = 16 * 1024 * 1024;
const PRO: i64 = 128 * 1024 * 1024;
/// What an entry needs besides the name of its series, with its places in the indexes.
const ENTRY: i64 = 128;
/// Entries deleted at once.
const PART: i64 = 1000;

/// How large the history of each database is, as far as it is known. Only one at a time is made smaller.
static SIZES: LazyLock<Mutex<HashMap<Uuid, i64>>> = LazyLock::new(Mutex::default);

const fn most(plan: Plan) -> i64 {
    match plan {
        Plan::Free => FREE,
        Plan::Pro => PRO,
    }
}

/// Counts what was just stored, and deletes the oldest entries of this database if it has too many bytes.
pub async fn added(app: &App, database: Uuid, owner: Uuid, changes: &[Change]) {
    let mut sizes = SIZES.lock().await;
    let known = sizes.remove(&database);
    let new = changes.iter().map(|change| bytes(&change.series));
    let known = known.map(|size| size + new.sum::<i64>());
    match keep(app, database, known, most(app.cache.plan(owner))).await {
        Ok(size) => {
            sizes.insert(database, size);
        }
        Err(error) => {
            warn!(%database, error = format!("{error:#}"), "the history of alerts wasn't measured or cut");
        }
    }
}

fn bytes(series: &str) -> i64 {
    i64::try_from(series.len()).unwrap_or(i64::MAX / 2) + ENTRY
}

/// Returns the size that is left. What is known about it can be too much, as rules and old entries are deleted.
async fn keep(app: &App, database: Uuid, known: Option<i64>, most: i64) -> anyhow::Result<i64> {
    if let Some(size) = known
        && size <= most
    {
        return Ok(size);
    }
    let client = app.postgres.get().await?;
    let query = "SELECT coalesce(sum(octet_length(series) + $2::bigint), 0)::bigint
         FROM alert_events JOIN alerts ON alerts.id = alert_id WHERE database_id = $1";
    let size: i64 = client.query_one(query, &[&database, &ENTRY]).await?.get(0);
    if size <= most {
        return Ok(size);
    }
    // A tenth more than needed, so that this doesn't happen again at once.
    let left = most / 10 * 9;
    let query = "SELECT id, at::text FROM (
             SELECT alert_events.id, at, sum(octet_length(series) + $2::bigint)
                 OVER (ORDER BY at DESC, alert_events.id DESC ROWS UNBOUNDED PRECEDING) AS bytes
             FROM alert_events JOIN alerts ON alerts.id = alert_id WHERE database_id = $1
         ) AS sized WHERE bytes > $3::bigint ORDER BY at DESC, id DESC LIMIT 1";
    let row = client.query_one(query, &[&database, &ENTRY, &left]).await?;
    let (last, at): (i64, String) = (row.get(0), row.get(1));
    // Said first, so that the page never calls a history complete that isn't.
    let query = "UPDATE databases SET alert_history_from = $2::text::timestamptz WHERE id = $1";
    client.execute(query, &[&database, &at]).await?;
    let query = "DELETE FROM alert_events WHERE id IN (
             SELECT alert_events.id FROM alert_events JOIN alerts ON alerts.id = alert_id
             WHERE database_id = $1 AND (at, alert_events.id) <= ($2::text::timestamptz, $3) LIMIT $4)";
    let params: [&(dyn ToSql + Sync); 4] = [&database, &at, &last, &PART];
    let mut deleted = 0;
    loop {
        let part = client.execute(query, &params).await?;
        deleted += part;
        if part == 0 {
            break;
        }
    }
    info!(%database, deleted, "the oldest entries of an alert history made room");
    Ok(left)
}

/// Deletes what is too old, of all databases.
pub async fn forget(app: &App) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "DELETE FROM alert_events WHERE at < now() - make_interval(days => $1)";
    client.execute(query, &[&DAYS]).await?;
    // Whoever has the sizes can be waiting for a connection.
    drop(client);
    // They are measured again with the next entry.
    SIZES.lock().await.clear();
    Ok(())
}
