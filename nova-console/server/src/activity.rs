//! What people do with their databases in the console, for the page Activity.
//!
//! An entry is written after the fact and by a task of its own. So nobody waits for it, and nothing that somebody does
//! can fail because of it: if Postgres refuses an entry, the log says so, and the entry is missing.
//!
//! Points that programs write with a key aren't here. Neither are addresses, because nobody has agreed to that.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::{MissedTickBehavior, interval, timeout},
};
use tracing::warn;
use uuid::Uuid;

use crate::{App, auth::User, databases::check_owner, error::ApiResult, time};

const KEPT_DAYS: i32 = 90;
/// The newest entries that a database keeps, so that a program that makes and deletes keys all day can't fill the
/// disk of Postgres.
const KEPT_ENTRIES: i64 = 5000;
/// Entries that wait for Postgres. Each has a name of at most 60 letters, so they never need much memory.
const WAITING: usize = 1000;
/// A file is imported in many requests. Those that follow each other within this time are one entry.
const SAME_IMPORT: Duration = Duration::from_secs(2 * 60);
const PAGE: usize = 50;

#[derive(Debug, PartialEq)]
pub enum Event {
    Created,
    /// With the new name.
    Renamed(String),
    Started,
    Stopped,
    /// Its files were missing, and a backup came in their place.
    Restored,
    /// Its files were missing, and it started without them.
    StartedEmpty,
    SampleAdded,
    KeyCreated(String),
    KeyDeleted(String),
    AlertCreated(String),
    AlertChanged(String),
    AlertDeleted(String),
    /// With the number of points.
    Imported(usize),
}

impl Event {
    /// The kind that is stored, which the website knows.
    fn parts(self) -> (&'static str, Option<String>, Option<i64>) {
        let named = |kind, name| (kind, Some(name), None);
        match self {
            Self::Created => ("created", None, None),
            Self::Renamed(name) => named("renamed", name),
            Self::Started => ("started", None, None),
            Self::Stopped => ("stopped", None, None),
            Self::Restored => ("restored", None, None),
            Self::StartedEmpty => ("started_empty", None, None),
            Self::SampleAdded => ("sample_added", None, None),
            Self::KeyCreated(name) => named("key_created", name),
            Self::KeyDeleted(name) => named("key_deleted", name),
            Self::AlertCreated(name) => named("alert_created", name),
            Self::AlertChanged(name) => named("alert_changed", name),
            Self::AlertDeleted(name) => named("alert_deleted", name),
            Self::Imported(points) => ("imported", None, i64::try_from(points).ok()),
        }
    }
}

pub struct Entry {
    database: Uuid,
    user: Option<Uuid>,
    event: Event,
    at: i64,
}

pub enum Message {
    Entry(Entry),
    /// Answered once everything before it is written.
    Finish(oneshot::Sender<()>),
}

pub struct Activity(mpsc::Sender<Message>);

impl Activity {
    pub fn new() -> (Self, mpsc::Receiver<Message>) {
        let (sender, receiver) = mpsc::channel(WAITING);
        (Self(sender), receiver)
    }

    /// Remembers what happened to a database. Without a user, the console did it.
    pub fn tell(&self, database: Uuid, user: Option<&User>, event: Event) {
        let entry = Entry {
            database,
            user: user.map(|user| user.id),
            event,
            at: time::now(),
        };
        if self.0.try_send(Message::Entry(entry)).is_err() {
            warn!(%database, "an entry of the activity is missing, as too many wait for Postgres");
        }
    }

    /// Waits a moment for what isn't written yet, before the console ends.
    pub async fn finish(&self) {
        let (sender, written) = oneshot::channel();
        let all = async {
            if self.0.send(Message::Finish(sender)).await.is_ok() {
                let _ = written.await;
            }
        };
        let _ = timeout(Duration::from_secs(3), all).await;
    }
}

