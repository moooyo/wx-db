//! Runtime for the real-time collector, including scheduling, delivery, and watch control.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use serde::Serialize;
use wx_protocol::{now_ms, ThumbUpgradeMatch, ThumbUpgradeQuery};

use super::{
    classify_historical_media_path, ReadyHistoricalUpgrade, RealtimeCollector, RealtimeOptions,
};
use crate::wechat::crypto::DerivedKeyCache;

const FS_EVENT_COALESCE_MS: u64 = 40;
const MAX_FS_MEDIA_QUEUE: usize = 512;
const HEARTBEAT_LIVENESS_MS: i64 = 300_000;

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatusFingerprint {
    message_shards: usize,
    media_shards: usize,
    pending_media: usize,
    pending_voices: usize,
    spool: crate::wechat::spool::MemorySpoolStats,
    last_catchup_sync_ms: Option<i64>,
    catchup_syncs: u64,
    catchup_error: Option<String>,
    watch_mode: String,
}

impl StatusFingerprint {
    fn from_status(st: &WatchStatus) -> Self {
        Self {
            message_shards: st.message_shards,
            media_shards: st.media_shards,
            pending_media: st.pending_media,
            pending_voices: st.pending_voices,
            spool: st.spool.clone(),
            last_catchup_sync_ms: st.last_catchup_sync_ms,
            catchup_syncs: st.catchup_syncs,
            catchup_error: st.catchup_error.clone(),
            watch_mode: st.watch_mode.clone(),
        }
    }
}

fn should_emit_heartbeat(
    last_fp: Option<&StatusFingerprint>,
    cur_fp: &StatusFingerprint,
    now: i64,
    last_emit_ms: i64,
) -> bool {
    last_fp != Some(cur_fp) || now.saturating_sub(last_emit_ms) >= HEARTBEAT_LIVENESS_MS
}

fn apply_historical_upgrade_result(
    collector: &mut RealtimeCollector,
    mem_spool: &mut crate::wechat::spool::MemorySpool,
    ready_items: Vec<ReadyHistoricalUpgrade>,
    res: Result<Result<Vec<ThumbUpgradeMatch>>, tokio::task::JoinError>,
    now: i64,
    sink: &dyn WatchEventSink,
) -> Result<(usize, bool)> {
    let matches = match res {
        Ok(Ok(matches)) => Ok(matches),
        Ok(Err(err)) => Err(format!(
            "historical upgrade lookup warning (will retry): {err:#}"
        )),
        Err(err) => Err(format!("historical lookup panicked: {err}")),
    };
    match matches {
        Ok(matches) => {
            let mut by_key: HashMap<(String, String), Vec<ThumbUpgradeMatch>> = HashMap::new();
            for m in matches {
                by_key
                    .entry((m.role.clone(), m.thumb_sha256.clone()))
                    .or_default()
                    .push(m);
            }
            let mut pushed = 0usize;
            let mut spilled = false;
            for item in ready_items {
                let mut item_matches: Vec<ThumbUpgradeMatch> = Vec::new();
                let mut seen_msg_slot: HashSet<(String, String)> = HashSet::new();
                for sha in &item.thumb_sha256s {
                    if let Some(list) = by_key.get(&(item.role.clone(), sha.clone())) {
                        for m in list {
                            if seen_msg_slot.insert((m.msg_key.clone(), m.slot.clone())) {
                                item_matches.push(m.clone());
                            }
                        }
                    }
                }
                if !item_matches.is_empty() {
                    let events =
                        collector.materialize_historical_upgrades(&item, &item_matches, now);
                    for ev in events {
                        if mem_spool.push_event(ev, now)? {
                            spilled = true;
                        }
                        pushed += 1;
                    }
                }
                collector.mark_historical_settled(&item.path, item.stamp);
            }
            Ok((pushed, spilled))
        }
        Err(message) => {
            sink.on_log("WARN", "watch", &message);
            for item in ready_items {
                collector.requeue_historical_candidate(item, now);
            }
            Ok((0, false))
        }
    }
}

/// Configuration for [`run_watch`].
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub wechat_dir: PathBuf,
    pub wxid: String,
    pub raw_key: [u8; 32],
    pub spool_dir: Option<PathBuf>,
    pub server_url: Option<String>,
    pub sync_token: String,
    pub pure_memory_mode: bool,
    pub max_mem_mb: usize,
    pub spill_after_secs: u64,
    pub flush_secs: u64,
    pub poll_ms: u64,
    pub max_events: Option<usize>,
    /// Periodic catch-up sync interval in seconds (`0` disables merged catch-up sync).
    pub sync_interval_secs: u64,
    /// Fallback safety poll interval in ms when FSEvents/inotify watcher is active.
    pub idle_poll_ms: u64,
}

/// JSON status line emitted to stdout by `wx-db wechat watch --server ...`.
#[derive(Debug, Clone, Serialize)]
pub struct WatchStatus {
    #[serde(rename = "type")]
    pub kind: String,
    pub ts_ms: i64,
    pub message_shards: usize,
    pub media_shards: usize,
    pub pending_media: usize,
    pub pending_voices: usize,
    pub spool: crate::wechat::spool::MemorySpoolStats,
    pub flush: Option<crate::wechat::spool::FlushOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_catchup_sync_ms: Option<i64>,
    pub catchup_syncs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catchup_error: Option<String>,
    pub watch_mode: String,
}

type FsWatcherBundle = (
    notify::RecommendedWatcher,
    Arc<tokio::sync::Notify>,
    Arc<Mutex<Vec<PathBuf>>>,
    String,
);

