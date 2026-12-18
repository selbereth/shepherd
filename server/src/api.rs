//! The HTTP layer. Status codes, error bodies and routing quirks follow the FastAPI server
//! this replaces, so the extension and the dashboard cannot tell the two apart.
//!
//! Routing is done by hand on the percent-decoded path: that is what makes `%2F`, `HEAD`,
//! the `Allow` header and the trailing-slash redirect come out the same as before.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use base64::Engine as _;
use rand::Rng;
use rusqlite::types::ValueRef;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Map, Value};
use subtle::ConstantTimeEq;
use tower_http::compression::predicate::SizeAbove;
use tower_http::compression::CompressionLayer;

use crate::alerts::Alerter;
use crate::allow;
use crate::ban;
use crate::config::{Config, MAX_TEXT_CHARS};
use crate::db::{self, now};
use crate::feeds::{self, Fetcher, Kind};
use crate::{mcp, scoring, urlhost};

const DASHBOARD: &str = include_str!("../static/index.html");
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_RATING_CHARS: usize = 200;
const MAX_PAIR_BODY_BYTES: usize = 1024;
const MAX_PAIR_LABEL_CHARS: usize = 60;

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    pub alerts: Arc<Alerter>,
    pub fetch: Fetcher,
    /// The one open pairing window, if any. In memory only: a restart closes it.
    pub pairing: Arc<Mutex<Option<Pairing>>>,
}

impl AppState {
    /// State with the real alert sender and feed downloader.
    pub fn new(cfg: Config) -> Self {
        let cfg = Arc::new(cfg);
        AppState {
            alerts: Arc::new(Alerter::new(cfg.clone())),
            fetch: Arc::new(feeds::download),
            pairing: Arc::default(),
            cfg,
        }
    }
}

/// All routes, errors and gzip. The caller must have run `db::init`.
pub fn router(state: AppState) -> Router {
    Router::new()
        .fallback(dispatch)
        .with_state(state)
        .layer(CompressionLayer::new().compress_when(SizeAbove::new(1000)))
}

// ---- errors ----

enum ApiError {
    /// `{"detail": "..."}`
    Detail(StatusCode, String),
    /// 422 with a list of `{type, loc, msg}`
    Invalid(Vec<Value>),
    Internal(anyhow::Error),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::Detail(status, msg) => {
                (status, Json(json!({ "detail": msg }))).into_response()
            }
            ApiError::Invalid(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "detail": errors })),
            )
                .into_response(),
            ApiError::Internal(e) => {
                tracing::error!("request failed: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            }
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        ApiError::Internal(e)
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        ApiError::Internal(e.into())
    }
}

fn detail(status: StatusCode, msg: &str) -> ApiError {
    ApiError::Detail(status, msg.to_string())
}

fn problem(kind: &str, loc: Value, msg: &str) -> Value {
    json!({ "type": kind, "loc": loc, "msg": msg })
}

type Reply = Result<Response, ApiError>;

fn reply(value: Value) -> Reply {
    Ok(Json(value).into_response())
}

fn ok() -> Reply {
    reply(json!({ "ok": true }))
}

// ---- routing ----

enum Route {
    Dashboard,
    Health,
    Check,
    Banned,
    Adblock,
    Proceed,
    Devices,
    Device(String),
    DeviceComputers(String),
    Computer(String),
    Feeds,
    FeedRefresh(String),
    AdsAllow,
    AdsAllowItem(String),
    BanList,
    BanItem(String),
    AllowList,
    AllowItem(String),
    Events,
    Stats,
    Settings,
    TestAlert,
    Pair,
    PairStatus,
    AdminPairing,
    PairAccept,
    PairReject,
}

impl Route {
    fn find(path: &str) -> Option<Route> {
        let parts: Vec<&str> = path.strip_prefix('/')?.split('/').collect();
        Some(match parts.as_slice() {
            [""] => Route::Dashboard,
            ["health"] => Route::Health,
            ["api", "check"] => Route::Check,
            ["api", "banned"] => Route::Banned,
            ["api", "adblock"] => Route::Adblock,
            ["api", "proceed"] => Route::Proceed,
            ["api", "pair"] => Route::Pair,
            ["api", "pair", "status"] => Route::PairStatus,
            ["admin", "pairing"] => Route::AdminPairing,
            ["admin", "pairing", "accept"] => Route::PairAccept,
            ["admin", "pairing", "reject"] => Route::PairReject,
            ["admin", "devices"] => Route::Devices,
            ["admin", "devices", id] if !id.is_empty() => Route::Device(id.to_string()),
            ["admin", "devices", id, "computers"] if !id.is_empty() => {
                Route::DeviceComputers(id.to_string())
            }
            ["admin", "computers", id] if !id.is_empty() => Route::Computer(id.to_string()),
            ["admin", "feeds"] => Route::Feeds,
            ["admin", "feeds", kind, "refresh"] if !kind.is_empty() => {
                Route::FeedRefresh(kind.to_string())
            }
            ["admin", "adblock", "allow"] => Route::AdsAllow,
            ["admin", "adblock", "allow", d] if !d.is_empty() => Route::AdsAllowItem(d.to_string()),
            ["admin", "banned"] => Route::BanList,
            // A route ban holds slashes, which arrive as %2F and are decoded before this.
            ["admin", "banned", d @ ..] if d.first().is_some_and(|s| !s.is_empty()) => {
                Route::BanItem(d.join("/"))
            }
            ["admin", "allowed"] => Route::AllowList,
            ["admin", "allowed", d] if !d.is_empty() => Route::AllowItem(d.to_string()),
            ["admin", "events"] => Route::Events,
            ["admin", "stats"] => Route::Stats,
            ["admin", "settings"] => Route::Settings,
            ["admin", "alerts", "test"] => Route::TestAlert,
            _ => return None,
        })
    }

