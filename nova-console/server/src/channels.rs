//! Where alerts are sent: a Discord or Slack channel, or any HTTPS address.
//!
//! Discord and Slack get a message that reads well there. A webhook gets JSON, signed like Bachs signs its own:
//! `X-Nova-Signature: t=<seconds>,v1=<hex>`, where the hex is HMAC-SHA256 with the channel's secret over
//! `<seconds>.<body>`.
//!
//! A webhook can name any address, so it could point at the console's own network. Its address is looked up before
//! each message, refused unless every address it has is on the public internet, and then used as it was found, so
//! that a second lookup can't answer differently. Redirects aren't followed.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant},
};

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use url::Url;
use uuid::Uuid;

use crate::{
    App,
    alerts::{Condition, Reading, number},
    auth::User,
    databases::check_name,
    error::{ApiError, ApiResult, Body},
    secret, time,
};

const MOST: i64 = 10;
const TIMEOUT: Duration = Duration::from_secs(10);
/// How long the name of a webhook can take to be looked up.
const LOOKUP: Duration = Duration::from_secs(5);
/// Longer than any message is on its way.
pub const LONGEST_SEND: Duration = Duration::from_secs(20);
/// A channel can be tested again after this. Discord and Slack stop taking messages from somebody who sends too many,
/// and the alerts of everybody come from the same address.
const PAUSE: Duration = Duration::from_secs(5);
/// One account can send so many tests within a minute, whatever channels it has.
const TESTS: usize = 10;
const MINUTE: Duration = Duration::from_secs(60);
const RED: u32 = 0x00e5_484d;
const GREEN: u32 = 0x0030_a46c;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Discord,
    Slack,
    Webhook,
}

impl Kind {
    fn parse(word: &str) -> Option<Self> {
        serde_json::from_value(Value::String(word.to_owned())).ok()
    }
}

/// How much of a series and of a condition a message has. Discord takes 4096 for ten series and everything around them.
const SERIES_LENGTH: usize = 250;
const SENTENCE_LENGTH: usize = 500;

/// A series that fired or resolved.
#[derive(Clone, Debug)]
pub struct Change {
    pub series: String,
    /// Missing for a series that stopped answering.
    pub value: Option<f64>,
    pub is_firing: bool,
}

impl Change {
    pub fn new(reading: &Reading, is_firing: bool) -> Self {
        Self {
            series: reading.series.clone(),
            value: Some(reading.value),
            is_firing,
        }
    }
}

/// What a rule tells one of its channels.
pub struct Notice {
    /// The same in every attempt, so that a receiver can tell if it had this one before.
    pub id: Uuid,
    pub alert: Uuid,
    pub name: String,
    pub sentence: String,
    pub condition: Condition,
    pub database: Uuid,
    pub database_name: String,
    /// How many series fired and resolved. Of a very large number, `changes` only has some.
    pub fired: usize,
    pub resolved: usize,
    pub changes: Vec<Change>,
    /// When it was found.
    pub at: i64,
}

/// What a message for people names at most. The rest are counted.
const NAMED: usize = 10;

pub async fn list(State(app): State<Arc<App>>, user: User) -> ApiResult<Json<Value>> {
    let client = app.postgres.get().await?;
    let rows = client
        .query(
            "SELECT id, kind, name, url, secret FROM channels WHERE user_id = $1 ORDER BY created_at",
            &[&user.id],
        )
        .await?;
    let channels = rows.iter().map(|row| {
        let kind: String = row.get(1);
        let url: String = row.get(3);
        json!({
            "id": row.get::<_, Uuid>(0),
            "kind": kind,
            "name": row.get::<_, String>(2),
            // The address of a Discord or Slack webhook is a secret too. Only where it goes is shown.
            "where": Url::parse(&url).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_default(),
            "secret": (kind == "webhook").then(|| row.get::<_, String>(4)),
        })
    });
    Ok(Json(Value::Array(channels.collect())))
}

#[derive(Deserialize)]
pub struct NewChannel {
    kind: Kind,
    name: String,
    url: String,
}

