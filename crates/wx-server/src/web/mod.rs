//! Local & self-hosted HTTP/2 backend server (`wx-db web`).
//!
//! Reads use read-only SQLite WAL connections + in-memory `SearchReader` / `ContactIndex`.
//! All writes — both HTTPS sync ingestion (`/api/sync/*`, protected by least-privilege
//! `WX_DB_SYNC_TOKEN`) and owner Web UI mutations (annotations, room pinning, saved searches,
//! MHTML import, purge, protected by `WX_DB_API_TOKEN`) — are serialized through an in-process
//! Single-Writer Actor (`WriteActor`) that holds a warm `ArchiveDb` connection across bursts and
//! releases `write.lock` after brief idleness so offline CLI tools never stall.
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufReader, Write as _},
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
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

mod embedded_assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

mod handlers;
mod ledger;
mod maintenance;
mod middleware;
mod search_metrics;
mod sync;

use handlers::*;
use ledger::*;
use maintenance::*;
use middleware::*;
use sync::*;

/// Strict zero-CDN Content Security Policy for the self-hosted Vite + Preact SPA.
const UI_CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";
const LOGIN_RATE_WINDOW: Duration = Duration::from_secs(60);
const LOGIN_MAX_FAILURES: usize = 10;

#[cfg(feature = "ledger")]
struct CachedLedger {
    fingerprint: (i64, i64, i64),
    report: Arc<wx_ledger::Report>,
}

const STATUS_CACHE_TTL: Duration = Duration::from_secs(60);
const DEFAULT_SLOW_HTTP_MS: u64 = 200;
const MEDIA_SENDERS_CACHE_CAP: usize = 256;
const ARTICLE_HTML_LRU_CAP: usize = 64;
const READ_POOL_SIZE: usize = 6;
const DEFAULT_SEARCH_FLUSH_SECS: u64 = 45;
const TANTIVY_FLUSH_DIRTY_THRESHOLD: usize = 200;
const SEARCH_FLUSH_TICK_SECS: u64 = 15;
const MAX_BLOB_REFS_BATCH: usize = 64;
const SEARCH_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(5);
const COMPRESS_MIN_BYTES: usize = 512;
const COMPRESS_MAX_BYTES: usize = 16 * 1024 * 1024;
const COMPRESS_OFFLOAD_MIN_BYTES: usize = 32 * 1024;
const STATIC_COMPRESS_CACHE_CAP: usize = 64;
const FACET_TITLES_TOP_N: usize = 64;
const MAX_SYNC_BLOB_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHUNKED_UPLOAD_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_UPLOAD_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const MAX_SYNC_STREAM_BYTES: usize = 128 * 1024 * 1024;
const MAX_SYNC_BATCH_BYTES: usize = 64 * 1024 * 1024;
const MAX_MISSING_CHECK_SHAS: usize = 10_000;
const MAX_UPGRADE_TARGET_QUERIES: usize = 128;

type ContactDisplayMap = HashMap<String, (String, Option<String>)>;

/// Zero-copy view of `ContactIndex::display_map()` so handlers share the single `ContactIndex`
/// cache instead of maintaining a redundant second `contacts` full-table cache.
struct ContactDisplayRef(Arc<ContactIndex>);

impl std::ops::Deref for ContactDisplayRef {
    type Target = ContactDisplayMap;
    fn deref(&self) -> &Self::Target {
        self.0.display_map()
    }
}

type CachedMediaSenders = (i64, i64, Arc<crate::db::RoomMediaSendersPage>);
type WriteJob = Box<dyn FnOnce(std::result::Result<&mut ArchiveDb, &str>) + Send + 'static>;

enum WriteCmd {
    Run(WriteJob),
    Shutdown,
}

fn panic_payload_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Configuration for building the `wx-db web` router.
#[derive(Debug, Clone, Default)]
pub struct WebConfig {
    pub api_token: Option<String>,
    pub sync_token: Option<String>,
    /// Coalesced Tantivy flush interval for `/api/sync/*`. When `None`, reads
    /// `WX_DB_SEARCH_FLUSH_SECS` (default 45s). `Duration::ZERO` flushes synchronously.
    pub search_flush_interval: Option<Duration>,
}

