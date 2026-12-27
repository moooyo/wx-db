//! UniFFI in-process static library bridge exposing `wx-collector` directly to Swift (`WxDbSync`).
//!
//! Eliminates spawning the `wx-db` CLI subprocess from the macOS desktop app:
//! - [`run_doctor_json`] runs read-only SQLCipher/media diagnostics and returns JSON matching `DoctorReport`.
//! - [`run_sync_once_json`] runs one-shot incremental HTTPS/2 sync and returns JSON matching `SyncReport`.
//! - [`CollectorWatcher`] runs the real-time FSEvents/WAL watcher + memory-first HTTPS/2 spool
//!   inside a shared multi-threaded Tokio runtime with live callbacks and in-process RPC commands.

use std::{
    fmt,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

use wx_collector::wechat::{
    self,
    crypto::DerivedKeyCache,
    progress::{SyncProgress, SyncProgressMode, SyncProgressReporter, SyncStage},
    realtime::{
        open_watch_session, run_watch_session, WatchConfig, WatchControlHandle, WatchEventSink,
        WatchStatus,
    },
    spool::HttpSyncTransport,
};

uniffi::setup_scaffolding!();

static SHARED_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, CollectorFfiError> {
    let init = SHARED_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("wx-collector-ffi")
            .enable_all()
            .build()
            .map_err(|e| format!("failed to initialize collector Tokio runtime: {e}"))
    });
    match init {
        Ok(rt) => Ok(rt),
        Err(msg) => Err(CollectorFfiError::RuntimeError {
            message: msg.clone(),
        }),
    }
}

/// Errors surfaced across the UniFFI boundary to Swift.
#[derive(Debug, Clone, uniffi::Error)]
pub enum CollectorFfiError {
    InvalidConfig { message: String },
    KeyError { message: String },
    RuntimeError { message: String },
}

impl fmt::Display for CollectorFfiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig { message }
            | Self::KeyError { message }
            | Self::RuntimeError { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for CollectorFfiError {}

/// Configuration passed from Swift to [`run_sync_once_json`] and [`CollectorWatcher::start`].
#[derive(Debug, Clone, uniffi::Record)]
pub struct CollectorConfig {
    pub wechat_dir: String,
    pub wxid: String,
    pub account: String,
    /// Optional explicit 64-hex SQLCipher raw key. When `None` or empty, the key is loaded from
    /// `WX_DB_WECHAT_KEY` or macOS Keychain for `account`.
    pub key_hex: Option<String>,
    pub server_url: String,
    pub sync_token: String,
    pub spool_dir: String,
    /// When `true`, events batch in RAM and only spill to disk on budget/outage/recall/shutdown.
    /// When `false`, incoming events immediately persist to the disk outbox before upload.
    pub pure_memory_mode: bool,
    pub spool_max_ram_mb: u32,
    pub spill_after_secs: u64,
    pub flush_secs: u64,
    /// Periodic catch-up sync interval in seconds (`0` disables merged catch-up sync).
    pub catchup_interval_secs: u64,
    pub poll_ms: u64,
    pub idle_poll_ms: u64,
}

/// Operating mode of a live sync progress update delivered across UniFFI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CollectorSyncMode {
    Incremental,
    Backfill,
}

/// Real execution stage emitted by `wx-collector` during sync or disk backfill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CollectorSyncStage {
    Cursor,
    Extract,
    Media,
    Batches,
    Ack,
}

/// Strongly-typed live progress snapshot delivered across UniFFI.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct CollectorSyncProgress {
    pub mode: CollectorSyncMode,
    pub stage: CollectorSyncStage,
    pub fraction: f64,
    pub tracked_tables: u32,
    pub completed_shards: u32,
    pub total_shards: u32,
    pub extracted_records: u64,
    pub completed_media: u32,
    pub total_media: u32,
    pub uploaded_media_bytes: u64,
    pub total_media_bytes: u64,
    pub completed_batches: u32,
    pub total_batches: u32,
}