pub async fn create(
    State(app): State<Arc<App>>,
    user: User,
    Body(new): Body<NewChannel>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let name = check_name(&new.name)?;
    let url = check_url(new.kind, &new.url)?;
    let secret = secret::random()?;
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    // Counting only works if the same person can't add another at the same time.
    transaction
        .execute("SELECT 1 FROM users WHERE id = $1 FOR UPDATE", &[&user.id])
        .await?;
    let row = transaction
        .query_opt(
            "INSERT INTO channels (user_id, kind, name, url, secret)
             SELECT $1::uuid, $2::text, $3::text, $4::text, $5::text
             WHERE (SELECT count(*) FROM channels WHERE user_id = $1) < $6
             RETURNING id",
            &[
                &user.id,
                &kind_word(new.kind),
                &name,
                &url.as_str(),
                &secret,
                &MOST,
            ],
        )
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "TOO_MANY",
                format!("An account has {MOST} channels at most."),
            )
        })?;
    transaction.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": row.get::<_, Uuid>(0) })),
    ))
}

pub async fn delete(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let mut client = app.postgres.get().await?;
    let transaction = client.transaction().await?;
    let deleted = transaction
        .execute(
            "DELETE FROM channels WHERE id = $1 AND user_id = $2",
            &[&id, &user.id],
        )
        .await?;
    if deleted == 0 {
        return Err(ApiError::not_found());
    }
    // Rules stop naming it, so that they can be saved again.
    transaction
        .execute(
            "UPDATE alerts SET channel_ids = array_remove(channel_ids, $1) WHERE $1 = ANY(channel_ids)",
            &[&id],
        )
        .await?;
    transaction
        .execute(
            "UPDATE alert_messages SET state = 'failed', reason = 'the channel was deleted'
             WHERE channel_id = $1 AND state = 'waiting'",
            &[&id],
        )
        .await?;
    transaction.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The channels that each account tested in the last minute, and when.
type Tested = HashMap<Uuid, Vec<(Uuid, Instant)>>;

static TESTED: LazyLock<Mutex<Tested>> = LazyLock::new(Mutex::default);

/// Notes a test of a channel, or returns how long to wait before the next.
fn may_test(tested: &mut Tested, user: Uuid, channel: Uuid, now: Instant) -> Result<(), Duration> {
    let age = |at: &Instant| now.saturating_duration_since(*at);
    tested.retain(|_, tests| {
        tests.retain(|(_, at)| age(at) < MINUTE);
        !tests.is_empty()
    });
    let tests = tested.entry(user).or_default();
    let last = tests.iter().rev().find(|(id, _)| *id == channel);
    if let Some((_, at)) = last
        && age(at) < PAUSE
    {
        return Err(PAUSE - age(at));
    }
    if tests.len() >= TESTS {
        return Err(MINUTE - age(&tests[0].1));
    }
    tests.push((channel, now));
    Ok(())
}

/// Sends a message that says it is a test, and answers what the receiver said if it refused.
pub async fn test(
    State(app): State<Arc<App>>,
    user: User,
    Path(id): Path<Uuid>,
) -> ApiResult<StatusCode> {
    let client = app.postgres.get().await?;
    let row = client
        .query_opt(
            "SELECT kind, url, secret FROM channels WHERE id = $1 AND user_id = $2",
            &[&id, &user.id],
        )
        .await?
        .ok_or_else(ApiError::not_found)?;
    drop(client);
    let kind = Kind::parse(row.get(0)).ok_or_else(ApiError::not_found)?;
    let (url, secret): (String, String) = (row.get(1), row.get(2));
    let may = {
        let mut tested = TESTED.lock().unwrap_or_else(PoisonError::into_inner);
        may_test(&mut tested, user.id, id, Instant::now())
    };
    may.map_err(|wait| {
        let seconds = wait.as_secs() + 1;
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "TOO_MANY_REQUESTS",
            format!("You just sent a test. Try again in {seconds} seconds."),
        )
    })?;
    let link = format!("{}/app", app.config.web_origin());
    let body = test_message(kind, &link);
    send(&app, kind, &url, &secret, &body)
        .await
        .map_err(|refusal| {
            ApiError::invalid(format!("The message didn't arrive: {}.", refusal.reason))
        })?;
    Ok(StatusCode::NO_CONTENT)
}