/// Bounded pool of warm read-only SQLite WAL connections.
///
/// Keeping warm idle read-only handles eliminates per-request connection setup / schema parsing
/// and prevents `sqlite3_close()` last-connection forced WAL checkpoints when `WriteActor`
/// releases its writer connection after 200ms idle.
struct ReadPool {
    root: PathBuf,
    conns: Mutex<Vec<(ArchiveDb, i64)>>,
    sem: Arc<tokio::sync::Semaphore>,
}

struct PooledReadDb {
    pool: Arc<ReadPool>,
    conn: Option<ArchiveDb>,
    last_data_version: i64,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

impl std::ops::Deref for PooledReadDb {
    type Target = ArchiveDb;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("pooled read db present")
    }
}

impl Drop for PooledReadDb {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if let Ok(mut guard) = self.pool.conns.lock() {
                if guard.len() < READ_POOL_SIZE {
                    guard.push((conn, self.last_data_version));
                }
            }
        }
    }
}

impl ReadPool {
    fn new(root: PathBuf, initial_conn: ArchiveDb) -> Arc<Self> {
        let dv = initial_conn.data_version().unwrap_or(0);
        let mut conns = Vec::with_capacity(READ_POOL_SIZE);
        conns.push((initial_conn, dv));
        Arc::new(Self {
            root,
            conns: Mutex::new(conns),
            sem: Arc::new(tokio::sync::Semaphore::new(READ_POOL_SIZE)),
        })
    }

    async fn acquire(self: &Arc<Self>) -> Result<PooledReadDb> {
        let permit = self
            .sem
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| anyhow::anyhow!("read pool closed"))?;
        let existing = self.conns.lock().expect("read pool lock").pop();
        let (conn, last_data_version) = match existing {
            Some(pair) => pair,
            None => {
                let root = self.root.clone();
                tokio::task::spawn_blocking(move || -> Result<(ArchiveDb, i64)> {
                    let db = ArchiveDb::open_readonly(&root)?;
                    let dv = db.data_version().unwrap_or(0);
                    Ok((db, dv))
                })
                .await
                .context("read pool open task panicked")??
            }
        };
        Ok(PooledReadDb {
            pool: Arc::clone(self),
            conn: Some(conn),
            last_data_version,
            _permit: permit,
        })
    }
}

type ArticleHtmlLruEntry = ((i64, i64), (String, usize));

/// Small in-memory LRU cache for sanitized offline article HTML `(article_id, updated_ms) -> (safe_html, missing_images)`.
struct ArticleHtmlLru {
    entries: Mutex<VecDeque<ArticleHtmlLruEntry>>,
}

impl ArticleHtmlLru {
    fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(ARTICLE_HTML_LRU_CAP)),
        }
    }

    fn get(&self, key: (i64, i64)) -> Option<(String, usize)> {
        let mut guard = self.entries.lock().expect("article_html_cache lock");
        let pos = guard.iter().position(|(k, _)| *k == key)?;
        let item = guard.remove(pos)?;
        let val = item.1.clone();
        guard.push_back(item);
        Some(val)
    }

    fn put(&self, key: (i64, i64), safe_html: String, missing_images: usize) {
        let mut guard = self.entries.lock().expect("article_html_cache lock");
        if let Some(pos) = guard.iter().position(|(k, _)| *k == key) {
            guard.remove(pos);
        } else if guard.len() >= ARTICLE_HTML_LRU_CAP {
            guard.pop_front();
        }
        guard.push_back((key, (safe_html, missing_images)));
    }
}

struct CachedTransferEntry {
    row: crate::db::TransferRow,
    direction: &'static str,
    payer_is_self: bool,
    receiver_is_self: bool,
    amount_cents: Option<i64>,
    currency: String,
    room_title: Option<String>,
    payer_name: Option<String>,
    receiver_name: Option<String>,
    counterpart_name: Option<String>,
    status_text: String,
    /// Precomputed lowercase haystack across room, payer, receiver, counterpart, memo, and amount.
    search_haystack: String,
}

struct CachedTransfers {
    fingerprint: (i64, i64),
    contact_ms: i64,
    self_wxid: Option<String>,
    entries: Arc<Vec<CachedTransferEntry>>,
}