fn start_fs_watcher(wechat_dir: &Path) -> Option<FsWatcherBundle> {
    use notify::{RecursiveMode, Watcher as _};

    let db_storage = wechat_dir.join("db_storage");
    if !db_storage.is_dir() {
        return None;
    }
    let wake = Arc::new(tokio::sync::Notify::new());
    let wake_cb = Arc::clone(&wake);
    let media_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    let media_paths_cb = Arc::clone(&media_paths);
    let watch_root = wechat_dir.to_path_buf();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            let mut matched_media = Vec::new();
            for p in &ev.paths {
                if classify_historical_media_path(&watch_root, p).is_some() {
                    matched_media.push(p.clone());
                }
            }
            if !matched_media.is_empty() {
                if let Ok(mut q) = media_paths_cb.lock() {
                    for p in matched_media {
                        if q.len() >= MAX_FS_MEDIA_QUEUE {
                            break;
                        }
                        if !q.contains(&p) {
                            q.push(p);
                        }
                    }
                }
            }
            wake_cb.notify_one();
        }
    })
    .ok()?;
    watcher.watch(&db_storage, RecursiveMode::Recursive).ok()?;

    // On macOS, FSEvents watches an entire subtree with a single kernel stream (zero FD fanout),
    // letting us catch newly downloaded historical `.mp4` / `.dat` files even if `hardlink.db-wal`
    // is untouched. On Linux inotify we rely on `hardlink.db-wal` to avoid `max_user_watches`.
    #[cfg(target_os = "macos")]
    {
        for sub in ["msg/video", "msg/attach"] {
            let dir = wechat_dir.join(sub);
            if dir.is_dir() {
                let _ = watcher.watch(&dir, RecursiveMode::Recursive);
            }
        }
    }

    #[cfg(target_os = "macos")]
    let mode = "fsevents".to_string();
    #[cfg(target_os = "linux")]
    let mode = "inotify".to_string();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let mode = "native".to_string();

    Some((watcher, wake, media_paths, mode))
}

#[cfg(unix)]
async fn coalesce_fs_event(sigterm: &mut tokio::signal::unix::Signal) -> bool {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => true,
        _ = sigterm.recv() => true,
        _ = tokio::time::sleep(Duration::from_millis(FS_EVENT_COALESCE_MS)) => false,
    }
}

#[cfg(not(unix))]
async fn coalesce_fs_event() -> bool {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => true,
        _ = tokio::time::sleep(Duration::from_millis(FS_EVENT_COALESCE_MS)) => false,
    }
}

