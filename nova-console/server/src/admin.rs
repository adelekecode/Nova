//! The admin site, for the people who run the console. It shows what goes on, and changes nothing.
//!
//! `ADMIN_GITHUB_IDS` names their GitHub accounts, by number, because somebody else can take a name that was given up.
//! They sign in with GitHub like everybody else, but get a session of another kind, with a cookie of its own. So the
//! same person can use the console and the admin site at once, and a session of one is worth nothing at the other.
//!
//! GitHub only sends people back to the website. So signing in goes from the admin site to the website, to GitHub, back
//! to the website, and with a code that works once to the admin site. Only the browser that began can use the code.
//!
//! Nobody sees points or the names of metrics here: those belong to the people whose databases they are in.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{FromRequestParts, Query, State},
    http::{HeaderMap, StatusCode, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use nova_client::Function;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    App,
    assistant::requests_of_all,
    auth::{self, Account, Returned},
    cache::PAYING,
    config::Admins,
    damage,
    error::{ApiError, ApiResult},
    instances::{SYSTEM, State as Running},
    time::{self, DAY, HOUR, MINUTE},
    usage,
};

const SESSION: &str = "nova_admin_session";
const SIGNING_IN: &str = "nova_admin_signing_in";
const SESSION_DAYS: i32 = 7;
/// Between GitHub's answer and the admin site there is only a redirect.
const CODE_LASTS: Duration = Duration::from_secs(60);
/// More rows than this are more than anybody reads. The answer says how many there are.
const ROWS: i64 = 1000;
const PAGE: usize = 50;
/// For how many days the first page tells that a database lost its files. The list of databases goes on telling it.
const LOSS_IS_NEWS: i32 = 7;

#[derive(Serialize)]
pub struct Admin {
    login: String,
    avatar_url: Option<String>,
}

impl FromRequestParts<Arc<App>> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        find(app, &parts.headers).await?.ok_or_else(|| {
            ApiError::new(StatusCode::UNAUTHORIZED, "NOT_SIGNED_IN", "Please sign in.")
        })
    }
}

fn admins(app: &App) -> ApiResult<&Admins> {
    app.config.admins.as_ref().ok_or_else(ApiError::not_found)
}

async fn find(app: &App, headers: &HeaderMap) -> ApiResult<Option<Admin>> {
    let admins = admins(app)?;
    let Some(token) = auth::cookie(headers, SESSION) else {
        return Ok(None);
    };
    let client = app.postgres.get().await?;
    let row = client
        .query_opt(
            "SELECT github_id, login, avatar_url FROM admin_sessions WHERE token_hash = $1 AND expires_at > now()",
            &[&crate::secret::hash(token)],
        )
        .await?;
    // Whoever is taken off the list is out at once, and not only when the session ends.
    Ok(row
        .filter(|row| admins.github_ids.contains(&row.get(0)))
        .map(|row| Admin {
            login: row.get(1),
            avatar_url: row.get(2),
        }))
}

pub async fn session(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let admin = find(&app, &headers).await?;
    // Only for those who are signed in, so that nobody else learns where the console is.
    let website = admin.as_ref().map(|_| app.config.web_origin());
    Ok(Json(json!({
        "admin": admin,
        "can_sign_in": app.config.github.is_some(),
        "website": website,
    })))
}

