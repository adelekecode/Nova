//! What signed-in people can do with their databases.

use std::{ops::RangeInclusive, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::Response,
};
use nova_client::{Aggregation, Function, Operation};
use nova_protocol::NameList;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::{
    App,
    activity::Event,
    answers::Page,
    auth::User,
    cache,
    command::{self, Access, Question},
    damage,
    error::{ApiError, ApiResult, Body},
    instances::{Instance, QUERIES_AT_ONCE, State as Running},
    restore, secret, time,
    together::together,
};

const DID_NOT_START: &str =
    "The database didn't start. Nothing of it was deleted, and the server keeps trying by itself.";

#[derive(Serialize)]
pub struct Database {
    id: Uuid,
    name: String,
    created_at: i64,
    /// `running`, `starting`, `stopped`, `failed`, or `restoring`.
    state: &'static str,
    problem: Option<String>,
    /// The time of the first failure, for one that `failed`.
    failed_since: Option<i64>,
    loss: Option<Loss>,
    /// For one that runs, although points can be missing.
    damage: Option<Damage>,
    /// The time of a backup from before it failed or was damaged, which is kept until it is whole again.
    kept_backup: Option<i64>,
    has_sample: bool,
    stats: Option<Stats>,
}

/// What happened to the data of a database that came back without it.
#[derive(Serialize)]
struct Loss {
    at: i64,
    /// The time of the backup that is in its place. `None` if it started empty.
    restored_from: Option<i64>,
    /// The time of a newer backup, if that one couldn't be read.
    newer_backup: Option<i64>,
}

#[derive(Serialize)]
struct Damage {
    /// When the console noticed it. It can have happened earlier.
    since: i64,
}

#[derive(Serialize)]
struct Stats {
    points: u64,
    series: u64,
    metrics: u64,
    memory_bytes: u64,
    disk_bytes: u64,
}

const COLUMNS: &str =
    "id, name, (extract(epoch FROM created_at) * 1000)::bigint AS created_at, is_running,
     (extract(epoch FROM lost_at) * 1000)::bigint AS lost_at,
     (extract(epoch FROM restored_from) * 1000)::bigint AS restored_from, is_loss_seen,
     (extract(epoch FROM CASE WHEN newer_backup_at > restored_from THEN newer_backup_at END) * 1000)::bigint AS newer_backup_at,
     (extract(epoch FROM damaged_since) * 1000)::bigint AS damaged_since,
     (extract(epoch FROM good_backup_at) * 1000)::bigint AS good_backup_at,
     kept_problem IS NULL AS is_kept";

async fn describe(app: &App, row: &Row) -> Database {
    let id: Uuid = row.get("id");
    let state = app.instances.state(id);
    let failed_since = match state {
        Running::Failed { since, .. } => Some(since),
        _ => None,
    };
    let (state, problem) = match state {
        Running::Running => ("running", None),
        Running::Starting => ("starting", None),
        Running::Failed { why, .. } => ("failed", Some(why.for_people().to_owned())),
        Running::Restoring(problem) => ("restoring", problem),
        Running::Stopped if row.get("is_running") => ("starting", None),
        Running::Stopped => ("stopped", None),
    };
    let instance = app.instances.get(id);
    let status = match &instance {
        Some(instance) => instance.client.info().await.ok(),
        None => None,
    };
    let stats = match (&instance, &status) {
        (Some(instance), Some(status)) => Some(stats(instance, status).await),
        _ => None,
    };
    // What it says itself is newer than what was noted.
    let damage = if status.is_some_and(|status| damage::is_in(&status) == Some(true)) {
        let noted = row.get::<_, Option<i64>>("damaged_since");
        if noted.is_none()
            && let Err(error) = damage::note(app, &[id], &[]).await
        {
            // It is noted again soon. Until then, it seems to have been noticed only now.
            tracing::warn!(database = %id, error = format!("{error:#}"), "it wasn't noted since when a database is damaged");
        }
        Some(Damage {
            since: noted.unwrap_or_else(time::now),
        })
    } else {
        None
    };
    let wrong_since = damage.as_ref().map(|damage| damage.since).or(failed_since);
    // Nobody is told that it is kept while that isn't sure.
    let kept_backup = damage::kept_backup(row.get("good_backup_at"), wrong_since)
        .filter(|_| app.config.backups.is_some() && row.get("is_kept"));
    Database {
        id,
        name: row.get("name"),
        created_at: row.get("created_at"),
        state,
        problem,
        failed_since,
        loss: row
            .get::<_, Option<i64>>("lost_at")
            .filter(|_| !row.get::<_, bool>("is_loss_seen"))
            .map(|at| Loss {
                at,
                restored_from: row.get("restored_from"),
                newer_backup: row.get("newer_backup_at"),
            }),
        damage,
        kept_backup,
        has_sample: app.samples.is_running(id),
        stats,
    }
}

