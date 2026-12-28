//! What alerts tell their channels, until it has arrived.
//!
//! A message is stored together with the change that it tells about, so a restart doesn't lose it. If its receiver can't
//! be reached or is busy, it is tried again a few times over some minutes. A refusal is final.
//!
//! For each rule and channel, one message waits at most. News that comes meanwhile takes its place, and tells the newest
//! state of every series that hadn't been told yet. So nothing old arrives after something newer, and what waits needs
//! no copy: a message only names the entries of the history that it covers, and shares the limit of their bytes.
//!
//! Each attempt is noted before it begins. If the console ends in the middle of one, the message is sent again later. In
//! the worst case it arrives twice, with the same `id`, and is never lost without a trace.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use deadpool_postgres::Transaction;
use serde_json::Value;
use tokio::sync::Notify;
use tracing::warn;
use uuid::Uuid;

use crate::{
    App,
    alerts::Rule,
    channels::{self, Change, Notice, Refusal},
    history::ENTRY,
};

/// How long to wait after each attempt that failed. After the last one, the message has failed.
const PAUSES: [Duration; 4] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(2 * 60),
    Duration::from_secs(5 * 60),
];
/// Nobody can ask for a longer pause than this.
const LONGEST_PAUSE: Duration = Duration::from_secs(10 * 60);
/// What waited for longer than this isn't told together with newer changes any more.
const GIVEN_UP_AFTER: Duration = Duration::from_secs(10 * 60);
/// When an attempt is taken for interrupted. Longer than one can take.
const LEASE: Duration = Duration::from_secs(60);
/// Messages sent at the same time to one channel. A channel that doesn't answer only holds up its own.
const TO_A_CHANNEL: usize = 2;
/// Messages sent at the same time to all channels, each with a connection.
const AT_ONCE: usize = 256;
/// Bytes of the changes that one message names. The rest are counted.
const MESSAGE: i64 = 1024 * 1024;
/// How much of its rule a message says, in the units that `short` counts. A rule can be as long as a request, and each
/// message has a copy.
const RULE: usize = 4096;
/// Bytes of the messages that are in memory for one account, and for all of them.
const OF_AN_ACCOUNT: i64 = 8 * MESSAGE;
const OF_ALL: i64 = 64 * MESSAGE;
/// How often to look when nothing wakes this up.
const IDLE: Duration = Duration::from_secs(60);

/// What is being sent at the moment.
#[derive(Default)]
struct Busy {
    channels: HashMap<Uuid, usize>,
    /// Bytes of each account.
    owners: HashMap<Uuid, i64>,
    bytes: i64,
    count: usize,
    is_ending: bool,
}

static BUSY: LazyLock<Mutex<Busy>> = LazyLock::new(Mutex::default);
/// Something new waits, or something was sent.
static NEWS: LazyLock<Notify> = LazyLock::new(Notify::new);
static ENDED: LazyLock<Notify> = LazyLock::new(Notify::new);

