//! Encrypted connections to a server.

use std::{
    io::{self, ErrorKind},
    path::Path,
    sync::Arc,
};

use rustls::{
    AlertDescription, CertificateError, ClientConfig, RootCertStore,
    crypto::aws_lc_rs,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};

/// How to encrypt connections, and which servers to trust. Give it to
/// [`Options::encryption`](crate::Options::encryption).
///
/// A client can't be told to trust every server. Anyone between both could answer in place of the right one then, and
/// read the password.
#[derive(Clone)]
pub struct Encryption(TlsConnector);

impl std::fmt::Debug for Encryption {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Encryption")
    }
}

impl Encryption {
    /// Trusts only servers with one of the certificates in a PEM file, or with one that was issued with them.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or has no certificate.
    pub fn trusting(file: impl AsRef<Path>) -> io::Result<Self> {
        let invalid = |reason: &str| io::Error::new(ErrorKind::InvalidInput, reason);
        let contents = std::fs::read(file)?;
        let mut roots = RootCertStore::empty();
        for certificate in CertificateDer::pem_slice_iter(&contents) {
            let certificate = certificate.map_err(|_| invalid("it is not a valid PEM file"))?;
            let added = roots.add(certificate);
            added.map_err(|_| invalid("a certificate in it can't be read"))?;
        }
        if roots.is_empty() {
            return Err(invalid("there is no certificate in it"));
        }
        Self::with_roots(roots)
    }

    /// Trusts the servers that other programs on this system trust too, so those with a certificate from a well-known
    /// issuer. On Linux, the variables `SSL_CERT_FILE` and `SSL_CERT_DIR` can say where the list is.
    ///
    /// The list is read once, which can take some tenths of a second. Keep the result.
    ///
    /// # Errors
    ///
    /// Returns an error if there is no list, or no certificate in it can be read.
    pub fn trusting_system() -> io::Result<Self> {
        let found = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        // These lists usually have some that are too old or unusual. Without them, fewer servers are trusted.
        let (usable, _) = roots.add_parsable_certificates(found.certs);
        if usable == 0 {
            let reason = match found.errors.first() {
                Some(error) => format!("the system has no list of certificates to trust: {error}"),
                None => "the system has no list of certificates to trust".to_owned(),
            };
            return Err(io::Error::new(ErrorKind::NotFound, reason));
        }
        Self::with_roots(roots)
    }

    /// Starts every connection without the sessions of earlier ones, so that each needs the whole handshake. That costs
    /// more, so it is only for measuring what resuming a session saves.
    #[must_use]
    pub fn without_resumption(&self) -> Self {
        let mut config = ClientConfig::clone(self.0.config());
        config.resumption = rustls::client::Resumption::disabled();
        Self(TlsConnector::from(Arc::new(config)))
    }

    fn with_roots(roots: RootCertStore) -> io::Result<Self> {
        let provider = Arc::new(aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self(TlsConnector::from(Arc::new(config))))
    }

    /// Encrypts a connection, after checking that the server at the other end is the one with this address.
    ///
    /// # Errors
    ///
    /// Returns an error of the kind [`ErrorKind::InvalidData`] if the server isn't trusted or doesn't encrypt anything,
    /// and other errors if the connection is lost.
    pub async fn connect(
        &self,
        address: &str,
        stream: TcpStream,
    ) -> io::Result<TlsStream<TcpStream>> {
        let host = address.rsplit_once(':').map_or(address, |(host, _)| host);
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(host.to_owned()).map_err(|_| {
            let reason = format!("no certificate can be for the name {host:?}");
            io::Error::new(ErrorKind::InvalidData, reason)
        })?;
        let connected = self.0.connect(name, stream).await;
        connected.map_err(|error| explain(error, host))
    }
}

/// Says what can be done if a server isn't trusted.
fn explain(error: io::Error, host: &str) -> io::Error {
    use CertificateError as Wrong;

    let Some(cause) = error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<rustls::Error>())
    else {
        return error;
    };
    let reason = match cause {
        rustls::Error::InvalidCertificate(
            Wrong::UnknownIssuer | Wrong::BadSignature | Wrong::Other(_),
        ) => "the certificate of the server isn't one that this client trusts".to_owned(),
        rustls::Error::InvalidCertificate(
            Wrong::NotValidForName | Wrong::NotValidForNameContext { .. },
        ) => format!("the certificate of the server is for another name than {host}"),
        rustls::Error::InvalidCertificate(Wrong::Expired | Wrong::ExpiredContext { .. }) => {
            "the certificate of the server has expired".to_owned()
        }
        rustls::Error::InvalidCertificate(
            Wrong::NotValidYet | Wrong::NotValidYetContext { .. },
        ) => "the certificate of the server isn't valid yet. Check the clock of this machine"
            .to_owned(),
        rustls::Error::InvalidMessage(_) => {
            "the server doesn't encrypt connections to this address".to_owned()
        }
        rustls::Error::AlertReceived(AlertDescription::ProtocolVersion) => {
            "the server only has other versions of TLS".to_owned()
        }
        cause => format!("the connection can't be encrypted: {cause}"),
    };
    io::Error::new(ErrorKind::InvalidData, reason)
}