    fn accepts(&self, method: &Method) -> bool {
        match self {
            Route::Devices | Route::AdsAllow | Route::BanList | Route::AllowList => {
                method == Method::GET || method == Method::POST
            }
            Route::Settings => method == Method::GET || method == Method::PUT,
            Route::Computer(_) => method == Method::PATCH || method == Method::DELETE,
            Route::AdminPairing => {
                method == Method::GET || method == Method::POST || method == Method::DELETE
            }
            _ => method.as_str() == self.allow(),
        }
    }

    /// The `Allow` header of a 405. Where a path has two methods the old server named only
    /// the one it registered first.
    fn allow(&self) -> &'static str {
        match self {
            Route::Check | Route::Proceed | Route::Devices | Route::Pair => "POST",
            Route::FeedRefresh(_) | Route::TestAlert => "POST",
            Route::PairAccept | Route::PairReject => "POST",
            Route::Device(_) | Route::AdsAllowItem(_) | Route::BanItem(_) | Route::AllowItem(_) => "DELETE",
            Route::Computer(_) => "PATCH",
            _ => "GET",
        }
    }

    fn takes_body(&self, method: &Method) -> bool {
        (method == Method::POST
            && matches!(
                self,
                Route::Check
                    | Route::Proceed
                    | Route::Devices
                    | Route::AdsAllow
                    | Route::BanList
                    | Route::AllowList
                    | Route::Pair
                    | Route::AdminPairing
            ))
            || (method == Method::PUT && matches!(self, Route::Settings))
            || (method == Method::PATCH && matches!(self, Route::Computer(_)))
    }
}

/// Percent-decoding; invalid UTF-8 is replaced and a stray `%` is kept as it is.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |i: usize| bytes.get(i).and_then(|b| (*b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(hi), Some(lo)) = (hex(i + 1), hex(i + 2)) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Query parameters; the last value of a repeated name wins.
fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (
                percent_decode(&k.replace('+', " ")),
                percent_decode(&v.replace('+', " ")),
            )
        })
        .collect()
}

/// 307 for a known route with trailing slashes, otherwise 404.
fn not_found(req: &Request, decoded: &str) -> Response {
    if decoded.ends_with('/') && Route::find(decoded.trim_end_matches('/')).is_some() {
        let mut location = req.uri().path().trim_end_matches('/').to_string();
        if let Some(q) = req.uri().query() {
            location = format!("{location}?{q}");
        }
        if let Some(host) = req
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
        {
            location = format!("http://{host}{location}");
        }
        return (
            StatusCode::TEMPORARY_REDIRECT,
            [(header::LOCATION, location)],
        )
            .into_response();
    }
    detail(StatusCode::NOT_FOUND, "Not Found").into_response()
}

async fn dispatch(State(state): State<AppState>, req: Request) -> Response {
    let path = percent_decode(req.uri().path());
    // Without a token there is no MCP server: the path is as unknown as any other.
    if path == "/mcp" && !state.cfg.mcp_token.is_empty() {
        return mcp::serve(state, req).await;
    }
    let Some(route) = Route::find(&path) else {
        return not_found(&req, &path);
    };
    if !route.accepts(req.method()) {
        let mut res = detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed").into_response();
        res.headers_mut().insert(
            header::ALLOW,
            header::HeaderValue::from_static(route.allow()),
        );
        return res;
    }

    let (parts, body) = req.into_parts();
    // An unreadable body is reported before the key is checked.
    let body = if route.takes_body(&parts.method) {
        let limit = if matches!(route, Route::Pair) {
            MAX_PAIR_BODY_BYTES
        } else {
            MAX_BODY_BYTES
        };
        match read_body(&parts.headers, body, limit).await {
            Ok(b) => b,
            Err(e) => return e.into_response(),
        }
    } else {
        Body::Missing
    };
    let query = parse_query(parts.uri.query().unwrap_or(""));

    // Everything past this point touches the database or the network.
    let task = tokio::task::spawn_blocking(move || {
        handle(&state, route, &parts.method, &parts.headers, &query, body)
    });
    match task.await {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => e.into_response(),
        Err(e) => ApiError::Internal(e.into()).into_response(),
    }
}

fn handle(
    st: &AppState,
    route: Route,
    method: &Method,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    body: Body,
) -> Reply {
    let post = method == Method::POST;
    match route {
        Route::Dashboard => Ok((
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            DASHBOARD,
        )
            .into_response()),
        Route::Health => ok(),

        // Open to anyone, but only while the admin has a pairing window waiting.
        Route::Pair => pair_request(st, body),
        Route::PairStatus => pair_status(st, headers),

        Route::Check => {
            let dev = device(st, headers)?;
            check(st, &dev, body)
        }
        Route::Banned => {
            device(st, headers)?;
            banned(st)
        }
        Route::Adblock => {
            device(st, headers)?;
            adblock(st, query.get("since").map_or("", String::as_str))
        }
        Route::Proceed => {
            let dev = device(st, headers)?;
            proceed(st, &dev, body)
        }

        // Every remaining route is for the admin.
        route => {
            admin(st, headers)?;
            match route {
                Route::Devices if post => add_device(st, body),
                Route::AdminPairing if post => pairing_open(st, body),
                Route::AdminPairing if method == Method::DELETE => pairing_cancel(st),
                Route::AdminPairing => pairing_get(st),
                Route::PairAccept => pairing_accept(st),
                Route::PairReject => pairing_reject(st),
                Route::Devices => list_devices(st),
                Route::Device(id) => delete_device(st, &id),
                Route::DeviceComputers(id) => list_computers(st, &id),
                Route::Computer(id) if method == Method::PATCH => rename_computer(st, &id, body),
                Route::Computer(id) => delete_computer(st, &id),
                Route::Feeds => feed_status(st),
                Route::FeedRefresh(kind) => feed_refresh(st, &kind),
                Route::AdsAllow if post => add_ads_allow(st, body),
                Route::AdsAllow => list_ads_allow(st),
                Route::AdsAllowItem(domain) => remove_ads_allow(st, &domain),
                Route::BanList if post => ban(st, body),
                Route::BanList => list_banned(st),
                Route::BanItem(domain) => unban(st, &domain),
                Route::AllowList if post => add_allowed(st, body),
                Route::AllowList => list_allowed(st),
                Route::AllowItem(pattern) => remove_allowed(st, &pattern),
                Route::Events => events(st, query),
                Route::Stats => stats(st, query),
                Route::Settings if method == Method::PUT => put_settings(st, body),
                Route::Settings => get_settings(st),
                Route::TestAlert => test_alert(st),
                _ => Err(detail(StatusCode::NOT_FOUND, "Not Found")),
            }
        }
    }
}

