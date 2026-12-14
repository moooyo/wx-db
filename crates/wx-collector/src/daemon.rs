use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self as std_mpsc, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::{mpsc, watch, Mutex, Notify};
use wx_core::{
    msg_table_name, ChatRoomEntry, ChatRoomMemberEntry, ContactEntry, ContactSnapshotEnvelope,
    EvidenceEventKind, RawMessageEnvelope,
};

use crate::crypto::{CryptoParams, SaltKeyCache};
use crate::error::CollectorError;
use crate::pusher::{backoff_delay, HttpPusher, PusherConfig};
use crate::snapshot::clone_and_decrypt_db;
use crate::spool::{CollectorCursor, CollectorSpool, SpoolEventInput, DEFAULT_SPOOL_MAX_BYTES};
use crate::sync::{SyncOptions, SyncReport};
use crate::wechat_reader::{
    count_table_rows, discover_wechat_dbs, list_msg_tables, read_chatrooms, read_contacts,
    read_name2id_usernames, read_sessions, read_table_hot_window,
    read_table_messages_after_local_id, DbCategory, DiscoveredAccount,
};

/// Default debounce window for coalescing rapid WeChat WAL write bursts.
pub const DEFAULT_WATCH_DEBOUNCE: Duration = Duration::from_millis(1500);

/// Default periodic fallback sweep interval in case an OS filesystem event is missed.
pub const DEFAULT_FALLBACK_INTERVAL: Duration = Duration::from_secs(300);

/// Default idle poll interval for the background HTTP pusher task.
pub const DEFAULT_PUSHER_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Configuration for the decoupled two-stage collector daemon (`Extractor -> Spool -> Pusher`).
#[derive(Debug, Clone)]
pub struct CollectorDaemonConfig {
    pub account: DiscoveredAccount,
    pub raw_key: [u8; 32],
    pub sync_options: SyncOptions,
    pub pusher_config: PusherConfig,
    pub spool_dir: PathBuf,
    pub spool_max_bytes: u64,
    pub watch_debounce: Duration,
    pub fallback_interval: Duration,
    pub pusher_poll_interval: Duration,
}

impl CollectorDaemonConfig {
    /// Create a daemon configuration with standard defaults (1.5s debounce, 300s fallback sweep,
    /// 512 MiB spool cap).
    pub fn new(
        account: DiscoveredAccount,
        raw_key: [u8; 32],
        spool_dir: PathBuf,
        pusher_config: PusherConfig,
    ) -> Self {
        Self {
            account,
            raw_key,
            sync_options: SyncOptions::default(),
            pusher_config,
            spool_dir,
            spool_max_bytes: DEFAULT_SPOOL_MAX_BYTES,
            watch_debounce: DEFAULT_WATCH_DEBOUNCE,
            fallback_interval: DEFAULT_FALLBACK_INTERVAL,
            pusher_poll_interval: DEFAULT_PUSHER_POLL_INTERVAL,
        }
    }
}

/// Start a recursive filesystem watcher (macOS FSEvents / Linux inotify) on `db_storage_dir`
/// monitoring `.db` and `-wal` files.
///
/// Rapid write bursts are coalesced so WeChat's frequent WAL writes trigger at most one sync
/// pass per `debounce` window (recommended default: 1.5s). Dropping the returned
/// `RecommendedWatcher` stops the OS watch and closes the notification channel cleanly.
pub fn start_db_watcher(
    db_storage_dir: &Path,
    debounce: Duration,
) -> Result<(RecommendedWatcher, mpsc::Receiver<()>), CollectorError> {
    if !db_storage_dir.exists() {
        return Err(CollectorError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "db_storage directory does not exist: {}",
                db_storage_dir.display()
            ),
        )));
    }

    let (raw_tx, raw_rx) = std_mpsc::channel::<()>();
    let mut watcher =
        notify::recommended_watcher(move |res: notify::Result<notify::Event>| match res {
            Ok(event) => {
                if matches!(event.kind, EventKind::Access(_)) {
                    return;
                }
                if event.paths.iter().any(|p| is_watched_db_path(p)) {
                    let _ = raw_tx.send(());
                }
            }
            Err(_) => {
                // On OS event queue overflow or rescan errors, emit a defensive trigger.
                let _ = raw_tx.send(());
            }
        })
        .map_err(|e| CollectorError::Snapshot(format!("create db watcher: {e}")))?;

    watcher
        .watch(db_storage_dir, RecursiveMode::Recursive)
        .map_err(|e| {
            CollectorError::Snapshot(format!("watch {}: {e}", db_storage_dir.display()))
        })?;

    let (out_tx, out_rx) = mpsc::channel::<()>(1);

    std::thread::Builder::new()
        .name("wx-db-watcher-debounce".to_string())
        .spawn(move || {
            run_debounce_loop(raw_rx, out_tx, debounce);
        })
        .map_err(CollectorError::Io)?;

    Ok((watcher, out_rx))
}