pub async fn sign_out(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult<Response> {
    app.config
        .check_origin_is(&headers, &admins(&app)?.origin())?;
    if let Some(token) = auth::cookie(&headers, SESSION) {
        let client = app.postgres.get().await?;
        client
            .execute(
                "DELETE FROM admin_sessions WHERE token_hash = $1",
                &[&crate::secret::hash(token)],
            )
            .await?;
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    auth::set_cookie(&mut response, &app.config, SESSION, "", "/", 0);
    Ok(response)
}

/// The first step of signing in, at the admin site.
pub async fn start(State(app): State<Arc<App>>) -> ApiResult<Response> {
    admins(&app)?;
    let secret = crate::secret::random()?;
    let url = format!(
        "{}/auth/github?admin={}",
        app.config.web_origin(),
        crate::secret::challenge(&secret)
    );
    let mut response = Redirect::to(&url).into_response();
    let path = "/auth/admin";
    auth::set_cookie(&mut response, &app.config, SIGNING_IN, &secret, path, 600);
    Ok(response)
}

/// Whether this can be what `start` made of its secret. It becomes a part of a cookie.
pub fn is_challenge(text: &str) -> bool {
    text.len() == 43
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Somebody that GitHub confirmed, on the way from the website to the admin site.
struct Arriving {
    challenge: String,
    account: Account,
    since: Instant,
}

static ARRIVING: LazyLock<Mutex<HashMap<Vec<u8>, Arriving>>> = LazyLock::new(Mutex::default);

fn arriving() -> MutexGuard<'static, HashMap<Vec<u8>, Arriving>> {
    let mut arriving = ARRIVING.lock().unwrap_or_else(PoisonError::into_inner);
    arriving.retain(|_, one| one.since.elapsed() < CODE_LASTS);
    arriving
}

/// The second step, at the website, when GitHub sends somebody back.
pub async fn arrive(
    app: &App,
    headers: &HeaderMap,
    returned: Returned,
    challenge: &str,
) -> Response {
    let Ok(admins) = admins(app) else {
        return ApiError::not_found().into_response();
    };
    let result = async {
        let (account, _) = auth::confirm(app, headers, returned).await?;
        if !admins.github_ids.contains(&account.id) {
            warn!(
                login = account.login,
                github_id = account.id,
                "somebody who isn't an admin tried to sign in to the admin site"
            );
            return Err("not-an-admin");
        }
        let code = crate::secret::random().map_err(|_| "failed")?;
        let one = Arriving {
            challenge: challenge.to_owned(),
            account,
            since: Instant::now(),
        };
        arriving().insert(crate::secret::hash(&code), one);
        Ok(code)
    };
    let url = match result.await {
        Ok(code) => format!("{}/auth/admin/finish?code={code}", admins.origin()),
        Err(reason) => format!("{}/?error={reason}", admins.origin()),
    };
    Redirect::to(&url).into_response()
}

#[derive(Deserialize)]
pub struct Code {
    code: String,
}

/// The last step, at the admin site.
pub async fn finish(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(Code { code }): Query<Code>,
) -> ApiResult<Response> {
    let origin = admins(&app)?.origin();
    let one = arriving().remove(&crate::secret::hash(&code));
    // Otherwise somebody could sign another person in with a link.
    let one = one.filter(|one| {
        auth::cookie(&headers, SIGNING_IN)
            .is_some_and(|secret| crate::secret::challenge(secret) == one.challenge)
    });
    let mut response = match one {
        None => Redirect::to(&format!("{origin}/?error=expired")).into_response(),
        Some(Arriving { account, .. }) => {
            let token = crate::secret::random()?;
            let client = app.postgres.get().await?;
            client
                .execute("DELETE FROM admin_sessions WHERE expires_at < now()", &[])
                .await?;
            client
                .execute(
                    "INSERT INTO admin_sessions (token_hash, github_id, login, avatar_url, expires_at)
                     VALUES ($1, $2, $3, $4, now() + make_interval(days => $5))",
                    &[&crate::secret::hash(&token), &account.id, &account.login, &account.avatar_url, &SESSION_DAYS],
                )
                .await?;
            info!(login = account.login, "signed in to the admin site");
            let mut response = Redirect::to(&format!("{origin}/")).into_response();
            let seconds = i64::from(SESSION_DAYS) * DAY / 1000;
            auth::set_cookie(&mut response, &app.config, SESSION, &token, "/", seconds);
            response
        }
    };
    let path = "/auth/admin";
    auth::set_cookie(&mut response, &app.config, SIGNING_IN, "", path, 0);
    Ok(response)
}

#[derive(Deserialize)]
pub struct Period {
    range: String,
}

/// Everything of the first page.
pub async fn overview(
    State(app): State<Arc<App>>,
    _: Admin,
    Query(period): Query<Period>,
) -> ApiResult<Json<Value>> {
    let (length, width) = match period.range.as_str() {
        "24h" => (DAY, 15 * MINUTE),
        "7d" => (7 * DAY, 2 * HOUR),
        "30d" => (30 * DAY, 12 * HOUR),
        _ => return Err(ApiError::invalid("The range is 24h, 7d, or 30d.")),
    };
    let to = time::now();
    let from = (to - length).div_euclid(width) * width + width;
    let client = app.postgres.get().await?;
    let people = client
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE created_at > to_timestamp($1::bigint / 1000.0)),
                    count(*) FILTER (WHERE signed_in_at > to_timestamp($1::bigint / 1000.0))
             FROM users",
            &[&(to - length)],
        )
        .await?;
    let (total, new, seen): (i64, i64, i64) = (people.get(0), people.get(1), people.get(2));
    let paying = client.query(PAYING, &[]).await?.len();
    let ending: i64 = client
        .query_one(
            "SELECT count(*) FROM main_subscriptions
             WHERE status IN ('trialing', 'active', 'past_due') AND cancel_at_period_end",
            &[],
        )
        .await?
        .get(0);
    let past_due: i64 = client
        .query_one(
            "SELECT count(*) FROM main_subscriptions WHERE status = 'past_due'",
            &[],
        )
        .await?
        .get(0);
    let databases = client.query("SELECT id FROM databases", &[]).await?;
    let mut states: HashMap<&str, usize> = HashMap::new();
    for row in &databases {
        *states.entry(name_of(&app, row.get(0))).or_default() += 1;
    }
    let assistant = client
        .query_one(
            "SELECT coalesce(sum(asked), 0)::bigint, coalesce(sum(requests), 0)::bigint
             FROM assistant_questions WHERE day = current_date",
            &[],
        )
        .await?;
    let (asked, requests): (i64, i64) = (assistant.get(0), assistant.get(1));
    let postgres_bytes: i64 = client
        .query_one("SELECT pg_database_size(current_database())", &[])
        .await?
        .get(0);
    // Without its database of their own, the numbers are missing, and everything else is still here.
    let used = async {
        let system = app
            .instances
            .get(SYSTEM)
            .ok_or_else(|| ApiError::unavailable("Usage isn't available at the moment."))?;
        let read = async |metric, function| {
            usage::read_all(&system, metric, function, from..=to, width).await
        };
        let (points, queries, answer_us, slowest_us) = tokio::try_join!(
            read(usage::POINTS, Function::Sum),
            read(usage::QUERIES, Function::Sum),
            read(usage::ANSWER_US, Function::Sum),
            read(usage::SLOWEST_US, Function::Max),
        )?;
        ApiResult::Ok(json!({
            "points": points, "queries": queries, "answer_us": answer_us, "slowest_us": slowest_us,
        }))
    };
    let used = used.await.map_err(|error| error.message);
    let sizes = sizes(&app).await.unwrap_or_default();
    let sum = |sizes: &HashMap<Uuid, f64>| add_up(sizes.values());
    let nights = nights(&client).await?;
    let config = &app.config;
    Ok(Json(json!({
        "now": to, "from": from, "to": to, "width": width,
        "people": { "total": total, "new": new, "seen": seen },
        "plans": { "pro": paying, "ending": ending, "past_due": past_due },
        "databases": { "total": databases.len(), "states": states },
        "usage": used.as_ref().ok(),
        "usage_problem": used.as_ref().err(),
        "disk_bytes": sum(&sizes.disk),
        "memory_bytes": sum(&sizes.memory),
        "server": {
            "started_at": app.started_at,
            "version": env!("CARGO_PKG_VERSION"),
            // Railway says from which commit it built the server.
            "commit": std::env::var("RAILWAY_GIT_COMMIT_SHA").ok(),
            "place": app.place,
            "disk": disk(&app).await,
            "postgres_bytes": postgres_bytes,
            "backups": config.backups.as_ref().map(|backups| json!({
                "hour": backups.hour, "since": nights.since, "last": nights.last,
            })),
            "has_github": config.github.is_some(),
            "assistant": config.claude.as_ref().map(|claude| json!({
                "asked": asked, "requests": requests, "limit": requests_of_all(claude.questions_per_day),
            })),
            "billing": config.billing.as_ref().map(|billing| json!({
                "is_sandbox": billing.is_sandbox, "has_discord": billing.discord.is_some(),
            })),
        },
        "faults": faults(&client).await?,
        "reports": reports(&app).await?,
    })))
}