impl From<&SyncProgress> for CollectorSyncProgress {
    fn from(p: &SyncProgress) -> Self {
        Self {
            mode: match p.mode {
                SyncProgressMode::Incremental => CollectorSyncMode::Incremental,
                SyncProgressMode::Backfill => CollectorSyncMode::Backfill,
            },
            stage: match p.stage {
                SyncStage::Cursor => CollectorSyncStage::Cursor,
                SyncStage::Extract => CollectorSyncStage::Extract,
                SyncStage::Media => CollectorSyncStage::Media,
                SyncStage::Batches => CollectorSyncStage::Batches,
                SyncStage::Ack => CollectorSyncStage::Ack,
            },
            fraction: p.fraction,
            tracked_tables: p.tracked_tables,
            completed_shards: p.completed_shards,
            total_shards: p.total_shards,
            extracted_records: p.extracted_records,
            completed_media: p.completed_media,
            total_media: p.total_media,
            uploaded_media_bytes: p.uploaded_media_bytes,
            total_media_bytes: p.total_media_bytes,
            completed_batches: p.completed_batches,
            total_batches: p.total_batches,
        }
    }
}

/// Callback interface implemented by Swift to receive live watcher telemetry, progress, and logs.
#[uniffi::export(callback_interface)]
pub trait CollectorCallback: Send + Sync + 'static {
    fn on_log(&self, level: String, module: String, message: String);
    fn on_watch_status(&self, status_json: String);
    fn on_sync_progress(&self, progress: CollectorSyncProgress);
    fn on_watch_exited(&self, error_message: Option<String>);
}

struct FfiWatchEventSink {
    callback: Arc<dyn CollectorCallback>,
}

impl WatchEventSink for FfiWatchEventSink {
    fn on_status(&self, status: &WatchStatus) {
        if let Ok(json) = serde_json::to_string(status) {
            self.callback.on_watch_status(json);
        }
    }

    fn on_log(&self, level: &str, module: &str, message: &str) {
        self.callback
            .on_log(level.to_string(), module.to_string(), message.to_string());
    }

    fn on_sync_progress(&self, progress: &SyncProgress) {
        self.callback
            .on_sync_progress(CollectorSyncProgress::from(progress));
    }
}

fn require_non_empty<'a>(val: &'a str, field: &str) -> Result<&'a str, CollectorFfiError> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Err(CollectorFfiError::InvalidConfig {
            message: format!("{field} must not be empty"),
        });
    }
    Ok(trimmed)
}

fn resolve_raw_key(account: &str, key_hex: Option<&str>) -> Result<[u8; 32], CollectorFfiError> {
    if let Some(hex) = key_hex.map(str::trim).filter(|s| !s.is_empty()) {
        return wechat::keychain::parse_raw_key(hex).map_err(|e| CollectorFfiError::KeyError {
            message: format!("{e:#}"),
        });
    }
    wechat::keychain::load_key(account).map_err(|e| CollectorFfiError::KeyError {
        message: format!("{e:#}"),
    })
}

fn resolve_token(token: &str) -> String {
    let trimmed = token.trim();
    wechat::keychain::resolve_sync_token(if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    })
}

/// Run read-only WeChat diagnostics and return JSON matching Swift's `DoctorReport`.
#[uniffi::export]
pub fn run_doctor_json(
    wechat_dir: String,
    wxid: String,
    account: String,
    key_hex: Option<String>,
) -> Result<String, CollectorFfiError> {
    let wechat_dir = require_non_empty(&wechat_dir, "wechat_dir")?.to_string();
    let wxid = require_non_empty(&wxid, "wxid")?.to_string();
    let raw_key = resolve_raw_key(&account, key_hex.as_deref())?;

    let report = wechat::doctor(&PathBuf::from(wechat_dir), &wxid, &raw_key).map_err(|e| {
        CollectorFfiError::RuntimeError {
            message: format!("{e:#}"),
        }
    })?;
    serde_json::to_string(&report).map_err(|e| CollectorFfiError::RuntimeError {
        message: format!("failed to serialize DoctorReport: {e}"),
    })
}