// ---- request bodies and query values ----

enum Body {
    Missing,
    /// Sent with a Content-Type that is not JSON.
    NotJson,
    Json(Value),
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return true;
    };
    let value = String::from_utf8_lossy(value.as_bytes()).to_ascii_lowercase();
    let essence = value.split(';').next().unwrap_or("").trim();
    essence.is_empty()
        || essence
            .strip_prefix("application/")
            .is_some_and(|sub| sub == "json" || sub.ends_with("+json"))
}

async fn read_body(
    headers: &HeaderMap,
    body: axum::body::Body,
    limit: usize,
) -> Result<Body, ApiError> {
    let bytes = axum::body::to_bytes(body, limit).await.map_err(|_| {
        detail(
            StatusCode::BAD_REQUEST,
            "There was an error parsing the body",
        )
    })?;
    if bytes.is_empty() {
        return Ok(Body::Missing);
    }
    if !is_json_content_type(headers) {
        return Ok(Body::NotJson);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| {
        detail(
            StatusCode::BAD_REQUEST,
            "There was an error parsing the body",
        )
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(text).map(Body::Json).map_err(|e| {
        let line_start: usize = text
            .split_inclusive('\n')
            .take(e.line().saturating_sub(1))
            .map(str::len)
            .sum();
        let position = line_start + e.column().saturating_sub(1);
        ApiError::Invalid(vec![problem(
            "json_invalid",
            json!(["body", position]),
            "JSON decode error",
        )])
    })
}

/// String fields of a JSON object body, collecting every problem before failing.
struct Fields {
    map: Map<String, Value>,
    errors: Vec<Value>,
}

impl Fields {
    fn new(body: Body) -> Result<Fields, ApiError> {
        match body {
            Body::Json(Value::Object(map)) => Ok(Fields {
                map,
                errors: Vec::new(),
            }),
            Body::Missing | Body::Json(Value::Null) => Err(ApiError::Invalid(vec![problem(
                "missing",
                json!(["body"]),
                "Field required",
            )])),
            _ => Err(ApiError::Invalid(vec![problem(
                "model_attributes_type",
                json!(["body"]),
                "Input should be a valid dictionary or object to extract fields from",
            )])),
        }
    }

    /// `default: None` makes the field required.
    fn string(&mut self, name: &str, default: Option<&str>, max_chars: Option<usize>) -> String {
        let error = match self.map.remove(name) {
            Some(Value::String(s)) => match max_chars {
                Some(max) if s.chars().count() > max => (
                    "string_too_long",
                    format!("String should have at most {max} characters"),
                ),
                _ => return s,
            },
            Some(_) => ("string_type", "Input should be a valid string".to_string()),
            None => match default {
                Some(d) => return d.to_string(),
                None => ("missing", "Field required".to_string()),
            },
        };
        self.errors
            .push(problem(error.0, json!(["body", name]), &error.1));
        String::new()
    }

    fn bool(&mut self, name: &str) -> bool {
        match self.map.remove(name) {
            Some(Value::Bool(b)) => return b,
            Some(_) => self.errors.push(problem(
                "bool_type",
                json!(["body", name]),
                "Input should be a valid boolean",
            )),
            None => self
                .errors
                .push(problem("missing", json!(["body", name]), "Field required")),
        }
        false
    }

    fn finish(self) -> Result<(), ApiError> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(ApiError::Invalid(self.errors))
        }
    }
}

/// Drop the underscores Python allows between digits; `None` if one is anywhere else.
fn strip_underscores(s: &str) -> Option<String> {
    let b = s.as_bytes();
    for (i, c) in b.iter().enumerate() {
        let digit = |j: usize| b.get(j).is_some_and(u8::is_ascii_digit);
        if *c == b'_' && !(i > 0 && digit(i - 1) && digit(i + 1)) {
            return None;
        }
    }
    Some(s.replace('_', ""))
}

/// An integer as pydantic reads one ("1", " +1 ", "1_000", "1.0"). Returns the sign and the
/// digits' value, `None` for the value if it does not fit in an i64.
fn parse_int(s: &str) -> Option<(bool, Option<i64>)> {
    let s = strip_underscores(s.trim())?;
    let whole = match s.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        Some(_) => return None,
        None => s.as_str(),
    };
    let digits = whole.strip_prefix(['+', '-']).unwrap_or(whole);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((whole.starts_with('-'), whole.parse().ok()))
}

fn parse_float(s: &str) -> Option<f64> {
    strip_underscores(s.trim())?.parse().ok()
}

fn float_problem(name: &str) -> Value {
    problem(
        "float_parsing",
        json!(["query", name]),
        "Input should be a valid number, unable to parse string as a number",
    )
}

// ---- auth ----

struct Device {
    id: String,
    name: String,
    /// The computer that sent this request, if it sent a valid install id.
    computer: Option<i64>,
}

const MAX_COMPUTER_NAME_CHARS: usize = 60;
const MAX_INSTALL_ID_CHARS: usize = 64;

/// SQL for the name shown for a computer, given the table alias.
fn computer_label(alias: &str) -> String {
    format!("COALESCE({alias}.name, {alias}.client_name, 'Unnamed computer')")
}

