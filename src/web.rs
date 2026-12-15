//! Lightweight local read-only-first HTTP server (`wx-db web`).
//!
//! Opens `archive.db` read-only in WAL mode and holds `SearchReader` (reloading every 60s
//! and watching symlink swaps). Owner mutations (notes/tags, purge, MHTML upload) briefly
//! acquire `write.lock` via `ArchiveDb::open`.
use std::{
    collections::{HashMap, VecDeque},
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query as AxumQuery, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    articles::{import as article_import, render as article_render},
    contacts::ContactIndex,
    db::{ArchiveDb, ArchivePaths, MessageRow, MomentRow},
    media::DerivativeCache,
    search::{self, ArticleSearchQuery, MessageSearchQuery, SearchReader},
};

fn embedded_ui() -> &'static str {
    static UI: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    UI.get_or_init(|| {
        let html = include_str!("web_ui/index.html");
        let css = include_str!("web_ui/style.css");
        let js = [
            include_str!("web_ui/core.js"),
            include_str!("web_ui/chat.js"),
            include_str!("web_ui/views.js"),
            include_str!("web_ui/app.js"),
        ]
        .join("\n");
        html.replace("/*__WX_STYLE__*/", css)
            .replace("/*__WX_SCRIPT__*/", &js)
    })
}
const UI_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; img-src 'self' data:; media-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";
const LOGIN_RATE_WINDOW: Duration = Duration::from_secs(60);
const LOGIN_MAX_FAILURES: usize = 10;
const MAX_CSV_UPLOAD_BYTES: usize = 32 * 1024 * 1024;

struct WebState {
    root: PathBuf,
    paths: ArchivePaths,
    search: Mutex<Option<SearchReader>>,
    contacts: Mutex<ContactIndex>,
    derivatives: DerivativeCache,
    api_token: Option<String>,
    login_failures: Mutex<VecDeque<Instant>>,
}

impl WebState {
    fn open(root: PathBuf, api_token: Option<String>) -> Result<Arc<Self>> {
        let paths = ArchivePaths::new(&root);
        let db = ArchiveDb::open_readonly(&root)?;
        let search = SearchReader::open(&paths, &db.meta().archive_uid).ok();
        let contacts = ContactIndex::load(db.conn())?;
        let cleaned_token = api_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Ok(Arc::new(Self {
            root,
            paths,
            search: Mutex::new(search),
            contacts: Mutex::new(contacts),
            derivatives: DerivativeCache::default(),
            api_token: cleaned_token,
            login_failures: Mutex::new(VecDeque::new()),
        }))
    }

    fn refresh_search(&self) {
        if let Ok(db) = ArchiveDb::open_readonly(&self.root) {
            let mut guard = self.search.lock().expect("search lock");
            match guard.as_mut() {
                Some(r) => {
                    let _ = r.refresh();
                }
                None => {
                    *guard = SearchReader::open(&self.paths, &db.meta().archive_uid).ok();
                }
            }
        }
    }
}

/// Build the Axum router without authentication (convenience helper for tests and local loopback).
pub fn build_router(root: PathBuf) -> Result<Router> {
    build_router_with_token(root, None)
}