async fn wait_shutdown_signal(shutdown_rx: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown_rx.borrow() {
        return;
    }
    while shutdown_rx.changed().await.is_ok() {
        if *shutdown_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn coalesce_fs_event_controlled(
    listen_os_signals: bool,
    #[cfg(unix)] sigterm: &mut Option<tokio::signal::unix::Signal>,
    shutdown_rx: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    let ctrl_c_fut = async {
        if listen_os_signals {
            let _ = tokio::signal::ctrl_c().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let sigterm_fut = async {
        match sigterm.as_mut() {
            Some(s) => {
                let _ = s.recv().await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let sigterm_fut = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c_fut => true,
        _ = sigterm_fut => true,
        _ = wait_shutdown_signal(shutdown_rx) => true,
        _ = tokio::time::sleep(Duration::from_millis(FS_EVENT_COALESCE_MS)) => false,
    }
}

/// Sink receiving live status snapshots, sync step progress, and structured log lines from an
/// in-process watcher loop.
pub trait WatchEventSink: Send + Sync + 'static {
    fn on_status(&self, status: &WatchStatus);
    fn on_log(&self, level: &str, module: &str, message: &str);
    fn on_sync_progress(&self, _progress: &crate::wechat::progress::SyncProgress) {}
}

struct StdoutWatchEventSink;

impl WatchEventSink for StdoutWatchEventSink {
    fn on_status(&self, status: &WatchStatus) {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if serde_json::to_writer(&mut out, status).is_ok() {
            let _ = writeln!(out);
            let _ = out.flush();
        }
    }

    fn on_log(&self, _level: &str, _module: &str, message: &str) {
        eprintln!("wx-db watch {message}");
    }
}

/// Control command sent to an in-process [`run_watch_session`] / [`run_watch_with_control`] loop.
pub enum WatchControlCommand {
    Status {
        reply: tokio::sync::oneshot::Sender<Result<WatchStatus>>,
    },
    SyncNow {
        reply: tokio::sync::oneshot::Sender<Result<crate::wechat::SyncReport>>,
    },
    Doctor {
        reply: tokio::sync::oneshot::Sender<Result<crate::wechat::DoctorReport>>,
    },
    FlushNow {
        reply: tokio::sync::oneshot::Sender<Result<crate::wechat::spool::FlushOutcome>>,
    },
}

/// Cloneable async control handle for driving a running [`run_watch_session`] in-process.
#[derive(Clone)]
pub struct WatchControlHandle {
    cmd_tx: tokio::sync::mpsc::Sender<WatchControlCommand>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
}

impl WatchControlHandle {
    pub fn channel() -> (
        Self,
        tokio::sync::mpsc::Receiver<WatchControlCommand>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::channel(32);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        (
            Self {
                cmd_tx,
                shutdown_tx,
            },
            cmd_rx,
            shutdown_rx,
        )
    }

    pub async fn status(&self) -> Result<WatchStatus> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(WatchControlCommand::Status { reply: tx })
            .await
            .map_err(|_| anyhow::anyhow!("watcher is not running"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("watcher stopped before replying to status"))?
    }

    pub async fn sync_now(&self) -> Result<crate::wechat::SyncReport> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(WatchControlCommand::SyncNow { reply: tx })
            .await
            .map_err(|_| anyhow::anyhow!("watcher is not running"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("watcher stopped before completing sync_now"))?
    }

    pub async fn doctor(&self) -> Result<crate::wechat::DoctorReport> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(WatchControlCommand::Doctor { reply: tx })
            .await
            .map_err(|_| anyhow::anyhow!("watcher is not running"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("watcher stopped before completing doctor"))?
    }

    pub async fn flush_now(&self) -> Result<crate::wechat::spool::FlushOutcome> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.cmd_tx
            .send(WatchControlCommand::FlushNow { reply: tx })
            .await
            .map_err(|_| anyhow::anyhow!("watcher is not running"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("watcher stopped before completing flush_now"))?
    }

    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Pre-opened watch session ready to run inside [`run_watch_session`].
///
/// Separating [`open_watch_session`] from [`run_watch_session`] allows callers (such as the
/// UniFFI bridge) to validate configuration, WeChat database decryption, and transport URL
/// synchronously before spawning the background watcher task.
pub struct WatchSession {
    cfg: WatchConfig,
    collector: RealtimeCollector,
    mem_spool: crate::wechat::spool::MemorySpool,
    transport: crate::wechat::spool::HttpSyncTransport,
    spool_dir: PathBuf,
    has_persistent_spool: bool,
    ephemeral_spool_guard: Option<tempfile::TempDir>,
}

fn open_watch_collector(cfg: &WatchConfig) -> Result<RealtimeCollector> {
    let source_batch = cfg
        .spool_dir
        .as_deref()
        .and_then(RealtimeCollector::load_source_batch_readonly);
    RealtimeCollector::open(
        RealtimeOptions {
            wechat_dir: cfg.wechat_dir.clone(),
            wxid: cfg.wxid.clone(),
            source_batch,
            replay_since_ts: None,
        },
        cfg.raw_key,
    )
}

/// Open WeChat shards and initialize the memory-first HTTPS/2 spool for server-backed watching.
pub fn open_watch_session(cfg: WatchConfig) -> Result<WatchSession> {
    let server_url = cfg
        .server_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("watch session requires a non-empty server_url"))?;

    let has_persistent_spool = cfg.spool_dir.is_some();
    let (spool_dir, ephemeral_spool_guard) = match cfg.spool_dir.clone() {
        Some(dir) => {
            if fs::symlink_metadata(&dir).is_ok() {
                crate::wechat::spool::ensure_private_dir(&dir)?;
            }
            (dir, None)
        }
        None => crate::wechat::spool::resolve_default_spool_dir()?,
    };
    let collector = open_watch_collector(&cfg)?;

    let mut spool_cfg = crate::wechat::spool::MemorySpoolConfig::new(spool_dir.clone());
    spool_cfg.disk_first = !cfg.pure_memory_mode;
    spool_cfg.max_mem_bytes = cfg.max_mem_mb.max(4) * 1024 * 1024;
    spool_cfg.spill_after_ms = (cfg.spill_after_secs.max(5) as i64) * 1000;
    spool_cfg.flush_interval_ms = (cfg.flush_secs.max(1) as i64) * 1000;
    let mem_spool = crate::wechat::spool::MemorySpool::new(spool_cfg);
    let transport = crate::wechat::spool::HttpSyncTransport::new(server_url, &cfg.sync_token)?;

    Ok(WatchSession {
        cfg,
        collector,
        mem_spool,
        transport,
        spool_dir,
        has_persistent_spool,
        ephemeral_spool_guard,
    })
}

type SyncReply = tokio::sync::oneshot::Sender<Result<crate::wechat::SyncReport>>;
type FlushReply = tokio::sync::oneshot::Sender<Result<crate::wechat::spool::FlushOutcome>>;
type DoctorReply = tokio::sync::oneshot::Sender<Result<crate::wechat::DoctorReport>>;
type DoctorTaskResult = (
    Vec<DoctorReply>,
    Result<crate::wechat::DoctorReport>,
    DerivedKeyCache,
);
type CatchupTaskResult = (Result<crate::wechat::SyncReport>, DerivedKeyCache);
type HistoricalInflight = (
    Vec<ReadyHistoricalUpgrade>,
    tokio::task::JoinHandle<Result<Vec<ThumbUpgradeMatch>>>,
);

enum WatchWake {
    Stop,
    FsEvent,
    Command(Option<WatchControlCommand>),
    DeliveryDone(std::result::Result<crate::wechat::spool::DeliveryResult, tokio::task::JoinError>),
    CatchupDone(std::result::Result<CatchupTaskResult, tokio::task::JoinError>),
    DoctorDone(std::result::Result<DoctorTaskResult, tokio::task::JoinError>),
    HistoricalDone(std::result::Result<Result<Vec<ThumbUpgradeMatch>>, tokio::task::JoinError>),
    Timer,
}

/// Run a server-backed real-time watcher loop driven by in-process control channels and a
/// caller-provided [`WatchEventSink`].
pub async fn run_watch_with_control(
    cfg: WatchConfig,
    cmd_rx: tokio::sync::mpsc::Receiver<WatchControlCommand>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    listen_os_signals: bool,
    sink: Arc<dyn WatchEventSink>,
) -> Result<()> {
    let session = open_watch_session(cfg)?;
    run_watch_session(session, cmd_rx, shutdown_rx, listen_os_signals, sink).await
}

/// Drive a pre-opened [`WatchSession`] until stopped via control channel, shutdown signal,
/// OS signal (when `listen_os_signals` is true), or `max_events`.
pub async fn run_watch_session(
    session: WatchSession,
    mut cmd_rx: tokio::sync::mpsc::Receiver<WatchControlCommand>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    listen_os_signals: bool,
    sink: Arc<dyn WatchEventSink>,
) -> Result<()> {
    let WatchSession {
        cfg,
        mut collector,
        mut mem_spool,
        mut transport,
        spool_dir,
        has_persistent_spool,
        ephemeral_spool_guard,
    } = session;

    let poll_fallback_ms = cfg.poll_ms.max(50);
    let (_fs_watcher_guard, fs_wake, fs_media_paths, watch_mode) =
        match start_fs_watcher(&cfg.wechat_dir) {
            Some((w, n, mp, mode)) => (Some(w), Some(n), Some(mp), mode),
            None => (None, None, None, "poll".to_string()),
        };
    let base_idle_ms = if fs_wake.is_some() && cfg.max_events.is_none() {
        cfg.idle_poll_ms.max(poll_fallback_ms)
    } else {
        poll_fallback_ms
    };

    #[cfg(unix)]
    let mut sigterm = if listen_os_signals {
        Some(tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        )?)
    } else {
        None
    };

    let mut last_catchup_sync_ms: Option<i64> = None;
    let mut catchup_syncs: u64 = 0;
    let mut catchup_error: Option<String> = None;
    let catchup_interval_ms = (cfg.sync_interval_secs as i64).saturating_mul(1000);
    let mut next_catchup_ms: Option<i64> = if cfg.sync_interval_secs > 0 && has_persistent_spool {
        Some(now_ms().saturating_add(catchup_interval_ms))
    } else {
        None
    };

    let build_status = |kind: &str,
                        spool: &crate::wechat::spool::MemorySpool,
                        col: &RealtimeCollector,
                        flush: Option<crate::wechat::spool::FlushOutcome>,
                        last_catchup_sync_ms: Option<i64>,
                        catchup_syncs: u64,
                        catchup_error: Option<&str>,
                        watch_mode: &str|
     -> WatchStatus {
        WatchStatus {
            kind: kind.to_string(),
            ts_ms: now_ms(),
            message_shards: col.message_shard_count(),
            media_shards: col.media_shard_count(),
            pending_media: col.pending_media_count(),
            pending_voices: col.pending_voice_count(),
            spool: spool.stats(),
            flush,
            last_catchup_sync_ms,
            catchup_syncs,
            catchup_error: catchup_error.map(str::to_string),
            watch_mode: watch_mode.to_string(),
        }
    };

    let emit_status = |kind: &str,
                       spool: &crate::wechat::spool::MemorySpool,
                       col: &RealtimeCollector,
                       flush: Option<crate::wechat::spool::FlushOutcome>,
                       last_catchup_sync_ms: Option<i64>,
                       catchup_syncs: u64,
                       catchup_error: Option<&str>,
                       watch_mode: &str,
                       last_emitted_fp: &mut Option<StatusFingerprint>| {
        let status = build_status(
            kind,
            spool,
            col,
            flush,
            last_catchup_sync_ms,
            catchup_syncs,
            catchup_error,
            watch_mode,
        );
        *last_emitted_fp = Some(StatusFingerprint::from_status(&status));
        sink.on_status(&status);
    };

    let mut cmd_open = true;
    let mut pending_sync_replies: Vec<SyncReply> = Vec::new();
    let mut pending_flush_replies: Vec<FlushReply> = Vec::new();
    let mut pending_doctor_replies: Vec<DoctorReply> = Vec::new();
    let mut doctor_inflight: Option<tokio::task::JoinHandle<DoctorTaskResult>> = None;
    let mut last_emitted_fp: Option<StatusFingerprint> = None;

    emit_status(
        "ready",
        &mem_spool,
        &collector,
        None,
        last_catchup_sync_ms,
        catchup_syncs,
        catchup_error.as_deref(),
        &watch_mode,
        &mut last_emitted_fp,
    );
    let mut last_heartbeat_ms = now_ms();
    let mut captured = 0usize;
    let mut inflight: Option<(
        Arc<crate::wechat::spool::PendingDelivery>,
        tokio::task::JoinHandle<crate::wechat::spool::DeliveryResult>,
    )> = None;
    let mut catchup_inflight: Option<tokio::task::JoinHandle<CatchupTaskResult>> = None;
    let mut hist_inflight: Option<HistoricalInflight> = None;

    let handle_delivery_done =
        |arc_delivery: Arc<crate::wechat::spool::PendingDelivery>,
         res: std::result::Result<crate::wechat::spool::DeliveryResult, tokio::task::JoinError>,
         done_now: i64,
         mem_spool: &mut crate::wechat::spool::MemorySpool,
         collector: &RealtimeCollector,
         pending_flush_replies: &mut Vec<FlushReply>,
         last_catchup_sync_ms: Option<i64>,
         catchup_syncs: u64,
         catchup_error: Option<&str>,
         last_heartbeat_ms: &mut i64,
         last_emitted_fp: &mut Option<StatusFingerprint>|
         -> Result<bool> {
            match res {
                Ok(dres) => {
                    let delivery = Arc::try_unwrap(arc_delivery).unwrap_or_else(|a| (*a).clone());
                    let outcome = mem_spool.complete_delivery(delivery, dres, done_now)?;
                    for reply in pending_flush_replies.drain(..) {
                        let _ = reply.send(Ok(outcome.clone()));
                    }
                    emit_status(
                        "flush",
                        mem_spool,
                        collector,
                        Some(outcome),
                        last_catchup_sync_ms,
                        catchup_syncs,
                        catchup_error,
                        &watch_mode,
                        last_emitted_fp,
                    );
                    *last_heartbeat_ms = done_now;
                    Ok(true)
                }
                Err(err) => {
                    sink.on_log(
                        "WARN",
                        "watch",
                        &format!("delivery worker panicked (requeuing): {err}"),
                    );
                    mem_spool.requeue_delivery_ref(&arc_delivery, done_now);
                    let msg = format!("delivery worker panicked: {err}");
                    for reply in pending_flush_replies.drain(..) {
                        let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
                    }
                    Ok(false)
                }
            }
        };

    let handle_catchup_done =
        |res: std::result::Result<CatchupTaskResult, tokio::task::JoinError>,
         done_now: i64,
         mem_spool: &mut crate::wechat::spool::MemorySpool,
         collector: &mut RealtimeCollector,
         pending_sync_replies: &mut Vec<SyncReply>,
         last_catchup_sync_ms: &mut Option<i64>,
         catchup_syncs: &mut u64,
         catchup_error: &mut Option<String>,
         next_catchup_ms: &mut Option<i64>,
         last_heartbeat_ms: &mut i64,
         last_emitted_fp: &mut Option<StatusFingerprint>| {
            match res {
                Ok((sres, warm_kc)) => {
                    collector.merge_key_cache(warm_kc);
                    match sres {
                        Ok(report) => {
                            *last_catchup_sync_ms = Some(done_now);
                            *catchup_syncs = catchup_syncs.saturating_add(1);
                            *catchup_error = None;
                            for reply in pending_sync_replies.drain(..) {
                                let _ = reply.send(Ok(report.clone()));
                            }
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            *catchup_error = Some(msg.clone());
                            for reply in pending_sync_replies.drain(..) {
                                let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
                            }
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("catchup worker panicked: {err}");
                    *catchup_error = Some(msg.clone());
                    for reply in pending_sync_replies.drain(..) {
                        let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
                    }
                }
            }
            // Refresh disk spillover state so batches spilled by a failed catch-up sync (or
            // drained by a successful one) are reflected before the next RAM flush.
            mem_spool.refresh_disk_spillover();
            if cfg.sync_interval_secs > 0 && has_persistent_spool {
                *next_catchup_ms = Some(done_now.saturating_add(catchup_interval_ms));
            }
            emit_status(
                "catchup",
                mem_spool,
                collector,
                None,
                *last_catchup_sync_ms,
                *catchup_syncs,
                catchup_error.as_deref(),
                &watch_mode,
                last_emitted_fp,
            );
            *last_heartbeat_ms = done_now;
        };

    let handle_doctor_done =
        |res: std::result::Result<DoctorTaskResult, tokio::task::JoinError>,
         collector: &mut RealtimeCollector,
         pending_doctor_replies: &mut Vec<DoctorReply>| {
            match res {
                Ok((mut all_replies, dres, warm_kc)) => {
                    collector.merge_key_cache(warm_kc);
                    all_replies.append(pending_doctor_replies);
                    match dres {
                        Ok(rep) => {
                            for reply in all_replies {
                                let _ = reply.send(Ok(rep.clone()));
                            }
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
                            for reply in all_replies {
                                let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
                            }
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("doctor worker panicked: {err}");
                    for reply in pending_doctor_replies.drain(..) {
                        let _ = reply.send(Err(anyhow::anyhow!("{msg}")));
                    }
                }
            }
        };

    loop {
        let now = now_ms();
        let mut emitted_status_this_tick = false;
        let mut hist_captured_this_tick = 0usize;
        let mut hist_spilled_this_tick = false;

        if hist_inflight.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            if let Some((ready_items, handle)) = hist_inflight.take() {
                let (n, sp) = apply_historical_upgrade_result(
                    &mut collector,
                    &mut mem_spool,
                    ready_items,
                    handle.await,
                    now,
                    sink.as_ref(),
                )?;
                hist_captured_this_tick += n;
                hist_spilled_this_tick |= sp;
                captured += n;
            }
        }

        if inflight.as_ref().is_some_and(|(_, h)| h.is_finished()) {
            if let Some((arc_delivery, handle)) = inflight.take() {
                emitted_status_this_tick |= handle_delivery_done(
                    arc_delivery,
                    handle.await,
                    now,
                    &mut mem_spool,
                    &collector,
                    &mut pending_flush_replies,
                    last_catchup_sync_ms,
                    catchup_syncs,
                    catchup_error.as_deref(),
                    &mut last_heartbeat_ms,
                    &mut last_emitted_fp,
                )?;
            }
        }

        if catchup_inflight.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = catchup_inflight.take() {
                handle_catchup_done(
                    handle.await,
                    now,
                    &mut mem_spool,
                    &mut collector,
                    &mut pending_sync_replies,
                    &mut last_catchup_sync_ms,
                    &mut catchup_syncs,
                    &mut catchup_error,
                    &mut next_catchup_ms,
                    &mut last_heartbeat_ms,
                    &mut last_emitted_fp,
                );
                emitted_status_this_tick = true;
            }
        }

        if doctor_inflight.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = doctor_inflight.take() {
                handle_doctor_done(handle.await, &mut collector, &mut pending_doctor_replies);
            }
        }

        let events = match collector.poll_once() {
            Ok(ev) => ev,
            Err(err) => {
                // Never crash out of `watch` on transient concurrent WeChat WAL/DB
                // checkpoint errors — keep RAM spool intact and retry next tick.
                sink.on_log(
                    "WARN",
                    "watch",
                    &format!("poll warning (retrying): {err:#}"),
                );
                Vec::new()
            }
        };
        let now = now_ms();
        if let Some(ref mp) = fs_media_paths {
            let paths: Vec<PathBuf> = mp
                .lock()
                .map(|mut q| std::mem::take(&mut *q))
                .unwrap_or_default();
            for p in paths {
                collector.observe_historical_media_path(p, now, false);
            }
        }
        if hist_inflight.is_none() {
            let ready = collector.drain_ready_historical_candidates(now);
            if !ready.is_empty() {
                let mut queries = Vec::new();
                for item in &ready {
                    let candidate_bytes = item.upgrade_candidate_bytes();
                    for sha in &item.thumb_sha256s {
                        queries.push(ThumbUpgradeQuery {
                            thumb_sha256: sha.clone(),
                            role: item.role.clone(),
                            candidate_bytes,
                        });
                    }
                }
                let tx = transport.clone();
                let handle =
                    tokio::spawn(
                        async move { tx.query_thumb_upgrade_targets_async(&queries).await },
                    );
                hist_inflight = Some((ready, handle));
            }
        }
        let mut spilled_in_push = hist_spilled_this_tick;
        let captured_this_tick = events.len() + hist_captured_this_tick;
        for ev in events {
            if mem_spool.push_event(ev, now)? {
                spilled_in_push = true;
            }
            captured += 1;
        }

        if inflight.is_none() && catchup_inflight.is_none() {
            let force_flush = !pending_flush_replies.is_empty();
            if let Some(delivery) = mem_spool.take_delivery(now, force_flush) {
                let arc_delivery = Arc::new(delivery);
                let worker_delivery = Arc::clone(&arc_delivery);
                let tx = transport.clone();
                let disk_progress = if worker_delivery.drain_disk {
                    let progress_sink = Arc::clone(&sink);
                    Some(crate::wechat::progress::SyncProgressReporter::new(
                        move |progress| {
                            progress_sink.on_sync_progress(&progress);
                        },
                    ))
                } else {
                    None
                };
                let handle = tokio::spawn(async move {
                    crate::wechat::spool::execute_delivery_async(
                        &tx,
                        &worker_delivery,
                        disk_progress,
                    )
                    .await
                });
                inflight = Some((arc_delivery, handle));
            } else {
                if force_flush {
                    let empty = crate::wechat::spool::FlushOutcome::default();
                    for reply in pending_flush_replies.drain(..) {
                        let _ = reply.send(Ok(empty.clone()));
                    }
                }
                if !pending_sync_replies.is_empty() || next_catchup_ms.is_some_and(|t| now >= t) {
                    let wd = cfg.wechat_dir.clone();
                    let wxid = cfg.wxid.clone();
                    let raw_key = cfg.raw_key;
                    let sd = spool_dir.clone();
                    let progress_sink = Arc::clone(&sink);
                    let reporter =
                        crate::wechat::progress::SyncProgressReporter::new(move |progress| {
                            progress_sink.on_sync_progress(&progress);
                        });
                    let mut tx = transport.clone().with_progress(Some(reporter));
                    let mut kc = collector.clone_key_cache();
                    let sp_stats = mem_spool.stats();
                    let rt_cursors = if sp_stats.pending_records == 0
                        && sp_stats.pending_blobs == 0
                        && !sp_stats.has_disk_spillover
                        && collector.pending_media_count() == 0
                        && collector.pending_voice_count() == 0
                    {
                        Some(collector.snapshot_confirmed_cursors())
                    } else {
                        None
                    };
                    let handle = tokio::task::spawn_blocking(move || {
                        let res = crate::wechat::sync_to_remote_with_transport(
                            &wd,
                            &wxid,
                            &raw_key,
                            &sd,
                            &mut tx,
                            None,
                            &mut kc,
                            rt_cursors.as_ref(),
                        );
                        (res, kc)
                    });
                    catchup_inflight = Some(handle);
                }
            }
        }
        if doctor_inflight.is_none() && !pending_doctor_replies.is_empty() {
            let replies = std::mem::take(&mut pending_doctor_replies);
            let wd = cfg.wechat_dir.clone();
            let wxid = cfg.wxid.clone();
            let raw_key = cfg.raw_key;
            let mut kc = collector.clone_key_cache();
            let handle = tokio::task::spawn_blocking(move || {
                let res = crate::wechat::doctor_with_key_cache(&wd, &wxid, &raw_key, &mut kc);
                (replies, res, kc)
            });
            doctor_inflight = Some(handle);
        }

        if !emitted_status_this_tick {
            if spilled_in_push || captured_this_tick > 0 {
                emit_status(
                    "capture",
                    &mem_spool,
                    &collector,
                    None,
                    last_catchup_sync_ms,
                    catchup_syncs,
                    catchup_error.as_deref(),
                    &watch_mode,
                    &mut last_emitted_fp,
                );
                last_heartbeat_ms = now;
            } else {
                let status = build_status(
                    "heartbeat",
                    &mem_spool,
                    &collector,
                    None,
                    last_catchup_sync_ms,
                    catchup_syncs,
                    catchup_error.as_deref(),
                    &watch_mode,
                );
                let cur_fp = StatusFingerprint::from_status(&status);
                if should_emit_heartbeat(last_emitted_fp.as_ref(), &cur_fp, now, last_heartbeat_ms)
                {
                    last_emitted_fp = Some(cur_fp);
                    sink.on_status(&status);
                    last_heartbeat_ms = now;
                }
            }
        }

        let hit_max = cfg.max_events.is_some_and(|lim| captured >= lim);
        let mut stop_by_signal = *shutdown_rx.borrow();

        if !hit_max && !stop_by_signal {
            let sleep_now = now_ms();
            let mut wait_ms = base_idle_ms;
            if inflight.is_none() && catchup_inflight.is_none() {
                if let Some(flush_at) = mem_spool.next_flush_deadline_ms(sleep_now) {
                    wait_ms = wait_ms.min(flush_at.saturating_sub(sleep_now).max(10) as u64);
                }
                if let Some(catchup_at) = next_catchup_ms {
                    wait_ms = wait_ms.min(catchup_at.saturating_sub(sleep_now).max(10) as u64);
                }
            }
            if let Some(media_at) = collector.next_pending_media_probe_ms() {
                let media_wait = if media_at <= sleep_now {
                    poll_fallback_ms
                } else {
                    (media_at - sleep_now) as u64
                };
                wait_ms = wait_ms.min(media_wait);
            }
            let hb_rem = last_heartbeat_ms
                .saturating_add(HEARTBEAT_LIVENESS_MS)
                .saturating_sub(sleep_now)
                .max(50) as u64;
            wait_ms = wait_ms.min(hb_rem);

            let wake = {
                let delivery_fut = async {
                    match inflight.as_mut() {
                        Some((_, h)) => h.await,
                        None => std::future::pending().await,
                    }
                };
                let catchup_fut = async {
                    match catchup_inflight.as_mut() {
                        Some(h) => h.await,
                        None => std::future::pending().await,
                    }
                };
                let doctor_fut = async {
                    match doctor_inflight.as_mut() {
                        Some(h) => h.await,
                        None => std::future::pending().await,
                    }
                };
                let hist_fut = async {
                    match hist_inflight.as_mut() {
                        Some((_, h)) => h.await,
                        None => std::future::pending().await,
                    }
                };
                let fs_fut = async {
                    match fs_wake.as_ref() {
                        Some(n) => n.notified().await,
                        None => std::future::pending().await,
                    }
                };
                let cmd_fut = async {
                    if cmd_open {
                        cmd_rx.recv().await
                    } else {
                        std::future::pending().await
                    }
                };
                let ctrl_c_fut = async {
                    if listen_os_signals {
                        let _ = tokio::signal::ctrl_c().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                };
                #[cfg(unix)]
                let sigterm_fut = async {
                    match sigterm.as_mut() {
                        Some(s) => {
                            let _ = s.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                #[cfg(not(unix))]
                let sigterm_fut = std::future::pending::<()>();

                tokio::select! {
                    _ = ctrl_c_fut => WatchWake::Stop,
                    _ = sigterm_fut => WatchWake::Stop,
                    _ = wait_shutdown_signal(&mut shutdown_rx) => WatchWake::Stop,
                    cmd = cmd_fut => WatchWake::Command(cmd),
                    res = delivery_fut => WatchWake::DeliveryDone(res),
                    res = catchup_fut => WatchWake::CatchupDone(res),
                    res = doctor_fut => WatchWake::DoctorDone(res),
                    res = hist_fut => WatchWake::HistoricalDone(res),
                    _ = fs_fut => WatchWake::FsEvent,
                    _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => WatchWake::Timer,
                }
            };

            match wake {
                WatchWake::Stop => stop_by_signal = true,
                WatchWake::Command(None) => {
                    cmd_open = false;
                }
                WatchWake::Command(Some(cmd)) => match cmd {
                    WatchControlCommand::Status { reply } => {
                        let st = build_status(
                            "status",
                            &mem_spool,
                            &collector,
                            None,
                            last_catchup_sync_ms,
                            catchup_syncs,
                            catchup_error.as_deref(),
                            &watch_mode,
                        );
                        let _ = reply.send(Ok(st));
                    }
                    WatchControlCommand::SyncNow { reply } => pending_sync_replies.push(reply),
                    WatchControlCommand::Doctor { reply } => pending_doctor_replies.push(reply),
                    WatchControlCommand::FlushNow { reply } => pending_flush_replies.push(reply),
                },
                WatchWake::FsEvent => {
                    stop_by_signal = coalesce_fs_event_controlled(
                        listen_os_signals,
                        #[cfg(unix)]
                        &mut sigterm,
                        &mut shutdown_rx,
                    )
                    .await;
                }
                WatchWake::DeliveryDone(res) => {
                    if let Some((arc_delivery, _)) = inflight.take() {
                        let _ = handle_delivery_done(
                            arc_delivery,
                            res,
                            now_ms(),
                            &mut mem_spool,
                            &collector,
                            &mut pending_flush_replies,
                            last_catchup_sync_ms,
                            catchup_syncs,
                            catchup_error.as_deref(),
                            &mut last_heartbeat_ms,
                            &mut last_emitted_fp,
                        )?;
                    }
                }
                WatchWake::CatchupDone(res) => {
                    let _ = catchup_inflight.take();
                    handle_catchup_done(
                        res,
                        now_ms(),
                        &mut mem_spool,
                        &mut collector,
                        &mut pending_sync_replies,
                        &mut last_catchup_sync_ms,
                        &mut catchup_syncs,
                        &mut catchup_error,
                        &mut next_catchup_ms,
                        &mut last_heartbeat_ms,
                        &mut last_emitted_fp,
                    );
                }
                WatchWake::DoctorDone(res) => {
                    let _ = doctor_inflight.take();
                    handle_doctor_done(res, &mut collector, &mut pending_doctor_replies);
                }
                WatchWake::HistoricalDone(res) => {
                    if let Some((ready_items, _)) = hist_inflight.take() {
                        let done_now = now_ms();
                        let (n, sp) = apply_historical_upgrade_result(
                            &mut collector,
                            &mut mem_spool,
                            ready_items,
                            res,
                            done_now,
                            sink.as_ref(),
                        )?;
                        captured += n;
                        if sp || n > 0 {
                            emit_status(
                                "capture",
                                &mem_spool,
                                &collector,
                                None,
                                last_catchup_sync_ms,
                                catchup_syncs,
                                catchup_error.as_deref(),
                                &watch_mode,
                                &mut last_emitted_fp,
                            );
                            last_heartbeat_ms = done_now;
                        }
                    }
                }
                WatchWake::Timer => {}
            }
        }

        if hit_max || stop_by_signal {
            if let Some((arc_delivery, handle)) = inflight.take() {
                let shutdown_now = now_ms();
                let abort_handle = handle.abort_handle();
                match tokio::time::timeout(Duration::from_millis(1000), handle).await {
                    Ok(Ok(res)) => {
                        let delivery =
                            Arc::try_unwrap(arc_delivery).unwrap_or_else(|a| (*a).clone());
                        let _ = mem_spool.complete_delivery(delivery, res, shutdown_now);
                    }
                    _ => {
                        // Explicitly cancel the timed-out HTTP task so it stops immediately
                        // and releases any delivery resources before we spill to disk.
                        abort_handle.abort();
                        // In-flight delivery did not finish within shutdown grace:
                        // requeue it so `spill_to_disk` persists it idempotently.
                        mem_spool.requeue_delivery_ref(&arc_delivery, shutdown_now);
                    }
                }
            }
            if let Some(handle) = catchup_inflight.take() {
                handle.abort();
            }
            if let Some(handle) = doctor_inflight.take() {
                handle.abort();
            }
            if let Some((_, handle)) = hist_inflight.take() {
                handle.abort();
            }
            let outcome = if stop_by_signal {
                // Fast disk spill on SIGTERM/Ctrl-C/shutdown so short OS/GUI grace windows
                // never lose buffered RAM recalls or media.
                mem_spool.shutdown_spill_only(now_ms())?
            } else {
                mem_spool.shutdown(&mut transport, now_ms())?
            };
            emit_status(
                "shutdown",
                &mem_spool,
                &collector,
                Some(outcome),
                last_catchup_sync_ms,
                catchup_syncs,
                catchup_error.as_deref(),
                &watch_mode,
                &mut last_emitted_fp,
            );
            break;
        }
    }
    drop(ephemeral_spool_guard);
    Ok(())
}

/// Run the event-driven (`FSEvents` / `inotify` with polling fallback) real-time WeChat watcher,
/// optionally streaming via HTTPS/2 `MemorySpool` and executing merged periodic catch-up syncs
/// reusing the warm PBKDF2 derived-key cache.
pub async fn run_watch(cfg: WatchConfig) -> Result<()> {
    if cfg.server_url.is_some() {
        let (_handle, cmd_rx, shutdown_rx) = WatchControlHandle::channel();
        let sink: Arc<dyn WatchEventSink> = Arc::new(StdoutWatchEventSink);
        return run_watch_with_control(cfg, cmd_rx, shutdown_rx, true, sink).await;
    }

    let mut collector = open_watch_collector(&cfg)?;

    let poll_fallback_ms = cfg.poll_ms.max(50);
    let (_fs_watcher_guard, fs_wake, _fs_media_paths, watch_mode) =
        match start_fs_watcher(&cfg.wechat_dir) {
            Some((w, n, mp, mode)) => (Some(w), Some(n), Some(mp), mode),
            None => (None, None, None, "poll".to_string()),
        };
    let base_idle_ms = if fs_wake.is_some() && cfg.max_events.is_none() {
        cfg.idle_poll_ms.max(poll_fallback_ms)
    } else {
        poll_fallback_ms
    };
    let stdout = io::stdout();

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    eprintln!(
        "wx-db watch ready: {} message shard(s), {} media shard(s), mode={}, idle_poll={}ms",
        collector.message_shard_count(),
        collector.media_shard_count(),
        watch_mode,
        base_idle_ms,
    );
    let mut emitted = 0usize;
    loop {
        let events = match collector.poll_once() {
            Ok(ev) => ev,
            Err(err) => {
                eprintln!("wx-db watch poll warning (retrying): {err:#}");
                Vec::new()
            }
        };
        if !events.is_empty() {
            let mut out = stdout.lock();
            for ev in events {
                serde_json::to_writer(&mut out, &ev)?;
                writeln!(out)?;
                emitted += 1;
                if cfg.max_events.is_some_and(|lim| emitted >= lim) {
                    out.flush()?;
                    return Ok(());
                }
            }
            out.flush()?;
        }

        let sleep_now = now_ms();
        let mut wait_ms = base_idle_ms;
        if let Some(media_at) = collector.next_pending_media_probe_ms() {
            let media_wait = if media_at <= sleep_now {
                poll_fallback_ms
            } else {
                (media_at - sleep_now) as u64
            };
            wait_ms = wait_ms.min(media_wait);
        }

        enum StreamWake {
            Stop,
            FsEvent,
            Timer,
        }
        let fs_fut = async {
            match fs_wake.as_ref() {
                Some(n) => n.notified().await,
                None => std::future::pending().await,
            }
        };
        #[cfg(unix)]
        let wake = tokio::select! {
            _ = tokio::signal::ctrl_c() => StreamWake::Stop,
            _ = sigterm.recv() => StreamWake::Stop,
            _ = fs_fut => StreamWake::FsEvent,
            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => StreamWake::Timer,
        };
        #[cfg(not(unix))]
        let wake = tokio::select! {
            _ = tokio::signal::ctrl_c() => StreamWake::Stop,
            _ = fs_fut => StreamWake::FsEvent,
            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => StreamWake::Timer,
        };
        let stop = match wake {
            StreamWake::Stop => true,
            StreamWake::FsEvent => {
                #[cfg(unix)]
                {
                    coalesce_fs_event(&mut sigterm).await
                }
                #[cfg(not(unix))]
                {
                    coalesce_fs_event().await
                }
            }
            StreamWake::Timer => false,
        };
        if stop {
            eprintln!("wx-db watch stopped after {emitted} event(s)");
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_status() -> WatchStatus {
        WatchStatus {
            kind: "heartbeat".into(),
            ts_ms: 1_000_000,
            message_shards: 4,
            media_shards: 1,
            pending_media: 0,
            pending_voices: 0,
            spool: crate::wechat::spool::MemorySpoolStats::default(),
            flush: None,
            last_catchup_sync_ms: None,
            catchup_syncs: 0,
            catchup_error: None,
            watch_mode: "fsevents".into(),
        }
    }

    #[test]
    fn heartbeat_suppressed_when_unchanged_and_emitted_on_change_or_liveness() {
        let base = sample_status();
        let fp = StatusFingerprint::from_status(&base);

        // Unchanged status after 15s / 60s must be suppressed.
        assert!(!should_emit_heartbeat(Some(&fp), &fp, 1_015_000, 1_000_000));
        assert!(!should_emit_heartbeat(Some(&fp), &fp, 1_060_000, 1_000_000));

        // Any meaningful field change emits immediately even within 1s.
        let mut changed = base.clone();
        changed.pending_media = 1;
        let fp_changed = StatusFingerprint::from_status(&changed);
        assert!(should_emit_heartbeat(Some(&fp), &fp_changed, 1_000_500, 1_000_000));

        let mut err_changed = base;
        err_changed.spool.last_error = Some("timeout".into());
        let fp_err = StatusFingerprint::from_status(&err_changed);
        assert!(should_emit_heartbeat(Some(&fp), &fp_err, 1_000_500, 1_000_000));

        // Liveness fallback still fires once HEARTBEAT_LIVENESS_MS elapses.
        assert!(should_emit_heartbeat(
            Some(&fp),
            &fp,
            1_000_000 + HEARTBEAT_LIVENESS_MS,
            1_000_000
        ));
    }
}
