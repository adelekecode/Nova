//! Takes the place of the module for HTTP if this is built without it. [`check_http`](crate::check_http) makes sure
//! that there is no address for it then, so nothing here is ever used.
#![allow(
    clippy::unused_async,
    reason = "these are called like those of the real module"
)]

use tokio::sync::watch;

use crate::{ServerLimits, Services, slots::Slot};

#[derive(Clone, Debug)]
pub struct Http;

impl Http {
    pub const fn new(_max_body_bytes: usize, _allow_any_host: bool, _waiting_bytes: usize) -> Self {
        Self
    }
}

pub async fn reject<T>(_stream: &mut T) -> anyhow::Result<()> {
    Ok(())
}

pub async fn serve<R, W>(
    _reader: R,
    _writer: W,
    _http: &Http,
    _services: &Services,
    _shutdown: watch::Receiver<bool>,
    _limits: ServerLimits,
    _slot: &Slot,
) -> anyhow::Result<()> {
    Ok(())
}

#[cfg(feature = "tls")]
pub const fn refuse_unencrypted(_refusal: &crate::commands::Refusal) -> String {
    String::new()
}
