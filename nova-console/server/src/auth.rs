//! Signing in with GitHub, and staying signed in.
//!
//! GitHub's token is used once, to ask who somebody is, and never stored. When an account is deleted, it is also
//! used to take back the console's access to the GitHub account.

use std::sync::Arc;

use axum::{
    Json,
    extract::{FromRequestParts, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    App, account, admin,
    config::{Config, GithubKeys},
    error::{ApiError, ApiResult},
    limits::Plan,
    secret,
};

const SESSION_DAYS: i32 = 30;
const SESSION: &str = "nova_session";
/// Holds what has to come back from GitHub unchanged, while somebody is there.
const SIGNING_IN: &str = "nova_signing_in";
/// Before what the admin site remembers. No other secret in that cookie has a colon.
const FOR_ADMIN: &str = "admin:";

#[derive(Clone, Serialize)]
pub struct User {
    pub id: Uuid,
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
}

impl FromRequestParts<Arc<App>> for User {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> ApiResult<Self> {
        find_user(app, &parts.headers).await?.ok_or_else(|| {
            ApiError::new(StatusCode::UNAUTHORIZED, "NOT_SIGNED_IN", "Please sign in.")
        })
    }
}

async fn find_user(app: &App, headers: &HeaderMap) -> ApiResult<Option<User>> {
    let Some(hash) = session_hash(headers) else {
        return Ok(None);
    };
    app.cache.user(&app.postgres, &hash).await
}

/// What the session of a request is stored under.
pub fn session_hash(headers: &HeaderMap) -> Option<Vec<u8>> {
    cookie(headers, SESSION).map(secret::hash)
}

/// Tells the website who is signed in, and what it needs to know before anybody is.
pub async fn session(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let user = find_user(&app, &headers).await?;
    let plan = user
        .as_ref()
        .map_or(Plan::Free, |user| app.cache.plan(user.id));
    Ok(Json(json!({
        "user": user,
        "can_sign_in": app.config.github.is_some(),
        "has_assistant": app.config.claude.is_some(),
        "can_upgrade": app.config.billing.is_some(),
        "plan": plan,
        "limits": plan.limits(),
    })))
}

pub async fn sign_out(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(token) = cookie(&headers, SESSION) {
        let client = app.postgres.get().await?;
        client
            .execute(
                "DELETE FROM sessions WHERE token_hash = $1",
                &[&secret::hash(token)],
            )
            .await?;
        app.cache.remove_session(&secret::hash(token));
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    set_cookie(&mut response, &app.config, SESSION, "", "/", 0);
    Ok(response)
}

#[derive(Deserialize)]
pub struct Starting {
    /// The secret of a deletion of the account, which GitHub has to confirm.
    deletion: Option<String>,
    /// What the admin site remembers of a sign-in that began there.
    admin: Option<String>,
}

/// Sends somebody to GitHub, to sign in, or to confirm that their account is deleted.
pub async fn start(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(starting): Query<Starting>,
) -> ApiResult<Response> {
    let Some(keys) = &app.config.github else {
        return Ok(back_with(&app, "not-set-up"));
    };
    // Only the person who asked for it, from the console itself, can start a deletion.
    if let Some(deletion) = &starting.deletion {
        let user = find_user(&app, &headers).await?;
        if !user.is_some_and(|user| account::is_asked(deletion, user.id)) {
            return Ok(back_to_account(&app, "expired"));
        }
    }
    if let Some(admin) = &starting.admin
        && (app.config.admins.is_none() || !admin::is_challenge(admin))
    {
        return Err(ApiError::not_found());
    }
    let (state, verifier) = (secret::random()?, secret::random()?);
    let mut url = app.config.github_url.clone();
    url.set_path("/login/oauth/authorize");
    url.query_pairs_mut()
        .append_pair("client_id", &keys.client_id)
        .append_pair("redirect_uri", &callback_url(&app.config))
        .append_pair("scope", "read:user user:email")
        .append_pair("state", &state)
        .append_pair("code_challenge", &secret::challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    let mut response = Redirect::to(url.as_str()).into_response();
    let value = match (&starting.deletion, &starting.admin) {
        (Some(deletion), _) => format!("{state}.{verifier}.{deletion}"),
        (None, Some(admin)) => format!("{state}.{verifier}.{FOR_ADMIN}{admin}"),
        (None, None) => format!("{state}.{verifier}"),
    };
    set_cookie(&mut response, &app.config, SIGNING_IN, &value, "/auth", 600);
    Ok(response)
}

#[derive(Deserialize)]
pub struct Returned {
    code: Option<String>,
    state: Option<String>,
}

/// Where GitHub sends people back to.
pub async fn callback(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(returned): Query<Returned>,
) -> Response {
    let purpose = cookie(&headers, SIGNING_IN)
        .and_then(|value| value.splitn(3, '.').nth(2))
        .map(str::to_owned);
    if let Some(challenge) = purpose
        .as_deref()
        .and_then(|purpose| purpose.strip_prefix(FOR_ADMIN))
    {
        // This leaves the session of the console as it is.
        let mut response = admin::arrive(&app, &headers, returned, challenge).await;
        set_cookie(&mut response, &app.config, SIGNING_IN, "", "/auth", 0);
        return response;
    }
    if let Some(deletion) = purpose {
        let mut response = delete_account(&app, &headers, returned, &deletion).await;
        set_cookie(&mut response, &app.config, SIGNING_IN, "", "/auth", 0);
        return response;
    }
    let mut response = match finish(&app, &headers, returned).await {
        Ok(token) => {
            let mut response =
                Redirect::to(&format!("{}/app", app.config.web_origin())).into_response();
            let seconds = i64::from(SESSION_DAYS) * 24 * 60 * 60;
            set_cookie(&mut response, &app.config, SESSION, &token, "/", seconds);
            response
        }
        Err(reason) => back_with(&app, reason),
    };
    set_cookie(&mut response, &app.config, SIGNING_IN, "", "/auth", 0);
    response
}

/// The second step of deleting an account, after GitHub confirmed who it is.
async fn delete_account(
    app: &Arc<App>,
    headers: &HeaderMap,
    returned: Returned,
    deletion: &str,
) -> Response {
    let Some(user) = account::take(deletion) else {
        return back_to_account(app, "expired");
    };
    let (account, token) = match confirm(app, headers, returned).await {
        Ok(confirmed) => confirmed,
        Err(reason) => return back_to_account(app, reason),
    };
    match account::delete(app, user, account.id, &token).await {
        Ok(()) => {
            let goodbye = format!("{}/signin?deleted=1", app.config.web_origin());
            let mut response = Redirect::to(&goodbye).into_response();
            set_cookie(&mut response, &app.config, SESSION, "", "/", 0);
            response
        }
        Err(account::Refusal::OtherAccount) => back_to_account(app, "other-account"),
        Err(account::Refusal::Billing) => back_to_account(app, "billing"),
        Err(account::Refusal::Failed) => back_to_account(app, "failed"),
    }
}

/// Returns the token of a new session, or the reason that the page for signing in explains.
async fn finish(
    app: &App,
    headers: &HeaderMap,
    returned: Returned,
) -> Result<String, &'static str> {
    let (account, _) = confirm(app, headers, returned).await?;
    let failed = |error: anyhow::Error| {
        tracing::warn!(error = format!("{error:#}"), "signing in failed");
        "failed"
    };
    sign_in(app, &account).await.map_err(failed)
}

/// Who GitHub says somebody is, and GitHub's token.
pub async fn confirm(
    app: &App,
    headers: &HeaderMap,
    returned: Returned,
) -> Result<(Account, String), &'static str> {
    let Some(keys) = &app.config.github else {
        return Err("not-set-up");
    };
    // There is no code if somebody chose "Cancel" at GitHub.
    let code = returned.code.ok_or("cancelled")?;
    let mut expected = cookie(headers, SIGNING_IN).unwrap_or_default().split('.');
    let (Some(state), Some(verifier)) = (expected.next(), expected.next()) else {
        return Err("expired");
    };
    // Without this, a stranger could sign somebody in to the stranger's account.
    if returned.state.as_deref() != Some(state) {
        return Err("expired");
    }
    let failed = |error: anyhow::Error| {
        tracing::warn!(
            error = format!("{error:#}"),
            "signing in with GitHub failed"
        );
        "failed"
    };
    ask_github(app, keys, &code, verifier).await.map_err(failed)
}

pub struct Account {
    pub id: i64,
    pub login: String,
    name: Option<String>,
    email: Option<String>,
    pub avatar_url: Option<String>,
}

async fn ask_github(
    app: &App,
    keys: &GithubKeys,
    code: &str,
    verifier: &str,
) -> anyhow::Result<(Account, String)> {
    #[derive(Deserialize)]
    struct Token {
        access_token: Option<String>,
        error: Option<String>,
    }
    #[derive(Deserialize)]
    struct Profile {
        id: i64,
        login: String,
        name: Option<String>,
        avatar_url: Option<String>,
    }
    #[derive(Deserialize)]
    struct Email {
        email: String,
        primary: bool,
        verified: bool,
    }
    let Token {
        access_token,
        error,
    } = app
        .http
        .post(app.config.github_url.join("/login/oauth/access_token")?)
        .header(header::ACCEPT, "application/json")
        .json(&json!({
            "client_id": keys.client_id,
            "client_secret": keys.client_secret,
            "code": code,
            "code_verifier": verifier,
            "redirect_uri": callback_url(&app.config),
        }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let token = access_token
        .ok_or_else(|| anyhow::anyhow!("GitHub gave no token: {}", error.unwrap_or_default()))?;
    let get = |path: &str| {
        let url = app.config.github_api_url.join(path)?;
        let request = app.http.get(url).bearer_auth(&token);
        anyhow::Ok(request.header(header::ACCEPT, "application/vnd.github+json"))
    };
    let profile: Profile = get("/user")?
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    // People can refuse to share their email address. They can still use everything.
    let emails = match get("/user/emails")?.send().await?.error_for_status() {
        Ok(answer) => answer.json::<Vec<Email>>().await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let email = emails
        .into_iter()
        .find(|email| email.primary && email.verified);
    let account = Account {
        id: profile.id,
        login: profile.login,
        name: profile.name.filter(|name| !name.trim().is_empty()),
        email: email.map(|email| email.email),
        avatar_url: profile.avatar_url.filter(|url| url.starts_with("https://")),
    };
    Ok((account, token))
}

async fn sign_in(app: &App, account: &Account) -> anyhow::Result<String> {
    let token = secret::random()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    let user: Uuid = transaction
        .query_one(
            "INSERT INTO users (github_id, login, name, email, avatar_url) VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (github_id) DO UPDATE SET login = excluded.login, name = excluded.name,
                 email = coalesce(excluded.email, users.email), avatar_url = excluded.avatar_url,
                 signed_in_at = now()
             RETURNING id",
            &[&account.id, &account.login, &account.name, &account.email, &account.avatar_url],
        )
        .await?
        .get(0);
    transaction
        .execute("DELETE FROM sessions WHERE expires_at < now()", &[])
        .await?;
    let expires_at: i64 = transaction
        .query_one(
            "INSERT INTO sessions (token_hash, user_id, expires_at)
             VALUES ($1, $2, now() + make_interval(days => $3))
             RETURNING (extract(epoch FROM expires_at) * 1000)::bigint",
            &[&secret::hash(&token), &user, &SESSION_DAYS],
        )
        .await?
        .get(0);
    transaction.commit().await?;
    let user = User {
        id: user,
        login: account.login.clone(),
        name: account.name.clone(),
        avatar_url: account.avatar_url.clone(),
    };
    app.cache
        .add_session(secret::hash(&token), user, expires_at);
    Ok(token)
}

fn callback_url(config: &Config) -> String {
    format!("{}/auth/github/callback", config.web_origin())
}

fn back_to_account(app: &App, reason: &str) -> Response {
    let url = format!("{}/app/account?deletion={reason}", app.config.web_origin());
    Redirect::to(&url).into_response()
}

fn back_with(app: &App, reason: &str) -> Response {
    Redirect::to(&format!(
        "{}/signin?error={reason}",
        app.config.web_origin()
    ))
    .into_response()
}

pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let cookies = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok());
    let mut cookies = cookies
        .flat_map(|value| value.split(';'))
        .filter_map(|cookie| cookie.split_once('='));
    cookies
        .find(|(found, _)| found.trim() == name)
        .map(|(_, value)| value.trim())
}

pub fn set_cookie(
    response: &mut Response,
    config: &Config,
    name: &str,
    value: &str,
    path: &str,
    seconds: i64,
) {
    let secure = if config.is_https() { "; Secure" } else { "" };
    // `Lax` and not `Strict`, because people arrive from GitHub.
    let cookie =
        format!("{name}={value}; Path={path}; Max-Age={seconds}; HttpOnly; SameSite=Lax{secure}");
    if let Ok(cookie) = HeaderValue::from_str(&cookie) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
}