/// Dedicated single-writer OS thread serializing all HTTP mutations, sync commits, and in-process
/// maintenance commits. Keeps one persistent warm `ArchiveDb` handle (preserving SQLite's 32 MiB
/// page cache and prepared statements) for the lifetime of the server daemon.
#[derive(Clone)]
struct WriteActor {
    tx: std::sync::mpsc::SyncSender<WriteCmd>,
    handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl WriteActor {
    fn spawn(root: PathBuf) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WriteCmd>(64);
        let handle = std::thread::Builder::new()
            .name("wx-db-writer".into())
            .spawn(move || {
                let mut db: Option<ArchiveDb> = None;
                while let Ok(cmd) = rx.recv() {
                    let job = match cmd {
                        WriteCmd::Run(job) => job,
                        WriteCmd::Shutdown => break,
                    };
                    if db.is_none() {
                        match ArchiveDb::open(&root) {
                            Ok(opened) => db = Some(opened),
                            Err(e) => {
                                let msg = format!("{e:#}");
                                job(Err(&msg));
                                continue;
                            }
                        }
                    }
                    if let Some(conn) = db.as_mut() {
                        job(Ok(conn));
                    }
                }
            })
            .context("failed to spawn wx-db Single-Writer Actor thread")?;
        Ok(Self {
            tx,
            handle: Arc::new(Mutex::new(Some(handle))),
        })
    }

    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ArchiveDb) -> Result<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<Result<T>>();
        let job: WriteJob = Box::new(move |db_res| {
            let out = match db_res {
                Ok(db) => {
                    let caught =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(db)));
                    match caught {
                        Ok(res) => res,
                        Err(payload) => {
                            if !db.conn().is_autocommit() {
                                let _ = db.conn().execute_batch("ROLLBACK;");
                            }
                            let msg = panic_payload_message(payload);
                            eprintln!("wx-db-writer job panicked (recovered): {msg}");
                            Err(anyhow::anyhow!("write job panicked: {msg}"))
                        }
                    }
                }
                Err(msg) => Err(anyhow::anyhow!("failed to open archive for write: {msg}")),
            };
            let _ = reply_tx.send(out);
        });
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || tx.send(WriteCmd::Run(job)))
            .await
            .context("write enqueue task panicked")?
            .map_err(|_| anyhow::anyhow!("Single-Writer Actor thread exited unexpectedly"))?;
        reply_rx
            .await
            .context("Single-Writer Actor dropped reply channel")?
    }

    async fn shutdown(&self) {
        let tx = self.tx.clone();
        let _ = tokio::task::spawn_blocking(move || tx.send(WriteCmd::Shutdown)).await;
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = tokio::task::spawn_blocking(move || h.join()).await;
        }
    }
}

