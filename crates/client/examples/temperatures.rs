//! Writes made-up temperatures and reads them again. This needs a running server:
//!
//! ```bash
//! cargo run --release -p nova-server
//! cargo run --release -p nova-client --example temperatures
//! ```

use std::time::{Duration, SystemTime};

use anyhow::Context;
use nova_client::{
    Aggregation, Client, Function, LabelSet, MetricName, Operation, Options, Point, Selector,
    SeriesKey,
};

const MINUTE: i64 = 60_000;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let address = std::env::args().nth(1);
    let mut options = Options::new(address.as_deref().unwrap_or("127.0.0.1:7422"))
        .answer_timeout(Duration::from_secs(10))
        // Each point comes from one sensor, so writing it twice is harmless.
        .repeat_writes(true);
    if let Ok(password) = std::env::var("NOVA_PASSWORD") {
        options = options.password(password);
    }
    let client = options.connect().await.context("is the server running?")?;

    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    let end = i64::try_from(now.as_millis())?;
    // Averages are for whole minutes, so start with one.
    let start = (end / MINUTE - 10) * MINUTE;

    write(&client, start, end).await?;
    print_averages(&client, start, end).await?;
    client.close().await;
    Ok(())
}

/// Writes a point per second for each room.
async fn write(client: &Client, start: i64, end: i64) -> anyhow::Result<()> {
    let mut writer = client.writer();
    for (room, base) in [("kitchen", 22.0), ("cellar", 12.0)] {
        let labels = LabelSet::new([("room", room)])?;
        let series = SeriesKey::new(MetricName::new("temperature")?, labels);
        for (second, timestamp) in (0..).zip((start..end).step_by(1000)) {
            let value = base + (f64::from(second) / 60.0).sin();
            writer.write(&series, Point::new(timestamp, value)).await?;
        }
    }
    // Only now is it certain that everything is stored.
    writer.flush().await?;
    Ok(())
}

async fn print_averages(client: &Client, start: i64, end: i64) -> anyhow::Result<()> {
    let selector: Selector = "temperature".parse()?;
    let per_minute = Operation::Aggregate(Aggregation {
        function: Function::Avg,
        bucket_width: Some(MINUTE),
        group_by: None,
    });
    for series in client.query(&selector, start..=end, per_minute).await? {
        println!("{}", series.key);
        for Point { timestamp, value } in series.points {
            println!("  {:>3} min  {value:.1} °C", (timestamp - start) / MINUTE);
        }
    }
    Ok(())
}