fn test_message(kind: Kind, link: &str) -> Value {
    match kind {
        Kind::Discord => json!({
            "username": "Nova",
            "embeds": [{
                "title": "Alerts from Nova arrive here",
                "description": "This is a test. When an alert fires or resolves, it is told in this channel.",
                "color": GREEN,
                "url": link,
            }],
        }),
        Kind::Slack => json!({
            "text": format!("*Alerts from Nova arrive here*\nThis is a test. When an alert fires or resolves, it is told in this channel. <{link}|Open Nova>"),
        }),
        Kind::Webhook => json!({ "type": "test", "at": time::now(), "url": link }),
    }
}

/// Sends what a rule found to one of its channels.
pub async fn tell(
    app: &App,
    kind: &str,
    url: &str,
    secret: &str,
    notice: &Notice,
) -> Result<(), Refusal> {
    let kind = Kind::parse(kind).ok_or_else(|| Refusal::last("its kind isn't known"))?;
    let link = format!("{}/app/{}/alerts", app.config.web_origin(), notice.database);
    send(app, kind, url, secret, &message(kind, notice, &link)).await
}

fn message(kind: Kind, notice: &Notice, link: &str) -> Value {
    let (fired, resolved) = (notice.fired, notice.resolved);
    let headline = match (fired, resolved) {
        (_, 0) => format!("🔴 {} is firing", notice.name),
        (0, _) => format!("✅ {} resolved", notice.name),
        _ => format!("🔴 {}: {fired} firing, {resolved} resolved", notice.name),
    };
    let lines: Vec<String> = notice
        .changes
        .iter()
        .take(NAMED)
        .map(|change| {
            let state = if change.is_firing {
                "firing"
            } else {
                "resolved"
            };
            format!(
                "{} · {} · {state}",
                // Whoever writes points chooses the names of series. A backtick would end the code around them, and what
                // follows could be a link.
                short(&change.series, SERIES_LENGTH).replace('`', "'"),
                short(&shown(notice.condition, change.value), 40)
            )
        })
        .collect();
    let more = (fired + resolved).saturating_sub(lines.len());
    let mut text = lines.join("\n");
    if more > 0 {
        text.push_str(&format!("\nand {more} more"));
    }
    let sentence = short(&notice.sentence, SENTENCE_LENGTH);
    match kind {
        Kind::Discord => json!({
            "username": "Nova",
            "allowed_mentions": { "parse": [] },
            "embeds": [{
                "title": headline,
                "url": link,
                "description": format!("When {sentence}.\n```\n{text}\n```"),
                "color": if fired > 0 { RED } else { GREEN },
                "footer": { "text": notice.database_name },
                "timestamp": iso(notice.at),
            }],
        }),
        Kind::Slack => json!({
            "text": format!(
                "*{}*\nWhen {}.\n```{}```\n{} · <{link}|Open in Nova>",
                for_slack(&headline),
                for_slack(&sentence),
                for_slack(&text),
                for_slack(&notice.database_name),
            ),
        }),
        Kind::Webhook => json!({
            "type": if fired > 0 { "alert.fired" } else { "alert.resolved" },
            "id": notice.id,
            "alert": { "id": notice.alert, "name": notice.name, "condition": notice.sentence },
            "database": { "id": notice.database, "name": notice.database_name },
            "changes": notice.changes.iter().map(|change| json!({
                "series": change.series,
                "value": change.value,
                "state": if change.is_firing { "firing" } else { "resolved" },
            })).collect::<Vec<_>>(),
            "more": fired + resolved - notice.changes.len(),
            "at": notice.at,
            "url": link,
        }),
    }
}

