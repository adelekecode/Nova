//! Settings, from the environment or from the file `.env`.

use std::{env, net::SocketAddr, path::PathBuf};

use anyhow::{Context, bail};
use url::Url;

pub struct Config {
    pub listen: SocketAddr,
    /// The address of the website, which passes `/api` and `/auth` on to this server. So this is where people
    /// are when they sign in, and it decides whether cookies need HTTPS.
    pub web_url: Url,
    pub database_url: String,
    /// `None` until the keys are set. Everything but signing in works without them.
    pub github: Option<GithubKeys>,
    pub github_url: Url,
    pub github_api_url: Url,
    pub nova_server: PathBuf,
    pub data_dir: PathBuf,
}

pub struct GithubKeys {
    pub client_id: String,
    pub client_secret: String,
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let github = match (setting("GITHUB_CLIENT_ID"), setting("GITHUB_CLIENT_SECRET")) {
            (Some(client_id), Some(client_secret)) => Some(GithubKeys {
                client_id,
                client_secret,
            }),
            (None, None) => None,
            _ => bail!("set both GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET, or neither"),
        };
        // Hosts such as Railway choose a port, and reach the server from outside its container.
        let listen = match setting("PORT") {
            Some(port) => format!("0.0.0.0:{port}"),
            None => or("LISTEN", "127.0.0.1:4401"),
        };
        let web_url: Url = or("WEB_URL", "http://localhost:4400")
            .parse()
            .context("WEB_URL is not an address")?;
        let is_local = matches!(web_url.host_str(), Some("localhost" | "127.0.0.1"));
        if web_url.scheme() != "https" && !is_local {
            bail!("WEB_URL needs https, because people sign in there");
        }
        Ok(Self {
            listen: listen.parse().context("LISTEN or PORT is not valid")?,
            web_url,
            database_url: setting("DATABASE_URL").context("DATABASE_URL is not set")?,
            github,
            github_url: or("GITHUB_URL", "https://github.com").parse()?,
            github_api_url: or("GITHUB_API_URL", "https://api.github.com").parse()?,
            nova_server: or("NOVA_SERVER", "../target/release/nova-server").into(),
            data_dir: or("DATA_DIR", "data").into(),
        })
    }

    pub fn is_https(&self) -> bool {
        self.web_url.scheme() == "https"
    }

    /// The address of the website without a slash at the end, as browsers send it in `Origin`.
    pub fn web_origin(&self) -> String {
        self.web_url.origin().ascii_serialization()
    }
}

/// Reads a setting. An empty one counts as missing.
fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn or(name: &str, default: &str) -> String {
    setting(name).unwrap_or_else(|| default.to_owned())
}