fn busy() -> MutexGuard<'static, Busy> {
    BUSY.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Busy {
    /// Makes room for a message, or returns whether it was its channel or its account that had none.
    fn begin(&mut self, channel: Uuid, owner: Uuid, bytes: i64) -> Result<(), Full> {
        let of_owner = self.owners.get(&owner).copied().unwrap_or(0);
        if self.is_ending || self.count >= AT_ONCE || self.bytes + bytes > OF_ALL {
            return Err(Full::All);
        }
        if of_owner + bytes > OF_AN_ACCOUNT {
            return Err(Full::Account);
        }
        if self.channels.get(&channel).copied().unwrap_or(0) >= TO_A_CHANNEL {
            return Err(Full::Channel);
        }
        *self.channels.entry(channel).or_default() += 1;
        self.owners.insert(owner, of_owner + bytes);
        self.bytes += bytes;
        self.count += 1;
        Ok(())
    }

    fn end(&mut self, channel: Uuid, owner: Uuid, bytes: i64) {
        if let Some(count) = self.channels.get_mut(&channel) {
            *count -= 1;
        }
        self.channels.retain(|_, count| *count > 0);
        if let Some(of_owner) = self.owners.get_mut(&owner) {
            *of_owner -= bytes;
        }
        self.owners.retain(|_, bytes| *bytes > 0);
        self.bytes -= bytes;
        self.count -= 1;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Full {
    Channel,
    Account,
    All,
}

/// The room of one message, for as long as it is being sent.
struct Place {
    channel: Uuid,
    owner: Uuid,
    bytes: i64,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut busy = busy();
        busy.end(self.channel, self.owner, self.bytes);
        if busy.count == 0 {
            ENDED.notify_one();
        }
        drop(busy);
        NEWS.notify_one();
    }
}

/// Stores a message about these entries of the history for each channel of the rule. What still waits there is told
/// together with it. Returns the bytes that the messages need.
pub async fn add(
    transaction: &Transaction<'_>,
    alert: Uuid,
    owner: Uuid,
    rule: &Rule,
    (first, last): (i64, i64),
) -> Result<i64, tokio_postgres::Error> {
    if rule.channel_ids.is_empty() {
        return Ok(0);
    }
    let query = "SELECT id, name FROM channels WHERE user_id = $1 AND id = ANY($2) ORDER BY id";
    let channels = transaction
        .query(query, &[&owner, &rule.channel_ids])
        .await?;
    let sentence = channels::short(&rule.sentence(), RULE);
    let condition = crate::alerts::word(rule.condition);
    let mut bytes = 0;
    for row in &channels {
        let (channel, name): (Uuid, String) = (row.get(0), row.get(1));
        // One that is being sent right now can still arrive. Then the new one is told so, in `arrived`.
        let query = "UPDATE alert_messages SET
                 state = CASE WHEN waits_since > now() - $3::bigint * interval '1 ms' THEN 'replaced' ELSE 'failed' END
             WHERE alert_id = $1 AND channel_id = $2 AND state = 'waiting'
             RETURNING CASE WHEN state = 'replaced' THEN first_event END,
                 CASE WHEN state = 'replaced' THEN waits_since::text END";
        let before = transaction
            .query_opt(query, &[&alert, &channel, &ms(GIVEN_UP_AFTER)])
            .await?;
        let since: Option<String> = before.as_ref().and_then(|row| row.get(1));
        let first = before.and_then(|row| row.get(0)).unwrap_or(first);
        let query = "INSERT INTO alert_messages (alert_id, channel_id, channel_name, name, sentence, condition,
                 first_event, last_event, waits_since)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, coalesce($9::text::timestamptz, now()))";
        transaction
            .execute(
                query,
                &[
                    &alert, &channel, &name, &rule.name, &sentence, &condition, &first, &last,
                    &since,
                ],
            )
            .await?;
        bytes += ENTRY + i64::try_from(rule.name.len() + sentence.len()).unwrap_or(0);
    }
    Ok(bytes)
}

/// Looks for new messages at once.
pub fn wake() {
    NEWS.notify_one();
}

/// Sends messages for as long as the server runs.
pub async fn keep(app: Arc<App>) {
    loop {
        let pause = match send_due(&app).await {
            Ok(pause) => pause,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    "the messages of alerts couldn't be looked up"
                );
                Duration::from_secs(5)
            }
        };
        tokio::select! { () = tokio::time::sleep(pause) => {}, () = NEWS.notified() => {} }
    }
}

/// Begins no message any more, and waits for those that are being sent, so that none has to be sent twice.
pub async fn finish() {
    busy().is_ending = true;
    let ended = async {
        while busy().count > 0 {
            ENDED.notified().await;
        }
    };
    let _ = tokio::time::timeout(channels::LONGEST_SEND, ended).await;
}