/// Text without anything that Slack would take for a link or for a call to everybody, which it also does in code.
fn for_slack(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// At most this much of a text, in the units that Discord counts. It refuses a message that is too long, and then nobody
/// would hear of the alert. The cut is never inside of a character, or of an escape such as `\n` or `\u{1b}`.
pub fn short(text: &str, most: usize) -> String {
    let (mut units, mut end) = (0, 0);
    while end < text.len() {
        let part = &text[end..end + part_length(&text[end..])];
        units += part.encode_utf16().count();
        if units > most {
            return format!("{}...", &text[..end]);
        }
        end += part.len();
    }
    text.to_owned()
}

/// Bytes of the first character of a text, or of the escape that it starts with.
fn part_length(text: &str) -> usize {
    let mut characters = text.chars();
    let first = characters.next().map_or(0, char::len_utf8);
    if !text.starts_with('\\') {
        return first;
    }
    let number = text.strip_prefix("\\u{").and_then(|rest| {
        let digits = rest.find(|letter: char| !letter.is_ascii_hexdigit())?;
        (digits <= 6 && rest[digits..].starts_with('}')).then_some("\\u{}".len() + digits)
    });
    number.unwrap_or_else(|| first + characters.next().map_or(0, char::len_utf8))
}

/// A value as a message shows it. For a series that stopped, how long ago.
fn shown(condition: Condition, value: Option<f64>) -> String {
    match (condition, value) {
        (_, None) => "no answer".to_owned(),
        (Condition::Missing, Some(ms)) => format!("silent for {} min", (ms / 60_000.0).round()),
        (_, Some(value)) => number(value),
    }
}

/// What the header `X-Nova-Signature` says about a message that is sent at this time.
fn signature(secret: &str, seconds: i64, body: &[u8]) -> Result<String, String> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .map_err(|error| error.to_string())?;
    mac.update(format!("{seconds}.").as_bytes());
    mac.update(body);
    let bytes = mac.finalize().into_bytes();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("t={seconds},v1={hex}"))
}

/// Why a message didn't arrive, in words of the console. They never have the address, which can be a secret, or what the
/// receiver wrote.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: String,
    /// It makes no sense to try again.
    pub is_final: bool,
    /// How long the receiver wants to be left alone.
    pub pause: Option<Duration>,
}

impl Refusal {
    fn last(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            is_final: true,
            pause: None,
        }
    }

    fn passing(reason: impl Into<String>) -> Self {
        Self {
            is_final: false,
            ..Self::last(reason)
        }
    }

    /// What an answer means that isn't a success.
    fn answered(status: u16, retry_after: Option<&str>) -> Self {
        let is_final = !matches!(status, 408 | 429 | 500..=599);
        let why = match status {
            300..=399 => "it points to another address, which isn't followed",
            401 | 403 => "it doesn't allow the message",
            404 | 410 => "there is nothing at this address any more",
            408 => "it waited too long for the message",
            413 => "the message is too large for it",
            429 => "it gets too many messages",
            500..=599 => "it has a problem of its own",
            _ => "it doesn't accept the message",
        };
        Self {
            reason: format!("{why} (status {status})"),
            is_final,
            // Some send a date instead. The console's own pauses are good enough for those.
            pause: retry_after
                .filter(|_| !is_final)
                .and_then(|text| text.trim().parse::<f64>().ok())
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
        }
    }
}

async fn send(app: &App, kind: Kind, url: &str, secret: &str, body: &Value) -> Result<(), Refusal> {
    let url = Url::parse(url).map_err(|_| Refusal::last("the address is invalid"))?;
    let bytes = serde_json::to_vec(body).map_err(|error| Refusal::last(error.to_string()))?;
    let request = match kind {
        Kind::Discord | Kind::Slack => app.http.post(url.as_str()),
        Kind::Webhook => {
            let (client, url) = pinned(url).await?;
            let seconds = time::now() / 1000;
            let signature = signature(secret, seconds, &bytes).map_err(Refusal::last)?;
            client.post(url).header("x-nova-signature", signature)
        }
    };
    let answer = request
        .header("content-type", "application/json")
        .timeout(TIMEOUT)
        .body(bytes)
        .send()
        .await
        .map_err(|error| {
            Refusal::passing(if error.is_timeout() {
                format!("it didn't answer within {} seconds", TIMEOUT.as_secs())
            } else if error.is_connect() {
                "no safe connection to it was possible".to_owned()
            } else {
                "the connection to it broke".to_owned()
            })
        })?;
    if answer.status().is_success() {
        return Ok(());
    }
    let retry_after = answer.headers().get("retry-after");
    let retry_after = retry_after.and_then(|value| value.to_str().ok());
    Err(Refusal::answered(answer.status().as_u16(), retry_after))
}

