//! The connection to Postgres, and its tables.

use std::{path::Path, sync::Arc};

use anyhow::Context;
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject},
};
use tokio_postgres_rustls::MakeRustlsConnect;

/// Every change of the tables, in order. Never change one that was released, only add to the end.
const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/0001_start.sql"),
    include_str!("../migrations/0002_assistant.sql"),
    include_str!("../migrations/0003_dashboards.sql"),
    include_str!("../migrations/0004_billing.sql"),
    include_str!("../migrations/0005_alerts.sql"),
    include_str!("../migrations/0006_billing_news.sql"),
    include_str!("../migrations/0007_long_series.sql"),
    include_str!("../migrations/0008_restored.sql"),
    include_str!("../migrations/0009_activity.sql"),
    include_str!("../migrations/0010_admin.sql"),
    include_str!("../migrations/0011_good_backups.sql"),
    include_str!("../migrations/0012_faults.sql"),
    include_str!("../migrations/0013_assistant_requests.sql"),
    include_str!("../migrations/0014_alert_history.sql"),
    include_str!("../migrations/0015_billing_customers.sql"),
    include_str!("../migrations/0016_each_subscription.sql"),
    include_str!("../migrations/0017_known_backups.sql"),
    include_str!("../migrations/0018_newer_backups.sql"),
];
/// Any number, as long as every console uses the same.
const MIGRATION_LOCK: i64 = 0x6e6f_7661;

/// Encrypted whenever Postgres can, which it must if `DATABASE_URL` ends in `?sslmode=require`. That matters once the
/// console and Postgres are in different places, as everything between them crosses the internet.
pub async fn connect(url: &str, ca_file: Option<&Path>) -> anyhow::Result<Pool> {
    let config = url
        .parse()
        .context("DATABASE_URL is not a Postgres address")?;
    let tls = MakeRustlsConnect::new(tls(ca_file)?);
    let recycling_method = RecyclingMethod::Fast;
    let manager = Manager::from_config(config, tls, ManagerConfig { recycling_method });
    let pool = Pool::builder(manager).max_size(10).build()?;
    migrate(&pool).await?;
    Ok(pool)
}

/// Postgres on Railway makes its own certificate, which nobody vouches for. So, as `psql` does with
/// `sslmode=require`, the connection is encrypted without asking whose certificate it is, unless a file names that.
fn tls(ca_file: Option<&Path>) -> anyhow::Result<ClientConfig> {
    // The same as the console's other HTTPS. Its replacement, aws-lc-rs, would add a large C build for a protection
    // against future quantum computers that the way to Postgres doesn't need yet.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?;
    let Some(file) = ca_file else {
        let verifier = Arc::new(AnyCertificate(provider));
        return Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth());
    };
    let mut roots = RootCertStore::empty();
    let read = || format!("can't read DATABASE_CA_FILE {}", file.display());
    for certificate in CertificateDer::pem_file_iter(file).with_context(read)? {
        roots.add(certificate.with_context(read)?)?;
    }
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

/// Accepts every certificate, but still checks that Postgres holds its key.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls12_signature(message, certificate, signed, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signed: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.0.signature_verification_algorithms;
        verify_tls13_signature(message, certificate, signed, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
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
