//! Tells the owner on Discord what happens in Bachs: new customers and subscribers, payments and failed
//! payments, cancellations, refunds, payouts, and a low balance.
//!
//! The Discord webhook comes from `DISCORD_BILLING_WEBHOOK`. Bachs sends an event again until it is answered, so
//! each one is noted in `billing_news` and told once. Telling happens in the background: Bachs never waits for
//! Discord, and an event is answered the same whether Discord took it or not.

use std::{sync::Arc, time::Duration};

use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use crate::{App, channels::iso, config::Billing, time};

const TIMEOUT: Duration = Duration::from_secs(10);
const KEPT_DAYS: i32 = 30;

const GREEN: u32 = 0x0030_a46c;
const RED: u32 = 0x00e5_484d;
const AMBER: u32 = 0x00f0_b245;
const BLUE: u32 = 0x003d_4bd1;
const GREY: u32 = 0x0080_8895;

/// Tells Discord about an event, once, if there is a Discord webhook.
pub fn tell(app: &Arc<App>, id: &str, kind: &str, data: &Value) {
    let Some(billing) = app.config.billing.as_ref() else {
        return;
    };
    if billing.discord.is_none() {
        return;
    }
    let app = Arc::clone(app);
    let (id, kind, data) = (id.to_owned(), kind.to_owned(), data.clone());
    tokio::spawn(async move {
        if let Err(error) = send(&app, &id, &kind, &data).await {
            warn!(
                event = id,
                kind,
                error = format!("{error:#}"),
                "a billing event wasn't told on Discord"
            );
        }
    });
}

async fn send(app: &App, id: &str, kind: &str, data: &Value) -> anyhow::Result<()> {
    let Some(billing) = app.config.billing.as_ref() else {
        return Ok(());
    };
    let Some(url) = billing.discord.as_ref() else {
        return Ok(());
    };
    let client = app.postgres.get().await?;
    let is_new = client
        .execute(
            "INSERT INTO billing_news (id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&id],
        )
        .await?;
    if is_new == 0 {
        return Ok(());
    }
    client
        .execute(
            "DELETE FROM billing_news WHERE told_at < now() - make_interval(days => $1)",
            &[&KEPT_DAYS],
        )
        .await?;
    // Who it is in the console, for subscriptions that the console made.
    let login = match data["metadata"]["user_id"]
        .as_str()
        .and_then(|id| id.parse::<Uuid>().ok())
    {
        Some(user) => client
            .query_opt("SELECT login FROM users WHERE id = $1", &[&user])
            .await?
            .map(|row| row.get::<_, String>(0)),
        None => None,
    };
    drop(client);
    let body = message(billing, kind, data, login.as_deref());
    let answer = app
        .http
        .post(url.as_str())
        .timeout(TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = answer.status();
    if !status.is_success() {
        // Told again when Bachs sends it again.
        let client = app.postgres.get().await?;
        client
            .execute("DELETE FROM billing_news WHERE id = $1", &[&id])
            .await?;
        anyhow::bail!("Discord answered {status}");
    }
    Ok(())
}

/// A Discord message with one embed.
fn message(billing: &Billing, kind: &str, data: &Value, login: Option<&str>) -> Value {
    let news = news(billing, kind, data, login);
    let mut footer = format!("Bachs · {kind}");
    if billing.is_sandbox {
        footer.push_str(" · sandbox");
    }
    let fields: Vec<Value> = news
        .fields
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| json!({ "name": name, "value": value, "inline": true }))
        .collect();
    let mut embed = json!({
        "title": news.title,
        "color": news.color,
        "fields": fields,
        "footer": { "text": footer },
        "timestamp": iso(time::now()),
    });
    // Discord refuses an empty description.
    if !news.text.is_empty() {
        embed["description"] = Value::String(news.text);
    }
    json!({
        "username": "Nova billing",
        "embeds": [embed],
        "allowed_mentions": { "parse": [] },
    })
}

