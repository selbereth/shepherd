//! HTTP API tests. Each test has its own database; nothing touches the network.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use shepherd::alerts::{Alerter, SendFn};
use shepherd::api::{router, AppState};
use shepherd::config::Config;
use shepherd::db;
use shepherd::feeds::{self, Fetcher};
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN: (&str, &str) = ("X-Admin-Key", "test-admin");

/// (title, body, priority)
type Sent = Arc<Mutex<Vec<(String, String, String)>>>;

struct App {
    state: AppState,
    router: Router,
    sent: Sent,
    /// What the fake downloader returns.
    feed: Arc<Mutex<String>>,
    _dir: TempDir,
}

struct Device {
    id: String,
    key: String,
}

fn app() -> App {
    app_with(|_| {})
}

fn app_with(configure: impl FnOnce(&mut Config)) -> App {
    let dir = TempDir::new().unwrap();
    let mut cfg = Config {
        data_dir: dir.path().to_path_buf(),
        admin_key: ADMIN.1.to_string(),
        feed_url: String::new(),
        ads_feed_url: String::new(),
        ..Config::default()
    };
    configure(&mut cfg);
    db::init(&cfg).unwrap();
    let cfg = Arc::new(cfg);

    let sent: Sent = Arc::default();
    let record = sent.clone();
    let sender: SendFn = Arc::new(move |title: &str, body: &str, priority: &str| {
        record
            .lock()
            .unwrap()
            .push((title.into(), body.into(), priority.into()));
    });
    let feed: Arc<Mutex<String>> = Arc::default();
    let source = feed.clone();
    let fetch: Fetcher = Arc::new(move |_: &str| Ok(source.lock().unwrap().clone()));

    let state = AppState {
        alerts: Arc::new(Alerter::with_sender(cfg.clone(), sender)),
        cfg,
        fetch,
        pairing: Arc::default(),
    };
    App {
        router: router(state.clone()),
        state,
        sent,
        feed,
        _dir: dir,
    }
}

