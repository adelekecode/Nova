//! The connection to Postgres, and its tables.

use anyhow::Context;
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio_postgres::NoTls;

/// Every change of the tables, in order. Never change one that was released, only add to the end.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_start.sql"),
    include_str!("../migrations/0002_assistant.sql"),
    include_str!("../migrations/0003_dashboards.sql"),
];
/// Any number, as long as every console uses the same.
const MIGRATION_LOCK: i64 = 0x6e6f_7661;

pub async fn connect(url: &str) -> anyhow::Result<Pool> {
    let config = url
        .parse()
        .context("DATABASE_URL is not a Postgres address")?;
    let recycling_method = RecyclingMethod::Fast;
    let manager = Manager::from_config(config, NoTls, ManagerConfig { recycling_method });
    let pool = Pool::builder(manager).max_size(10).build()?;
    migrate(&pool).await?;
    Ok(pool)
}

async fn migrate(pool: &Pool) -> anyhow::Result<()> {
    let mut client = pool.get().await.context("can't connect to Postgres")?;
    let transaction = client.transaction().await?;
    // Two consoles that start at once would otherwise both create the tables.
    transaction
        .execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])
        .await?;
    transaction
        .batch_execute("CREATE TABLE IF NOT EXISTS migrations (version int PRIMARY KEY)")
        .await?;
    let row = transaction
        .query_one("SELECT coalesce(max(version), 0) FROM migrations", &[])
        .await?;
    let done = usize::try_from(row.get::<_, i32>(0))?;
    for (index, migration) in MIGRATIONS.iter().enumerate().skip(done) {
        transaction.batch_execute(migration).await?;
        let version = i32::try_from(index + 1)?;
        transaction
            .execute("INSERT INTO migrations VALUES ($1)", &[&version])
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}