/// The install id and computer name a client sent. An invalid id means no computer at all.
fn computer_headers(headers: &HeaderMap) -> Option<(String, Option<String>)> {
    let id = std::str::from_utf8(header_bytes(headers, "x-shepherd-install")).ok()?;
    let valid = !id.is_empty()
        && id.len() <= MAX_INSTALL_ID_CHARS
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !valid {
        return None;
    }
    let raw = String::from_utf8_lossy(header_bytes(headers, "x-shepherd-computer")).into_owned();
    let name: String = percent_decode(&raw)
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_COMPUTER_NAME_CHARS)
        .collect();
    let name = name.trim().to_string();
    Some((id.to_string(), Some(name).filter(|n| !n.is_empty())))
}

fn header_bytes<'a>(headers: &'a HeaderMap, name: &str) -> &'a [u8] {
    headers.get(name).map_or(&[], |v| v.as_bytes())
}

fn admin(st: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let given = header_bytes(headers, "x-admin-key");
    if bool::from(given.ct_eq(st.cfg.admin_key.as_bytes())) {
        Ok(())
    } else {
        Err(detail(StatusCode::UNAUTHORIZED, "bad admin key"))
    }
}

/// Authenticate a client and record that it checked in.
fn device(st: &AppState, headers: &HeaderMap) -> Result<Device, ApiError> {
    let key = String::from_utf8_lossy(header_bytes(headers, "x-device-key"));
    let db = db::open(&st.cfg)?;
    let mut dev = db
        .query_row(
            "SELECT id, name FROM devices WHERE key = ?",
            [key.as_ref()],
            |r| {
                Ok(Device {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    computer: None,
                })
            },
        )
        .optional()?
        .ok_or_else(|| detail(StatusCode::UNAUTHORIZED, "unknown device"))?;
    db.execute(
        "UPDATE devices SET last_seen = ? WHERE id = ?",
        params![now(), dev.id],
    )?;
    if let Some((install, client_name)) = computer_headers(headers) {
        let t = now();
        db.execute(
            "INSERT INTO computers (device_id, install_id, client_name, first_seen, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?4) \
             ON CONFLICT (device_id, install_id) DO UPDATE SET last_seen = ?4, \
               client_name = COALESCE(?3, client_name)",
            params![dev.id, install, client_name, t],
        )?;
        dev.computer = Some(db.query_row(
            "SELECT id FROM computers WHERE device_id = ? AND install_id = ?",
            params![dev.id, install],
            |r| r.get(0),
        )?);
    }
    Ok(dev)
}

// ---- database helpers ----

/// Rows as JSON objects keyed by column name.
pub(crate) fn rows(
    db: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = db.prepare(sql)?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let mapped = stmt.query_map(params, |row| {
        let mut object = Map::new();
        for (i, name) in names.iter().enumerate() {
            let value = match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Real(f) => Value::from(f),
                ValueRef::Text(t) | ValueRef::Blob(t) => {
                    Value::from(String::from_utf8_lossy(t).into_owned())
                }
            };
            object.insert(name.clone(), value);
        }
        Ok(Value::Object(object))
    })?;
    mapped.collect()
}

fn strings(db: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = db.prepare(sql)?;
    let mapped = stmt.query_map([], |r| r.get(0))?;
    mapped.collect()
}