/// Writes what it is told, in the same order, and removes what is too old.
pub async fn keep(app: Arc<App>, mut messages: mpsc::Receiver<Message>) {
    let mut hours = interval(Duration::from_secs(60 * 60));
    hours.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut imports = HashMap::new();
    loop {
        tokio::select! {
            message = messages.recv() => match message {
                Some(Message::Entry(entry)) => {
                    let database = entry.database;
                    if let Err(error) = write(&app, entry, &mut imports).await {
                        warn!(%database, %error, "an entry of the activity can't be written");
                    }
                }
                Some(Message::Finish(written)) => {
                    let _ = written.send(());
                }
                None => return,
            },
            _ = hours.tick() => {
                imports.retain(|_, (_, last): &mut (i64, Instant)| last.elapsed() < SAME_IMPORT);
                if let Err(error) = remove_old(&app).await {
                    warn!(%error, "old entries of the activity can't be removed");
                }
            }
        }
    }
}

/// `imports` has the entry of the latest import into each database, and when it last grew.
async fn write(
    app: &App,
    entry: Entry,
    imports: &mut HashMap<Uuid, (i64, Instant)>,
) -> anyhow::Result<()> {
    let Entry {
        database,
        user,
        event,
        at,
    } = entry;
    let (kind, name, points) = event.parts();
    let client = app.postgres.get().await?;
    if let Some(points) = points
        && let Some((import, last)) = imports.get_mut(&database)
        && last.elapsed() < SAME_IMPORT
    {
        *last = Instant::now();
        let query = "UPDATE activity SET points = points + $2 WHERE id = $1";
        if client.execute(query, &[&*import, &points]).await? > 0 {
            return Ok(());
        }
    }
    // Nothing is written for a database that was deleted in the meantime.
    let written = client
        .query_opt(
            "INSERT INTO activity (database_id, user_id, kind, name, points, at)
             SELECT $1::uuid, $2::uuid, $3::text, $4::text, $5::bigint, to_timestamp($6::bigint / 1000.0)
             WHERE EXISTS (SELECT 1 FROM databases WHERE id = $1::uuid) RETURNING id",
            &[&database, &user, &kind, &name, &points, &at],
        )
        .await?;
    if let Some(row) = written
        && points.is_some()
    {
        imports.insert(database, (row.get(0), Instant::now()));
    }
    Ok(())
}

async fn remove_old(app: &App) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "DELETE FROM activity WHERE at < now() - make_interval(days => $1)";
    client.execute(query, &[&KEPT_DAYS]).await?;
    client
        .execute(
            "DELETE FROM activity WHERE id IN (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (PARTITION BY database_id ORDER BY id DESC) AS place FROM activity
                 ) AS places WHERE place > $1
             )",
            &[&KEPT_ENTRIES],
        )
        .await?;
    Ok(())
}

#[derive(Deserialize)]
pub struct Part {
    /// The last entry that is known already. The answer goes on with older ones.
    before: Option<i64>,
}

/// The newest entries of a database, or those before one.
pub async fn show(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Query(part): Query<Part>,
) -> ApiResult<Json<Value>> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let limit = i64::try_from(PAGE + 1).expect("a page is small");
    let mut rows = client
        .query(
            "SELECT activity.id, kind, activity.name, points, (extract(epoch FROM at) * 1000)::bigint, login
             FROM activity LEFT JOIN users ON users.id = activity.user_id
             WHERE database_id = $1 AND activity.id < $2 ORDER BY activity.id DESC LIMIT $3",
            &[&id, &part.before.unwrap_or(i64::MAX), &limit],
        )
        .await?;
    let has_more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let entries = rows.iter().map(|row| {
        json!({
            "id": row.get::<_, i64>(0),
            "kind": row.get::<_, String>(1),
            "name": row.get::<_, Option<String>>(2),
            "points": row.get::<_, Option<i64>>(3),
            "at": row.get::<_, i64>(4),
            "by": row.get::<_, Option<String>>(5),
        })
    });
    Ok(Json(json!({
        "entries": entries.collect::<Vec<_>>(),
        "has_more": has_more,
        "kept_days": KEPT_DAYS,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever uses the console must never wait for its record.
    #[tokio::test]
    async fn telling_never_waits_and_never_fails() {
        let (activity, mut messages) = Activity::new();
        for _ in 0..WAITING + 10 {
            activity.tell(Uuid::nil(), None, Event::Started);
        }
        let mut told = 0;
        while messages.try_recv().is_ok() {
            told += 1;
        }
        assert_eq!(told, WAITING);
        // Also when nobody listens any more.
        drop(messages);
        activity.tell(Uuid::nil(), None, Event::Stopped);
        activity.finish().await;
    }
}