fn is_watched_db_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".db") || name.ends_with("-wal")
}

fn run_debounce_loop(
    raw_rx: std_mpsc::Receiver<()>,
    out_tx: mpsc::Sender<()>,
    debounce: Duration,
) {
    while raw_rx.recv().is_ok() {
        if out_tx.is_closed() {
            break;
        }

        // Coalesce all subsequent events arriving during the debounce window so rapid
        // WAL write bursts emit at most one sync notification per window.
        let deadline = Instant::now() + debounce;
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match raw_rx.recv_timeout(deadline - now) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        match out_tx.try_send(()) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
            Err(mpsc::error::TrySendError::Closed(())) => break,
        }
    }
}

/// Execute a full three-phase offline extraction from a discovered WeChat 4.x account directory
/// into the local persistent `CollectorSpool` (`collector_spool.db`).
///
/// Mirrors `sync_account_to_evidence` (contact snapshot + Phase A `local_id > last_local_id` +
/// Phase B hot-window mutation scan + Phase C shrink check), but writes Zstd-compressed events
/// into `CollectorSpool` using `collector_cursors` so extraction works 100% offline with zero
/// dependency on the remote Linux archive server being reachable.
pub fn extract_account_to_spool(
    account: &DiscoveredAccount,
    raw_key: &[u8; 32],
    key_cache: &SaltKeyCache,
    spool: &mut CollectorSpool,
    opts: &SyncOptions,
) -> Result<SyncReport, CollectorError> {
    let mut report = SyncReport::default();
    let mut table_to_talker: HashMap<String, String> = HashMap::new();
    let params = &CryptoParams::MACOS_4_X;
    let now = now_unix();

    // 1. Snapshot contact.db and enqueue ContactSnapshot (idempotent by payload hash).
    if let Some(contact_db) = account.dbs.iter().find(|d| d.category == DbCategory::Contact) {
        let snap = clone_and_decrypt_db(&contact_db.path, raw_key, key_cache, params)?;
        let conn = snap.open_readonly()?;
        let contacts = read_contacts(&conn).unwrap_or_default();
        let chatrooms = read_chatrooms(&conn).unwrap_or_default();

        for c in &contacts {
            table_to_talker.insert(msg_table_name(&c.username), c.username.clone());
        }
        for r in &chatrooms {
            table_to_talker.insert(msg_table_name(&r.username), r.username.clone());
        }

        let envelope = ContactSnapshotEnvelope {
            account_wxid: account.account_wxid.clone(),
            contacts: contacts
                .into_iter()
                .map(|c| ContactEntry {
                    wxid: c.username,
                    alias: c.alias,
                    remark: c.remark,
                    nick_name: c.nick_name,
                })
                .collect(),
            chatrooms: chatrooms
                .into_iter()
                .map(|r| ChatRoomEntry {
                    chatroom_id: r.username,
                    members: r
                        .members
                        .into_iter()
                        .map(|m| ChatRoomMemberEntry {
                            wxid: m.user_name,
                            display_name: m.display_name,
                        })
                        .collect(),
                })
                .collect(),
        };

        let payload = serde_json::to_vec(&envelope)
            .map_err(|e| CollectorError::Snapshot(format!("serialize contact snapshot: {e}")))?;
        let natural_key = envelope.evidence_natural_key(&payload);
        let ev = SpoolEventInput {
            event_kind: EvidenceEventKind::ContactSnapshot,
            natural_key,
            talker: "__contacts__".to_string(),
            source_shard: contact_db.rel_path.clone(),
            source_local_id: 0,
            observed_at: now,
            raw_payload: payload,
        };
        let inserted = spool.enqueue_events(&[ev])?;
        report.contact_snapshots_written += inserted;
    }

    // 2. Snapshot session.db to enrich Msg_<md5> -> talker lookup.
    if let Some(session_db) = account.dbs.iter().find(|d| d.category == DbCategory::Session) {
        if let Ok(snap) = clone_and_decrypt_db(&session_db.path, raw_key, key_cache, params) {
            if let Ok(conn) = snap.open_readonly() {
                if let Ok(sessions) = read_sessions(&conn) {
                    for s in sessions {
                        table_to_talker.insert(msg_table_name(&s.username), s.username);
                    }
                }
            }
        }
    }

    // 3. Scan every message_*.db and biz_message_*.db shard.
    let message_shards: Vec<_> = account
        .dbs
        .iter()
        .filter(|d| {
            matches!(
                d.category,
                DbCategory::MessageShard(_) | DbCategory::BizMessageShard(_)
            )
        })
        .collect();

    for shard in message_shards {
        let snap = clone_and_decrypt_db(&shard.path, raw_key, key_cache, params)?;
        let conn = snap.open_readonly()?;
        report.shards_scanned += 1;

        for uname in read_name2id_usernames(&conn).unwrap_or_default() {
            table_to_talker.insert(msg_table_name(&uname), uname);
        }

        let tables = list_msg_tables(&conn)?;
        for table in tables {
            let talker = table_to_talker
                .get(&table)
                .cloned()
                .unwrap_or_else(|| format!("unknown_md5:{}", table.trim_start_matches("Msg_")));

            if opts.blocked_talkers.contains(&talker) {
                continue;
            }
            report.tables_scanned += 1;

            let mut cursor = spool
                .get_cursor(&opts.device_id, &shard.rel_path, &talker)?
                .unwrap_or(CollectorCursor {
                    device_id: opts.device_id.clone(),
                    source_shard: shard.rel_path.clone(),
                    talker: talker.clone(),
                    last_local_id: 0,
                    known_row_count: 0,
                });

            let prev_watermark = cursor.last_local_id;

            // Phase A: Strict serial append scan (local_id > last_local_id).
            loop {
                let batch = read_table_messages_after_local_id(
                    &conn,
                    &account.account_wxid,
                    &opts.device_id,
                    &shard.rel_path,
                    &table,
                    &talker,
                    cursor.last_local_id,
                    opts.batch_size,
                )?;
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                let max_lid = batch
                    .last()
                    .map(|m| m.source_local_id)
                    .unwrap_or(cursor.last_local_id);

                let events = encode_spool_message_events(&batch, now)?;
                let inserted = spool.enqueue_events(&events)?;
                report.new_message_events += inserted;

                cursor.last_local_id = max_lid;
                spool.upsert_cursor(&cursor)?;

                if batch_len < opts.batch_size {
                    break;
                }
            }

            // Phase B: Hot-window mutation scan on previously seen rows (recalls & server_id backfill).
            if prev_watermark > 0 && opts.hot_window_rows > 0 {
                let hot_rows = read_table_hot_window(
                    &conn,
                    &account.account_wxid,
                    &opts.device_id,
                    &shard.rel_path,
                    &table,
                    &talker,
                    prev_watermark,
                    opts.hot_window_rows,
                )?;
                if !hot_rows.is_empty() {
                    let events = encode_spool_message_events(&hot_rows, now)?;
                    let mutated = spool.enqueue_events(&events)?;
                    report.hot_window_mutations += mutated;
                }
            }

            // Phase C: Row-count integrity sweep (never deletes archive rows on upstream shrink).
            let current_rows = count_table_rows(&conn, &table)?;
            if cursor.known_row_count > 0 && current_rows < cursor.known_row_count {
                report.storage_shrink_warnings += 1;
            }
            cursor.known_row_count = current_rows;
            spool.upsert_cursor(&cursor)?;
        }
    }

    Ok(report)
}