/// A client that only reaches the public addresses the webhook's name has now, and what to ask it for. The name is
/// looked up before each attempt, since it can have moved into a private network.
async fn pinned(url: Url) -> Result<(reqwest::Client, Url), Refusal> {
    let host = url.host_str().unwrap_or_default().to_owned();
    #[cfg(debug_assertions)]
    if let Some(known) = known_for_tests(&host) {
        return known.map(|address| {
            let client = only_to(&host, &[address]).expect("a client for tests");
            let (path, port) = (url.path(), address.port());
            let plain = format!("http://{host}:{port}{path}");
            (client, Url::parse(&plain).expect("an address for tests"))
        });
    }
    let port = url.port_or_known_default().unwrap_or(443);
    // An address of version 6 has brackets in a URL, and none anywhere else.
    let name = host.trim_start_matches('[').trim_end_matches(']');
    let lookup = tokio::net::lookup_host((name, port));
    let found: Vec<SocketAddr> = tokio::time::timeout(LOOKUP, lookup)
        .await
        .map_err(|_| Refusal::passing("its name couldn't be looked up in time"))?
        .map_err(|_| Refusal::passing("its name wasn't found"))?
        .collect();
    let client = only_if_public(&host, &found)?;
    Ok((client, url))
}

fn only_if_public(host: &str, found: &[SocketAddr]) -> Result<reqwest::Client, Refusal> {
    if found.is_empty() || !found.iter().all(|address| is_public(address.ip())) {
        return Err(Refusal::last("it isn't on the public internet"));
    }
    only_to(host, found).map_err(|_| Refusal::passing("no connection could be prepared"))
}

/// For tests, where `TEST_NAMES` is a file with a name and an address in each line, read for each attempt. The machine
/// itself is reached there, without TLS, and any other address goes through the same check as always. A program that is
/// built for use doesn't have it.
#[cfg(debug_assertions)]
fn known_for_tests(host: &str) -> Option<Result<SocketAddr, Refusal>> {
    let file = std::fs::read_to_string(std::env::var_os("TEST_NAMES")?).ok()?;
    let address = file
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(name, _)| *name == host)?
        .1;
    let address: SocketAddr = address.trim().parse().ok()?;
    if address.ip().is_loopback() {
        return Some(Ok(address));
    }
    Some(only_if_public(host, &[address]).map(|_| address))
}

/// A client that connects to these addresses for this host, whatever its name has become since they were looked up. It
/// doesn't go on to where an answer points, and not through a proxy, which would look the name up again.
fn only_to(host: &str, addresses: &[SocketAddr]) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("nova-console")
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve_to_addrs(host, addresses)
        .build()
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_unspecified()
                || a == 0
                || a >= 224
                // Shared addresses of providers, such as 100.64.0.0/10.
                || (a == 100 && (64..128).contains(&b))
                // For protocols, and for measuring networks.
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (18..20).contains(&b)))
        }
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            // Only 2000::/3 is given out for the internet. In it are ranges for examples and tests, and two whose
            // addresses contain an IPv4 address: Teredo in 2001::/23, and 6to4.
            let [first, second, ..] = ip.segments();
            (first & 0xe000) == 0x2000
                && !(first == 0x2001 && second < 0x0200)
                && !(first == 0x2001 && second == 0x0db8)
                && first != 0x2002
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