/// Why the address is banned: its domain, a parent of it, or its route (`None` if it is not).
fn is_banned(db: &Connection, domain: &str, url: &str) -> rusqlite::Result<Option<&'static str>> {
    let routes = strings(db, "SELECT domain FROM banned_domains WHERE instr(domain, '/') > 0")?;
    if routes.iter().any(|r| ban::route_matches(r, domain, url)) {
        return Ok(Some("banned page"));
    }
    let mut candidates: Vec<&str> = std::iter::once(0)
        .chain(domain.match_indices('.').map(|(i, _)| i + 1))
        .map(|start| &domain[start..])
        .collect();
    // The last candidate is the bare top-level label, unless that is all there is.
    if candidates.len() > 1 {
        candidates.pop();
    }
    let marks = vec!["?"; candidates.len()].join(",");
    for (table, reason) in [
        ("banned_domains", "banned domain"),
        ("feed_domains", "on adult site list"),
    ] {
        let sql = format!("SELECT 1 FROM {table} WHERE domain IN ({marks})");
        if db.prepare(&sql)?.exists(params_from_iter(&candidates))? {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}

/// The allow-list pattern that covers the domain, if any.
fn allowed_by(db: &Connection, domain: &str) -> rusqlite::Result<Option<String>> {
    Ok(strings(db, "SELECT pattern FROM allow_domains ORDER BY pattern")?
        .into_iter()
        .find(|p| allow::matches(p, domain)))
}

const INSERT_EVENT: &str =
    "INSERT INTO events (device_id, ts, url, domain, title, score, verdict, reasons, computer_id) \
     VALUES (?,?,?,?,?,?,?,?,?)";

// ---- client API (extension / android app) ----

fn check(st: &AppState, dev: &Device, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let url = f.string("url", None, None);
    let title = f.string("title", Some(""), None);
    let text = f.string("text", Some(""), Some(MAX_TEXT_CHARS));
    // The page's <meta name="rating"> label, if any.
    let rating = f.string("rating", Some(""), Some(MAX_RATING_CHARS));
    f.finish()?;

    // "example.com." is the same site as "example.com".
    let domain = urlhost::domain_of(&url).trim_end_matches('.').to_string();
    let mut db = db::open(&st.cfg)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let allowed_by = allowed_by(&tx, &domain)?;
    let (score, reasons, verdict) = match (&allowed_by, is_banned(&tx, &domain, &url)?) {
        // An allow-list entry beats bans, the published list and content scoring.
        (Some(pattern), _) => (0, vec![format!("allowed: {pattern}")], "allow"),
        (None, Some(reason)) => (100, vec![reason.to_string()], "block"),
        (None, None) => {
            let res = scoring::score_page(&url, &title, &text, &rating);
            let verdict = scoring::verdict_for(res.score, st.cfg.warn_score, st.cfg.block_score);
            if verdict == "block" && !domain.is_empty() && db::auto_ban(&tx, &st.cfg)? {
                tx.execute(
                    "INSERT OR IGNORE INTO banned_domains VALUES (?, ?, ?)",
                    params![domain, format!("auto: {}", res.reasons.join("; ")), now()],
                )?;
            }
            (res.score, res.reasons, verdict)
        }
    };
    // Single-page apps re-report the same URL as content loads; don't log an identical result again.
    let last: Option<(f64, i64, String)> = tx
        .query_row(
            "SELECT ts, score, verdict FROM events WHERE device_id = ? AND url = ? ORDER BY ts DESC LIMIT 1",
            params![dev.id, url],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let repeat = last.is_some_and(|(ts, last_score, last_verdict)| {
        last_verdict == verdict && last_score == score && now() - ts < 300.0
    });
    if !repeat {
        tx.execute(
            INSERT_EVENT,
            params![
                dev.id,
                now(),
                url,
                domain,
                title,
                score,
                verdict,
                reasons.join("; "),
                dev.computer
            ],
        )?;
    }
    tx.commit()?;

    if verdict != "allow" && st.alerts.should_alert(verdict) {
        // Not awaited: the response must not wait for a slow alert channel.
        let alerts = st.alerts.clone();
        let name = dev.name.clone();
        let reasons = reasons.clone();
        tokio::task::spawn_blocking(move || {
            alerts.notify_event(&name, &url, &domain, verdict, score, &reasons)
        });
    }
    reply(json!({ "verdict": verdict, "score": score, "reasons": reasons }))
}

fn banned(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    // Routes go in their own field: older extensions treat every entry of `domains` as a domain.
    let (paths, domains): (Vec<String>, Vec<String>) =
        strings(&db, "SELECT domain FROM banned_domains ORDER BY domain")?
            .into_iter()
            .partition(|e| ban::is_route(e));
    let allow = strings(&db, "SELECT pattern FROM allow_domains ORDER BY pattern")?;
    reply(json!({ "domains": domains, "paths": paths, "allow": allow }))
}

fn under(domain: &str, parent: &str) -> bool {
    domain
        .strip_suffix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// Ad/tracker/malware domains for the extension. Sends the list only when it changed since `since`.
fn adblock(st: &AppState, since: &str) -> Reply {
    let db = db::open(&st.cfg)?;
    let version: String = db
        .query_row(
            "SELECT value FROM meta WHERE key = 'adblock_rev'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "0".to_string());
    if since == version {
        return reply(json!({ "version": version, "domains": null }));
    }
    let allow = strings(&db, "SELECT domain FROM ads_allow")?;
    let mut domains = strings(&db, "SELECT domain FROM ads_domains ORDER BY domain")?;
    domains.retain(|d| !allow.iter().any(|a| under(d, a)));
    reply(json!({ "version": version, "domains": domains }))
}

/// The user clicked 'proceed anyway' past an ad/tracker/malware block; keep a record.
fn proceed(st: &AppState, dev: &Device, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let url = f.string("url", None, None);
    f.finish()?;
    let db = db::open(&st.cfg)?;
    db.execute(
        INSERT_EVENT,
        params![
            dev.id,
            now(),
            url,
            urlhost::domain_of(&url),
            "",
            0,
            "allow",
            "proceeded past ad/tracker/malware block",
            dev.computer
        ],
    )?;
    ok()
}

// ---- admin API ----

fn add_device(st: &AppState, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let name = f.string("name", None, None);
    let kind = f.string("kind", Some("browser"), None);
    f.finish()?;
    let (id, key) = create_device(st, &name, &kind)?;
    reply(json!({ "id": id, "key": key }))
}

fn create_device(st: &AppState, name: &str, kind: &str) -> Result<(String, String), ApiError> {
    let id: String = rand::random::<[u8; 4]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let db = db::open(&st.cfg)?;
    db.execute(
        "INSERT INTO devices (id, name, kind, key, created_at) VALUES (?,?,?,?,?)",
        params![id, name, kind, key, now()],
    )?;
    Ok((id, key))
}

// ---- pairing ----
// The admin opens a short window, the new device asks to join once, the admin accepts, and the
// device collects its key once. All in memory: nothing here is stored, and a restart closes it.

enum PairState {
    Waiting,
    Requested {
        label: String,
        token: String,
    },
    Accepted {
        token: String,
        device_id: String,
        /// Taken (and so gone) by the first status poll after accepting.
        key: Option<String>,
    },
    Rejected {
        token: String,
    },
    Expired {
        token: Option<String>,
    },
}

pub struct Pairing {
    name: String,
    code: String,
    deadline: Instant,
    expires_at: i64,
    state: PairState,
}

impl Pairing {
    /// Close the window once its time is up, dropping any key that was never collected.
    fn tick(&mut self) {
        if Instant::now() < self.deadline {
            return;
        }
        let token = match std::mem::replace(&mut self.state, PairState::Waiting) {
            PairState::Requested { token, .. }
            | PairState::Accepted { token, .. }
            | PairState::Rejected { token } => Some(token),
            PairState::Expired { token } => token,
            PairState::Waiting => None,
        };
        self.state = PairState::Expired { token };
    }

    fn live(&self) -> bool {
        matches!(
            self.state,
            PairState::Waiting | PairState::Requested { .. } | PairState::Accepted { .. }
        )
    }
}

fn pairing_lock(st: &AppState) -> std::sync::MutexGuard<'_, Option<Pairing>> {
    let mut guard = st.pairing.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = guard.as_mut() {
        p.tick();
    }
    guard
}

fn random_hex() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn pairing_json(p: Option<&Pairing>) -> Value {
    let Some(p) = p else {
        return json!({ "state": "none" });
    };
    let mut out = json!({ "code": p.code, "name": p.name, "expires_at": p.expires_at });
    let (state, extra) = match &p.state {
        PairState::Waiting => ("waiting", None),
        PairState::Requested { label, .. } => ("requested", Some(("client_label", label.clone()))),
        PairState::Accepted { device_id, .. } => {
            ("accepted", Some(("device_id", device_id.clone())))
        }
        PairState::Rejected { .. } => ("rejected", None),
        PairState::Expired { .. } => ("expired", None),
    };
    out["state"] = json!(state);
    if let Some((k, v)) = extra {
        out[k] = json!(v);
    }
    out
}

fn pairing_open(st: &AppState, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let name = f.string("name", None, None);
    f.finish()?;
    let mut slot = pairing_lock(st);
    if slot.as_ref().is_some_and(Pairing::live) {
        return Err(detail(
            StatusCode::CONFLICT,
            "a pairing window is already open",
        ));
    }
    let seconds = st.cfg.pairing_seconds;
    let p = Pairing {
        name,
        code: format!("{:06}", rand::thread_rng().gen_range(0..1_000_000)),
        deadline: Instant::now() + Duration::from_secs(seconds),
        expires_at: now() as i64 + seconds as i64,
        state: PairState::Waiting,
    };
    let out = json!({ "code": p.code, "expires_at": p.expires_at, "name": p.name });
    *slot = Some(p);
    reply(out)
}

fn pairing_get(st: &AppState) -> Reply {
    reply(pairing_json(pairing_lock(st).as_ref()))
}

fn pairing_cancel(st: &AppState) -> Reply {
    *st.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ok()
}

fn pairing_accept(st: &AppState) -> Reply {
    let mut slot = pairing_lock(st);
    let Some(p) = slot.as_mut() else {
        return Err(detail(StatusCode::NOT_FOUND, "no pairing window"));
    };
    let PairState::Requested { token, .. } = &p.state else {
        return Err(detail(
            StatusCode::CONFLICT,
            "no device is waiting to be accepted",
        ));
    };
    let token = token.clone();
    let (device_id, key) = create_device(st, &p.name, "browser")?;
    p.state = PairState::Accepted {
        token,
        device_id: device_id.clone(),
        key: Some(key),
    };
    reply(json!({ "ok": true, "id": device_id }))
}

fn pairing_reject(st: &AppState) -> Reply {
    let mut slot = pairing_lock(st);
    let Some(p) = slot.as_mut() else {
        return Err(detail(StatusCode::NOT_FOUND, "no pairing window"));
    };
    let PairState::Requested { token, .. } = &p.state else {
        return Err(detail(
            StatusCode::CONFLICT,
            "no device is waiting to be accepted",
        ));
    };
    p.state = PairState::Rejected {
        token: token.clone(),
    };
    ok()
}

/// A device asks to join. No key needed; the first request in an open window wins.
fn pair_request(st: &AppState, body: Body) -> Reply {
    let label = match body {
        Body::Missing => String::new(),
        body => {
            let mut f = Fields::new(body)?;
            let label = f.string("label", Some(""), Some(MAX_PAIR_LABEL_CHARS));
            f.finish()?;
            label
        }
    };
    let label: String = label.chars().filter(|c| !c.is_control()).collect();
    let mut slot = pairing_lock(st);
    let Some(p) = slot.as_mut().filter(|p| p.live()) else {
        return Err(detail(StatusCode::NOT_FOUND, "no pairing window is open"));
    };
    if !matches!(p.state, PairState::Waiting) {
        return Err(detail(
            StatusCode::CONFLICT,
            "another device is already pairing",
        ));
    }
    let token = random_hex();
    p.state = PairState::Requested {
        label,
        token: token.clone(),
    };
    reply(json!({ "poll_token": token, "code": p.code }))
}

/// The device polls with its token. The key leaves the server exactly once.
fn pair_status(st: &AppState, headers: &HeaderMap) -> Reply {
    let given = header_bytes(headers, "x-pair-token");
    let mut slot = pairing_lock(st);
    let Some(p) = slot.as_mut() else {
        return Err(detail(StatusCode::NOT_FOUND, "no pairing window"));
    };
    let token = match &p.state {
        PairState::Waiting => None,
        PairState::Requested { token, .. }
        | PairState::Accepted { token, .. }
        | PairState::Rejected { token } => Some(token.as_str()),
        PairState::Expired { token } => token.as_deref(),
    };
    let matches = token.is_some_and(|t| bool::from(given.ct_eq(t.as_bytes())));
    if !matches {
        return Err(detail(StatusCode::UNAUTHORIZED, "bad pair token"));
    }
    match &mut p.state {
        PairState::Accepted { key, .. } => {
            let Some(key) = key.take() else {
                *slot = None;
                return Err(detail(StatusCode::GONE, "key already collected"));
            };
            *slot = None;
            reply(json!({ "state": "accepted", "key": key }))
        }
        PairState::Rejected { .. } => reply(json!({ "state": "rejected" })),
        PairState::Expired { .. } => reply(json!({ "state": "expired" })),
        _ => reply(json!({ "state": "requested" })),
    }
}

fn list_devices(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    let devices = rows(
        &db,
        "SELECT id, name, kind, created_at, last_seen FROM devices ORDER BY created_at",
        [],
    )?;
    reply(Value::Array(devices))
}

fn delete_device(st: &AppState, id: &str) -> Reply {
    let db = db::open(&st.cfg)?;
    db.execute(
        "UPDATE events SET computer_id = NULL WHERE computer_id IN \
         (SELECT id FROM computers WHERE device_id = ?)",
        [id],
    )?;
    db.execute("DELETE FROM computers WHERE device_id = ?", [id])?;
    db.execute("DELETE FROM devices WHERE id = ?", [id])?;
    st.alerts.forget(id);
    ok()
}

fn list_computers(st: &AppState, device_id: &str) -> Reply {
    let db = db::open(&st.cfg)?;
    let known: bool = db
        .prepare("SELECT 1 FROM devices WHERE id = ?")?
        .exists([device_id])?;
    if !known {
        return Err(detail(StatusCode::NOT_FOUND, "no such device"));
    }
    let sql = format!(
        "SELECT c.id, c.device_id, c.name, c.client_name, {} AS computer, \
           c.first_seen, c.last_seen \
         FROM computers c WHERE c.device_id = ? ORDER BY c.first_seen, c.id",
        computer_label("c")
    );
    reply(Value::Array(rows(&db, &sql, [device_id])?))
}

fn computer_id(id: &str) -> Result<i64, ApiError> {
    id.parse()
        .map_err(|_| detail(StatusCode::NOT_FOUND, "no such computer"))
}

/// `{"name": "..."}` gives the computer a name; `{"name": null}` (or an empty string) clears it.
fn rename_computer(st: &AppState, id: &str, body: Body) -> Reply {
    let id = computer_id(id)?;
    let Body::Json(Value::Object(map)) = body else {
        return Err(ApiError::Invalid(vec![problem(
            "model_attributes_type",
            json!(["body"]),
            "Input should be a valid dictionary or object to extract fields from",
        )]));
    };
    let name = match map.get("name") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.chars().count() > MAX_COMPUTER_NAME_CHARS {
                return Err(ApiError::Invalid(vec![problem(
                    "string_too_long",
                    json!(["body", "name"]),
                    &format!("String should have at most {MAX_COMPUTER_NAME_CHARS} characters"),
                )]));
            }
            Some(s.to_string()).filter(|s| !s.is_empty())
        }
        Some(_) => {
            return Err(ApiError::Invalid(vec![problem(
                "string_type",
                json!(["body", "name"]),
                "Input should be a valid string",
            )]))
        }
        None => {
            return Err(ApiError::Invalid(vec![problem(
                "missing",
                json!(["body", "name"]),
                "Field required",
            )]))
        }
    };
    let db = db::open(&st.cfg)?;
    let changed = db.execute(
        "UPDATE computers SET name = ? WHERE id = ?",
        params![name, id],
    )?;
    if changed == 0 {
        return Err(detail(StatusCode::NOT_FOUND, "no such computer"));
    }
    let sql = format!(
        "SELECT c.id, c.device_id, c.name, c.client_name, {} AS computer, \
           c.first_seen, c.last_seen FROM computers c WHERE c.id = ?",
        computer_label("c")
    );
    let one = rows(&db, &sql, [id])?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
    reply(one)
}

/// Forget a computer. Its events stay, without a computer. It comes back if it checks in again.
fn delete_computer(st: &AppState, id: &str) -> Reply {
    let id = computer_id(id)?;
    let mut db = db::open(&st.cfg)?;
    let tx = db.transaction()?;
    tx.execute(
        "UPDATE events SET computer_id = NULL WHERE computer_id = ?",
        [id],
    )?;
    tx.execute("DELETE FROM computers WHERE id = ?", [id])?;
    tx.commit()?;
    ok()
}

// Settings changed in the dashboard. The database value wins; until one is saved, the
// environment variable is the value. To add a setting: give it a key here and in `settings_json`.
fn settings_json(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    let stored = db::bool_setting(&db, "auto_ban")?;
    reply(json!({
        "auto_ban": stored.unwrap_or(st.cfg.auto_ban),
        "auto_ban_default": st.cfg.auto_ban,
        "auto_ban_source": if stored.is_some() { "database" } else { "environment" },
    }))
}

fn get_settings(st: &AppState) -> Reply {
    settings_json(st)
}

fn put_settings(st: &AppState, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let auto_ban = f.bool("auto_ban");
    f.finish()?;
    let db = db::open(&st.cfg)?;
    db::set_bool_setting(&db, "auto_ban", auto_ban)?;
    settings_json(st)
}

fn feed_status(st: &AppState) -> Reply {
    let mut out = Map::new();
    for kind in Kind::ALL {
        let status = feeds::status(&st.cfg, kind)?;
        out.insert(
            kind.name().to_string(),
            serde_json::to_value(status).map_err(anyhow::Error::from)?,
        );
    }
    reply(Value::Object(out))
}

fn feed_refresh(st: &AppState, name: &str) -> Reply {
    let kind =
        Kind::from_name(name).ok_or_else(|| detail(StatusCode::NOT_FOUND, "unknown feed"))?;
    if feeds::url(&st.cfg, kind).is_empty() {
        return Err(detail(
            StatusCode::BAD_REQUEST,
            "feed is turned off (its URL setting is empty)",
        ));
    }
    if let Err(e) = feeds::refresh(&st.cfg, kind, &st.fetch) {
        feeds::record_error(&st.cfg, kind, &format!("{e:#}"))?;
        return Err(ApiError::Detail(
            StatusCode::BAD_GATEWAY,
            format!("download failed: {e:#}"),
        ));
    }
    let status = feeds::status(&st.cfg, kind)?;
    reply(serde_json::to_value(status).map_err(anyhow::Error::from)?)
}

fn list_ads_allow(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    let list = rows(
        &db,
        "SELECT domain, added_at FROM ads_allow ORDER BY domain",
        [],
    )?;
    reply(Value::Array(list))
}

/// The body of both "ban a domain" and "allow an ad domain".
fn domain_body(body: Body) -> Result<(String, String), ApiError> {
    let mut f = Fields::new(body)?;
    let domain = f.string("domain", None, None);
    let reason = f.string("reason", Some("manual"), None);
    f.finish()?;
    Ok((domain, reason))
}

fn without_www(domain: &str) -> &str {
    domain.strip_prefix("www.").unwrap_or(domain)
}

fn add_ads_allow(st: &AppState, body: Body) -> Reply {
    let (domain, _) = domain_body(body)?;
    let domain = domain.trim().to_lowercase();
    let domain = without_www(&domain);
    if domain.is_empty() {
        return Err(detail(StatusCode::BAD_REQUEST, "domain required"));
    }
    let mut db = db::open(&st.cfg)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO ads_allow VALUES (?, ?)",
        params![domain, now()],
    )?;
    feeds::bump_rev(&tx)?;
    tx.commit()?;
    ok()
}

