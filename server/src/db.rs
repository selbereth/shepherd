//! SQLite storage. Same schema and file as the Python server.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rusqlite::{params, Connection, OptionalExtension};

use crate::blocklist;
use crate::config::Config;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS devices (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'browser',
    key TEXT NOT NULL UNIQUE,
    created_at REAL NOT NULL,
    last_seen REAL
);
CREATE TABLE IF NOT EXISTS banned_domains (
    domain TEXT PRIMARY KEY,
    reason TEXT,
    added_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS allow_domains (
    pattern TEXT PRIMARY KEY,
    added_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id TEXT NOT NULL,
    ts REAL NOT NULL,
    url TEXT NOT NULL,
    domain TEXT NOT NULL,
    title TEXT,
    score INTEGER NOT NULL,
    verdict TEXT NOT NULL,
    reasons TEXT
);
CREATE TABLE IF NOT EXISTS computers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    device_id TEXT NOT NULL,
    install_id TEXT NOT NULL,
    name TEXT,
    client_name TEXT,
    first_seen REAL NOT NULL,
    last_seen REAL NOT NULL,
    UNIQUE (device_id, install_id)
);
CREATE TABLE IF NOT EXISTS feed_domains (domain TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS ads_domains (domain TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS ads_allow (domain TEXT PRIMARY KEY, added_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
CREATE INDEX IF NOT EXISTS events_ts ON events(ts);
CREATE INDEX IF NOT EXISTS events_verdict ON events(verdict);
";

pub fn open(cfg: &Config) -> rusqlite::Result<Connection> {
    let conn = Connection::open(cfg.db_path())?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Create the data folder and schema, migrate old databases, seed the ban list.
pub fn init(cfg: &Config) -> anyhow::Result<()> {
    std::fs::create_dir_all(&cfg.data_dir)
        .with_context(|| format!("cannot create {}", cfg.data_dir.display()))?;
    let mut conn = open(cfg)?;
    conn.execute_batch(SCHEMA)?;
    let has_last_seen = conn
        .prepare("SELECT 1 FROM pragma_table_info('devices') WHERE name = 'last_seen'")?
        .exists([])?;
    if !has_last_seen {
        conn.execute("ALTER TABLE devices ADD COLUMN last_seen REAL", [])?;
    }
    let has_computer_id = conn
        .prepare("SELECT 1 FROM pragma_table_info('events') WHERE name = 'computer_id'")?
        .exists([])?;
    if !has_computer_id {
        conn.execute("ALTER TABLE events ADD COLUMN computer_id INTEGER", [])?;
    }
    if cfg.builtin_blocklist {
        seed_blocklist(&mut conn)?;
    }
    Ok(())
}

fn seed_blocklist(conn: &mut Connection) -> anyhow::Result<()> {
    let tx = conn.transaction()?;
    let seeded: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key = 'blocklist_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(v) = seeded {
        let v: i64 = v.trim().parse().context("bad blocklist_version in meta")?;
        if v >= blocklist::VERSION {
            return Ok(());
        }
    }
    {
        let mut insert =
            tx.prepare("INSERT OR IGNORE INTO banned_domains VALUES (?, 'builtin list', ?)")?;
        for domain in blocklist::domains() {
            insert.execute(params![domain, now()])?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO meta VALUES ('blocklist_version', ?)",
        [blocklist::VERSION.to_string()],
    )?;
    tx.commit()?;
    Ok(())
}

/// A yes/no setting changed in the dashboard, kept in the `meta` table as "true" or "false".
/// `None` if nobody has set it, in which case the environment's value is the default.
pub fn bool_setting(conn: &Connection, key: &str) -> rusqlite::Result<Option<bool>> {
    let v: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = ?", [key], |r| r.get(0))
        .optional()?;
    Ok(v.map(|v| v == "true"))
}

pub fn set_bool_setting(conn: &Connection, key: &str, value: bool) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO meta VALUES (?, ?)",
        params![key, value.to_string()],
    )?;
    Ok(())
}

/// Whether a blocked page bans its whole site: the dashboard's choice if there is one,
/// otherwise `SHEPHERD_AUTO_BAN`.
pub fn auto_ban(conn: &Connection, cfg: &Config) -> rusqlite::Result<bool> {
    Ok(bool_setting(conn, "auto_ban")?.unwrap_or(cfg.auto_ban))
}

/// Unix time in seconds.
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}