struct WebState {
    paths: ArchivePaths,
    archive_uid: String,
    read_pool: Arc<ReadPool>,
    write_actor: WriteActor,
    search_flush_interval: Duration,
    dirty_pending: AtomicUsize,
    archive_gen: AtomicU64,
    last_search_flush: Mutex<Instant>,
    upload_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    search: RwLock<Option<SearchReader>>,
    search_refreshed_at: Mutex<Instant>,
    search_metrics: search_metrics::SearchMetrics,
    contacts: RwLock<Arc<ContactIndex>>,
    contacts_refreshing: Mutex<()>,
    ord_maps_cache: RwLock<(i64, Arc<search::OrdMaps>)>,
    transfers_cache: RwLock<Option<CachedTransfers>>,
    media_senders_cache: RwLock<HashMap<(String, String), CachedMediaSenders>>,
    article_html_cache: ArticleHtmlLru,
    self_wxid_cache: RwLock<Option<String>>,
    /// `(refreshed_at, stale, summary)` supporting lock-free Stale-While-Revalidate.
    status_cache: RwLock<Option<(Instant, bool, crate::db::StatusSummary)>>,
    status_refreshing: AtomicBool,
    #[cfg(feature = "ledger")]
    ledger_cache: Mutex<Option<CachedLedger>>,
    derivatives: DerivativeCache,
    api_token: Option<String>,
    sync_token: Option<String>,
    no_auth: bool,
    login_failures: Mutex<VecDeque<Instant>>,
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
        let contacts = Arc::new(ContactIndex::load(db.conn())?);
        let contact_max_ms = contacts.max_updated_ms();
        let ord_maps = Arc::new(search::load_ord_maps_fast(&db).unwrap_or_default());
        let self_wxid = db.self_wxid();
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
            archive_gen: AtomicU64::new(0),
            last_search_flush: Mutex::new(Instant::now()),
            upload_locks: Mutex::new(HashMap::new()),
            search: RwLock::new(search),
            search_refreshed_at: Mutex::new(Instant::now()),
            search_metrics: search_metrics::SearchMetrics::default(),
            contacts: RwLock::new(contacts),
            contacts_refreshing: Mutex::new(()),
            ord_maps_cache: RwLock::new((contact_max_ms, ord_maps)),
            transfers_cache: RwLock::new(None),
            media_senders_cache: RwLock::new(HashMap::new()),
            article_html_cache: ArticleHtmlLru::new(),
            self_wxid_cache: RwLock::new(self_wxid),
            status_cache: RwLock::new(None),
            status_refreshing: AtomicBool::new(false),
            #[cfg(feature = "ledger")]
            ledger_cache: Mutex::new(None),
            derivatives: DerivativeCache::default(),
            api_token: cleaned_api,
            sync_token: cleaned_sync,
            no_auth,
            login_failures: Mutex::new(VecDeque::new()),
            maintenance: MaintenanceRegistry::from_persisted(persisted_jobs),
            ffmpeg_available,
            silk_decoder_available,
        }))
    }

    async fn read_db(&self) -> Result<PooledReadDb> {
        self.read_pool.acquire().await
    }

    fn should_flush_search_now(&self, added_records: usize, force_flush: bool) -> bool {
        if added_records == 0 {
            return false;
        }
        let pending = self
            .dirty_pending
            .fetch_add(added_records, Ordering::AcqRel)
            + added_records;
        if force_flush
            || self.search_flush_interval.is_zero()
            || pending >= TANTIVY_FLUSH_DIRTY_THRESHOLD
        {
            return true;
        }
        let last = self
            .last_search_flush
            .lock()
            .expect("last_search_flush lock");
        last.elapsed() >= self.search_flush_interval
    }

    fn mark_search_flushed(&self) {
        self.dirty_pending.store(0, Ordering::Release);
        *self
            .last_search_flush
            .lock()
            .expect("last_search_flush lock") = Instant::now();
    }

    fn upload_lock(&self, sha256: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = self.upload_locks.lock().expect("upload_locks lock");
        if guard.len() > 512 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        guard
            .entry(sha256.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn spawn_status_refresh(self: &Arc<Self>) {
        if self.status_refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let st = Arc::clone(self);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.status_refreshing.store(false, Ordering::Release);
            return;
        };
        handle.spawn(async move {
            let db_res = st.read_db().await;
            let res = match db_res {
                Ok(db) => {
                    let st_bg = Arc::clone(&st);
                    tokio::task::spawn_blocking(move || {
                        st_bg.refresh_search();
                        db.status_summary()
                    })
                    .await
                }
                Err(e) => Ok(Err(e)),
            };
            if let Ok(Ok(v)) = res {
                *st.status_cache.write().expect("status_cache write") =
                    Some((Instant::now(), false, v));
            }
            st.status_refreshing.store(false, Ordering::Release);
        });
    }

    /// Check SQLite `PRAGMA data_version` on a pooled read connection so mutations performed by
    /// external CLI processes (`enrich`, `fetch-articles`, `purge`, `reparse-messages`) invalidate
    /// in-memory caches immediately instead of waiting for TTL expiry.
    fn sync_data_version(&self, db: &mut PooledReadDb) {
        if let Ok(dv) = db.data_version() {
            if dv != db.last_data_version {
                db.last_data_version = dv;
                self.archive_gen.fetch_add(1, Ordering::AcqRel);
                if let Some(entry) = self.status_cache.write().expect("status_cache write").as_mut()
                {
                    entry.1 = true;
                }
            }
        }
    }

    async fn after_write(self: &Arc<Self>, refresh_search: bool) {
        self.archive_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(entry) = self.status_cache.write().expect("status_cache write").as_mut() {
            entry.1 = true;
        }
        if refresh_search {
            let st = Arc::clone(self);
            let _ = tokio::task::spawn_blocking(move || st.force_refresh_search()).await;
        }
    }

    fn refresh_search(&self) {
        self.refresh_search_inner(false);
    }

    fn force_refresh_search(&self) {
        self.refresh_search_inner(true);
    }

    fn refresh_search_inner(&self, force: bool) {
        if !force {
            let last = self
                .search_refreshed_at
                .lock()
                .expect("search_refreshed_at lock");
            if last.elapsed() < SEARCH_REFRESH_MIN_INTERVAL {
                return;
            }
        }
        let mut guard = self.search.write().expect("search write lock");
        match guard.as_mut() {
            Some(r) => {
                if r.refresh().is_err() {
                    *guard = SearchReader::open(&self.paths, &self.archive_uid).ok();
                }
            }
            None => {
                *guard = SearchReader::open(&self.paths, &self.archive_uid).ok();
            }
        }
        *self
            .search_refreshed_at
            .lock()
            .expect("search_refreshed_at lock") = Instant::now();
    }

    fn contacts_latest_ms(db: &ArchiveDb) -> i64 {
        db.conn()
            .query_row(
                "SELECT COALESCE(MAX(updated_ms), 0) FROM contacts",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0)
    }

    fn get_contacts(&self, db: &ArchiveDb, latest_ms: Option<i64>) -> Arc<ContactIndex> {
        let latest = latest_ms.unwrap_or_else(|| Self::contacts_latest_ms(db));
        {
            let guard = self.contacts.read().expect("contacts read lock");
            if guard.max_updated_ms() == latest {
                return Arc::clone(&guard);
            }
        }
        // Singleflight reload: serialize concurrent reloaders and re-check after acquiring lock.
        let _sf = self
            .contacts_refreshing
            .lock()
            .expect("contacts_refreshing lock");
        {
            let guard = self.contacts.read().expect("contacts read lock");
            if guard.max_updated_ms() == latest {
                return Arc::clone(&guard);
            }
        }
        if let Ok(reloaded) = ContactIndex::load(db.conn()) {
            let arc = Arc::new(reloaded);
            let mut guard = self.contacts.write().expect("contacts write lock");
            if arc.max_updated_ms() >= guard.max_updated_ms() {
                *guard = Arc::clone(&arc);
            }
            return Arc::clone(&guard);
        }
        Arc::clone(&self.contacts.read().expect("contacts read lock"))
    }

    fn cached_room_media_senders(
        &self,
        db: &ArchiveDb,
        room_id: &str,
        kind: &str,
    ) -> Result<Arc<crate::db::RoomMediaSendersPage>> {
        let canonical_kind = match kind {
            "article" => "link",
            other => other,
        };
        let room_last_ts = db.room_last_ts(room_id).unwrap_or(0);
        let contact_ms = Self::contacts_latest_ms(db);
        let key = (room_id.to_string(), canonical_kind.to_string());
        {
            let guard = self
                .media_senders_cache
                .read()
                .expect("media_senders_cache read");
            if let Some((cached_ts, cached_cms, page)) = guard.get(&key) {
                if *cached_ts == room_last_ts && *cached_cms == contact_ms {
                    return Ok(Arc::clone(page));
                }
            }
        }
        let fresh = Arc::new(db.list_room_media_senders(room_id, canonical_kind)?);
        let mut guard = self
            .media_senders_cache
            .write()
            .expect("media_senders_cache write");
        if guard.len() >= MEDIA_SENDERS_CACHE_CAP {
            guard.clear();
        }
        guard.insert(key, (room_last_ts, contact_ms, Arc::clone(&fresh)));
        Ok(fresh)
    }

    fn cached_contact_display_map(&self, db: &ArchiveDb) -> ContactDisplayRef {
        ContactDisplayRef(self.get_contacts(db, None))
    }

    fn cached_contact_display_map_at(&self, db: &ArchiveDb, latest: i64) -> ContactDisplayRef {
        ContactDisplayRef(self.get_contacts(db, Some(latest)))
    }

    fn cached_ord_maps_at(&self, db: &ArchiveDb, latest: i64) -> Arc<search::OrdMaps> {
        {
            let guard = self
                .ord_maps_cache
                .read()
                .expect("ord_maps_cache read lock");
            if guard.0 == latest {
                return Arc::clone(&guard.1);
            }
        }
        let fresh = search::load_ord_maps_fast(db).unwrap_or_default();
        let mut guard = self
            .ord_maps_cache
            .write()
            .expect("ord_maps_cache write lock");
        if guard.0 == latest {
            return Arc::clone(&guard.1);
        }
        // Preserve previously-discovered non-contact ordinals when refreshing on a contacts update.
        let merged = if guard.1.is_complete {
            let mut m = (*guard.1).clone();
            m.room_map.extend(fresh.room_map);
            m.sender_map.extend(fresh.sender_map);
            Arc::new(m)
        } else {
            Arc::new(fresh)
        };
        *guard = (latest, Arc::clone(&merged));
        merged
    }

    fn store_complete_ord_maps(&self, latest: i64, full: &search::OrdMaps) {
        let mut guard = self
            .ord_maps_cache
            .write()
            .expect("ord_maps_cache write lock");
        *guard = (latest, Arc::new(full.clone()));
    }

    fn cached_self_wxid(&self, db: &ArchiveDb) -> Option<String> {
        {
            let guard = self
                .self_wxid_cache
                .read()
                .expect("self_wxid_cache read lock");
            if let Some(id) = guard.as_ref() {
                if !id.is_empty() && id != &db.meta().account {
                    return Some(id.clone());
                }
            }
        }
        let resolved = db.self_wxid();
        if let Some(ref id) = resolved {
            let mut guard = self
                .self_wxid_cache
                .write()
                .expect("self_wxid_cache write lock");
            *guard = Some(id.clone());
        }
        resolved
    }

    fn cached_transfers(&self, db: &ArchiveDb) -> Result<Arc<Vec<CachedTransferEntry>>> {
        let contact_ms = Self::contacts_latest_ms(db);
        self.cached_transfers_at(db, contact_ms)
    }

    fn cached_transfers_at(
        &self,
        db: &ArchiveDb,
        contact_ms: i64,
    ) -> Result<Arc<Vec<CachedTransferEntry>>> {
        let fp = db.transfers_fingerprint()?;
        let self_wxid = self.cached_self_wxid(db);
        {
            let guard = self
                .transfers_cache
                .read()
                .expect("transfers_cache read lock");
            if let Some(cached) = guard.as_ref() {
                if cached.fingerprint == fp
                    && cached.contact_ms == contact_ms
                    && cached.self_wxid == self_wxid
                {
                    return Ok(Arc::clone(&cached.entries));
                }
            }
        }
        let rows = db.list_transfers(50_000)?;
        let cmap = self.cached_contact_display_map_at(db, contact_ms);
        let entries: Vec<CachedTransferEntry> = rows
            .into_iter()
            .map(|t| {
                let (direction, payer_is_self, receiver_is_self) = classify_transfer_direction(
                    &t.kind,
                    t.room_id.as_deref(),
                    t.payer.as_deref(),
                    t.receiver.as_deref(),
                    t.outgoing,
                    self_wxid.as_deref(),
                );
                let is_mine = direction == "out";
                let room_title = t.room_id.as_deref().map(|r| resolve_contact(&cmap, r).0);
                let payer_name = t.payer.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let receiver_name = t.receiver.as_deref().map(|u| resolve_contact(&cmap, u).0);
                let status_text = if t.is_group_split {
                    "群收款".to_string()
                } else {
                    format_transfer_status(&t.kind, t.status_code)
                };
                let counterpart_name = if is_mine {
                    receiver_name.clone().or_else(|| room_title.clone())
                } else {
                    payer_name.clone().or_else(|| room_title.clone())
                };
                let (amount_cents, currency) = parse_amount_cents(t.amount.as_deref());

                // Precompute lowercase searchable text separated by NUL bytes so per-keystroke
                // filtering performs zero heap allocations.
                let mut hay = String::new();
                for s in [
                    room_title.as_deref(),
                    payer_name.as_deref(),
                    receiver_name.as_deref(),
                    counterpart_name.as_deref(),
                    t.memo.as_deref(),
                    t.amount.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !s.is_empty() {
                        if !hay.is_empty() {
                            hay.push('\0');
                        }
                        hay.push_str(&s.to_lowercase());
                    }
                }
                CachedTransferEntry {
                    row: t,
                    direction,
                    payer_is_self,
                    receiver_is_self,
                    amount_cents,
                    currency,
                    room_title,
                    payer_name,
                    receiver_name,
                    counterpart_name,
                    status_text,
                    search_haystack: hay,
                }
            })
            .collect();
        let fresh = Arc::new(entries);
        let mut guard = self
            .transfers_cache
            .write()
            .expect("transfers_cache write lock");
        *guard = Some(CachedTransfers {
            fingerprint: fp,
            contact_ms,
            self_wxid,
            entries: Arc::clone(&fresh),
        });
        Ok(fresh)
    }

    #[cfg(feature = "ledger")]
    fn cached_ledger_report(&self, db: &ArchiveDb) -> Result<Arc<wx_ledger::Report>> {
        let fp = db.statements_fingerprint()?;
        {
            let guard = self.ledger_cache.lock().expect("ledger_cache lock");
            if let Some(c) = guard.as_ref() {
                if c.fingerprint == fp {
                    return Ok(Arc::clone(&c.report));
                }
            }
        }
        let rep = Arc::new(db.ledger_report()?);
        let mut guard = self.ledger_cache.lock().expect("ledger_cache lock");
        *guard = Some(CachedLedger {
            fingerprint: fp,
            report: Arc::clone(&rep),
        });
        Ok(rep)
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
            "/api/admin/maintenance/fetch-emoticons",
            post(api_admin_fetch_emoticons),
        )
        .route("/api/admin/maintenance/enrich", post(api_admin_enrich))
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
    use super::maintenance::MaintenanceJobState;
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
            crate::db::RoomMemberRow::decl(&cfg),
            crate::db::ContactProfile::decl(&cfg),
            crate::db::BlobRefItem::decl(&cfg),
            crate::db::TagCountRow::decl(&cfg),
            crate::db::SavedSearchRow::decl(&cfg),
            crate::db::MomentNotificationRow::decl(&cfg),
            crate::db::MomentNotificationPage::decl(&cfg),
            crate::db::MomentRow::decl(&cfg),
            crate::search::Snippet::decl(&cfg),
            crate::search::SearchHitAttachment::decl(&cfg),
            crate::search::MessageHit::decl(&cfg),
            WebSearchHit::decl(&cfg),
            crate::search::StructuredFacets::decl(&cfg),
            crate::search::MessageSearchResponse::decl(&cfg),
            crate::search::ArticleHit::decl(&cfg),
            crate::search::ArticleSearchResponse::decl(&cfg),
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
    axum::serve(listener, app)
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

#[cfg(test)]
mod write_actor_tests {
    use super::*;

    #[tokio::test]
    async fn write_actor_survives_panicking_job_and_rolls_back_tx() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let _init = ArchiveDb::init(tmp.path(), "personal")?;
        drop(_init);

        let actor = WriteActor::spawn(tmp.path().to_path_buf())?;

        // Open an explicit SQLite transaction and panic before committing.
        let panic_res: Result<()> = actor
            .run(|db| {
                db.conn().execute_batch("BEGIN IMMEDIATE;")?;
                panic!("simulated write actor panic");
            })
            .await;
        let err = panic_res.expect_err("panicking job should return Err");
        assert!(
            err.to_string()
                .contains("write job panicked: simulated write actor panic"),
            "unexpected error: {err:#}"
        );

        // Writer thread stays alive and rolls back the interrupted transaction.
        let autocommit = actor.run(|db| Ok(db.conn().is_autocommit())).await?;
        assert!(
            autocommit,
            "open transaction should have been rolled back after panic"
        );

        actor.shutdown().await;
        Ok(())
    }
}