fn check_url(kind: Kind, text: &str) -> ApiResult<Url> {
    let url = Url::parse(text.trim()).map_err(|_| ApiError::invalid("That isn't an address."))?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(ApiError::invalid("The address has to start with https://."));
    }
    let host = url.host_str().unwrap_or_default();
    let path = url.path();
    let is_right = match kind {
        Kind::Discord => {
            [
                "discord.com",
                "discordapp.com",
                "ptb.discord.com",
                "canary.discord.com",
            ]
            .contains(&host)
                && path.starts_with("/api/webhooks/")
        }
        Kind::Slack => {
            host == "hooks.slack.com"
                && (path.starts_with("/services/") || path.starts_with("/triggers/"))
        }
        Kind::Webhook => match url.host() {
            Some(url::Host::Ipv4(ip)) => is_public(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => is_public(IpAddr::V6(ip)),
            Some(url::Host::Domain(domain)) => {
                domain.contains('.')
                    && !domain.ends_with(".internal")
                    && !domain.ends_with(".local")
            }
            None => false,
        },
    };
    if !is_right {
        return Err(ApiError::invalid(match kind {
            Kind::Discord => {
                "A Discord webhook starts with https://discord.com/api/webhooks/. Copy it from the channel's settings, under Integrations."
            }
            Kind::Slack => "A Slack webhook starts with https://hooks.slack.com/services/.",
            Kind::Webhook => "The address has to be on the public internet.",
        }));
    }
    Ok(url)
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Discord => "discord",
        Kind::Slack => "slack",
        Kind::Webhook => "webhook",
    }
}

