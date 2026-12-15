//! Takes the place of the module for encryption if this is built without it. Nobody can have a [`Certificate`] then, so
//! nothing else here is ever used.
#![allow(
    clippy::unused_async,
    reason = "these are called like those of the real module"
)]

use std::path::Path;

use tokio::{net::TcpStream, sync::watch};

use crate::{Language, Services, slots::Slot};

/// The certificate of the server with its key, which doesn't exist without encryption.
#[derive(Clone, Debug)]
pub enum Certificate {}

impl Certificate {
    /// Always fails.
    ///
    /// # Errors
    ///
    /// Returns an error that says what can be done.
    pub fn read(_chain_file: &Path, _key_file: &Path) -> anyhow::Result<Self> {
        anyhow::bail!(
            "tls_cert_file can't be used: this program was built without encryption. Use one that was built with the \
             feature `tls`"
        )
    }

    /// Never does anything.
    pub const fn replace(&self, _other: &Self) {
        match *self {}
    }

    /// Never has anything to say.
    #[must_use]
    pub const fn problem(&self) -> Option<String> {
        match *self {}
    }

    /// Never says anything.
    #[must_use]
    pub const fn valid_until(&self) -> Option<u64> {
        match *self {}
    }
}

pub async fn accept(
    _stream: TcpStream,
    certificate: &Certificate,
    _language: Language,
    _services: &Services,
    _slot: &Slot,
    _shutdown: watch::Receiver<bool>,
) -> Option<TcpStream> {
    match *certificate {}
}

pub async fn shake_hands(
    _stream: TcpStream,
    certificate: &Certificate,
    _language: Language,
) -> std::io::Result<Option<TcpStream>> {
    match *certificate {}
}
