//! Dashboard (`gymclaw dashboard`).
//!
//! Serves the frontend in `web/` (embedded, minified & pre-compressed in release builds with
//! content-hashed immutable URLs and ETags, plus `web/sw.js`, which opens the app from cache), exercise
//! SVGs, `/api/state` (full snapshot; its slow parts are cached until the next commit, see `state`),
//! `/api/today` (lightweight cold-boot snapshot), `/api/live` (3 s mid-workout poll),
//! `/api/catalog` and `/export.csv` (every logged set, `import::export_csv`). The
//! only writes are `DASHBOARD_TOOLS` (`POST /api/<tool>`), so the owner can edit what the agent
//! remembers and built, and plan targets, and `POST /api/coach`, the live workout's buttons and typed
//! sets (`coach::app_tap`; the bot then shows the step in the chat). Only the allowed Host (or loopback) gets an answer, so DNS
//! rebinding can't read it, and writes need a same-origin JSON request.
pub mod state;

use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};

use crate::error::Result;
use crate::time::Ts;

const ASSETS: [(&str, &[u8], &str); 9] = [
    ("/", include_bytes!("../../web/index.html"), "text/html"),
    ("/styles.css", include_bytes!("../../web/styles.css"), "text/css"),
    ("/app.js", include_bytes!("../../web/app.js"), "text/javascript"),
    ("/extra.js", include_bytes!("../../web/extra.js"), "text/javascript"),
    ("/favicon.svg", include_bytes!("../../web/favicon.svg"), "image/svg+xml"),
    // Home screen icon: iOS ignores SVG icons and falls back to a letter without it.
    ("/apple-touch-icon.png", include_bytes!("../../web/apple-touch-icon.png"), "image/png"),
    (
        "/fonts/BarlowCondensed-SemiBold.woff2",
        include_bytes!("../../web/fonts/BarlowCondensed-SemiBold.woff2"),
        "font/woff2",
    ),
    ("/fonts/DM-Sans.woff2", include_bytes!("../../web/fonts/DM-Sans.woff2"), "font/woff2"),
    // Release builds only (`public_response`): a debug build caching the shell would hide edits to web/.
    ("/sw.js", include_bytes!("../../web/sw.js"), "text/javascript"),
];

/// Tools the dashboard may call: note edits and turning the agent's extensions off, on or back
/// (Memory), plan targets (Exercises) and fixing a logged set (the live workout). They run exactly as
/// the agent's calls do, with the same validation; extension changes are recorded as the owner's.
const DASHBOARD_TOOLS: [&str; 10] = [
    "note_add",
    "note_edit",
    "note_delete",
    "extension_edit",
    "template_edit_exercise",
    "set_edit",
    "body_log",
    "profile_update",
    "runtime_pause",
    "runtime_resume",
];
/// The only exercise fields the dashboard may change. An id, name or picture change would cut an
/// exercise off from its history, so those stay with the agent.
const TARGET_FIELDS: [&str; 5] = ["target_weight", "working_sets", "rep_min", "rep_max", "rest_seconds"];
/// The only profile fields the Settings tab edits directly.
const PROFILE_FIELDS: [&str; 3] = ["weight_unit", "rest_seconds", "timezone"];

/// A plan edit that touches only targets: no reordering, no other fields.
fn targets_only(args: &serde_json::Value) -> bool {
    args.get("position").is_none_or(serde_json::Value::is_null)
        && args
            .get("changes")
            .and_then(|c| c.as_object())
            .is_some_and(|c| c.keys().all(|k| TARGET_FIELDS.contains(&k.as_str())))
}

/// Optional Telegram Mini App auth (`TELEGRAM_BOT_TOKEN` + `GYMCLAW_TELEGRAM_USER_ID`).
/// Enforced on every `/api/*` and `/export.csv` request whenever configured (`None` only for local dev).
#[derive(Clone)]
pub struct WebAuth {
    pub bot_token: String,
    pub owner_id: i64,
}

struct App {
    db_path: PathBuf,
    data_dir: PathBuf,
    hosts: Vec<String>,
    auth: Option<WebAuth>,
}

/// RFC 2104 HMAC-SHA256 over `sha2::Sha256` (no extra crate).
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex_str = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
                out.push(u8::from_str_radix(hex_str, 16).ok()?);
                i += 3;
            }
            b'%' => return None,
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Verify Telegram Mini App `initData` (HMAC-SHA256 with `WebAppData` + bot token, auth_date within
/// `max_age_secs`) and return the verified Telegram user id.
pub fn verified_telegram_user_id(init_data: &str, bot_token: &str, now: Ts, max_age_secs: i64) -> Option<i64> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut hash_hex: Option<String> = None;
    for part in init_data.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = part.split_once('=')?;
        let (k, v) = (percent_decode(k)?, percent_decode(v)?);
        if k == "hash" {
            hash_hex = Some(v);
        } else {
            pairs.push((k, v));
        }
    }
    let hash_bytes = hash_hex.and_then(|h| hex::decode(h).ok())?;
    let auth_date: i64 = pairs.iter().find(|(k, _)| k == "auth_date").and_then(|(_, v)| v.parse().ok())?;
    let age = now.0.as_second() - auth_date;
    if !(-300..=max_age_secs).contains(&age) {
        return None;
    }
    let user_id = pairs
        .iter()
        .find(|(k, _)| k == "user")
        .and_then(|(_, v)| serde_json::from_str::<serde_json::Value>(v).ok())
        .and_then(|u| u["id"].as_i64())?;
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    let check_string = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
    let secret = hmac_sha256(b"WebAppData", bot_token.as_bytes());
    let expected = hmac_sha256(&secret, check_string.as_bytes());
    ct_eq(&expected, &hash_bytes).then_some(user_id)
}

/// Verify Telegram Mini App `initData` against `auth.bot_token` and `auth.owner_id`.
pub fn verify_telegram_init_data(init_data: &str, auth: &WebAuth, now: Ts, max_age_secs: i64) -> bool {
    verified_telegram_user_id(init_data, &auth.bot_token, now, max_age_secs) == Some(auth.owner_id)
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    query?.split('&').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        (k == key).then(|| percent_decode(v)).flatten()
    })
}

