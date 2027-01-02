//! Local & self-hosted HTTP/2 backend server (`wx-db web`).
//!
//! Reads use read-only SQLite WAL connections + in-memory `SearchReader` / `ContactIndex`.
//! All writes — both HTTPS sync ingestion (`/api/sync/*`, protected by least-privilege
//! `WX_DB_SYNC_TOKEN`) and owner Web UI mutations (annotations, room pinning, saved searches,
//! MHTML import, purge, protected by `WX_DB_API_TOKEN`) — are serialized through an in-process
//! Single-Writer Actor (`WriteActor`) that holds a persistent warm `ArchiveDb` connection and
//! `write.lock` for the lifetime of the server daemon; admin mutations and maintenance run
//! through the actor (HTTP `/api/admin/*`) rather than competing for `write.lock`.
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufReader, Write as _},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::{
    body::{self, Body, Bytes},
    extract::{DefaultBodyLimit, Path as AxumPath, Query as AxumQuery, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self as axum_mw, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, patch, post, put},
    Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use wx_protocol::sync_wire;

use crate::{
    articles::{import as article_import, render as article_render},
    contacts::ContactIndex,
    db::{ArchiveDb, ArchivePaths, IngestRecord, IngestStats, MessageRow, MomentRow, RoomMatchInfo},
    media::{self, DerivativeCache},
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery, MomentSearchQuery, SearchReader},
};

mod assets;
mod auth;
mod cache;
mod handlers;
mod ledger;
mod maintenance;
mod middleware;
mod runtime;
mod search_metrics;
mod sync;

use assets::*;
use auth::*;
use cache::*;
use handlers::*;
use ledger::*;
use maintenance::*;
use middleware::*;
use runtime::*;
use sync::*;

const DEFAULT_SEARCH_FLUSH_SECS: u64 = 45;
const SEARCH_FLUSH_TICK_SECS: u64 = 15;
const MAX_SYNC_BLOB_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHUNKED_UPLOAD_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_UPLOAD_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const MAX_SYNC_STREAM_BYTES: usize = 128 * 1024 * 1024;
const MAX_SYNC_BATCH_BYTES: usize = 64 * 1024 * 1024;
const MAX_MISSING_CHECK_SHAS: usize = 10_000;
const MAX_UPGRADE_TARGET_QUERIES: usize = 128;

/// Configuration for building the `wx-db web` router.
#[derive(Debug, Clone, Default)]
pub struct WebConfig {
    pub api_token: Option<String>,
    pub sync_token: Option<String>,
    /// Coalesced Tantivy flush interval for `/api/sync/*`. When `None`, reads
    /// `WX_DB_SEARCH_FLUSH_SECS` (default 45s). `Duration::ZERO` flushes synchronously.
    pub search_flush_interval: Option<Duration>,
    /// Optional OpenAI-compatible embedding endpoint config. When `None`, reads `WX_DB_EMBED_*` env.
    pub embed: Option<crate::embed::EmbedConfig>,
}

struct WebState {
    paths: ArchivePaths,
    archive_uid: String,
    read_pool: Arc<ReadPool>,
    write_actor: WriteActor,
    search_flush_interval: Duration,
    dirty_pending: AtomicUsize,
    last_search_flush: Mutex<Instant>,
    upload_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    search: RwLock<Option<SearchReader>>,
    search_refreshed_at: Mutex<Instant>,
    vectors: RwLock<Option<crate::vector::VectorReader>>,
    vectors_refreshed_at: Mutex<Instant>,
    embed_client: Option<crate::embed::EmbedClient>,
    search_metrics: search_metrics::SearchMetrics,
    contacts: RwLock<Arc<ContactIndex>>,
    contacts_refreshing: Mutex<()>,
    ord_maps_cache: RwLock<(i64, Arc<search::OrdMaps>)>,
    transfers_cache: RwLock<Option<CachedTransfers>>,
    transfers_refreshing: Mutex<()>,
    media_senders_cache: RwLock<HashMap<(String, String), CachedMediaSenders>>,
    media_senders_refreshing: Mutex<()>,
    article_html_cache: ArticleHtmlLru,
    self_wxid_cache: RwLock<Option<(Option<String>, bool)>>,
    /// `(refreshed_at, stale, summary)` supporting lock-free Stale-While-Revalidate.
    status_cache: RwLock<Option<(Instant, bool, crate::db::StatusSummary)>>,
    status_refreshing: AtomicBool,
    /// `(refreshed_at, dirty, (ocr_done, ocr_total, voice_done, voice_total))` cached longer than
    /// `status_cache` so pure-text sync writes never trigger 4.5s `blobs`/`enrich_attempts` scans.
    enrich_coverage_cache: RwLock<Option<(Instant, bool, (i64, i64, i64, i64))>>,
    #[cfg(feature = "ledger")]
    ledger_cache: RwLock<Option<CachedLedger>>,
    #[cfg(feature = "ledger")]
    ledger_refreshing: Mutex<()>,
    derivatives: DerivativeCache,
    api_token: Option<String>,
    sync_token: Option<String>,
    no_auth: bool,
    session_key: [u8; 32],
    revoked_sessions: Mutex<HashMap<String, u64>>,
    auth_rate_limiter: Mutex<AuthRateLimiter>,
    sync_decode_sem: Arc<tokio::sync::Semaphore>,
    maintenance: MaintenanceRegistry,
    ffmpeg_available: bool,
    silk_decoder_available: bool,
}