struct News {
    title: String,
    text: String,
    color: u32,
    fields: Vec<(&'static str, String)>,
}

fn news(billing: &Billing, kind: &str, data: &Value, login: Option<&str>) -> News {
    let text = |path: &[&str]| {
        let mut value = data;
        for key in path {
            value = &value[*key];
        }
        match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        }
    };
    let currency = text(&["currency"]);
    let money_of = |key: &str| money(&text(&[key]), &currency);
    let person = |customer: &[&str]| {
        let mut path = customer.to_vec();
        path.push("name");
        let name = text(&path);
        path.pop();
        path.push("email");
        let email = text(&path);
        let mut who = match (name.is_empty(), email.is_empty()) {
            (false, false) => format!("{name} ({email})"),
            (true, false) => email,
            (false, true) => name,
            (true, true) => String::new(),
        };
        if let Some(login) = login {
            if !who.is_empty() {
                who.push_str(" · ");
            }
            who.push_str(&format!("GitHub {login}"));
        }
        who
    };
    let plan = || {
        let product = text(&["product_id"]);
        if product == billing.monthly {
            "Pro, monthly".to_owned()
        } else if billing.yearly.as_deref() == Some(product.as_str()) {
            "Pro, yearly".to_owned()
        } else {
            product
        }
    };
    let news = |title: &str, text: String, color: u32, fields: Vec<(&'static str, String)>| News {
        title: title.to_owned(),
        text,
        color,
        fields,
    };

    match kind {
        "customer.subscription.created" => news(
            "🎉 New Pro subscriber",
            String::new(),
            GREEN,
            vec![
                ("Customer", person(&["customer"])),
                ("Plan", plan()),
                ("Price", money_of("amount")),
                ("Status", text(&["status"])),
            ],
        ),
        "customer.subscription.updated" => {
            let status = text(&["status"]);
            let (title, color) = if data["cancel_at_period_end"].as_bool() == Some(true) {
                ("⏳ A subscription will end", AMBER)
            } else if matches!(status.as_str(), "past_due" | "unpaid") {
                ("⚠️ A subscription isn't paid", RED)
            } else {
                ("🔄 A subscription changed", BLUE)
            };
            let ends = if data["cancel_at_period_end"].as_bool() == Some(true) {
                day(&text(&["current_period_end"]))
            } else {
                String::new()
            };
            news(
                title,
                String::new(),
                color,
                vec![
                    ("Customer", person(&["customer"])),
                    ("Plan", plan()),
                    ("Status", status),
                    ("Ends", ends),
                ],
            )
        }
        "customer.subscription.deleted" => news(
            "👋 A subscription ended",
            String::new(),
            GREY,
            vec![
                ("Customer", person(&["customer"])),
                ("Plan", plan()),
                ("Price", money_of("amount")),
            ],
        ),
        "invoice.paid" => news(
            &format!("💰 Paid: {}", money_of("amount_paid")),
            String::new(),
            GREEN,
            vec![
                ("Customer", person(&["customer"])),
                ("Invoice", text(&["invoice_id"])),
            ],
        ),
        "invoice.payment_failed" => news(
            &format!("❌ A payment failed: {}", money_of("amount_remaining")),
            "Bachs tries again. Nothing to do yet, unless it keeps failing.".to_owned(),
            RED,
            vec![
                ("Customer", person(&["customer"])),
                ("Attempt", text(&["attempt_count"])),
                ("Next attempt", day(&text(&["next_payment_attempt"]))),
            ],
        ),
        "invoice.created" => news(
            &format!("🧾 Invoice: {}", money_of("total")),
            String::new(),
            GREY,
            vec![
                ("Customer", person(&["customer"])),
                ("Status", text(&["status"])),
            ],
        ),
        "customer.created" => news(
            "👤 New customer",
            String::new(),
            BLUE,
            vec![
                ("Customer", person(&[])),
                ("Country", text(&["billing_address", "country"])),
            ],
        ),
        "customer.updated" => news(
            "👤 A customer changed",
            String::new(),
            GREY,
            vec![("Customer", person(&[]))],
        ),
        "payout.created" => news(
            &format!("🏦 Payout started: {}", money_of("net_from_amount")),
            text(&["narration"]),
            BLUE,
            vec![
                ("Fee", money_of("withdrawal_fee")),
                (
                    "Arrives as",
                    money(&text(&["to_amount"]), &text(&["to_currency"])),
                ),
                ("Status", text(&["status"])),
            ],
        ),
        "payout.paid" => news(
            &format!(
                "✅ Payout arrived: {}",
                money(&text(&["to_amount"]), &text(&["to_currency"]))
            ),
            text(&["narration"]),
            GREEN,
            vec![
                ("Sent", money_of("net_from_amount")),
                ("Fee", money_of("withdrawal_fee")),
            ],
        ),
        // Refunds carry no currency: they are in the payment's own.
        "refund.created" => news(
            &format!(
                "↩️ Refund requested: {}",
                money(&text(&["requested_amount"]), "")
            ),
            text(&["reason"]),
            AMBER,
            vec![
                ("Refund", text(&["refund_id"])),
                ("Fee paid by", text(&["fee_bearer"])),
            ],
        ),
        "refund.paid" => news(
            &format!("↩️ Refunded: {}", money(&text(&["refunded_amount"]), "")),
            text(&["reason"]),
            GREY,
            vec![("Refund", text(&["refund_id"]))],
        ),
        "refund.failed" => news(
            &format!(
                "❌ A refund failed: {}",
                money(&text(&["requested_amount"]), "")
            ),
            "Nothing was returned to the customer.".to_owned(),
            RED,
            vec![("Refund", text(&["refund_id"]))],
        ),
        "balance_alert.triggered" => news(
            &format!("⚠️ Balance is low: {}", money_of("available_balance")),
            format!("Below the alert at {}.", money_of("threshold")),
            AMBER,
            Vec::new(),
        ),
        "account.updated" => {
            let missing: Vec<&str> = data["outstanding"]
                .as_array()
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            news(
                "🏢 The Bachs account changed",
                if missing.is_empty() {
                    String::new()
                } else {
                    format!("Still needed: {}", missing.join(", "))
                },
                GREY,
                Vec::new(),
            )
        }
        _ => news(&format!("📬 {kind}"), String::new(), GREY, Vec::new()),
    }
}

