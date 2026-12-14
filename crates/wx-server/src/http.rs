use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_stream::stream;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use wx_core::{
    export_beancount, export_normalized_csv, EvidenceEventKind, TxKind, UserOverrideEnvelope,
};
use wx_search::{SearchEngine, SearchMode, SearchRequest};
use wx_store::{
    AccountLayout, CoreStore, EvidenceStore, LedgerFilter, MediaCas, NewEvidenceEvent,
};

use crate::security::SecurityPolicy;

const EMBEDDED_WEB_UI: &str = include_str!("../../../web/index.html");

#[derive(Debug, Clone, Serialize)]
pub struct LiveChangeNotification {
    pub seq: i64,
    pub db_epoch: String,
    pub kind: String,
}

pub struct AppState {
    pub account_wxid: String,
    pub layout: AccountLayout,
    pub evidence: Mutex<EvidenceStore>,
    pub core: Mutex<CoreStore>,
    pub search: Mutex<SearchEngine>,
    pub cas: MediaCas,
    pub security: SecurityPolicy,
    pub require_auth: bool,
    pub events_tx: broadcast::Sender<LiveChangeNotification>,
}

impl AppState {
    pub fn open(
        data_dir: PathBuf,
        account_wxid: String,
        security: SecurityPolicy,
        require_auth: bool,
    ) -> Result<Arc<Self>, wx_store::StoreError> {
        let layout = AccountLayout::for_account(&data_dir, &account_wxid);
        layout.ensure_initialized()?;
        let evidence = EvidenceStore::open(&layout.evidence_db)?;
        let core = CoreStore::open(&layout.core_db, &account_wxid)?;
        let search = SearchEngine::open(&layout.search_dir)
            .map_err(|e| wx_store::StoreError::InvalidData(e.to_string()))?;
        let cas = MediaCas::new(layout.media_dir.clone());
        let (events_tx, _) = broadcast::channel(512);

        Ok(Arc::new(Self {
            account_wxid,
            layout,
            evidence: Mutex::new(evidence),
            core: Mutex::new(core),
            search: Mutex::new(search),
            cas,
            security,
            require_auth,
            events_tx,
        }))
    }

    fn notify_change(&self, seq: i64, db_epoch: String, kind: &str) {
        let _ = self.events_tx.send(LiveChangeNotification {
            seq,
            db_epoch,
            kind: kind.to_string(),
        });
    }
}

/// Build the hardened Axum router (embedded Web UI + Query/Ledger/SSE API + Two-Stage Ingest API).
pub fn build_router(state: Arc<AppState>) -> Router {
    base_routes(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_guard_middleware,
        ))
        .with_state(state)
}

/// Build the Unix Domain Socket router (`0600` OS-permission-protected local CLI / MCP control plane).
pub fn build_unix_router(state: Arc<AppState>) -> Router {
    base_routes(state.clone()).with_state(state)
}

fn base_routes(_state: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(serve_web_ui))
        .route("/auth/bootstrap", get(auth_bootstrap))
        .route("/api/health", get(api_health))
        .route("/api/sessions", get(api_sessions))
        .route("/api/search", get(api_search))
        .route("/api/messages/context", get(api_context))
        .route("/api/transactions", get(api_transactions))
        .route("/api/transactions/reconcile", post(api_override))
        .route("/api/dlq", get(api_dlq))
        .route("/api/coupons", get(api_coupons))
        .route("/api/import/official-csv", post(api_import_csv))
        .route("/api/export/{format}", get(api_export))
        .route("/api/snapshot/start", get(api_snapshot_start))
        .route("/api/changes", get(api_changes))
        .route("/api/events", get(api_events_sse))
        .route("/api/media/{sha256}", get(api_media_get))
        // Two-stage Mac collector -> Linux server ingest endpoints
        .route("/api/ingest/media/missing", post(api_ingest_media_missing))
        .route("/api/ingest/media/{sha256}", put(api_ingest_media_put))
        .route("/api/ingest/events", post(api_ingest_events))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
}