/// Begins to send whatever is due and has room, and returns how long nothing else is due.
async fn send_due(app: &Arc<App>) -> anyhow::Result<Duration> {
    let (mut channels, mut owners): (Vec<Uuid>, Vec<Uuid>) = (Vec::new(), Vec::new());
    loop {
        {
            let busy = busy();
            if busy.is_ending || busy.count >= AT_ONCE {
                return Ok(IDLE);
            }
            let full = busy
                .channels
                .iter()
                .filter(|(_, count)| **count >= TO_A_CHANNEL);
            channels.extend(full.map(|(channel, _)| *channel));
        }
        let client = app.postgres.get().await?;
        // One of each channel at a time, so that a channel with many doesn't hide the others. The size is an estimate.
        let query = "SELECT id, channel_id, user_id, octet_length(sentence) + least($3::bigint, (
                     SELECT coalesce(sum(octet_length(series) + $4::bigint), 0) FROM alert_events
                     WHERE alert_events.alert_id = due.alert_id AND alert_events.id BETWEEN first_event AND last_event
                 ))::bigint
             FROM (
                 SELECT DISTINCT ON (message.channel_id) message.*, user_id
                 FROM alert_messages AS message LEFT JOIN channels ON channels.id = message.channel_id
                 WHERE state = 'waiting' AND next_at <= now() AND (sent_until > now()) IS NOT TRUE
                     AND (paused_until > now()) IS NOT TRUE
                     AND message.channel_id <> ALL($1) AND (user_id <> ALL($2)) IS NOT FALSE
                     -- An older one of the same rule, which is still on its way, has to be over first.
                     AND NOT EXISTS (
                         SELECT 1 FROM alert_messages AS other
                         WHERE other.alert_id = message.alert_id AND other.channel_id = message.channel_id
                             AND other.sent_until > now()
                     )
                 ORDER BY message.channel_id, next_at
             ) AS due ORDER BY next_at LIMIT 100";
        let rows = client
            .query(query, &[&channels, &owners, &MESSAGE, &ENTRY])
            .await?;
        drop(client);
        if rows.is_empty() {
            break;
        }
        for row in &rows {
            let (id, channel, owner): (Uuid, Uuid, Option<Uuid>) =
                (row.get(0), row.get(1), row.get(2));
            let Some(owner) = owner else {
                settle(app, id, "the channel was deleted").await?;
                continue;
            };
            let bytes = row.get(3);
            match busy().begin(channel, owner, bytes) {
                Err(Full::All) => return Ok(IDLE),
                Err(Full::Account) => {
                    owners.push(owner);
                    continue;
                }
                Err(Full::Channel) => {
                    channels.push(channel);
                    continue;
                }
                Ok(()) => {}
            }
            let place = Place {
                channel,
                owner,
                bytes,
            };
            let begun = match begin(app, id).await {
                Ok(Some(begun)) => begun,
                Ok(None) => continue,
                Err(error) => return Err(error),
            };
            let app = Arc::clone(app);
            tokio::spawn(async move {
                let _place = place;
                if let Err(error) = attempt(&app, id, begun).await {
                    let error = format!("{error:#}");
                    warn!(message = %id, error, "a message of an alert was interrupted, and is sent again");
                }
            });
        }
    }
    let client = app.postgres.get().await?;
    let query = "SELECT (extract(epoch FROM min(greatest(next_at, sent_until, paused_until)) - now()) * 1000)::bigint
         FROM alert_messages LEFT JOIN channels ON channels.id = channel_id WHERE state = 'waiting'";
    let next: Option<i64> = client.query_one(query, &[]).await?.get(0);
    // What is due and waits for its place is begun when one is free. This is for one whose attempt was interrupted.
    Ok(next.map_or(IDLE, |ms| {
        let ms = if ms <= 0 { 1000 } else { ms + 10 };
        Duration::from_millis(ms.unsigned_abs()).min(IDLE)
    }))
}

/// A message that is about to be sent.
struct Begun {
    alert: Uuid,
    channel: Uuid,
    attempts: i32,
    first: i64,
    last: i64,
    name: String,
    sentence: String,
    condition: String,
    at: i64,
}

/// Notes that an attempt begins, unless the message isn't waiting any more.
async fn begin(app: &App, id: Uuid) -> anyhow::Result<Option<Begun>> {
    let client = app.postgres.get().await?;
    let query = "UPDATE alert_messages SET attempts = attempts + 1, sent_until = now() + $2::bigint * interval '1 ms'
         WHERE id = $1 AND state = 'waiting' AND (sent_until > now()) IS NOT TRUE
         RETURNING alert_id, channel_id, attempts, first_event, last_event, name, sentence, condition,
             (extract(epoch FROM at) * 1000)::bigint";
    let row = client.query_opt(query, &[&id, &ms(LEASE)]).await?;
    Ok(row.map(|row| Begun {
        alert: row.get(0),
        channel: row.get(1),
        attempts: row.get(2),
        first: row.get(3),
        last: row.get(4),
        name: row.get(5),
        sentence: row.get(6),
        condition: row.get(7),
        at: row.get(8),
    }))
}