/// Whether a database has no backup from the last night, although there were nights with backups. It doesn't matter here
/// how good that backup is.
const HAS_OLD_BACKUP: &str =
    "(coalesce(greatest(backup_at, good_backup_at), databases.created_at) < now() - interval '36 hours'
      AND EXISTS (SELECT 1 FROM backup_night WHERE waiting_since < now() - interval '36 hours'))";

/// How many databases somebody has to look at although they may run. The list of databases says more about each.
async fn faults(client: &tokio_postgres::Client) -> ApiResult<Value> {
    let row = client
        .query_one(
            &format!("SELECT count(damaged_since),
                    (extract(epoch FROM min(damaged_since)) * 1000)::bigint,
                    count(damaged_since) FILTER (WHERE kept_problem IS NULL AND good_backup_at < damaged_since),
                    count(damaged_since) FILTER (WHERE kept_problem IS NULL AND (good_backup_at < damaged_since) IS NOT TRUE),
                    count(kept_problem),
                    (extract(epoch FROM min(kept_problem_since)) * 1000)::bigint,
                    count(lost_at) FILTER (WHERE lost_at > now() - $1::integer * interval '1 day' AND restored_from IS NOT NULL),
                    count(lost_at) FILTER (WHERE lost_at > now() - $1::integer * interval '1 day' AND restored_from IS NULL),
                    count(*) FILTER (WHERE {HAS_OLD_BACKUP}),
                    (extract(epoch FROM min(coalesce(greatest(backup_at, good_backup_at), created_at)) FILTER (WHERE {HAS_OLD_BACKUP})) * 1000)::bigint
             FROM databases"),
            &[&LOSS_IS_NEWS],
        )
        .await?;
    let (damaged, damaged_since): (i64, Option<i64>) = (row.get(0), row.get(1));
    // Of the others, nobody knows whether their last good backup is still there.
    let (damaged_kept, damaged_without_backup): (i64, i64) = (row.get(2), row.get(3));
    let (unkept, unkept_since): (i64, Option<i64>) = (row.get(4), row.get(5));
    let (restored, emptied): (i64, i64) = (row.get(6), row.get(7));
    Ok(json!({
        "damaged": damaged, "damaged_since": damaged_since,
        "damaged_kept": damaged_kept, "damaged_without_backup": damaged_without_backup,
        "unkept": unkept, "unkept_since": unkept_since,
        "restored": restored, "emptied": emptied,
        "old_backups": row.get::<_, i64>(8), "oldest_backup": row.get::<_, Option<i64>>(9),
    }))
}

struct Nights {
    since: Option<i64>,
    last: Option<Value>,
}

/// How the last night with backups ended, and since when there should be some.
async fn nights(client: &tokio_postgres::Client) -> ApiResult<Nights> {
    let row = client
        .query_opt(
            "SELECT (extract(epoch FROM waiting_since) * 1000)::bigint,
                    (extract(epoch FROM ended_at) * 1000)::bigint, done, failed
             FROM backup_night",
            &[],
        )
        .await?;
    Ok(Nights {
        since: row.as_ref().map(|row| row.get(0)),
        last: row.and_then(|row| {
            let at: i64 = row.get::<_, Option<i64>>(1)?;
            let (done, failed): (i32, i32) = (row.get(2), row.get(3));
            Some(json!({ "at": at, "done": done, "failed": failed }))
        }),
    })
}

/// Rust's own sum of no numbers at all is -0, which people would see.
fn add_up<'a>(numbers: impl Iterator<Item = &'a f64>) -> f64 {
    numbers.fold(0.0, |sum, number| sum + number)
}