/// Build the Axum router with optional bearer/cookie API token authentication.
pub fn build_router_with_token(root: PathBuf, api_token: Option<String>) -> Result<Router> {
    let state = WebState::open(root, api_token)?;

    // Periodic 60-second lightweight reload to release deleted Tantivy segments even while idle.
    let bg = Arc::clone(&state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            bg.refresh_search();
        }
    });

    Ok(Router::new()
        .route("/", get(|| async { Html(embedded_ui()) }))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/status", get(api_status))
        .route("/api/rooms", get(api_rooms))
        .route("/api/rooms/{room_id}/members", get(api_room_members))
        .route("/api/contacts", get(api_contacts))
        .route("/api/contacts/{handle}/profile", get(api_contact_profile))
        .route("/api/search", get(api_search))
        .route("/api/articles/search", get(api_article_search))
        .route("/api/articles/{id}", get(api_article_read))
        .route("/api/articles/import-mhtml", post(api_article_import_mhtml))
        .route("/api/moments", get(api_moments))
        .route("/api/moments/search", get(api_moments_search))
        .route("/api/moment-notifications", get(api_moment_notifications))
        .route("/api/transfers", get(api_transfers))
        .route("/api/ledger", get(api_ledger))
        .route("/api/ledger/export", get(api_ledger_export))
        .route("/api/ledger/import-csv", post(api_ledger_import_csv))
        .route("/api/emoticons/packages", get(api_emoticon_packages))
        .route("/api/emoticons", get(api_emoticons))
        .route("/api/solitaires", get(api_solitaires))
        .route("/api/friend-requests", get(api_friend_requests))
        .route("/api/messages/{id}/context", get(api_message_context))
        .route("/api/rooms/{room_id}/messages", get(api_room_messages))
        .route("/blob/{sha256}", get(api_blob))
        .route("/api/annotate", post(api_annotate))
        .route("/api/purge-blob", post(api_purge_blob))
        .route("/api/purge-record", post(api_purge_record))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ))
        .layer(middleware::from_fn(security_headers_middleware))
        .with_state(state))
}

async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if is_html {
        headers
            .entry(header::CONTENT_SECURITY_POLICY)
            .or_insert_with(|| HeaderValue::from_static(UI_CSP));
    }
    resp
}

/// Start `wx-db web` on a local loopback or LAN address (default `127.0.0.1:8787`).
pub async fn serve(root: PathBuf, bind: SocketAddr, api_token: Option<String>) -> Result<()> {
    let auth_on = api_token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let app = build_router_with_token(root, api_token)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!(
        "wx-db web listening on http://{} (token auth: {})",
        listener.local_addr()?,
        if auth_on { "enabled" } else { "disabled" }
    );
    axum::serve(listener, app).await?;
    Ok(())
}

/// Fixed-length constant-time comparison via SHA-256 digests so token length is not leaked by timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff = 0u8;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_https_request(headers: &HeaderMap) -> bool {
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .next()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
        })
    {
        return true;
    }
    headers
        .get(header::FORWARDED)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.to_ascii_lowercase()
                .split(';')
                .any(|part| part.trim() == "proto=https")
        })
}

fn extract_request_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(tok) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = tok.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(tok) = headers.get("x-api-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == "wx_db_token" {
                    let v = v.trim();
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

async fn auth_middleware(State(st): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return next.run(req).await;
    };
    let path = req.uri().path();
    if path == "/" || path == "/api/auth/login" || path == "/api/auth/logout" {
        return next.run(req).await;
    }
    if let Some(provided) = extract_request_token(req.headers()) {
        if constant_time_eq(expected.as_bytes(), provided.as_bytes()) {
            return next.run(req).await;
        }
    }
    (
        StatusCode::UNAUTHORIZED,
        [(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"wx-db\""),
        )],
        "unauthorized",
    )
        .into_response()
}

#[derive(Deserialize)]
struct LoginBody {
    token: String,
}