impl WebState {
    fn open(root: PathBuf, config: WebConfig) -> Result<Arc<Self>> {
        ArchiveDb::ensure_web_read_indexes(&root);
        let paths = ArchivePaths::new(&root);
        let db = ArchiveDb::open_readonly(&root)?;
        // Catch up before publishing the reader. A broken search index must not hide the archive.
        if paths.tantivy_link().exists() && search::has_pending_messages(&db)? {
            let catchup = ArchiveDb::open(&root).and_then(|rw| search::sync_dirty(&rw));
            if let Err(err) = catchup {
                eprintln!("wx-db startup search catchup failed: {err:#}");
            }
        }
        let write_actor = WriteActor::spawn(root.clone())?;
        let archive_uid = db.meta().archive_uid.clone();
        let search = SearchReader::open(&paths, &archive_uid).ok();
        let vectors = crate::vector::VectorReader::open_if_present(&paths, &archive_uid)
            .ok()
            .flatten();
        let embed_cfg = config.embed.or_else(crate::embed::EmbedConfig::from_env);
        let embed_client = embed_cfg
            .as_ref()
            .and_then(|cfg| crate::embed::EmbedClient::new(cfg.clone()).ok());
        let contacts = Arc::new(ContactIndex::load(db.conn())?);
        let contact_max_ms = contacts.max_updated_ms();
        let ord_maps = Arc::new(search::load_ord_maps_fast(&db).unwrap_or_default());
        let self_wxid = db.self_wxid();
        let self_wxid_confirmed = self_wxid
            .as_deref()
            .is_some_and(|id| !id.is_empty() && id != db.meta().account.trim());
        let persisted_jobs = db.list_maintenance_jobs().unwrap_or_default();
        // Retain this already-warmed read-only handle in `ReadPool` so WAL stays coalesced
        // immediately on startup and the first request avoids a cold SQLite open.
        let read_pool = ReadPool::new(root, db);

        let search_flush_interval = config.search_flush_interval.unwrap_or_else(|| {
            let secs = std::env::var("WX_DB_SEARCH_FLUSH_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(DEFAULT_SEARCH_FLUSH_SECS);
            Duration::from_secs(secs)
        });
        let cleaned_api = config
            .api_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let cleaned_sync = config
            .sync_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let no_auth = cleaned_api.is_none() && cleaned_sync.is_none();
        let ffmpeg_available = media::tool_available("ffmpeg");
        let silk_decoder_available = media::tool_available("silk-v3-decoder");
        Ok(Arc::new(Self {
            paths,
            archive_uid,
            read_pool,
            write_actor,
            search_flush_interval,
            dirty_pending: AtomicUsize::new(0),
            last_search_flush: Mutex::new(Instant::now()),
            upload_locks: Mutex::new(HashMap::new()),
            search: RwLock::new(search),
            search_refreshed_at: Mutex::new(Instant::now()),
            vectors: RwLock::new(vectors),
            vectors_refreshed_at: Mutex::new(Instant::now()),
            embed_client,
            search_metrics: search_metrics::SearchMetrics::default(),
            contacts: RwLock::new(contacts),
            contacts_refreshing: Mutex::new(()),
            ord_maps_cache: RwLock::new((contact_max_ms, ord_maps)),
            transfers_cache: RwLock::new(None),
            transfers_refreshing: Mutex::new(()),
            media_senders_cache: RwLock::new(HashMap::new()),
            media_senders_refreshing: Mutex::new(()),
            article_html_cache: ArticleHtmlLru::new(),
            self_wxid_cache: RwLock::new(Some((self_wxid, self_wxid_confirmed))),
            status_cache: RwLock::new(None),
            status_refreshing: AtomicBool::new(false),
            enrich_coverage_cache: RwLock::new(None),
            #[cfg(feature = "ledger")]
            ledger_cache: RwLock::new(None),
            #[cfg(feature = "ledger")]
            ledger_refreshing: Mutex::new(()),
            derivatives: DerivativeCache::default(),
            api_token: cleaned_api,
            sync_token: cleaned_sync,
            no_auth,
            session_key: generate_session_key(),
            revoked_sessions: Mutex::new(HashMap::new()),
            auth_rate_limiter: Mutex::new(AuthRateLimiter::new()),
            sync_decode_sem: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_SYNC_DECODES)),
            maintenance: MaintenanceRegistry::from_persisted(persisted_jobs),
            ffmpeg_available,
            silk_decoder_available,
        }))
    }

    async fn read_db(&self) -> Result<PooledReadDb> {
        self.read_pool.acquire().await
    }
}

