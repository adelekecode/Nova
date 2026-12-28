//! Paying for Pro, through Bachs.
//!
//! People pay on Bachs' own checkout, and manage their subscription in Bachs' portal, so no card ever reaches the
//! console. Bachs tells the console about every change with a signed webhook, and only that decides who has Pro: a
//! page that somebody returns to after paying proves nothing.

use std::{
    collections::{BTreeSet, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context;
use axum::{
    Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::{
    App,
    auth::User,
    config::Billing,
    error::{ApiError, ApiResult, Body},
    limits::Plan,
    time,
    together::together,
};

/// A webhook older than this is refused, so that a recorded one can't be sent again later.
const TOLERANCE_MS: i64 = 5 * 60 * 1000;
/// Prices change rarely, and are asked for on every visit to the billing page.
const PRICES_KEPT: Duration = Duration::from_secs(10 * 60);
/// Databases that start again with new limits at the same time, after a plan changed.
const RESTARTS_AT_ONCE: usize = 4;

static PRICES: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(Mutex::default);

fn billing(app: &App) -> ApiResult<&Billing> {
    app.config.billing.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "NO_BILLING",
            "Payments aren't set up on this server yet.",
        )
    })
}

/// The plan of a person, what Pro costs, and the subscription that decides about it.
pub async fn show(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Value>> {
    let plan = app.cache.plan(user.id);
    let Some(billing) = &app.config.billing else {
        return Ok(Json(json!({ "plan": plan, "can_upgrade": false })));
    };
    let subscription = async {
        let client = app.postgres.get().await?;
        let row = client
            .query_opt(
                "SELECT status, product_id, cancel_at_period_end,
                     (extract(epoch FROM current_period_end) * 1000)::bigint
                 FROM main_subscriptions WHERE user_id = $1",
                &[&user.id],
            )
            .await?;
        ApiResult::Ok(row.map(|row| {
            let product: String = row.get(1);
            json!({
                "status": row.get::<_, String>(0),
                "cycle": if Some(&product) == billing.yearly.as_ref() { "yearly" } else { "monthly" },
                "cancel_at_period_end": row.get::<_, bool>(2),
                "current_period_end": row.get::<_, Option<i64>>(3),
            })
        }))
    };
    // Both are slow in a different place, so they are asked for at the same time.
    let (subscription, prices) = tokio::join!(subscription, prices(&app, billing));
    Ok(Json(json!({
        "plan": plan,
        "can_upgrade": true,
        "prices": prices,
        "subscription": subscription?,
        "limits": { "free": Plan::Free.limits(), "pro": Plan::Pro.limits() },
    })))
}

/// What Pro costs each month and each year, as Bachs knows it. Without an answer, the page shows no price.
async fn prices(app: &App, billing: &Billing) -> Value {
    if let Some((at, prices)) = &*lock(&PRICES)
        && at.elapsed() < PRICES_KEPT
    {
        return prices.clone();
    }
    let price_of = async |product: Option<&String>| {
        let product = product?;
        let url = format!("{}/v1/products/{product}", base(billing));
        let answer = app
            .http
            .get(url)
            .bearer_auth(&billing.key)
            .send()
            .await
            .ok()?;
        let body: Value = answer.error_for_status().ok()?.json().await.ok()?;
        Some(json!({ "amount": body["price"]["amount"], "currency": body["price"]["currency"] }))
    };
    let (monthly, yearly) = tokio::join!(
        price_of(Some(&billing.monthly)),
        price_of(billing.yearly.as_ref())
    );
    let prices = json!({ "monthly": monthly, "yearly": yearly });
    if monthly.is_some() {
        *lock(&PRICES) = Some((Instant::now(), prices.clone()));
    }
    prices
}

#[derive(Deserialize)]
pub struct Buying {
    cycle: Cycle,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Cycle {
    Monthly,
    Yearly,
}

/// Starts paying for Pro: returns the address of Bachs' checkout.
pub async fn checkout(
    State(app): State<Arc<App>>,
    user: User,
    Body(buying): Body<Buying>,
) -> ApiResult<Json<Value>> {
    let billing = billing(&app)?;
    if app.cache.plan(user.id) == Plan::Pro {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "ALREADY_PRO",
            "You have Pro already. Manage your subscription to change it.",
        ));
    }
    let product = match buying.cycle {
        Cycle::Monthly => &billing.monthly,
        Cycle::Yearly => billing.yearly.as_ref().ok_or_else(|| {
            ApiError::invalid("Pro can only be paid for each month at the moment.")
        })?,
    };
    let client = app.postgres.get().await?;
    let row = client
        .query_one(
            "SELECT users.email, users.name, customers.customer_id FROM users
             LEFT JOIN main_subscriptions AS paid ON paid.user_id = users.id
             LEFT JOIN billing_customers AS customers
                 ON customers.customer_id = paid.customer_id AND NOT customers.is_shared
             WHERE users.id = $1",
            &[&user.id],
        )
        .await?;
    drop(client);
    let (email, name, customer): (Option<String>, Option<String>, Option<String>) =
        (row.get(0), row.get(1), row.get(2));
    let customer = match customer {
        // The same customer, so that every payment of a person stays together.
        Some(customer) => json!({ "customer_id": customer }),
        None => {
            // Bachs takes everybody with the same email for one customer, and doesn't check whose it is. So it is
            // never one that somebody typed, but only the one that GitHub has checked.
            let email = email.ok_or_else(|| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "NEEDS_EMAIL",
                    "Pro needs a confirmed email address for your receipts, and GitHub gave us none. Confirm your \
                     primary address at github.com/settings/emails. Then sign out here, and sign in again.",
                )
            })?;
            json!({ "email": email, "name": name.unwrap_or_else(|| user.login.clone()) })
        }
    };
    let website = app.config.web_origin();
    let session = json!({
        "product_cart": [{ "product_id": product, "quantity": 1 }],
        "customer": customer,
        "billing_currency": "USD",
        // Bachs copies this onto the subscription, so that every webhook says whose it is.
        "metadata": { "user_id": user.id.to_string() },
        "success_url": format!("{website}/app/billing?paid=1"),
        "cancel_url": format!("{website}/app/billing"),
    });
    let answer = send(&app, billing, "/v1/checkout-sessions", &session).await?;
    let url = answer["checkout_url"].as_str().ok_or_else(|| {
        error!("Bachs answered a checkout without its address");
        unavailable()
    })?;
    Ok(Json(json!({ "url": url })))
}