impl App {
    async fn request(
        &self,
        method: Method,
        uri: &str,
        header: Option<(&str, &str)>,
        body: Option<Value>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some((name, value)) = header {
            req = req.header(name, value);
        }
        let body = match body {
            Some(json) => {
                req = req.header("Content-Type", "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn admin_get(&self, uri: &str) -> Value {
        let (_, text) = self.request(Method::GET, uri, Some(ADMIN), None).await;
        serde_json::from_str(&text).unwrap()
    }

    async fn admin_post(&self, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (status, text) = self.request(Method::POST, uri, Some(ADMIN), body).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    async fn admin_delete(&self, uri: &str) {
        let (status, _) = self.request(Method::DELETE, uri, Some(ADMIN), None).await;
        assert_eq!(status, StatusCode::OK);
    }

    async fn add_device(&self, name: &str) -> Device {
        let (_, v) = self
            .admin_post("/admin/devices", Some(json!({ "name": name })))
            .await;
        Device {
            id: v["id"].as_str().unwrap().to_string(),
            key: v["key"].as_str().unwrap().to_string(),
        }
    }

    async fn device_get(&self, dev: &Device, uri: &str) -> Value {
        let header = Some(("X-Device-Key", dev.key.as_str()));
        let (_, text) = self.request(Method::GET, uri, header, None).await;
        serde_json::from_str(&text).unwrap()
    }

    async fn device_post(&self, dev: &Device, uri: &str, body: Value) -> Value {
        let header = Some(("X-Device-Key", dev.key.as_str()));
        let (_, text) = self.request(Method::POST, uri, header, Some(body)).await;
        serde_json::from_str(&text).unwrap()
    }

    async fn check(&self, dev: &Device, url: &str, text: &str) -> Value {
        self.device_post(dev, "/api/check", json!({ "url": url, "text": text }))
            .await
    }

    fn sent(&self) -> Vec<(String, String, String)> {
        self.sent.lock().unwrap().clone()
    }

    /// Alerts go out after the response: wait for `n` of them, then a little longer so that
    /// an unwanted extra one would show up too.
    async fn alerts_after_waiting_for(&self, n: usize) -> Vec<(String, String, String)> {
        for _ in 0..500 {
            if self.sent().len() >= n {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        self.sent()
    }

    fn sql(&self, sql: &str) {
        db::open(&self.state.cfg).unwrap().execute(sql, []).unwrap();
    }
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap()
}

fn contains(v: &Value, s: &str) -> bool {
    list(v).iter().any(|x| x == s)
}

fn hosts_file(domains: &[String]) -> String {
    domains
        .iter()
        .map(|d| format!("0.0.0.0 {d}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn test_requires_keys() {
    let app = app();
    let body = Some(json!({ "url": "https://a.com" }));
    let (status, _) = app.request(Method::POST, "/api/check", None, body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = app.request(Method::GET, "/admin/events", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_clean_page_allowed() {
    let app = app();
    let dev = app.add_device("t").await;
    let r = app
        .check(&dev, "https://example.com", "pasta recipes")
        .await;
    assert_eq!(r["verdict"], "allow");
}

#[tokio::test]
async fn test_bad_content_flagged() {
    let app = app();
    let dev = app.add_device("t").await;
    let r = app
        .check(&dev, "https://x.example", "nsfw porn hentai nude")
        .await;
    assert!(r["verdict"] == "warn" || r["verdict"] == "block");
    assert!(!list(&r["reasons"]).is_empty());
}

#[tokio::test]
async fn test_banned_domain_includes_subdomains() {
    let app = app();
    let dev = app.add_device("t").await;
    app.admin_post("/admin/banned", Some(json!({ "domain": "bad.test" })))
        .await;
    let r = app.check(&dev, "https://www.sub.bad.test/x", "").await;
    assert_eq!(r["verdict"], "block");
    let banned = app.device_get(&dev, "/api/banned").await;
    assert!(contains(&banned["domains"], "bad.test"));
    app.admin_delete("/admin/banned/bad.test").await;
    let r = app.check(&dev, "https://bad.test", "").await;
    assert_eq!(r["verdict"], "allow");
}

#[tokio::test]
async fn test_banned_route_blocks_only_that_part() {
    let app = app();
    let dev = app.add_device("kid").await;
    let (status, body) = app
        .request(
            Method::POST,
            "/admin/banned",
            Some(ADMIN),
            Some(json!({ "domain": "https://www.Example.com/Videos/" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"example.com/Videos\""), "{body}");
    assert_eq!(
        app.check(&dev, "https://example.com/Videos/1", "").await["verdict"],
        "block"
    );
    assert_eq!(
        app.check(&dev, "https://example.com/news", "").await["verdict"],
        "allow"
    );
    let (_, list) = app
        .request(Method::GET, "/api/banned", Some(("X-Device-Key", &dev.key)), None)
        .await;
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list["paths"], json!(["example.com/Videos"]));
    assert!(!list["domains"].to_string().contains("example.com/"));

    let (status, _) = app
        .request(Method::DELETE, "/admin/banned/example.com%2FVideos", Some(ADMIN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        app.check(&dev, "https://example.com/Videos/2", "").await["verdict"],
        "allow"
    );
}

#[tokio::test]
async fn test_bans_ignore_trailing_dot_and_case() {
    let app = app();
    let dev = app.add_device("kid").await;
    for entry in ["example.com/videos", "example.com/Videos", "blocked.test"] {
        let (status, _) = app
            .request(Method::POST, "/admin/banned", Some(ADMIN), Some(json!({ "domain": entry })))
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    for url in [
        "https://example.com/Videos",
        "https://example.com./videos",
        "https://www.example.com./VIDEOS/1",
        "https://blocked.test./",
    ] {
        assert_eq!(app.check(&dev, url, "").await["verdict"], "block", "{url}");
    }
    // One ban per address, whatever its case, and either spelling lifts it.
    let (status, _) = app
        .request(Method::DELETE, "/admin/banned/example.com%2FVIDEOS", Some(ADMIN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        app.check(&dev, "https://example.com/videos/2", "").await["verdict"],
        "allow"
    );
}

#[tokio::test]
async fn test_allow_list_unbans_in_whole_or_in_part() {
    let app = app();
    let dev = app.add_device("t").await;
    app.admin_post("/admin/banned", Some(json!({ "domain": "bad.test" })))
        .await;

    // A carve-out: one subdomain of a banned site.
    let (status, r) = app
        .admin_post("/admin/allowed", Some(json!({ "domain": "https://www.Kids.bad.test/x" })))
        .await;
    assert_eq!(status, StatusCode::OK, "{r}");
    assert_eq!(r["pattern"], "kids.bad.test");
    assert_eq!(app.check(&dev, "https://kids.bad.test/", "").await["verdict"], "allow");
    assert_eq!(app.check(&dev, "https://a.kids.bad.test/", "").await["verdict"], "allow");
    assert_eq!(app.check(&dev, "https://bad.test/", "").await["verdict"], "block");
    assert_eq!(app.check(&dev, "https://other.bad.test/", "").await["verdict"], "block");

    // Wildcard: subdomains only, not the apex.
    app.admin_post("/admin/allowed", Some(json!({ "domain": "*.bad.test" })))
        .await;
    assert_eq!(app.check(&dev, "https://other.bad.test/", "").await["verdict"], "allow");
    assert_eq!(app.check(&dev, "https://bad.test/", "").await["verdict"], "block");

    // The extension gets the patterns too.
    let banned = app.device_get(&dev, "/api/banned").await;
    assert!(contains(&banned["allow"], "*.bad.test"));
    let listed = app.admin_get("/admin/allowed").await;
    assert_eq!(list(&listed).len(), 2);

    // Allowed pages are not content-scored or auto-banned.
    let r = app.check(&dev, "https://x.bad.test", "nsfw porn hentai nude").await;
    assert_eq!(r["verdict"], "allow");

    // Banning something already allowed still saves the ban but says what wins.
    let (_, r) = app
        .admin_post("/admin/banned", Some(json!({ "domain": "kids.bad.test" })))
        .await;
    assert_eq!(r["allowed_by"], "*.bad.test");

    // Removing the entries restores the ban.
    app.admin_delete("/admin/allowed/*.bad.test").await;
    app.admin_delete("/admin/allowed/kids.bad.test").await;
    assert_eq!(app.check(&dev, "https://kids.bad.test/", "").await["verdict"], "block");
}

#[tokio::test]
async fn test_allow_list_beats_the_published_adult_list() {
    let app = app();
    let dev = app.add_device("t").await;
    app.admin_post("/admin/banned", Some(json!({ "domain": "bad.test" })))
        .await;
    let (status, _) = app
        .admin_post("/admin/allowed", Some(json!({ "domain": "*" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = app
        .admin_post("/admin/allowed", Some(json!({ "domain": "" })))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    app.admin_post("/admin/allowed", Some(json!({ "domain": "bad.*" })))
        .await;
    assert_eq!(app.check(&dev, "https://bad.test/", "").await["verdict"], "allow");
}

// ---- settings ----

impl App {
    async fn put_settings(&self, body: Value) -> (StatusCode, Value) {
        let (status, text) = self
            .request(Method::PUT, "/admin/settings", Some(ADMIN), Some(body))
            .await;
        (status, serde_json::from_str(&text).unwrap())
    }

    /// A page labelled adult by its own rating: scores as block.
    async fn check_adult(&self, dev: &Device, url: &str) -> Value {
        let body =
            json!({ "url": url, "text": "Sign in", "rating": "RTA-5042-1996-1400-1577-RTA" });
        self.device_post(dev, "/api/check", body).await
    }

    async fn is_auto_banned(&self, domain: &str) -> bool {
        let rows = self.admin_get("/admin/banned").await;
        rows.as_array()
            .unwrap()
            .iter()
            .any(|r| r["domain"] == domain && r["reason"].as_str().unwrap().starts_with("auto:"))
    }
}

#[tokio::test]
async fn test_settings_default_comes_from_the_environment() {
    let off = app().admin_get("/admin/settings").await;
    assert_eq!(off["auto_ban"], false);
    assert_eq!(off["auto_ban_default"], false);
    assert_eq!(off["auto_ban_source"], "environment");
    let on = app_with(|c| c.auto_ban = true)
        .admin_get("/admin/settings")
        .await;
    assert_eq!(on["auto_ban"], true);
    assert_eq!(on["auto_ban_default"], true);
    assert_eq!(on["auto_ban_source"], "environment");
}

#[tokio::test]
async fn test_settings_toggle_persists_and_overrides_the_environment() {
    let app = app();
    let (status, v) = app.put_settings(json!({ "auto_ban": true })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["auto_ban"], true);
    assert_eq!(v["auto_ban_source"], "database");
    let v = app.admin_get("/admin/settings").await;
    assert_eq!(v["auto_ban"], true);
    assert_eq!(v["auto_ban_default"], false);
    assert_eq!(v["auto_ban_source"], "database");
    app.put_settings(json!({ "auto_ban": false })).await;
    assert_eq!(app.admin_get("/admin/settings").await["auto_ban"], false);

    // The saved value beats the environment, and survives a fresh connection to the same data.
    let app = app_with(|c| c.auto_ban = true);
    app.put_settings(json!({ "auto_ban": false })).await;
    let v = app.admin_get("/admin/settings").await;
    assert_eq!(v["auto_ban"], false);
    assert_eq!(v["auto_ban_default"], true);
    assert_eq!(v["auto_ban_source"], "database");
    let conn = db::open(&app.state.cfg).unwrap();
    assert_eq!(db::bool_setting(&conn, "auto_ban").unwrap(), Some(false));
}

#[tokio::test]
async fn test_check_bans_automatically_only_when_the_setting_is_on() {
    let app = app();
    let dev = app.add_device("t").await;
    let r = app.check_adult(&dev, "https://off.example/a").await;
    assert_eq!(r["verdict"], "block");
    assert!(!app.is_auto_banned("off.example").await);

    app.put_settings(json!({ "auto_ban": true })).await;
    app.check_adult(&dev, "https://on.example/a").await;
    assert!(app.is_auto_banned("on.example").await);
    // A page that does not block bans nothing.
    app.check(&dev, "https://fine.example/", "hello").await;
    assert!(!app.is_auto_banned("fine.example").await);

    app.put_settings(json!({ "auto_ban": false })).await;
    app.check_adult(&dev, "https://off-again.example/a").await;
    assert!(!app.is_auto_banned("off-again.example").await);

    // The environment value is used until the dashboard sets one.
    let app = app_with(|c| c.auto_ban = true);
    let dev = app.add_device("t").await;
    app.check_adult(&dev, "https://env.example/a").await;
    assert!(app.is_auto_banned("env.example").await);
    app.put_settings(json!({ "auto_ban": false })).await;
    app.check_adult(&dev, "https://env2.example/a").await;
    assert!(!app.is_auto_banned("env2.example").await);
}

#[tokio::test]
async fn test_settings_need_the_admin_key_and_a_valid_body() {
    let app = app();
    let dev = app.add_device("t").await;
    let body = Some(json!({ "auto_ban": true }));
    let (status, _) = app
        .request(Method::GET, "/admin/settings", None, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = app
        .request(Method::PUT, "/admin/settings", None, body.clone())
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let key = ("X-Device-Key", dev.key.as_str());
    let (status, _) = app
        .request(Method::PUT, "/admin/settings", Some(key), body)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(app.admin_get("/admin/settings").await["auto_ban"], false);

    for bad in [
        json!({}),
        json!({ "auto_ban": "yes" }),
        json!({ "auto_ban": 1 }),
    ] {
        let (status, _) = app.put_settings(bad).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, _) = app
        .request(Method::PUT, "/admin/settings", Some(ADMIN), None)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = app
        .request(
            Method::POST,
            "/admin/settings",
            Some(ADMIN),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(app.admin_get("/admin/settings").await["auto_ban"], false);
}

// ---- alerts, heartbeat, dashboard endpoints ----

#[tokio::test]
async fn test_block_triggers_one_alert_with_cooldown() {
    let app = app();
    let dev = app.add_device("t").await;
    app.admin_post("/admin/banned", Some(json!({ "domain": "alert.test" })))
        .await;
    app.check(&dev, "https://alert.test/a", "").await;
    // same device+domain: suppressed by cooldown
    app.check(&dev, "https://alert.test/b", "").await;
    let sent = app.alerts_after_waiting_for(1).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].0.contains("alert.test"));
    assert_eq!(sent[0].2, "high");
}

#[tokio::test]
async fn test_warn_alerts_only_when_enabled() {
    let text = "nsfw porn hentai nude";

    let blocks_only = app_with(|c| c.alert_on = "block".into());
    let dev = blocks_only.add_device("t").await;
    let r = blocks_only.check(&dev, "https://w1.example", text).await;
    assert_eq!(r["verdict"], "warn");
    assert!(blocks_only.alerts_after_waiting_for(0).await.is_empty());

    let warns_too = app_with(|c| c.alert_on = "warn".into());
    let dev = warns_too.add_device("t").await;
    warns_too.check(&dev, "https://w2.example", text).await;
    assert_eq!(warns_too.alerts_after_waiting_for(1).await.len(), 1);
}

#[tokio::test]
async fn test_offline_and_back_online() {
    let app = app();
    let dev = app.add_device("laptop").await;
    app.device_get(&dev, "/api/banned").await; // heartbeat
    app.state.alerts.check_offline().unwrap();
    assert!(app.sent().is_empty());
    app.sql(&format!(
        "UPDATE devices SET last_seen = last_seen - 3600 WHERE id = '{}'",
        dev.id
    ));
    app.state.alerts.check_offline().unwrap();
    app.state.alerts.check_offline().unwrap(); // only one alert until it returns
    let titles: Vec<String> = app.sent().into_iter().map(|s| s.0).collect();
    assert_eq!(titles, ["laptop stopped checking in"]);
    app.device_get(&dev, "/api/banned").await;
    app.state.alerts.check_offline().unwrap();
    assert_eq!(app.sent().last().unwrap().0, "laptop is back online");
}

#[tokio::test]
async fn test_admin_lists_and_stats() {
    let app = app();
    let dev = app.add_device("t").await;
    let r = app.check(&dev, "https://pornhub.com/", "").await;
    assert_eq!(r["verdict"], "block");

    let devices = app.admin_get("/admin/devices").await;
    assert!(!list(&devices).is_empty());
    assert!(devices[0].get("key").is_none());
    assert!(list(&devices)
        .iter()
        .filter(|d| d["name"] == "t")
        .all(|d| d["last_seen"].as_f64().is_some_and(|t| t > 0.0)));
    assert!(app.admin_get("/admin/banned").await.is_array());
    let stats = app.admin_get("/admin/stats").await;
    for key in ["period", "top_domains", "alert_channels"] {
        assert!(stats.get(key).is_some(), "stats lacks {key}");
    }
    let events = app.admin_get("/admin/events?verdict=block").await;
    assert!(!list(&events).is_empty());
    assert!(events[0].get("device_name").is_some());
}

#[tokio::test]
async fn test_test_alert_requires_channel() {
    let app = app_with(|c| {
        c.ntfy_url = String::new();
        c.webhook_url = String::new();
        c.smtp_host = String::new();
    });
    let (status, _) = app.admin_post("/admin/alerts/test", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_dashboard_served() {
    let app = app();
    let (status, text) = app.request(Method::GET, "/", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("Shepherd"));
}

#[tokio::test]
async fn test_allowed_visits_are_logged() {
    let app = app();
    let dev = app.add_device("t").await;
    let page = json!({ "url": "https://example.org/", "title": "hi", "text": "hello" });
    let r = app.device_post(&dev, "/api/check", page).await;
    assert_eq!(r["verdict"], "allow");
    let events = app.admin_get("/admin/events?verdict=allow").await;
    assert!(list(&events).iter().any(|e| e["domain"] == "example.org"));
}

#[tokio::test]
async fn test_days_filter() {
    let app = app();
    let dev = app.add_device("t").await;
    app.check(&dev, "https://old.test/", "").await;
    app.sql("UPDATE events SET ts = ts - 10 * 86400 WHERE domain = 'old.test'");
    let recent = app.admin_get("/admin/events?days=7").await;
    assert!(list(&recent).iter().all(|e| e["domain"] != "old.test"));
    let all = app.admin_get("/admin/events").await;
    assert!(list(&all).iter().any(|e| e["domain"] == "old.test"));
    let stats = app.admin_get("/admin/stats?days=30").await;
    assert!(stats["period"]["allow"].as_i64().unwrap() >= 1);
}

#[tokio::test]
async fn test_known_bad_sites_are_banned_and_flagged() {
    let app = app();
    let dev = app.add_device("t").await;
    let banned = app.device_get(&dev, "/api/banned").await;
    assert!(contains(&banned["domains"], "pornhub.com"));
    let r = app
        .check(&dev, "https://www.some-new-porn-site.net/", "")
        .await;
    assert_eq!(r["verdict"], "block");
}

#[tokio::test]
async fn test_feed_parse_and_check() {
    let app = app_with(|c| c.feed_url = "http://x".into());
    let dev = app.add_device("t").await;

    let text = "# c\n127.0.0.1 localhost\n0.0.0.0 adult-feed-one.test\n0.0.0.0 www.adult-feed-two.test # x\nplain-three.test\n";
    let expected: BTreeSet<String> = [
        "adult-feed-one.test",
        "adult-feed-two.test",
        "plain-three.test",
    ]
    .map(String::from)
    .into();
    assert_eq!(feeds::parse(text), expected);

    let mut domains: Vec<String> = (0..150).map(|i| format!("feed{i}.test")).collect();
    domains.push("adult-feed-one.test".into());
    *app.feed.lock().unwrap() = hosts_file(&domains);
    let (_, status) = app.admin_post("/admin/feeds/adult/refresh", None).await;
    assert_eq!(status["count"], 151);
    let r = app
        .check(&dev, "https://cdn.adult-feed-one.test/page", "")
        .await;
    assert_eq!(r["verdict"], "block");
    assert_eq!(r["reasons"], json!(["on adult site list"]));

    *app.feed.lock().unwrap() = "0.0.0.0 only-one.test".into();
    let (status, _) = app.admin_post("/admin/feeds/adult/refresh", None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let r = app.check(&dev, "https://adult-feed-one.test", "").await;
    assert_eq!(r["verdict"], "block"); // old list kept
}

#[tokio::test]
async fn test_adblock_list_version_allowlist_and_proceed() {
    let app = app_with(|c| c.ads_feed_url = "http://x".into());
    let dev = app.add_device("t").await;

    let (status, _) = app.request(Method::GET, "/api/adblock", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let mut domains: Vec<String> = (0..150).map(|i| format!("ads{i}.test")).collect();
    domains.push("tracker.test".into());
    domains.push("cdn.keepme.test".into());
    *app.feed.lock().unwrap() = hosts_file(&domains);
    let (_, refreshed) = app.admin_post("/admin/feeds/ads/refresh", None).await;
    assert_eq!(refreshed["count"], 152);

    let first = app.device_get(&dev, "/api/adblock").await;
    assert!(contains(&first["domains"], "tracker.test"));
    assert!(contains(&first["domains"], "cdn.keepme.test"));
    // unchanged -> no list sent
    let version = first["version"].as_str().unwrap();
    let since = format!("/api/adblock?since={version}");
    assert!(app.device_get(&dev, &since).await["domains"].is_null());

    // allowlisting a parent domain removes it (and subdomains) and bumps the version
    app.admin_post(
        "/admin/adblock/allow",
        Some(json!({ "domain": "keepme.test" })),
    )
    .await;
    let second = app.device_get(&dev, &since).await;
    assert_ne!(second["version"], first["version"]);
    assert!(!contains(&second["domains"], "cdn.keepme.test"));
    assert!(contains(&second["domains"], "tracker.test"));

    // ads domains don't hard-block on the server
    let r = app.check(&dev, "https://tracker.test/", "").await;
    assert_eq!(r["verdict"], "allow");

    app.device_post(
        &dev,
        "/api/proceed",
        json!({ "url": "https://tracker.test/x" }),
    )
    .await;
    let events = app.admin_get("/admin/events?verdict=allow").await;
    assert!(list(&events)
        .iter()
        .any(|e| e["reasons"] == "proceeded past ad/tracker/malware block"));
}

#[tokio::test]
async fn test_content_scoring_signals() {
    let app = app();
    let dev = app.add_device("t").await;
    let post = |url: &'static str, title: &'static str, text: String, rating: &'static str| {
        let body = json!({ "url": url, "title": title, "text": text, "rating": rating });
        app.device_post(&dev, "/api/check", body)
    };

    // Self-labeled adult page with almost no text is still blocked.
    let r = post(
        "https://unlisted-site.example/",
        "Videos",
        "Sign in Categories".into(),
        "RTA-5042-1996-1400-1577-RTA",
    )
    .await;
    assert_eq!(r["verdict"], "block");
    assert!(r["reasons"][0].as_str().unwrap().contains("labeled adult"));

    // A page saturated with explicit terms blocks; a news article mentioning a few only warns.
    let saturated = "porn xxx hentai nsfw ".repeat(10);
    let r = post("https://unlisted-two.example/", "x", saturated, "").await;
    assert_eq!(r["verdict"], "block");
    let news = "State passes porn age-check law. Critics say the xxx rules are vague and the porn industry will resist. ";
    let r = post("https://news.example/a", "Law", news.into(), "").await;
    assert!(r["verdict"] == "warn" || r["verdict"] == "allow");
    let r = post(
        "https://news.example/b",
        "Recipes",
        "pasta ".repeat(200),
        "general",
    )
    .await;
    assert_eq!(r["verdict"], "allow");
}

#[tokio::test]
async fn test_repeat_checks_of_same_page_are_logged_once() {
    let app = app();
    let dev = app.add_device("t").await;
    let url = "https://spa.example/feed";
    let page = json!({ "url": url, "title": "feed", "text": "hello" });
    // an SPA re-reports the same page as content loads
    for _ in 0..3 {
        app.device_post(&dev, "/api/check", page.clone()).await;
    }
    let count = || async {
        let events = app.admin_get("/admin/events").await;
        list(&events).iter().filter(|e| e["url"] == url).count()
    };
    assert_eq!(count().await, 1);
    // A changed result for the same URL is still logged.
    let changed =
        json!({ "url": url, "title": "feed", "text": "porn porn xxx nsfw hentai nude erotic" });
    app.device_post(&dev, "/api/check", changed).await;
    assert_eq!(count().await, 2);
}

// ---- MCP ----

const MCP_TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn mcp_app() -> App {
    app_with(|c| c.mcp_token = MCP_TOKEN.into())
}

impl App {
    async fn mcp_raw(
        &self,
        method: Method,
        uri: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// An authorised JSON-RPC request.
    async fn rpc(&self, method: &str, params: Value) -> Value {
        let auth = format!("Bearer {MCP_TOKEN}");
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let (status, text) = self
            .mcp_raw(
                Method::POST,
                "/mcp",
                &[("Authorization", &auth)],
                &body.to_string(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    /// The data a successful tool call returned.
    async fn tool(&self, name: &str, args: Value) -> Value {
        let r = self
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        assert!(r["result"]["isError"].is_null(), "{r}");
        serde_json::from_str(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}

const PING: &str = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;

#[tokio::test]
async fn test_mcp_is_absent_without_a_token() {
    let app = app();
    for method in [Method::POST, Method::GET] {
        for uri in ["/mcp", "/mcp/"] {
            let auth = [("Authorization", "Bearer ")];
            let (status, _) = app.mcp_raw(method.clone(), uri, &auth, PING).await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}

#[tokio::test]
async fn test_mcp_requires_the_bearer_token() {
    let app = mcp_app();
    let wrong = format!("Bearer {}x", MCP_TOKEN);
    let basic = format!("Basic {MCP_TOKEN}");
    let in_url = format!("/mcp?token={MCP_TOKEN}&access_token={MCP_TOKEN}");
    let attempts: [(&str, Vec<(&str, &str)>); 7] = [
        ("/mcp", vec![]),
        ("/mcp", vec![("Authorization", wrong.as_str())]),
        ("/mcp", vec![("Authorization", basic.as_str())]),
        ("/mcp", vec![("Authorization", MCP_TOKEN)]),
        ("/mcp", vec![("Authorization", "Bearer test-admin")]),
        ("/mcp", vec![ADMIN]),
        (in_url.as_str(), vec![]),
    ];
    for (uri, headers) in attempts {
        let (status, _) = app.mcp_raw(Method::POST, uri, &headers, PING).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {headers:?}");
    }
    // The MCP token opens nothing else.
    let header = Some(("X-Admin-Key", MCP_TOKEN));
    let (status, _) = app
        .request(Method::GET, "/admin/events", header, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_mcp_transport() {
    let app = mcp_app();
    let auth = format!("Bearer {MCP_TOKEN}");
    let auth = ("Authorization", auth.as_str());

    let (status, _) = app.mcp_raw(Method::GET, "/mcp", &[auth], "").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let note = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    let (status, text) = app.mcp_raw(Method::POST, "/mcp", &[auth], note).await;
    assert_eq!((status, text.as_str()), (StatusCode::ACCEPTED, ""));

    for (origin, expected) in [
        ("https://claude.ai", StatusCode::OK),
        ("https://evil.example", StatusCode::FORBIDDEN),
        ("null", StatusCode::FORBIDDEN),
    ] {
        let headers = [auth, ("Origin", origin)];
        let (status, _) = app.mcp_raw(Method::POST, "/mcp", &headers, PING).await;
        assert_eq!(status, expected, "{origin}");
    }
    // A newer client's first attempt is refused so that it falls back to `initialize`.
    let headers = [auth, ("MCP-Protocol-Version", "2026-07-28")];
    let (status, _) = app.mcp_raw(Method::POST, "/mcp", &headers, PING).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, text) = app.mcp_raw(Method::POST, "/mcp", &[auth], "{oops").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(text.contains("-32700"));
    let (status, _) = app.mcp_raw(Method::POST, "/mcp", &[auth], "[]").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    assert_eq!(app.rpc("ping", json!({})).await["result"], json!({}));
    let r = app.rpc("resources/list", json!({})).await;
    assert_eq!(r["error"]["code"], -32601);
}

#[tokio::test]
async fn test_mcp_initialize_and_tools_list() {
    let app = mcp_app();
    for (asked, given) in [("2025-06-18", "2025-06-18"), ("1999-01-01", "2025-11-25")] {
        let r = app
            .rpc("initialize", json!({ "protocolVersion": asked }))
            .await;
        assert_eq!(r["result"]["protocolVersion"], given);
        assert_eq!(r["result"]["serverInfo"]["name"], "shepherd");
        assert!(r["result"]["capabilities"]["tools"].is_object());
    }
    let r = app.rpc("tools/list", json!({})).await;
    let tools = list(&r["result"]["tools"]);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "list_devices",
            "list_computers",
            "activity_summary",
            "list_events"
        ]
    );
    for t in tools {
        assert!(t["description"].as_str().unwrap().contains("untrusted"));
        assert_eq!(t["inputSchema"]["type"], "object");
        assert_eq!(t["annotations"]["readOnlyHint"], true);
    }
}

#[tokio::test]
async fn test_mcp_tools_report_activity_without_keys() {
    let app = mcp_app();
    let kid = app.add_device("Kid Laptop").await;
    let other = app.add_device("tablet").await;
    app.check(&kid, "https://example.com/a", "").await;
    app.check(&kid, "https://example.com/b", "").await;
    app.check(&kid, "https://pornhub.com/", "").await;
    app.check(&other, "https://other.test/", "").await;
    app.check(&kid, "https://old.test/", "").await;
    app.sql("UPDATE events SET ts = ts - 30 * 86400 WHERE domain = 'old.test'");
    app.sql(&format!(
        "UPDATE devices SET last_seen = last_seen - 3600 WHERE id = '{}'",
        other.id
    ));

    let devices = app.tool("list_devices", json!({})).await;
    assert_eq!(devices["devices"][0]["name"], "Kid Laptop");
    assert_eq!(devices["devices"][0]["status"], "online");
    assert_eq!(devices["devices"][1]["status"], "offline");
    let seen = devices["devices"][0]["last_seen"].as_str().unwrap();
    assert!(seen.len() == 20 && seen.ends_with('Z'), "{seen}");

    let summary = app.tool("activity_summary", json!({ "days": 7 })).await;
    assert_eq!(list(&summary["devices"]).len(), 2);
    let laptop = &summary["devices"][0];
    assert_eq!(
        laptop["pages"],
        json!({ "allowed": 2, "warned": 0, "blocked": 1 })
    );
    assert_eq!(
        laptop["top_domains_visited"],
        json!([{ "domain": "example.com", "count": 2 }])
    );
    assert_eq!(
        laptop["top_flagged_domains"],
        json!([{ "domain": "pornhub.com", "count": 1 }])
    );
    let one = app
        .tool("activity_summary", json!({ "device": "TABLET" }))
        .await;
    assert_eq!(list(&one["devices"]).len(), 1);
    assert_eq!(one["devices"][0]["device"], "tablet");

    let all = app.tool("list_events", json!({})).await;
    assert_eq!(list(&all["events"]).len(), 4); // the old one is outside 7 days
    assert_eq!(all["more_available"], false);
    let month = app.tool("list_events", json!({ "days": 60 })).await;
    assert_eq!(list(&month["events"]).len(), 5);
    let blocked = app
        .tool(
            "list_events",
            json!({ "device": "kid laptop", "verdict": "block" }),
        )
        .await;
    assert_eq!(list(&blocked["events"]).len(), 1);
    let event = &blocked["events"][0];
    assert_eq!(event["url"], "https://pornhub.com/");
    assert_eq!(event["device"], "Kid Laptop");
    assert!(!event["reasons"].as_str().unwrap().is_empty());
    assert!(event["time"].as_str().unwrap().ends_with('Z'));
    let capped = app.tool("list_events", json!({ "limit": 1 })).await;
    assert_eq!(list(&capped["events"]).len(), 1);
    assert_eq!(capped["more_available"], true);

    for answer in [devices, summary, one, month, blocked] {
        let text = answer.to_string();
        assert!(!text.contains(&kid.key) && !text.contains(&other.key));
    }

    // Mistakes come back as tool errors the model can read.
    for (name, args) in [
        ("list_events", json!({ "device": "nobody" })),
        ("list_events", json!({ "verdict": "bad" })),
        ("list_events", json!({ "limit": 0 })),
        ("activity_summary", json!({ "days": "week" })),
    ] {
        let r = app
            .rpc("tools/call", json!({ "name": name, "arguments": args }))
            .await;
        assert_eq!(r["result"]["isError"], true, "{r}");
    }
    let r = app
        .rpc("tools/call", json!({ "name": "delete_device" }))
        .await;
    assert_eq!(r["error"]["code"], -32602);
}

#[test]
fn test_mcp_token_rules() {
    let check = |token: &str, admin: &str| {
        Config {
            mcp_token: token.into(),
            admin_key: admin.into(),
            ..Config::default()
        }
        .check_mcp_token()
    };
    assert!(check("", "a").is_ok());
    assert!(check(MCP_TOKEN, "a").is_ok());
    assert!(check(&MCP_TOKEN[1..], "a").is_err());
    assert!(check(MCP_TOKEN, MCP_TOKEN).is_err());
}

// ---- pairing ----

impl App {
    async fn req(
        &self,
        method: Method,
        uri: &str,
        header: Option<(&str, &str)>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (status, text) = self.request(method, uri, header, body).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn open_pairing(&self, name: &str) -> Value {
        let (status, v) = self
            .admin_post("/admin/pairing", Some(json!({ "name": name })))
            .await;
        assert_eq!(status, StatusCode::OK);
        v
    }

    async fn pair_request(&self, label: &str) -> (StatusCode, Value) {
        self.req(
            Method::POST,
            "/api/pair",
            None,
            Some(json!({ "label": label })),
        )
        .await
    }

    async fn pair_status(&self, token: &str) -> (StatusCode, Value) {
        self.req(
            Method::GET,
            "/api/pair/status",
            Some(("X-Pair-Token", token)),
            None,
        )
        .await
    }
}

#[tokio::test]
async fn pairing_happy_path_delivers_the_key_once() {
    let app = app();
    let w = app.open_pairing("Maya's laptop").await;
    let code = w["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|c| c.is_ascii_digit()));
    assert_eq!(app.admin_get("/admin/pairing").await["state"], "waiting");

    let (status, r) = app.pair_request("Chrome on Windows").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(r["code"], code);
    let token = r["poll_token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 64);

    let seen = app.admin_get("/admin/pairing").await;
    assert_eq!(seen["state"], "requested");
    assert_eq!(seen["client_label"], "Chrome on Windows");
    assert_eq!(app.pair_status(&token).await.1["state"], "requested");

    let (status, acc) = app.admin_post("/admin/pairing/accept", None).await;
    assert_eq!(status, StatusCode::OK);
    let id = acc["id"].as_str().unwrap().to_string();

    // The admin side never sees the key.
    let (_, admin_text) = app
        .request(Method::GET, "/admin/pairing", Some(ADMIN), None)
        .await;
    assert!(!admin_text.contains("\"key\""));
    assert_eq!(app.admin_get("/admin/pairing").await["device_id"], id);
    let devices = app.admin_get("/admin/devices").await;
    assert_eq!(list(&devices).len(), 1);
    assert_eq!(devices[0]["name"], "Maya's laptop");
    assert!(!devices.to_string().contains("\"key\""));

    let (status, got) = app.pair_status(&token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["state"], "accepted");
    let key = got["key"].as_str().unwrap().to_string();
    let dev = Device { id, key };
    assert_eq!(
        app.check(&dev, "https://example.com/", "hello").await["verdict"],
        "allow"
    );

    // Once only; the window is gone.
    let (status, again) = app.pair_status(&token).await;
    assert!(status == StatusCode::NOT_FOUND || status == StatusCode::GONE);
    assert!(!again.to_string().contains(&dev.key));
    assert_eq!(app.admin_get("/admin/pairing").await["state"], "none");
}

#[tokio::test]
async fn pairing_rejects_wrong_token_second_request_and_no_window() {
    let app = app();
    assert_eq!(app.pair_request("x").await.0, StatusCode::NOT_FOUND);
    assert_eq!(app.pair_status("abc").await.0, StatusCode::NOT_FOUND);

    app.open_pairing("kid").await;
    let (status, _) = app
        .admin_post("/admin/pairing", Some(json!({ "name": "other" })))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (_, r) = app.pair_request("first").await;
    let token = r["poll_token"].as_str().unwrap().to_string();
    assert_eq!(app.pair_request("second").await.0, StatusCode::CONFLICT);
    assert_eq!(app.pair_status("wrong").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(app.pair_status("").await.0, StatusCode::UNAUTHORIZED);

    app.admin_post("/admin/pairing/accept", None).await;
    // Still 409 after accept, and the wrong token gets no key.
    assert_eq!(app.pair_request("third").await.0, StatusCode::CONFLICT);
    let (status, body) = app.pair_status("wrong").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.get("key").is_none());
    // The right token still works afterwards.
    assert_eq!(app.pair_status(&token).await.1["state"], "accepted");
}

#[tokio::test]
async fn pairing_accept_needs_a_request_and_reject_works() {
    let app = app();
    assert_eq!(
        app.admin_post("/admin/pairing/accept", None).await.0,
        StatusCode::NOT_FOUND
    );
    app.open_pairing("kid").await;
    assert_eq!(
        app.admin_post("/admin/pairing/accept", None).await.0,
        StatusCode::CONFLICT
    );
    let (_, r) = app.pair_request("stranger").await;
    let token = r["poll_token"].as_str().unwrap().to_string();
    let (status, _) = app.admin_post("/admin/pairing/reject", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(app.pair_status(&token).await.1["state"], "rejected");
    assert_eq!(
        app.admin_post("/admin/pairing/accept", None).await.0,
        StatusCode::CONFLICT
    );
    assert!(list(&app.admin_get("/admin/devices").await).is_empty());
    // Rejected is over: a new window can open.
    app.open_pairing("kid").await;
}

#[tokio::test]
async fn pairing_expires_and_discards_the_key() {
    let app = app_with(|c| c.pairing_seconds = 1);
    app.open_pairing("kid").await;
    let (_, r) = app.pair_request("c").await;
    let token = r["poll_token"].as_str().unwrap().to_string();
    app.admin_post("/admin/pairing/accept", None).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (status, body) = app.pair_status(&token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], "expired");
    assert!(body.get("key").is_none());
    assert_eq!(app.admin_get("/admin/pairing").await["state"], "expired");
    assert_eq!(app.pair_request("late").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        app.admin_post("/admin/pairing/accept", None).await.0,
        StatusCode::CONFLICT
    );
    // An expired window can be replaced.
    app.open_pairing("again").await;
}

#[tokio::test]
async fn pairing_cancel_and_auth() {
    let app = app();
    for (m, uri) in [
        (Method::POST, "/admin/pairing"),
        (Method::GET, "/admin/pairing"),
        (Method::DELETE, "/admin/pairing"),
        (Method::POST, "/admin/pairing/accept"),
        (Method::POST, "/admin/pairing/reject"),
    ] {
        let (status, _) = app
            .req(m.clone(), uri, None, Some(json!({ "name": "x" })))
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{m} {uri}");
        let (status, _) = app
            .req(
                m,
                uri,
                Some(("X-Admin-Key", "nope")),
                Some(json!({ "name": "x" })),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    app.open_pairing("kid").await;
    let (_, r) = app.pair_request("c").await;
    let token = r["poll_token"].as_str().unwrap().to_string();
    app.admin_delete("/admin/pairing").await;
    assert_eq!(app.admin_get("/admin/pairing").await["state"], "none");
    assert_eq!(app.pair_status(&token).await.0, StatusCode::NOT_FOUND);
    assert_eq!(app.pair_request("c").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pair_request_body_is_small_and_label_is_limited() {
    let app = app();
    app.open_pairing("kid").await;
    let long = "x".repeat(61);
    assert_eq!(
        app.pair_request(&long).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let big = "y".repeat(5000);
    assert_eq!(app.pair_request(&big).await.0, StatusCode::BAD_REQUEST);
    // A body-less request is fine and the window is still waiting.
    let (status, _) = app.req(Method::POST, "/api/pair", None, None).await;
    assert_eq!(status, StatusCode::OK);
}

// ---- computers ----

impl App {
    /// A check-in from a computer, with the headers the extension sends.
    async fn check_from(&self, dev: &Device, install: &str, name: Option<&str>, url: &str) {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/check")
            .header("Content-Type", "application/json")
            .header("X-Device-Key", dev.key.as_str())
            .header("X-Shepherd-Install", install);
        if let Some(name) = name {
            req = req.header("X-Shepherd-Computer", name);
        }
        let body = Body::from(json!({ "url": url, "text": "" }).to_string());
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    async fn computers(&self, dev: &Device) -> Value {
        self.admin_get(&format!("/admin/devices/{}/computers", dev.id))
            .await
    }
}

#[tokio::test]
async fn computers_are_created_from_the_headers_and_names_override() {
    let app = app();
    let dev = app.add_device("Maya").await;
    app.check(&dev, "https://example.com/none", "").await; // no headers: no computer
    assert!(list(&app.computers(&dev).await).is_empty());

    app.check_from(
        &dev,
        "aaa-111",
        Some("Chrome%20on%20Mac"),
        "https://a.test/",
    )
    .await;
    app.check_from(&dev, "bbb-222", None, "https://b.test/")
        .await;
    app.check_from(
        &dev,
        "aaa-111",
        Some("Chrome%20on%20Mac"),
        "https://a.test/2",
    )
    .await;
    let cs = app.computers(&dev).await;
    assert_eq!(list(&cs).len(), 2);
    assert_eq!(cs[0]["computer"], "Chrome on Mac");
    assert_eq!(cs[0]["name"], Value::Null);
    assert_eq!(cs[1]["computer"], "Unnamed computer");
    let id = cs[0]["id"].as_i64().unwrap();

    // The parent's name wins over the one the browser reports, even when it reports again.
    let (status, body) = app
        .request(
            Method::PATCH,
            &format!("/admin/computers/{id}"),
            Some(ADMIN),
            Some(json!({ "name": "Maya's desk" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    app.check_from(&dev, "aaa-111", Some("Other%20Name"), "https://a.test/3")
        .await;
    let cs = app.computers(&dev).await;
    assert_eq!(cs[0]["computer"], "Maya's desk");
    assert_eq!(cs[0]["client_name"], "Other Name");

    // Events carry the computer, in the admin API and over MCP.
    let events = app.admin_get("/admin/events").await;
    let named: Vec<&str> = list(&events)
        .iter()
        .filter(|e| e["domain"] == "a.test")
        .map(|e| e["computer"].as_str().unwrap())
        .collect();
    assert_eq!(named, ["Maya's desk"; 3]);
    let none = list(&events)
        .iter()
        .find(|e| e["domain"] == "example.com")
        .unwrap();
    assert_eq!(none["computer"], Value::Null);

    // Clearing the name falls back to the client's.
    let (_, body) = app
        .request(
            Method::PATCH,
            &format!("/admin/computers/{id}"),
            Some(ADMIN),
            Some(json!({ "name": null })),
        )
        .await;
    assert!(body.contains("Other Name"));

    // Bad names are rejected.
    for bad in [
        json!({ "name": "x".repeat(61) }),
        json!({ "name": 5 }),
        json!({}),
    ] {
        let (status, _) = app
            .request(
                Method::PATCH,
                &format!("/admin/computers/{id}"),
                Some(ADMIN),
                Some(bad),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (status, _) = app
        .request(
            Method::PATCH,
            "/admin/computers/99999",
            Some(ADMIN),
            Some(json!({ "name": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Deleting keeps the events, without a computer.
    let before = list(&app.admin_get("/admin/events").await).len();
    app.admin_delete(&format!("/admin/computers/{id}")).await;
    assert_eq!(list(&app.computers(&dev).await).len(), 1);
    let events = app.admin_get("/admin/events").await;
    assert_eq!(list(&events).len(), before);
    assert!(list(&events)
        .iter()
        .filter(|e| e["domain"] == "a.test")
        .all(|e| e["computer"].is_null() && e["computer_id"].is_null()));
}

#[tokio::test]
async fn invalid_install_ids_are_ignored_and_names_are_cleaned() {
    let app = app();
    let dev = app.add_device("Maya").await;
    let long = "a".repeat(65);
    for bad in ["has space", "semi;colon", "", long.as_str(), "caf\u{e9}"] {
        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/check")
            .header("Content-Type", "application/json")
            .header("X-Device-Key", dev.key.as_str());
        let req = match bad.is_ascii() {
            true => req.header("X-Shepherd-Install", bad),
            false => req.header("X-Shepherd-Install", bad.as_bytes()),
        };
        let body = Body::from(json!({ "url": "https://x.test/" }).to_string());
        app.router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
    }
    assert!(list(&app.computers(&dev).await).is_empty());

    let ok64 = "b".repeat(64);
    app.check_from(&dev, &ok64, Some(&"n".repeat(200)), "https://y.test/")
        .await;
    let cs = app.computers(&dev).await;
    assert_eq!(cs[0]["client_name"].as_str().unwrap().len(), 60);
    // The same install id under another device is another computer.
    let other = app.add_device("Tablet").await;
    app.check_from(&other, &ok64, None, "https://y.test/").await;
    assert_eq!(list(&app.computers(&other).await).len(), 1);
    assert_eq!(list(&app.computers(&dev).await).len(), 1);
}

#[tokio::test]
async fn computers_need_the_admin_key_and_never_show_keys() {
    let app = app();
    let dev = app.add_device("Maya").await;
    app.check_from(&dev, "aaa", Some("Mac"), "https://a.test/")
        .await;
    for (method, uri) in [
        (Method::GET, format!("/admin/devices/{}/computers", dev.id)),
        (Method::PATCH, "/admin/computers/1".to_string()),
        (Method::DELETE, "/admin/computers/1".to_string()),
    ] {
        let body = Some(json!({ "name": "x" }));
        let (status, _) = app.request(method.clone(), &uri, None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let device_key = Some(("X-Device-Key", dev.key.as_str()));
        let (status, _) = app.request(method, &uri, device_key, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _) = app
        .request(
            Method::GET,
            "/admin/devices/nope/computers",
            Some(ADMIN),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app
        .request(Method::POST, "/admin/computers/1", Some(ADMIN), None)
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let text = app.computers(&dev).await.to_string();
    assert!(!text.contains(&dev.key) && !text.contains("\"key\""));
    assert!(!app
        .admin_get("/admin/events")
        .await
        .to_string()
        .contains(&dev.key));
}

#[tokio::test]
async fn removing_a_device_removes_its_computers() {
    let app = app();
    let dev = app.add_device("Maya").await;
    app.check_from(&dev, "aaa", Some("Mac"), "https://a.test/")
        .await;
    app.admin_delete(&format!("/admin/devices/{}", dev.id))
        .await;
    let n: i64 = db::open(&app.state.cfg)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM computers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn mcp_lists_computers_and_shows_them_on_events() {
    let app = mcp_app();
    let dev = app.add_device("Maya").await;
    app.check_from(&dev, "aaa", Some("Chrome%20on%20Mac"), "https://a.test/")
        .await;
    app.check_from(&dev, "bbb", Some("Home%20PC"), "https://b.test/")
        .await;
    app.sql("UPDATE computers SET name = 'Desk' WHERE install_id = 'bbb'");

    let r = app.tool("list_computers", json!({})).await;
    let cs = list(&r["devices"][0]["computers"]);
    assert_eq!(r["devices"][0]["device"], "Maya");
    let names: BTreeSet<&str> = cs.iter().map(|c| c["computer"].as_str().unwrap()).collect();
    assert_eq!(names, BTreeSet::from(["Chrome on Mac", "Desk"]));
    assert!(cs[0]["first_seen"].as_str().unwrap().ends_with('Z'));
    assert!(cs[0]["last_seen"].as_str().unwrap().ends_with('Z'));
    assert!(!r.to_string().contains(&dev.key));
    let one = app
        .tool("list_computers", json!({ "device": "maya" }))
        .await;
    assert_eq!(list(&one["devices"]).len(), 1);

    let events = app.tool("list_events", json!({})).await;
    let from_desk = list(&events["events"])
        .iter()
        .find(|e| e["url"] == "https://b.test/")
        .unwrap();
    assert_eq!(from_desk["computer"], "Desk");
    let summary = app.tool("activity_summary", json!({})).await;
    assert_eq!(list(&summary["devices"][0]["pages_by_computer"]).len(), 2);
}

#[test]
fn an_old_database_gains_the_computers_table_and_column() {
    let dir = TempDir::new().unwrap();
    let cfg = Config {
        data_dir: dir.path().to_path_buf(),
        admin_key: ADMIN.1.to_string(),
        feed_url: String::new(),
        ads_feed_url: String::new(),
        ..Config::default()
    };
    {
        let conn = rusqlite::Connection::open(cfg.db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE devices (id TEXT PRIMARY KEY, name TEXT NOT NULL, \
               kind TEXT NOT NULL DEFAULT 'browser', key TEXT NOT NULL UNIQUE, \
               created_at REAL NOT NULL, last_seen REAL);
             CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, device_id TEXT NOT NULL, \
               ts REAL NOT NULL, url TEXT NOT NULL, domain TEXT NOT NULL, title TEXT, \
               score INTEGER NOT NULL, verdict TEXT NOT NULL, reasons TEXT);
             INSERT INTO events (device_id, ts, url, domain, score, verdict) \
               VALUES ('d', 1, 'https://old.test/', 'old.test', 0, 'allow');",
        )
        .unwrap();
    }
    db::init(&cfg).unwrap();
    db::init(&cfg).unwrap(); // running again changes nothing
    let conn = db::open(&cfg).unwrap();
    let id: Option<i64> = conn
        .query_row("SELECT computer_id FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(id, None);
    conn.execute(
        "INSERT INTO computers (device_id, install_id, first_seen, last_seen) VALUES ('d','x',1,1)",
        [],
    )
    .unwrap();
}