/// Build the Axum router without authentication (convenience helper for tests and local loopback).
pub fn build_router(root: PathBuf) -> Result<Router> {
    build_router_with_tokens(root, None, None)
}

/// Build the Axum router with optional bearer/cookie Web API token authentication.
pub fn build_router_with_token(root: PathBuf, api_token: Option<String>) -> Result<Router> {
    build_router_with_tokens(root, api_token, None)
}

/// Build the Axum router with independent Web API token (`WX_DB_API_TOKEN`) and least-privilege
/// sync ingestion token (`WX_DB_SYNC_TOKEN`).
pub fn build_router_with_tokens(
    root: PathBuf,
    api_token: Option<String>,
    sync_token: Option<String>,
) -> Result<Router> {
    build_router_with_config(
        root,
        WebConfig {
            api_token,
            sync_token,
            search_flush_interval: None,
            embed: None,
        },
    )
}

struct ServerRuntime {
    router: Router,
    state: Arc<WebState>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    bg_handles: Vec<tokio::task::JoinHandle<()>>,
}

/// Build the Axum router with explicit `WebConfig`.
pub fn build_router_with_config(root: PathBuf, config: WebConfig) -> Result<Router> {
    let runtime = build_router_and_state(root, config)?;
    Ok(runtime.router)
}