fn remove_ads_allow(st: &AppState, domain: &str) -> Reply {
    let mut db = db::open(&st.cfg)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "DELETE FROM ads_allow WHERE domain = ?",
        [domain.to_lowercase()],
    )?;
    feeds::bump_rev(&tx)?;
    tx.commit()?;
    ok()
}

fn list_banned(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    let list = rows(
        &db,
        "SELECT domain, reason, added_at FROM banned_domains ORDER BY domain",
        [],
    )?;
    reply(Value::Array(list))
}

fn ban(st: &AppState, body: Body) -> Reply {
    let (domain, reason) = domain_body(body)?;
    let entry = ban::normalize(&domain).map_err(|e| detail(StatusCode::BAD_REQUEST, e))?;
    let db = db::open(&st.cfg)?;
    // One ban per address, whatever its case.
    db.execute("DELETE FROM banned_domains WHERE lower(domain) = lower(?)", [&entry])?;
    db.execute(
        "INSERT OR REPLACE INTO banned_domains VALUES (?,?,?)",
        params![entry, reason, now()],
    )?;
    // The ban is saved, but an allow-list entry still wins; say so rather than look broken.
    match allowed_by(&db, ban::host(&entry))? {
        Some(pattern) => {
            reply(json!({ "ok": true, "entry": entry, "allowed_by": pattern }))
        }
        None => reply(json!({ "ok": true, "entry": entry })),
    }
}