/// An amount as Bachs writes it, a decimal, with its currency.
fn money(amount: &str, currency: &str) -> String {
    if amount.is_empty() {
        return String::new();
    }
    match currency {
        "USD" => format!("${amount}"),
        "" => amount.to_owned(),
        currency => format!("{amount} {currency}"),
    }
}

/// The day of a time as Bachs writes it, such as 2026-12-15T16:00:00Z.
fn day(time: &str) -> String {
    time.get(..10).unwrap_or(time).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn billing() -> Billing {
        Billing {
            url: "https://sandbox-api.bachs.io".parse().unwrap(),
            key: String::new(),
            webhook_secret: String::new(),
            monthly: "prod_month".to_owned(),
            yearly: Some("prod_year".to_owned()),
            discord: None,
            is_sandbox: true,
        }
    }

    #[test]
    fn subscribers_are_told_with_their_plan_and_price() {
        let data = json!({
            "customer": { "email": "jane@example.com", "name": "Jane Doe" },
            "product_id": "prod_year", "amount": "48.00", "currency": "USD", "status": "active",
        });
        let body = message(
            &billing(),
            "customer.subscription.created",
            &data,
            Some("jane"),
        );
        let embed = &body["embeds"][0];
        assert_eq!(embed["title"], "🎉 New Pro subscriber");
        assert_eq!(
            embed["fields"][0]["value"],
            "Jane Doe (jane@example.com) · GitHub jane"
        );
        assert_eq!(embed["fields"][1]["value"], "Pro, yearly");
        assert_eq!(embed["fields"][2]["value"], "$48.00");
        assert!(
            embed["footer"]["text"]
                .as_str()
                .unwrap()
                .ends_with("sandbox")
        );
    }

    #[test]
    fn money_keeps_what_bachs_wrote() {
        assert_eq!(money("4.80", "USD"), "$4.80");
        assert_eq!(money("40000.00", "NGN"), "40000.00 NGN");
        assert_eq!(money("1.5", ""), "1.5");
        assert_eq!(money("", "USD"), "");
        let data =
            json!({ "currency": "NGN", "available_balance": "40000.00", "threshold": "50000.00" });
        let body = message(&billing(), "balance_alert.triggered", &data, None);
        assert_eq!(
            body["embeds"][0]["title"],
            "⚠️ Balance is low: 40000.00 NGN"
        );
        // Empty fields are left out, as Discord refuses them.
        let body = message(&billing(), "customer.updated", &json!({}), None);
        assert_eq!(body["embeds"][0]["fields"], json!([]));
    }
}