fn build_router_and_state(root: PathBuf, config: WebConfig) -> Result<ServerRuntime> {
    let state = WebState::open(root, config)?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let mut bg_handles = Vec::new();

    // Warm complete sender/room ordinal lookup map, transfers cache, and status summary once in the
    // background so faceted searches, transfer queries, and /api/status stay sub-millisecond even
    // on the first request after startup.
    state.spawn_status_refresh();
    let warm_st = Arc::clone(&state);
    tokio::spawn(async move {
        if let Ok(db) = warm_st.read_db().await {
            let _ = tokio::task::spawn_blocking(move || {
                let contact_ms = WebState::contacts_latest_ms(&db);
                let _ = warm_st.cached_transfers_at(&db, contact_ms);
                if let Ok(full) = search::load_ord_maps_full(&db) {
                    warm_st.store_complete_ord_maps(contact_ms, &full);
                }
            })
            .await;
        }
    });

    // Sweep abandoned chunked upload `.part` files (> 7 days old) on startup.
    {
        let sweep_paths = state.paths.clone();
        tokio::task::spawn_blocking(move || {
            let _ = objects::maybe_sweep_stale_incoming(
                &sweep_paths,
                Duration::from_secs(7 * 24 * 3600),
            );
        });
    }

    // Background coalesced Tantivy flusher for `/api/sync/*` ingestion.
    // All live writes route through `WriteActor`, so `dirty_pending` tracks pending index updates
    // deterministically without periodic external DB polling.
    if !state.search_flush_interval.is_zero() {
        let flusher = Arc::clone(&state);
        let mut shutdown = shutdown_rx.clone();
        bg_handles.push(tokio::spawn(async move {
            let tick_dur = Duration::from_secs(SEARCH_FLUSH_TICK_SECS)
                .min(flusher.search_flush_interval.max(Duration::from_secs(1)));
            let mut tick = tokio::time::interval(tick_dur);
            tick.tick().await; // skip immediate first tick
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tick.tick() => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                if flusher.dirty_pending.load(Ordering::Acquire) == 0 {
                    continue;
                }
                let elapsed = flusher
                    .last_search_flush
                    .lock()
                    .expect("last_search_flush lock")
                    .elapsed();
                if elapsed < flusher.search_flush_interval {
                    continue;
                }
                let flusher_w = Arc::clone(&flusher);
                let res = flusher
                    .write_actor
                    .run(move |db| {
                        // Live coalesced flush runs Band 0 micro-segment compaction only to avoid
                        // multi-band LSM write amplification on active archives; heavy compaction
                        // runs on explicit `flush-index` / maintenance.
                        let n = search::sync_dirty(db)?;
                        flusher_w.mark_search_flushed();
                        Ok(n)
                    })
                    .await;
                if let Ok(n) = res {
                    if n > 0 {
                        flusher.after_write(true).await;
                    }
                }
            }
        }));
    }

    bg_handles.extend(spawn_background_maintenance(&state, shutdown_rx));

    let router = Router::new()
        .route("/", get(serve_index))
        .route("/ui/{*path}", get(serve_ui_asset))
        .route("/api/auth/status", get(api_auth_status))
        .route("/api/auth/login", post(api_auth_login))
        .route("/api/auth/logout", post(api_auth_logout))
        .route("/api/status", get(api_status))
        .route("/api/rooms", get(api_rooms))
        .route("/api/rooms/{room_id}/pin", post(api_room_pin))
        .route("/api/rooms/{room_id}/calendar", get(api_room_calendar))
        .route("/api/rooms/{room_id}/members", get(api_room_members))
        .route("/api/rooms/{room_id}/messages", get(api_room_messages))
        .route("/api/rooms/{room_id}/media", get(api_room_media))
        .route(
            "/api/rooms/{room_id}/media/senders",
            get(api_room_media_senders),
        )
        .route("/api/directory", get(api_directory))
        .route("/api/contacts", get(api_contacts))
        .route("/api/contacts/{handle}/profile", get(api_contact_profile))
        .route("/api/search", get(api_search))
        .route("/api/search/counts", get(api_search_counts))
        .route("/api/search/overview", get(api_search_overview))
        .route(
            "/api/saved-searches",
            get(api_saved_searches_list).post(api_saved_searches_create),
        )
        .route(
            "/api/saved-searches/{id}",
            patch(api_saved_searches_update).delete(api_saved_searches_delete),
        )
        .route("/api/tags", get(api_tags))
        .route("/api/messages/{id}", get(api_message_get))
        .route("/api/messages/{id}/context", get(api_message_context))
        .route("/api/blobs/{sha256}/refs", get(api_blob_refs))
        .route("/api/blobs/refs-batch", post(api_blob_refs_batch))
        .route("/api/articles/search", get(api_article_search))
        .route("/api/articles/{id}", get(api_article_read))
        .route("/api/articles/{id}/refetch", post(api_article_refetch))
        .route(
            "/api/articles/import-mhtml",
            post(api_article_import_mhtml)
                .layer(DefaultBodyLimit::max(crate::articles::mhtml::MAX_INPUT_BYTES)),
        )
        .route("/api/moments", get(api_moments))
        .route("/api/moments/stats", get(api_moments_stats))
        .route("/api/moments/search", get(api_moments_search))
        .route("/api/moment-notifications", get(api_moment_notifications))
        .route("/api/transfers", get(api_transfers))
        .route("/api/ledger", get(api_ledger))
        .route("/api/ledger/summary", get(api_ledger_summary))
        .route("/api/ledger/entries", get(api_ledger_entries))
        .route("/api/ledger/issues", get(api_ledger_issues))
        .route("/api/ledger/statements", get(api_ledger_statements))
        .route("/api/ledger/export", get(api_ledger_export))
        .route("/api/emoticons/packages", get(api_emoticon_packages))
        .route("/api/emoticons", get(api_emoticons))
        .route("/api/solitaires", get(api_solitaires))
        .route("/api/friend-requests", get(api_friend_requests))
        .route("/blob/{sha256}", get(api_blob))
        .route("/api/annotate", post(api_annotate))
        .route("/api/purge-blob", post(api_purge_blob))
        .route("/api/purge-record", post(api_purge_record))
        // Sync ingestion API (protected exclusively by `WX_DB_SYNC_TOKEN`; explicit streaming
        // byte limits enforced per handler instead of Axum's 2 MiB default limit).
        .route("/api/sync/status", get(api_sync_status))
        .route(
            "/api/sync/blobs/missing",
            post(api_sync_blobs_missing).layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/api/sync/attachments/upgrade-targets",
            post(api_sync_attachment_upgrade_targets).layer(DefaultBodyLimit::max(1024 * 1024)),
        )
        .route(
            "/api/sync/blobs/{sha256}",
            put(api_sync_blob_put).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/sync/uploads", post(api_sync_upload_init))
        .route(
            "/api/sync/uploads/{sha256}",
            patch(api_sync_upload_patch).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/sync/uploads/{sha256}/complete",
            post(api_sync_upload_complete),
        )
        .route(
            "/api/sync/ingest-stream",
            post(api_sync_ingest_stream).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/admin/maintenance/status",
            get(api_admin_maintenance_status),
        )
        .route(
            "/api/admin/search-metrics",
            get(search_metrics::api_admin_search_metrics),
        )
        .route(
            "/api/admin/maintenance/snapshot",
            get(api_admin_snapshot),
        )
        .route(
            "/api/admin/maintenance/flush-index",
            post(api_admin_flush_index),
        )
        .route("/api/admin/maintenance/verify", post(api_admin_verify))
        .route("/api/admin/maintenance/rebuild", post(api_admin_rebuild))
        .route(
            "/api/admin/maintenance/fetch-articles",
            post(api_admin_fetch_articles),
        )
        .route(
            "/api/admin/maintenance/compact-article-blobs",
            post(api_admin_compact_article_blobs),
        )
        .route(
            "/api/admin/maintenance/fetch-emoticons",
            post(api_admin_fetch_emoticons),
        )
        .route("/api/admin/maintenance/enrich", post(api_admin_enrich))
        .route("/api/admin/maintenance/embed", post(api_admin_embed))
        .route(
            "/api/admin/maintenance/repair-image-originals",
            post(api_admin_repair_image_originals),
        )
        .route(
            "/api/admin/maintenance/prune-orphan-blobs",
            post(api_admin_prune_orphan_blobs),
        )
        .route(
            "/api/sync/batch",
            post(api_sync_batch).layer(DefaultBodyLimit::disable()),
        )
        .fallback(get(spa_fallback))
        .layer(axum_mw::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ))
        .layer(axum_mw::from_fn(compression_middleware))
        .layer(axum_mw::from_fn(security_headers_middleware))
        .layer(axum_mw::from_fn(slow_request_log_middleware))
        .with_state(Arc::clone(&state));
    Ok(ServerRuntime {
        router,
        state,
        shutdown_tx,
        bg_handles,
    })
}