/// Opens Bachs' portal, where people change or cancel their subscription, and see their receipts.
pub async fn portal(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Value>> {
    let billing = billing(&app)?;
    let client = app.postgres.get().await?;
    let row = client
        .query_opt(
            "SELECT customer_id, is_shared FROM main_subscriptions AS paid JOIN billing_customers USING (customer_id)
             WHERE paid.user_id = $1",
            &[&user.id],
        )
        .await?;
    drop(client);
    let row = row.ok_or_else(|| ApiError::invalid("You haven't paid for anything yet."))?;
    let (customer, is_shared): (String, bool) = (row.get(0), row.get(1));
    if is_shared {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "BILLING_NOT_READY",
            "Your payment counts, but we have to set up your billing page by hand before it can be opened.",
        ));
    }
    let path = format!("/v1/customers/{customer}/portal-sessions");
    let answer = send(&app, billing, &path, &json!({})).await?;
    let url = answer["url"].as_str().ok_or_else(unavailable)?;
    Ok(Json(json!({ "url": url })))
}

/// Ends every subscription of a person at once, for an account that is deleted. Succeeds if there is nothing to end.
///
/// A customer at Bachs can have subscriptions that aren't of this account. Those stay as they are.
pub async fn end_subscriptions(app: &App, user: Uuid) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let rows = client
        .query(
            "SELECT customer_id, subscription_id, status = 'canceled' FROM billing_subscriptions
             WHERE user_id = $1 ORDER BY subscription_id",
            &[&user],
        )
        .await?;
    drop(client);
    if rows.is_empty() {
        return Ok(());
    }
    let customers: BTreeSet<String> = rows.iter().map(|row| row.get(0)).collect();
    let known: Vec<Known> = rows
        .iter()
        .map(|row| Known {
            id: row.get(1),
            has_ended: row.get(2),
        })
        .collect();
    let billing = app
        .config
        .billing
        .as_ref()
        .context("this person has a subscription, but BACHS_API_KEY isn't set to end it")?;
    // Mostly one. Whoever changed their email in between can have come as another customer.
    let mut listed = Vec::new();
    for customer in &customers {
        listed.extend(list(app, billing, customer).await?);
    }
    let (own, others) = open_of(&listed, user, &known);
    for subscription in others {
        warn!(%user, subscription, "a subscription of the same customer isn't of this account, so it stays");
    }
    let ends = own.into_iter().map(|id| end(app, billing, id));
    for ended in futures_util::future::join_all(ends).await {
        ended?;
    }
    Ok(())
}

