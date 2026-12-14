//! Counts the requests to a shop with two servers, and shows how many each page got per second.
//!
//! This needs a running server. `examples/README.md` in the repository says how to run it, and what it prints.

use std::{ops::RangeInclusive, time::SystemTime};

use anyhow::Context;
use nova_client::{Aggregation, Client, Function, Operation, Options, Point, Selector, SeriesKey};
use tokio::task::JoinSet;

const SECOND: i64 = 1_000;
const MINUTE: i64 = 60 * SECOND;
const SERVERS: [&str; 2] = ["shop-01", "shop-02"];
/// Each page, and how many requests per second one server gets for it.
const PAGES: [(&str, u32); 2] = [("/cart", 5), ("/search", 40)];

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let address = std::env::args().nth(1);
    let mut options = Options::new(address.as_deref().unwrap_or("127.0.0.1:7422"))
        // Each series has only one source, so writing a point twice is harmless.
        .repeat_writes(true);
    if let Ok(password) = std::env::var("NOVA_PASSWORD") {
        options = options.password(password);
    }
    let client = options.connect().await.context("is the server running?")?;

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    let end = i64::try_from(now.as_millis())? / MINUTE * MINUTE;
    let start = end - 10 * MINUTE;

    let requests: Selector = "example.requests".parse()?;
    client.set_retention(&requests, "30d".parse()?).await?;

    // All servers write at the same time. Clones of a client share its connections.
    let mut servers = JoinSet::new();
    for server in SERVERS {
        servers.spawn(run_server(client.clone(), server, start));
    }
    while let Some(result) = servers.join_next().await {
        result??;
    }

    println!("Requests per second in each minute:");
    print_rates(&client, &requests, start..=end - 1, "page").await?;
    print_rates(&client, &requests, start..=end - 1, "server").await?;
    client.close().await;
    Ok(())
}

/// Counts the requests of ten minutes, and writes the totals every ten seconds.
async fn run_server(client: Client, server: &str, start: i64) -> anyhow::Result<()> {
    let mut writer = client.writer();
    for (page, per_second) in PAGES {
        let series: SeriesKey =
            format!(r#"example.requests{{page="{page}",server="{server}"}}"#).parse()?;
        let mut total = 0;
        for (step, timestamp) in (0..60).zip((start..).step_by(10_000)) {
            // This server gets a new version after five and a half minutes, and starts to count from zero.
            if server == "shop-02" && step == 33 {
                total = 0;
            }
            // After seven minutes, a sale starts.
            let sale = if step > 42 { 3 } else { 1 };
            total += 10 * per_second * sale;
            writer
                .write(&series, Point::new(timestamp, total.into()))
                .await?;
        }
    }
    // Only now is it certain that everything is stored.
    writer.flush().await?;
    Ok(())
}

/// Adds up the rates of all series with the same value of a label.
///
/// A rate is the increase of a counter. Nova notices when one starts from zero again.
async fn print_rates(
    client: &Client,
    requests: &Selector,
    timestamps: RangeInclusive<i64>,
    label: &str,
) -> anyhow::Result<()> {
    let rates = Operation::Aggregate(Aggregation {
        function: Function::Rate,
        bucket_width: Some(MINUTE),
        group_by: Some(vec![label.to_owned()]),
    });
    for series in client.query(requests, timestamps, rates).await? {
        let rates = series
            .points
            .iter()
            .map(|point| format!("{:4.0}", point.value));
        let name = series.key.labels.get(label).unwrap_or_default();
        println!("{name:8}{}", rates.collect::<String>());
    }
    Ok(())
}
