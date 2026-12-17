//! Local & self-hosted HTTP/2 backend server (`wx-db web`).
//!
//! Reads use read-only SQLite WAL connections + in-memory `SearchReader` / `ContactIndex`.
//! All writes — both HTTPS sync ingestion (`/api/sync/*`, protected by least-privilege
//! `WX_DB_SYNC_TOKEN`) and owner Web UI mutations (annotations, room pinning, saved searches,
//! MHTML import, purge, protected by `WX_DB_API_TOKEN`) — are serialized through an in-process
//! Single-Writer Actor (`WriteActor`) that holds a warm `ArchiveDb` connection across bursts and
//! releases `write.lock` after brief idleness so offline CLI tools never stall.
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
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

use anyhow::{bail, ensure, Context, Result};
use axum::{
    body::{self, Body, Bytes},
    extract::{DefaultBodyLimit, Path as AxumPath, Query as AxumQuery, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Json, Response},
    routing::{get, patch, post, put},
    Router,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    articles::{import as article_import, render as article_render},
    contacts::ContactIndex,
    db::{ArchiveDb, ArchivePaths, IngestRecord, IngestStats, MessageRow, MomentRow, RoomMatchInfo},
    lexical,
    media::{self, DerivativeCache},
    objects,
    search::{self, ArticleSearchQuery, MessageSearchQuery, MomentSearchQuery, SearchReader},
    wechat::spool,
};

mod embedded_assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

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
const WRITE_ACTOR_IDLE_RELEASE: Duration = Duration::from_millis(200);
const MAX_SYNC_BLOB_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHUNKED_UPLOAD_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_UPLOAD_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const MAX_SYNC_STREAM_BYTES: usize = 128 * 1024 * 1024;
const MAX_SYNC_BATCH_BYTES: usize = 64 * 1024 * 1024;
const MAX_MISSING_CHECK_SHAS: usize = 10_000;
const MAX_UPGRADE_TARGET_QUERIES: usize = 128;

type ContactDisplayMap = HashMap<String, (String, Option<String>)>;
type CachedMediaSenders = (i64, i64, Arc<crate::db::RoomMediaSendersPage>);
type WriteJob = Box<dyn FnOnce(std::result::Result<&mut ArchiveDb, &str>) + Send + 'static>;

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
    conns: Mutex<Vec<ArchiveDb>>,
    sem: Arc<tokio::sync::Semaphore>,
}

struct PooledReadDb {
    pool: Arc<ReadPool>,
    conn: Option<ArchiveDb>,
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
                    guard.push(conn);
                }
            }
        }
    }
}

impl ReadPool {
    fn new(root: PathBuf, initial_conn: ArchiveDb) -> Arc<Self> {
        let mut conns = Vec::with_capacity(READ_POOL_SIZE);
        conns.push(initial_conn);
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
        let conn = match existing {
            Some(c) => c,
            None => {
                let root = self.root.clone();
                tokio::task::spawn_blocking(move || ArchiveDb::open_readonly(&root))
                    .await
                    .context("read pool open task panicked")??
            }
        };
        Ok(PooledReadDb {
            pool: Arc::clone(self),
            conn: Some(conn),
            _permit: permit,
        })
    }
}

/// Small in-memory LRU cache for sanitized offline article HTML `(article_id, updated_ms) -> (safe_html, missing_images)`.
struct ArticleHtmlLru {
    entries: Mutex<VecDeque<((i64, i64), (String, usize))>>,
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

/// Dedicated single-writer OS thread serializing all HTTP mutations and sync commits.
/// Keeps `ArchiveDb` + `write.lock` warm across back-to-back writes (200ms idle grace), then
/// releases `write.lock` so offline CLI jobs (`enrich`, `fetch-articles`, `rebuild`, `snapshot`)
/// can run without blocking.
#[derive(Clone)]
struct WriteActor {
    tx: std::sync::mpsc::SyncSender<WriteJob>,
}

impl WriteActor {
    fn spawn(root: PathBuf) -> Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<WriteJob>(64);
        std::thread::Builder::new()
            .name("wx-db-writer".into())
            .spawn(move || {
                let mut db: Option<ArchiveDb> = None;
                loop {
                    let job = if db.is_some() {
                        match rx.recv_timeout(WRITE_ACTOR_IDLE_RELEASE) {
                            Ok(j) => j,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                db = None;
                                continue;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(j) => j,
                            Err(_) => break,
                        }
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
        Ok(Self { tx })
    }

    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut ArchiveDb) -> Result<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<Result<T>>();
        let job: WriteJob = Box::new(move |db_res| {
            let out = match db_res {
                Ok(db) => f(db),
                Err(msg) => Err(anyhow::anyhow!("failed to open archive for write: {msg}")),
            };
            let _ = reply_tx.send(out);
        });
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || tx.send(job))
            .await
            .context("write enqueue task panicked")?
            .map_err(|_| anyhow::anyhow!("Single-Writer Actor thread exited unexpectedly"))?;
        reply_rx
            .await
            .context("Single-Writer Actor dropped reply channel")?
    }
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
    contacts: RwLock<Arc<ContactIndex>>,
    contacts_refreshing: Mutex<()>,
    contact_display_cache: RwLock<(i64, Arc<ContactDisplayMap>)>,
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
    ffmpeg_available: bool,
    silk_decoder_available: bool,
}

impl WebState {
    fn open(root: PathBuf, config: WebConfig) -> Result<Arc<Self>> {
        ArchiveDb::ensure_web_read_indexes(&root);
        let paths = ArchivePaths::new(&root);
        // Drain any orphaned `index_dirty` rows left behind by a prior crash between SQLite
        // commit and Tantivy commit (pure read-only check first; acquires write.lock only if dirty).
        let needs_index_catchup = ArchiveDb::open_readonly(&root)
            .ok()
            .and_then(|ro| {
                ro.conn()
                    .query_row("SELECT EXISTS(SELECT 1 FROM index_dirty LIMIT 1)", [], |r| {
                        r.get::<_, bool>(0)
                    })
                    .ok()
            })
            .unwrap_or(false);
        if needs_index_catchup && paths.tantivy_link().exists() {
            if let Ok(rw) = ArchiveDb::open(&root) {
                let _ = search::sync_dirty(&rw);
            }
        }
        let write_actor = WriteActor::spawn(root.clone())?;
        let db = ArchiveDb::open_readonly(&root)?;
        let archive_uid = db.meta().archive_uid.clone();
        let search = SearchReader::open(&paths, &archive_uid).ok();
        let contacts = Arc::new(ContactIndex::load(db.conn())?);
        let contact_max_ms = contacts.max_updated_ms();
        let cmap = Arc::new(db.contact_display_map().unwrap_or_default());
        let ord_maps = Arc::new(search::load_ord_maps_fast(&db).unwrap_or_default());
        let self_wxid = db.self_wxid();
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
            contacts: RwLock::new(contacts),
            contacts_refreshing: Mutex::new(()),
            contact_display_cache: RwLock::new((contact_max_ms, cmap)),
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

    async fn after_write(self: &Arc<Self>, refresh_search: bool) {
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

    fn cached_contact_display_map(&self, db: &ArchiveDb) -> Arc<ContactDisplayMap> {
        let latest = Self::contacts_latest_ms(db);
        self.cached_contact_display_map_at(db, latest)
    }

    fn cached_contact_display_map_at(&self, db: &ArchiveDb, latest: i64) -> Arc<ContactDisplayMap> {
        {
            let guard = self
                .contact_display_cache
                .read()
                .expect("contact_display_cache read lock");
            if guard.0 == latest {
                return Arc::clone(&guard.1);
            }
        }
        let fresh = Arc::new(db.contact_display_map().unwrap_or_default());
        let mut guard = self
            .contact_display_cache
            .write()
            .expect("contact_display_cache write lock");
        *guard = (latest, Arc::clone(&fresh));
        fresh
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
                for piece in [
                    room_title.as_deref(),
                    payer_name.as_deref(),
                    receiver_name.as_deref(),
                    counterpart_name.as_deref(),
                    t.memo.as_deref(),
                    t.amount.as_deref(),
                ] {
                    if let Some(s) = piece {
                        if !s.is_empty() {
                            if !hay.is_empty() {
                                hay.push('\0');
                            }
                            hay.push_str(&s.to_lowercase());
                        }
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

/// Build the Axum router with explicit `WebConfig`.
pub fn build_router_with_config(root: PathBuf, config: WebConfig) -> Result<Router> {
    let state = WebState::open(root, config)?;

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

    // Periodic 60-second lightweight reload to release deleted Tantivy segments even while idle.
    let bg = Arc::clone(&state);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            let bg2 = Arc::clone(&bg);
            let _ = tokio::task::spawn_blocking(move || bg2.force_refresh_search()).await;
        }
    });

    // Background coalesced Tantivy flusher for `/api/sync/*` ingestion.
    if !state.search_flush_interval.is_zero() {
        let flusher = Arc::clone(&state);
        tokio::spawn(async move {
            let tick_dur = Duration::from_secs(SEARCH_FLUSH_TICK_SECS)
                .min(flusher.search_flush_interval.max(Duration::from_secs(1)));
            let mut tick = tokio::time::interval(tick_dur);
            tick.tick().await; // skip immediate first tick
            loop {
                tick.tick().await;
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
                        let n = search::sync_dirty_opts(db, true)?;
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
        });
    }

    Ok(Router::new()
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
        .route("/api/articles/import-mhtml", post(api_article_import_mhtml))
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
            "/api/sync/batch",
            post(api_sync_batch).layer(DefaultBodyLimit::disable()),
        )
        .fallback(get(spa_fallback))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ))
        .layer(middleware::from_fn(compression_middleware))
        .layer(middleware::from_fn(security_headers_middleware))
        .layer(middleware::from_fn(slow_request_log_middleware))
        .with_state(state))
}

async fn serve_index() -> Response {
    match embedded_assets::get_embedded_asset("/index.html") {
        Some((bytes, mime)) => {
            let mut resp = (StatusCode::OK, bytes).into_response();
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            resp
        }
        None => (StatusCode::NOT_FOUND, "UI index missing").into_response(),
    }
}

async fn serve_ui_asset(AxumPath(path): AxumPath<String>) -> Response {
    let key = format!("/ui/{}", path.trim_start_matches('/'));
    match embedded_assets::get_embedded_asset(&key) {
        Some((bytes, mime)) => {
            let mut resp = (StatusCode::OK, bytes).into_response();
            let h = resp.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            resp
        }
        None => (StatusCode::NOT_FOUND, "asset not found").into_response(),
    }
}

async fn spa_fallback(req: Request) -> Response {
    let path = req.uri().path();
    if path.starts_with("/api/") || path.starts_with("/blob/") || path.starts_with("/ui/") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    // Check if an exact static asset exists at root (e.g. favicon), otherwise serve SPA index.html.
    if let Some((bytes, mime)) = embedded_assets::get_embedded_asset(path) {
        let mut resp = (StatusCode::OK, bytes).into_response();
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        return resp;
    }
    serve_index().await
}

fn static_compressed_cache() -> &'static RwLock<HashMap<(String, &'static str), Bytes>> {
    static CACHE: OnceLock<RwLock<HashMap<(String, &'static str), Bytes>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn compress_bytes(bytes: &[u8], encoding: &'static str) -> Option<Vec<u8>> {
    match encoding {
        "zstd" => zstd::bulk::compress(bytes, 3).ok(),
        "gzip" => {
            let mut enc =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            if enc.write_all(bytes).is_ok() {
                enc.finish().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

async fn compression_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let skip = path.starts_with("/blob/");
    let static_cache_path = path.starts_with("/ui/").then(|| path.to_string());
    let accept_enc = if skip {
        None
    } else {
        req.headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .and_then(pick_encoding)
    };

    let resp = next.run(req).await;
    let Some(encoding) = accept_enc else {
        return resp;
    };
    if resp.status() != StatusCode::OK || resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let is_compressible = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.starts_with("application/json")
                || ct.starts_with("application/javascript")
                || ct.starts_with("text/")
                || ct.starts_with("image/svg+xml")
        });
    if !is_compressible {
        return resp;
    }

    let static_cache_key = static_cache_path.map(|p| (p, encoding));
    if let Some(ref key) = static_cache_key {
        if let Some(cached) = static_compressed_cache()
            .read()
            .expect("static_compressed_cache read")
            .get(key)
            .cloned()
        {
            let (mut parts, _body) = resp.into_parts();
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(cached.len()));
            append_vary_accept_encoding(&mut parts.headers);
            return Response::from_parts(parts, Body::from(cached));
        }
    }

    if resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .is_some_and(|len| len > COMPRESS_MAX_BYTES)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let mut stream = body.into_data_stream();
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut total: usize = 0;
    while let Some(chunk_res) = stream.next().await {
        match chunk_res {
            Ok(chunk) => {
                total = total.saturating_add(chunk.len());
                chunks.push(chunk);
                if total > COMPRESS_MAX_BYTES {
                    let prefix = futures_util::stream::iter(
                        chunks.into_iter().map(Ok::<Bytes, axum::Error>),
                    );
                    return Response::from_parts(parts, Body::from_stream(prefix.chain(stream)));
                }
            }
            Err(_) => {
                let prefix = futures_util::stream::iter(
                    chunks.into_iter().map(Ok::<Bytes, axum::Error>),
                );
                return Response::from_parts(parts, Body::from_stream(prefix.chain(stream)));
            }
        }
    }
    let bytes: Bytes = if chunks.len() == 1 {
        chunks.pop().unwrap()
    } else {
        let mut buf = Vec::with_capacity(total);
        for c in chunks {
            buf.extend_from_slice(&c);
        }
        Bytes::from(buf)
    };
    if bytes.len() < COMPRESS_MIN_BYTES {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
        return Response::from_parts(parts, Body::from(bytes));
    }

    let compressed = if bytes.len() > COMPRESS_OFFLOAD_MIN_BYTES {
        let to_compress = bytes.clone();
        tokio::task::spawn_blocking(move || compress_bytes(&to_compress, encoding))
            .await
            .ok()
            .flatten()
    } else {
        compress_bytes(&bytes, encoding)
    };

    match compressed {
        Some(out) if out.len() < bytes.len() => {
            let out = Bytes::from(out);
            if let Some(key) = static_cache_key {
                let mut guard = static_compressed_cache()
                    .write()
                    .expect("static_compressed_cache write");
                if guard.len() >= STATIC_COMPRESS_CACHE_CAP && !guard.contains_key(&key) {
                    guard.clear();
                }
                guard.insert(key, out.clone());
            }
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
            append_vary_accept_encoding(&mut parts.headers);
            Response::from_parts(parts, Body::from(out))
        }
        _ => {
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}

fn pick_encoding(accept_encoding: &str) -> Option<&'static str> {
    let mut has_zstd = false;
    let mut has_gzip = false;
    for item in accept_encoding.split(',') {
        let mut parts = item.trim().split(';');
        let enc = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let rejected = parts.any(|p| {
            let p = p.trim();
            p.strip_prefix("q=")
                .and_then(|q| q.parse::<f32>().ok())
                .is_some_and(|v| v <= 0.0)
        });
        if rejected {
            continue;
        }
        if enc == "zstd" {
            has_zstd = true;
        } else if enc == "gzip" {
            has_gzip = true;
        }
    }
    if has_zstd {
        Some("zstd")
    } else if has_gzip {
        Some("gzip")
    } else {
        None
    }
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    match headers.get(header::VARY).and_then(|v| v.to_str().ok()) {
        Some(existing) if existing.to_ascii_lowercase().contains("accept-encoding") => {}
        Some(existing) => {
            if let Ok(val) = HeaderValue::from_str(&format!("{existing}, Accept-Encoding")) {
                headers.insert(header::VARY, val);
            }
        }
        None => {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
}

fn slow_http_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("WX_DB_SLOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SLOW_HTTP_MS)
    })
}

fn sanitize_uri_for_log(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let Some(query) = uri.query() else {
        return path.to_string();
    };
    let sanitized: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            if key.eq_ignore_ascii_case("token")
                || key.eq_ignore_ascii_case("api_token")
                || key.eq_ignore_ascii_case("sync_token")
            {
                format!("{key}=REDACTED")
            } else {
                pair.to_string()
            }
        })
        .collect();
    format!("{path}?{}", sanitized.join("&"))
}

async fn slow_request_log_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let started = Instant::now();
    let resp = next.run(req).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let threshold = slow_http_threshold_ms();
    if elapsed_ms >= threshold || status >= 500 {
        let safe_uri = sanitize_uri_for_log(&uri);
        eprintln!("[slow-http] {elapsed_ms}ms {status} {method} {safe_uri}");
    }
    resp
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
pub async fn serve(
    root: PathBuf,
    bind: SocketAddr,
    api_token: Option<String>,
    sync_token: Option<String>,
) -> Result<()> {
    let api_auth_on = api_token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let sync_auth_on = sync_token.as_deref().is_some_and(|t| !t.trim().is_empty());
    let app = build_router_with_tokens(root, api_token, sync_token)?;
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

fn extract_sync_token(headers: &HeaderMap) -> Option<&str> {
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
    if let Some(tok) = headers.get("x-sync-token").and_then(|v| v.to_str().ok()) {
        let tok = tok.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

async fn auth_middleware(State(st): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    if st.no_auth {
        return next.run(req).await;
    }
    let path = req.uri().path();

    // Least-privilege isolation: `/api/sync/*` ONLY accepts `WX_DB_SYNC_TOKEN` (never browser
    // cookies or `WX_DB_API_TOKEN`), and fails closed with 503 if `WX_DB_SYNC_TOKEN` is unset.
    if path.starts_with("/api/sync/") {
        let Some(expected_sync) = st.sync_token.as_deref() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sync API disabled: set WX_DB_SYNC_TOKEN",
            )
                .into_response();
        };
        if let Some(provided) = extract_sync_token(req.headers()) {
            if constant_time_eq(expected_sync.as_bytes(), provided.as_bytes()) {
                return next.run(req).await;
            }
        }
        return (
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"wx-db-sync\""),
            )],
            "unauthorized",
        )
            .into_response();
    }

    let Some(expected) = st.api_token.as_deref() else {
        return next.run(req).await;
    };
    let is_protected = path.starts_with("/api/") || path.starts_with("/blob/");
    if !is_protected
        || path == "/api/auth/status"
        || path == "/api/auth/login"
        || path == "/api/auth/logout"
    {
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

async fn api_auth_status(State(st): State<Arc<WebState>>, headers: HeaderMap) -> Response {
    let Some(expected) = st.api_token.as_deref() else {
        return Json(serde_json::json!({ "authenticated": true, "auth_enabled": false }))
            .into_response();
    };
    let authenticated = extract_request_token(&headers)
        .is_some_and(|provided| constant_time_eq(expected.as_bytes(), provided.as_bytes()));
    Json(serde_json::json!({
        "authenticated": authenticated,
        "auth_enabled": true,
    }))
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

async fn run_blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(resp) => resp,
        Err(e) => err_resp(anyhow::anyhow!("blocking web task failed: {e}")),
    }
}