async fn attempt(app: &App, id: Uuid, begun: Begun) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "SELECT databases.id, databases.name FROM alerts JOIN databases ON databases.id = database_id
         WHERE alerts.id = $1";
    let database = client.query_opt(query, &[&begun.alert]).await?;
    let query = "SELECT kind, url, secret FROM channels WHERE id = $1";
    let channel = client.query_opt(query, &[&begun.channel]).await?;
    // If the rule is gone, so is the message.
    let Some(database) = database else {
        return Ok(());
    };
    let Some(channel) = channel else {
        return settle(app, id, "the channel was deleted").await;
    };
    // The newest entry of each series, and of these the first that fit.
    let query = "SELECT series, value, is_firing, fired, resolved FROM (
             SELECT *, sum(octet_length(series) + $4::bigint) OVER (ORDER BY id) AS bytes,
                 row_number() OVER (ORDER BY id) AS place,
                 count(*) FILTER (WHERE is_firing) OVER () AS fired,
                 count(*) FILTER (WHERE NOT is_firing) OVER () AS resolved
             FROM (
                 SELECT DISTINCT ON (series) id, series, value, is_firing FROM alert_events
                 WHERE alert_id = $1 AND id BETWEEN $2 AND $3 ORDER BY series, id DESC
             ) AS newest
         ) AS sized WHERE bytes <= $5::bigint OR place = 1 ORDER BY id";
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); 5] =
        [&begun.alert, &begun.first, &begun.last, &ENTRY, &MESSAGE];
    let changes = client.query(query, &params).await?;
    drop(client);
    let Some(row) = changes.first() else {
        let reason = "the history had no room for what it was about";
        return settle(app, id, reason).await;
    };
    let count = |index| usize::try_from(row.get::<_, i64>(index)).unwrap_or(0);
    let condition = serde_json::from_value(Value::String(begun.condition))?;
    let notice = Notice {
        id,
        alert: begun.alert,
        name: begun.name,
        sentence: begun.sentence,
        condition,
        database: database.get(0),
        database_name: database.get(1),
        fired: count(3),
        resolved: count(4),
        changes: changes
            .iter()
            .map(|row| Change {
                series: row.get(0),
                value: row.get(1),
                is_firing: row.get(2),
            })
            .collect(),
        at: begun.at,
    };
    let (kind, url, secret): (&str, &str, &str) = (channel.get(0), channel.get(1), channel.get(2));
    let result = channels::tell(app, kind, url, secret, &notice).await;
    // Without this note it would be sent again, so a short trouble with Postgres isn't enough to give up.
    let mut tries = 0;
    loop {
        let noted = match &result {
            Ok(()) => arrived(app, id, &begun.alert, &begun.channel, begun.last).await,
            Err(refusal) => refused(app, id, begun.channel, begun.attempts, refusal).await,
        };
        tries += 1;
        if noted.is_ok() || tries == 5 {
            return noted;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn arrived(
    app: &App,
    id: Uuid,
    alert: &Uuid,
    channel: &Uuid,
    last: i64,
) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    // A newer message that was made meanwhile was going to tell all of this again. It waits until this is noted.
    let query = "UPDATE alert_messages SET first_event = $3::bigint + 1, waits_since = at
         WHERE alert_id = $1 AND channel_id = $2 AND state = 'waiting' AND first_event <= $3 AND last_event > $3";
    client.execute(query, &[alert, channel, &last]).await?;
    let query = "UPDATE alert_messages SET state = 'delivered', reason = NULL, sent_until = NULL WHERE id = $1";
    client.execute(query, &[&id]).await?;
    Ok(())
}

async fn refused(
    app: &App,
    id: Uuid,
    channel: Uuid,
    attempts: i32,
    refusal: &Refusal,
) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let asked = refusal.pause.map(|pause| pause.min(LONGEST_PAUSE));
    if let Some(pause) = asked {
        let query =
            "UPDATE channels SET paused_until = now() + $2::bigint * interval '1 ms' WHERE id = $1";
        client.execute(query, &[&channel, &ms(pause)]).await?;
    }
    let pause = (!refusal.is_final)
        .then(|| pause_after(attempts, chance()))
        .flatten()
        .map(|pause| ms(pause.max(asked.unwrap_or_default())));
    // One that was replaced meanwhile stays replaced. The newer one finds out by itself.
    let query = "UPDATE alert_messages SET sent_until = NULL, reason = $2,
             next_at = now() + coalesce($3::bigint, 0) * interval '1 ms',
             state = CASE WHEN state = 'waiting' AND $3::bigint IS NULL THEN 'failed' ELSE state END
         WHERE id = $1";
    client
        .execute(query, &[&id, &refusal.reason, &pause])
        .await?;
    if pause.is_none() {
        warn!(message = %id, reason = refusal.reason, "a message of an alert didn't arrive");
    }
    Ok(())
}

/// Gives up a message that can't be sent at all.
async fn settle(app: &App, id: Uuid, reason: &str) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query =
        "UPDATE alert_messages SET state = 'failed', reason = $2, sent_until = NULL WHERE id = $1";
    client.execute(query, &[&id, &reason]).await?;
    Ok(())
}