fn authorized(auth: Option<&WebAuth>, headers: &HeaderMap, query: Option<&str>, allow_query: bool) -> bool {
    let Some(auth) = auth else { return true };
    if let Some(data) = headers.get("x-telegram-init-data").and_then(|v| v.to_str().ok()) {
        return verify_telegram_init_data(data, auth, Ts::now(), 86_400);
    }
    // Query-param auth (CSV download) uses a shorter 5-min window to limit URL log exposure.
    if allow_query && let Some(data) = query_param(query, "init_data") {
        return verify_telegram_init_data(&data, auth, Ts::now(), 300);
    }
    false
}

fn ics_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace(';', "\\;").replace(',', "\\,").replace('\n', "\\n")
}

fn ics_utc(ts: Ts) -> String {
    ts.0.strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// Read-only RFC 5545 calendar feed of non-cancelled planned sessions (past 30 days through future).
fn render_ics(db: &crate::db::Connection, now: Ts) -> Result<String> {
    use crate::db::models::PlannedSession;
    use crate::domain::calendar::workout_name;
    let profile = crate::domain::profile::get_profile(db)?;
    let cutoff = now - jiff::SignedDuration::from_hours(24 * 30);
    let sessions = PlannedSession::select(
        db,
        "WHERE status NOT IN ('CANCELLED', 'SKIPPED', 'MISSED') AND planned_end_at >= ?1 ORDER BY planned_start_at",
        [cutoff],
    )?;
    let stamp = ics_utc(now);
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "VERSION:2.0".into(),
        "PRODID:-//gymclaw//Workouts//EN".into(),
        "X-WR-CALNAME:gymclaw".into(),
        "METHOD:PUBLISH".into(),
    ];
    for s in sessions {
        let summary = workout_name(&s);
        let plan_lines = crate::domain::preview::plan_lines(db, &s).unwrap_or_default();
        lines.push("BEGIN:VEVENT".into());
        lines.push(format!("UID:{}@gymclaw", s.id));
        lines.push(format!("DTSTAMP:{stamp}"));
        lines.push(format!("DTSTART:{}", ics_utc(s.planned_start_at)));
        lines.push(format!("DTEND:{}", ics_utc(s.planned_end_at)));
        lines.push(format!("SUMMARY:{}", ics_escape(&summary)));
        if let Some(addr) = profile.gym_address.as_deref().filter(|a| !a.is_empty()) {
            lines.push(format!("LOCATION:{}", ics_escape(addr)));
        }
        if !plan_lines.is_empty() {
            lines.push(format!("DESCRIPTION:{}", ics_escape(&plan_lines.join("\n"))));
        }
        lines.push("END:VEVENT".into());
    }
    lines.push("END:VCALENDAR".into());
    Ok(format!("{}\r\n", lines.join("\r\n")))
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(',').any(|part| {
            let mut segs = part.split(';');
            if !segs.next().is_some_and(|enc| enc.trim().eq_ignore_ascii_case("gzip")) {
                return false;
            }
            for param in segs {
                if let Some((k, val)) = param.split_once('=')
                    && k.trim().eq_ignore_ascii_case("q")
                {
                    return val.trim().parse::<f32>().is_ok_and(|q| q > 0.0);
                }
            }
            true
        })
    })
}

fn is_compressible(mime: &str) -> bool {
    mime.starts_with("text/") || mime == "application/json" || mime == "image/svg+xml"
}

fn gzip_bytes(bytes: &[u8], level: Compression) -> Option<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(bytes.len() / 3), level);
    enc.write_all(bytes).ok()?;
    enc.finish().ok()
}