async fn run_read<F>(st: Arc<WebState>, f: F) -> Response
where
    F: FnOnce(&Arc<WebState>, &ArchiveDb) -> Response + Send + 'static,
{
    let db = match st.read_db().await {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    run_blocking(move || f(&st, &db)).await
}

fn not_found_resp(err: anyhow::Error) -> Response {
    eprintln!("wx-db web not-found error: {err:#}");
    (StatusCode::NOT_FOUND, "not found").into_response()
}

// ============================================================================
// Status (B-7 honest metrics)
// ============================================================================

async fn api_status(State(st): State<Arc<WebState>>) -> Response {
    let cached_snapshot = {
        let guard = st.status_cache.read().expect("status_cache read");
        guard
            .as_ref()
            .map(|(ts, stale, v)| (*ts, *stale, v.clone()))
    };

    let summary_res = if let Some((ts, stale, cached)) = cached_snapshot {
        if stale || ts.elapsed() >= STATUS_CACHE_TTL {
            st.spawn_status_refresh();
        }
        Ok(cached)
    } else {
        match st.read_db().await {
            Ok(db) => {
                let st_bg = Arc::clone(&st);
                match tokio::task::spawn_blocking(move || {
                    st_bg.refresh_search();
                    db.status_summary()
                })
                .await
                {
                    Ok(Ok(v)) => {
                        *st.status_cache.write().expect("status_cache write") =
                            Some((Instant::now(), false, v.clone()));
                        Ok(v)
                    }
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(anyhow::anyhow!("status task failed: {e}")),
                }
            }
            Err(e) => Err(e),
        }
    };

    match summary_res {
        Ok(v) => {
            let search_available = st.search.read().expect("search read lock").is_some();
            let index_state = if !search_available {
                "unavailable"
            } else if v.index_dirty > 0 {
                "dirty"
            } else {
                "ready"
            };
            Json(serde_json::json!({
                "archive_uid": v.archive_uid,
                "account": v.account,
                "messages": v.messages,
                "contacts": v.contacts,
                "blobs_present": v.blobs_present,
                "blobs_missing": v.blobs_missing,
                "blobs_purged": v.blobs_purged,
                "articles_total": v.articles_total,
                "articles_pending": v.articles_pending,
                "moments": v.moments,
                "emoticons": v.emoticons,
                "statements": v.statements,
                "index_dirty": v.index_dirty,
                "last_message_ts": v.last_message_ts,
                "last_ingest_ms": v.last_ingest_ms,
                "last_verify_ms": v.last_verify_ms,
                "last_backup_ms": v.last_backup_ms,
                "corrupt_blobs": v.corrupt_blobs,
                "index": {
                    "state": index_state,
                    "dirty_count": v.index_dirty,
                },
                "enrich": {
                    "ocr_done": v.ocr_done,
                    "ocr_total": v.ocr_total,
                    "voice_done": v.voice_done,
                    "voice_total": v.voice_total,
                    "ffmpeg_available": st.ffmpeg_available,
                    "silk_decoder_available": st.silk_decoder_available,
                },
            }))
            .into_response()
        }
        Err(e) => err_resp(e),
    }
}

// ============================================================================
// Rooms & Directory (B-1, B-2, B-13)
// ============================================================================

#[derive(Deserialize)]
struct RoomsParams {
    q: Option<String>,
    kind: Option<String>,
    pinned: Option<u8>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

async fn api_rooms(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<RoomsParams>,
) -> Response {
    run_read(st, move |st, db| {
        let query = p.q.as_deref().map(str::trim).unwrap_or("");
        let offset = p.cursor.unwrap_or(0);
        let limit = p.limit.unwrap_or(200).clamp(1, 1000);
        let pinned_only = p.pinned == Some(1);

        if query.is_empty() {
            let (total, page) = match db.list_rooms_page(p.kind.as_deref(), pinned_only, offset, limit) {
                Ok(v) => v,
                Err(e) => return err_resp(e),
            };
            let next_cursor = if offset + page.len() < total {
                Some((offset + page.len()).to_string())
            } else {
                None
            };
            return Json(serde_json::json!({
                "total": total,
                "items": page,
                "next_cursor": next_cursor,
            }))
            .into_response();
        }

        let cidx = st.get_contacts(db, None);
        let candidates = match db.list_room_search_candidates(p.kind.as_deref(), pinned_only) {
            Ok(v) => v,
            Err(e) => return err_resp(e),
        };

        let matched = cidx.match_rooms(query);
        let q_lower = query.to_lowercase();
        let mut ranked: Vec<(u8, crate::db::RoomSearchCandidate, RoomMatchInfo)> = Vec::new();
        for c in candidates {
            if let Some((grp, field, text)) = matched.get(&c.room_id) {
                ranked.push((
                    *grp,
                    c,
                    RoomMatchInfo {
                        field: field.clone(),
                        text: text.clone(),
                    },
                ));
            } else if c.title.to_lowercase().contains(&q_lower)
                || c.room_id.to_lowercase().contains(&q_lower)
            {
                let info = RoomMatchInfo {
                    field: "title".into(),
                    text: c.title.clone(),
                };
                ranked.push((0, c, info));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    let pa = a.1.pinned_ts.unwrap_or(0) > 0;
                    let pb = b.1.pinned_ts.unwrap_or(0) > 0;
                    pb.cmp(&pa)
                })
                .then_with(|| b.1.last_ts.cmp(&a.1.last_ts))
                .then_with(|| a.1.room_id.cmp(&b.1.room_id))
        });

        let total = ranked.len();
        let page_entries: Vec<_> = ranked.into_iter().skip(offset).take(limit).collect();
        let page_ids: Vec<String> = page_entries.iter().map(|(_, c, _)| c.room_id.clone()).collect();
        let mut hydrated = match db.load_room_summaries_by_ids(&page_ids) {
            Ok(v) => v,
            Err(e) => return err_resp(e),
        };
        let mut page = Vec::with_capacity(page_entries.len());
        for (_, cand, info) in page_entries {
            if let Some(mut summary) = hydrated.remove(&cand.room_id) {
                summary.match_info = Some(info);
                page.push(summary);
            }
        }
        let next_cursor = if offset + page.len() < total {
            Some((offset + page.len()).to_string())
        } else {
            None
        };

        Json(serde_json::json!({
            "total": total,
            "items": page,
            "next_cursor": next_cursor,
        }))
        .into_response()
    })
    .await
}

