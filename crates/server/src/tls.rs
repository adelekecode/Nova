//! Encrypted connections.

use std::{
    fmt,
    io::{self, ErrorKind},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError, RwLock},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, anyhow, bail, ensure};
use rustls::{
    CertificateError, RootCertStore, ServerConfig,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    crypto::{CryptoProvider, aws_lc_rs},
    pki_types::{
        CertificateDer, PrivateKeyDer, ServerName, UnixTime,
        pem::{self, PemObject},
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::TcpStream,
    sync::watch,
    time::timeout_at,
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tracing::warn;

use crate::{
    LOGIN_TIMEOUT, Language, Services, TLS_FIRST_BYTE, commands::Refusal, connection, http,
    slots::Slot, status,
};

/// Most encrypted bytes of one connection that wait to be sent, besides the answers that are counted elsewhere.
const MAX_UNSENT_BYTES: usize = 16 * 1024;
const REPORT_INTERVAL: Duration = Duration::from_secs(60);

/// The certificate of the server with its key, which is needed for encrypted connections.
///
/// All copies of this change together when there is a new one.
#[derive(Clone, Debug)]
pub struct Certificate(Arc<RwLock<Current>>);

#[derive(Clone)]
struct Current {
    nova: TlsAcceptor,
    http: TlsAcceptor,
    /// Since when and until when clients accept it, in seconds since 1970. It can be unknown.
    valid: (Option<u64>, Option<u64>),
}

impl fmt::Debug for Current {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Current")
            .field("valid", &self.valid)
            .finish_non_exhaustive()
    }
}

impl Certificate {
    /// Reads a certificate with its chain, and its key. Both are PEM files.
    ///
    /// # Errors
    ///
    /// Returns an error that names the setting if one of the files can't be used, or if they don't belong together. It
    /// never shows anything from the file with the key.
    pub fn read(chain_file: &Path, key_file: &Path) -> anyhow::Result<Self> {
        let chain = read_chain(chain_file)
            .with_context(|| format!("tls_cert_file can't be used: {}", chain_file.display()))?;
        let key = PrivateKeyDer::from_pem_file(key_file)
            .map_err(|error| explain(error, "no private key without a passphrase"))
            .with_context(|| format!("tls_key_file can't be used: {}", key_file.display()))?;

        let provider = Arc::new(aws_lc_rs::default_provider());
        let valid = validity(&chain, &provider).with_context(|| {
            let path = chain_file.display();
            format!("tls_cert_file can't be used: {path}: the certificate can't be read")
        })?;
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .map_err(|error| match error {
                rustls::Error::InconsistentKeys(_) => {
                    anyhow!(
                        "the key in tls_key_file doesn't belong to the certificate in tls_cert_file"
                    )
                }
                error => anyhow::Error::new(error).context("the key in tls_key_file can't be used"),
            })?;
        let nova = TlsAcceptor::from(Arc::new(config.clone()));
        // Otherwise, some clients would expect another version of HTTP.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self(Arc::new(RwLock::new(Current {
            nova,
            http: TlsAcceptor::from(Arc::new(config)),
            valid,
        }))))
    }

    fn current(&self) -> Current {
        let current = self.0.read().unwrap_or_else(PoisonError::into_inner);
        current.clone()
    }

    /// Uses another one from now on. Connections that exist keep the one that they began with.
    pub fn replace(&self, other: &Self) {
        let other = other.current();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = other;
    }

    /// Says what is wrong if clients don't accept this at the moment, or soon won't.
    #[must_use]
    pub fn problem(&self) -> Option<String> {
        const SOON: u64 = 14 * DAY;
        const DAY: u64 = 24 * 60 * 60;
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = now.unwrap_or_default().as_secs();
        match self.current().valid {
            (Some(from), _) if from > now => Some(
                "the certificate isn't valid yet, so clients refuse it. Check the clock of this machine"
                    .to_owned(),
            ),
            (_, Some(until)) if until < now => {
                let days = (now - until) / DAY;
                Some(format!(
                    "the certificate expired {days} days ago, so clients refuse it"
                ))
            }
            (_, Some(until)) if until < now + SOON => {
                let days = (until - now) / DAY;
                Some(format!("the certificate expires in {days} days"))
            }
            _ => None,
        }
    }

    /// Returns until when clients accept this, in seconds since 1970, if that is known.
    #[must_use]
    pub fn valid_until(&self) -> Option<u64> {
        self.current().valid.1
    }
}

fn read_chain(file: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_file_iter(file)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|error| explain(error, "no certificate"))?;
    ensure!(!chain.is_empty(), "there is no certificate in it");
    Ok(chain)
}

/// Says why something can't be read. The error of the library can have a part of the file in it.
fn explain(error: pem::Error, what: &str) -> anyhow::Error {
    match error {
        pem::Error::Io(error) => error.into(),
        pem::Error::NoItemsFound => anyhow!("there is {what} in it"),
        _ => anyhow!("it is not a valid PEM file"),
    }
}