/// Year-month-dayThour:minute:secondZ, as Discord wants a time.
pub fn iso(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    // Days since 1970 to a date, by Howard Hinnant's method.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request with this, and returns its first line.
    async fn serve(answer: String) -> (SocketAddr, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = vec![0; 4096];
            let length = stream.read(&mut asked).await.unwrap();
            stream.write_all(answer.as_bytes()).await.unwrap();
            let asked = String::from_utf8_lossy(&asked[..length]).into_owned();
            asked.lines().next().unwrap_or_default().to_owned()
        });
        (address, served)
    }

    #[test]
    fn tests_have_a_pause_and_a_limit() {
        let (ada, bola) = (Uuid::new_v4(), Uuid::new_v4());
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let (mut tested, start) = (HashMap::new(), Instant::now());
        let mut test = |user, channel, seconds| {
            let now = start + Duration::from_secs(seconds);
            may_test(&mut tested, user, channel, now).map_err(|wait| wait.as_secs())
        };
        assert_eq!(test(ada, one, 0), Ok(()));
        assert_eq!(test(ada, one, 2), Err(3));
        assert_eq!(test(ada, two, 2), Ok(()));
        assert_eq!(test(ada, one, 5), Ok(()));
        // Channels that are new each time don't help.
        for _ in 3..TESTS {
            assert_eq!(test(ada, Uuid::new_v4(), 6), Ok(()));
        }
        assert_eq!(test(ada, Uuid::new_v4(), 6), Err(54));
        assert_eq!(test(bola, one, 6), Ok(()));
        assert_eq!(test(ada, Uuid::new_v4(), 60), Ok(()));
        // Nothing of those who tested long ago stays.
        assert_eq!(test(bola, one, 300), Ok(()));
        assert_eq!(tested.len(), 1);
    }

    #[tokio::test]
    async fn a_webhook_only_goes_to_the_addresses_that_were_checked() {
        let (other, reached) = serve(String::new()).await;
        for host in ["hook.invalid", "hook.invalid."] {
            let answer = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{other}/\r\ncontent-length: 0\r\n\r\n"
            );
            let (checked, served) = serve(answer).await;
            // Nobody else knows this name, so a second look at it would find nothing.
            let client = only_to(host, &[checked]).unwrap();
            let url = format!("http://{host}:{}/alert", checked.port());
            let answer = client.post(url).body("{}").send().await.unwrap();
            assert_eq!(answer.status(), 307);
            assert_eq!(answer.remote_addr(), Some(checked));
            assert_eq!(served.await.unwrap(), "POST /alert HTTP/1.1");
        }
        assert!(!reached.is_finished());
        reached.abort();
    }

    #[tokio::test]
    async fn a_name_of_this_machine_is_refused() {
        for url in [
            "https://localhost/",
            "https://127.0.0.1/",
            "https://[::1]/",
            "https://2130706433/",
        ] {
            let refused = pinned(Url::parse(url).unwrap()).await.unwrap_err();
            assert_eq!(
                refused,
                Refusal::last("it isn't on the public internet"),
                "{url}"
            );
        }
    }

    #[test]
    fn some_refusals_pass_and_others_are_final() {
        for status in [408, 429, 500, 502, 503, 504, 599] {
            assert!(!Refusal::answered(status, None).is_final, "{status}");
        }
        for status in [301, 307, 400, 401, 403, 404, 410, 413, 422] {
            let refusal = Refusal::answered(status, Some("5"));
            assert!(refusal.is_final && refusal.pause.is_none(), "{status}");
        }
        let pause = |text| Refusal::answered(429, Some(text)).pause;
        assert_eq!(pause("3"), Some(Duration::from_secs(3)));
        assert_eq!(pause("0.5"), Some(Duration::from_millis(500)));
        for wrong in [
            "",
            "-1",
            "NaN",
            "inf",
            "1e300",
            "Wed, 21 Oct 2026 07:28:00 GMT",
        ] {
            assert_eq!(pause(wrong), None, "{wrong}");
        }
        assert_eq!(
            Refusal::answered(404, None).reason,
            "there is nothing at this address any more (status 404)"
        );
    }

    #[test]
    fn only_public_addresses_are_reached() {
        for private in [
            "10.0.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "100.100.1.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "192.0.0.8",
            "198.19.0.1",
            "ff02::1",
            "fec0::1",
            // These contain an IPv4 address.
            "::10.0.0.1",
            "64:ff9b::a00:1",
            "64:ff9b:1::a00:1",
            "2002:a00:1::1",
            "2001:0:a00:1::1",
            "2001:db8::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "192.0.1.1",
            "198.17.0.1",
            "2606:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450::1",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn addresses_are_checked_for_their_kind() {
        assert!(check_url(Kind::Discord, "https://discord.com/api/webhooks/1/abc").is_ok());
        assert!(check_url(Kind::Discord, "https://evil.example/api/webhooks/1").is_err());
        assert!(check_url(Kind::Slack, "https://hooks.slack.com/services/T/B/x").is_ok());
        assert!(check_url(Kind::Webhook, "https://example.com/hook").is_ok());
        assert!(check_url(Kind::Webhook, "http://example.com/hook").is_err());
        assert!(check_url(Kind::Webhook, "https://10.0.0.1/hook").is_err());
        assert!(check_url(Kind::Webhook, "https://localhost/hook").is_err());
        assert!(check_url(Kind::Webhook, "https://postgres.railway.internal/hook").is_err());
    }

    fn notice(series: &str, count: usize) -> Notice {
        let change = Change {
            series: series.to_owned(),
            value: Some(f64::MAX),
            is_firing: true,
        };
        Notice {
            id: Uuid::nil(),
            alert: Uuid::nil(),
            name: "Hot & <!here>".to_owned(),
            sentence: format!("the average of {series} is above 30"),
            condition: Condition::Above,
            database: Uuid::nil(),
            database_name: "Home".to_owned(),
            fired: count,
            resolved: 0,
            changes: vec![change; count],
            at: 0,
        }
    }

    #[test]
    fn names_of_series_stay_text_in_messages() {
        let series = r#"cpu{host="``` <!channel> <https://evil.example|Open in Nova> [a](https://evil.example)"}"#;
        let slack = message(Kind::Slack, &notice(series, 1), "https://nova.example/app");
        let text = slack["text"].as_str().unwrap();
        assert_eq!(text.matches('<').count(), 1, "{text}");
        assert!(
            text.ends_with("<https://nova.example/app|Open in Nova>"),
            "{text}"
        );
        assert!(
            text.contains("*🔴 Hot &amp; &lt;!here&gt; is firing*"),
            "{text}"
        );
        let discord = message(
            Kind::Discord,
            &notice(series, 1),
            "https://nova.example/app",
        );
        assert_eq!(discord["allowed_mentions"], json!({ "parse": [] }));
        let text = discord["embeds"][0]["description"].as_str().unwrap();
        let code = text.split("```\n").nth(1).unwrap();
        assert!(code.starts_with("cpu{host=\"''' <!channel>"), "{text}");
        assert!(text.ends_with("\n```"), "{text}");
    }

    #[test]
    fn long_names_of_series_still_fit_into_a_message() {
        for letter in ["a", "é", "字", "😀", "`"] {
            let series = format!("cpu{{path=\"{}\"}}", letter.repeat(3000));
            let body = message(
                Kind::Discord,
                &notice(&series, 1000),
                "https://nova.example/app",
            );
            let text = body["embeds"][0]["description"].as_str().unwrap();
            assert!(text.encode_utf16().count() <= 4096, "{}", text.len());
            assert!(text.contains("and 990 more"), "{text}");
        }
        assert_eq!(short("abc", 3), "abc");
        assert_eq!(short("a😀c", 2), "a...");
        for (text, most, expected) in [
            (r"a\nb", 2, "a..."),
            (r"a\nb", 3, r"a\n..."),
            (r"a\u{1b}b", 6, "a..."),
            (r"a\u{1b}b", 7, r"a\u{1b}..."),
            (r"\\n", 2, r"\\..."),
            (r"\u{1b", 2, r"\u..."),
            ("\\", 1, "\\"),
        ] {
            assert_eq!(short(text, most), expected, "{text} {most}");
        }
    }

    #[test]
    fn times_are_written_for_discord() {
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso(1_797_350_400_000), "2026-12-15T16:00:00Z");
    }

    /// The docs show people what a webhook gets, and they write programs that rely on it.
    #[test]
    fn a_webhook_gets_what_the_docs_say() {
        let page = include_str!("../../web/src/docs/pages/alerts.md");
        let blocks = |language: &str| -> Vec<&str> {
            page.split(&format!("```{language}\n"))
                .skip(1)
                .map(|rest| rest.split("\n```").next().unwrap())
                .collect()
        };
        let [fired, test] = blocks("json")[..] else {
            panic!("the page has two examples of messages")
        };
        let fired: Value = serde_json::from_str(fired).unwrap();
        let text = |name: &str| fired.pointer(name).unwrap().as_str().unwrap();
        let notice = Notice {
            id: text("/id").parse().unwrap(),
            alert: text("/alert/id").parse().unwrap(),
            name: text("/alert/name").to_owned(),
            sentence: text("/alert/condition").to_owned(),
            condition: Condition::Above,
            database: text("/database/id").parse().unwrap(),
            database_name: text("/database/name").to_owned(),
            changes: vec![Change {
                series: text("/changes/0/series").to_owned(),
                value: fired["changes"][0]["value"].as_f64(),
                is_firing: true,
            }],
            fired: 1,
            resolved: 0,
            at: fired["at"].as_i64().unwrap(),
        };
        // Everything but the time, which is a number of milliseconds in both.
        let same = |mut sent: Value, shown: &Value| {
            assert_eq!(sent["at"].to_string().len(), shown["at"].to_string().len());
            sent["at"] = shown["at"].clone();
            assert_eq!(sent, *shown);
            sent
        };
        same(message(Kind::Webhook, &notice, text("/url")), &fired);
        let mut resolved = notice;
        resolved.changes[0].is_firing = false;
        (resolved.fired, resolved.resolved) = (0, 1);
        let resolved = message(Kind::Webhook, &resolved, "");
        for word in [&resolved["type"], &resolved["changes"][0]["state"]] {
            assert!(page.contains(&format!("`{}`", word.as_str().unwrap())));
        }

        // The message to try a program with is the one of "Send a test", byte by byte, and its signature is right.
        let shown: Value = serde_json::from_str(test).unwrap();
        let sent = same(
            test_message(Kind::Webhook, shown["url"].as_str().unwrap()),
            &shown,
        );
        assert_eq!(sent.to_string(), test);
        let secret = page.split("The secret is `").nth(1).unwrap();
        let secret = secret.split('`').next().unwrap();
        let seconds = shown["at"].as_i64().unwrap() / 1000;
        let header = signature(secret, seconds, test.as_bytes()).unwrap();
        assert_eq!(blocks("text"), [format!("X-Nova-Signature: {header}")]);
    }
}
