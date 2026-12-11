//! Pulls published domain lists into SQLite and keeps them fresh.
//!
//! Two lists, both hosts-format or one-domain-per-line URLs:
//!   adult  hard-blocked by the server (StevenBlack/hosts porn-only by default)
//!   ads    ads/trackers/malware, blocked in the browser with a "proceed anyway" page

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context};
use rusqlite::{params, Connection, TransactionBehavior};

use crate::config::Config;
use crate::db;

const MAX_BYTES: u64 = 60 * 1024 * 1024;
const MIN_DOMAINS: usize = 100;
const TIMEOUT: Duration = Duration::from_secs(60);
const SKIP: [&str; 7] = [
    "localhost",
    "localhost.localdomain",
    "local",
    "broadcasthost",
    "ip6-localhost",
    "ip6-loopback",
    "0.0.0.0",
];

#[derive(Clone, Copy)]
pub enum Kind {
    Adult,
    Ads,
}

impl Kind {
    pub const ALL: [Kind; 2] = [Kind::Adult, Kind::Ads];

    pub fn from_name(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == s)
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Adult => "adult",
            Kind::Ads => "ads",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Kind::Adult => "feed_domains",
            Kind::Ads => "ads_domains",
        }
    }

    /// Prefix of this feed's keys in the `meta` table.
    fn meta(self) -> &'static str {
        match self {
            Kind::Adult => "feed",
            Kind::Ads => "ads",
        }
    }
}

pub type Fetcher = Arc<dyn Fn(&str) -> anyhow::Result<String> + Send + Sync>;

pub fn download(url: &str) -> anyhow::Result<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(TIMEOUT)
        .timeout_read(TIMEOUT)
        .timeout_write(TIMEOUT)
        .try_proxy_from_env(true)
        .user_agent("shepherd")
        .build();
    let mut data = Vec::new();
    agent
        .get(url)
        .call()?
        .into_reader()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BYTES {
        bail!("feed too large");
    }
    // Drop invalid UTF-8 rather than replacing it.
    Ok(data.utf8_chunks().map(|c| c.valid()).collect())
}

pub fn url(cfg: &Config, kind: Kind) -> &str {
    match kind {
        Kind::Adult => &cfg.feed_url,
        Kind::Ads => &cfg.ads_feed_url,
    }
}

/// Python's idea of whitespace, which includes the ASCII separator controls.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The line breaks recognised by Python's `str.splitlines()`.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}'..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Accept hosts-format ('0.0.0.0 example.com') or bare-domain lines; ignore comments.
pub fn parse(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.split(is_line_break) {
        let line = line.split('#').next().unwrap_or("").to_lowercase();
        let parts: Vec<&str> = line.split(is_space).filter(|p| !p.is_empty()).collect();
        let dom = match parts[..] {
            [dom] | [_, dom] => dom,
            _ => continue,
        };
        let dom = dom.strip_prefix("*.").unwrap_or(dom);
        let dom = dom.strip_prefix("www.").unwrap_or(dom);
        if dom.contains('.') && !SKIP.contains(&dom) && !dom.contains(['/', ':']) {
            out.insert(dom.to_string());
        }
    }
    out
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta VALUES (?, ?)",
        params![key, value],
    )?;
    Ok(())
}

/// A timestamp written the way Python's `str(float)` writes it.
fn timestamp() -> String {
    format!("{:?}", db::now())
}

/// Change the ad-block version so extensions re-download (list refreshed or allowlist edited).
pub fn bump_rev(conn: &Connection) -> rusqlite::Result<()> {
    set_meta(conn, "adblock_rev", &timestamp())
}

/// Download and swap in a feed. A failed or empty download leaves the old list untouched.
pub fn refresh(cfg: &Config, kind: Kind, fetch: &Fetcher) -> anyhow::Result<usize> {
    let domains = parse(&fetch(url(cfg, kind))?);
    let count = domains.len();
    if count < MIN_DOMAINS {
        bail!("feed looks wrong: only {count} domains parsed");
    }
    let mut conn = db::open(cfg)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(&format!("DELETE FROM {}", kind.table()), [])?;
    {
        let mut insert = tx.prepare(&format!("INSERT INTO {} VALUES (?)", kind.table()))?;
        for domain in &domains {
            insert.execute([domain])?;
        }
    }
    let prefix = kind.meta();
    set_meta(&tx, &format!("{prefix}_updated"), &timestamp())?;
    set_meta(&tx, &format!("{prefix}_count"), &count.to_string())?;
    tx.execute(
        "DELETE FROM meta WHERE key = ?",
        [format!("{prefix}_error")],
    )?;
    if matches!(kind, Kind::Ads) {
        bump_rev(&tx)?;
    }
    tx.commit()?;
    tracing::info!("{} feed updated: {count} domains", kind.name());
    Ok(count)
}

#[derive(serde::Serialize)]
pub struct Status {
    pub enabled: bool,
    pub url: String,
    pub count: i64,
    pub updated: Option<f64>,
    pub error: Option<String>,
    pub every_days: f64,
}

pub fn status(cfg: &Config, kind: Kind) -> anyhow::Result<Status> {
    let conn = db::open(cfg)?;
    let prefix = kind.meta();
    let mut meta: HashMap<String, String> = conn
        .prepare("SELECT key, value FROM meta WHERE key LIKE ?")?
        .query_map([format!("{prefix}_%")], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let count = match meta.get(&format!("{prefix}_count")) {
        Some(v) => v.trim().parse().context("bad feed count in meta")?,
        None => 0,
    };
    let updated = match meta.get(&format!("{prefix}_updated")) {
        Some(v) => Some(v.trim().parse().context("bad feed time in meta")?),
        None => None,
    };
    let url = url(cfg, kind);
    Ok(Status {
        enabled: !url.is_empty(),
        url: url.to_string(),
        count,
        updated,
        error: meta.remove(&format!("{prefix}_error")),
        every_days: cfg.feed_days,
    })
}

pub fn is_stale(cfg: &Config, kind: Kind) -> anyhow::Result<bool> {
    if url(cfg, kind).is_empty() {
        return Ok(false);
    }
    Ok(status(cfg, kind)?
        .updated
        .is_none_or(|updated| db::now() - updated > cfg.feed_days * 86400.0))
}

pub fn record_error(cfg: &Config, kind: Kind, msg: &str) -> anyhow::Result<()> {
    let msg: String = msg.chars().take(300).collect();
    set_meta(&db::open(cfg)?, &format!("{}_error", kind.meta()), &msg)?;
    Ok(())
}