#[cfg(all(test, feature = "ts"))]
mod ts_bindings_tests {
    use super::handlers::{WebMessageRow, WebMessageTransferInfo, WebSearchHit};
    use super::maintenance::{MaintenanceErrorCode, MaintenanceJobProgress, MaintenanceJobState};
    use std::path::PathBuf;
    use ts_rs::TS;

    /// Render the canonical `web/src/lib/types.d.ts` contract directly from Rust DTOs via `ts-rs`.
    /// Because all HTTP payloads cross JSON (where 64-bit integers deserialize to JS `number`),
    /// `bigint` emitted by `ts-rs` for `i64`/`u64` is normalized to `number`.
    fn render_ts_contract() -> String {
        let cfg = ts_rs::Config::default();
        let decls: Vec<String> = vec![
            wx_protocol::RichPayload::decl(&cfg),
            crate::db::AttachmentRow::decl(&cfg),
            crate::db::ReplyPreview::decl(&cfg),
            crate::db::MessageArticleRef::decl(&cfg),
            crate::db::MessageRow::decl(&cfg),
            WebMessageTransferInfo::decl(&cfg),
            WebMessageRow::decl(&cfg),
            crate::db::RoomLastMessage::decl(&cfg),
            crate::db::RoomMatchInfo::decl(&cfg),
            crate::db::RoomSummary::decl(&cfg),
            crate::db::RoomMediaItem::decl(&cfg),
            crate::db::RoomMediaSender::decl(&cfg),
            crate::db::RoomMediaSendersPage::decl(&cfg),
            crate::db::RoomMediaPage::decl(&cfg),
            crate::db::RoomCalendarResponse::decl(&cfg),
            crate::db::MomentAuthorStat::decl(&cfg),
            crate::db::MomentStatsResponse::decl(&cfg),
            crate::db::RoomMemberRow::decl(&cfg),
            crate::db::ContactProfile::decl(&cfg),
            crate::db::BlobRefItem::decl(&cfg),
            crate::db::TagCountRow::decl(&cfg),
            crate::db::SavedSearchRow::decl(&cfg),
            crate::db::MomentNotificationRow::decl(&cfg),
            crate::db::MomentNotificationPage::decl(&cfg),
            crate::db::MomentRow::decl(&cfg),
            crate::db::SolitaireRow::decl(&cfg),
            crate::search::Snippet::decl(&cfg),
            crate::search::SearchHitAttachment::decl(&cfg),
            crate::search::MessageHit::decl(&cfg),
            WebSearchHit::decl(&cfg),
            crate::search::StructuredFacets::decl(&cfg),
            crate::search::MessageSearchResponse::decl(&cfg),
            crate::search::ArticleHit::decl(&cfg),
            crate::search::ArticleSearchResponse::decl(&cfg),
            MaintenanceErrorCode::decl(&cfg),
            MaintenanceJobProgress::decl(&cfg),
            MaintenanceJobState::decl(&cfg),
        ];

        let mut out = String::from(
            "// AUTO-GENERATED from Rust Web API DTOs via `ts-rs`.\n\
             // Do not hand-edit. Regenerate with:\n\
             //   UPDATE_TS_BINDINGS=1 cargo test -p wx-server --features ts --lib export_ts_types\n\n",
        );
        for decl in decls {
            // Normalize `ts-rs` `bigint` -> JSON `number`, and ensure every top-level type is exported.
            let normalized = decl.replace("bigint", "number");
            if normalized.starts_with("export ") {
                out.push_str(&normalized);
            } else {
                out.push_str("export ");
                out.push_str(&normalized);
            }
            out.push_str("\n\n");
        }
        out.push_str(
            "export type WebMessage = WebMessageRow;\n\n\
             export type MaintenanceStatusResponse = { jobs: Record<string, MaintenanceJobState> };\n",
        );
        out
    }