/// Gives up what waits for channels that a rule doesn't tell any more.
pub async fn give_up(
    transaction: &Transaction<'_>,
    alert: Uuid,
    rule: &Rule,
) -> Result<(), tokio_postgres::Error> {
    let kept: &[Uuid] = if rule.is_enabled {
        &rule.channel_ids
    } else {
        &[]
    };
    let query = "UPDATE alert_messages SET state = 'failed', reason = 'the alert was changed'
         WHERE alert_id = $1 AND state = 'waiting' AND channel_id <> ALL($2)";
    transaction.execute(query, &[&alert, &kept]).await?;
    Ok(())
}

/// How long to wait after so many attempts, or nothing if that was the last. `chance` is from 0 to 1. With it, the
/// messages that failed together don't all come back at the same moment.
fn pause_after(attempts: i32, chance: f64) -> Option<Duration> {
    let index = usize::try_from(attempts).unwrap_or(0).saturating_sub(1);
    let pause = PAUSES.get(index)?;
    Some(shorter(pause.mul_f64(0.75 + chance / 2.0)))
}

/// For tests, which can't wait for minutes. A program that is built for use doesn't have it.
fn shorter(pause: Duration) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(first) = std::env::var("TEST_PAUSE_MS")
        .ok()
        .and_then(|ms| ms.parse::<f64>().ok())
    {
        return pause.mul_f64(first / PAUSES[0].as_secs_f64() / 1000.0);
    }
    pause
}

fn chance() -> f64 {
    let mut bytes = [0; 4];
    // Without random numbers, the pauses are only less spread out.
    let _ = getrandom::fill(&mut bytes);
    f64::from(u32::from_le_bytes(bytes)) / f64::from(u32::MAX)
}

fn ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_grow_and_end() {
        let seconds =
            |attempts, chance| pause_after(attempts, chance).map(|pause| pause.as_secs_f64());
        assert_eq!(seconds(1, 0.0), Some(7.5));
        assert_eq!(seconds(1, 1.0), Some(12.5));
        // Even the longest pause is shorter than the shortest one after it.
        for attempts in 1..4 {
            assert!(seconds(attempts, 1.0) < seconds(attempts + 1, 0.0));
        }
        assert_eq!(seconds(5, 0.5), None);
        let all: f64 = (1..5).filter_map(|attempts| seconds(attempts, 1.0)).sum();
        assert!(all < GIVEN_UP_AFTER.as_secs_f64(), "{all}");
        for _ in 0..100 {
            assert!((0.0..=1.0).contains(&chance()));
        }
    }

    #[test]
    fn nobody_takes_the_places_of_others() {
        let mut busy = Busy::default();
        let (ada, bola) = (Uuid::new_v4(), Uuid::new_v4());
        let (dead, good) = (Uuid::new_v4(), Uuid::new_v4());
        for _ in 0..TO_A_CHANNEL {
            assert_eq!(busy.begin(dead, ada, 100), Ok(()));
        }
        assert_eq!(busy.begin(dead, ada, 100), Err(Full::Channel));
        assert_eq!(busy.begin(good, ada, 100), Ok(()));
        // One account has a limit in bytes, whatever channels it has.
        let large = OF_AN_ACCOUNT - 300;
        assert_eq!(
            busy.begin(Uuid::new_v4(), ada, large + 1),
            Err(Full::Account)
        );
        assert_eq!(busy.begin(Uuid::new_v4(), ada, large), Ok(()));
        assert_eq!(busy.begin(Uuid::new_v4(), bola, large), Ok(()));
        busy.end(dead, ada, 100);
        assert_eq!(busy.begin(dead, ada, 100), Ok(()));
        // And so do all of them together.
        let mut others = 0;
        while busy.begin(Uuid::new_v4(), Uuid::new_v4(), OF_AN_ACCOUNT) == Ok(()) {
            others += 1;
        }
        assert_eq!(others, 6);
        let mut busy = Busy::default();
        for _ in 0..AT_ONCE {
            assert_eq!(busy.begin(Uuid::new_v4(), Uuid::new_v4(), 1), Ok(()));
        }
        assert_eq!(busy.begin(good, ada, 1), Err(Full::All));
    }

    #[test]
    fn nothing_stays_of_what_was_sent() {
        let mut busy = Busy::default();
        let (channel, owner) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(busy.begin(channel, owner, 5), Ok(()));
        assert_eq!(busy.begin(channel, owner, 7), Ok(()));
        busy.end(channel, owner, 5);
        busy.end(channel, owner, 7);
        assert!(busy.channels.is_empty() && busy.owners.is_empty());
        assert_eq!((busy.bytes, busy.count), (0, 0));
        busy.is_ending = true;
        assert_eq!(busy.begin(channel, owner, 1), Err(Full::All));
    }
}
