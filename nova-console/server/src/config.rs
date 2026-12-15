//! Settings, from the environment or from the file `.env`.

use std::{env, net::SocketAddr, path::PathBuf};

use anyhow::{Context, bail};
use axum::http::{HeaderMap, StatusCode, header};
use url::Url;

use crate::error::{ApiError, ApiResult};

pub struct Config {
    pub listen: SocketAddr,
    /// The address of the website, which passes `/api` and `/auth` on to this server. So this is where people
    /// are when they sign in, and it decides whether cookies need HTTPS.
    pub web_url: Url,
    pub database_url: String,
    /// Checks whose certificate Postgres has. Without it, the connection is encrypted, as `sslmode=require` does.
    pub database_ca_file: Option<PathBuf>,
    /// `None` until the keys are set. Everything but signing in works without them.
    pub github: Option<GithubKeys>,
    pub github_url: Url,
    pub github_api_url: Url,
    /// `None` without a key. Then there is no assistant, and everything else works.
    pub claude: Option<Claude>,
    pub nova_server: PathBuf,
    pub data_dir: PathBuf,
    /// `None` without `BACKUP_URL`.
    pub backups: Option<crate::backup::Backups>,
    pub billing: Option<Billing>,
}

pub struct GithubKeys {
    pub client_id: String,
    pub client_secret: String,
}

/// How to reach Claude, who writes commands for the assistant.
pub struct Claude {
    pub key: String,
    pub url: Url,
    /// Of all people together, so that nobody can run up a large bill.
    pub questions_per_day: i64,
}

/// Payments through Bachs. Without it, everybody has Free and nothing can be bought.
pub struct Billing {
    pub url: Url,
    pub key: String,
    pub webhook_secret: String,
    /// The products of Pro, monthly and yearly.
    pub monthly: String,
    pub yearly: Option<String>,
    /// A Discord webhook that hears about customers, payments, refunds and payouts.
    pub discord: Option<Url>,
    pub is_sandbox: bool,
}

impl Billing {
    fn load() -> anyhow::Result<Option<Self>> {
        let (Some(key), Some(webhook_secret), Some(monthly)) = (
            setting("BACHS_API_KEY"),
            setting("BACHS_WEBHOOK_SECRET"),
            setting("BACHS_PRO_MONTHLY"),
        ) else {
            return Ok(None);
        };
        // A sandbox key only works in the sandbox, so the address follows from the key.
        let sandbox = key.starts_with("sk_sandbox_");
        let url = or(
            "BACHS_API_URL",
            if sandbox {
                "https://sandbox-api.bachs.io"
            } else {
                "https://api.bachs.io"
            },
        );
        Ok(Some(Self {
            url: url.parse().context("BACHS_API_URL is not an address")?,
            key: key.trim().to_owned(),
            webhook_secret: webhook_secret.trim().to_owned(),
            monthly: monthly.trim().to_owned(),
            yearly: setting("BACHS_PRO_YEARLY").map(|yearly| yearly.trim().to_owned()),
            discord: setting("DISCORD_BILLING_WEBHOOK")
                .map(|url| url.trim().parse::<Url>())
                .transpose()
                .context("DISCORD_BILLING_WEBHOOK is not an address")?,
            is_sandbox: sandbox,
        }))
    }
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
        let claude = match setting("ANTHROPIC_API_KEY") {
            Some(key) => Some(Claude {
                key: key.trim().to_owned(),
                url: or("ANTHROPIC_URL", "https://api.anthropic.com").parse()?,
                questions_per_day: or("ASSISTANT_QUESTIONS_PER_DAY", "300")
                    .parse()
                    .context("ASSISTANT_QUESTIONS_PER_DAY is not a number")?,
            }),
            None => None,
        };
        Ok(Self {
            listen: listen.parse().context("LISTEN or PORT is not valid")?,
            web_url,
            database_url: setting("DATABASE_URL").context("DATABASE_URL is not set")?,
            database_ca_file: setting("DATABASE_CA_FILE").map(PathBuf::from),
            github,
            github_url: or("GITHUB_URL", "https://github.com").parse()?,
            github_api_url: or("GITHUB_API_URL", "https://api.github.com").parse()?,
            claude,
            nova_server: or("NOVA_SERVER", "../target/release/nova-server").into(),
            data_dir: or("DATA_DIR", "data").into(),
            backups: crate::backup::Backups::load(setting)?,
            billing: Billing::load()?,
        })
    }

    pub fn is_https(&self) -> bool {
        self.web_url.scheme() == "https"
    }

    /// The address of the website without a slash at the end, as browsers send it in `Origin`.
    pub fn web_origin(&self) -> String {
        self.web_url.origin().ascii_serialization()
    }

    /// Refuses what another website asks for with somebody's cookie. Browsers always say where such a request
    /// comes from.
    pub fn check_origin(&self, headers: &HeaderMap) -> ApiResult<()> {
        let origin = headers.get(header::ORIGIN);
        if origin.is_some_and(|origin| origin.as_bytes() == self.web_origin().as_bytes()) {
            return Ok(());
        }
        let message = "This can only be done on the website. Programs use /v1 with an API key.";
        Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "WRONG_ORIGIN",
            message,
        ))
    }
}

/// Reads a setting. An empty one counts as missing.
fn setting(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn or(name: &str, default: &str) -> String {
    setting(name).unwrap_or_else(|| default.to_owned())
}
