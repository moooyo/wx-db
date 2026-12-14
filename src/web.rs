//! Lightweight local read-only-first HTTP server (`wx-db web`).
//!
//! Opens `archive.db` read-only in WAL mode and holds `SearchReader` (reloading every 60s
//! and watching symlink swaps). Owner mutations (notes/tags, purge, MHTML upload) briefly
//! acquire `write.lock` via `ArchiveDb::open`.
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use axum::{
    body::Bytes,
    extract::{Path as AxumPath, Query as AxumQuery, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Json, Response},
    routing::{get, post},
    Router,
};
use serde::Deserialize;

use crate::{
    articles::{import as article_import, render as article_render},
    contacts::ContactIndex,
    db::{ArchiveDb, ArchivePaths},
    media::DerivativeCache,
    search::{self, ArticleSearchQuery, MessageSearchQuery, SearchReader},
};

const EMBEDDED_UI: &str = include_str!("web_ui.html");

struct WebState {
    root: PathBuf,
    paths: ArchivePaths,
    search: Mutex<Option<SearchReader>>,
    contacts: Mutex<ContactIndex>,
    derivatives: DerivativeCache,
}

impl WebState {
    fn open(root: PathBuf) -> Result<Arc<Self>> {
        let paths = ArchivePaths::new(&root);
        let db = ArchiveDb::open_readonly(&root)?;
        let search = SearchReader::open(&paths, &db.meta().archive_uid).ok();
        let contacts = ContactIndex::load(db.conn())?;
        Ok(Arc::new(Self {
            root,
            paths,
            search: Mutex::new(search),
            contacts: Mutex::new(contacts),
            derivatives: DerivativeCache::default(),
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

/// Build the Axum router (exposed publicly so integration tests can drive it directly).
pub fn build_router(root: PathBuf) -> Result<Router> {
    let state = WebState::open(root)?;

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
        .route("/", get(|| async { Html(EMBEDDED_UI) }))
        .route("/api/status", get(api_status))
        .route("/api/rooms", get(api_rooms))
        .route("/api/contacts", get(api_contacts))
        .route("/api/search", get(api_search))
        .route("/api/articles/search", get(api_article_search))
        .route("/api/articles/{id}", get(api_article_read))
        .route("/api/articles/import-mhtml", post(api_article_import_mhtml))
        .route("/api/messages/{id}/context", get(api_message_context))
        .route("/api/rooms/{room_id}/messages", get(api_room_messages))
        .route("/blob/{sha256}", get(api_blob))
        .route("/api/annotate", post(api_annotate))
        .route("/api/purge-blob", post(api_purge_blob))
        .route("/api/purge-record", post(api_purge_record))
        .with_state(state))
}

/// Start `wx-db web` on a local loopback address (default `127.0.0.1:8787`).
pub async fn serve(root: PathBuf, bind: SocketAddr) -> Result<()> {
    let app = build_router(root)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!("wx-db web listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

fn err_resp(err: anyhow::Error) -> Response {
    (StatusCode::BAD_REQUEST, err.to_string()).into_response()
}

async fn api_status(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.status_summary()) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_rooms(State(st): State<Arc<WebState>>) -> Response {
    match ArchiveDb::open_readonly(&st.root).and_then(|db| db.list_rooms(200)) {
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
    q: String,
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
    st.refresh_search();
    let db = match ArchiveDb::open_readonly(&st.root) {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    let q = MessageSearchQuery {
        text: p.q,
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
    let guard = st.search.lock().expect("search lock");
    let Some(reader) = guard.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "search index unavailable; run rebuild",
        )
            .into_response();
    };
    match reader.search_messages(&db, &q) {
        Ok(v) => Json(v).into_response(),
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
        let lim = p.limit.unwrap_or(50) as i64;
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
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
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
    match ArchiveDb::open_readonly(&st.root)
        .and_then(|db| db.message_context(id, p.before.unwrap_or(20), p.after.unwrap_or(20)))
    {
        Ok(v) => Json(v).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct RoomMsgParams {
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
    match ArchiveDb::open_readonly(&st.root)
        .and_then(|db| db.room_messages(&room_id, cursor, p.limit.unwrap_or(50)))
    {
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

#[derive(Deserialize)]
struct AnnotateBody {
    kind: String,
    id: i64,
    note: Option<String>,
    tags: Option<Vec<String>>,
}

async fn api_annotate(State(st): State<Arc<WebState>>, Json(body): Json<AnnotateBody>) -> Response {
    let res = (|| -> Result<()> {
        let mut db = ArchiveDb::open(&st.root)?;
        db.set_annotation(
            &body.kind,
            body.id,
            Some(body.note.as_deref()),
            body.tags.as_deref(),
        )?;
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