fn list_allowed(st: &AppState) -> Reply {
    let db = db::open(&st.cfg)?;
    let list = rows(
        &db,
        "SELECT pattern, added_at FROM allow_domains ORDER BY pattern",
        [],
    )?;
    reply(Value::Array(list))
}

fn add_allowed(st: &AppState, body: Body) -> Reply {
    let mut f = Fields::new(body)?;
    let domain = f.string("domain", None, None);
    f.finish()?;
    let pattern =
        allow::normalize(&domain).map_err(|e| detail(StatusCode::BAD_REQUEST, e))?;
    let db = db::open(&st.cfg)?;
    db.execute(
        "INSERT OR REPLACE INTO allow_domains VALUES (?, ?)",
        params![pattern, now()],
    )?;
    reply(json!({ "ok": true, "pattern": pattern }))
}

fn remove_allowed(st: &AppState, pattern: &str) -> Reply {
    let db = db::open(&st.cfg)?;
    db.execute(
        "DELETE FROM allow_domains WHERE pattern = ?",
        [pattern.to_lowercase()],
    )?;
    ok()
}

fn unban(st: &AppState, domain: &str) -> Reply {
    let db = db::open(&st.cfg)?;
    db.execute(
        "DELETE FROM banned_domains WHERE lower(domain) = lower(?)",
        [domain],
    )?;
    ok()
}