/// The disk that the databases are on, in bytes.
async fn disk(app: &App) -> Option<Value> {
    let root = app.instances.root().to_owned();
    let found = tokio::task::spawn_blocking(move || rustix::fs::statvfs(&root));
    let found = found.await.ok()?.ok()?;
    let (total, free) = (
        found.f_blocks * found.f_frsize,
        found.f_bavail * found.f_frsize,
    );
    Some(json!({ "total": total, "free": free }))
}

/// What went wrong lately, with the names that people gave their databases.
async fn reports(app: &App) -> ApiResult<Vec<Value>> {
    let reports = app.instances.reports.list();
    let ids: Vec<Uuid> = reports.iter().map(|report| report.database).collect();
    let client = app.postgres.get().await?;
    let rows = client
        .query(
            "SELECT databases.id, databases.name, login FROM databases JOIN users ON users.id = user_id
             WHERE databases.id = ANY($1)",
            &[&ids],
        )
        .await?;
    let names: HashMap<Uuid, (String, String)> = rows
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect();
    let named = reports.iter().map(|report| {
        let name = names.get(&report.database);
        json!({
            "at": report.at,
            "database": report.database,
            "name": name.map(|(name, _)| name),
            "owner": name.map(|(_, owner)| owner),
            "is_system": report.database == SYSTEM,
            "what": report.what,
            "reason": report.reason,
        })
    });
    Ok(named.collect())
}