/// Run a one-shot incremental HTTPS/2 sync and return JSON matching Swift's `SyncReport`.
#[uniffi::export]
pub fn run_sync_once_json(
    config: CollectorConfig,
    callback: Option<Box<dyn CollectorCallback>>,
) -> Result<String, CollectorFfiError> {
    let wechat_dir = PathBuf::from(require_non_empty(&config.wechat_dir, "wechat_dir")?);
    let wxid = require_non_empty(&config.wxid, "wxid")?.to_string();
    let spool_dir = PathBuf::from(require_non_empty(&config.spool_dir, "spool_dir")?);
    let server_url = require_non_empty(&config.server_url, "server_url")?.to_string();
    let raw_key = resolve_raw_key(&config.account, config.key_hex.as_deref())?;
    let sync_token = resolve_token(&config.sync_token);

    let callback: Option<Arc<dyn CollectorCallback>> = callback.map(Arc::from);
    let progress = callback.as_ref().map(|cb| {
        let cb = Arc::clone(cb);
        SyncProgressReporter::new(move |p| {
            cb.on_sync_progress(CollectorSyncProgress::from(&p));
        })
    });

    let rt = shared_runtime()?;
    let report = rt
        .block_on(async move {
            tokio::task::spawn_blocking(move || {
                let mut key_cache = DerivedKeyCache::default();
                let mut transport =
                    HttpSyncTransport::new(&server_url, &sync_token)?.with_progress(progress);
                wechat::sync_to_remote_with_transport(
                    &wechat_dir,
                    &wxid,
                    &raw_key,
                    &spool_dir,
                    &mut transport,
                    None,
                    &mut key_cache,
                    None,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("sync worker panicked: {e}"))?
        })
        .map_err(|e| {
            let msg = format!("{e:#}");
            if let Some(ref cb) = callback {
                cb.on_log("ERROR".into(), "sync".into(), msg.clone());
            }
            CollectorFfiError::RuntimeError { message: msg }
        })?;

    serde_json::to_string(&report).map_err(|e| CollectorFfiError::RuntimeError {
        message: format!("failed to serialize SyncReport: {e}"),
    })
}

/// In-process real-time WeChat WAL + FSEvents watcher with memory-first HTTPS/2 delivery.
#[derive(uniffi::Object)]
pub struct CollectorWatcher {
    handle: WatchControlHandle,
    done_rx: tokio::sync::watch::Receiver<bool>,
    stopped: AtomicBool,
}

#[uniffi::export]
impl CollectorWatcher {
    /// Validate configuration, open WeChat shards in read-only mode, and start the background
    /// watcher loop on the shared Tokio runtime.
    #[uniffi::constructor]
    pub fn start(
        config: CollectorConfig,
        callback: Box<dyn CollectorCallback>,
    ) -> Result<Arc<Self>, CollectorFfiError> {
        let wechat_dir = PathBuf::from(require_non_empty(&config.wechat_dir, "wechat_dir")?);
        let wxid = require_non_empty(&config.wxid, "wxid")?.to_string();
        let spool_dir = PathBuf::from(require_non_empty(&config.spool_dir, "spool_dir")?);
        let server_url = require_non_empty(&config.server_url, "server_url")?.to_string();
        let raw_key = resolve_raw_key(&config.account, config.key_hex.as_deref())?;
        let sync_token = resolve_token(&config.sync_token);

        let watch_cfg = WatchConfig {
            wechat_dir,
            wxid,
            raw_key,
            spool_dir: Some(spool_dir),
            server_url: Some(server_url),
            sync_token,
            pure_memory_mode: config.pure_memory_mode,
            max_mem_mb: (config.spool_max_ram_mb as usize).max(4),
            spill_after_secs: config.spill_after_secs.max(5),
            flush_secs: config.flush_secs.max(1),
            poll_ms: if config.poll_ms == 0 {
                250
            } else {
                config.poll_ms.max(50)
            },
            max_events: None,
            sync_interval_secs: config.catchup_interval_secs,
            idle_poll_ms: if config.idle_poll_ms == 0 {
                30_000
            } else {
                config.idle_poll_ms
            },
        };

        let rt = shared_runtime()?;
        let session = open_watch_session(watch_cfg).map_err(|e| {
            CollectorFfiError::RuntimeError {
                message: format!("{e:#}"),
            }
        })?;

        let (handle, cmd_rx, shutdown_rx) = WatchControlHandle::channel();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let callback: Arc<dyn CollectorCallback> = Arc::from(callback);
        let sink: Arc<dyn WatchEventSink> = Arc::new(FfiWatchEventSink {
            callback: Arc::clone(&callback),
        });

        rt.spawn(async move {
            let res = run_watch_session(session, cmd_rx, shutdown_rx, false, sink).await;
            let err_msg = res.err().map(|e| format!("{e:#}"));
            let _ = done_tx.send(true);
            callback.on_watch_exited(err_msg);
        });

        Ok(Arc::new(Self {
            handle,
            done_rx,
            stopped: AtomicBool::new(false),
        }))
    }

    /// Return the current live `WatchStatus` snapshot as JSON.
    pub fn status_json(&self) -> Result<String, CollectorFfiError> {
        let rt = shared_runtime()?;
        let handle = self.handle.clone();
        let status = rt
            .block_on(async move { handle.status().await })
            .map_err(|e| CollectorFfiError::RuntimeError {
                message: format!("{e:#}"),
            })?;
        serde_json::to_string(&status).map_err(|e| CollectorFfiError::RuntimeError {
            message: format!("failed to serialize WatchStatus: {e}"),
        })
    }

    /// Trigger an immediate incremental catch-up sync reusing the watcher's warm PBKDF2 key cache
    /// and HTTP/2 transport, returning JSON matching Swift's `SyncReport`.
    pub fn sync_now_json(&self) -> Result<String, CollectorFfiError> {
        let rt = shared_runtime()?;
        let handle = self.handle.clone();
        let report = rt
            .block_on(async move { handle.sync_now().await })
            .map_err(|e| CollectorFfiError::RuntimeError {
                message: format!("{e:#}"),
            })?;
        serde_json::to_string(&report).map_err(|e| CollectorFfiError::RuntimeError {
            message: format!("failed to serialize SyncReport: {e}"),
        })
    }

    /// Run read-only diagnostics reusing the watcher's warm PBKDF2 key cache, returning JSON
    /// matching Swift's `DoctorReport`.
    pub fn doctor_json(&self) -> Result<String, CollectorFfiError> {
        let rt = shared_runtime()?;
        let handle = self.handle.clone();
        let report = rt
            .block_on(async move { handle.doctor().await })
            .map_err(|e| CollectorFfiError::RuntimeError {
                message: format!("{e:#}"),
            })?;
        serde_json::to_string(&report).map_err(|e| CollectorFfiError::RuntimeError {
            message: format!("failed to serialize DoctorReport: {e}"),
        })
    }

    /// Force-flush buffered in-memory spool records/blobs to the remote server and return JSON
    /// matching `WatchFlushOutcome`.
    pub fn flush_json(&self) -> Result<String, CollectorFfiError> {
        let rt = shared_runtime()?;
        let handle = self.handle.clone();
        let outcome = rt
            .block_on(async move { handle.flush_now().await })
            .map_err(|e| CollectorFfiError::RuntimeError {
                message: format!("{e:#}"),
            })?;
        serde_json::to_string(&outcome).map_err(|e| CollectorFfiError::RuntimeError {
            message: format!("failed to serialize FlushOutcome: {e}"),
        })
    }

    /// Request graceful shutdown (spilling any undelivered RAM items safely to disk).
    ///
    /// When `wait_timeout_ms > 0`, blocks up to that duration for the watcher task to finish
    /// spilling to disk before returning. Pass `0` for non-blocking shutdown.
    pub fn stop(&self, wait_timeout_ms: u64) {
        self.stopped.store(true, Ordering::SeqCst);
        self.handle.trigger_shutdown();
        if wait_timeout_ms == 0 {
            return;
        }
        let Ok(rt) = shared_runtime() else {
            return;
        };
        let mut done_rx = self.done_rx.clone();
        rt.block_on(async move {
            if *done_rx.borrow() {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(wait_timeout_ms), async move {
                while done_rx.changed().await.is_ok() {
                    if *done_rx.borrow() {
                        break;
                    }
                }
            })
            .await;
        });
    }
}

impl Drop for CollectorWatcher {
    fn drop(&mut self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            self.handle.trigger_shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordedEvents {
        logs: Mutex<Vec<(String, String, String)>>,
        statuses: Mutex<Vec<String>>,
        progress: Mutex<Vec<CollectorSyncProgress>>,
        exited: Mutex<Option<Option<String>>>,
    }

    struct RecordingCallback {
        events: Arc<RecordedEvents>,
    }

    impl RecordingCallback {
        fn new() -> (Self, Arc<RecordedEvents>) {
            let events = Arc::new(RecordedEvents::default());
            (
                Self {
                    events: Arc::clone(&events),
                },
                events,
            )
        }
    }

    impl CollectorCallback for RecordingCallback {
        fn on_log(&self, level: String, module: String, message: String) {
            self.events
                .logs
                .lock()
                .unwrap()
                .push((level, module, message));
        }

        fn on_watch_status(&self, status_json: String) {
            self.events.statuses.lock().unwrap().push(status_json);
        }

        fn on_sync_progress(&self, progress: CollectorSyncProgress) {
            self.events.progress.lock().unwrap().push(progress);
        }

        fn on_watch_exited(&self, error_message: Option<String>) {
            *self.events.exited.lock().unwrap() = Some(error_message);
        }
    }

    fn create_sample_wechat_dir(root: &std::path::Path) -> PathBuf {
        let wx_dir = root.join("wx_demo");
        let msg_dir = wx_dir.join("db_storage/message");
        let contact_dir = wx_dir.join("db_storage/contact");
        std::fs::create_dir_all(&msg_dir).unwrap();
        std::fs::create_dir_all(&contact_dir).unwrap();

        let contact_conn = Connection::open(contact_dir.join("contact.db")).unwrap();
        contact_conn
            .execute_batch(
                "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;
                 CREATE TABLE contact(username TEXT PRIMARY KEY, alias TEXT, remark TEXT, nick_name TEXT);
                 INSERT INTO contact VALUES ('wxid_peer', '', '', 'Demo Peer');",
            )
            .unwrap();

        let msg_conn = Connection::open(msg_dir.join("message_0.db")).unwrap();
        msg_conn
            .execute_batch(
                "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;
                 CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
                 INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
                 CREATE TABLE \"Msg_0123456789abcdef0123456789abcdef\"(
                   local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
                   local_type INTEGER, create_time INTEGER, message_content TEXT,
                   packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
                   real_sender_id INTEGER
                 );",
            )
            .unwrap();
        wx_dir
    }

    #[test]
    fn run_doctor_json_returns_valid_report_and_rejects_bad_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let wx_dir = create_sample_wechat_dir(tmp.path());
        let zero_key = "0".repeat(64);

        let json = run_doctor_json(
            wx_dir.display().to_string(),
            "wxid_me".into(),
            "demo".into(),
            Some(zero_key.clone()),
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["shards_found"], 2);
        assert_eq!(v["shards_decrypted"], 2);
        assert_eq!(v["errors"].as_array().unwrap().len(), 0);

        let bad_key = run_doctor_json(
            wx_dir.display().to_string(),
            "wxid_me".into(),
            "demo".into(),
            Some("not-hex".into()),
        );
        assert!(matches!(bad_key, Err(CollectorFfiError::KeyError { .. })));

        let empty_dir = run_doctor_json("   ".into(), "wxid_me".into(), "demo".into(), Some(zero_key));
        assert!(matches!(
            empty_dir,
            Err(CollectorFfiError::InvalidConfig { .. })
        ));
    }

    #[test]
    fn watcher_lifecycle_status_doctor_flush_and_graceful_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let wx_dir = create_sample_wechat_dir(tmp.path());
        let spool_dir = tmp.path().join("spool");
        let zero_key = "0".repeat(64);

        let (cb, events) = RecordingCallback::new();
        let cfg = CollectorConfig {
            wechat_dir: wx_dir.display().to_string(),
            wxid: "wxid_me".into(),
            account: "demo".into(),
            key_hex: Some(zero_key),
            server_url: "http://127.0.0.1:9".into(),
            sync_token: String::new(),
            spool_dir: spool_dir.display().to_string(),
            pure_memory_mode: true,
            spool_max_ram_mb: 16,
            spill_after_secs: 60,
            flush_secs: 5,
            catchup_interval_secs: 0,
            poll_ms: 100,
            idle_poll_ms: 500,
        };

        let watcher = CollectorWatcher::start(cfg, Box::new(cb)).unwrap();

        let status_json = watcher.status_json().unwrap();
        let status: serde_json::Value = serde_json::from_str(&status_json).unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["message_shards"], 1);

        let doc_json = watcher.doctor_json().unwrap();
        let doc: serde_json::Value = serde_json::from_str(&doc_json).unwrap();
        assert_eq!(doc["shards_found"], 2);
        assert_eq!(doc["shards_decrypted"], 2);

        let flush_json = watcher.flush_json().unwrap();
        let flush: serde_json::Value = serde_json::from_str(&flush_json).unwrap();
        assert_eq!(flush["mem_records_delivered"], 0);
        assert!(flush["error"].is_null());

        watcher.stop(3_000);

        // Wait briefly for `on_watch_exited` callback right after `done_tx.send(true)`.
        for _ in 0..40 {
            if events.exited.lock().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let exit_state = events.exited.lock().unwrap().clone();
        assert_eq!(exit_state, Some(None), "graceful stop should exit cleanly");

        let recorded_statuses = events.statuses.lock().unwrap();
        assert!(
            recorded_statuses
                .iter()
                .any(|s| s.contains(r#""type":"ready""#)),
            "expected ready status callback"
        );
        assert!(
            recorded_statuses
                .iter()
                .any(|s| s.contains(r#""type":"shutdown""#)),
            "expected shutdown status callback"
        );
    }

    #[test]
    fn run_sync_once_json_validates_config() {
        let cfg = CollectorConfig {
            wechat_dir: String::new(),
            wxid: "wxid_me".into(),
            account: "demo".into(),
            key_hex: Some("0".repeat(64)),
            server_url: "http://127.0.0.1:8787".into(),
            sync_token: String::new(),
            spool_dir: "/tmp/unused".into(),
            pure_memory_mode: true,
            spool_max_ram_mb: 16,
            spill_after_secs: 60,
            flush_secs: 5,
            catchup_interval_secs: 0,
            poll_ms: 250,
            idle_poll_ms: 5000,
        };
        let res = run_sync_once_json(cfg, None);
        assert!(matches!(res, Err(CollectorFfiError::InvalidConfig { .. })));
    }

    fn spawn_mock_sync_http_server() -> (String, Arc<AtomicBool>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        std::thread::spawn(move || {
            let ingest_ok = serde_json::to_string(&wechat::spool::IngestStreamReport {
                blobs_received: 0,
                records_received: 1,
                stats: Default::default(),
                indexed: 0,
            })
            .unwrap();
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut sock, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                while header_end.is_none() {
                    let Ok(n) = sock.read(&mut tmp) else { break };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                    }
                }
                let Some(hend) = header_end else { continue };
                let header_str = String::from_utf8_lossy(&req_buf[..hend]).to_string();
                let first_line = header_str.lines().next().unwrap_or("");
                let content_len: usize = header_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while req_buf.len() < hend + content_len {
                    let Ok(n) = sock.read(&mut tmp) else { break };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }

                let req_body = &req_buf[hend..req_buf.len().min(hend + content_len)];
                let body = if first_line.contains("/api/sync/blobs/missing") {
                    let parsed: serde_json::Value =
                        serde_json::from_slice(req_body).unwrap_or_default();
                    serde_json::json!({ "missing": parsed["sha256"] }).to_string()
                } else if first_line.contains("/api/sync/blobs/")
                    || first_line.contains("/api/sync/batch")
                {
                    r#"{"ok":true}"#.to_string()
                } else {
                    ingest_ok.clone()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes());
            }
        });

        (format!("http://{addr}"), stop)
    }

    #[test]
    fn sync_once_and_watcher_emit_typed_progress_and_skip_no_change_fast_path() {
        let tmp = tempfile::tempdir().unwrap();
        let wx_dir = create_sample_wechat_dir(tmp.path());
        let spool_dir = tmp.path().join("spool");
        let zero_key = "0".repeat(64);
        let (server_url, stop_srv) = spawn_mock_sync_http_server();

        let cfg = CollectorConfig {
            wechat_dir: wx_dir.display().to_string(),
            wxid: "wxid_me".into(),
            account: "demo".into(),
            key_hex: Some(zero_key),
            server_url,
            sync_token: String::new(),
            spool_dir: spool_dir.display().to_string(),
            pure_memory_mode: true,
            spool_max_ram_mb: 16,
            spill_after_secs: 60,
            flush_secs: 5,
            catchup_interval_secs: 0,
            poll_ms: 100,
            idle_poll_ms: 500,
        };

        // 1. Initial sync_once emits Cursor -> Extract -> Ack with extracted records.
        let (cb1, ev1) = RecordingCallback::new();
        let report1_json = run_sync_once_json(cfg.clone(), Some(Box::new(cb1))).unwrap();
        let report1: serde_json::Value = serde_json::from_str(&report1_json).unwrap();
        assert!(report1["collected"]["records_extracted"].as_u64().unwrap() >= 1);
        let p1 = ev1.progress.lock().unwrap().clone();
        assert!(
            p1.iter()
                .all(|u| u.mode == CollectorSyncMode::Incremental),
            "expected incremental progress events: {p1:?}"
        );
        assert_eq!(p1.first().map(|u| u.stage), Some(CollectorSyncStage::Cursor));
        assert!(p1.iter().any(|u| u.stage == CollectorSyncStage::Extract));
        assert_eq!(p1.last().map(|u| u.stage), Some(CollectorSyncStage::Ack));
        assert!(p1.last().unwrap().extracted_records >= 1);

        // 2. Second sync_once with no DB changes hits fast path -> zero progress callbacks.
        let (cb2, ev2) = RecordingCallback::new();
        let report2_json = run_sync_once_json(cfg.clone(), Some(Box::new(cb2))).unwrap();
        let report2: serde_json::Value = serde_json::from_str(&report2_json).unwrap();
        assert_eq!(report2["collected"]["records_extracted"], 0);
        assert!(
            ev2.progress.lock().unwrap().is_empty(),
            "no-change fast path must not emit progress flicker"
        );

        // 3a. Watcher startup auto-drains pre-existing disk spool via `execute_delivery_async`
        //     and emits Backfill progress across `WatchEventSink`.
        let outbox = spool_dir.join("outbox");
        std::fs::create_dir_all(&outbox).unwrap();
        let batch1 = outbox.join("batch-0001.jsonl");
        std::fs::write(&batch1, b"{}\n").unwrap();
        let (cb3, ev3) = RecordingCallback::new();
        let watcher = CollectorWatcher::start(cfg, Box::new(cb3)).unwrap();
        let _ = watcher.sync_now_json().unwrap();
        assert!(
            !batch1.exists(),
            "watcher must drain pre-existing disk outbox batch"
        );
        let p3_auto = ev3.progress.lock().unwrap().clone();
        assert!(
            p3_auto.iter().any(|u| u.mode == CollectorSyncMode::Backfill
                && u.stage == CollectorSyncStage::Batches
                && u.completed_batches == 1
                && u.total_batches == 1),
            "expected watcher background backfill progress: {p3_auto:?}"
        );

        // 3b. Manual `sync_now_json` drains newly appeared outbox batch + staged blob via
        //     `catchup_inflight` and reports exact backfill record & media counts.
        ev3.progress.lock().unwrap().clear();
        let staged_sha = "a".repeat(64);
        let staged_shard = spool_dir.join("staged/aa");
        std::fs::create_dir_all(&staged_shard).unwrap();
        std::fs::write(staged_shard.join(&staged_sha), b"staged-media-bytes").unwrap();
        let batch2 = outbox.join("batch-0002.jsonl");
        std::fs::write(&batch2, b"{}\n{}\n").unwrap();
        let watch_sync_json = watcher.sync_now_json().unwrap();
        let watch_sync: serde_json::Value = serde_json::from_str(&watch_sync_json).unwrap();
        assert_eq!(watch_sync["batches_delivered"], 1);
        assert_eq!(watch_sync["backfill_records_delivered"], 2);
        assert_eq!(watch_sync["backfill_blobs_uploaded"], 1);
        assert!(!batch2.exists());
        watcher.stop(3_000);

        let p3_sync = ev3.progress.lock().unwrap().clone();
        assert!(
            p3_sync.iter().any(|u| u.mode == CollectorSyncMode::Backfill
                && u.stage == CollectorSyncStage::Batches
                && u.completed_batches == 1
                && u.total_batches == 1),
            "expected watcher sync_now backfill progress: {p3_sync:?}"
        );

        stop_srv.store(true, Ordering::Relaxed);
    }
}
