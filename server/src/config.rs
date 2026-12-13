//! Settings from environment variables.

use std::path::PathBuf;
use std::str::FromStr;

use anyhow::anyhow;

pub const MAX_TEXT_CHARS: usize = 20000;
const MIN_MCP_TOKEN_CHARS: usize = 32;

const DEFAULT_FEED_URL: &str =
    "https://raw.githubusercontent.com/StevenBlack/hosts/master/alternates/porn-only/hosts";
const DEFAULT_ADS_FEED_URL: &str =
    "https://raw.githubusercontent.com/StevenBlack/hosts/master/hosts";

#[derive(Clone, Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub admin_key: String,
    /// Bearer token for the read-only MCP server at `/mcp`; empty turns it off.
    pub mcp_token: String,
    /// Score thresholds for page scanning.
    pub warn_score: i64,
    pub block_score: i64,
    /// Ban the whole domain automatically when a page reaches `block_score`.
    pub auto_ban: bool,
    /// How long a device-pairing window stays open.
    pub pairing_seconds: u64,
    /// Seed the ban list with well-known adult/gambling domains.
    pub builtin_blocklist: bool,
    /// Published adult-site list; empty disables it.
    pub feed_url: String,
    pub feed_days: f64,
    /// Ad/tracker/malware list; empty disables it.
    pub ads_feed_url: String,
    /// "block" = alert on blocks only, "warn" = warns and blocks.
    pub alert_on: String,
    /// Seconds before the same alert (device + domain + verdict) repeats.
    pub alert_cooldown: i64,
    /// Alert when a device is silent for this many minutes (0 disables).
    pub offline_minutes: i64,
    pub ntfy_url: String,
    pub ntfy_token: String,
    pub webhook_url: String,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_user: String,
    pub smtp_pass: String,
    pub smtp_from: String,
    pub email_to: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            data_dir: PathBuf::from("data"),
            admin_key: String::new(),
            mcp_token: String::new(),
            warn_score: 5,
            block_score: 10,
            auto_ban: false,
            pairing_seconds: 300,
            builtin_blocklist: true,
            feed_url: DEFAULT_FEED_URL.to_string(),
            feed_days: 7.0,
            ads_feed_url: DEFAULT_ADS_FEED_URL.to_string(),
            alert_on: "block".to_string(),
            alert_cooldown: 600,
            offline_minutes: 15,
            ntfy_url: String::new(),
            ntfy_token: String::new(),
            webhook_url: String::new(),
            smtp_host: String::new(),
            smtp_port: 587,
            smtp_user: String::new(),
            smtp_pass: String::new(),
            smtp_from: String::new(),
            email_to: String::new(),
        }
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

fn text(name: &str, default: String) -> String {
    var(name).unwrap_or(default)
}

fn number<T: FromStr>(name: &str, default: T) -> anyhow::Result<T> {
    match var(name) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| anyhow!("{name} is not a valid number: {v:?}")),
    }
}

fn flag(name: &str, default: bool) -> bool {
    var(name).map_or(default, |v| v.to_lowercase() == "true")
}

impl Config {
    pub fn from_env() -> anyhow::Result<Config> {
        let d = Config::default();
        Ok(Config {
            data_dir: var_path("SHEPHERD_DATA", d.data_dir),
            admin_key: text("SHEPHERD_ADMIN_KEY", d.admin_key),
            mcp_token: text("SHEPHERD_MCP_TOKEN", d.mcp_token),
            warn_score: number("SHEPHERD_WARN_SCORE", d.warn_score)?,
            block_score: number("SHEPHERD_BLOCK_SCORE", d.block_score)?,
            auto_ban: flag("SHEPHERD_AUTO_BAN", d.auto_ban),
            pairing_seconds: number("SHEPHERD_PAIRING_SECONDS", d.pairing_seconds)?,
            builtin_blocklist: flag("SHEPHERD_BUILTIN_BLOCKLIST", d.builtin_blocklist),
            feed_url: text("SHEPHERD_FEED_URL", d.feed_url),
            feed_days: number("SHEPHERD_FEED_DAYS", d.feed_days)?,
            ads_feed_url: text("SHEPHERD_ADS_FEED_URL", d.ads_feed_url),
            alert_on: text("SHEPHERD_ALERT_ON", d.alert_on),
            alert_cooldown: number("SHEPHERD_ALERT_COOLDOWN", d.alert_cooldown)?,
            offline_minutes: number("SHEPHERD_OFFLINE_MINUTES", d.offline_minutes)?,
            ntfy_url: text("SHEPHERD_NTFY_URL", d.ntfy_url),
            ntfy_token: text("SHEPHERD_NTFY_TOKEN", d.ntfy_token),
            webhook_url: text("SHEPHERD_WEBHOOK_URL", d.webhook_url),
            smtp_host: text("SHEPHERD_SMTP_HOST", d.smtp_host),
            smtp_port: number("SHEPHERD_SMTP_PORT", d.smtp_port)?,
            smtp_user: text("SHEPHERD_SMTP_USER", d.smtp_user),
            smtp_pass: text("SHEPHERD_SMTP_PASS", d.smtp_pass),
            smtp_from: text("SHEPHERD_SMTP_FROM", d.smtp_from),
            email_to: text("SHEPHERD_EMAIL_TO", d.email_to),
        })
    }

    /// Refuse a token that is easy to guess, or that would hand out the admin key.
    pub fn check_mcp_token(&self) -> anyhow::Result<()> {
        if self.mcp_token.is_empty() {
            return Ok(());
        }
        if self.mcp_token.chars().count() < MIN_MCP_TOKEN_CHARS {
            return Err(anyhow!(
                "SHEPHERD_MCP_TOKEN must be at least {MIN_MCP_TOKEN_CHARS} characters \
                 (try `openssl rand -hex 32`), or empty to turn /mcp off"
            ));
        }
        if self.mcp_token == self.admin_key {
            return Err(anyhow!(
                "SHEPHERD_MCP_TOKEN must not be the same as SHEPHERD_ADMIN_KEY"
            ));
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("shepherd.db")
    }
}

fn var_path(name: &str, default: PathBuf) -> PathBuf {
    std::env::var_os(name).map_or(default, PathBuf::from)
}