async fn api_auth_login(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "ok": true, "auth_enabled": false })).into_response();
    };
    let now = Instant::now();
    {
        let mut fails = st.login_failures.lock().expect("login_failures lock");
        while fails
            .front()
            .is_some_and(|t| now.duration_since(*t) > LOGIN_RATE_WINDOW)
        {
            fails.pop_front();
        }
        if fails.len() >= LOGIN_MAX_FAILURES {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, HeaderValue::from_static("60"))],
                "too many failed login attempts",
            )
                .into_response();
        }
    }
    if !constant_time_eq(expected.as_bytes(), body.token.trim().as_bytes()) {
        let mut fails = st.login_failures.lock().expect("login_failures lock");
        fails.push_back(now);
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    st.login_failures
        .lock()
        .expect("login_failures lock")
        .clear();

    let secure_attr = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "wx_db_token={expected}; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age=2592000"
    );
    let mut resp = Json(serde_json::json!({ "ok": true, "auth_enabled": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn api_auth_logout(headers: HeaderMap) -> Response {
    let secure_attr = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("wx_db_token=; Path=/; HttpOnly; SameSite=Strict{secure_attr}; Max-Age=0");
    let mut resp = Json(serde_json::json!({ "ok": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

fn err_resp(err: anyhow::Error) -> Response {
    eprintln!("wx-db web request error: {err:#}");
    (StatusCode::BAD_REQUEST, "request failed").into_response()
}

fn not_found_resp(err: anyhow::Error) -> Response {
    eprintln!("wx-db web not-found error: {err:#}");
    (StatusCode::NOT_FOUND, "not found").into_response()
}

async fn api_status(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.status_summary()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_rooms(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_rooms(500)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct ContactParams {
    q: String,
    room: Option<String>,
    limit: Option<usize>,
}

async fn api_contacts(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ContactParams>,
) -> Response {
    let Ok(db) = ArchiveDb::open_readonly(&st.root) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "failed to open archive").into_response();
    };
    let latest: i64 = db
        .conn()
        .query_row(
            "SELECT COALESCE(MAX(updated_ms), 0) FROM contacts",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let mut cidx = st.contacts.lock().expect("contacts lock");
    if latest != cidx.max_updated_ms() {
        if let Ok(reloaded) = ContactIndex::load(db.conn()) {
            *cidx = reloaded;
        }
    }
    Json(cidx.search(&p.q, p.room.as_deref(), p.limit.unwrap_or(20))).into_response()
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
    room: Option<String>,
    sender: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    kind: Option<String>,
    has_image: Option<bool>,
    same_image: Option<bool>,
    exclude: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
}

async fn api_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    let db = match ArchiveDb::open_readonly(&st.root) {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    let text = p.q.unwrap_or_default();
    let q = MessageSearchQuery {
        text: text.clone(),
        room: p.room,
        sender: p.sender,
        after: p.after,
        before: p.before,
        kind: p.kind,
        has_image: p.has_image.unwrap_or(false),
        same_image: p.same_image.unwrap_or(false),
        exclude: p.exclude,
        limit: p.limit.unwrap_or(30),
        relevance: p.relevance.unwrap_or(false),
    };

    let result = if text.trim().is_empty() {
        db.filter_messages(&q)
    } else {
        st.refresh_search();
        let guard = st.search.lock().expect("search lock");
        let Some(reader) = guard.as_ref() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "search index unavailable; run rebuild",
            )
                .into_response();
        };
        reader.search_messages(&db, &q)
    };

    match result {
        Ok(v) => {
            let cmap = db.contact_display_map().unwrap_or_default();
            let hits: Vec<WebSearchHit> = v
                .hits
                .into_iter()
                .map(|h| {
                    let (sender_name, sender_avatar) = resolve_contact(&cmap, &h.sender);
                    let (room_title, room_avatar) = resolve_contact(&cmap, &h.room_id);
                    WebSearchHit {
                        hit: h,
                        sender_name,
                        sender_avatar,
                        room_title,
                        room_avatar,
                    }
                })
                .collect();
            let facet_titles: HashMap<String, String> = v
                .facets
                .keys()
                .map(|k| (k.clone(), resolve_contact(&cmap, k).0))
                .collect();
            Json(serde_json::json!({
                "total": v.total,
                "hits": hits,
                "facets": v.facets,
                "facet_titles": facet_titles,
            }))
            .into_response()
        }
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct ArticleSearchParams {
    q: Option<String>,
    publisher: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
}

async fn api_article_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ArticleSearchParams>,
) -> Response {
    let db = match ArchiveDb::open_readonly(&st.root) {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    let text = p.q.unwrap_or_default();
    if text.trim().is_empty() {
        // Browse newest articles directly from archive.db when query is empty.
        let lim = p.limit.unwrap_or(200) as i64;
        let res = (|| -> Result<search::ArticleSearchResponse> {
            let mut stmt = db.conn().prepare(
                "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts, capture_state
                 FROM articles ORDER BY updated_ms DESC LIMIT ?1",
            )?;
            let hits: Vec<search::ArticleHit> = stmt
                .query_map([lim], |r| {
                    Ok(search::ArticleHit {
                        id: r.get(0)?,
                        canonical_key: r.get(1)?,
                        publisher_id: r.get(2)?,
                        publisher_name: r.get(3)?,
                        title: r.get(4)?,
                        published_ts: r.get(5)?,
                        capture_state: r.get(6)?,
                        snippets: vec![],
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let total = hits.len();
            Ok(search::ArticleSearchResponse { total, hits })
        })();
        return match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        };
    }

    st.refresh_search();
    let guard = st.search.lock().expect("search lock");
    let Some(reader) = guard.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "search index unavailable").into_response();
    };
    let q = ArticleSearchQuery {
        text,
        publisher: p.publisher,
        limit: p.limit.unwrap_or(20),
        relevance: p.relevance.unwrap_or(false),
    };
    match reader.search_articles(&db, &q) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_article_read(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| article_render::render_offline(&db, id))
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => not_found_resp(e),
    }
}

async fn api_article_import_mhtml(State(st): State<Arc<WebState>>, body: Bytes) -> Response {
    let res = (|| -> Result<article_import::ArticleImportReport> {
        let mut db = ArchiveDb::open(&st.root)?;
        article_import::import_bytes(&mut db, &body, true, None, None, true)
    })();
    st.refresh_search();
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct ContextParams {
    before: Option<usize>,
    after: Option<usize>,
}

async fn api_message_context(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
    AxumQuery(p): AxumQuery<ContextParams>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| {
        let rows = db.message_context(id, p.before.unwrap_or(20), p.after.unwrap_or(20))?;
        let cmap = db.contact_display_map()?;
        let tmap = db.transfer_status_map().unwrap_or_default();
        let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
        let rmap = db.message_reply_previews(&rows).unwrap_or_default();
        Ok(enrich_messages(rows, &cmap, &tmap, &smap, &rmap))
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => not_found_resp(e),
    }
}

#[derive(Deserialize)]
struct RoomMsgParams {
    sender: Option<String>,
    before_ts: Option<i64>,
    before_seq: Option<i64>,
    before_id: Option<i64>,
    limit: Option<usize>,
}

async fn api_room_messages(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMsgParams>,
) -> Response {
    let cursor = match (p.before_ts, p.before_seq, p.before_id) {
        (Some(ts), Some(seq), Some(id)) => Some((ts, seq, id)),
        _ => None,
    };
    match ArchiveDb::open_readonly(&st.root).and_then(|db| {
        let rows = db.room_messages_filtered(
            &room_id,
            p.sender.as_deref(),
            cursor,
            p.limit.unwrap_or(50),
        )?;
        let cmap = db.contact_display_map()?;
        let tmap = db.transfer_status_map().unwrap_or_default();
        let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
        let rmap = db.message_reply_previews(&rows).unwrap_or_default();
        Ok(enrich_messages(rows, &cmap, &tmap, &smap, &rmap))
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Serialize)]
struct WebMessageRow {
    #[serde(flatten)]
    msg: MessageRow,
    sender_name: String,
    sender_avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sticker_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_preview: Option<crate::db::ReplyPreview>,
}

#[derive(Serialize)]
struct WebSearchHit {
    #[serde(flatten)]
    hit: search::MessageHit,
    sender_name: String,
    sender_avatar: Option<String>,
    room_title: String,
    room_avatar: Option<String>,
}

#[derive(Serialize)]
struct WebMomentRow {
    #[serde(flatten)]
    moment: MomentRow,
    like_names: Vec<String>,
    comments_resolved: Vec<serde_json::Value>,
}

fn resolve_contact(
    cmap: &HashMap<String, (String, Option<String>)>,
    handle: &str,
) -> (String, Option<String>) {
    if let Some((name, av)) = cmap.get(handle) {
        (name.clone(), av.clone())
    } else {
        (handle.to_string(), None)
    }
}

fn format_transfer_status(kind: &str, code: i64) -> String {
    if kind == "red_envelope" {
        match code {
            1 => "待领取",
            2 => "已领取",
            3 => "已领完",
            4 => "已过期/结束",
            _ => "红包",
        }
        .to_string()
    } else {
        match code {
            1 => "待收款",
            3 => "已收款",
            4 => "已退还",
            5 => "已退还/过期",
            _ => "已记录",
        }
        .to_string()
    }
}

fn enrich_messages(
    rows: Vec<MessageRow>,
    cmap: &HashMap<String, (String, Option<String>)>,
    tmap: &HashMap<(String, i64), (String, i64)>,
    smap: &HashMap<i64, String>,
    rmap: &HashMap<i64, crate::db::ReplyPreview>,
) -> Vec<WebMessageRow> {
    rows.into_iter()
        .map(|msg| {
            let (sender_name, sender_avatar) = resolve_contact(cmap, &msg.sender);
            let transfer_status = msg
                .server_id
                .and_then(|sid| tmap.get(&(msg.room_id.clone(), sid)))
                .map(|(k, code)| format_transfer_status(k, *code));
            let sticker_sha256 = smap.get(&msg.id).cloned();
            let reply_preview = rmap.get(&msg.id).cloned();
            WebMessageRow {
                msg,
                sender_name,
                sender_avatar,
                transfer_status,
                sticker_sha256,
                reply_preview,
            }
        })
        .collect()
}

async fn api_room_members(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_room_members(&room_id)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_contact_profile(
    State(st): State<Arc<WebState>>,
    AxumPath(handle): AxumPath<String>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.contact_profile(&handle)) {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "contact not found").into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_emoticon_packages(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_emoticon_packages()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct EmoticonParams {
    package_id: Option<String>,
    limit: Option<usize>,
}

async fn api_emoticons(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<EmoticonParams>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root)
        .and_then(|db| db.list_emoticons(p.package_id.as_deref(), p.limit.unwrap_or(200)))
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_solitaires(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_solitaires(100)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_friend_requests(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_friend_requests(100)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_moment_notifications(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_moment_notifications(100)) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

fn enrich_moment(
    moment: MomentRow,
    cmap: &HashMap<String, (String, Option<String>)>,
) -> WebMomentRow {
    let raw_likes: Vec<serde_json::Value> = moment
        .likes_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let like_names = raw_likes
        .iter()
        .filter_map(|v| {
            if let Some(u) = v.as_str() {
                return Some(resolve_contact(cmap, u).0);
            }
            let user = v.get("username").and_then(|x| x.as_str()).unwrap_or("");
            let nick = v.get("nickname").and_then(|x| x.as_str()).unwrap_or("");
            if !user.is_empty() {
                let resolved = resolve_contact(cmap, user).0;
                if resolved != user {
                    return Some(resolved);
                }
            }
            if !nick.is_empty() {
                Some(nick.to_string())
            } else if !user.is_empty() {
                Some(user.to_string())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let raw_comments: Vec<serde_json::Value> = moment
        .comments_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let comments_resolved = raw_comments
        .into_iter()
        .map(|c| {
            let user = c
                .get("username")
                .or_else(|| c.get("user"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let fallback_nick = c.get("nickname").and_then(|v| v.as_str()).unwrap_or("");
            let (mut name, avatar) = resolve_contact(cmap, user);
            if name == user && !fallback_nick.is_empty() {
                name = fallback_nick.to_string();
            }
            let reply_to = c
                .get("reply_to")
                .or_else(|| c.get("ref_username"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let reply_to_name = if reply_to.is_empty() {
                None
            } else {
                Some(resolve_contact(cmap, reply_to).0)
            };
            serde_json::json!({
                "user": user,
                "name": name,
                "avatar": avatar,
                "content": c.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                "reply_to_name": reply_to_name,
                "ts": c.get("ts").and_then(|v| v.as_i64()).unwrap_or(0),
            })
        })
        .collect();
    WebMomentRow {
        moment,
        like_names,
        comments_resolved,
    }
}

#[derive(Deserialize)]
struct MomentParams {
    before_ts: Option<i64>,
    limit: Option<usize>,
}

async fn api_moments(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentParams>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| {
        let rows = db.list_moments(p.before_ts, p.limit.unwrap_or(40))?;
        let cmap = db.contact_display_map()?;
        Ok(rows
            .into_iter()
            .map(|m| enrich_moment(m, &cmap))
            .collect::<Vec<_>>())
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct MomentSearchParams {
    q: String,
    limit: Option<usize>,
}

async fn api_moments_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentSearchParams>,
) -> Response {
    st.refresh_search();
    let db = match ArchiveDb::open_readonly(&st.root) {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    let guard = st.search.lock().expect("search lock");
    let Some(reader) = guard.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "search index unavailable").into_response();
    };
    match reader.search_moments(&db, &p.q, p.limit.unwrap_or(30)) {
        Ok(v) => {
            let cmap = db.contact_display_map().unwrap_or_default();
            let hits: Vec<WebMomentRow> = v
                .hits
                .into_iter()
                .map(|m| enrich_moment(m, &cmap))
                .collect();
            Json(serde_json::json!({ "total": v.total, "hits": hits })).into_response()
        }
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct TransferParams {
    limit: Option<usize>,
}

#[derive(Serialize)]
struct WebTransferRow {
    #[serde(flatten)]
    transfer: crate::db::TransferRow,
    room_title: Option<String>,
    payer_name: Option<String>,
    receiver_name: Option<String>,
    status_label: String,
    direction: &'static str,
}

async fn api_transfers(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<TransferParams>,
) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| {
        let rows = db.list_transfers(p.limit.unwrap_or(500))?;
        let cmap = db.contact_display_map().unwrap_or_default();
        let account = db.meta().account.clone();
        let out: Vec<WebTransferRow> = rows
            .into_iter()
            .map(|t| {
                let room_title = t.room_id.as_deref().map(|r| resolve_contact(&cmap, r).0);
                let payer_name = t.payer.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let receiver_name = t.receiver.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let status_label =
                    format_transfer_status(&t.kind, t.status_code.unwrap_or_default());
                let is_out = if t.payer.as_deref() == Some(account.as_str()) {
                    true
                } else if t.receiver.as_deref() == Some(account.as_str()) {
                    false
                } else {
                    t.outgoing.unwrap_or(false)
                };
                let direction = if is_out { "out" } else { "in" };
                WebTransferRow {
                    transfer: t,
                    room_title,
                    payer_name,
                    receiver_name,
                    status_label,
                    direction,
                }
            })
            .collect();
        Ok(out)
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_ledger(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        match ArchiveDb::open_readonly(&st.root).and_then(|db| {
            let statements = db.list_statements()?;
            let report = db.ledger_report()?;
            Ok(serde_json::json!({
                "enabled": true,
                "report": report,
                "statements": statements,
            }))
        }) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!({ "enabled": false })).into_response()
    }
}

#[derive(Deserialize)]
struct LedgerExportParams {
    format: Option<String>,
}

async fn api_ledger_export(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerExportParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        let fmt = p.format.as_deref().unwrap_or("beancount");
        let res = (|| -> Result<(String, &'static str, &'static str)> {
            let db = ArchiveDb::open_readonly(&st.root)?;
            let report = db.ledger_report()?;
            let mut buf: Vec<u8> = Vec::new();
            let (ct, fname) = match fmt {
                "csv" => {
                    wx_ledger::export::write_csv(&report, &mut buf)?;
                    ("text/csv; charset=utf-8", "wx-db-ledger.csv")
                }
                _ => {
                    wx_ledger::export::write_beancount(&report, &mut buf)?;
                    ("text/plain; charset=utf-8", "wx-db-ledger.beancount")
                }
            };
            let text = String::from_utf8(buf)?;
            Ok((text, ct, fname))
        })();
        match res {
            Ok((body, ct, fname)) => {
                let mut resp = (StatusCode::OK, body).into_response();
                if let Ok(v) = HeaderValue::from_str(ct) {
                    resp.headers_mut().insert(header::CONTENT_TYPE, v);
                }
                if let Ok(v) =
                    HeaderValue::from_str(&format!("attachment; filename=\"{fname}\""))
                {
                    resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
                }
                resp
            }
            Err(e) => err_resp(e),
        }
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p.format);
        (StatusCode::NOT_IMPLEMENTED, "ledger feature disabled").into_response()
    }
}

async fn api_ledger_import_csv(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.is_empty() || body.len() > MAX_CSV_UPLOAD_BYTES {
        return (StatusCode::BAD_REQUEST, "invalid csv payload size").into_response();
    }
    let filename = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(|raw| {
            raw.rsplit(['/', '\\'])
                .next()
                .unwrap_or(raw)
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect::<String>()
        })
        .filter(|s| !s.is_empty());
    let res = (|| -> Result<_> {
        let mut db = ArchiveDb::open(&st.root)?;
        db.import_csv_bytes(&body, filename, "wechat_pay_csv", None)
    })();
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct BlobParams {
    raw: Option<u8>,
}

async fn api_blob(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
    AxumQuery(p): AxumQuery<BlobParams>,
    headers: HeaderMap,
) -> Response {
    st.derivatives
        .serve_blob(&st.paths, &sha256, p.raw.unwrap_or(0) != 0, &headers)
        .await
}

fn deserialize_double_option<'de, T, D>(de: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

#[derive(Deserialize)]
struct AnnotateBody {
    kind: String,
    id: i64,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    note: Option<Option<String>>,
    tags: Option<Vec<String>>,
}

async fn api_annotate(State(st): State<Arc<WebState>>, Json(body): Json<AnnotateBody>) -> Response {
    let res = (|| -> Result<()> {
        let mut db = ArchiveDb::open(&st.root)?;
        let note_arg = body.note.as_ref().map(|opt| opt.as_deref());
        db.set_annotation(&body.kind, body.id, note_arg, body.tags.as_deref())?;
        search::sync_dirty(&db)?;
        Ok(())
    })();
    st.refresh_search();
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct PurgeBlobBody {
    sha256: String,
    reason: Option<String>,
    block_rescan: Option<bool>,
}

async fn api_purge_blob(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeBlobBody>,
) -> Response {
    let res = (|| -> Result<_> {
        let mut db = ArchiveDb::open(&st.root)?;
        db.purge_blob(
            &body.sha256,
            body.reason.as_deref().unwrap_or("owner purge"),
            body.block_rescan.unwrap_or(true),
        )
    })();
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct PurgeRecordBody {
    kind: String,
    id: i64,
    block_rescan: Option<bool>,
}

async fn api_purge_record(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeRecordBody>,
) -> Response {
    let res = (|| -> Result<_> {
        let mut db = ArchiveDb::open(&st.root)?;
        let rep = db.purge_record(
            &body.kind,
            body.id,
            body.block_rescan.unwrap_or(true),
            false,
        )?;
        search::sync_dirty(&db)?;
        Ok(rep)
    })();
    st.refresh_search();
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}