fn events(st: &AppState, query: &HashMap<String, String>) -> Reply {
    use rusqlite::types::Value as Sql;

    let mut errors = Vec::new();
    let mut limit = Some(100);
    if let Some(raw) = query.get("limit") {
        match parse_int(raw) {
            Some((_, Some(n))) => limit = Some(n.min(2000)),
            Some((false, None)) => limit = Some(2000),
            // Too negative for SQLite: a server error, as before.
            Some((true, None)) => limit = None,
            None => errors.push(problem(
                "int_parsing",
                json!(["query", "limit"]),
                "Input should be a valid integer, unable to parse string as an integer",
            )),
        }
    }
    let mut days = None;
    if let Some(raw) = query.get("days") {
        match parse_float(raw) {
            Some(d) => days = Some(d),
            None => errors.push(float_problem("days")),
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::Invalid(errors));
    }
    let limit = limit.ok_or_else(|| anyhow::anyhow!("limit out of range"))?;

    let mut sql = format!(
        "SELECT e.*, d.name AS device_name, \
           CASE WHEN c.id IS NULL THEN NULL ELSE {} END AS computer \
         FROM events e LEFT JOIN devices d ON d.id = e.device_id \
         LEFT JOIN computers c ON c.id = e.computer_id",
        computer_label("c")
    );
    let mut wheres = Vec::new();
    let mut args = Vec::new();
    if let Some(verdict) = query.get("verdict").filter(|v| !v.is_empty()) {
        wheres.push("e.verdict = ?");
        args.push(Sql::Text(verdict.clone()));
    }
    if let Some(days) = days.filter(|d| *d != 0.0) {
        wheres.push("e.ts > ?");
        args.push(Sql::Real(now() - days * 86400.0));
    }
    if !wheres.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&wheres.join(" AND "));
    }
    sql.push_str(" ORDER BY e.ts DESC LIMIT ?");
    args.push(Sql::Integer(limit));
    let db = db::open(&st.cfg)?;
    reply(Value::Array(rows(&db, &sql, params_from_iter(args))?))
}

fn stats(st: &AppState, query: &HashMap<String, String>) -> Reply {
    let days = match query.get("days") {
        Some(raw) => {
            parse_float(raw).ok_or_else(|| ApiError::Invalid(vec![float_problem("days")]))?
        }
        None => 1.0,
    };
    let since = now() - days * 86400.0;
    let db = db::open(&st.cfg)?;
    let mut period = json!({ "allow": 0, "warn": 0, "block": 0 });
    for row in rows(
        &db,
        "SELECT verdict, COUNT(*) n FROM events WHERE ts > ? GROUP BY verdict",
        [since],
    )? {
        if let Some(slot) = row["verdict"].as_str().and_then(|v| period.get_mut(v)) {
            *slot = row["n"].clone();
        }
    }
    let top = rows(
        &db,
        "SELECT domain, COUNT(*) n FROM events WHERE ts > ? AND verdict != 'allow' GROUP BY domain ORDER BY n DESC LIMIT 5",
        [since],
    )?;
    reply(json!({
        "period": period,
        "top_domains": top,
        "alert_channels": st.alerts.configured(),
        "offline_minutes": st.cfg.offline_minutes,
    }))
}

fn test_alert(st: &AppState) -> Reply {
    let channels = st.alerts.configured();
    if channels.is_empty() {
        return Err(detail(
            StatusCode::BAD_REQUEST,
            "no alert channel configured",
        ));
    }
    st.alerts.send(
        "Shepherd test alert",
        "If you can read this, alerts are working.",
        "default",
    );
    reply(json!({ "sent_to": channels }))
}