    #[test]
    fn export_ts_types() {
        let rendered = render_ts_contract();
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/src/lib/types.d.ts");
        if std::env::var("UPDATE_TS_BINDINGS").as_deref() == Ok("1") {
            std::fs::write(&target, &rendered).expect("write web/src/lib/types.d.ts");
            return;
        }
        let existing = std::fs::read_to_string(&target).unwrap_or_default();
        assert_eq!(
            existing, rendered,
            "web/src/lib/types.d.ts drifted from Rust DTOs; run:\n  UPDATE_TS_BINDINGS=1 cargo test -p wx-server --features ts --lib export_ts_types"
        );
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

/// Start `wx-db web` on a local loopback or LAN address (default `127.0.0.1:8787`).
pub async fn serve(
    root: PathBuf,
    bind: SocketAddr,
    api_token: Option<String>,
    sync_token: Option<String>,
) -> Result<()> {
    let api_auth_on = api_token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let sync_auth_on = sync_token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let ServerRuntime {
        router: app,
        state,
        shutdown_tx,
        bg_handles,
    } = build_router_and_state(
        root,
        WebConfig {
            api_token,
            sync_token,
            search_flush_interval: None,
            embed: None,
        },
    )?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    eprintln!(
        "wx-db web listening on http://{} (web token auth: {}, sync API: {})",
        listener.local_addr()?,
        if api_auth_on { "enabled" } else { "disabled" },
        if sync_auth_on {
            "enabled (WX_DB_SYNC_TOKEN)"
        } else if !api_auth_on {
            "enabled (--no-auth)"
        } else {
            "disabled (set WX_DB_SYNC_TOKEN)"
        }
    );
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    // Signal background maintenance and coalesced search flush loops to stop and wait briefly.
    let _ = shutdown_tx.send(true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut timed_out = false;
    for mut handle in bg_handles {
        if tokio::time::timeout_at(deadline, &mut handle).await.is_err() {
            handle.abort();
            timed_out = true;
        }
    }
    if timed_out {
        eprintln!("wx-db web timed out waiting for background maintenance tasks to stop");
    }

    // Drain any coalesced `index_dirty` rows on graceful shutdown so search catches up cleanly.
    if state.dirty_pending.load(Ordering::Acquire) > 0 {
        let st_flush = Arc::clone(&state);
        match state
            .write_actor
            .run(move |db| {
                let n = search::sync_dirty(db)?;
                st_flush.mark_search_flushed();
                Ok(n)
            })
            .await
        {
            Ok(n) if n > 0 => eprintln!("wx-db web flushed {n} pending search rows on shutdown"),
            Err(e) => eprintln!("wx-db web shutdown search flush failed: {e:#}"),
            _ => {}
        }
    }

    state.write_actor.shutdown().await;
    Ok(())
}