async fn security_guard_middleware(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let headers = req.headers();
    if !state.security.check_host_header(headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden_host" })),
        )
            .into_response();
    }
    if req.method() != axum::http::Method::GET
        && req.method() != axum::http::Method::HEAD
        && !state.security.check_origin_header(headers)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "forbidden_origin" })),
        )
            .into_response();
    }

    let path = req.uri().path();
    let is_public_auth = path == "/auth/bootstrap";
    if state.require_auth && !is_public_auth && !state.security.is_authenticated(headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response();
    }

    next.run(req).await
}

async fn serve_web_ui() -> Html<&'static str> {
    Html(EMBEDDED_WEB_UI)
}

#[derive(Deserialize)]
struct BootstrapQuery {
    token: String,
}

async fn auth_bootstrap(
    State(state): State<Arc<AppState>>,
    Query(q): Query<BootstrapQuery>,
) -> Response {
    if !state.security.consume_bootstrap_token(&q.token) {
        return (StatusCode::UNAUTHORIZED, "invalid or expired bootstrap token").into_response();
    }
    let mut resp = Redirect::to("/").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&state.security.session_cookie_header()).unwrap(),
    );
    resp
}

async fn api_health(State(state): State<Arc<AppState>>) -> Response {
    let ev = state.evidence.lock().unwrap();
    let core = state.core.lock().unwrap();
    let search = state.search.lock().unwrap();

    let ev_events = ev.total_events().unwrap_or(0);
    let ev_latest = ev.latest_seq().unwrap_or(0);
    let Ok(rep) = core.doctor_report() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "doctor_failed" }))).into_response();
    };
    let search_seq = search.read_state().map(|s| s.last_change_seq).unwrap_or(0);

    Json(json!({
        "account": rep.account_wxid,
        "db_epoch": rep.db_epoch,
        "evidence_events": ev_events,
        "evidence_latest_seq": ev_latest,
        "messages": rep.message_count,
        "sessions": rep.session_count,
        "change_seq": rep.change_log_latest_seq,
        "search_seq": search_seq,
        "search_lag": rep.change_log_latest_seq - search_seq,
        "pending_dlq": rep.pending_dlq_count,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct SessionsQuery {
    limit: Option<usize>,
    include_hidden: Option<bool>,
}

async fn api_sessions(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SessionsQuery>,
) -> Response {
    let core = state.core.lock().unwrap();
    match core.list_sessions(q.limit.unwrap_or(100).min(500), q.include_hidden.unwrap_or(false)) {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct SearchApiQuery {
    q: Option<String>,
    talker: Option<String>,
    sender: Option<String>,
    msg_type: Option<u32>,
    hit_kind: Option<String>,
    mode: Option<String>,
    limit: Option<usize>,
    include_hidden: Option<bool>,
}

async fn api_search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchApiQuery>,
) -> Response {
    let core = state.core.lock().unwrap();
    let search = state.search.lock().unwrap();
    let mode = match q.mode.as_deref() {
        Some("semantic") => SearchMode::Semantic,
        Some("hybrid") => SearchMode::Hybrid,
        _ => SearchMode::Lexical,
    };
    let req = SearchRequest {
        query: q.q.unwrap_or_default(),
        talker: q.talker.filter(|s| !s.is_empty()),
        sender: q.sender.filter(|s| !s.is_empty()),
        msg_type: q.msg_type,
        hit_kind: q.hit_kind.filter(|s| !s.is_empty()),
        limit: q.limit.unwrap_or(30).min(200),
        include_hidden: q.include_hidden.unwrap_or(false),
        ..Default::default()
    };
    match search.search_with_mode(&core, &req, mode) {
        Ok(resp) => Json(resp).into_response(),
        Err(e) => err_response(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct ContextApiQuery {
    message_id: i64,
    before: Option<usize>,
    after: Option<usize>,
}

async fn api_context(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ContextApiQuery>,
) -> Response {
    let core = state.core.lock().unwrap();
    let before = q.before.unwrap_or(25).min(100);
    let after = q.after.unwrap_or(25).min(100);
    match core.fetch_context_window(q.message_id, before, after) {
        Ok(Some(ctx)) => Json(ctx).into_response(),
        Ok(None) => err_response(StatusCode::NOT_FOUND, "message not found"),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct TransactionsApiQuery {
    tx_kind: Option<String>,
    category_id: Option<String>,
    reconciliation_status: Option<String>,
    merchant: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

async fn api_transactions(
    State(state): State<Arc<AppState>>,
    Query(q): Query<TransactionsApiQuery>,
) -> Response {
    let tx_kind = q.tx_kind.as_deref().and_then(parse_tx_kind);
    let filter = LedgerFilter {
        tx_kind,
        category_id: q.category_id.filter(|s| !s.is_empty()),
        reconciliation_status: q.reconciliation_status.filter(|s| !s.is_empty()),
        merchant_query: q.merchant.filter(|s| !s.is_empty()),
        limit: Some(q.limit.unwrap_or(100).min(500)),
        offset: q.offset,
        ..Default::default()
    };
    let core = state.core.lock().unwrap();
    match core.query_transactions(&filter) {
        Ok(res) => {
            let s = &res.summary;
            Json(json!({
                "summary": {
                    "transaction_count": s.transaction_count,
                    "gross_expense_minor": s.total_expense_minor + s.total_discount_minor,
                    "net_expense_minor": s.net_spend_minor,
                    "refund_minor": s.total_refund_minor,
                    "income_minor": s.total_income_minor,
                    "discount_minor": s.total_discount_minor,
                    "internal_transfer_minor": s.internal_transfer_minor,
                    "investment_minor": s.investment_minor,
                },
                "items": res.rows,
            }))
            .into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_override(
    State(state): State<Arc<AppState>>,
    Json(override_ev): Json<UserOverrideEnvelope>,
) -> Response {
    let mut ev = state.evidence.lock().unwrap();
    let mut core = state.core.lock().unwrap();
    match core.apply_user_override(&mut ev, &override_ev) {
        Ok(proj) => {
            let epoch = core.db_epoch().unwrap_or_default();
            let seq = core.latest_change_seq().unwrap_or(0);
            state.notify_change(seq, epoch, "transaction");
            Json(json!({ "ok": true, "events_processed": proj.events_processed })).into_response()
        }
        Err(e) => err_response(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct DlqQuery {
    status: Option<String>,
}

async fn api_dlq(State(state): State<Arc<AppState>>, Query(q): Query<DlqQuery>) -> Response {
    let core = state.core.lock().unwrap();
    match core.query_dlq(q.status.as_deref()) {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct CouponsQuery {
    limit: Option<usize>,
}

async fn api_coupons(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CouponsQuery>,
) -> Response {
    let core = state.core.lock().unwrap();
    match core.query_coupons(q.limit.unwrap_or(100).min(500)) {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_import_csv(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (filename, csv_bytes) = if content_type.starts_with("multipart/form-data") {
        match extract_multipart_csv(content_type, body).await {
            Ok(pair) => pair,
            Err(msg) => return err_response(StatusCode::BAD_REQUEST, &msg),
        }
    } else {
        ("official_billing.csv".to_string(), body.to_vec())
    };

    let mut ev = state.evidence.lock().unwrap();
    let mut core = state.core.lock().unwrap();
    match core.import_official_csv(&mut ev, &filename, &csv_bytes) {
        Ok(rep) => {
            let epoch = core.db_epoch().unwrap_or_default();
            let seq = core.latest_change_seq().unwrap_or(0);
            let txs = core.query_transactions(&LedgerFilter::default()).ok();
            let auto_matched = txs
                .as_ref()
                .map(|r| {
                    r.rows
                        .iter()
                        .filter(|t| t.reconciliation_status == "auto_matched")
                        .count()
                })
                .unwrap_or(0);
            let needs_review = txs
                .as_ref()
                .map(|r| {
                    r.rows
                        .iter()
                        .filter(|t| t.reconciliation_status == "needs_review")
                        .count()
                })
                .unwrap_or(0);
            state.notify_change(seq, epoch, "transaction");
            Json(json!({
                "file_sha256": rep.file_sha256,
                "filename": rep.filename,
                "rows_parsed": rep.rows_parsed,
                "observations_inserted": rep.events_appended,
                "events_projected": rep.events_projected,
                "auto_matched": auto_matched,
                "needs_review": needs_review,
                "new_transactions": rep.events_projected,
            }))
            .into_response()
        }
        Err(e) => err_response(StatusCode::BAD_REQUEST, &e.to_string()),
    }
}

async fn extract_multipart_csv(
    content_type: &str,
    body: Bytes,
) -> Result<(String, Vec<u8>), String> {
    let boundary = content_type
        .split(';')
        .find_map(|p| p.trim().strip_prefix("boundary="))
        .map(|b| b.trim_matches('"').to_string())
        .ok_or("missing multipart boundary")?;
    let req = axum::http::Request::builder()
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(axum::body::Body::from(body))
        .map_err(|e| e.to_string())?;
    let mut mp = <Multipart as axum::extract::FromRequest<()>>::from_request(req, &())
        .await
        .map_err(|e| e.to_string())?;
    while let Some(field) = mp.next_field().await.map_err(|e| e.to_string())? {
        let name = field
            .file_name()
            .map(str::to_string)
            .unwrap_or_else(|| "official_billing.csv".to_string());
        let data = field.bytes().await.map_err(|e| e.to_string())?;
        if !data.is_empty() {
            return Ok((name, data.to_vec()));
        }
    }
    Err("no CSV file found in multipart upload".into())
}

async fn api_export(
    State(state): State<Arc<AppState>>,
    AxumPath(format): AxumPath<String>,
) -> Response {
    let core = state.core.lock().unwrap();
    let Ok(rows) = core.export_ledger_rows(&LedgerFilter::default()) else {
        return err_response(StatusCode::INTERNAL_SERVER_ERROR, "export query failed");
    };
    match format.as_str() {
        "beancount" => {
            let text = export_beancount(&rows);
            (
                [
                    (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"wx-db-ledger.beancount\"",
                    ),
                ],
                text,
            )
                .into_response()
        }
        "csv" => {
            let text = export_normalized_csv(&rows);
            (
                [
                    (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"wx-db-ledger.csv\"",
                    ),
                ],
                text,
            )
                .into_response()
        }
        _ => err_response(StatusCode::BAD_REQUEST, "supported formats: beancount, csv"),
    }
}

async fn api_snapshot_start(State(state): State<Arc<AppState>>) -> Response {
    let core = state.core.lock().unwrap();
    match (core.db_epoch(), core.latest_change_seq()) {
        (Ok(db_epoch), Ok(start_seq)) => {
            Json(json!({ "db_epoch": db_epoch, "start_seq": start_seq })).into_response()
        }
        _ => err_response(StatusCode::INTERNAL_SERVER_ERROR, "snapshot start failed"),
    }
}

#[derive(Deserialize)]
struct ChangesQuery {
    after_seq: Option<i64>,
    epoch: Option<String>,
    types: Option<String>,
    limit: Option<usize>,
}

async fn api_changes(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ChangesQuery>,
) -> Response {
    let core = state.core.lock().unwrap();
    let Ok(db_epoch) = core.db_epoch() else {
        return err_response(StatusCode::INTERNAL_SERVER_ERROR, "epoch lookup failed");
    };
    let min_seq = core.min_change_seq().unwrap_or(0);
    let after_seq = q.after_seq.unwrap_or(0);

    if let Some(ref client_epoch) = q.epoch {
        if !client_epoch.is_empty() && client_epoch != &db_epoch {
            return (
                StatusCode::GONE,
                Json(json!({
                    "error": "cursor_expired",
                    "db_epoch": db_epoch,
                    "min_seq": min_seq
                })),
            )
                .into_response();
        }
    }
    if after_seq > 0 && min_seq > 1 && after_seq < min_seq - 1 {
        return (
            StatusCode::GONE,
            Json(json!({
                "error": "cursor_expired",
                "db_epoch": db_epoch,
                "min_seq": min_seq
            })),
        )
            .into_response();
    }

    let types_vec: Option<Vec<String>> = q.types.map(|s| {
        s.split(',')
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect()
    });

    match core.read_changes_after(after_seq, types_vec.as_deref(), q.limit.unwrap_or(200)) {
        Ok(page) => Json(page).into_response(),
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct EventsQuery {
    after_seq: Option<i64>,
    epoch: Option<String>,
}

async fn api_events_sse(
    State(state): State<Arc<AppState>>,
    Query(q): Query<EventsQuery>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let mut rx = state.events_tx.subscribe();
    let (db_epoch, latest_seq) = {
        let core = state.core.lock().unwrap();
        (
            core.db_epoch().unwrap_or_default(),
            core.latest_change_seq().unwrap_or(0),
        )
    };
    let after_seq = q.after_seq.unwrap_or(latest_seq);
    let epoch_mismatch = q
        .epoch
        .as_deref()
        .is_some_and(|e| !e.is_empty() && e != db_epoch);

    let sse_stream = stream! {
        if epoch_mismatch || latest_seq - after_seq > 200 {
            let payload = json!({ "db_epoch": db_epoch, "latest_seq": latest_seq }).to_string();
            yield Ok(SseEvent::default().event("resync_required").data(payload));
        } else {
            let wm = json!({ "db_epoch": db_epoch, "latest_seq": latest_seq }).to_string();
            yield Ok(SseEvent::default().event("watermark").data(wm));
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.tick().await; // consume immediate first tick

        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    let cur_seq = state.core.lock().unwrap().latest_change_seq().unwrap_or(latest_seq);
                    let wm = json!({ "db_epoch": db_epoch, "latest_seq": cur_seq }).to_string();
                    yield Ok(SseEvent::default().event("watermark").data(wm));
                }
                msg = rx.recv() => {
                    match msg {
                        Ok(ev) => {
                            let data = serde_json::to_string(&ev).unwrap_or_default();
                            yield Ok(SseEvent::default().id(ev.seq.to_string()).event("change").data(data));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let cur_seq = state.core.lock().unwrap().latest_change_seq().unwrap_or(latest_seq);
                            let payload = json!({ "db_epoch": db_epoch, "latest_seq": cur_seq }).to_string();
                            yield Ok(SseEvent::default().event("resync_required").data(payload));
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    };

    Sse::new(sse_stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}

async fn api_media_get(
    State(state): State<Arc<AppState>>,
    AxumPath(sha256): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return err_response(StatusCode::BAD_REQUEST, "invalid sha256");
    }
    let prefix_dir = state
        .cas
        .root()
        .join("sha256")
        .join(&sha256[0..2])
        .join(&sha256[2..4]);
    let Ok(entries) = std::fs::read_dir(&prefix_dir) else {
        return err_response(StatusCode::NOT_FOUND, "media not found");
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().into_owned();
        if fname.starts_with(&sha256) {
            if let Ok(bytes) = std::fs::read(entry.path()) {
                let mime = guess_mime(&fname);
                let total = bytes.len();
                // Support RFC-7233 HTTP Range requests (`bytes=start-end`) for instant video seeking.
                if let Some(range_hdr) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                    if let Some((start, end)) = parse_byte_range(range_hdr, total) {
                        let slice = bytes[start..=end].to_vec();
                        let content_range = format!("bytes {start}-{end}/{total}");
                        return (
                            StatusCode::PARTIAL_CONTENT,
                            [
                                (header::CONTENT_TYPE, mime.to_string()),
                                (header::ACCEPT_RANGES, "bytes".to_string()),
                                (header::CONTENT_RANGE, content_range),
                            ],
                            slice,
                        )
                            .into_response();
                    }
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [(header::CONTENT_RANGE, format!("bytes */{total}"))],
                    )
                        .into_response();
                }

                return (
                    [
                        (header::CONTENT_TYPE, mime),
                        (header::ACCEPT_RANGES, "bytes"),
                    ],
                    bytes,
                )
                    .into_response();
            }
        }
    }
    err_response(StatusCode::NOT_FOUND, "media not found")
}

fn parse_byte_range(header_val: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let spec = header_val.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s_str, e_str) = first.split_once('-')?;
    if s_str.is_empty() {
        let suffix: usize = e_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: usize = s_str.parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e_str.is_empty() {
            total - 1
        } else {
            e_str.parse::<usize>().ok()?.min(total - 1)
        };
        (start <= end).then_some((start, end))
    }
}

// --- Two-stage Mac Collector -> Linux Server Ingest API ---

#[derive(Deserialize)]
struct MissingMediaRequest {
    #[allow(dead_code)]
    account: String,
    sha256s: Vec<String>,
}

async fn api_ingest_media_missing(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MissingMediaRequest>,
) -> Response {
    let mut missing = Vec::new();
    for h in req.sha256s {
        if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dir = state.cas.root().join("sha256").join(&h[0..2]).join(&h[2..4]);
        let present = std::fs::read_dir(&dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(&h));
        if !present {
            missing.push(h);
        }
    }
    Json(json!({ "missing": missing })).into_response()
}

#[derive(Deserialize)]
struct MediaPutQuery {
    #[allow(dead_code)]
    account: Option<String>,
    ext: Option<String>,
}

async fn api_ingest_media_put(
    State(state): State<Arc<AppState>>,
    AxumPath(expected_sha256): AxumPath<String>,
    Query(q): Query<MediaPutQuery>,
    body: Bytes,
) -> Response {
    let mut hasher = Sha256::new();
    hasher.update(&body);
    let actual = hex::encode(hasher.finalize());
    if !actual.eq_ignore_ascii_case(&expected_sha256) {
        return err_response(StatusCode::BAD_REQUEST, "sha256 digest mismatch");
    }
    let ext = q.ext.as_deref().unwrap_or("bin");
    match state.cas.put_bytes(&body, ext) {
        Ok((sha, rel, created)) => {
            Json(json!({ "sha256": sha, "rel_path": rel, "created": created })).into_response()
        }
        Err(e) => err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
struct IngestEventsRequest {
    #[allow(dead_code)]
    account: String,
    events: Vec<WireEvidenceEvent>,
}

#[derive(Deserialize)]
struct WireEvidenceEvent {
    event_kind: String,
    natural_key: String,
    source_device: Option<String>,
    observed_at: i64,
    payload_b64: String,
}

async fn api_ingest_events(
    State(state): State<Arc<AppState>>,
    Json(req): Json<IngestEventsRequest>,
) -> Response {
    let mut batch = Vec::with_capacity(req.events.len());
    for item in req.events {
        let Some(kind) = EvidenceEventKind::from_str_checked(&item.event_kind) else {
            return err_response(
                StatusCode::BAD_REQUEST,
                &format!("unknown event_kind '{}'", item.event_kind),
            );
        };
        let Ok(raw_payload) = base64::engine::general_purpose::STANDARD.decode(&item.payload_b64)
        else {
            return err_response(StatusCode::BAD_REQUEST, "invalid base64 payload");
        };
        batch.push(NewEvidenceEvent {
            event_kind: kind,
            natural_key: item.natural_key,
            source_device: item.source_device,
            observed_at: item.observed_at,
            raw_payload,
        });
    }

    // Tx1: Commit to evidence.db first (sole source of truth).
    let (inserted, latest_evidence_seq) = {
        let mut ev = state.evidence.lock().unwrap();
        match ev.append_events(&batch) {
            Ok(pair) => pair,
            Err(e) => return err_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
        }
    };

    // Tx2 & Tx3: Project into core.db and sync Tantivy search/, then notify live SSE subscribers.
    if inserted > 0 {
        let ev = state.evidence.lock().unwrap();
        let mut core = state.core.lock().unwrap();
        if let Ok(proj) = core.project_all_from_evidence(&ev, 1000) {
            if proj.events_processed > 0 {
                let search = state.search.lock().unwrap();
                let _ = search.sync_from_core(&core);
                let epoch = core.db_epoch().unwrap_or_default();
                let cseq = core.latest_change_seq().unwrap_or(0);
                state.notify_change(cseq, epoch, "message");
            }
        }
    }

    Json(json!({
        "inserted": inserted,
        "latest_evidence_seq": latest_evidence_seq,
    }))
    .into_response()
}

fn parse_tx_kind(s: &str) -> Option<TxKind> {
    match s {
        "expense" => Some(TxKind::Expense),
        "income" => Some(TxKind::Income),
        "refund" => Some(TxKind::Refund),
        "internal_transfer" => Some(TxKind::InternalTransfer),
        "investment" => Some(TxKind::Investment),
        _ => None,
    }
}

fn guess_mime(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".mp4") {
        "video/mp4"
    } else {
        "application/octet-stream"
    }
}

fn err_response(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;
    use wx_core::{MessageDirection, RawMessageEnvelope};

    #[tokio::test]
    async fn end_to_end_ingest_search_context_and_dns_rebinding_guard() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SecurityPolicy::local_default(8787, Some("test-bearer".into()));
        let state = AppState::open(dir.path().to_path_buf(), "wxid_owner".into(), policy, true)
            .unwrap();
        let app = build_router(state);

        // 1. Evil Host header blocked (DNS Rebinding protection).
        let evil_req = Request::builder()
            .uri("/api/health")
            .header("host", "evil.attacker.com:8787")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(evil_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // 2. Push message via two-stage Ingest API with Bearer token.
        let msg = RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: 1,
            talker: "wxid_alice".into(),
            server_id: 50001,
            sort_seq: 1000,
            create_time: 1700000000,
            local_type: 1,
            sender: "wxid_alice".into(),
            direction: MessageDirection::In,
            status: 3,
            raw_content: "周末去星巴克用立减金喝咖啡".into(),
            packed_info_hex: None,
        };
        let payload_b64 = base64::engine::general_purpose::STANDARD
            .encode(serde_json::to_vec(&msg).unwrap());
        let body = json!({
            "account": "wxid_owner",
            "events": [{
                "event_kind": "wx_msg",
                "natural_key": msg.evidence_natural_key(),
                "source_device": "mac-1",
                "observed_at": 1700000001,
                "payload_b64": payload_b64,
            }]
        });

        let push_req = Request::builder()
            .method("POST")
            .uri("/api/ingest/events")
            .header("host", "127.0.0.1:8787")
            .header("authorization", "Bearer test-bearer")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let push_resp = app.clone().oneshot(push_req).await.unwrap();
        assert_eq!(push_resp.status(), StatusCode::OK);

        // 3. Search via HTTP API returns highlighted hit + talker facet.
        let search_req = Request::builder()
            .uri("/api/search?q=%E6%98%9F%E5%B7%B4%E5%85%8B")
            .header("host", "127.0.0.1:8787")
            .header("authorization", "Bearer test-bearer")
            .body(Body::empty())
            .unwrap();
        let search_resp = app.clone().oneshot(search_req).await.unwrap();
        assert_eq!(search_resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(search_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["total_hits"], 1);
        assert_eq!(v["facets_by_talker"][0]["talker"], "wxid_alice");

        // 4. Context endpoint returns the anchor message.
        let msg_id = v["hits"][0]["message_id"].as_i64().unwrap();
        let ctx_req = Request::builder()
            .uri(format!("/api/messages/context?message_id={msg_id}&before=5&after=5"))
            .header("host", "127.0.0.1:8787")
            .header("authorization", "Bearer test-bearer")
            .body(Body::empty())
            .unwrap();
        let ctx_resp = app.clone().oneshot(ctx_req).await.unwrap();
        assert_eq!(ctx_resp.status(), StatusCode::OK);

        // 5. Upload media blob and verify RFC-7233 HTTP Range (206 Partial Content).
        let payload = b"0123456789abcdef-video-bytes";
        let mut hasher = Sha256::new();
        hasher.update(payload);
        let sha = hex::encode(hasher.finalize());

        let put_req = Request::builder()
            .method("PUT")
            .uri(format!("/api/ingest/media/{sha}?account=wxid_owner&ext=mp4"))
            .header("host", "127.0.0.1:8787")
            .header("authorization", "Bearer test-bearer")
            .body(Body::from(&payload[..]))
            .unwrap();
        let put_resp = app.clone().oneshot(put_req).await.unwrap();
        assert_eq!(put_resp.status(), StatusCode::OK);

        let range_req = Request::builder()
            .uri(format!("/api/media/{sha}"))
            .header("host", "127.0.0.1:8787")
            .header("authorization", "Bearer test-bearer")
            .header("range", "bytes=4-11")
            .body(Body::empty())
            .unwrap();
        let range_resp = app.oneshot(range_req).await.unwrap();
        assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            range_resp.headers().get(header::CONTENT_RANGE).unwrap(),
            "bytes 4-11/28"
        );
        let slice = axum::body::to_bytes(range_resp.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&slice[..], b"456789ab");
    }
}