#[derive(Deserialize)]
struct RoomPinBody {
    pinned: bool,
}

async fn api_room_pin(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    Json(body): Json<RoomPinBody>,
) -> Response {
    let rid = room_id.clone();
    let pinned = body.pinned;
    let res = st
        .write_actor
        .run(move |db| db.set_room_pinned(&rid, pinned))
        .await;
    match res {
        Ok(pinned_ts) => Json(serde_json::json!({
            "ok": true,
            "room_id": room_id,
            "pinned_ts": pinned_ts,
        }))
        .into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct DirectoryParams {
    q: Option<String>,
    kind: Option<String>,
    room: Option<String>,
    limit: Option<usize>,
}

async fn api_directory(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<DirectoryParams>,
) -> Response {
    run_read(st, move |st, db| {
        let cidx = st.get_contacts(db, None);
        let res = cidx.search_directory(
            p.q.as_deref().unwrap_or(""),
            p.kind.as_deref().filter(|s| !s.trim().is_empty()),
            p.room.as_deref().filter(|s| !s.trim().is_empty()),
            p.limit.unwrap_or(20),
        );
        Json(res).into_response()
    })
    .await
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
    run_read(st, move |st, db| {
        let cidx = st.get_contacts(db, None);
        Json(cidx.search(&p.q, p.room.as_deref(), p.limit.unwrap_or(20))).into_response()
    })
    .await
}

// ============================================================================
// Search, Counts, Saved Searches, Tags (B-3, B-4, B-14, B-15)
// ============================================================================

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
    cursor: Option<String>,
    facets: Option<bool>,
}

async fn api_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let skip_facets = p.facets == Some(false);
        let contact_ms = WebState::contacts_latest_ms(db);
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
            cursor: p.cursor,
            skip_facets,
        };

        let result = if text.trim().is_empty() {
            db.filter_messages(&q)
        } else {
            st.refresh_search();
            let ord_maps = if skip_facets {
                None
            } else {
                Some(st.cached_ord_maps_at(db, contact_ms))
            };
            let guard = st.search.read().expect("search read lock");
            let Some(reader) = guard.as_ref() else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            };
            let mut on_full = |full: &search::OrdMaps| {
                st.store_complete_ord_maps(contact_ms, full);
            };
            reader.search_messages_with_maps(db, &q, ord_maps.as_deref(), Some(&mut on_full))
        };

        match result {
            Ok(mut v) => {
                let cmap = st.cached_contact_display_map_at(db, contact_ms);
                // Exclude group chat handles from the sender facet (system messages store room_id as sender).
                v.facets
                    .sender
                    .retain(|k, _| !k.ends_with("@chatroom") && !k.ends_with("@im.chatroom"));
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
                let mut facet_titles: HashMap<String, String> = HashMap::new();
                if !skip_facets {
                    let mut top_rooms: Vec<(&String, usize)> =
                        v.facets.room.iter().map(|(k, &c)| (k, c)).collect();
                    top_rooms.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
                    for (k, _) in top_rooms.into_iter().take(FACET_TITLES_TOP_N) {
                        facet_titles
                            .entry(k.clone())
                            .or_insert_with(|| resolve_contact(&cmap, k).0);
                    }
                    let mut top_senders: Vec<(&String, usize)> =
                        v.facets.sender.iter().map(|(k, &c)| (k, c)).collect();
                    top_senders.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
                    for (k, _) in top_senders.into_iter().take(FACET_TITLES_TOP_N) {
                        facet_titles
                            .entry(k.clone())
                            .or_insert_with(|| resolve_contact(&cmap, k).0);
                    }
                }
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "facets": v.facets,
                    "facet_titles": facet_titles,
                    "next_cursor": v.next_cursor,
                }))
                .into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

async fn api_search_counts(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let trimmed = text.trim();
        let contact_ms = WebState::contacts_latest_ms(db);

        let base_q = MessageSearchQuery {
            text: text.clone(),
            room: p.room.clone(),
            sender: p.sender.clone(),
            after: p.after,
            before: p.before,
            kind: p.kind.clone(),
            has_image: p.has_image.unwrap_or(false),
            same_image: p.same_image.unwrap_or(false),
            exclude: p.exclude.clone(),
            limit: 1,
            relevance: false,
            cursor: None,
            skip_facets: true,
        };

        // 1. Messages, Images, Files counts
        let (messages, images, files) = if trimmed.is_empty() {
            let msgs = db.filter_messages(&base_q).map(|r| r.total).unwrap_or(0);
            let mut img_q = base_q.clone();
            img_q.kind = None;
            img_q.has_image = true;
            let imgs = db.filter_messages(&img_q).map(|r| r.total).unwrap_or(0);
            let mut file_q = base_q.clone();
            file_q.kind = Some("file".into());
            let fls = db.filter_messages(&file_q).map(|r| r.total).unwrap_or(0);
            (msgs, imgs, fls)
        } else {
            st.refresh_search();
            let guard = st.search.read().expect("search read lock");
            let Some(reader) = guard.as_ref() else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            };
            let msgs = reader.count_messages(&base_q).unwrap_or(0);
            let mut img_q = base_q.clone();
            img_q.kind = Some("ocr".into());
            let imgs = reader.count_messages(&img_q).unwrap_or(0);
            let mut file_q = base_q.clone();
            file_q.kind = Some("file".into());
            let fls = reader.count_messages(&file_q).unwrap_or(0);
            (msgs, imgs, fls)
        };

        // 2. Contacts count
        let contacts = {
            let cidx = st.get_contacts(db, Some(contact_ms));
            let dir = cidx.search_directory(trimmed, None, p.room.as_deref(), 200);
            dir.people.len() + dir.rooms.len()
        };

        // 3. Moments & Articles counts
        let (moments, articles) = if trimmed.is_empty() {
            let mom = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM moments
                     WHERE (?1 IS NULL OR author = ?1)
                       AND (?2 IS NULL OR posted_ts >= ?2)
                       AND (?3 IS NULL OR posted_ts < ?3)",
                    rusqlite::params![p.sender.as_deref(), p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let art = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM articles
                     WHERE (?1 IS NULL OR COALESCE(published_ts, updated_ms / 1000) >= ?1)
                       AND (?2 IS NULL OR COALESCE(published_ts, updated_ms / 1000) < ?2)",
                    rusqlite::params![p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            (mom, art)
        } else {
            let guard = st.search.read().expect("search read lock");
            if let Some(reader) = guard.as_ref() {
                let mom = reader
                    .count_moments(&MomentSearchQuery {
                        text: text.clone(),
                        author: p.sender.clone(),
                        after: p.after,
                        before: p.before,
                        cursor: None,
                        limit: 0,
                    })
                    .unwrap_or(0);
                let art = reader
                    .count_articles(&ArticleSearchQuery {
                        text: text.clone(),
                        publisher: None,
                        state: None,
                        after: p.after,
                        before: p.before,
                        cursor: None,
                        limit: 0,
                        relevance: false,
                    })
                    .unwrap_or(0);
                (mom, art)
            } else {
                (0, 0)
            }
        };

        // 4. Ledger count (transfers + cached ledger settlements matching q/time)
        let cached_tr = st.cached_transfers_at(db, contact_ms).ok();
        let mut ledger_cnt = cached_tr
            .as_deref()
            .map(|entries| count_matching_transfers(entries, trimmed, p.after, p.before))
            .unwrap_or(0);
        #[cfg(feature = "ledger")]
        if let Ok(rep) = st.cached_ledger_report(db) {
            let q_low = trimmed.to_lowercase();
            let entry_matches = rep
                .confirmed_settlements
                .iter()
                .filter(|s| {
                    if let Some(a) = p.after {
                        if s.occurred_at.is_none_or(|ts| ts < a) {
                            return false;
                        }
                    }
                    if let Some(b) = p.before {
                        if s.occurred_at.is_none_or(|ts| ts >= b) {
                            return false;
                        }
                    }
                    if q_low.is_empty() {
                        return true;
                    }
                    let amt = wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale);
                    s.counterparty
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q_low)
                        || s.category
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                        || amt.contains(&q_low)
                })
                .count();
            ledger_cnt += entry_matches;
        }

        Json(serde_json::json!({
            "messages": messages,
            "contacts": contacts,
            "images": images,
            "files": files,
            "moments": moments,
            "articles": articles,
            "ledger": ledger_cnt,
        }))
        .into_response()
    })
    .await
}

fn count_matching_transfers(
    entries: &[CachedTransferEntry],
    q: &str,
    after: Option<i64>,
    before: Option<i64>,
) -> usize {
    let q_low = q.to_lowercase();
    let mut cnt = 0usize;
    for e in entries {
        if e.direction == "other" {
            continue;
        }
        let ts = e.row.begin_ts.unwrap_or(0);
        if let Some(a) = after {
            if ts < a {
                continue;
            }
        }
        if let Some(b) = before {
            if ts >= b {
                continue;
            }
        }
        if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
            continue;
        }
        cnt += 1;
    }
    cnt
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct SavedSearchFilters {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    has_image: Option<bool>,
    #[serde(default)]
    exclude: Vec<String>,
}