/// A subscription that Bachs told about before, with this person's id.
struct Known {
    id: String,
    has_ended: bool,
}

/// The open subscriptions of a list, those of a person first and then all others. Those that are known and open count
/// even if they aren't in the list.
fn open_of(listed: &[Value], user: Uuid, known: &[Known]) -> (Vec<String>, Vec<String>) {
    let is_listed = |id: &str| listed.iter().any(|item| item["id"].as_str() == Some(id));
    let missing = known
        .iter()
        .filter(|one| !one.has_ended && !is_listed(&one.id));
    let mut own: Vec<String> = missing.map(|one| one.id.clone()).collect();
    let mut others = Vec::new();
    let user = user.to_string();
    for item in listed.iter().filter(|item| !has_ended(item)) {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        let is_own = known.iter().any(|one| one.id == id)
            || item["metadata"]["user_id"].as_str() == Some(&*user);
        let part = if is_own { &mut own } else { &mut others };
        part.push(id.to_owned());
    }
    (own, others)
}

fn has_ended(subscription: &Value) -> bool {
    subscription["status"].as_str() == Some("canceled")
}

/// All subscriptions of a customer.
async fn list(app: &App, billing: &Billing, customer: &str) -> anyhow::Result<Vec<Value>> {
    const PAGE: usize = 100;
    let mut all: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for page in 0.. {
        let (limit, offset) = (PAGE.to_string(), (page * PAGE).to_string());
        let query = [
            ("customer_id", customer),
            ("limit", &*limit),
            ("offset", &*offset),
        ];
        let answer = app
            .http
            .get(format!("{}/v1/subscriptions", base(billing)))
            .bearer_auth(&billing.key)
            .query(&query)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let answer = answer
            .error_for_status()
            .map_err(reqwest::Error::without_url)?;
        let mut page: Value = answer.json().await.map_err(reqwest::Error::without_url)?;
        let Value::Array(items) = page["items"].take() else {
            anyhow::bail!("Bachs answered without a list of subscriptions");
        };
        let is_last = items.len() < PAGE;
        let before = all.len();
        // One can come twice if another one was made between two pages.
        all.extend(items.into_iter().filter(|item| {
            let id = item["id"].as_str();
            id.is_some_and(|id| seen.insert(id.to_owned()))
        }));
        if is_last {
            break;
        }
        anyhow::ensure!(
            all.len() > before,
            "Bachs answered the same page of subscriptions again"
        );
    }
    Ok(all)
}

/// Ends one subscription now.
async fn end(app: &App, billing: &Billing, id: String) -> anyhow::Result<()> {
    let url = format!("{}/v1/subscriptions/{id}", base(billing));
    let answer = app
        .http
        .delete(&url)
        .bearer_auth(&billing.key)
        .json(&json!({
            "cancel_at_period_end": false,
            "reason": "The customer deleted their Nova Console account.",
        }))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = answer.status();
    if status.is_success() {
        return Ok(());
    }
    // Bachs refuses to end what has ended already, and can refuse for other reasons as well.
    if ![StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND].contains(&status) {
        anyhow::bail!("Bachs answered {status} to the end of subscription {id}");
    }
    let answer = app
        .http
        .get(&url)
        .bearer_auth(&billing.key)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if answer.status() == StatusCode::NOT_FOUND {
        // As with a key of Bachs' test mode, so whoever runs the console should know.
        warn!(
            subscription = id,
            "Bachs doesn't know this subscription, so there was nothing to end"
        );
        return Ok(());
    }
    let now: Value = answer
        .error_for_status()
        .map_err(reqwest::Error::without_url)?
        .json()
        .await
        .map_err(reqwest::Error::without_url)?;
    anyhow::ensure!(
        has_ended(&now),
        "Bachs answered {status} to the end of subscription {id}, which is still {}",
        now["status"].as_str().unwrap_or("open")
    );
    Ok(())
}