/// Run the decoupled two-stage collector daemon (`Extractor -> CollectorSpool -> HttpPusher`).
///
/// Spawns two independent async tasks sharing `Arc<tokio::sync::Mutex<CollectorSpool>>`:
/// - **Extractor task**: runs an immediate initial extraction pass, then reacts to FSEvents/inotify
///   triggers and periodic fallback sweeps (`fallback_interval`), capturing new messages and
///   pre-recall originals 24/7 even when disconnected from the remote server.
/// - **Pusher task**: wakes on extractor notifications or periodic retry timers, calls
///   `HttpPusher::drain_once`, applies `backoff_delay(attempt)` on network errors, and resets
///   backoff to 0 on success.
///
/// Shuts down cleanly when `shutdown` transitions to `true` (or its sender is dropped).
pub async fn run_collector_daemon(
    config: CollectorDaemonConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<(), CollectorError> {
    let pusher = HttpPusher::new(config.pusher_config.clone())?
        .with_source_device(config.sync_options.device_id.clone());
    run_collector_daemon_with_pusher(config, pusher, shutdown).await
}

/// Variant of [`run_collector_daemon`] accepting a caller-configured [`HttpPusher`]
/// (e.g. with a custom `reqwest::Client`).
pub async fn run_collector_daemon_with_pusher(
    config: CollectorDaemonConfig,
    pusher: HttpPusher,
    shutdown: watch::Receiver<bool>,
) -> Result<(), CollectorError> {
    let spool = Arc::new(Mutex::new(CollectorSpool::open(
        &config.spool_dir,
        config.spool_max_bytes,
    )?));
    let (watcher, mut fs_rx) =
        start_db_watcher(&config.account.db_storage_dir, config.watch_debounce)?;
    let notify_pusher = Arc::new(Notify::new());

    let fallback_interval = config.fallback_interval.max(Duration::from_millis(10));
    let pusher_poll_interval = config.pusher_poll_interval.max(Duration::from_millis(10));

    // Task 1: Offline Extractor (FSEvents + periodic fallback sweep -> CollectorSpool).
    let ext_spool = Arc::clone(&spool);
    let ext_notify = Arc::clone(&notify_pusher);
    let mut ext_shutdown = shutdown.clone();
    let mut ext_account = config.account.clone();
    let ext_raw_key = config.raw_key;
    let ext_opts = config.sync_options.clone();
    let key_cache = SaltKeyCache::new();

    let extractor_handle = tokio::spawn(async move {
        if *ext_shutdown.borrow() {
            return;
        }

        // Immediate initial pass + wake pusher for any pre-existing spooled events.
        run_extraction_pass(
            &mut ext_account,
            ext_raw_key,
            &key_cache,
            &ext_spool,
            &ext_opts,
        )
        .await;
        ext_notify.notify_one();

        let mut fallback_tick = tokio::time::interval(fallback_interval);
        fallback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        fallback_tick.tick().await; // consume immediate first tick

        loop {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut ext_shutdown) => break,
                maybe_ev = fs_rx.recv() => {
                    match maybe_ev {
                        Some(()) => {
                            if run_extraction_pass(
                                &mut ext_account,
                                ext_raw_key,
                                &key_cache,
                                &ext_spool,
                                &ext_opts,
                            )
                            .await
                            {
                                ext_notify.notify_one();
                            }
                        }
                        None => break,
                    }
                }
                _ = fallback_tick.tick() => {
                    if run_extraction_pass(
                        &mut ext_account,
                        ext_raw_key,
                        &key_cache,
                        &ext_spool,
                        &ext_opts,
                    )
                    .await
                    {
                        ext_notify.notify_one();
                    }
                }
            }
        }
    });

    // Task 2: Online Pusher (CollectorSpool -> Remote Linux Ingest API with exponential backoff).
    let push_spool = Arc::clone(&spool);
    let push_notify = Arc::clone(&notify_pusher);
    let mut push_shutdown = shutdown;

    let pusher_handle = tokio::spawn(async move {
        let mut attempt: u32 = 0;

        loop {
            if *push_shutdown.borrow() {
                break;
            }

            let drain_outcome = {
                let mut guard = push_spool.lock().await;
                let has_work = guard
                    .stats()
                    .map(|s| s.pending_events > 0 || s.pending_media > 0)
                    .unwrap_or(true);
                if !has_work {
                    None
                } else {
                    let res = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut push_shutdown) => break,
                        res = pusher.drain_once(&mut guard) => res,
                    };
                    Some(res)
                }
            };

            match drain_outcome {
                None | Some(Ok(_)) => {
                    attempt = 0;
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut push_shutdown) => break,
                        _ = push_notify.notified() => {}
                        _ = tokio::time::sleep(pusher_poll_interval) => {}
                    }
                }
                Some(Err(err)) => {
                    let delay = backoff_delay(attempt);
                    attempt = attempt.saturating_add(1);
                    eprintln!(
                        "[wx-collector] pusher drain error (retry in {:?}): {err}",
                        delay
                    );
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut push_shutdown) => break,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    });

    let (ext_res, push_res) = tokio::join!(extractor_handle, pusher_handle);
    drop(watcher);

    if let Err(err) = ext_res {
        return Err(CollectorError::Snapshot(format!(
            "extractor task failed: {err}"
        )));
    }
    if let Err(err) = push_res {
        return Err(CollectorError::Snapshot(format!(
            "pusher task failed: {err}"
        )));
    }
    Ok(())
}