async fn stats(instance: &Instance, status: &[(String, String)]) -> Stats {
    let number = |name: &str| {
        let fact = status.iter().find(|(found, _)| found == name);
        fact.and_then(|(_, value)| value.parse().ok()).unwrap_or(0)
    };
    Stats {
        points: number("points"),
        series: number("series"),
        metrics: number("metrics"),
        memory_bytes: number("memory_bytes"),
        disk_bytes: instance.disk_bytes().await,
    }
}

/// Finds a database of this person. Those of others look as if they didn't exist.
pub async fn find(app: &App, user: &User, id: Uuid) -> ApiResult<Row> {
    let client = app.postgres.get().await?;
    let query = format!("SELECT {COLUMNS} FROM databases WHERE id = $1 AND user_id = $2");
    let row = client.query_opt(&query, &[&id, &user.id]).await?;
    row.ok_or_else(ApiError::not_found)
}

/// The same as `find`, from memory, for those that only need to know.
pub async fn check_owner(app: &App, user: &User, id: Uuid) -> ApiResult<()> {
    match app.cache.owns(&app.postgres, user.id, id).await? {
        true => Ok(()),
        false => Err(ApiError::not_found()),
    }
}

pub async fn find_running(app: &App, user: &User, id: Uuid) -> ApiResult<Arc<Instance>> {
    check_owner(app, user, id).await?;
    app.instances
        .get(id)
        .ok_or_else(|| ApiError::unavailable(app.instances.absence(id)))
}

pub async fn list(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Vec<Database>>> {
    let client = app.postgres.get().await?;
    let query = format!("SELECT {COLUMNS} FROM databases WHERE user_id = $1 ORDER BY created_at");
    let rows = client.query(&query, &[&user.id]).await?;
    drop(client);
    let databases = rows.iter().map(|row| describe(&app, row)).collect();
    Ok(Json(together(8, databases).await))
}

#[derive(Deserialize)]
pub struct NewDatabase {
    name: String,
    #[serde(default)]
    with_sample: bool,
}

pub async fn create(
    State(app): State<Arc<App>>,
    user: User,
    Body(new): Body<NewDatabase>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = check_name(&new.name)?;
    let key = new_key()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    // Counting only works if the same person can't create another one at the same time.
    transaction
        .execute("SELECT 1 FROM users WHERE id = $1 FOR UPDATE", &[&user.id])
        .await?;
    let count: i64 = transaction
        .query_one(
            "SELECT count(*) FROM databases WHERE user_id = $1",
            &[&user.id],
        )
        .await?
        .get(0);
    let most = app.cache.plan(user.id).limits().databases;
    if usize::try_from(count).unwrap_or(usize::MAX) >= most {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "TOO_MANY_DATABASES",
            format!("Your plan has {most} databases. Delete one to make room, or upgrade."),
        ));
    }
    let query =
        format!("INSERT INTO databases (user_id, name) VALUES ($1, $2) RETURNING {COLUMNS}");
    let row = transaction.query_one(&query, &[&user.id, &name]).await?;
    let id: Uuid = row.get("id");
    let key_id: Uuid = transaction
        .query_one(
            "INSERT INTO api_keys (database_id, name, key_hash, hint, can_read, can_write)
             VALUES ($1, 'First key', $2, $3, true, true) RETURNING id",
            &[&id, &secret::hash(&key), &hint(&key)],
        )
        .await?
        .get(0);
    transaction.commit().await?;
    drop(client);
    app.cache.add_database(id, user.id);
    let first = cache::Key {
        id: key_id,
        database: id,
        can_read: true,
        can_write: true,
    };
    app.cache.add_key(secret::hash(&key), first);
    app.activity.tell(id, Some(&user), Event::Created);
    // It exists from here on, and this answer is the only one with its key. If it doesn't start, its state says so, the
    // log says why, and it is tried again.
    let _ = app.instances.start_new(id).await;
    if new.with_sample {
        let instances = Arc::clone(&app.instances);
        app.samples
            .start(id, async move { instances.wait_for(id).await });
    }
    let database = describe(&app, &row).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "database": database, "key": key })),
    ))
}