async fn send(app: &App, billing: &Billing, path: &str, body: &Value) -> ApiResult<Value> {
    let answer = app
        .http
        .post(format!("{}{path}", base(billing)))
        .bearer_auth(&billing.key)
        .json(body)
        .send()
        .await
        .map_err(|problem| {
            warn!(error = %problem.without_url(), "Bachs can't be reached");
            unavailable()
        })?;
    let status = answer.status();
    let body: Value = answer.json().await.unwrap_or_default();
    if !status.is_success() {
        error!(%status, reason = reason(&body), path, "Bachs refused a request");
        return Err(unavailable());
    }
    Ok(body)
}

/// The code and the message of a refusal. The rest of it can have the name and the email of somebody.
fn reason(answer: &Value) -> String {
    let parts = ["error_code", "detail"].map(|part| answer[part].as_str());
    let words: Vec<&str> = parts.into_iter().flatten().collect();
    match words.is_empty() {
        true => "it gave none".to_owned(),
        false => words.join(": ").chars().take(300).collect(),
    }
}

fn base(billing: &Billing) -> &str {
    billing.url.as_str().trim_end_matches('/')
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "BILLING_UNAVAILABLE",
        "Payments don't work at the moment. Please try again in a few minutes.",
    )
}

/// The states in which somebody has Pro, as in `cache::PAYING`.
const GIVES_ACCESS: [&str; 3] = ["trialing", "active", "past_due"];

/// What Bachs sends about a change.
#[derive(Deserialize)]
struct Event {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    created_at: String,
    data: Value,
}