/// Run a standalone single-machine daemon loop (initial pass + debounced FSEvents/inotify +
/// periodic fallback sweep), invoking `on_sync` on each trigger until `shutdown` signals `true`.
pub async fn run_standalone_sync_loop<F>(
    db_storage_dir: &Path,
    debounce: Duration,
    fallback_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
    mut on_sync: F,
) -> Result<(), CollectorError>
where
    F: FnMut() -> Result<(), CollectorError>,
{
    let (watcher, mut fs_rx) = start_db_watcher(db_storage_dir, debounce)?;

    if *shutdown.borrow() {
        drop(watcher);
        return Ok(());
    }

    // Immediate initial pass.
    if let Err(err) = on_sync() {
        eprintln!("[wx-collector] standalone sync error: {err}");
    }

    let mut fallback_tick = tokio::time::interval(fallback_interval.max(Duration::from_millis(10)));
    fallback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    fallback_tick.tick().await; // consume immediate first tick

    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            maybe_ev = fs_rx.recv() => {
                match maybe_ev {
                    Some(()) => {
                        if let Err(err) = on_sync() {
                            eprintln!("[wx-collector] standalone sync error: {err}");
                        }
                    }
                    None => break,
                }
            }
            _ = fallback_tick.tick() => {
                if let Err(err) = on_sync() {
                    eprintln!("[wx-collector] standalone sync error: {err}");
                }
            }
        }
    }

    drop(watcher);
    Ok(())
}