async fn api_saved_searches_list(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |st, db| {
        let rows = match db.list_saved_searches() {
            Ok(r) => r,
            Err(e) => return err_resp(e),
        };
        st.refresh_search();
        let guard = st.search.read().expect("search read lock");
        let reader = guard.as_ref();

        let out: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|row| {
                let filters: SavedSearchFilters =
                    serde_json::from_str(&row.filters_json).unwrap_or_default();
                let after_bound = Some(
                    filters
                        .after
                        .map(|a| a.max(row.last_seen_ts + 1))
                        .unwrap_or(row.last_seen_ts + 1),
                );
                let exclude_str = if filters.exclude.is_empty() {
                    None
                } else {
                    Some(filters.exclude.join(" "))
                };
                let mq = MessageSearchQuery {
                    text: row.q.clone(),
                    room: filters.room.clone(),
                    sender: filters.sender.clone(),
                    after: after_bound,
                    before: filters.before,
                    kind: filters.kind.clone(),
                    has_image: filters.has_image.unwrap_or(false),
                    same_image: false,
                    exclude: exclude_str,
                    limit: 1,
                    relevance: false,
                    cursor: None,
                    skip_facets: true,
                };
                let new_count = if row.q.trim().is_empty() {
                    db.filter_messages(&mq).map(|r| r.total).unwrap_or(0)
                } else if let Some(rd) = reader {
                    rd.count_messages(&mq).unwrap_or(0)
                } else {
                    0
                };
                serde_json::json!({
                    "id": row.id,
                    "name": row.name,
                    "q": row.q,
                    "filters": filters,
                    "last_seen_ts": row.last_seen_ts,
                    "new_count": new_count,
                })
            })
            .collect();
        Json(out).into_response()
    })
    .await
}

#[derive(Deserialize)]
struct SavedSearchCreateBody {
    name: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    filters: SavedSearchFilters,
}

async fn api_saved_searches_create(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SavedSearchCreateBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            let fjson = serde_json::to_string(&body.filters)?;
            let row = db.create_saved_search(&body.name, &body.q, &fjson)?;
            Ok(serde_json::json!({
                "id": row.id,
                "name": row.name,
                "q": row.q,
                "filters": body.filters,
                "last_seen_ts": row.last_seen_ts,
                "new_count": 0,
            }))
        })
        .await;
    match res {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
struct SavedSearchUpdateBody {
    name: Option<String>,
    last_seen_ts: Option<i64>,
}

async fn api_saved_searches_update(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<SavedSearchUpdateBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            let row = db.update_saved_search(id, body.name.as_deref(), body.last_seen_ts)?;
            let filters: SavedSearchFilters =
                serde_json::from_str(&row.filters_json).unwrap_or_default();
            Ok(serde_json::json!({
                "id": row.id,
                "name": row.name,
                "q": row.q,
                "filters": filters,
                "last_seen_ts": row.last_seen_ts,
                "new_count": 0,
            }))
        })
        .await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => not_found_resp(e),
    }
}