/// Bachs tells about subscriptions here. A failure answers 5xx, so that Bachs tries again later.
pub async fn webhook(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<StatusCode> {
    let billing = billing(&app)?;
    let signature = headers
        .get("x-bachs-signature-v2")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !is_signed(signature, &body, &billing.webhook_secret, time::now()) {
        warn!("a billing webhook without a valid signature was refused");
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "INVALID_SIGNATURE",
            "The signature doesn't match.",
        ));
    }
    let event: Event = serde_json::from_slice(&body)
        .map_err(|problem| ApiError::invalid(format!("This isn't an event: {problem}")))?;
    crate::news::tell(&app, &event.id, &event.kind, &event.data);
    if !event.kind.starts_with("customer.subscription.") {
        return Ok(StatusCode::OK);
    }
    let Some(user) = event.data["metadata"]["user_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
    else {
        // Not made by the console, such as one made by hand in Bachs' dashboard.
        warn!(
            event = event.id,
            "a subscription without a user was left alone"
        );
        return Ok(StatusCode::OK);
    };
    let text = |name: &str| event.data[name].as_str().map(str::to_owned);
    let (Some(subscription), Some(customer), Some(product), Some(status)) = (
        text("subscription_id"),
        event.data["customer"]["customer_id"]
            .as_str()
            .map(str::to_owned),
        text("product_id"),
        text("status"),
    ) else {
        error!(event = event.id, "a subscription event without its parts");
        return Ok(StatusCode::OK);
    };
    let period_end = text("current_period_end");
    let cancels = event.data["cancel_at_period_end"]
        .as_bool()
        .unwrap_or(false);

    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    let is_new = transaction
        .execute(
            "INSERT INTO billing_events (id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&event.id],
        )
        .await?;
    if is_new == 0 {
        return Ok(StatusCode::OK);
    }
    // The events of one person come one after the other, so that each knows what the one before it changed. Otherwise two
    // subscriptions that end at the same moment would each still see the other one, and Pro would stay.
    transaction
        .execute(
            "SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE",
            &[&user],
        )
        .await?;
    // Whoever comes second makes the customer a shared one, whichever event it is. A person that no longer exists has
    // nothing to change, here and below.
    let customers = transaction
        .query_opt(
            "INSERT INTO billing_customers (customer_id, user_id)
             SELECT $1::text, $2::uuid WHERE EXISTS (SELECT 1 FROM users WHERE id = $2::uuid)
             ON CONFLICT (customer_id) DO UPDATE SET
                 user_id = coalesce(billing_customers.user_id, excluded.user_id),
                 is_shared = billing_customers.is_shared
                     OR coalesce(billing_customers.user_id <> excluded.user_id, false)
             RETURNING is_shared",
            &[&customer, &user],
        )
        .await?;
    // Only a newer event of the same subscription changes what is stored, as they can arrive in any order. Whose it is
    // never changes, because Bachs has that from the checkout.
    let changed = transaction
        .execute(
            "INSERT INTO billing_subscriptions (user_id, customer_id, subscription_id, product_id, status,
                 current_period_end, cancel_at_period_end, changed_at)
             SELECT $1::uuid, $2::text, $3::text, $4::text, $5::text, $6::text::timestamptz, $7::boolean,
                 $8::text::timestamptz
             WHERE EXISTS (SELECT 1 FROM users WHERE id = $1::uuid)
             ON CONFLICT (subscription_id) DO UPDATE SET customer_id = excluded.customer_id,
                 product_id = excluded.product_id,
                 status = excluded.status, current_period_end = excluded.current_period_end,
                 cancel_at_period_end = excluded.cancel_at_period_end, changed_at = excluded.changed_at
             WHERE billing_subscriptions.user_id = excluded.user_id
                 AND billing_subscriptions.changed_at <= excluded.changed_at",
            &[
                &user,
                &customer,
                &subscription,
                &product,
                &status,
                &period_end,
                &cancels,
                &event.created_at,
            ],
        )
        .await?;
    if changed == 0 {
        let query = "SELECT user_id FROM billing_subscriptions WHERE subscription_id = $1 AND user_id <> $2";
        let other = transaction
            .query_opt(query, &[&subscription, &user])
            .await?;
        if let Some(owner) = other.map(|row| row.get::<_, Uuid>(0)) {
            warn!(
                event = event.id,
                subscription,
                named = %user,
                %owner,
                "an event names another person than the one who has this subscription, so it changed nothing"
            );
        }
    }
    match customers {
        // Whoever runs the console has to look at these in Bachs' dashboard.
        None if GIVES_ACCESS.contains(&&*status) => error!(
            event = event.id,
            subscription, status, "somebody pays for an account that was deleted"
        ),
        Some(row) if row.get(0) => warn!(
            event = event.id,
            subscription,
            %user,
            "two accounts have the same customer, so the billing page of both stays closed"
        ),
        _ => {}
    }
    let query = format!("{} AND user_id = $1", crate::cache::PAYING);
    let is_paying = transaction.query_opt(&query, &[&user]).await?.is_some();
    transaction.commit().await?;
    drop(client);

    let plan = if is_paying { Plan::Pro } else { Plan::Free };
    if app.cache.set_plan(user, plan) {
        info!(%user, ?plan, "a plan changed");
        // Running databases start again with the new limits. Nobody waits for that, Bachs least of all.
        tokio::spawn(take_new_plan(Arc::clone(&app), user));
    }
    Ok(StatusCode::OK)
}

async fn take_new_plan(app: Arc<App>, user: Uuid) {
    let running: Vec<Uuid> = app
        .cache
        .databases_of(user)
        .into_iter()
        .filter(|database| app.instances.get(*database).is_some())
        .collect();
    let restarts = running
        .iter()
        .map(|database| app.instances.take_new_plan(*database));
    together(RESTARTS_AT_ONCE, restarts.collect()).await;
}