/// Returns since when and until when a certificate is valid, in seconds since 1970.
///
/// Nothing else in the library shows this, but whoever checks a certificate at another time is told. It looks at the
/// time before it looks at who issued the certificate, so the answer is the same for all.
fn validity(
    chain: &[CertificateDer<'static>],
    provider: &Arc<CryptoProvider>,
) -> anyhow::Result<(Option<u64>, Option<u64>)> {
    let Some(certificate) = chain.first() else {
        bail!("there is none");
    };
    let mut roots = RootCertStore::empty();
    roots.add(certificate.clone())?;
    let roots = Arc::new(roots);
    let verifier =
        WebPkiServerVerifier::builder_with_provider(roots, Arc::clone(provider)).build()?;
    let name = ServerName::try_from("localhost")?;
    let error_at = |seconds| {
        let time = UnixTime::since_unix_epoch(Duration::from_secs(seconds));
        let result = verifier.verify_server_cert(certificate, &[], &name, &[], time);
        result.err()
    };
    let from = match error_at(0) {
        Some(rustls::Error::InvalidCertificate(CertificateError::NotValidYetContext {
            not_before,
            ..
        })) => Some(not_before.as_secs()),
        _ => None,
    };
    // After the year 9999, which is the last that a certificate can have.
    let until = match error_at(300_000_000_000) {
        Some(rustls::Error::InvalidCertificate(CertificateError::ExpiredContext {
            not_after,
            ..
        })) => Some(not_after.as_secs()),
        _ => None,
    };
    Ok((from, until))
}

/// Remembers when a client was last reported that couldn't be understood, so that the log doesn't fill up.
#[derive(Debug, Default)]
pub struct Failures(Mutex<(Option<tokio::time::Instant>, u64)>);

impl Failures {
    fn report(&self, slot: &Slot, reason: &dyn fmt::Display) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, count) = &mut *state;
        *count += 1;
        if last.is_none_or(|last| last.elapsed() >= REPORT_INTERVAL) {
            warn!(origin = %slot.origin(), %reason, failures = *count, "a connection can't be encrypted");
            *last = Some(tokio::time::Instant::now());
            *count = 0;
        }
    }
}

/// Agrees with a client on how to encrypt a connection. Returns `None` if that fails, or if the connection has to end
/// before.
///
/// Until then, it is like a connection that has to log in. It takes the same places, and there is as much time for both
/// together.
pub async fn accept(
    stream: TcpStream,
    certificate: &Certificate,
    language: Language,
    services: &Services,
    slot: &Slot,
    mut shutdown: watch::Receiver<bool>,
) -> Option<Encrypted> {
    let handshake = shake_hands(stream, certificate, language);
    let result = tokio::select! {
        result = timeout_at(slot.accepted() + LOGIN_TIMEOUT, handshake) => {
            result.unwrap_or_else(|elapsed| Err(elapsed.into()))
        }
        () = slot.evicted() => return None,
        _ = shutdown.wait_for(|stop| *stop) => return None,
    };
    match result {
        Ok(stream) => stream,
        Err(error) => {
            let monitor = &services.monitor;
            monitor.metrics.count_connection_error("TLS_FAILED");
            monitor.metrics.tls_failures.report(slot, &error);
            None
        }
    }
}

/// Does that however long it takes. Returns `None` if the client leaves before it sends anything.
pub async fn shake_hands(
    mut stream: TcpStream,
    certificate: &Certificate,
    language: Language,
) -> io::Result<Option<Encrypted>> {
    let mut first = [0];
    if stream.peek(&mut first).await? == 0 {
        return Ok(None);
    }
    if first[0] != TLS_FIRST_BYTE {
        refuse(&mut stream, first[0], language).await?;
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "the client doesn't encrypt anything",
        ));
    }
    let Current { nova, http, .. } = certificate.current();
    let acceptor = match language {
        Language::Nova => nova,
        Language::Http | Language::Status => http,
    };
    let limit = |connection: &mut rustls::ServerConnection| {
        connection.set_buffer_limit(Some(MAX_UNSENT_BYTES));
    };
    let stream = acceptor.accept_with(stream, limit).await?;
    Ok(Some(Encrypted(stream)))
}

/// Tells a client in its own language that it has to encrypt the connection.
async fn refuse(stream: &mut TcpStream, first: u8, language: Language) -> io::Result<()> {
    let refusal = Refusal::new(
        "TLS_NEEDED",
        "connections to this address have to be encrypted. Turn on TLS in the client, or use another address",
    );
    let answer = match language {
        Language::Nova => connection::refuse_unencrypted(&refusal, first),
        Language::Http => http::refuse_unencrypted(&refusal),
        Language::Status => status::refuse_unencrypted(&refusal),
    };
    stream.write_all(answer.as_bytes()).await?;
    // The request was never read, so the system may take the answer back if this doesn't wait a moment.
    stream.shutdown().await?;
    let mut rest = [0; 1024];
    while stream.try_read(&mut rest).is_ok_and(|length| length > 0) {}
    Ok(())
}

/// An encrypted connection.
pub struct Encrypted(TlsStream<TcpStream>);

impl AsyncRead for Encrypted {
    /// Some clients leave without saying so. That is the same as with a connection that isn't encrypted: a request that
    /// has not arrived completely isn't carried out.
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match Pin::new(&mut self.0).poll_read(context, buffer) {
            Poll::Ready(Err(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                Poll::Ready(Ok(()))
            }
            result => result,
        }
    }
}

impl AsyncWrite for Encrypted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(context, bytes)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(context)
    }
}