/// Strip delimited block comments (`/* … */` or `<!-- … -->`) and leading/trailing line whitespace.
fn strip_block_comments(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open) {
        out.push_str(&rest[..start]);
        match rest[start + open.len()..].find(close) {
            Some(end) => rest = &rest[start + open.len() + end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

fn minify_css(input: &str) -> String {
    let stripped = strip_block_comments(input, "/*", "*/");
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    let mut in_str: Option<char> = None;
    for ch in stripped.chars() {
        if let Some(q) = in_str {
            out.push(ch);
            if ch == q {
                in_str = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            if prev_space {
                out.push(' ');
                prev_space = false;
            }
            in_str = Some(ch);
            out.push(ch);
            continue;
        }
        if ch.is_whitespace() {
            prev_space = true;
            continue;
        }
        if matches!(ch, '{' | '}' | ';') {
            prev_space = false;
            out.push(ch);
            continue;
        }
        if prev_space && !out.ends_with(['{', '}', ';', ',']) {
            out.push(' ');
        }
        prev_space = false;
        out.push(ch);
    }
    out
}

fn minify_html(input: &str) -> String {
    strip_block_comments(input, "<!--", "-->")
}

/// Strip full-line `//` comments, top-level `/* … */` comment blocks, and line indentation from JS
/// without touching strings or regex literals. Assumes `web/app.js` has no multi-line template
/// literals whose leading whitespace or `//`-prefixed lines are significant.
fn minify_js(input: &str) -> String {
    let mut out = Vec::new();
    let mut in_block = false;
    for raw in input.lines() {
        let line = raw.trim();
        if in_block {
            if let Some(end) = line.find("*/") {
                in_block = false;
                let tail = line[end + 2..].trim();
                if !tail.is_empty() && !tail.starts_with("//") {
                    out.push(tail);
                }
            }
            continue;
        }
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some(after_open) = line.strip_prefix("/*") {
            if let Some(end) = after_open.find("*/") {
                let tail = after_open[end + 2..].trim();
                if !tail.is_empty() && !tail.starts_with("//") {
                    out.push(tail);
                }
            } else {
                in_block = true;
            }
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

fn short_hash(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(&digest[..6])
}

fn csp_sha256(bytes: &[u8]) -> String {
    use base64::Engine;
    format!("'sha256-{}'", base64::engine::general_purpose::STANDARD.encode(Sha256::digest(bytes)))
}

fn weak_etag(tag: &str) -> String {
    format!("W/\"{tag}\"")
}

fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(inm) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let bare = etag.strip_prefix("W/").unwrap_or(etag);
    inm.split(',').any(|item| {
        let item = item.trim();
        item == "*" || item == etag || item.strip_prefix("W/").unwrap_or(item) == bare
    })
}

fn set_security_headers(headers: &mut HeaderMap) {
    let set = |h: &mut HeaderMap, k, v: &str| {
        h.insert(k, HeaderValue::from_str(v).expect("header value"));
    };
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::HeaderName::from_static("cross-origin-resource-policy"), "same-origin");
    set(
        headers,
        header::CONTENT_SECURITY_POLICY,
        // telegram.org: the Mini App SDK (index.html), which Telegram asks apps to load from there.
        // data: in img-src allows tiny inline blurred exercise placeholders (LQIP) with no extra requests.
        "default-src 'self'; style-src 'self'; script-src 'self' https://telegram.org; connect-src 'self'; img-src 'self' data:; font-src 'self'; frame-ancestors https://web.telegram.org",
    );
}

fn reply(status: StatusCode, body: Vec<u8>, mime: &str) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    let content_type = if is_compressible(mime) { format!("{mime}; charset=utf-8") } else { mime.to_string() };
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_str(&content_type).expect("content-type"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    set_security_headers(headers);
    response
}

fn reply_cached(
    req_headers: &HeaderMap,
    body: Vec<u8>,
    precompressed: Option<&[u8]>,
    mime: &str,
    cache_control: &'static str,
    etag_seed: Option<&[u8]>,
) -> Response {
    let etag = weak_etag(&short_hash(etag_seed.unwrap_or(&body)));
    let (mut response, encoded) = if etag_matches(req_headers, &etag) {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NOT_MODIFIED;
        set_security_headers(r.headers_mut());
        (r, false)
    } else {
        let want_gz = is_compressible(mime) && body.len() >= 256 && accepts_gzip(req_headers);
        let (payload, encoded) = if want_gz {
            if let Some(gz) = precompressed {
                (gz.to_vec(), true)
            } else if let Some(gz) = gzip_bytes(&body, Compression::default()) {
                (gz, true)
            } else {
                (body, false)
            }
        } else {
            (body, false)
        };
        (reply(StatusCode::OK, payload, mime), encoded)
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache_control));
    headers.insert(header::ETAG, HeaderValue::from_str(&etag).expect("etag"));
    if is_compressible(mime) {
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if encoded {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

/// What a snapshot's ETag hashes: its JSON after the leading `"captured_at"` (snapshots put it first),
/// so an unchanged poll is a 0-byte `304 Not Modified` instead of the whole snapshot again.
fn etag_seed(body: &[u8]) -> &[u8] {
    match body.strip_prefix(b"{\"captured_at\":") {
        Some(rest) => rest.iter().position(|&b| b == b',').map_or(rest, |i| &rest[i..]),
        None => body,
    }
}

fn error(status: StatusCode) -> Response {
    reply(status, status.canonical_reason().unwrap_or("").as_bytes().to_vec(), "text/plain")
}

async fn handle(State(app): State<Arc<App>>, request: Request) -> Response {
    handle_request(app.db_path.clone(), app.data_dir.clone(), &app.hosts, app.auth.as_ref(), request).await
}

/// Handle one dashboard HTTP request against the given DB and data directory.
pub async fn handle_request(
    db_path: PathBuf,
    data_dir: PathBuf,
    hosts: &[String],
    auth: Option<&WebAuth>,
    request: Request,
) -> Response {
    if let Some(response) = serve_public(hosts, &request) {
        return response;
    }
    let headers = request.headers();
    if request.method() == Method::POST {
        if !authorized(auth, headers, request.uri().query(), false) {
            return error(StatusCode::UNAUTHORIZED);
        }
        let Some(tool) = request
            .uri()
            .path()
            .strip_prefix("/api/")
            .filter(|t| *t == "coach" || DASHBOARD_TOOLS.contains(t))
            .map(String::from)
        else {
            return error(StatusCode::NOT_FOUND);
        };
        // A cross-site page can only send JSON after a CORS preflight, which is never answered.
        let json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        let same_origin = headers.get("sec-fetch-site").is_none_or(|v| v == "same-origin");
        if !json || !same_origin {
            return error(StatusCode::FORBIDDEN);
        }
        let Ok(body) = axum::body::to_bytes(request.into_body(), 8192).await else {
            return error(StatusCode::PAYLOAD_TOO_LARGE);
        };
        let Ok(args) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return error(StatusCode::BAD_REQUEST);
        };
        if tool == "template_edit_exercise" && !targets_only(&args) {
            return error(StatusCode::FORBIDDEN);
        }
        // The app fixes a set's numbers; moving, retyping or deleting one stays with the agent.
        if tool == "set_edit" && ["warmup", "exercise", "delete"].iter().any(|k| args.get(k).is_some()) {
            return error(StatusCode::FORBIDDEN);
        }
        // The app logs one typed weigh-in (`kg` only), never photo paths or backfill batches.
        if tool == "body_log" {
            let valid = args.get("entries").and_then(|e| e.as_array()).is_some_and(|es| {
                es.len() == 1 && es[0].as_object().is_some_and(|o| o.len() == 1 && o.contains_key("kg"))
            });
            if !valid {
                return error(StatusCode::FORBIDDEN);
            }
        }
        // Settings edits only weight_unit and rest_seconds; schedule constraints stay with the agent.
        if tool == "profile_update" {
            let valid = args
                .get("changes")
                .and_then(|c| c.as_object())
                .is_some_and(|c| !c.is_empty() && c.keys().all(|k| PROFILE_FIELDS.contains(&k.as_str())));
            if !valid {
                return error(StatusCode::FORBIDDEN);
            }
        }
        // The app toggles reminders only; crowd polling stays with the agent.
        if tool == "runtime_resume" && args.get("crowd_polling").is_some_and(|v| !v.is_null()) {
            return error(StatusCode::FORBIDDEN);
        }
        let recipient = auth.map(|a| a.owner_id.to_string());
        let result = tokio::task::spawn_blocking(move || {
            crate::db::in_tx(&mut crate::db::open(&db_path)?, |db| {
                let request_id = format!("dashboard:{}", crate::db::new_id());
                if tool == "coach" {
                    let view = if let Some(template_id) = args["start_template"].as_str() {
                        crate::domain::coach::app_start_template(db, template_id, Ts::now(), &request_id)?
                    } else {
                        let data = args["data"].as_str().unwrap_or_default();
                        crate::domain::coach::app_tap(db, data, Ts::now(), &request_id)?
                    };
                    return Ok(serde_json::json!({"ack": view.ack}));
                }
                let mut cx = crate::tools::Ctx {
                    db,
                    now: Ts::now(),
                    request_id,
                    data_dir: &data_dir,
                    recipient: recipient.clone(),
                    effects: vec![],
                };
                let result = crate::tools::call(&mut cx, &tool, args.clone())?;
                if tool == "set_edit" {
                    // The chat saw the old number on the set's card: it gets a note with the fixed one.
                    crate::domain::coach::app_fixed(db, args["set_id"].as_str().unwrap_or_default(), Ts::now())?;
                }
                Ok(result)
            })
        })
        .await;
        return match result {
            Ok(Ok(data)) => reply(StatusCode::OK, serde_json::to_vec(&data).unwrap_or_default(), "application/json"),
            Ok(Err(e @ crate::error::Error::Domain { .. })) => {
                reply(StatusCode::BAD_REQUEST, e.to_json().to_string().into_bytes(), "application/json")
            }
            Ok(Err(e)) => {
                tracing::warn!("dashboard write: {} {e}", e.code());
                error(StatusCode::SERVICE_UNAVAILABLE)
            }
            Err(e) => {
                tracing::warn!("dashboard write panicked: {e}");
                error(StatusCode::SERVICE_UNAVAILABLE)
            }
        };
    }
    if request.method() != Method::GET {
        return error(StatusCode::METHOD_NOT_ALLOWED);
    }
    let path = request.uri().path();
    let query = request.uri().query();
    if let Some(token) = path.strip_prefix("/calendar/").and_then(|p| p.strip_suffix(".ics")) {
        let token = token.to_string();
        let result = tokio::task::spawn_blocking(move || {
            let db = crate::db::open_readonly(&db_path)?;
            let Some(expected) = crate::domain::profile::ics_token(&db)? else { return Ok(None) };
            if !ct_eq(expected.as_bytes(), token.as_bytes()) {
                return Ok(None);
            }
            Ok::<_, crate::error::Error>(Some(render_ics(&db, Ts::now())?))
        })
        .await;
        return match result {
            Ok(Ok(Some(ics))) => reply(StatusCode::OK, ics.into_bytes(), "text/calendar"),
            Ok(Ok(None)) => error(StatusCode::NOT_FOUND),
            _ => error(StatusCode::SERVICE_UNAVAILABLE),
        };
    }
    if (path.starts_with("/api/") || path == "/export.csv") && !authorized(auth, headers, query, path == "/export.csv")
    {
        return error(StatusCode::UNAUTHORIZED);
    }
    type Build = fn(&crate::db::Connection, Ts) -> crate::error::Result<Vec<u8>>;
    let build: Option<(&'static str, Build, bool)> = match path {
        "/api/state" => Some(("state", state::snapshot, true)),
        "/api/today" => Some(("today", |db, now| Ok(serde_json::to_vec(&state::today_snapshot(db, now)?)?), true)),
        "/api/live" => Some(("live", |db, now| Ok(serde_json::to_vec(&state::live_snapshot(db, now)?)?), false)),
        _ => None,
    };
    if let Some((name, build, cacheable)) = build {
        let req_headers = headers.clone();
        let result = tokio::task::spawn_blocking(move || {
            let now = Ts::now();
            if cacheable {
                return cached_snapshot(name, &db_path, now, build);
            }
            let db = crate::db::open_readonly(&db_path)?;
            let body = build(&db, now)?;
            let tag = short_hash(etag_seed(&body));
            Ok::<_, crate::error::Error>(Arc::new(CachedSnapshot { body, gzip: None, tag }))
        })
        .await;
        return match result {
            Ok(Ok(snap)) => reply_cached(
                &req_headers,
                snap.body.clone(),
                snap.gzip.as_deref(),
                "application/json",
                "private, no-cache, must-revalidate",
                Some(snap.tag.as_bytes()),
            ),
            Ok(Err(e)) => {
                tracing::warn!("dashboard {name}: {} {e}", e.code());
                error(StatusCode::SERVICE_UNAVAILABLE)
            }
            Err(e) => {
                tracing::warn!("dashboard {name} panicked: {e}");
                error(StatusCode::SERVICE_UNAVAILABLE)
            }
        };
    }
    if path == "/export.csv" {
        let result = tokio::task::spawn_blocking(move || {
            crate::domain::import::export_csv(&crate::db::open_readonly(&db_path)?)
        })
        .await;
        return match result {
            Ok(Ok(csv)) => {
                let mut response = reply(StatusCode::OK, csv.into_bytes(), "text/csv");
                let name = HeaderValue::from_static("attachment; filename=\"gymclaw-sets.csv\"");
                response.headers_mut().insert(header::CONTENT_DISPOSITION, name);
                response
            }
            _ => error(StatusCode::SERVICE_UNAVAILABLE),
        };
    }
    if path == "/api/catalog" {
        static CATALOG_BYTES: LazyLock<(Vec<u8>, Option<Vec<u8>>)> = LazyLock::new(|| {
            let body = serde_json::to_vec(&state::catalog()).unwrap_or_default();
            let gz = gzip_bytes(&body, Compression::best());
            (body, gz)
        });
        let (body, gz) = &*CATALOG_BYTES;
        return reply_cached(headers, body.clone(), gz.as_deref(), "application/json", "private, max-age=86400", None);
    }
    error(StatusCode::NOT_FOUND)
}

struct CachedSnapshot {
    body: Vec<u8>,
    gzip: Option<Vec<u8>>,
    tag: String,
}

struct SnapshotSlot {
    path: PathBuf,
    probe: crate::db::Connection,
    key: (i64, i64),
    snap: Arc<CachedSnapshot>,
}

static SNAPSHOT_CACHE: LazyLock<std::sync::Mutex<HashMap<&'static str, SnapshotSlot>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Cache serialized + pre-gzipped `/api/state` and `/api/today` snapshots until SQLite's
/// `PRAGMA data_version` advances (any commit) or the wall-clock minute ticks over.
fn cached_snapshot(
    name: &'static str,
    db_path: &Path,
    now: Ts,
    build: fn(&crate::db::Connection, Ts) -> crate::error::Result<Vec<u8>>,
) -> crate::error::Result<Arc<CachedSnapshot>> {
    let minute = now.0.as_second().div_euclid(60);
    let slot = {
        let mut map = SNAPSHOT_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(name).filter(|s| s.path == db_path)
    };
    let probe = match slot {
        Some(slot) => {
            let version: i64 = slot.probe.query_row("PRAGMA data_version", [], |r| r.get(0))?;
            if slot.key == (version, minute) {
                let snap = slot.snap.clone();
                SNAPSHOT_CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(name, slot);
                return Ok(snap);
            }
            slot.probe
        }
        None => crate::db::open_readonly(db_path)?,
    };
    let version: i64 = probe.query_row("PRAGMA data_version", [], |r| r.get(0))?;
    let body = build(&probe, now)?;
    let tag = short_hash(etag_seed(&body));
    let gzip = (body.len() >= 256).then(|| gzip_bytes(&body, Compression::default())).flatten();
    let snap = Arc::new(CachedSnapshot { body, gzip, tag });
    SNAPSHOT_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(name, SnapshotSlot { path: db_path.to_path_buf(), probe, key: (version, minute), snap: snap.clone() });
    Ok(snap)
}

fn host_allowed(hosts: &[String], headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let cross_site = headers.get("sec-fetch-site").is_some_and(|v| v == "cross-site");
    hosts.iter().any(|h| h == host) && !cross_site
}

struct PreparedAsset {
    body: Vec<u8>,
    gzip: Option<Vec<u8>>,
    hash: String,
    mime: &'static str,
    csp: Option<String>,
}

fn build_assets() -> HashMap<&'static str, PreparedAsset> {
    let mut raw: HashMap<&'static str, (Vec<u8>, &'static str)> =
        ASSETS.iter().map(|(route, embedded, mime)| (*route, (asset(route, embedded), *mime))).collect();

    // Hash leaf assets first so CSS can version font URLs and HTML can inline CSS and version JS/icon URLs.
    // Skip minification in debug builds so DevTools line numbers match `web/` on disk.
    let minify = !cfg!(debug_assertions);
    let font_barlow_hash = short_hash(&raw["/fonts/BarlowCondensed-SemiBold.woff2"].0);
    let font_dm_hash = short_hash(&raw["/fonts/DM-Sans.woff2"].0);
    if let Some((css_bytes, _)) = raw.get_mut("/styles.css")
        && let Ok(css) = String::from_utf8(css_bytes.clone())
    {
        let base = if minify { minify_css(&css) } else { css };
        let versioned = base
            .replace(
                "/fonts/BarlowCondensed-SemiBold.woff2",
                &format!("/fonts/BarlowCondensed-SemiBold.woff2?v={font_barlow_hash}"),
            )
            .replace("/fonts/DM-Sans.woff2", &format!("/fonts/DM-Sans.woff2?v={font_dm_hash}"));
        *css_bytes = versioned.into_bytes();
    }
    if minify {
        for route in ["/app.js", "/extra.js"] {
            if let Some((js_bytes, _)) = raw.get_mut(route)
                && let Ok(js) = String::from_utf8(js_bytes.clone())
            {
                *js_bytes = minify_js(&js).into_bytes();
            }
        }
    }

    let css_inline = String::from_utf8(raw["/styles.css"].0.clone()).unwrap_or_default();
    let js_inline = String::from_utf8(raw["/app.js"].0.clone()).unwrap_or_default();
    let extra_hash = short_hash(&raw["/extra.js"].0);
    let fav_hash = short_hash(&raw["/favicon.svg"].0);
    let icon_hash = short_hash(&raw["/apple-touch-icon.png"].0);
    let mut html_csp: Option<String> = None;
    if let Some((html_bytes, _)) = raw.get_mut("/")
        && let Ok(html) = String::from_utf8(html_bytes.clone())
    {
        let base = if minify { minify_html(&html) } else { html };
        let style_tag = format!("<style>{css_inline}</style>");
        let app_tag = format!("<script>{js_inline}</script>");
        let versioned = base
            .replace("<link rel=\"stylesheet\" href=\"/styles.css\">", &style_tag)
            .replace("<script src=\"/app.js\" defer></script>", &app_tag)
            .replace("data-extra=\"/extra.js\"", &format!("data-extra=\"/extra.js?v={extra_hash}\""))
            .replace("href=\"/favicon.svg\"", &format!("href=\"/favicon.svg?v={fav_hash}\""))
            .replace("href=\"/apple-touch-icon.png\"", &format!("href=\"/apple-touch-icon.png?v={icon_hash}\""));
        let style_hash = csp_sha256(css_inline.as_bytes());
        let app_hash = csp_sha256(js_inline.as_bytes());
        let boot_hash = versioned
            .split_once("<script id=\"boot-script\">")
            .and_then(|(_, rest)| rest.split_once("</script>"))
            .map(|(inner, _)| csp_sha256(inner.as_bytes()));
        let script_src = match boot_hash {
            Some(h) => format!("'self' {h} {app_hash} https://telegram.org"),
            None => format!("'self' {app_hash} https://telegram.org"),
        };
        html_csp = Some(format!(
            "default-src 'self'; style-src 'self' {style_hash}; script-src {script_src}; connect-src 'self'; img-src 'self' data:; font-src 'self'; frame-ancestors https://web.telegram.org"
        ));
        *html_bytes = versioned.into_bytes();
    }

    let level = if minify { Compression::best() } else { Compression::fast() };
    raw.into_iter()
        .map(|(route, (body, mime))| {
            let hash = short_hash(&body);
            let gzip = (is_compressible(mime) && body.len() >= 256).then(|| gzip_bytes(&body, level)).flatten();
            let csp = if route == "/" { html_csp.clone() } else { None };
            (route, PreparedAsset { body, gzip, hash, mime, csp })
        })
        .collect()
}

type CachedSvg = Arc<(Vec<u8>, Option<Vec<u8>>)>;

static RELEASE_ASSETS: LazyLock<HashMap<&'static str, PreparedAsset>> = LazyLock::new(build_assets);
static SVG_CACHE: LazyLock<std::sync::Mutex<HashMap<String, CachedSvg>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn cached_svg(slug: &str) -> Option<CachedSvg> {
    if let Ok(cache) = SVG_CACHE.lock()
        && let Some(hit) = cache.get(slug)
    {
        return Some(hit.clone());
    }
    let bytes = std::fs::read(crate::domain::illustrations::svg_path(slug)?).ok()?;
    let gz = (bytes.len() >= 256).then(|| gzip_bytes(&bytes, Compression::default())).flatten();
    let entry = Arc::new((bytes, gz));
    if let Ok(mut cache) = SVG_CACHE.lock() {
        cache.insert(slug.to_string(), entry.clone());
    }
    Some(entry)
}

fn public_response(path: &str, query: Option<&str>, req_headers: &HeaderMap) -> Option<Response> {
    if let Some(slug) = path.strip_prefix("/illustrations/").and_then(|p| p.strip_suffix(".svg")) {
        return Some(match cached_svg(slug) {
            Some(svg) => {
                // Without a cache, every dashboard redraw (each 10 s poll that changed the state) downloaded
                // every picture again. A redrawn picture shows within a day.
                reply_cached(
                    req_headers,
                    svg.0.clone(),
                    svg.1.as_deref(),
                    "image/svg+xml",
                    "private, max-age=86400",
                    None,
                )
            }
            _ => error(StatusCode::NOT_FOUND),
        });
    }
    let serve_prepared = |a: &PreparedAsset| {
        let cc = if path != "/" && query_param(query, "v").as_deref() == Some(a.hash.as_str()) {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache, must-revalidate"
        };
        let mut res = reply_cached(req_headers, a.body.clone(), a.gzip.as_deref(), a.mime, cc, None);
        if let Some(csp) = &a.csp {
            res.headers_mut().insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_str(csp).expect("csp"));
        }
        res
    };
    if cfg!(debug_assertions) {
        if path == "/sw.js" {
            return Some(error(StatusCode::NOT_FOUND));
        }
        let map = build_assets();
        map.get(path).map(serve_prepared)
    } else {
        RELEASE_ASSETS.get(path).map(serve_prepared)
    }
}

/// Serve static dashboard assets (HTML/CSS/JS/fonts and `/illustrations/*.svg`) without requiring
/// a database path, after enforcing the Host and `sec-fetch-site` checks. Returns `None` for
/// non-static or non-GET routes so the caller can forward them to `handle_request`.
pub fn serve_public(hosts: &[String], request: &Request) -> Option<Response> {
    if !host_allowed(hosts, request.headers()) {
        return Some(error(StatusCode::FORBIDDEN));
    }
    if request.method() != Method::GET {
        return None;
    }
    public_response(request.uri().path(), request.uri().query(), request.headers())
}

/// Release builds serve the copy embedded at compile time; debug builds read `web/` from disk, so an
/// edit shows on refresh. Only the routes in `ASSETS` are served either way.
fn asset(route: &str, embedded: &[u8]) -> Vec<u8> {
    if cfg!(debug_assertions) {
        let file = if route == "/" { "index.html" } else { &route[1..] };
        if let Ok(bytes) = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("web").join(file)) {
            return bytes;
        }
    }
    embedded.to_vec()
}

/// Build the dashboard axum `Router` without binding a TCP listener.
/// Requests whose `Host` header isn't in `hosts` are rejected.
pub fn router(db_path: PathBuf, data_dir: PathBuf, hosts: Vec<String>, auth: Option<WebAuth>) -> Router {
    Router::new().fallback(handle).with_state(Arc::new(App { db_path, data_dir, hosts, auth }))
}

/// Serve the dashboard: reads from a read-only connection, `DASHBOARD_TOOLS` writes through a writable one.
/// Requests whose Host isn't `allowed_host` are rejected.
pub async fn dashboard(
    db_path: PathBuf,
    data_dir: PathBuf,
    addr: SocketAddr,
    allowed_host: String,
    auth: Option<WebAuth>,
) -> Result<()> {
    let port = addr.port();
    let hosts = vec![format!("127.0.0.1:{port}"), format!("localhost:{port}"), allowed_host];
    let app = router(db_path.clone(), data_dir, hosts, auth);
    // Warm release assets, illustration catalog, and initial Today snapshot off the accept loop so
    // the very first cold Mini App open after a deploy hits warm caches immediately.
    tokio::task::spawn_blocking(move || {
        if !cfg!(debug_assertions) {
            let _ = &*RELEASE_ASSETS;
        }
        let _ = crate::domain::illustrations::catalog();
        let _ = cached_snapshot("today", &db_path, Ts::now(), |db, now| {
            Ok(serde_json::to_vec(&state::today_snapshot(db, now)?)?)
        });
    });
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("gymclaw dashboard: http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> Arc<App> {
        let (db_path, _) = crate::db::test::file();
        let data_dir = db_path.parent().unwrap().to_path_buf();
        Arc::new(App { db_path, data_dir, hosts: vec!["gym.example".into()], auth: None })
    }

    async fn req(
        app: &Arc<App>,
        method: Method,
        path: &str,
        host: &str,
        hdrs: &[(&str, &str)],
        body: &str,
    ) -> Response {
        let mut b = Request::builder().method(method).uri(path).header(header::HOST, host);
        for (k, v) in hdrs {
            b = b.header(*k, *v);
        }
        handle(State(app.clone()), b.body(Body::from(body.to_string())).unwrap()).await
    }

    async fn post(app: &Arc<App>, path: &str, body: &str, site: &str) -> Response {
        req(
            app,
            Method::POST,
            path,
            "gym.example",
            &[("content-type", "application/json"), ("sec-fetch-site", site)],
            body,
        )
        .await
    }

    async fn body_str(res: Response) -> String {
        String::from_utf8(axum::body::to_bytes(res.into_body(), 512 * 1024).await.unwrap().to_vec()).unwrap()
    }

    fn sign_init_data(bot_token: &str, user_id: i64, auth_date: i64) -> String {
        let user = format!(r#"{{"id":{user_id}}}"#);
        let secret = hmac_sha256(b"WebAppData", bot_token.as_bytes());
        let hash = hex::encode(hmac_sha256(&secret, format!("auth_date={auth_date}\nuser={user}").as_bytes()));
        let enc = user.replace('{', "%7B").replace('}', "%7D").replace('"', "%22").replace(':', "%3A");
        format!("auth_date={auth_date}&user={enc}&hash={hash}")
    }

    #[tokio::test]
    async fn telegram_init_data_auth_and_ics_export() {
        let (path, db) = crate::db::test::file();
        let _ = crate::domain::profile::get_profile(&db).unwrap();
        let token = crate::domain::profile::ics_token(&db).unwrap().unwrap();
        let mut session = crate::db::models::PlannedSession::new("2026-11-16".into(), None, false);
        (session.planned_start_at, session.planned_end_at) = (Ts::now(), Ts::now().mins(60));
        session.merge_plan(serde_json::json!({"template": {"name": "Push"}}));
        session.insert(&db).unwrap();

        let app = Arc::new(App {
            db_path: path.clone(),
            data_dir: path.parent().unwrap().to_path_buf(),
            hosts: vec!["127.0.0.1:8766".into(), "gym.example".into()],
            auth: Some(WebAuth { bot_token: "123:secret".into(), owner_id: 42 }),
        });
        assert_eq!(
            req(&app, Method::GET, "/api/state", "gym.example", &[], "").await.status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            req(&app, Method::GET, "/api/state", "127.0.0.1:8766", &[], "").await.status(),
            StatusCode::UNAUTHORIZED
        );

        let now_sec = Ts::now().0.as_second();
        let valid = sign_init_data("123:secret", 42, now_sec);
        let wrong = sign_init_data("123:secret", 99, now_sec);
        assert_eq!(
            req(&app, Method::GET, "/api/state", "gym.example", &[("x-telegram-init-data", &valid)], "").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            req(&app, Method::GET, "/api/state", "gym.example", &[("x-telegram-init-data", &wrong)], "").await.status(),
            StatusCode::UNAUTHORIZED
        );

        let expired = sign_init_data("123:secret", 42, now_sec - 90_000);
        let tampered = valid.replace("42", "43");
        assert!(!verify_telegram_init_data(&expired, app.auth.as_ref().unwrap(), Ts::now(), 86_400));
        assert!(!verify_telegram_init_data(&tampered, app.auth.as_ref().unwrap(), Ts::now(), 86_400));
        assert_eq!(verified_telegram_user_id(&valid, "123:secret", Ts::now(), 86_400), Some(42));

        // ICS feed authenticates via its secret token without initData.
        assert_eq!(
            req(&app, Method::GET, "/calendar/wrong.ics", "gym.example", &[], "").await.status(),
            StatusCode::NOT_FOUND
        );
        let ics = req(&app, Method::GET, &format!("/calendar/{token}.ics"), "gym.example", &[], "").await;
        assert_eq!(ics.status(), StatusCode::OK);
        let body = body_str(ics).await;
        assert!(body.contains("BEGIN:VCALENDAR") && body.contains("SUMMARY:Push"), "{body}");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn allowed_host_and_same_origin_csrf_guards() {
        let app = app();
        assert_eq!(req(&app, Method::GET, "/api/state", "gym.example", &[], "").await.status(), StatusCode::OK);
        assert_eq!(req(&app, Method::GET, "/api/state", "evil.example", &[], "").await.status(), StatusCode::FORBIDDEN);
        let index = req(&app, Method::GET, "/", "gym.example", &[], "").await;
        assert!(
            index.headers()[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("frame-ancestors https://web.telegram.org")
        );
        for bad in ["/../README.md", "/illustrations/../../README.svg", "/unknown"] {
            assert_eq!(
                req(&app, Method::GET, bad, "gym.example", &[], "").await.status(),
                StatusCode::NOT_FOUND,
                "{bad}"
            );
        }
        assert_eq!(req(&app, Method::POST, "/api/state", "gym.example", &[], "").await.status(), StatusCode::NOT_FOUND);

        let hosts = vec!["gym.example".to_string()];
        let mk = |u: &str, h: &str| {
            Request::builder().method(Method::GET).uri(u).header(header::HOST, h).body(Body::empty()).unwrap()
        };
        assert_eq!(serve_public(&hosts, &mk("/", "gym.example")).unwrap().status(), StatusCode::OK);
        assert_eq!(serve_public(&hosts, &mk("/", "evil.example")).unwrap().status(), StatusCode::FORBIDDEN);
        assert!(serve_public(&hosts, &mk("/api/state", "gym.example")).is_none());

        assert_eq!(
            post(&app, "/api/note_add", r#"{"kind":"owner","text":"hi"}"#, "cross-site").await.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            req(
                &app,
                Method::POST,
                "/api/note_add",
                "gym.example",
                &[("content-type", "text/plain"), ("sec-fetch-site", "same-origin")],
                r#"{"kind":"owner","text":"hi"}"#
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&app, "/api/sql_query", r#"{"sql":"SELECT 1"}"#, "same-origin").await.status(),
            StatusCode::NOT_FOUND
        );
        let _ = std::fs::remove_dir_all(app.db_path.parent().unwrap());
    }

    #[tokio::test]
    async fn dashboard_tool_and_field_allowlists_with_rollback() {
        let app = app();
        // Notes & extensions are allowlisted; invalid args hit tool validation (400), not 403/404.
        assert_eq!(
            post(&app, "/api/note_add", r#"{"kind":"owner","text":"Weighs in on Sundays"}"#, "same-origin")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            post(&app, "/api/note_edit", r#"{"id":99,"text":"x"}"#, "same-origin").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            post(&app, "/api/extension_edit", r#"{"id":99}"#, "same-origin").await.status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            crate::tools::meta::notes(&crate::db::open_readonly(&app.db_path).unwrap()).unwrap()[0].text,
            "Weighs in on Sundays"
        );

        // Targets: only target fields on the named variant; mid-tx abort rolls back cleanly.
        let press = |id: &str, name: &str, w: f64| serde_json::json!({"id": id, "name": name, "role": "legs", "guide_id": "leg-press", "target_weight": w});
        let legs: crate::domain::templates::Template = serde_json::from_value(serde_json::json!({
            "id": "legs", "name": "Legs", "source": "user",
            "exercises": [press("leg-press", "Leg press", 85.0), press("leg-press-45", "Leg press (45°)", 140.0)]
        }))
        .unwrap();
        let db = crate::db::open(&app.db_path).unwrap();
        crate::domain::templates::import_template(&db, &legs).unwrap();
        let edit = |c: &str| format!(r#"{{"template_id":"legs","exercise":"Leg press (45°)","changes":{c}}}"#);
        for bad in [r#"{"id":"x"}"#, r#"{"guide_id":null}"#, r#"{"name":"Squat"}"#] {
            assert_eq!(
                post(&app, "/api/template_edit_exercise", &edit(bad), "same-origin").await.status(),
                StatusCode::FORBIDDEN
            );
        }
        assert_eq!(
            post(
                &app,
                "/api/template_edit_exercise",
                r#"{"template_id":"legs","exercise":"Leg press (45°)","changes":{},"position":0}"#,
                "same-origin"
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(
                &app,
                "/api/template_edit_exercise",
                &edit(r#"{"target_weight":150,"rest_seconds":null}"#),
                "same-origin"
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            crate::domain::templates::get_template(&db, "legs")
                .unwrap()
                .exercises
                .iter()
                .map(|e| e.target_weight)
                .collect::<Vec<_>>(),
            [85.0, 150.0]
        );
        crate::db::models::PlannedSession::new("2026-11-16".into(), Some("legs".into()), false).insert(&db).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE UPDATE ON planned_session BEGIN SELECT RAISE(ABORT, 'disk full'); END",
        )
        .unwrap();
        let failed = post(&app, "/api/template_edit_exercise", &edit(r#"{"target_weight":160}"#), "same-origin").await;
        assert!(body_str(failed).await.contains("disk full"));
        assert_eq!(crate::domain::templates::get_template(&db, "legs").unwrap().exercises[1].target_weight, 150.0);

        // Field guards on body_log, runtime_resume, profile_update, and set_edit.
        assert_eq!(
            post(&app, "/api/body_log", r#"{"entries":[{"kg":80,"photo":"/etc/passwd"}]}"#, "same-origin")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&app, "/api/body_log", r#"{"entries":[{"kg":80.5}]}"#, "same-origin").await.status(),
            StatusCode::OK
        );
        assert_eq!(
            post(&app, "/api/runtime_resume", r#"{"owner_asked":true,"crowd_polling":true}"#, "same-origin")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(&app, "/api/profile_update", r#"{"changes":{"weekly_target_sessions":5}}"#, "same-origin")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post(
                &app,
                "/api/profile_update",
                r#"{"changes":{"weight_unit":"lb","timezone":"America/New_York"}}"#,
                "same-origin"
            )
            .await
            .status(),
            StatusCode::OK
        );
        assert_eq!(
            post(&app, "/api/set_edit", r#"{"set_id":"x","delete":true}"#, "same-origin").await.status(),
            StatusCode::FORBIDDEN
        );
        let _ = std::fs::remove_dir_all(app.db_path.parent().unwrap());
    }

    #[tokio::test]
    async fn gzip_etag_immutable_assets_and_today_endpoint() {
        let app = app();
        let res = req(&app, Method::GET, "/", "gym.example", &[("accept-encoding", "gzip, deflate")], "").await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(res.headers()[header::VARY], "Accept-Encoding");
        let etag = res.headers()[header::ETAG].to_str().unwrap().to_string();
        assert_eq!(
            req(&app, Method::GET, "/", "gym.example", &[("if-none-match", &etag)], "").await.status(),
            StatusCode::NOT_MODIFIED
        );

        let index_res = req(&app, Method::GET, "/", "gym.example", &[], "").await;
        let csp = index_res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap().to_string();
        assert!(csp.contains("style-src 'self' 'sha256-"), "inline style CSP hash: {csp}");
        assert!(csp.contains("script-src 'self' 'sha256-"), "inline boot script CSP hash: {csp}");
        assert!(!csp.contains("unsafe-inline"), "no unsafe-inline in CSP: {csp}");
        let html = body_str(index_res).await;
        assert!(html.contains("<style>") && !html.contains("href=\"/styles.css\""), "CSS should be inlined");
        assert!(html.contains("<script>") && !html.contains("src=\"/app.js\""), "app.js should be inlined");
        assert!(html.contains("telegram-web-app.js?59\" async"), "Telegram SDK should be async");
        let start = html.find("/fonts/DM-Sans.woff2?v=").expect("versioned font");
        let font =
            req(&app, Method::GET, &html[start..start + html[start..].find('\'').unwrap()], "gym.example", &[], "")
                .await;
        assert_eq!(font.status(), StatusCode::OK);
        assert_eq!(font.headers()[header::CACHE_CONTROL], "public, max-age=31536000, immutable");

        let today = req(&app, Method::GET, "/api/today", "gym.example", &[], "").await;
        let today_etag = today.headers()[header::ETAG].to_str().unwrap().to_string();
        let body: serde_json::Value = serde_json::from_str(&body_str(today).await).unwrap();
        assert!(
            body.get("days").is_some()
                && body.get("crowd").is_some()
                && body["crowd"].get("typical").is_some()
                && body.get("previews").is_some()
                && body.get("start_templates").is_some()
        );
        assert!(body.get("history").is_none() && body.get("insights").is_none());
        assert_eq!(
            req(&app, Method::GET, "/api/today", "gym.example", &[("if-none-match", &today_etag)], "").await.status(),
            StatusCode::NOT_MODIFIED
        );

        let live: serde_json::Value =
            serde_json::from_str(&body_str(req(&app, Method::GET, "/api/live", "gym.example", &[], "").await).await)
                .unwrap();
        assert!(live.get("workout").is_some() && live.get("history").is_none() && live.get("crowd").is_none());

        let mut h = HeaderMap::new();
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("br, gzip;q=0"));
        assert!(!accepts_gzip(&h));
        h.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("deflate, gzip;q=0.5"));
        assert!(accepts_gzip(&h));
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"abc\", W/\"def\""));
        assert!(etag_matches(&h, "W/\"abc\"") && !etag_matches(&h, "W/\"xyz\""));
        let _ = std::fs::remove_dir_all(app.db_path.parent().unwrap());
    }
}