pub async fn get(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Database>> {
    let row = find(&app, &user, id).await?;
    Ok(Json(describe(&app, &row).await))
}

#[derive(Deserialize)]
pub struct NewName {
    name: String,
}

pub async fn rename(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(new): Body<NewName>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let name = check_name(&new.name)?;
    let client = app.postgres.get().await?;
    let changed = client
        .execute(
            "UPDATE databases SET name = $2 WHERE id = $1 AND name <> $2",
            &[&id, &name],
        )
        .await?;
    if changed > 0 {
        let event = Event::Renamed(name.to_owned());
        app.activity.tell(id, Some(&user), event);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn start(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    set_running(&app, &user, id, true).await?;
    if app.instances.is_lost(id) {
        return Err(ApiError::unavailable(
            "The database is being restored from its backup, and starts by itself afterwards.",
        ));
    }
    let was_running = app.instances.get(id).is_some();
    app.instances
        .start(id)
        .await
        .map_err(|_| ApiError::unavailable(DID_NOT_START))?;
    if !was_running {
        app.activity.tell(id, Some(&user), Event::Started);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Ends the wait for a backup that can't be had at the moment. The backup stays where it is.
pub async fn start_empty(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    if !matches!(app.instances.state(id), Running::Restoring(Some(_))) {
        let message = "The database isn't waiting for a backup that can't be had.";
        return Err(ApiError::new(StatusCode::CONFLICT, "NOT_WAITING", message));
    }
    if restore::settle_empty(&app, id).await? {
        app.activity.tell(id, Some(&user), Event::StartedEmpty);
    }
    set_running(&app, &user, id, true).await?;
    app.instances
        .start(id)
        .await
        .map_err(|_| ApiError::unavailable(DID_NOT_START))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Closes the note about lost data.
pub async fn see_loss(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let query = "UPDATE databases SET is_loss_seen = true WHERE id = $1";
    client.execute(query, &[&id]).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn stop(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    set_running(&app, &user, id, false).await?;
    app.samples.stop(id);
    let was_stopped = app.instances.state(id) == Running::Stopped;
    app.instances.stop(id).await;
    if !was_stopped {
        app.activity.tell(id, Some(&user), Event::Stopped);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn set_running(app: &App, user: &User, id: Uuid, is_running: bool) -> ApiResult<()> {
    check_owner(app, user, id).await?;
    let client = app.postgres.get().await?;
    client
        .execute(
            "UPDATE databases SET is_running = $2 WHERE id = $1",
            &[&id, &is_running],
        )
        .await?;
    Ok(())
}

pub async fn delete(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    // First here, so that its keys stop working before anything else happens.
    client
        .execute("DELETE FROM databases WHERE id = $1", &[&id])
        .await?;
    drop(client);
    app.cache.remove_database(id);
    app.samples.stop(id);
    app.instances.delete(id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn add_sample(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let instance = find_running(&app, &user, id).await?;
    app.samples.start(id, async { instance });
    app.activity.tell(id, Some(&user), Event::SampleAdded);
    Ok(StatusCode::ACCEPTED)
}

/// Every metric with its number of series, and its course during the last hour.
pub async fn metrics(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    const SHOWN: usize = 100;
    /// More would take long, and nobody looks at that many small charts.
    const WITH_COURSE: usize = 12;
    let instance = find_running(&app, &user, id).await?;
    let answer = instance.ask(&format!("TOP METRICS LIMIT {SHOWN}")).await?;
    let mut found = nova_protocol::parse_top_answer(&answer)
        .map_err(|_| anyhow::anyhow!("Nova answered TOP in an unknown form"))?;
    found.sort_unstable();
    let end = time::now();
    let range = end - time::HOUR..=end;
    let courses = found
        .iter()
        .take(WITH_COURSE)
        .map(|(name, _)| course_of(&instance, name, range.clone()));
    let mut courses = together(QUERIES_AT_ONCE, courses.collect())
        .await
        .into_iter();
    let metrics: Vec<_> = found
        .iter()
        .map(|(name, numbers)| {
            json!({ "name": name, "series": numbers.first(), "course": courses.next().flatten() })
        })
        .collect();
    Ok(Json(
        json!({ "metrics": metrics, "has_more": metrics.len() == SHOWN }),
    ))
}

/// The average of all series of a metric for each minute.
async fn course_of(
    instance: &Instance,
    metric: &str,
    range: RangeInclusive<i64>,
) -> Option<Vec<(i64, f64)>> {
    let selector = metric.parse().ok()?;
    let operation = Operation::Aggregate(Aggregation {
        function: Function::Avg,
        bucket_width: Some(time::MINUTE),
        group_by: Some(Vec::new()),
    });
    let results = instance.client.query(&selector, range, operation).await;
    let points = results.ok()?.series.pop()?.points;
    let points = points.iter().map(|point| (point.timestamp, point.value));
    Some(points.collect())
}

#[derive(Serialize)]
pub struct Label {
    pub name: String,
    pub values: Vec<String>,
    pub has_more: bool,
}

/// The labels of a metric with their values, for choosing from.
pub async fn labels(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, metric)): Path<(Uuid, String)>,
) -> ApiResult<Json<Vec<Label>>> {
    let instance = find_running(&app, &user, id).await?;
    let metric = nova_types::MetricName::new(metric).map_err(|_| ApiError::not_found())?;
    Ok(Json(labels_of(&instance, metric.as_str(), 32, 200).await?))
}

/// At most this many labels, and values of each. `metric` has to be a valid name.
pub async fn labels_of(
    instance: &Instance,
    metric: &str,
    most_labels: usize,
    most_values: usize,
) -> ApiResult<Vec<Label>> {
    let command = format!("LIST LABELS {metric} LIMIT {most_labels}");
    let names = list_of(instance, command).await?.names;
    let values = names
        .iter()
        .map(|name| list_of(instance, values_command(name, metric, most_values)));
    let values = together(QUERIES_AT_ONCE, values.collect()).await;
    let labels = names.into_iter().zip(values).map(|(name, found)| {
        let found = found?;
        Ok(Label {
            name,
            values: found.names,
            has_more: found.has_more,
        })
    });
    labels.collect()
}

/// Asks for the values of a label. Whoever can write points chooses its name, so it is in quotes unless it is a plain word,
/// and can't become another part of the command, or a command of its own.
fn values_command(label: &str, metric: &str, most: usize) -> String {
    format!(
        "LIST VALUES {} {metric} LIMIT {most}",
        nova_types::quote(label)
    )
}

async fn list_of(instance: &Instance, command: String) -> ApiResult<NameList> {
    let answer = instance.ask(&command).await?;
    let list = nova_protocol::parse_list(&answer);
    Ok(list.map_err(|_| anyhow::anyhow!("Nova answered LIST in an unknown form"))?)
}

pub async fn query(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(question): Body<Question>,
) -> ApiResult<Response> {
    let instance = find_running(&app, &user, id).await?;
    let answer = command::run(&instance, &question.to_command()?, Access::Read).await?;
    Page::Answer(answer).send().await
}

#[derive(Deserialize)]
pub struct Typed {
    command: String,
}

pub async fn run(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(typed): Body<Typed>,
) -> ApiResult<Response> {
    let instance = find_running(&app, &user, id).await?;
    let answer = command::run(&instance, &typed.command, Access::Full).await?;
    Page::Answer(answer).send().await
}

/// Stores points that somebody imports in the console. Several of these arrive at once.
pub async fn import(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(body): Body<command::Import>,
) -> ApiResult<Json<Value>> {
    let instance = find_running(&app, &user, id).await?;
    instance.writes.check()?;
    let written = command::write(&instance, body.read(instance.limits)?).await?;
    if written > 0 {
        app.activity.tell(id, Some(&user), Event::Imported(written));
    }
    Ok(Json(json!({ "written": written })))
}

pub async fn keys(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let rows = client
        .query(
            "SELECT id, name, hint, can_read, can_write,
                 (extract(epoch FROM created_at) * 1000)::bigint,
                 (extract(epoch FROM last_used_at) * 1000)::bigint
             FROM api_keys WHERE database_id = $1 ORDER BY created_at",
            &[&id],
        )
        .await?;
    let keys = rows.iter().map(|row| {
        json!({
            "id": row.get::<_, Uuid>(0),
            "name": row.get::<_, String>(1),
            "hint": row.get::<_, String>(2),
            "can_read": row.get::<_, bool>(3),
            "can_write": row.get::<_, bool>(4),
            "created_at": row.get::<_, i64>(5),
            "last_used_at": row.get::<_, Option<i64>>(6),
        })
    });
    Ok(Json(keys.collect()))
}

#[derive(Deserialize)]
pub struct NewKey {
    name: String,
    can_read: bool,
    can_write: bool,
}

pub async fn create_key(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
    Body(new): Body<NewKey>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    check_owner(&app, &user, id).await?;
    let name = check_name(&new.name)?;
    if !new.can_read && !new.can_write {
        return Err(ApiError::invalid(
            "A key has to allow reading, writing, or both.",
        ));
    }
    let key = new_key()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    transaction
        .execute("SELECT 1 FROM databases WHERE id = $1 FOR UPDATE", &[&id])
        .await?;
    let count: i64 = transaction
        .query_one(
            "SELECT count(*) FROM api_keys WHERE database_id = $1",
            &[&id],
        )
        .await?
        .get(0);
    let most = app.cache.plan(user.id).limits().keys;
    if usize::try_from(count).unwrap_or(usize::MAX) >= most {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "TOO_MANY_KEYS",
            format!(
                "A database on your plan can have {most} keys. Delete one to make room, or upgrade."
            ),
        ));
    }
    let key_id: Uuid = transaction
        .query_one(
            "INSERT INTO api_keys (database_id, name, key_hash, hint, can_read, can_write)
             VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            &[
                &id,
                &name,
                &secret::hash(&key),
                &hint(&key),
                &new.can_read,
                &new.can_write,
            ],
        )
        .await?
        .get(0);
    transaction.commit().await?;
    let added = cache::Key {
        id: key_id,
        database: id,
        can_read: new.can_read,
        can_write: new.can_write,
    };
    app.cache.add_key(secret::hash(&key), added);
    let event = Event::KeyCreated(name.to_owned());
    app.activity.tell(id, Some(&user), event);
    Ok((StatusCode::CREATED, Json(json!({ "key": key }))))
}

pub async fn delete_key(
    State(app): State<Arc<App>>,
    user: User,
    Path((id, key)): Path<(Uuid, Uuid)>,
) -> ApiResult<StatusCode> {
    check_owner(&app, &user, id).await?;
    let client = app.postgres.get().await?;
    let query = "DELETE FROM api_keys WHERE id = $1 AND database_id = $2 RETURNING name";
    match client.query_opt(query, &[&key, &id]).await? {
        None => Err(ApiError::not_found()),
        Some(row) => {
            app.cache.remove_key(key);
            let event = Event::KeyDeleted(row.get(0));
            app.activity.tell(id, Some(&user), event);
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

/// The prefix lets tools that look for leaked secrets recognize a key.
fn new_key() -> ApiResult<String> {
    Ok(format!("nova_{}", secret::random()?))
}

fn hint(key: &str) -> String {
    key.chars().take(11).collect()
}

pub fn check_name(name: &str) -> ApiResult<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
        return Err(ApiError::invalid("A name has 1 to 60 characters."));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use nova_protocol::{Command, parse};
    use nova_types::Listed;

    use super::values_command;

    #[test]
    fn no_name_of_a_label_becomes_another_part_of_the_command() {
        assert_eq!(
            values_command("host", "cpu", 5),
            "LIST VALUES host cpu LIMIT 5"
        );
        for name in [
            "host",
            "http route",
            "x\nDELETE cpu ALL",
            "x\r\nDELETE cpu ALL",
            "x cpu LIMIT 1",
            "\"",
            "\\",
            "cpu{a=\"b\"}",
            "LIMIT",
        ] {
            let command = values_command(name, "cpu", 5);
            assert!(!command.contains(char::is_control), "{command:?}");
            let Ok(Command::List(list)) = parse(&command) else {
                panic!("{command}");
            };
            let Listed::Values { label, selector } = list.listed else {
                panic!("{command}");
            };
            assert_eq!(label, name);
            assert_eq!(selector.unwrap().to_string(), "cpu");
            assert_eq!(list.limit.map(usize::from), Some(5));
        }
    }
}