/// Run a single blocking extraction pass off the async worker pool while holding the spool lock.
/// Returns `true` if any new events were enqueued or pending items remain in the spool.
async fn run_extraction_pass(
    account: &mut DiscoveredAccount,
    raw_key: [u8; 32],
    key_cache: &SaltKeyCache,
    spool: &Arc<Mutex<CollectorSpool>>,
    opts: &SyncOptions,
) -> bool {
    // Refresh discovered DB list so newly rotated WeChat shards (e.g. message_1.db) are picked up.
    if let Ok(fresh_dbs) = discover_wechat_dbs(&account.db_storage_dir) {
        account.dbs = fresh_dbs;
    }

    let account_snapshot = account.clone();
    let cache_clone = key_cache.clone();
    let opts_clone = opts.clone();
    let mut guard = Arc::clone(spool).lock_owned().await;

    let res = tokio::task::spawn_blocking(move || {
        let report = extract_account_to_spool(
            &account_snapshot,
            &raw_key,
            &cache_clone,
            &mut guard,
            &opts_clone,
        )?;
        let pending = guard
            .stats()
            .map(|s| s.pending_events > 0 || s.pending_media > 0)
            .unwrap_or(false);
        Ok::<(SyncReport, bool), CollectorError>((report, pending))
    })
    .await;

    match res {
        Ok(Ok((report, pending))) => {
            let enqueued = report.new_message_events
                + report.hot_window_mutations
                + report.contact_snapshots_written;
            enqueued > 0 || pending
        }
        Ok(Err(err)) => {
            eprintln!("[wx-collector] extractor pass error: {err}");
            false
        }
        Err(err) => {
            eprintln!("[wx-collector] extractor blocking task panicked: {err}");
            false
        }
    }
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        if rx.changed().await.is_err() {
            return;
        }
        if *rx.borrow() {
            return;
        }
    }
}