/// Checks `t=<seconds>,v1=<hex>,v1=<hex>`. During a change of the secret there is one `v1` for each, and one that
/// matches is enough.
fn is_signed(header: &str, body: &[u8], secret: &str, now_ms: i64) -> bool {
    let parts: Vec<(&str, &str)> = header
        .split(',')
        .filter_map(|part| part.trim().split_once('='))
        .collect();
    let Some(seconds) = parts
        .iter()
        .find(|(name, _)| *name == "t")
        .and_then(|(_, value)| value.parse::<i64>().ok())
    else {
        return false;
    };
    if (now_ms - seconds.saturating_mul(1000)).abs() > TOLERANCE_MS {
        return false;
    }
    parts
        .iter()
        .filter(|(name, _)| *name == "v1")
        .filter_map(|(_, value)| decode_hex(value))
        .any(|signature| {
            let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()) else {
                return false;
            };
            mac.update(seconds.to_string().as_bytes());
            mac.update(b".");
            mac.update(body);
            // In constant time, so that the answer's timing says nothing about the right signature.
            mac.verify_slice(&signature).is_ok()
        })
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(seconds: i64, body: &[u8], secret: &str) -> String {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{seconds}.").as_bytes());
        mac.update(body);
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn only_subscriptions_of_the_person_end() {
        let (user, other) = (Uuid::new_v4(), Uuid::new_v4());
        let item = |id: &str, status: &str, user: Option<Uuid>| {
            let metadata = user.map_or(Value::Null, |user| json!({ "user_id": user.to_string() }));
            json!({ "id": id, "status": status, "metadata": metadata })
        };
        let listed = [
            item("own", "active", Some(user)),
            item("over", "canceled", Some(user)),
            item("known", "past_due", None),
            item("other", "active", Some(other)),
            item("unnamed", "active", None),
        ];
        let expected = |own: &[&str], others: &[&str]| {
            let owned = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
            (owned(own), owned(others))
        };
        let known = |ids: &[(&str, bool)]| -> Vec<Known> {
            let one = |&(id, has_ended): &(&str, bool)| Known {
                id: id.to_owned(),
                has_ended,
            };
            ids.iter().map(one).collect()
        };
        assert_eq!(
            open_of(&listed, user, &known(&[("known", false)])),
            expected(&["own", "known"], &["other", "unnamed"])
        );
        // Bachs named them with the person's id before, so they can't be left out.
        let both = known(&[("known", false), ("elsewhere", false), ("ended", true)]);
        assert_eq!(
            open_of(&[], user, &both),
            expected(&["known", "elsewhere"], &[])
        );
        assert_eq!(
            open_of(&listed, user, &both),
            expected(&["elsewhere", "own", "known"], &["other", "unnamed"])
        );
        // The list is newer than what was told, in both directions.
        assert_eq!(
            open_of(&listed[1..2], user, &known(&[("over", false)])),
            expected(&[], &[])
        );
        assert_eq!(
            open_of(&listed[2..3], user, &known(&[("known", true)])),
            expected(&["known"], &[])
        );
    }

    #[test]
    fn the_log_has_why_and_not_who() {
        let refused = json!({
            "error_code": "NOT_FOUND",
            "detail": "Product not found",
            "errors": [{ "field": "customer.email", "message": "a@b.example" }],
        });
        for (answer, expected) in [
            (refused, "NOT_FOUND: Product not found"),
            (
                json!({ "error_code": "INVALID", "email": "a@b.example" }),
                "INVALID",
            ),
            (json!({ "error": "a@b.example" }), "it gave none"),
            (Value::Null, "it gave none"),
        ] {
            assert_eq!(reason(&answer), expected);
        }
    }

    #[test]
    fn only_webhooks_from_bachs_count() {
        let body = br#"{"id":"evt_1","type":"customer.subscription.created"}"#;
        let (now, secret) = (1_800_000_000_000_i64, "whsec_test");
        let seconds = now / 1000;
        let good = sign(seconds, body, secret);
        assert!(is_signed(
            &format!("t={seconds},v1={good}"),
            body,
            secret,
            now
        ));
        // During a change of the secret, one of several is enough.
        let other = sign(seconds, body, "whsec_old");
        assert!(is_signed(
            &format!("t={seconds},v1={other},v1={good}"),
            body,
            secret,
            now
        ));
        // Another body, another secret, an old delivery, or no signature at all.
        assert!(!is_signed(
            &format!("t={seconds},v1={good}"),
            b"{}",
            secret,
            now
        ));
        assert!(!is_signed(
            &format!("t={seconds},v1={other}"),
            body,
            secret,
            now
        ));
        assert!(!is_signed(
            &format!("t={seconds},v1={good}"),
            body,
            secret,
            now + 10 * 60 * 1000
        ));
        assert!(!is_signed(&format!("t={seconds}"), body, secret, now));
        assert!(!is_signed("", body, secret, now));
        assert!(!is_signed(&format!("t={seconds},v1=zz"), body, secret, now));
    }
}