async fn api_saved_searches_delete(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| db.delete_saved_search(id))
        .await;
    match res {
        Ok(true) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "saved search not found").into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_tags(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_tags() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

// ============================================================================
// Articles (B-12)
// ============================================================================

#[derive(Deserialize)]
struct ArticleSearchParams {
    q: Option<String>,
    publisher: Option<String>,
    state: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    cursor: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
}

async fn api_article_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ArticleSearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        if text.trim().is_empty() {
            let lim = p.limit.unwrap_or(200).clamp(1, 500) as i64;
            let state_filter = p
                .state
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all");
            let res = (|| -> Result<search::ArticleSearchResponse> {
                let state_counts = db.article_state_counts()?;
                let mut conds: Vec<String> = Vec::new();
                let mut binds: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(pub_id) = p.publisher.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(pub_id.to_string().into());
                    conds.push(format!("publisher_id = ?{}", binds.len()));
                }
                if let Some(st_f) = state_filter {
                    if st_f == "todo" {
                        conds.push(
                            "capture_state IN ('pending', 'partial', 'blocked', 'failed')".to_string(),
                        );
                    } else {
                        binds.push(st_f.to_string().into());
                        conds.push(format!("capture_state = ?{}", binds.len()));
                    }
                }
                if let Some(after) = p.after {
                    binds.push(after.into());
                    conds.push(format!(
                        "COALESCE(published_ts, updated_ms / 1000) >= ?{}",
                        binds.len()
                    ));
                }
                if let Some(before) = p.before {
                    binds.push(before.into());
                    conds.push(format!(
                        "COALESCE(published_ts, updated_ms / 1000) < ?{}",
                        binds.len()
                    ));
                }
                let where_count = if conds.is_empty() {
                    "1=1".to_string()
                } else {
                    conds.join(" AND ")
                };
                let total: usize = db
                    .conn()
                    .query_row(
                        &format!("SELECT COUNT(*) FROM articles WHERE {where_count}"),
                        rusqlite::params_from_iter(binds.iter()),
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as usize;

                if let Some((cur_upd, cur_id)) = p.cursor.as_deref().and_then(|c| {
                    let mut it = c.split(':');
                    Some((it.next()?.parse::<i64>().ok()?, it.next()?.parse::<i64>().ok()?))
                }) {
                    let i1 = binds.len() + 1;
                    let i2 = i1 + 1;
                    binds.push(cur_upd.into());
                    binds.push(cur_id.into());
                    conds.push(format!(
                        "(updated_ms < ?{i1} OR (updated_ms = ?{i1} AND id < ?{i2}))"
                    ));
                }
                binds.push((lim + 1).into());
                let where_sql = if conds.is_empty() {
                    "1=1".to_string()
                } else {
                    conds.join(" AND ")
                };
                let sql = format!(
                    "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts, capture_state, updated_ms
                     FROM articles WHERE {where_sql} ORDER BY updated_ms DESC, id DESC LIMIT ?{}",
                    binds.len()
                );
                let mut stmt = db.conn().prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
                let mut hits = Vec::new();
                let mut has_more = false;
                let mut last_pair: Option<(i64, i64)> = None;
                let cmap = st.cached_contact_display_map(db);
                while let Some(r) = rows.next()? {
                    if hits.len() >= lim as usize {
                        has_more = true;
                        break;
                    }
                    let id: i64 = r.get(0)?;
                    let publisher_id: String = r.get(2)?;
                    let raw_pub_name: Option<String> = r.get(3)?;
                    let publisher_name = raw_pub_name
                        .filter(|s| !s.trim().is_empty() && s != &publisher_id)
                        .or_else(|| {
                            let resolved = resolve_contact(&cmap, &publisher_id).0;
                            (resolved != publisher_id).then_some(resolved)
                        });
                    let upd: i64 = r.get(7)?;
                    last_pair = Some((upd, id));
                    hits.push(search::ArticleHit {
                        id,
                        canonical_key: r.get(1)?,
                        publisher_id,
                        publisher_name,
                        title: r.get(4)?,
                        published_ts: r.get(5)?,
                        capture_state: r.get(6)?,
                        snippets: vec![],
                    });
                }
                let next_cursor = if has_more {
                    last_pair.map(|(u, i)| format!("{u}:{i}"))
                } else {
                    None
                };
                Ok(search::ArticleSearchResponse {
                    total,
                    hits,
                    next_cursor,
                    state_counts,
                })
            })();
            return match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            };
        }

        st.refresh_search();
        let guard = st.search.read().expect("search read lock");
        let Some(reader) = guard.as_ref() else {
            return (StatusCode::SERVICE_UNAVAILABLE, "search index unavailable").into_response();
        };
        let q = ArticleSearchQuery {
            text,
            publisher: p.publisher,
            state: p.state,
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: p.limit.unwrap_or(20),
            relevance: p.relevance.unwrap_or(false),
        };
        match reader.search_articles(db, &q) {
            Ok(mut v) => {
                let cmap = st.cached_contact_display_map(db);
                for h in &mut v.hits {
                    let missing = h
                        .publisher_name
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty() || s == h.publisher_id);
                    if missing {
                        let resolved = resolve_contact(&cmap, &h.publisher_id).0;
                        if resolved != h.publisher_id {
                            h.publisher_name = Some(resolved);
                        }
                    }
                }
                Json(v).into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

async fn api_article_read(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<article_render::RenderedArticle> {
            let mut doc = article_render::render_offline_with_html_cache(
                db,
                id,
                |key| st.article_html_cache.get(key),
                |key, html, missing| st.article_html_cache.put(key, html, missing),
            )?;
            let missing = doc
                .publisher_name
                .as_deref()
                .is_none_or(|s| s.trim().is_empty() || s == doc.publisher_id);
            if missing {
                let cmap = st.cached_contact_display_map(db);
                let resolved = resolve_contact(&cmap, &doc.publisher_id).0;
                if resolved != doc.publisher_id {
                    doc.publisher_name = Some(resolved);
                }
            }
            Ok(doc)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

async fn api_article_refetch(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| db.queue_article_refetch(id))
        .await;
    match res {
        Ok(queued) => Json(serde_json::json!({ "queued": queued })).into_response(),
        Err(e) => err_resp(e),
    }
}

async fn api_article_import_mhtml(State(st): State<Arc<WebState>>, body: Bytes) -> Response {
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let v = article_import::import_bytes(db, &body, true, None, None, true)?;
            st_w.mark_search_flushed();
            Ok(v)
        })
        .await;
    st.after_write(true).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

// ============================================================================
// Messages, Context, Room Media, Blob Refs (B-5, B-6, B-8, B-17)
// ============================================================================

#[derive(Deserialize)]
struct ContextParams {
    before: Option<usize>,
    after: Option<usize>,
}

async fn api_message_get(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<WebMessageRow> {
            let Some(row) = db.get_message_by_id(id)? else {
                anyhow::bail!("message {id} not found");
            };
            let rows = vec![row];
            let cmap = st.cached_contact_display_map(db);
            let self_wxid = st.cached_self_wxid(db);
            let tmap = db.transfer_info_for_messages(&rows).unwrap_or_default();
            let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
            let rmap = db.message_reply_previews(&rows).unwrap_or_default();
            let amap = db.message_article_refs(&rows).unwrap_or_default();
            let lmap = db.message_link_meta(&rows, &amap).unwrap_or_default();
            Ok(enrich_messages(
                rows,
                &cmap,
                self_wxid.as_deref(),
                &tmap,
                &smap,
                &rmap,
                &amap,
                &lmap,
            )
            .into_iter()
            .next()
            .expect("one message"))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

async fn api_message_context(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
    AxumQuery(p): AxumQuery<ContextParams>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<WebMessageRow>> {
            let rows = db.message_context(id, p.before.unwrap_or(20), p.after.unwrap_or(20))?;
            let cmap = st.cached_contact_display_map(db);
            let self_wxid = st.cached_self_wxid(db);
            let tmap = db.transfer_info_for_messages(&rows).unwrap_or_default();
            let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
            let rmap = db.message_reply_previews(&rows).unwrap_or_default();
            let amap = db.message_article_refs(&rows).unwrap_or_default();
            let lmap = db.message_link_meta(&rows, &amap).unwrap_or_default();
            Ok(enrich_messages(
                rows,
                &cmap,
                self_wxid.as_deref(),
                &tmap,
                &smap,
                &rmap,
                &amap,
                &lmap,
            ))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct RoomMsgParams {
    sender: Option<String>,
    before_ts: Option<i64>,
    before_seq: Option<i64>,
    before_id: Option<i64>,
    after_ts: Option<i64>,
    after_seq: Option<i64>,
    after_id: Option<i64>,
    around: Option<i64>,
    limit: Option<usize>,
}

async fn api_room_messages(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMsgParams>,
) -> Response {
    run_read(st, move |st, db| {
        let lim = p.limit.unwrap_or(50).clamp(1, 200);
        let before_cursor = match (p.before_ts, p.before_seq, p.before_id) {
            (Some(ts), Some(seq), Some(id)) => Some((ts, seq, id)),
            _ => None,
        };
        let after_cursor = match (p.after_ts, p.after_seq, p.after_id) {
            (Some(ts), Some(seq), Some(id)) => Some((ts, seq, id)),
            _ => None,
        };
        let res = (|| -> Result<Vec<WebMessageRow>> {
            let rows = if let Some(around_id) = p.around {
                let half = (lim / 2).max(1);
                let ctx = db.message_context(around_id, half, half)?;
                ctx.into_iter()
                    .filter(|m| {
                        m.room_id == room_id
                            && p.sender
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .is_none_or(|s| m.sender == s)
                    })
                    .collect()
            } else if let Some(ac) = after_cursor {
                db.room_messages_after(&room_id, p.sender.as_deref(), ac, lim)?
            } else {
                db.room_messages_filtered(&room_id, p.sender.as_deref(), before_cursor, lim)?
            };
            let cmap = st.cached_contact_display_map(db);
            let self_wxid = st.cached_self_wxid(db);
            let tmap = db.transfer_info_for_messages(&rows).unwrap_or_default();
            let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
            let rmap = db.message_reply_previews(&rows).unwrap_or_default();
            let amap = db.message_article_refs(&rows).unwrap_or_default();
            let lmap = db.message_link_meta(&rows, &amap).unwrap_or_default();
            Ok(enrich_messages(
                rows,
                &cmap,
                self_wxid.as_deref(),
                &tmap,
                &smap,
                &rmap,
                &amap,
                &lmap,
            ))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct RoomMediaParams {
    kind: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
    sender: Option<String>,
    /// Set `count=0` or `count=false` to skip `COUNT(*)` when the client fetches totals in
    /// parallel via `/api/rooms/{room_id}/media/senders`.
    count: Option<String>,
}

async fn api_room_media(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMediaParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind = p.kind.as_deref().unwrap_or("image");
        let want_total = !matches!(
            p.count.as_deref().map(str::trim),
            Some("0") | Some("false") | Some("False")
        );
        let res = (|| -> Result<crate::db::RoomMediaPage> {
            let mut page = db.list_room_media(
                &room_id,
                kind,
                p.cursor.as_deref(),
                p.limit.unwrap_or(60),
                p.sender.as_deref(),
                false,
            )?;
            if want_total && p.cursor.is_none() && page.total.is_none() {
                let senders_page = st.cached_room_media_senders(db, &room_id, kind)?;
                page.total = Some(senders_page.filtered_total(p.sender.as_deref()));
            }
            Ok(page)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct RoomMediaSendersParams {
    kind: Option<String>,
}

async fn api_room_media_senders(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMediaSendersParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind = p.kind.as_deref().unwrap_or("image");
        match st.cached_room_media_senders(db, &room_id, kind) {
            Ok(v) => Json((*v).clone()).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

async fn api_blob_refs(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.blob_refs(&sha256) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
struct BlobRefsBatchBody {
    shas: Vec<String>,
}

async fn api_blob_refs_batch(
    State(st): State<Arc<WebState>>,
    Json(body): Json<BlobRefsBatchBody>,
) -> Response {
    if body.shas.len() > MAX_BLOB_REFS_BATCH {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many shas in batch request (max {MAX_BLOB_REFS_BATCH})"),
        )
            .into_response();
    }
    run_read(st, move |_st, db| match db.blob_refs_batch(&body.shas) {
        Ok(refs) => Json(serde_json::json!({ "refs": refs })).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Serialize)]
struct WebMessageTransferInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    payer_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receiver_name: Option<String>,
    payer_is_self: bool,
    receiver_is_self: bool,
    direction: &'static str,
    status_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pay_subtype: Option<String>,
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
    transfer_info: Option<WebMessageTransferInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sticker_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_preview: Option<crate::db::ReplyPreview>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    articles: Vec<crate::db::MessageArticleRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_source: Option<String>,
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

fn format_transfer_status(kind: &str, code: Option<i64>) -> String {
    let code = code.unwrap_or(0);
    if kind == "red_envelope" {
        match code {
            1 => "待领取",
            2 => "已领取",
            3 => "已领完",
            4 => "已过期",
            _ => "红包",
        }
        .to_string()
    } else {
        match code {
            1 => "待收款",
            3 => "已收款",
            4 => "已退还",
            5 => "已过期",
            _ => "已记录",
        }
        .to_string()
    }
}

fn classify_transfer_direction(
    kind: &str,
    room_id: Option<&str>,
    payer: Option<&str>,
    receiver: Option<&str>,
    outgoing: Option<bool>,
    self_wxid: Option<&str>,
) -> (&'static str, bool, bool) {
    let payer_is_self = self_wxid.is_some() && payer == self_wxid;
    let receiver_is_self = self_wxid.is_some() && receiver == self_wxid;
    if payer_is_self {
        return ("out", true, receiver_is_self);
    }
    if receiver_is_self {
        return ("in", false, true);
    }
    if kind == "transfer" {
        if outgoing == Some(true) {
            return ("out", true, false);
        }
        let is_group = room_id.is_some_and(crate::db::is_group_room_id);
        if is_group {
            return ("other", false, false);
        }
        if payer.is_some() && receiver.is_some() && self_wxid.is_some() {
            return ("other", false, false);
        }
    }
    if outgoing.unwrap_or(false) {
        ("out", true, false)
    } else {
        ("in", false, true)
    }
}

fn enrich_messages(
    rows: Vec<MessageRow>,
    cmap: &HashMap<String, (String, Option<String>)>,
    self_wxid: Option<&str>,
    tmap: &HashMap<i64, crate::db::MessageTransferInfo>,
    smap: &HashMap<i64, String>,
    rmap: &HashMap<i64, crate::db::ReplyPreview>,
    amap: &HashMap<i64, Vec<crate::db::MessageArticleRef>>,
    lmap: &HashMap<i64, crate::wechat::rich::LinkCardMeta>,
) -> Vec<WebMessageRow> {
    rows.into_iter()
        .map(|mut msg| {
            if matches!(msg.msg_type, 10000 | 10002) && msg.text.contains("$wxid_") {
                msg.text = crate::wechat::rich::resolve_inline_wxid_placeholders(
                    &msg.text,
                    |handle| cmap.get(handle).map(|(name, _)| name.clone()),
                );
            } else if msg.msg_type == 1 && msg.text.contains("<a ") && msg.text.contains("</a>") {
                msg.text = crate::wechat::rich::strip_inline_html_tags(&msg.text);
            }
            let (sender_name, sender_avatar) = resolve_contact(cmap, &msg.sender);
            let (transfer_status, transfer_info) = match tmap.get(&msg.id) {
                Some(info) => {
                    let status_text = format_transfer_status(&info.kind, info.status_code);
                    if info.kind == "transfer" {
                        let is_group = crate::db::is_group_room_id(&msg.room_id);
                        let effective_payer = info.payer.as_deref();
                        let effective_receiver = info.receiver.as_deref().or_else(|| {
                            if is_group {
                                None
                            } else if msg.outgoing {
                                Some(msg.room_id.as_str())
                            } else {
                                self_wxid
                            }
                        });
                        let (direction, payer_is_self, receiver_is_self) =
                            classify_transfer_direction(
                                &info.kind,
                                Some(&msg.room_id),
                                effective_payer,
                                effective_receiver,
                                Some(msg.outgoing),
                                self_wxid,
                            );
                        let payer_name = effective_payer.map(|u| resolve_contact(cmap, u).0);
                        let receiver_name = effective_receiver.map(|u| resolve_contact(cmap, u).0);
                        (
                            Some(status_text.clone()),
                            Some(WebMessageTransferInfo {
                                payer_name,
                                receiver_name,
                                payer_is_self,
                                receiver_is_self,
                                direction,
                                status_text,
                                pay_subtype: info.pay_subtype.clone(),
                            }),
                        )
                    } else {
                        (Some(status_text), None)
                    }
                }
                None => (None, None),
            };
            let sticker_sha256 = smap.get(&msg.id).cloned();
            let reply_preview = rmap.get(&msg.id).cloned();
            let articles = amap.get(&msg.id).cloned().unwrap_or_default();
            let link_meta = lmap.get(&msg.id);
            let link_url = link_meta.and_then(|m| m.url.clone());
            let link_source = link_meta.and_then(|m| m.source.clone());
            WebMessageRow {
                msg,
                sender_name,
                sender_avatar,
                transfer_status,
                transfer_info,
                sticker_sha256,
                reply_preview,
                articles,
                link_url,
                link_source,
            }
        })
        .collect()
}

async fn api_room_members(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.list_room_members(&room_id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

async fn api_contact_profile(
    State(st): State<Arc<WebState>>,
    AxumPath(handle): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.contact_profile(&handle) {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "contact not found").into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

async fn api_emoticon_packages(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_emoticon_packages() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
struct EmoticonParams {
    package_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn api_emoticons(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<EmoticonParams>,
) -> Response {
    run_read(st, move |_st, db| {
        match db.list_emoticons_page(
            p.package_id.as_deref(),
            p.offset.unwrap_or(0),
            p.limit.unwrap_or(200),
        ) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct SolitaireParams {
    room: Option<String>,
    limit: Option<usize>,
}

async fn api_solitaires(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SolitaireParams>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<crate::db::SolitaireRow>> {
            let mut list = db.list_solitaires_filtered(p.room.as_deref(), p.limit.unwrap_or(100))?;
            let cmap = st.cached_contact_display_map(db);
            for s in &mut list {
                if let Some(ref rid) = s.room_id {
                    let missing = s
                        .room_title
                        .as_deref()
                        .is_none_or(|t| t.trim().is_empty() || t == rid);
                    if missing {
                        s.room_title = Some(resolve_contact(&cmap, rid).0);
                    }
                }
                if s.content.contains("<solitaire") {
                    s.content = crate::wechat::rich::parse_solitaire_content(&s.content, |u| {
                        cmap.get(u).map(|(name, _)| name.clone())
                    });
                }
            }
            Ok(list)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct FriendRequestParams {
    limit: Option<usize>,
    direction: Option<String>, // in | out
    q: Option<String>,
}

async fn api_friend_requests(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<FriendRequestParams>,
) -> Response {
    run_read(st, move |_st, db| {
        let lim = p.limit.unwrap_or(500).clamp(1, 2_000);
        let dir = p
            .direction
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "in" | "out"));
        let q_low = p
            .q
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let res = (|| -> Result<Vec<crate::db::FriendRequestRow>> {
            let mut rows = db.list_friend_requests(lim)?;
            if let Some(d) = dir {
                rows.retain(|r| if d == "out" { r.is_sender } else { !r.is_sender });
            }
            if !q_low.is_empty() {
                rows.retain(|r| {
                    r.display_name.to_lowercase().contains(&q_low)
                        || r.username.to_lowercase().contains(&q_low)
                        || r.content
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                        || r.remark
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                });
            }
            Ok(rows)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Moments & Notifications (B-11)
// ============================================================================

#[derive(Deserialize)]
struct MomentNotifParams {
    cursor: Option<String>,
    limit: Option<usize>,
}

async fn api_moment_notifications(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentNotifParams>,
) -> Response {
    run_read(st, move |_st, db| {
        match db.list_moment_notifications_paged(p.cursor.as_deref(), p.limit.unwrap_or(50)) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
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
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<WebMomentRow>> {
            let rows = db.list_moments(p.before_ts, p.limit.unwrap_or(40))?;
            let cmap = st.cached_contact_display_map(db);
            Ok(rows
                .into_iter()
                .map(|m| enrich_moment(m, &cmap))
                .collect::<Vec<_>>())
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
struct MomentSearchParams {
    q: Option<String>,
    author: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    cursor: Option<String>,
    limit: Option<usize>,
}

async fn api_moments_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentSearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        if text.trim().is_empty() {
            // Filter-only moments browse when q is empty.
            let lim = p.limit.unwrap_or(30).clamp(1, 200) as i64;
            let res = (|| -> Result<serde_json::Value> {
                let total: usize = db
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM moments
                         WHERE (?1 IS NULL OR author = ?1)
                           AND (?2 IS NULL OR posted_ts >= ?2)
                           AND (?3 IS NULL OR posted_ts < ?3)",
                        rusqlite::params![p.author.as_deref(), p.after, p.before],
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as usize;
                let cur_ts = p
                    .cursor
                    .as_deref()
                    .and_then(|c| c.parse::<i64>().ok());
                let mut stmt = db.conn().prepare(
                    "SELECT m.id, m.tid, m.author,
                            COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                            c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                            m.media_json, m.likes_json, m.comments_json, m.note, m.tags_json
                     FROM moments m
                     LEFT JOIN contacts c ON c.handle = m.author
                     WHERE (?1 IS NULL OR m.author = ?1)
                       AND (?2 IS NULL OR m.posted_ts >= ?2)
                       AND (?3 IS NULL OR m.posted_ts < ?3)
                       AND (?4 IS NULL OR m.posted_ts < ?4)
                     ORDER BY m.posted_ts DESC, m.id DESC
                     LIMIT ?5",
                )?;
                let mut rows = stmt.query(rusqlite::params![
                    p.author.as_deref(),
                    p.after,
                    p.before,
                    cur_ts,
                    lim + 1
                ])?;
                let cmap = st.cached_contact_display_map(db);
                let mut hits = Vec::new();
                let mut has_more = false;
                while let Some(r) = rows.next()? {
                    if hits.len() >= lim as usize {
                        has_more = true;
                        break;
                    }
                    let m = MomentRow {
                        id: r.get(0)?,
                        tid: r.get(1)?,
                        author: r.get(2)?,
                        author_name: r.get(3)?,
                        author_avatar: r.get(4)?,
                        posted_ts: r.get(5)?,
                        text: r.get(6)?,
                        location: r.get(7)?,
                        link_title: r.get(8)?,
                        link_url: r.get(9)?,
                        media_json: r.get(10)?,
                        likes_json: r.get(11)?,
                        comments_json: r.get(12)?,
                        note: r.get(13)?,
                        tags_json: r.get(14)?,
                    };
                    hits.push(enrich_moment(m, &cmap));
                }
                let next_cursor = if has_more {
                    hits.last().map(|h| h.moment.posted_ts.to_string())
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "total": total,
                    "hits": hits,
                    "next_cursor": next_cursor,
                }))
            })();
            return match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            };
        }

        st.refresh_search();
        let guard = st.search.read().expect("search read lock");
        let Some(reader) = guard.as_ref() else {
            return (StatusCode::SERVICE_UNAVAILABLE, "search index unavailable").into_response();
        };
        let mq = MomentSearchQuery {
            text,
            author: p.author,
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: p.limit.unwrap_or(30),
        };
        match reader.search_moments_query(db, &mq) {
            Ok(v) => {
                let cmap = st.cached_contact_display_map(db);
                let hits: Vec<WebMomentRow> = v
                    .hits
                    .into_iter()
                    .map(|m| enrich_moment(m, &cmap))
                    .collect();
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "next_cursor": v.next_cursor,
                }))
                .into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Transfers & Red Packets (B-10)
// ============================================================================

#[derive(Deserialize)]
struct TransferParams {
    kind: Option<String>,
    direction: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    q: Option<String>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

#[derive(Serialize)]
struct WebTransferRow {
    #[serde(flatten)]
    transfer: crate::db::TransferRow,
    amount_cents: Option<i64>,
    currency: String,
    room_title: Option<String>,
    payer_name: Option<String>,
    receiver_name: Option<String>,
    payer_is_self: bool,
    receiver_is_self: bool,
    counterpart_name: Option<String>,
    status_text: String,
    direction: &'static str,
    is_mine: bool,
}

fn parse_amount_cents(amount: Option<&str>) -> (Option<i64>, String) {
    let Some(raw) = amount.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, "CNY".to_string());
    };
    let (currency, rest) = if let Some(s) = raw.strip_prefix('$') {
        ("USD", s)
    } else if let Some(s) = raw.strip_prefix("HK$") {
        ("HKD", s)
    } else if let Some(s) = raw.strip_prefix('¥').or_else(|| raw.strip_prefix('￥')) {
        ("CNY", s)
    } else {
        ("CNY", raw)
    };
    let clean: String = rest
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if clean.is_empty() {
        return (None, currency.to_string());
    }
    let cents = if let Some((whole, frac)) = clean.split_once('.') {
        let w = whole.parse::<i64>().ok();
        let f2 = match frac.len() {
            0 => Some(0i64),
            1 => frac.parse::<i64>().ok().map(|v| v * 10),
            _ => frac[..2].parse::<i64>().ok(),
        };
        match (w, f2) {
            (Some(wv), Some(fv)) => wv.checked_mul(100).and_then(|x| x.checked_add(fv)),
            _ => None,
        }
    } else {
        clean.parse::<i64>().ok().and_then(|w| w.checked_mul(100))
    };
    (cents, currency.to_string())
}

async fn api_transfers(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<TransferParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind_filter = p.kind.as_deref().map(str::trim).and_then(|k| match k {
            "" | "all" => None,
            "red_packet" | "red_envelope" => Some("red_envelope"),
            other => Some(other),
        });
        let dir_filter = p
            .direction
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "in" | "out"));
        let q_low = p
            .q
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let offset = p.cursor.unwrap_or(0);
        let limit = p.limit.unwrap_or(100).clamp(1, 500);

        let res = (|| -> Result<serde_json::Value> {
            let entries = st.cached_transfers(db)?;
            let mut total = 0usize;
            let mut in_count = 0usize;
            let mut in_sum_cents = 0i64;
            let mut out_count = 0usize;
            let mut out_sum_cents = 0i64;
            let mut items: Vec<WebTransferRow> = Vec::with_capacity(limit);

            for e in entries.iter() {
                if e.direction == "other" {
                    continue;
                }
                if let Some(kf) = kind_filter {
                    if e.row.kind != kf {
                        continue;
                    }
                }
                let ts = e.row.begin_ts.unwrap_or(0);
                if let Some(a) = p.after {
                    if ts < a {
                        continue;
                    }
                }
                if let Some(b) = p.before {
                    if ts >= b {
                        continue;
                    }
                }
                if let Some(df) = dir_filter {
                    if e.direction != df {
                        continue;
                    }
                }
                if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
                    continue;
                }

                if e.direction == "in" {
                    in_count += 1;
                    in_sum_cents += e.amount_cents.unwrap_or(0);
                } else if e.direction == "out" {
                    out_count += 1;
                    out_sum_cents += e.amount_cents.unwrap_or(0);
                }

                if total >= offset && items.len() < limit {
                    items.push(WebTransferRow {
                        transfer: e.row.clone(),
                        amount_cents: e.amount_cents,
                        currency: e.currency.clone(),
                        room_title: e.room_title.clone(),
                        payer_name: e.payer_name.clone(),
                        receiver_name: e.receiver_name.clone(),
                        payer_is_self: e.payer_is_self,
                        receiver_is_self: e.receiver_is_self,
                        counterpart_name: e.counterpart_name.clone(),
                        status_text: e.status_text.clone(),
                        direction: e.direction,
                        is_mine: e.direction == "out",
                    });
                }
                total += 1;
            }

            let next_cursor = if offset + items.len() < total {
                Some((offset + items.len()).to_string())
            } else {
                None
            };
            Ok(serde_json::json!({
                "total": total,
                "items": items,
                "summary": {
                    "in_count": in_count,
                    "in_sum_cents": in_sum_cents,
                    "out_count": out_count,
                    "out_sum_cents": out_sum_cents,
                },
                "next_cursor": next_cursor,
            }))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Read-Only Ledger P2 (cached Report; CSV import is CLI-only)
// ============================================================================

async fn api_ledger(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let statements = db.list_statements()?;
                let report = st.cached_ledger_report(db)?;
                Ok(serde_json::json!({
                    "enabled": true,
                    "report": report.as_ref(),
                    "statements": statements,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!({ "enabled": false })).into_response()
    }
}

#[derive(Deserialize)]
struct LedgerQueryParams {
    month: Option<String>,
    currency: Option<String>,
    q: Option<String>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

async fn api_ledger_summary(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerQueryParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let report = st.cached_ledger_report(db)?;
                let cached_tr = st.cached_transfers(db)?;
                let mut transfers_count: i64 = 0;
                let mut red_packets_count: i64 = 0;
                for e in cached_tr.iter() {
                    if e.row.kind == "red_envelope" {
                        red_packets_count += 1;
                    } else if e.row.kind == "transfer" && e.direction != "other" {
                        transfers_count += 1;
                    }
                }

                let mut months_set: BTreeSet<String> = BTreeSet::new();
                let mut currencies_set: BTreeSet<String> = BTreeSet::new();
                for s in &report.confirmed_settlements {
                    if let Some(m) = s.occurred_at.and_then(lexical::unix_secs_to_month_string) {
                        months_set.insert(m);
                    }
                    currencies_set.insert(s.amount.currency.clone());
                }
                let months: Vec<String> = months_set.into_iter().rev().collect();
                let currencies: Vec<String> = if currencies_set.is_empty() {
                    vec!["CNY".to_string()]
                } else {
                    currencies_set.into_iter().collect()
                };

                let target_currency = p
                    .currency
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_uppercase)
                    .unwrap_or_else(|| currencies[0].clone());
                let target_month = p
                    .month
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all");

                let mut expense_minor = 0i64;
                let mut income_minor = 0i64;
                let mut refund_minor = 0i64;
                let mut scale = 2u8;
                let mut matched_count = 0usize;

                for s in &report.confirmed_settlements {
                    if s.amount.currency != target_currency {
                        continue;
                    }
                    if let Some(tm) = target_month {
                        if s.occurred_at
                            .and_then(lexical::unix_secs_to_month_string)
                            .as_deref()
                            != Some(tm)
                        {
                            continue;
                        }
                    }
                    scale = s.amount.scale;
                    matched_count += 1;
                    match s.tx_kind {
                        wx_ledger::TxKind::Expense => expense_minor += s.amount.minor,
                        wx_ledger::TxKind::Income => income_minor += s.amount.minor,
                        wx_ledger::TxKind::Refund => refund_minor += s.amount.minor,
                        _ => {}
                    }
                }

                Ok(serde_json::json!({
                    "enabled": true,
                    "currency": target_currency,
                    "scale": scale,
                    "month": target_month,
                    "months": months,
                    "currencies": currencies,
                    "expense_minor": expense_minor,
                    "income_minor": income_minor,
                    "refund_minor": refund_minor,
                    "net_expense_minor": expense_minor - refund_minor,
                    "matched_count": matched_count,
                    "counts": {
                        "entries": report.confirmed_settlements.len(),
                        "transfers": transfers_count,
                        "red_packets": red_packets_count,
                        "issues": report.issues.len()
                            + report.pending_refund_allocations.len()
                            + report.match_candidates.len()
                            + report.parse_issues.len(),
                    },
                    "balance_verified": report.balance_verified,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        Json(serde_json::json!({ "enabled": false })).into_response()
    }
}

async fn api_ledger_entries(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerQueryParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let report = st.cached_ledger_report(db)?;
                let target_month = p
                    .month
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all");
                let target_currency = p
                    .currency
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all")
                    .map(str::to_uppercase);
                let q_low = p
                    .q
                    .as_deref()
                    .map(|s| s.trim().to_lowercase())
                    .unwrap_or_default();

                let mut matched: Vec<&wx_ledger::Settlement> = report
                    .confirmed_settlements
                    .iter()
                    .filter(|s| {
                        if let Some(ref cur) = target_currency {
                            if &s.amount.currency != cur {
                                return false;
                            }
                        }
                        if let Some(tm) = target_month {
                            if s.occurred_at
                                .and_then(lexical::unix_secs_to_month_string)
                                .as_deref()
                                != Some(tm)
                            {
                                return false;
                            }
                        }
                        if !q_low.is_empty() {
                            let amt = wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale);
                            let cp = s.counterparty.as_deref().unwrap_or("").to_lowercase();
                            let cat = s.category.as_deref().unwrap_or("").to_lowercase();
                            let kind = s.tx_kind.as_str();
                            if !(cp.contains(&q_low)
                                || cat.contains(&q_low)
                                || amt.contains(&q_low)
                                || kind.contains(&q_low))
                            {
                                return false;
                            }
                        }
                        true
                    })
                    .collect();
                matched.sort_by(|a, b| b.occurred_at.cmp(&a.occurred_at).then_with(|| a.id.cmp(&b.id)));

                let total = matched.len();
                let offset = p.cursor.unwrap_or(0);
                let limit = p.limit.unwrap_or(100).clamp(1, 500);
                let items: Vec<serde_json::Value> = matched
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .map(|s| {
                        let source = s
                            .status_history
                            .first()
                            .map(|h| {
                                if h.authoritative_source {
                                    "statement"
                                } else {
                                    "wechat"
                                }
                            })
                            .unwrap_or("statement");
                        serde_json::json!({
                            "id": s.id,
                            "occurred_at": s.occurred_at,
                            "tx_kind": s.tx_kind,
                            "direction": s.direction,
                            "status": s.status,
                            "amount": s.amount,
                            "amount_formatted": wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale),
                            "counterparty": s.counterparty,
                            "category": s.category,
                            "tags": s.tags,
                            "source": source,
                            "raw_status": s.status_history.last().and_then(|h| h.raw_status.as_deref()),
                        })
                    })
                    .collect();
                let next_cursor = if offset + items.len() < total {
                    Some((offset + items.len()).to_string())
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "total": total,
                    "items": items,
                    "next_cursor": next_cursor,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        Json(serde_json::json!({ "total": 0, "items": [], "next_cursor": null })).into_response()
    }
}

async fn api_ledger_issues(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| match st.cached_ledger_report(db) {
            Ok(report) => Json(serde_json::json!({
                "issues": report.issues,
                "pending_refunds": report.pending_refund_allocations,
                "match_candidates": report.match_candidates,
                "parse_issues": report.parse_issues,
            }))
            .into_response(),
            Err(e) => err_resp(e),
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!({
            "issues": [],
            "pending_refunds": [],
            "match_candidates": [],
            "parse_issues": [],
        }))
        .into_response()
    }
}

async fn api_ledger_statements(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<Vec<serde_json::Value>> {
                let statements = db.list_statements()?;
                let report = st.cached_ledger_report(db)?;
                let controls: HashMap<&str, &wx_ledger::StatementControlReport> = report
                    .statement_controls
                    .iter()
                    .map(|c| (c.file_id.as_str(), c))
                    .collect();
                let out: Vec<serde_json::Value> = statements
                    .into_iter()
                    .map(|s| {
                        let ctrl = controls.get(s.blob_sha256.as_str()).copied();
                        serde_json::json!({
                            "id": s.id,
                            "blob_sha256": s.blob_sha256,
                            "source": s.source,
                            "period_start": s.period_start,
                            "period_end": s.period_end,
                            "filename": s.filename,
                            "imported_ms": s.imported_ms,
                            "note": s.note,
                            "control": ctrl,
                        })
                    })
                    .collect();
                Ok(out)
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!([])).into_response()
    }
}

#[derive(Deserialize)]
struct LedgerExportParams {
    format: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
}

async fn api_ledger_export(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerExportParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let fmt = p.format.as_deref().unwrap_or("beancount");
            let res = (|| -> Result<(String, &'static str, &'static str)> {
                let cached = st.cached_ledger_report(db)?;
                let filtered_report: wx_ledger::Report;
                let report_ref: &wx_ledger::Report = if p.from.is_some() || p.to.is_some() {
                    let mut r = (*cached).clone();
                    let mut keep_ids = BTreeSet::new();
                    r.confirmed_settlements.retain(|s| {
                        let ok_from = p.from.is_none_or(|f| s.occurred_at.is_some_and(|ts| ts >= f));
                        let ok_to = p.to.is_none_or(|t| s.occurred_at.is_some_and(|ts| ts < t));
                        if ok_from && ok_to {
                            keep_ids.insert(s.id.clone());
                            true
                        } else {
                            false
                        }
                    });
                    r.journal_entries.retain(|je| {
                        je.settlement_id
                            .as_deref()
                            .is_some_and(|sid| keep_ids.contains(sid))
                    });
                    filtered_report = r;
                    &filtered_report
                } else {
                    cached.as_ref()
                };
                let mut buf: Vec<u8> = Vec::new();
                let (ct, fname) = match fmt {
                    "csv" => {
                        wx_ledger::export::write_csv(report_ref, &mut buf)?;
                        ("text/csv; charset=utf-8", "wx-db-ledger.csv")
                    }
                    _ => {
                        wx_ledger::export::write_beancount(report_ref, &mut buf)?;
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
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        (StatusCode::NOT_IMPLEMENTED, "ledger feature disabled").into_response()
    }
}

// ============================================================================
// Blobs & Owner Mutations (B-9)
// ============================================================================

#[derive(Deserialize)]
struct BlobParams {
    raw: Option<u8>,
    thumb: Option<u32>,
}

async fn api_blob(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
    AxumQuery(p): AxumQuery<BlobParams>,
    headers: HeaderMap,
) -> Response {
    st.derivatives
        .serve_blob(
            &st.paths,
            &sha256,
            p.raw.unwrap_or(0) != 0,
            p.thumb,
            &headers,
        )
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
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let note_arg = body.note.as_ref().map(|opt| opt.as_deref());
            db.set_annotation(&body.kind, body.id, note_arg, body.tags.as_deref())?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(())
        })
        .await;
    st.after_write(true).await;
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
    let res = st
        .write_actor
        .run(move |db| {
            db.purge_blob(
                &body.sha256,
                body.reason.as_deref().unwrap_or("owner purge"),
                body.block_rescan.unwrap_or(true),
            )
        })
        .await;
    st.after_write(false).await;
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
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let rep = db.purge_record(
                &body.kind,
                body.id,
                body.block_rescan.unwrap_or(true),
                false,
            )?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(rep)
        })
        .await;
    st.after_write(true).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

// ============================================================================
// HTTPS Sync Ingestion API (`/api/sync/*`, protected by `WX_DB_SYNC_TOKEN`)
// ============================================================================

async fn api_sync_status(State(st): State<Arc<WebState>>) -> Response {
    api_status(State(st)).await
}

#[derive(Deserialize)]
struct SyncBlobsMissingBody {
    sha256: Vec<String>,
}

#[derive(Deserialize)]
struct SyncUpgradeTargetsBody {
    targets: Vec<crate::db::ThumbUpgradeQuery>,
}

async fn api_sync_attachment_upgrade_targets(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncUpgradeTargetsBody>,
) -> Response {
    if body.targets.len() > MAX_UPGRADE_TARGET_QUERIES {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many targets in single request (max {MAX_UPGRADE_TARGET_QUERIES})"),
        )
            .into_response();
    }
    for t in &body.targets {
        let role = t.role.trim();
        if role != "video" && role != "image" {
            return (
                StatusCode::BAD_REQUEST,
                format!("unsupported upgrade role: {role:?}"),
            )
                .into_response();
        }
        let sha = t.thumb_sha256.trim().to_ascii_lowercase();
        if objects::validate_sha256(&sha).is_err() {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid SHA-256 digest: {:?}", t.thumb_sha256),
            )
                .into_response();
        }
    }
    let targets = body.targets;
    run_read(st, move |_st, db| {
        match db.find_thumb_upgrade_targets(&targets) {
            Ok(matches) => Json(serde_json::json!({ "matches": matches })).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        }
    })
    .await
}

async fn api_sync_blobs_missing(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncBlobsMissingBody>,
) -> Response {
    if body.sha256.len() > MAX_MISSING_CHECK_SHAS {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many hashes in single request (max {MAX_MISSING_CHECK_SHAS})"),
        )
            .into_response();
    }
    let paths = st.paths.clone();
    let db = match st.read_db().await {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    run_blocking(move || {
        let blocked = db.blocked_blob_filter().unwrap_or_default();
        let mut missing = Vec::new();
        for sha in &body.sha256 {
            let lower = sha.trim().to_ascii_lowercase();
            let Ok(dst) = objects::object_path(&paths, &lower) else {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("invalid SHA-256 digest: {sha:?}"),
                )
                    .into_response();
            };
            // Never ask clients to re-upload purged or blocklisted blobs.
            if !blocked.is_blocked(&lower) && !dst.exists() {
                missing.push(lower);
            }
        }
        Json(serde_json::json!({ "missing": missing })).into_response()
    })
    .await
}

struct TempPathGuard {
    path: Option<PathBuf>,
}

impl TempPathGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &std::path::Path {
        self.path.as_deref().expect("temp path active")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

async fn api_sync_blob_put(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
    body: Body,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };
    if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
        let len = tokio::fs::metadata(&dst)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        return Json(serde_json::json!({
            "sha256": sha,
            "bytes": len,
            "existed": true,
        }))
        .into_response();
    }
    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            return Json(serde_json::json!({
                "sha256": sha,
                "bytes": 0,
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let parent = dst.parent().expect("object shard dir").to_path_buf();
    if let Err(e) = tokio::fs::create_dir_all(&parent).await {
        return err_resp(e.into());
    }
    let tmp_path = parent.join(format!(".put-{}.tmp", uuid::Uuid::new_v4()));
    let mut tmp_file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return err_resp(e.into()),
    };
    let mut tmp_guard = TempPathGuard::new(tmp_path);

    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(tmp_file);
                return (
                    StatusCode::BAD_REQUEST,
                    format!("stream read error: {e}"),
                )
                    .into_response();
            }
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_SYNC_BLOB_BYTES {
            drop(tmp_file);
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("blob exceeds max single-PUT size ({MAX_SYNC_BLOB_BYTES} bytes); use chunked upload"),
            )
                .into_response();
        }
        hasher.update(&chunk);
        if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut tmp_file, chunk.as_ref()).await {
            drop(tmp_file);
            return err_resp(e.into());
        }
    }

    let actual = hex::encode(hasher.finalize());
    if actual != sha {
        drop(tmp_file);
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("blob SHA-256 mismatch (expected {sha}, got {actual})"),
        )
            .into_response();
    }

    if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut tmp_file).await {
        drop(tmp_file);
        return err_resp(e.into());
    }
    let std_file = tmp_file.into_std().await;
    let install_res = tokio::task::spawn_blocking(move || -> Result<bool> {
        std_file.sync_all()?;
        drop(std_file);
        if dst.exists() {
            return Ok(true);
        }
        match fs::rename(tmp_guard.path(), &dst) {
            Ok(()) => {
                tmp_guard.disarm();
                if let Ok(dir_f) = File::open(&parent) {
                    let _ = dir_f.sync_all();
                }
                Ok(false)
            }
            Err(_) if dst.exists() => Ok(true),
            Err(e) => Err(e.into()),
        }
    })
    .await;

    match install_res {
        Ok(Ok(existed)) => Json(serde_json::json!({
            "sha256": sha,
            "bytes": total,
            "existed": existed,
        }))
        .into_response(),
        Ok(Err(e)) => err_resp(e),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

fn upload_part_path(paths: &ArchivePaths, sha256: &str) -> PathBuf {
    paths
        .incoming_dir()
        .join("uploads")
        .join(format!("{sha256}.part"))
}

#[derive(Deserialize)]
struct SyncUploadInitBody {
    sha256: String,
    total_bytes: u64,
}

async fn api_sync_upload_init(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncUploadInitBody>,
) -> Response {
    let sha = body.sha256.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };
    if body.total_bytes == 0 || body.total_bytes > MAX_CHUNKED_UPLOAD_TOTAL_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            format!("invalid total_bytes (must be 1..={MAX_CHUNKED_UPLOAD_TOTAL_BYTES})"),
        )
            .into_response();
    }

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;

    if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
        return Json(serde_json::json!({
            "status": "complete",
            "sha256": sha,
            "offset": body.total_bytes,
            "chunk_size": spool::UPLOAD_CHUNK_BYTES,
        }))
        .into_response();
    }
    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            return Json(serde_json::json!({
                "status": "complete",
                "sha256": sha,
                "offset": body.total_bytes,
                "chunk_size": spool::UPLOAD_CHUNK_BYTES,
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let part_path = upload_part_path(&st.paths, &sha);
    let total_bytes = body.total_bytes;
    let init_res = tokio::task::spawn_blocking(move || -> Result<u64> {
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if part_path.exists() {
            let cur_len = fs::metadata(&part_path)?.len();
            if cur_len <= total_bytes {
                return Ok(cur_len);
            }
            let _ = fs::remove_file(&part_path);
        }
        File::create(&part_path)?;
        Ok(0)
    })
    .await;

    match init_res {
        Ok(Ok(offset)) => Json(serde_json::json!({
            "status": "uploading",
            "sha256": sha,
            "offset": offset,
            "chunk_size": spool::UPLOAD_CHUNK_BYTES,
        }))
        .into_response(),
        Ok(Err(e)) => err_resp(e),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

async fn api_sync_upload_patch(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    if let Err(e) = objects::validate_sha256(&sha) {
        return (StatusCode::BAD_REQUEST, format!("{e}")).into_response();
    }
    let Some(offset) = headers
        .get("x-upload-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "missing or invalid X-Upload-Offset header",
        )
            .into_response();
    };
    let expected_chunk_sha = headers
        .get("x-chunk-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let bytes = match body::to_bytes(body, MAX_UPLOAD_CHUNK_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("chunk read failed or exceeds {MAX_UPLOAD_CHUNK_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };
    if let Some(ref want) = expected_chunk_sha {
        let actual = objects::sha256_bytes(&bytes);
        if actual != *want {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("chunk SHA-256 mismatch (expected {want}, got {actual})"),
            )
                .into_response();
        }
    }

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;
    let part_path = upload_part_path(&st.paths, &sha);

    let sha_bg = sha.clone();
    let patch_res =
        tokio::task::spawn_blocking(move || -> Result<std::result::Result<u64, u64>> {
            if !part_path.exists() {
                bail!("upload session not initialized for {sha_bg}");
            }
            let cur_len = fs::metadata(&part_path)?.len();
            if cur_len != offset {
                return Ok(Err(cur_len));
            }
            ensure!(
                cur_len.saturating_add(bytes.len() as u64) <= MAX_CHUNKED_UPLOAD_TOTAL_BYTES,
                "upload exceeds maximum allowed size"
            );
            let mut f = OpenOptions::new().append(true).open(&part_path)?;
            f.write_all(&bytes)?;
            f.flush()?;
            Ok(Ok(cur_len + bytes.len() as u64))
        })
        .await;

    match patch_res {
        Ok(Ok(Ok(new_offset))) => Json(serde_json::json!({
            "sha256": sha,
            "offset": new_offset,
        }))
        .into_response(),
        Ok(Ok(Err(expected_offset))) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "offset mismatch",
                "expected_offset": expected_offset,
            })),
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, format!("{e}")).into_response(),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

async fn api_sync_upload_complete(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;
    let part_path = upload_part_path(&st.paths, &sha);

    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Json(serde_json::json!({
                "sha256": sha,
                "bytes": 0,
                "status": "complete",
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let sha_bg = sha.clone();
    let complete_res = tokio::task::spawn_blocking(
        move || -> std::result::Result<u64, (StatusCode, String)> {
            if dst.exists() {
                let _ = fs::remove_file(&part_path);
                let len = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                return Ok(len);
            }
            if !part_path.exists() {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("upload part not found for {sha_bg}"),
                ));
            }
            let (actual, len) = objects::sha256_file(&part_path)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            if actual != sha_bg {
                let _ = fs::remove_file(&part_path);
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("completed upload SHA-256 mismatch (expected {sha_bg}, got {actual})"),
                ));
            }
            let parent = dst.parent().expect("object shard dir");
            fs::create_dir_all(parent)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            File::open(&part_path)
                .and_then(|f| f.sync_all())
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            if let Err(e) = fs::rename(&part_path, &dst) {
                if dst.exists() {
                    let _ = fs::remove_file(&part_path);
                } else {
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")));
                }
            }
            if let Ok(dir_f) = File::open(parent) {
                let _ = dir_f.sync_all();
            }
            Ok(len)
        },
    )
    .await;

    match complete_res {
        Ok(Ok(bytes)) => Json(serde_json::json!({
            "sha256": sha,
            "bytes": bytes,
            "status": "complete",
        }))
        .into_response(),
        Ok(Err((status, msg))) => (status, msg).into_response(),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

#[derive(Deserialize, Default)]
struct SyncIngestParams {
    #[serde(default)]
    no_index: Option<String>,
    #[serde(default)]
    flush_index: Option<String>,
}

impl SyncIngestParams {
    fn skip_index(&self) -> bool {
        self.no_index
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }

    fn force_flush(&self) -> bool {
        self.flush_index
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }
}

async fn api_sync_ingest_stream(
    State(st): State<Arc<WebState>>,
    AxumQuery(params): AxumQuery<SyncIngestParams>,
    body: Body,
) -> Response {
    let raw = match body::to_bytes(body, MAX_SYNC_STREAM_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("ingest-stream body failed or exceeds {MAX_SYNC_STREAM_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };

    // Phase 1 (outside Single-Writer Actor): parse stream frames, verify SHA-256 of every B
    // blob, install unblocked immutable blobs into `objects/`, and enforce mandatory `E\n` terminator.
    let paths = st.paths.clone();
    let blocked = match st.read_db().await {
        Ok(db) => tokio::task::spawn_blocking(move || db.blocked_blob_filter())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let staged = tokio::task::spawn_blocking(move || {
        spool::parse_and_stage_ingest_stream_with_filter(
            BufReader::new(raw.as_ref()),
            &paths,
            |sha| blocked.is_blocked(sha),
        )
    })
    .await;

    let (blobs_received, records) = match staged {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    let records_received = records.len();
    let no_index = params.skip_index();
    let force_flush = params.force_flush();

    // Phase 2 (inside Single-Writer Actor): atomic SQLite upsert + coalesced Tantivy flush.
    let st_w = Arc::clone(&st);
    let commit_res = st
        .write_actor
        .run(move |db| {
            let stats = if records.is_empty() {
                IngestStats::default()
            } else {
                db.ingest_batch(&records)?
            };
            let indexed = if !no_index && !records.is_empty() {
                if st_w.should_flush_search_now(records_received, force_flush) {
                    let n = search::sync_dirty_opts(db, false)?;
                    st_w.mark_search_flushed();
                    n
                } else {
                    0
                }
            } else {
                0
            };
            Ok(spool::IngestStreamReport {
                blobs_received,
                records_received,
                stats,
                indexed,
            })
        })
        .await;

    match commit_res {
        Ok(report) => {
            if report.records_received > 0 {
                st.after_write(report.indexed > 0).await;
            }
            Json(report).into_response()
        }
        Err(e) => err_resp(e),
    }
}

async fn api_sync_batch(
    State(st): State<Arc<WebState>>,
    AxumQuery(params): AxumQuery<SyncIngestParams>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let raw = match body::to_bytes(body, MAX_SYNC_BATCH_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("batch body failed or exceeds {MAX_SYNC_BATCH_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };

    let is_zstd = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("application/json"));

    let parsed = tokio::task::spawn_blocking(move || -> Result<Vec<IngestRecord>> {
        let payload: Vec<u8> = if is_zstd {
            use std::io::Read as _;
            let decoder =
                zstd::stream::read::Decoder::new(raw.as_ref()).context("invalid zstd header")?;
            let mut limited = decoder.take((MAX_SYNC_BATCH_BYTES + 1) as u64);
            let mut out = Vec::new();
            limited
                .read_to_end(&mut out)
                .context("invalid zstd batch payload")?;
            ensure!(
                out.len() <= MAX_SYNC_BATCH_BYTES,
                "decompressed batch exceeds maximum allowed size ({MAX_SYNC_BATCH_BYTES} bytes)"
            );
            out
        } else {
            raw.to_vec()
        };
        if is_json {
            #[derive(Deserialize)]
            struct JsonBatch {
                records: Vec<IngestRecord>,
            }
            let b: JsonBatch =
                serde_json::from_slice(&payload).context("invalid JSON batch payload")?;
            return Ok(b.records);
        }
        let mut records = Vec::new();
        for (idx, line) in payload.split(|&b| b == b'\n').enumerate() {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let rec: IngestRecord = serde_json::from_slice(line)
                .with_context(|| format!("invalid JSONL ingest record on line {}", idx + 1))?;
            records.push(rec);
        }
        Ok(records)
    })
    .await;

    let records = match parsed {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    let no_index = params.skip_index();
    let force_flush = params.force_flush();
    let records_len = records.len();
    let st_w = Arc::clone(&st);
    let commit_res = st
        .write_actor
        .run(move |db| {
            let stats = if records.is_empty() {
                IngestStats::default()
            } else {
                db.ingest_batch(&records)?
            };
            let indexed = if !no_index && !records.is_empty() {
                if st_w.should_flush_search_now(records_len, force_flush) {
                    let n = search::sync_dirty_opts(db, false)?;
                    st_w.mark_search_flushed();
                    n
                } else {
                    0
                }
            } else {
                0
            };
            Ok((stats, indexed))
        })
        .await;

    match commit_res {
        Ok((stats, indexed)) => {
            if records_len > 0 {
                st.after_write(indexed > 0).await;
            }
            Json(serde_json::json!({
                "stats": stats,
                "indexed_dirty": indexed,
            }))
            .into_response()
        }
        Err(e) => err_resp(e),
    }
}

#[cfg(test)]
mod slow_log_tests {
    use super::sanitize_uri_for_log;
    use axum::http::Uri;

    #[test]
    fn sanitize_uri_redacts_token_query_params_and_preserves_others() {
        let u1: Uri = "/api/rooms/r1/media?kind=link&token=supersecret&limit=36"
            .parse()
            .unwrap();
        assert_eq!(
            sanitize_uri_for_log(&u1),
            "/api/rooms/r1/media?kind=link&token=REDACTED&limit=36"
        );
        let u2: Uri = "/blob/abc?api_token=s1&SYNC_TOKEN=s2&thumb=240"
            .parse()
            .unwrap();
        assert_eq!(
            sanitize_uri_for_log(&u2),
            "/blob/abc?api_token=REDACTED&SYNC_TOKEN=REDACTED&thumb=240"
        );
        let u3: Uri = "/api/status".parse().unwrap();
        assert_eq!(sanitize_uri_for_log(&u3), "/api/status");
    }

    #[tokio::test]
    async fn compression_middleware_passes_through_oversized_streaming_body_intact() {
        use super::{compression_middleware, COMPRESS_MAX_BYTES};
        use axum::{
            body::{Body, Bytes},
            http::{header, StatusCode},
            middleware,
            response::Response,
            routing::get,
            Router,
        };

        let total_size = COMPRESS_MAX_BYTES + 128 * 1024;
        let chunk_size = 1024 * 1024;
        let app = Router::new()
            .route(
                "/big",
                get(move || async move {
                    let mut remaining = total_size;
                    let mut chunks = Vec::new();
                    while remaining > 0 {
                        let n = remaining.min(chunk_size);
                        chunks.push(Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'a'; n])));
                        remaining -= n;
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(Body::from_stream(futures_util::stream::iter(chunks)))
                        .unwrap()
                }),
            )
            .layer(middleware::from_fn(compression_middleware));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/big"))
            .header(header::ACCEPT_ENCODING, "zstd, gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
        let body = resp.bytes().await.unwrap();
        assert_eq!(
            body.len(),
            total_size,
            "oversized body must pass through intact instead of returning empty 200 OK"
        );
        srv.abort();
    }
}
