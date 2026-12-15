//! Deleting an account, and everything that belongs to it.
//!
//! It takes two steps. The website asks for a deletion, which answers with an address that only works for ten minutes
//! and only for the same person. That address sends them to GitHub once more, which proves that it is really them,
//! and gives a token that is needed to take back the console's access to their GitHub account. Only then is anything
//! deleted, in an order that never leaves somebody paying for an account they can't reach:
//!
//! 1. The subscription at Bachs ends at once, so nothing more is charged. If that fails, nothing is deleted.
//! 2. The account goes from Postgres, and with it its sessions, databases, keys, dashboards, saved queries,
//!    questions to the assistant, and its subscription.
//! 3. Keys and sessions stop working, and every database is stopped and its files deleted.
//! 4. GitHub forgets that the console was allowed to read the account.
//!
//! Backups go a week later, by the rules of the bucket, as the console never deletes a backup. They are encrypted.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use axum::{Json, extract::State};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    billing,
    error::{ApiError, ApiResult, Body},
    secret,
    together::together,
};

/// How long the step to GitHub may take.
const PATIENCE: Duration = Duration::from_secs(10 * 60);
/// Databases that are stopped and deleted at the same time.
const AT_ONCE: usize = 4;

/// Deletions that were asked for, by the hash of their secret: whose, and since when.
static ASKED: LazyLock<Mutex<HashMap<Vec<u8>, Asked>>> = LazyLock::new(Mutex::default);

/// Whose deletion, and since when.
type Asked = (Uuid, Instant);

#[derive(Deserialize)]
pub struct Asking {
    /// Typed by the person, as a last chance to stop.
    login: String,
}

/// The first step: returns the address that goes to GitHub to confirm.
pub async fn ask(
    State(app): State<Arc<App>>,
    user: User,
    Body(asking): Body<Asking>,
) -> ApiResult<Json<Value>> {
    if !asking.login.trim().eq_ignore_ascii_case(&user.login) {
        return Err(ApiError::invalid(format!(
            "Type your GitHub name, {}, to confirm.",
            user.login
        )));
    }
    if app.config.github.is_none() {
        return Err(ApiError::unavailable(
            "Signing in with GitHub isn't set up, so the account can't be confirmed.",
        ));
    }
    let secret = secret::random()?;
    let mut asked = lock(&ASKED);
    asked.retain(|_, (_, since)| since.elapsed() < PATIENCE);
    asked.insert(secret::hash(&secret), (user.id, Instant::now()));
    Ok(Json(
        json!({ "url": format!("/auth/github?deletion={secret}") }),
    ))
}

/// Whether this secret is a deletion that this person asked for, and still waits.
pub fn is_asked(secret: &str, user: Uuid) -> bool {
    lock(&ASKED)
        .get(&secret::hash(secret))
        .is_some_and(|(asker, since)| *asker == user && since.elapsed() < PATIENCE)
}

/// Uses up the secret, so that the same deletion can't run twice.
pub fn take(secret: &str) -> Option<Uuid> {
    let (user, since) = lock(&ASKED).remove(&secret::hash(secret))?;
    (since.elapsed() < PATIENCE).then_some(user)
}

/// Why a deletion didn't happen, as the page explains it.
pub enum Refusal {
    /// GitHub confirmed another account than the one that asked.
    OtherAccount,
    /// The subscription couldn't be ended, so nothing was deleted.
    Billing,
    Failed,
}

/// Deletes everything of a person. `github_token` is the one GitHub has just given, to take back the access.
pub async fn delete(
    app: &Arc<App>,
    user: Uuid,
    github_id: i64,
    github_token: &str,
) -> Result<(), Refusal> {
    let failed = |error: anyhow::Error| {
        warn!(%user, error = format!("{error:#}"), "an account couldn't be deleted");
        Refusal::Failed
    };
    let client = app
        .postgres
        .get()
        .await
        .map_err(|error| failed(error.into()))?;
    let owner = client
        .query_opt("SELECT github_id FROM users WHERE id = $1", &[&user])
        .await
        .map_err(|error| failed(error.into()))?;
    drop(client);
    match owner {
        Some(row) if row.get::<_, i64>(0) == github_id => {}
        Some(_) => return Err(Refusal::OtherAccount),
        // Already gone, perhaps in another window. Then there is nothing left but GitHub's access.
        None => {
            revoke_github(app, github_token).await;
            return Ok(());
        }
    }

    if let Err(error) = billing::end_subscriptions(app, user).await {
        warn!(%user, error = format!("{error:#}"), "a subscription couldn't be ended, so the account stays");
        return Err(Refusal::Billing);
    }

    let mut client = app
        .postgres
        .get()
        .await
        .map_err(|error| failed(error.into()))?;
    let transaction = client
        .transaction()
        .await
        .map_err(|error| failed(error.into()))?;
    let databases: Vec<Uuid> = transaction
        .query("SELECT id FROM databases WHERE user_id = $1", &[&user])
        .await
        .map_err(|error| failed(error.into()))?
        .iter()
        .map(|row| row.get(0))
        .collect();
    // Everything else of the account goes with it, as the tables say: ON DELETE CASCADE.
    transaction
        .execute("DELETE FROM users WHERE id = $1", &[&user])
        .await
        .map_err(|error| failed(error.into()))?;
    transaction
        .commit()
        .await
        .map_err(|error| failed(error.into()))?;
    drop(client);

    // Right away, so that no key or session works for a moment longer.
    app.cache.remove_user(user, &databases);
    let removals = databases.iter().map(|database| {
        let app = Arc::clone(app);
        let database = *database;
        async move {
            app.samples.stop(database);
            if let Err(error) = app.instances.delete(database).await {
                warn!(%database, %error, "the files of a deleted database stayed");
            }
        }
    });
    together(AT_ONCE, removals.collect()).await;
    revoke_github(app, github_token).await;
    info!(%user, databases = databases.len(), "an account was deleted");
    Ok(())
}

/// GitHub forgets that the console may read the account. If that fails, the account is still deleted, and the
/// person can take the access back in GitHub's settings, under Applications.
async fn revoke_github(app: &App, token: &str) {
    let Some(keys) = &app.config.github else {
        return;
    };
    let revoked = async {
        let url = app
            .config
            .github_api_url
            .join(&format!("/applications/{}/grant", keys.client_id))?;
        app.http
            .delete(url)
            .basic_auth(&keys.client_id, Some(&keys.client_secret))
            .header("accept", "application/vnd.github+json")
            .json(&json!({ "access_token": token }))
            .send()
            .await?
            .error_for_status()?;
        anyhow::Ok(())
    };
    if let Err(error) = revoked.await {
        warn!(
            error = format!("{error:#}"),
            "GitHub's access wasn't taken back"
        );
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