fn encode_spool_message_events(
    batch: &[RawMessageEnvelope],
    observed_at: i64,
) -> Result<Vec<SpoolEventInput>, CollectorError> {
    let mut events = Vec::with_capacity(batch.len());
    for env in batch {
        let payload = serde_json::to_vec(env)
            .map_err(|e| CollectorError::Snapshot(format!("serialize wx_msg: {e}")))?;
        events.push(SpoolEventInput {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: env.evidence_natural_key(),
            talker: env.talker.clone(),
            source_shard: env.source_shard.clone(),
            source_local_id: env.source_local_id,
            observed_at,
            raw_payload: payload,
        });
    }
    Ok(events)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wechat_reader::discover_wechat_accounts;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine;
    use reqwest::Client;
    use rusqlite::Connection;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_http_request(
        stream: &mut TcpStream,
    ) -> Option<(String, String, HashMap<String, String>, Vec<u8>)> {
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 1024];
        let header_end;
        loop {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }

        let header_str = String::from_utf8_lossy(&buf[..header_end - 4]);
        let mut lines = header_str.lines();
        let req_line = lines.next()?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);

        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut tmp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(content_len);

        Some((method, target, headers, body))
    }

    async fn write_http_response(stream: &mut TcpStream, status: &str, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    }

    async fn spawn_mock_ingest_server(
        received: Arc<StdMutex<Vec<serde_json::Value>>>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let received = Arc::clone(&received);
                tokio::spawn(async move {
                    let Some((method, target, _headers, body)) =
                        read_http_request(&mut stream).await
                    else {
                        return;
                    };

                    let (status, resp_body) = if method == "POST" && target == "/api/ingest/events"
                    {
                        let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let evs = req["events"].as_array().unwrap();
                        let count = evs.len();
                        let latest_seq = {
                            let mut store = received.lock().unwrap();
                            for ev in evs {
                                store.push(ev.clone());
                            }
                            store.len() as i64
                        };
                        (
                            "200 OK",
                            serde_json::json!({
                                "inserted": count,
                                "latest_evidence_seq": latest_seq,
                            })
                            .to_string(),
                        )
                    } else {
                        ("404 Not Found", r#"{"error":"not found"}"#.to_string())
                    };

                    write_http_response(&mut stream, status, &resp_body).await;
                });
            }
        });

        format!("http://{addr}")
    }

    fn build_mock_wechat_account(root: &Path) -> (DiscoveredAccount, PathBuf, String) {
        let xwechat_root = root.join("xwechat_files");
        let db_storage = xwechat_root.join("wxid_owner_ab12/db_storage");
        fs::create_dir_all(db_storage.join("contact")).unwrap();
        fs::create_dir_all(db_storage.join("session")).unwrap();
        fs::create_dir_all(db_storage.join("message")).unwrap();

        let contact_conn = Connection::open(db_storage.join("contact/contact.db")).unwrap();
        contact_conn
            .execute_batch(
                "CREATE TABLE contact (username TEXT, alias TEXT, remark TEXT, nick_name TEXT, description TEXT);
                 INSERT INTO contact VALUES ('wxid_alice', 'alice', 'AliceWork', 'Alice', NULL);
                 CREATE TABLE chat_room (username TEXT, owner TEXT, ext_buffer BLOB);",
            )
            .unwrap();
        drop(contact_conn);

        let talker = "wxid_alice";
        let tbl = msg_table_name(talker);
        let msg_path = db_storage.join("message/message_0.db");
        let msg_conn = Connection::open(&msg_path).unwrap();
        msg_conn
            .execute_batch(&format!(
                "CREATE TABLE Name2Id (rowid INTEGER PRIMARY KEY, user_name TEXT);
                 INSERT INTO Name2Id VALUES (1, '{talker}');
                 CREATE TABLE [{tbl}] (
                    local_id INTEGER PRIMARY KEY,
                    sort_seq INTEGER,
                    server_id INTEGER,
                    local_type INTEGER,
                    real_sender_id INTEGER,
                    create_time INTEGER,
                    message_content TEXT,
                    packed_info_data BLOB,
                    status INTEGER
                 );
                 INSERT INTO [{tbl}] VALUES (1, 1000, 5001, 1, 1, 1700000001, 'secret plan', NULL, 3);
                 INSERT INTO [{tbl}] VALUES (2, 2000, 5002, 1, 1, 1700000002, 'second msg', NULL, 3);"
            ))
            .unwrap();
        drop(msg_conn);

        let accounts = discover_wechat_accounts(&xwechat_root).unwrap();
        assert_eq!(accounts.len(), 1);
        (accounts.into_iter().next().unwrap(), msg_path, tbl)
    }

    #[tokio::test]
    async fn extract_account_to_spool_and_push_recovers_from_offline_server() {
        let dir = tempfile::tempdir().unwrap();
        let (account, msg_path, tbl) = build_mock_wechat_account(dir.path());
        let spool_dir = dir.path().join("spool");
        let mut spool = CollectorSpool::open(&spool_dir, DEFAULT_SPOOL_MAX_BYTES).unwrap();
        let cache = SaltKeyCache::new();
        let dummy_key = [0u8; 32];
        let opts = SyncOptions::default();

        // Offline Extraction #1: server is completely absent; events lock into CollectorSpool.
        let r1 =
            extract_account_to_spool(&account, &dummy_key, &cache, &mut spool, &opts).unwrap();
        assert_eq!(r1.contact_snapshots_written, 1);
        assert_eq!(r1.new_message_events, 2);
        assert_eq!(r1.hot_window_mutations, 0);
        assert_eq!(spool.stats().unwrap().pending_events, 3);

        // Simulate in-place recall of local_id=1 and upstream deletion of local_id=2 while still offline.
        let msg_conn = Connection::open(&msg_path).unwrap();
        msg_conn
            .execute(
                &format!(
                    "UPDATE [{tbl}] SET local_type = 10002, message_content = '<sysmsg type=\"revokemsg\"><revokemsg><replacemsg>recalled</replacemsg></revokemsg></sysmsg>' WHERE local_id = 1"
                ),
                [],
            )
            .unwrap();
        msg_conn
            .execute(&format!("DELETE FROM [{tbl}] WHERE local_id = 2"), [])
            .unwrap();
        drop(msg_conn);

        // Offline Extraction #2: Phase B captures the recall and Phase C flags storage shrink.
        let r2 =
            extract_account_to_spool(&account, &dummy_key, &cache, &mut spool, &opts).unwrap();
        assert_eq!(r2.contact_snapshots_written, 0);
        assert_eq!(r2.new_message_events, 0);
        assert_eq!(r2.hot_window_mutations, 1);
        assert_eq!(r2.storage_shrink_warnings, 1);
        assert_eq!(
            spool.stats().unwrap().pending_events,
            4,
            "spool must hold contact snapshot + 2 originals + 1 recall mutation while offline"
        );

        // Server comes back online: start local TcpListener mock ingest server and drain spool.
        let received = Arc::new(StdMutex::new(Vec::new()));
        let base_url = spawn_mock_ingest_server(Arc::clone(&received)).await;
        let client = Client::builder().no_proxy().build().unwrap();
        let pusher = HttpPusher::with_client(
            PusherConfig {
                base_url,
                account_wxid: account.account_wxid.clone(),
                bearer_token: None,
                batch_size: 50,
                max_retries: 2,
            },
            client,
        )
        .with_source_device(opts.device_id.clone());

        let push_report = pusher.drain_once(&mut spool).await.unwrap();
        assert_eq!(push_report.events_pushed, 4);
        assert_eq!(push_report.events_inserted, 4);
        assert_eq!(push_report.latest_evidence_seq, 4);
        assert_eq!(
            spool.stats().unwrap().pending_events,
            0,
            "spool must drain to 0 after server ACK"
        );

        let delivered = received.lock().unwrap();
        assert_eq!(delivered.len(), 4, "zero events lost across offline window");
        assert_eq!(delivered[0]["event_kind"], "contact_snapshot");
        assert_eq!(delivered[1]["event_kind"], "wx_msg");
        assert_eq!(delivered[2]["event_kind"], "wx_msg");
        assert_eq!(delivered[3]["event_kind"], "wx_msg");

        // Verify pre-recall original content survived intact before the recall mutation.
        let orig_bytes = BASE64_STANDARD
            .decode(delivered[1]["payload_b64"].as_str().unwrap())
            .unwrap();
        let orig_env: RawMessageEnvelope = serde_json::from_slice(&orig_bytes).unwrap();
        assert_eq!(orig_env.raw_content, "secret plan");

        let recall_bytes = BASE64_STANDARD
            .decode(delivered[3]["payload_b64"].as_str().unwrap())
            .unwrap();
        let recall_env: RawMessageEnvelope = serde_json::from_slice(&recall_bytes).unwrap();
        assert_eq!(recall_env.local_type, 10002);
        assert!(recall_env.raw_content.contains("revokemsg"));
    }

    #[tokio::test]
    async fn db_watcher_detects_wal_write_with_debounce() {
        let dir = tempfile::tempdir().unwrap();
        let msg_dir = dir.path().join("message");
        fs::create_dir_all(&msg_dir).unwrap();

        let (watcher, mut rx) =
            start_db_watcher(dir.path(), Duration::from_millis(120)).unwrap();

        // Allow OS watcher stream (FSEvents/inotify) to finish registering before writing.
        tokio::time::sleep(Duration::from_millis(80)).await;

        let wal_path = msg_dir.join("message_0.db-wal");
        for i in 0..5_u8 {
            fs::write(&wal_path, vec![i; 64]).unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let triggered = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("watcher should fire promptly after WAL write");
        assert_eq!(triggered, Some(()));

        // Drop watcher and verify the notification channel closes cleanly.
        drop(watcher);
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "dropping watcher must close channel cleanly");
    }

    #[tokio::test]
    async fn standalone_sync_loop_runs_initial_pass_and_shuts_down_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let db_dir = dir.path().to_path_buf();
        let handle = tokio::spawn(async move {
            run_standalone_sync_loop(
                &db_dir,
                Duration::from_millis(80),
                Duration::from_secs(60),
                shutdown_rx,
                move || {
                    calls_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        });

        // Wait briefly for initial pass to execute, then signal graceful shutdown.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(calls.load(Ordering::SeqCst) >= 1);

        shutdown_tx.send(true).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("standalone loop must exit promptly on shutdown")
            .unwrap();
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn collector_daemon_extracts_pushes_and_shuts_down_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let (account, _msg_path, _tbl) = build_mock_wechat_account(dir.path());
        let spool_dir = dir.path().join("spool");

        let received = Arc::new(StdMutex::new(Vec::new()));
        let base_url = spawn_mock_ingest_server(Arc::clone(&received)).await;
        let pusher_config = PusherConfig {
            base_url,
            account_wxid: account.account_wxid.clone(),
            bearer_token: None,
            batch_size: 50,
            max_retries: 2,
        };
        let client = Client::builder().no_proxy().build().unwrap();
        let pusher = HttpPusher::with_client(pusher_config.clone(), client)
            .with_source_device("test-mac");

        let mut cfg = CollectorDaemonConfig::new(account, [0u8; 32], spool_dir.clone(), pusher_config);
        cfg.sync_options.device_id = "test-mac".to_string();
        cfg.watch_debounce = Duration::from_millis(80);
        cfg.fallback_interval = Duration::from_secs(60);
        cfg.pusher_poll_interval = Duration::from_secs(5);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(async move {
            run_collector_daemon_with_pusher(cfg, pusher, shutdown_rx).await
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if received.lock().unwrap().len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        assert_eq!(
            received.lock().unwrap().len(),
            3,
            "daemon must extract initial snapshot + messages and push them to ingest server"
        );

        shutdown_tx.send(true).unwrap();
        let res = tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("collector daemon must exit promptly on shutdown")
            .unwrap();
        assert!(res.is_ok());

        let spool = CollectorSpool::open(&spool_dir, DEFAULT_SPOOL_MAX_BYTES).unwrap();
        assert_eq!(spool.stats().unwrap().pending_events, 0);
    }
}