/// What a database does, in the words that the console uses too.
fn name_of(app: &App, id: Uuid) -> &'static str {
    match app.instances.state(id) {
        Running::Stopped => "stopped",
        Running::Starting => "starting",
        Running::Running => "running",
        Running::Failed { .. } => "failed",
        Running::Restoring(_) => "restoring",
    }
}

#[derive(Default)]
struct Sizes {
    disk: HashMap<Uuid, f64>,
    memory: HashMap<Uuid, f64>,
}

/// How large each database that runs is. That is measured once a minute.
async fn sizes(app: &App) -> ApiResult<Sizes> {
    let Some(system) = app.instances.get(SYSTEM) else {
        return Ok(Sizes::default());
    };
    let to = time::now();
    let range = to - 3 * MINUTE..=to;
    let (disk, memory) = tokio::try_join!(
        usage::read_each(&system, usage::DISK_BYTES, Function::Max, range.clone()),
        usage::read_each(&system, usage::MEMORY_BYTES, Function::Max, range),
    )?;
    Ok(Sizes { disk, memory })
}

/// What each database got and was asked in the last day.
async fn day(app: &App) -> ApiResult<(HashMap<Uuid, f64>, HashMap<Uuid, f64>)> {
    let Some(system) = app.instances.get(SYSTEM) else {
        return Ok(Default::default());
    };
    let to = time::now();
    let range = to - DAY..=to;
    tokio::try_join!(
        usage::read_each(&system, usage::POINTS, Function::Sum, range.clone()),
        usage::read_each(&system, usage::QUERIES, Function::Sum, range),
    )
}

