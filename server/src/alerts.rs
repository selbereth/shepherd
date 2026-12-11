//! Outbound notifications: ntfy, generic webhook, SMTP email.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lettre::message::{header::ContentType, Mailbox, Mailboxes};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};

use crate::config::Config;
use crate::db;

const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const SMTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Replaces real delivery: called with title, body, priority.
pub type SendFn = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

pub struct Alerter {
    cfg: Arc<Config>,
    /// When each (device, domain, verdict) alert was last sent.
    last_sent: Mutex<HashMap<(String, String, String), Instant>>,
    /// Ids of devices already reported as offline.
    offline: Mutex<HashSet<String>>,
    sender: Option<SendFn>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Alerter {
    pub fn new(cfg: Arc<Config>) -> Self {
        Alerter {
            cfg,
            last_sent: Mutex::default(),
            offline: Mutex::default(),
            sender: None,
        }
    }

    pub fn with_sender(cfg: Arc<Config>, sender: SendFn) -> Self {
        Alerter {
            sender: Some(sender),
            ..Alerter::new(cfg)
        }
    }

    pub fn configured(&self) -> Vec<&'static str> {
        let c = &self.cfg;
        [
            ("ntfy", !c.ntfy_url.is_empty()),
            ("webhook", !c.webhook_url.is_empty()),
            ("email", !c.smtp_host.is_empty() && !c.email_to.is_empty()),
        ]
        .into_iter()
        .filter_map(|(name, on)| on.then_some(name))
        .collect()
    }

    /// Send to every configured channel; one failing channel doesn't stop the others.
    pub fn send(&self, title: &str, body: &str, priority: &str) {
        if let Some(sender) = &self.sender {
            sender(title, body, priority);
            return;
        }
        for name in self.configured() {
            let result = match name {
                "ntfy" => self.ntfy(title, body, priority),
                "webhook" => self.webhook(title, body, priority),
                _ => self.email(title, body),
            };
            if let Err(e) = result {
                tracing::error!("alert via {name} failed: {e:#}");
            }
        }
    }

    fn ntfy(&self, title: &str, body: &str, priority: &str) -> anyhow::Result<()> {
        let ascii: String = title
            .chars()
            .map(|c| if c.is_ascii() { c } else { '?' })
            .collect();
        let mut request = http_post(&self.cfg.ntfy_url)
            // What Python's urllib sends when no type is given.
            .set("Content-Type", "application/x-www-form-urlencoded")
            .set("Title", &ascii)
            .set("Priority", priority)
            .set("Tags", "shepherd");
        if !self.cfg.ntfy_token.is_empty() {
            request = request.set("Authorization", &format!("Bearer {}", self.cfg.ntfy_token));
        }
        request.send_bytes(body.as_bytes())?.into_string()?;
        Ok(())
    }

    fn webhook(&self, title: &str, body: &str, priority: &str) -> anyhow::Result<()> {
        let text = format!("{title}\n{body}");
        let payload = serde_json::json!({
            "title": title, "body": body, "priority": priority, "text": text, "content": text,
        });
        http_post(&self.cfg.webhook_url)
            .set("Content-Type", "application/json")
            .send_bytes(payload.to_string().as_bytes())?
            .into_string()?;
        Ok(())
    }

    fn email(&self, title: &str, body: &str) -> anyhow::Result<()> {
        let c = &self.cfg;
        let from = if c.smtp_from.is_empty() {
            &c.smtp_user
        } else {
            &c.smtp_from
        };
        let mut message = Message::builder()
            .from(from.parse::<Mailbox>()?)
            .subject(title)
            .header(ContentType::TEXT_PLAIN);
        for to in c.email_to.parse::<Mailboxes>()? {
            message = message.to(to);
        }
        let message = message.body(format!("{body}\n"))?;
        let mut smtp = SmtpTransport::starttls_relay(&c.smtp_host)?
            .port(c.smtp_port)
            .timeout(Some(SMTP_TIMEOUT));
        if !c.smtp_user.is_empty() {
            smtp = smtp.credentials(Credentials::new(c.smtp_user.clone(), c.smtp_pass.clone()));
        }
        smtp.build().send(&message)?;
        Ok(())
    }

    pub fn should_alert(&self, verdict: &str) -> bool {
        verdict == "block" || (verdict == "warn" && self.cfg.alert_on == "warn")
    }

    pub fn notify_event(
        &self,
        device_name: &str,
        url: &str,
        domain: &str,
        verdict: &str,
        score: i64,
        reasons: &[String],
    ) {
        let key = (
            device_name.to_string(),
            domain.to_string(),
            verdict.to_string(),
        );
        {
            let mut last_sent = lock(&self.last_sent);
            let t = Instant::now();
            if let Some(last) = last_sent.get(&key) {
                if t.duration_since(*last).as_secs_f64() < self.cfg.alert_cooldown as f64 {
                    return;
                }
            }
            last_sent.insert(key, t);
        }
        let blocked = verdict == "block";
        let label = if blocked { "Blocked" } else { "Suspicious" };
        let mut details = reasons.join("; ");
        if details.is_empty() {
            details = "no details".to_string();
        }
        self.send(
            &format!("{label}: {domain} on {device_name}"),
            &format!("{url}\nScore {score}. {details}"),
            if blocked { "high" } else { "default" },
        );
    }

    /// Alert once when a device stops checking in, and once when it returns.
    pub fn check_offline(&self) -> anyhow::Result<()> {
        let minutes = self.cfg.offline_minutes;
        if minutes <= 0 {
            return Ok(());
        }
        let cutoff = db::now() - minutes as f64 * 60.0;
        let rows: Vec<(String, String, f64)> = db::open(&self.cfg)?
            .prepare("SELECT id, name, last_seen FROM devices WHERE last_seen IS NOT NULL")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, name, last_seen) in rows {
            let stale = last_seen < cutoff;
            // The lock is released before sending.
            let changed = if stale {
                lock(&self.offline).insert(id)
            } else {
                lock(&self.offline).remove(&id)
            };
            if !changed {
                continue;
            }
            if stale {
                self.send(
                    &format!("{name} stopped checking in"),
                    &format!(
                        "No contact for over {minutes} minutes. The device may be off, \
                         offline, or the extension was disabled or removed."
                    ),
                    "high",
                );
            } else {
                self.send(
                    &format!("{name} is back online"),
                    "The device is checking in again.",
                    "default",
                );
            }
        }
        Ok(())
    }

    /// Drop the offline state of a deleted device.
    pub fn forget(&self, device_id: &str) {
        lock(&self.offline).remove(device_id);
    }
}

fn http_post(url: &str) -> ureq::Request {
    ureq::AgentBuilder::new()
        .timeout_connect(HTTP_TIMEOUT)
        .timeout_read(HTTP_TIMEOUT)
        .timeout_write(HTTP_TIMEOUT)
        .try_proxy_from_env(true)
        .user_agent("shepherd")
        .build()
        .post(url)
}