/// All databases, the newest first.
pub async fn databases(State(app): State<Arc<App>>, _: Admin) -> ApiResult<Json<Value>> {
    let client = app.postgres.get().await?;
    let total: i64 = client
        .query_one("SELECT count(*) FROM databases", &[])
        .await?
        .get(0);
    let rows = client
        .query(
            &format!("SELECT databases.id, databases.name, login, user_id,
                    (extract(epoch FROM databases.created_at) * 1000)::bigint,
                    (extract(epoch FROM damaged_since) * 1000)::bigint,
                    (extract(epoch FROM good_backup_at) * 1000)::bigint, kept_problem,
                    (extract(epoch FROM kept_problem_since) * 1000)::bigint,
                    (extract(epoch FROM lost_at) * 1000)::bigint,
                    (extract(epoch FROM restored_from) * 1000)::bigint,
                    (extract(epoch FROM CASE WHEN newer_backup_at > restored_from THEN newer_backup_at END) * 1000)::bigint,
                    (extract(epoch FROM greatest(backup_at, good_backup_at)) * 1000)::bigint, {HAS_OLD_BACKUP}
             FROM databases JOIN users ON users.id = user_id ORDER BY databases.created_at DESC LIMIT $1"),
            &[&ROWS],
        )
        .await?;
    let (sizes, day) = tokio::join!(sizes(&app), day(&app));
    let (sizes, (points, queries)) = (sizes.unwrap_or_default(), day.unwrap_or_default());
    let list = rows.iter().map(|row| {
        let (id, owner): (Uuid, Uuid) = (row.get(0), row.get(3));
        let state = app.instances.state(id);
        let failed_since = match state {
            Running::Failed { since, .. } => Some(since),
            _ => None,
        };
        let reason = match &state {
            Running::Failed { .. } | Running::Starting | Running::Restoring(_) => {
                app.instances.reason(id)
            }
            Running::Running | Running::Stopped => None,
        };
        let at = |column: usize| row.get::<_, Option<i64>>(column);
        let damaged_since = at(5);
        json!({
            "id": id,
            "name": row.get::<_, String>(1),
            "owner": row.get::<_, String>(2),
            "plan": app.cache.plan(owner),
            "created_at": row.get::<_, i64>(4),
            "state": name_of(&app, id),
            "failed_since": failed_since,
            "reason": reason,
            "damaged_since": damaged_since,
            "kept_backup": damage::kept_backup(at(6), damaged_since.or(failed_since)),
            "last_backup": at(12),
            "last_good_backup": at(6),
            "is_backup_old": app.config.backups.is_some() && row.get(13),
            "kept_problem": row.get::<_, Option<String>>(7),
            "kept_problem_since": at(8),
            "lost_at": at(9),
            // Somebody can have put a backup there by hand, without any loss.
            "restored_from": at(9).and_then(|_| at(10)),
            "newer_backup": at(9).and_then(|_| at(11)),
            "points": points.get(&id).copied().unwrap_or(0.0),
            "queries": queries.get(&id).copied().unwrap_or(0.0),
            "disk_bytes": sizes.disk.get(&id),
            "memory_bytes": sizes.memory.get(&id),
        })
    });
    Ok(Json(
        json!({ "total": total, "databases": list.collect::<Vec<_>>() }),
    ))
}

/// Everybody who has an account, the newest first.
pub async fn people(State(app): State<Arc<App>>, _: Admin) -> ApiResult<Json<Value>> {
    let client = app.postgres.get().await?;
    let total: i64 = client
        .query_one("SELECT count(*) FROM users", &[])
        .await?
        .get(0);
    let rows = client
        .query(
            "SELECT users.id, login, users.name, email, avatar_url,
                    (extract(epoch FROM users.created_at) * 1000)::bigint,
                    (extract(epoch FROM signed_in_at) * 1000)::bigint,
                    ARRAY(SELECT databases.id FROM databases WHERE user_id = users.id),
                    paid.status, coalesce(cancel_at_period_end, false)
             FROM users LEFT JOIN main_subscriptions AS paid ON paid.user_id = users.id
             ORDER BY users.created_at DESC LIMIT $1",
            &[&ROWS],
        )
        .await?;
    let (points, _) = day(&app).await.unwrap_or_default();
    let list = rows.iter().map(|row| {
        let databases: Vec<Uuid> = row.get(7);
        json!({
            "id": row.get::<_, Uuid>(0),
            "login": row.get::<_, String>(1),
            "name": row.get::<_, Option<String>>(2),
            "email": row.get::<_, Option<String>>(3),
            "avatar_url": row.get::<_, Option<String>>(4),
            "created_at": row.get::<_, i64>(5),
            "signed_in_at": row.get::<_, i64>(6),
            "plan": app.cache.plan(row.get(0)),
            "databases": databases.len(),
            "points": add_up(databases.iter().filter_map(|id| points.get(id))),
            "subscription": row.get::<_, Option<String>>(8),
            "is_ending": row.get::<_, bool>(9),
        })
    });
    Ok(Json(
        json!({ "total": total, "people": list.collect::<Vec<_>>() }),
    ))
}

#[derive(Deserialize)]
pub struct Part {
    before: Option<i64>,
}

/// What everybody did with their databases in the console, the newest first.
pub async fn activity(
    State(app): State<Arc<App>>,
    _: Admin,
    Query(part): Query<Part>,
) -> ApiResult<Json<Value>> {
    let client = app.postgres.get().await?;
    let limit = i64::try_from(PAGE + 1).expect("a page is small");
    let mut rows = client
        .query(
            "SELECT activity.id, kind, points, (extract(epoch FROM at) * 1000)::bigint, users.login,
                    databases.name, owners.login
             FROM activity JOIN databases ON databases.id = database_id
                 JOIN users AS owners ON owners.id = databases.user_id
                 LEFT JOIN users ON users.id = activity.user_id
             WHERE activity.id < $1 ORDER BY activity.id DESC LIMIT $2",
            &[&part.before.unwrap_or(i64::MAX), &limit],
        )
        .await?;
    let has_more = rows.len() > PAGE;
    rows.truncate(PAGE);
    let entries = rows.iter().map(|row| {
        json!({
            "id": row.get::<_, i64>(0),
            "kind": row.get::<_, String>(1),
            "points": row.get::<_, Option<i64>>(2),
            "at": row.get::<_, i64>(3),
            "by": row.get::<_, Option<String>>(4),
            "database": row.get::<_, String>(5),
            "owner": row.get::<_, String>(6),
        })
    });
    Ok(Json(
        json!({ "entries": entries.collect::<Vec<_>>(), "has_more": has_more }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_challenge_can_become_a_part_of_a_cookie() {
        assert!(is_challenge(&crate::secret::challenge("a secret")));
        for text in [
            "",
            "short",
            &"a".repeat(44),
            &format!("{};", "a".repeat(42)),
        ] {
            assert!(!is_challenge(text), "{text}");
        }
    }
}
