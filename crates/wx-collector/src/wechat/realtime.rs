//! Real-time, zero-temp-file macOS WeChat 4.2.1 text + media collector.
//!
//! Tails SQLCipher 4.x (or plaintext) `-wal` files strictly in memory via [`WalDbReader`]:
//! - `message_*.db-wal` / `biz_message_*.db-wal` -> sub-second text, rich XML, quotes,
//!   forwards, articles, and commit-ordered send+recall capture.
//! - `media_*.db-wal` -> real-time SILK voice blobs (`VoiceInfo`).
//! - `hardlink.db-wal` + targeted O(1) path probing -> real-time image (`.dat` V1/V2/XOR/WXGF),
//!   video (`.mp4` / `_thumb.jpg`), chat file, and `Rec/` forwarded media capture without
//!   recursive `msg/` directory scans.
//!
//! Persistence is intentionally decoupled: callers drive [`RealtimeCollector::poll_once`] and
//! consume [`RealtimeEvent`] batches (each carrying ready-to-ingest [`IngestRecord`] + decoded
//! in-memory [`RealtimeBlob`]s).

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
    time::UNIX_EPOCH,
};

use anyhow::{ensure, Result};
use serde::Serialize;
use uuid::Uuid;

use wx_protocol::{
    now_ms, sha256_bytes, AttachmentInput, ContactInput, IngestRecord, ThumbUpgradeMatch,
};

use crate::wechat::{
    crypto::DerivedKeyCache,
    extract::{find_matching_dbs, resolve_media_attachment, stage_macos_forwarded_media},
    media::{decode_dat, detect_xor_tail_key, discover_v2_aes_key},
    normalize::{
        best_available_quality_for_role, build_media_upgrade_message, candidate_months,
        classify_contact_kind, decode_content_bytes, extract_media_md5_from_packed,
        extract_recall_newmsgid, extract_xml_attr_md5, find_chat_file_targeted, is_chatroom,
        is_complete_mp4, is_file_stable_for_ingest, md5_hex, media_quality_rank,
        normalize_wechat_message, resolve_room_id, targeted_media_candidates,
        NormalizeMessageInput, RawMsgRow, SenderHint,
    },
    wal_btree::{SqlValue, TableRow, TableSchema, WalDbReader},
    TableCursor,
};

mod watch;

pub use watch::{
    open_watch_session, run_watch, run_watch_session, run_watch_with_control, WatchConfig,
    WatchControlCommand, WatchControlHandle, WatchEventSink, WatchSession, WatchStatus,
};

const PENDING_MEDIA_TTL_MS: i64 = 10 * 60 * 1000;
const PENDING_VOICE_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_RECENT_VOICES: usize = 256;
const MAX_SEEN_FINGERPRINTS_PER_TABLE: usize = 2048;
const MAX_HARDLINK_PATHS: usize = 4096;
const MAX_THUMB_DIR_CACHE: usize = 256;
const MAX_REALTIME_FILE_BYTES: u64 = 128 * 1024 * 1024;
const SHARD_DISCOVERY_INTERVAL_MS: i64 = 30_000;
const HISTORICAL_CANDIDATE_TTL_MS: i64 = 5 * 60 * 1000;
const HISTORICAL_MTIME_WINDOW_MS: i64 = 5 * 60 * 1000;
const MAX_HISTORICAL_CANDIDATES: usize = 256;
const MAX_SETTLED_HISTORICAL_PATHS: usize = 4096;

/// Decoded media blob held in memory (zero temp-file writes on the collector host).
#[derive(Debug, Clone, Serialize)]
pub struct RealtimeBlob {
    pub sha256: String,
    pub bytes: usize,
    pub mime: Option<String>,
    #[serde(skip_serializing)]
    pub data: Vec<u8>,
}

/// High-level classification of a real-time collector event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeEventKind {
    Message,
    MessageUpdate,
    Recall,
    MediaUpgrade,
    Article,
    ContactUpdate,
}

/// One persistence-agnostic real-time event emitted by [`RealtimeCollector`].
#[derive(Debug, Clone, Serialize)]
pub struct RealtimeEvent {
    pub kind: RealtimeEventKind,
    pub observed_ms: i64,
    pub shard: String,
    pub record: IngestRecord,
    pub blobs: Vec<RealtimeBlob>,
}

/// Configuration for [`RealtimeCollector`].
#[derive(Debug, Clone)]
pub struct RealtimeOptions {
    pub wechat_dir: PathBuf,
    pub wxid: String,
    /// Optional explicit source batch ID (defaults to a fresh `rt<8-hex>` ID).
    pub source_batch: Option<String>,
    /// Optional Unix timestamp (seconds): on startup, emit existing rightmost-leaf messages with
    /// `create_time >= replay_since_ts` instead of starting strictly after the current tip.
    pub replay_since_ts: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowFingerprint {
    server_id: i64,
    local_type: i64,
    content_hash: u64,
}

#[derive(Debug, Default)]
struct TableTrackState {
    startup_high_water_local_id: i64,
    high_water_local_id: i64,
    confirmed_cursor: Option<TableCursor>,
    unconfirmed_local_ids: HashSet<i64>,
    fingerprints: BTreeMap<i64, RowFingerprint>,
}

impl TableTrackState {
    fn record_row_confirmation(&mut self, row: &RawMsgRow) {
        if row.server_id <= 0 {
            self.unconfirmed_local_ids.insert(row.local_id);
        } else {
            self.unconfirmed_local_ids.remove(&row.local_id);
            if self.unconfirmed_local_ids.is_empty() {
                let cur = self.confirmed_cursor.get_or_insert_with(TableCursor::default);
                if (row.sort_seq, row.local_id) > (cur.last_sort_seq, cur.last_local_id) {
                    cur.last_sort_seq = row.sort_seq;
                    cur.last_local_id = row.local_id;
                }
                if row.local_id > cur.max_local_id {
                    cur.max_local_id = row.local_id;
                }
            }
        }
    }
}

struct MessageShardState {
    is_biz: bool,
    reader: WalDbReader,
    id_to_name: Arc<HashMap<i64, String>>,
    tables: HashMap<String, TableTrackState>,
}

struct PendingVoice {
    msg_key: String,
    source_key: String,
    room_id: String,
    shard: String,
    expires_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSizeStamp {
    size: u64,
    mtime_ns: u128,
}

#[derive(Debug, Clone)]
struct HistoricalMediaCandidate {
    path: PathBuf,
    role: &'static str,
    stem: String,
    last_seen_stamp: Option<FileSizeStamp>,
    added_ms: i64,
    next_probe_ms: i64,
    expires_ms: i64,
}

/// Stabilized newly-downloaded local original media file whose sibling thumbnail SHA-256(s) are
/// ready to be checked against `/api/sync/attachments/upgrade-targets` before reading or uploading
/// the original file.
#[derive(Debug, Clone)]
pub struct ReadyHistoricalUpgrade {
    pub path: PathBuf,
    pub stamp: (u64, u128),
    pub role: String,
    pub thumb_sha256s: Vec<String>,
}

struct PendingMedia {
    msg_key: String,
    source_key: String,
    room_id: String,
    room_md5: String,
    local_id: i64,
    create_time: i64,
    shard: String,
    role: String,
    media_md5: Option<String>,
    filename: Option<String>,
    current_quality: String,
    last_seen_path: Option<(PathBuf, FileSizeStamp)>,
    added_ms: i64,
    added_tick: u64,
    next_probe_ms: i64,
    probe_count: u32,
    expires_ms: i64,
}

fn next_media_backoff_ms(now: i64, added_ms: i64) -> i64 {
    let age = now.saturating_sub(added_ms);
    if age < 10_000 {
        1_000
    } else if age < 60_000 {
        5_000
    } else {
        15_000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ContactNameSnapshot {
    alias_id: Option<String>,
    remark: Option<String>,
    nickname: Option<String>,
}

impl ContactNameSnapshot {
    fn is_empty(&self) -> bool {
        self.alias_id.is_none() && self.remark.is_none() && self.nickname.is_none()
    }
}

/// Stateful, read-only, pure-Rust real-time WeChat text + media watcher.
pub struct RealtimeCollector {
    wechat_dir: PathBuf,
    wxid: String,
    raw_key: [u8; 32],
    source_batch: String,
    key_cache: DerivedKeyCache,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    md5_to_room: HashMap<String, String>,
    contact_names: HashMap<String, ContactNameSnapshot>,
    replay_cutoff_ts: Option<i64>,
    contact_reader: Option<WalDbReader>,
    session_reader: Option<WalDbReader>,
    hardlink_reader: Option<WalDbReader>,
    hardlink_dirs: HashMap<i64, String>,
    hardlink_paths: HashMap<String, Vec<PathBuf>>,
    hardlink_path_order: VecDeque<String>,
    thumb_dir_cache: HashMap<PathBuf, (u128, Vec<PathBuf>)>,
    media_readers: HashMap<String, WalDbReader>,
    recent_voices: HashMap<i64, Vec<u8>>,
    recent_voice_order: VecDeque<i64>,
    msg_shards: HashMap<String, MessageShardState>,
    pending_voices: HashMap<i64, PendingVoice>,
    pending_media: Vec<PendingMedia>,
    historical_candidates: Vec<HistoricalMediaCandidate>,
    settled_historical_paths: HashMap<PathBuf, FileSizeStamp>,
    settled_historical_order: VecDeque<PathBuf>,
    last_shard_discovery_ms: i64,
    poll_tick: u64,
}

impl RealtimeCollector {
    /// Open WeChat shards in read-only in-memory mode and position cursors at the live tip.
    pub fn open(opts: RealtimeOptions, raw_key: [u8; 32]) -> Result<Self> {
        let db_storage = opts.wechat_dir.join("db_storage");
        ensure!(
            db_storage.is_dir(),
            "WeChat db_storage directory not found at {}",
            db_storage.display()
        );

        let source_batch = opts
            .source_batch
            .unwrap_or_else(|| format!("rt{}", &Uuid::new_v4().to_string()[..8]));
        let v2_key = discover_v2_aes_key(&opts.wechat_dir, &opts.wxid);
        let xor_tail = detect_xor_tail_key(&opts.wechat_dir.join("msg/attach"));

        let started_ms = now_ms();
        let replay_cutoff_ts = opts.replay_since_ts.map(|_| started_ms / 1000 - 5);

        let mut collector = Self {
            wechat_dir: opts.wechat_dir,
            wxid: opts.wxid,
            raw_key,
            source_batch,
            key_cache: DerivedKeyCache::default(),
            v2_key,
            xor_tail,
            md5_to_room: HashMap::new(),
            contact_names: HashMap::new(),
            replay_cutoff_ts,
            contact_reader: None,
            session_reader: None,
            hardlink_reader: None,
            hardlink_dirs: HashMap::new(),
            hardlink_paths: HashMap::new(),
            hardlink_path_order: VecDeque::new(),
            thumb_dir_cache: HashMap::new(),
            media_readers: HashMap::new(),
            recent_voices: HashMap::new(),
            recent_voice_order: VecDeque::new(),
            msg_shards: HashMap::new(),
            pending_voices: HashMap::new(),
            pending_media: Vec::new(),
            historical_candidates: Vec::new(),
            settled_historical_paths: HashMap::new(),
            settled_historical_order: VecDeque::new(),
            last_shard_discovery_ms: started_ms,
            poll_tick: 0,
        };

        collector.init_aux_readers()?;
        let mut _ignored = Vec::new();
        collector.discover_shards(true, opts.replay_since_ts, now_ms(), &mut _ignored)?;
        Ok(collector)
    }

    /// Read `source_batch` from an existing `spool_dir/state.json` without ever writing to disk,
    /// so `watch` and `sync` share identical `source_key`s across restarts and `loc:` -> `srv:` upgrades.
    pub fn load_source_batch_readonly(spool_dir: &Path) -> Option<String> {
        let raw = fs::read_to_string(spool_dir.join("state.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        v.get("source_batch")
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// Snapshot the warm PBKDF2 derived-key cache for reuse by merged periodic catch-up sync.
    pub fn clone_key_cache(&self) -> DerivedKeyCache {
        self.key_cache.clone()
    }

    /// Merge newly derived PBKDF2 keys (e.g. from catch-up sync of `sns.db` / `head_image.db`)
    /// back into the long-lived watcher cache.
    pub fn merge_key_cache(&mut self, other: DerivedKeyCache) {
        self.key_cache.merge_from(other);
    }

    /// Snapshot confirmed per-table cursors `(startup_high_water_local_id, TableCursor)` for
    /// tables that have no unconfirmed `server_id <= 0` rows, allowing steady-state catch-up
    /// sync to advance `state.json` cursors safely when no offline gap exists.
    pub fn snapshot_confirmed_cursors(&self) -> HashMap<String, (i64, TableCursor)> {
        let mut out = HashMap::new();
        for (shard_name, st) in &self.msg_shards {
            for (tbl, track) in &st.tables {
                if !track.unconfirmed_local_ids.is_empty() {
                    continue;
                }
                if let Some(ref cur) = track.confirmed_cursor {
                    out.insert(
                        format!("{shard_name}:{tbl}"),
                        (track.startup_high_water_local_id, cur.clone()),
                    );
                }
            }
        }
        out
    }

    /// Return the earliest timestamp (ms) at which any pending or historical media item is
    /// scheduled to be probed next, or `None` if no media items are waiting.
    pub fn next_pending_media_probe_ms(&self) -> Option<i64> {
        let pm = self.pending_media.iter().map(|p| p.next_probe_ms).min();
        let hm = self
            .historical_candidates
            .iter()
            .map(|c| c.next_probe_ms)
            .min();
        match (pm, hm) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn historical_candidate_count(&self) -> usize {
        self.historical_candidates.len()
    }

    /// Record a newly observed original media file path (`.mp4`, `_raw.mp4`, `.dat`, `_h.dat`)
    /// from FSEvents or `hardlink.db-wal` as a candidate for on-demand historical upgrade.
    ///
    /// When `require_recent_mtime` is true (used for `hardlink.db-wal` B-tree leaf-page reads),
    /// files whose mtime is older than [`HISTORICAL_MTIME_WINDOW_MS`] are skipped with a single
    /// `stat()` call so co-located older leaf rows never trigger reads or network traffic.
    pub fn observe_historical_media_path(
        &mut self,
        path: PathBuf,
        now: i64,
        require_recent_mtime: bool,
    ) {
        let Some((role, stem)) = classify_historical_media_path(&self.wechat_dir, &path) else {
            return;
        };
        if self.is_active_pending_md5(&stem) {
            return;
        }
        let Some(stamp) = file_size_stamp(&path) else {
            return;
        };
        if stamp.size == 0 {
            return;
        }
        if require_recent_mtime {
            let mtime_ms = (stamp.mtime_ns / 1_000_000) as i64;
            if mtime_ms < now.saturating_sub(HISTORICAL_MTIME_WINDOW_MS) {
                return;
            }
        }
        if self.settled_historical_paths.get(&path) == Some(&stamp) {
            return;
        }
        if let Some(existing) = self.historical_candidates.iter_mut().find(|c| c.path == path) {
            existing.next_probe_ms = existing.next_probe_ms.min(now);
            existing.expires_ms = now + HISTORICAL_CANDIDATE_TTL_MS;
            return;
        }
        if self.historical_candidates.len() >= MAX_HISTORICAL_CANDIDATES {
            self.historical_candidates.remove(0);
        }
        self.historical_candidates.push(HistoricalMediaCandidate {
            path,
            role,
            stem,
            last_seen_stamp: Some(stamp),
            added_ms: now,
            // Wait 1s before second stat() so in-progress downloads stabilize before hashing thumbs.
            next_probe_ms: now + 1_000,
            expires_ms: now + HISTORICAL_CANDIDATE_TTL_MS,
        });
    }

    fn is_active_pending_md5(&self, stem: &str) -> bool {
        self.pending_media.iter().any(|pm| {
            pm.media_md5
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(stem))
        })
    }

    /// Probe due historical media candidates whose `(size, mtime)` has stabilized, read ONLY their
    /// tiny sibling thumbnail(s) (`_thumb.jpg` / `_t.dat`), and return ready thumbnail hashes to
    /// query against `/api/sync/attachments/upgrade-targets`.
    pub fn drain_ready_historical_candidates(&mut self, now: i64) -> Vec<ReadyHistoricalUpgrade> {
        if self.historical_candidates.is_empty() {
            return Vec::new();
        }
        let mut ready = Vec::new();
        let mut keep = Vec::with_capacity(self.historical_candidates.len());
        let pending = std::mem::take(&mut self.historical_candidates);

        for mut cand in pending {
            if now >= cand.expires_ms {
                continue;
            }
            if self.is_active_pending_md5(&cand.stem) {
                continue;
            }
            if now < cand.next_probe_ms {
                keep.push(cand);
                continue;
            }
            let Some(stamp) = file_size_stamp(&cand.path) else {
                cand.next_probe_ms = now + next_media_backoff_ms(now, cand.added_ms);
                keep.push(cand);
                continue;
            };
            if stamp.size == 0 || stamp.size > MAX_REALTIME_FILE_BYTES {
                continue;
            }
            if self.settled_historical_paths.get(&cand.path) == Some(&stamp) {
                continue;
            }
            if cand.last_seen_stamp != Some(stamp) || !is_file_stable_for_ingest(&cand.path) {
                cand.last_seen_stamp = Some(stamp);
                cand.next_probe_ms = now + next_media_backoff_ms(now, cand.added_ms);
                keep.push(cand);
                continue;
            }

            let thumb_shas = self.compute_sibling_thumb_shas(&cand.path, cand.role, &cand.stem);
            if thumb_shas.is_empty() {
                self.mark_historical_settled(&cand.path, (stamp.size, stamp.mtime_ns));
                continue;
            }
            ready.push(ReadyHistoricalUpgrade {
                path: cand.path,
                stamp: (stamp.size, stamp.mtime_ns),
                role: cand.role.to_string(),
                thumb_sha256s: thumb_shas,
            });
        }

        self.historical_candidates = keep;
        ready
    }

    fn compute_sibling_thumb_shas(&self, orig_path: &Path, role: &str, stem: &str) -> Vec<String> {
        let mut out = Vec::new();
        for tp in sibling_thumb_paths(orig_path, role, stem) {
            if !tp.is_file() {
                continue;
            }
            let Ok(raw) = fs::read(&tp) else {
                continue;
            };
            if raw.len() < 16 || raw.len() as u64 > 8 * 1024 * 1024 {
                continue;
            }
            let decoded = if role == "image" {
                match decode_dat(&raw, self.v2_key, self.xor_tail) {
                    Ok((bytes, _)) => bytes,
                    Err(_) => continue,
                }
            } else {
                raw
            };
            let sha = sha256_bytes(&decoded);
            if !out.contains(&sha) {
                out.push(sha);
            }
        }
        out
    }

    /// Record `(path, stamp)` as settled in bounded RAM cache so repeat WAL/FSEvents notifications
    /// perform zero reads, zero network requests, and zero server writes.
    pub fn mark_historical_settled(&mut self, path: &Path, stamp: (u64, u128)) {
        let fs_stamp = FileSizeStamp {
            size: stamp.0,
            mtime_ns: stamp.1,
        };
        let key = path.to_path_buf();
        if !self.settled_historical_paths.contains_key(&key) {
            while self.settled_historical_paths.len() >= MAX_SETTLED_HISTORICAL_PATHS {
                if let Some(evict) = self.settled_historical_order.pop_front() {
                    self.settled_historical_paths.remove(&evict);
                } else {
                    break;
                }
            }
            self.settled_historical_order.push_back(key.clone());
        }
        self.settled_historical_paths.insert(key, fs_stamp);
    }

    /// Re-queue a historical candidate after a transient server lookup error without marking it
    /// settled.
    pub fn requeue_historical_candidate(&mut self, item: ReadyHistoricalUpgrade, now: i64) {
        let Some((role, stem)) = classify_historical_media_path(&self.wechat_dir, &item.path) else {
            return;
        };
        if self.historical_candidates.iter().any(|c| c.path == item.path) {
            return;
        }
        if self.historical_candidates.len() >= MAX_HISTORICAL_CANDIDATES {
            return;
        }
        self.historical_candidates.push(HistoricalMediaCandidate {
            path: item.path,
            role,
            stem,
            last_seen_stamp: Some(FileSizeStamp {
                size: item.stamp.0,
                mtime_ns: item.stamp.1,
            }),
            added_ms: now,
            next_probe_ms: now + 10_000,
            expires_ms: now + HISTORICAL_CANDIDATE_TTL_MS,
        });
    }

    /// Read and validate the local original file ONLY for confirmed server upgrade targets and
    /// materialize `MediaUpgrade` events carrying a single shared `RealtimeBlob`.
    pub fn materialize_historical_upgrades(
        &self,
        ready: &ReadyHistoricalUpgrade,
        matches: &[ThumbUpgradeMatch],
        now: i64,
    ) -> Vec<RealtimeEvent> {
        if matches.is_empty() {
            return Vec::new();
        }
        let Ok(md) = fs::metadata(&ready.path) else {
            return Vec::new();
        };
        if md.len() == 0 || md.len() > MAX_REALTIME_FILE_BYTES {
            return Vec::new();
        }
        let Ok(raw) = fs::read(&ready.path) else {
            return Vec::new();
        };
        let (bytes, mime): (Vec<u8>, String) = if ready.role == "video" {
            if !is_complete_mp4(&raw) {
                return Vec::new();
            }
            (raw, "video/mp4".to_string())
        } else {
            let Ok((decoded, dec_mime)) = decode_dat(&raw, self.v2_key, self.xor_tail) else {
                return Vec::new();
            };
            (decoded, dec_mime.to_string())
        };

        let sha = sha256_bytes(&bytes);
        let len = bytes.len() as u64;
        let mut blob_opt = Some(RealtimeBlob {
            sha256: sha.clone(),
            bytes: bytes.len(),
            mime: Some(mime.clone()),
            data: bytes,
        });

        let mut events = Vec::with_capacity(matches.len());
        for m in matches {
            let att = AttachmentInput {
                slot: m.slot.clone(),
                role: m.role.clone(),
                quality: "original".into(),
                blob_sha256: Some(sha.clone()),
                thumb_sha256: Some(m.thumb_sha256.clone()),
                bytes: Some(len),
                mime: Some(mime.clone()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            };
            events.push(RealtimeEvent {
                kind: RealtimeEventKind::MediaUpgrade,
                observed_ms: now,
                shard: "historical".into(),
                record: build_media_upgrade_message(
                    m.msg_key.clone(),
                    m.source_key.clone(),
                    m.room_id.clone(),
                    None,
                    m.msg_type,
                    0,
                    att,
                ),
                blobs: blob_opt.take().into_iter().collect(),
            });
        }
        events
    }

    pub fn message_shard_count(&self) -> usize {
        self.msg_shards.len()
    }

    pub fn media_shard_count(&self) -> usize {
        self.media_readers.len()
    }

    pub fn pending_media_count(&self) -> usize {
        self.pending_media.len()
    }

    pub fn pending_voice_count(&self) -> usize {
        self.pending_voices.len()
    }

    /// Perform one non-blocking incremental poll of all WAL files and targeted pending media paths.
    pub fn poll_once(&mut self) -> Result<Vec<RealtimeEvent>> {
        self.poll_tick = self.poll_tick.wrapping_add(1);
        let now = now_ms();
        let mut events = Vec::new();

        if now - self.last_shard_discovery_ms >= SHARD_DISCOVERY_INTERVAL_MS {
            self.last_shard_discovery_ms = now;
            if self.xor_tail.is_none() {
                self.xor_tail = detect_xor_tail_key(&self.wechat_dir.join("msg/attach"));
            }
            let _ = self.discover_shards(false, None, now, &mut events);
        }

        // 1. Refresh contacts/sessions if their WAL changed (md5 -> room_id map + live contact/group renames).
        self.poll_contact_and_session(now, &mut events);

        // 2. Poll hardlink.db-wal for newly registered image/video/file paths.
        self.poll_hardlinks(now);

        // 3. Poll media_*.db-wal for newly committed SILK voice blobs, resolving pending voices.
        self.poll_media_shards(now, &mut events);

        // 4. Poll message_*.db-wal and biz_message_*.db-wal in exact commit order.
        // If one shard hits a transient page-read / WAL-tear error, its poll state is reset
        // without advancing cursors; keep any events already emitted by healthy shards so they
        // are never dropped, and surface the error when this tick produced no events.
        let shard_names: Vec<String> = self.msg_shards.keys().cloned().collect();
        let mut first_shard_err: Option<anyhow::Error> = None;
        for name in shard_names {
            if let Err(err) = self.poll_message_shard(&name, now, &mut events) {
                if first_shard_err.is_none() {
                    first_shard_err = Some(err);
                }
            }
        }

        // 5. Probe targeted pending media paths (O(pending) stat calls, zero recursive walks).
        self.poll_pending_media(now, &mut events);

        // 6. Prune expired pending voice entries.
        self.pending_voices.retain(|_, v| v.expires_ms > now);

        if events.is_empty() {
            if let Some(err) = first_shard_err {
                return Err(err);
            }
        }

        Ok(events)
    }

    fn init_aux_readers(&mut self) -> Result<()> {
        let db_storage = self.wechat_dir.join("db_storage");

        let contact_db = db_storage.join("contact/contact.db");
        if contact_db.is_file() {
            if let Ok(mut r) = WalDbReader::open(
                &contact_db,
                &self.raw_key,
                &mut self.key_cache,
                Some(&["contact", "chat_room"]),
            ) {
                load_contacts_from_reader(&mut r, &mut self.md5_to_room, &mut self.contact_names);
                load_md5_names_from_reader(&mut r, "chat_room", "username", &mut self.md5_to_room);
                self.contact_reader = Some(r);
            }
        }

        let session_db = db_storage.join("session/session.db");
        if session_db.is_file() {
            if let Ok(mut r) = WalDbReader::open(
                &session_db,
                &self.raw_key,
                &mut self.key_cache,
                Some(&["SessionTable"]),
            ) {
                load_md5_names_from_reader(
                    &mut r,
                    "SessionTable",
                    "username",
                    &mut self.md5_to_room,
                );
                self.session_reader = Some(r);
            }
        }

        let hardlink_db = db_storage.join("hardlink/hardlink.db");
        if hardlink_db.is_file() {
            if let Ok(mut r) = WalDbReader::open(
                &hardlink_db,
                &self.raw_key,
                &mut self.key_cache,
                Some(&[
                    "dir2id",
                    "image_hardlink_info_",
                    "video_hardlink_info_",
                    "file_hardlink_info_",
                ]),
            ) {
                load_dir2id_from_reader(&mut r, &mut self.hardlink_dirs);
                self.hardlink_reader = Some(r);
            }
        }

        Ok(())
    }

    fn discover_shards(
        &mut self,
        initial: bool,
        replay_since_ts: Option<i64>,
        now: i64,
        events: &mut Vec<RealtimeEvent>,
    ) -> Result<()> {
        let msg_dir = self.wechat_dir.join("db_storage/message");
        if !msg_dir.is_dir() {
            return Ok(());
        }

        let mut rollover_voice_svrs: Vec<i64> = Vec::new();
        for media_path in find_matching_dbs(&msg_dir, "media_")? {
            let name = file_name_string(&media_path);
            if self.media_readers.contains_key(&name) {
                continue;
            }
            if let Ok(mut r) = WalDbReader::open(
                &media_path,
                &self.raw_key,
                &mut self.key_cache,
                Some(&["VoiceInfo"]),
            ) {
                // On live rollover (new media_N.db created while watch is running), scan any
                // VoiceInfo rows already written before discovery so they aren't skipped!
                if !initial {
                    if let Some(schema) = r.schema("VoiceInfo").cloned() {
                        let svr_col = schema.col_index("svr_id");
                        let data_col = schema.col_index("voice_data");
                        if let Ok(rows) = r.read_table_rows("VoiceInfo") {
                            for row in rows {
                                let Some(svr_id) = row.get(svr_col).and_then(SqlValue::as_i64)
                                else {
                                    continue;
                                };
                                let Some(bytes) = row.get(data_col).and_then(SqlValue::as_bytes)
                                else {
                                    continue;
                                };
                                if svr_id > 0 && !bytes.is_empty() {
                                    self.cache_recent_voice(svr_id, bytes.to_vec());
                                    rollover_voice_svrs.push(svr_id);
                                }
                            }
                        }
                    }
                }
                self.media_readers.insert(name, r);
            }
        }
        if !rollover_voice_svrs.is_empty() {
            self.resolve_pending_voices(&rollover_voice_svrs, now, events);
        }

        let mut msg_paths = find_matching_dbs(&msg_dir, "message_")?;
        msg_paths.extend(find_matching_dbs(&msg_dir, "biz_message_")?);

        for shard_path in msg_paths {
            let name = file_name_string(&shard_path);
            if self.msg_shards.contains_key(&name) {
                continue;
            }
            let is_biz = name.starts_with("biz_message_");
            let mut reader = match WalDbReader::open(
                &shard_path,
                &self.raw_key,
                &mut self.key_cache,
                Some(&["Msg_", "Name2Id"]),
            ) {
                Ok(r) => r,
                Err(err) if !initial => {
                    // Don't abort discovering other new shards if one shard is mid-creation.
                    eprintln!(
                        "wx-db watch shard discovery warning for {} (will retry): {err:#}",
                        shard_path.display()
                    );
                    continue;
                }
                Err(err) => return Err(err),
            };
            let id_to_name = match load_name2id_from_reader(&mut reader, &mut self.md5_to_room) {
                Ok(m) => Arc::new(m),
                Err(err) if !initial => {
                    eprintln!(
                        "wx-db watch Name2Id load warning for {} (will retry): {err:#}",
                        shard_path.display()
                    );
                    continue;
                }
                Err(err) => return Err(err),
            };
            let msg_tables: Vec<String> = reader
                .schemas()
                .keys()
                .filter(|k| k.starts_with("Msg_"))
                .cloned()
                .collect();

            let mut tables = HashMap::new();
            let mut live_rollover_rows: Vec<(String, RawMsgRow)> = Vec::new();
            for tbl in msg_tables {
                let mut track = TableTrackState::default();
                if let Some(schema) = reader.schema(&tbl).cloned() {
                    if initial {
                        if let Ok(rows) = reader.read_rightmost_leaf_rows(&tbl) {
                            for row in rows {
                                let Some(parsed) = parse_msg_row(&row, &schema) else {
                                    continue;
                                };
                                if let Some(since) = replay_since_ts {
                                    if parsed.create_time >= since {
                                        continue;
                                    }
                                }
                                track.high_water_local_id =
                                    track.high_water_local_id.max(parsed.local_id);
                                track
                                    .fingerprints
                                    .insert(parsed.local_id, row_fingerprint(&parsed));
                            }
                        }
                        track.startup_high_water_local_id = track.high_water_local_id;
                    } else if let Ok(rows) = reader.read_rows_after_rowid(&tbl, 0) {
                        // Brand-new shard rolled over while watching: emit every message in it
                        // rather than silently advancing cursors past the first seconds of writes.
                        for row in rows {
                            if let Some(parsed) = parse_msg_row(&row, &schema) {
                                track.high_water_local_id =
                                    track.high_water_local_id.max(parsed.local_id);
                                track.record_row_confirmation(&parsed);
                                track
                                    .fingerprints
                                    .insert(parsed.local_id, row_fingerprint(&parsed));
                                live_rollover_rows.push((tbl.clone(), parsed));
                            }
                        }
                    }
                }
                tables.insert(tbl, track);
            }

            let id_to_name_snap = Arc::clone(&id_to_name);
            self.msg_shards.insert(
                name.clone(),
                MessageShardState {
                    is_biz,
                    reader,
                    id_to_name,
                    tables,
                },
            );

            live_rollover_rows.sort_by_key(|(_, p)| (p.sort_seq, p.local_id));
            for (tbl, parsed) in live_rollover_rows {
                self.emit_parsed_row(
                    &name,
                    &tbl,
                    is_biz,
                    &id_to_name_snap,
                    parsed,
                    RealtimeEventKind::Message,
                    now,
                    events,
                )?;
            }
        }

        Ok(())
    }

    fn poll_contact_and_session(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        if let Some(r) = self.contact_reader.as_mut() {
            if let Ok(commits) = r.poll_commits() {
                for c in commits {
                    if r.apply_commit(&c).is_err() {
                        continue;
                    }
                    if c.checkpoint_reset {
                        diff_contacts_from_reader(
                            r,
                            &mut self.md5_to_room,
                            &mut self.contact_names,
                            now,
                            events,
                        );
                        load_md5_names_from_reader(
                            r,
                            "chat_room",
                            "username",
                            &mut self.md5_to_room,
                        );
                    } else {
                        diff_contacts_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &mut self.md5_to_room,
                            &mut self.contact_names,
                            now,
                            events,
                        );
                        load_md5_names_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &["chat_room"],
                            "username",
                            &mut self.md5_to_room,
                        );
                    }
                }
            }
        }
        if let Some(r) = self.session_reader.as_mut() {
            if let Ok(commits) = r.poll_commits() {
                for c in commits {
                    if r.apply_commit(&c).is_err() {
                        continue;
                    }
                    if c.checkpoint_reset {
                        load_md5_names_from_reader(
                            r,
                            "SessionTable",
                            "username",
                            &mut self.md5_to_room,
                        );
                    } else {
                        load_md5_names_from_changed_pages(
                            r,
                            &c.changed_pages,
                            &["SessionTable"],
                            "username",
                            &mut self.md5_to_room,
                        );
                    }
                }
            }
        }
    }

    fn poll_hardlinks(&mut self, now: i64) {
        let mut new_entries: Vec<(String, PathBuf)> = Vec::new();
        {
            let Some(r) = self.hardlink_reader.as_mut() else {
                return;
            };
            let Ok(commits) = r.poll_commits() else {
                return;
            };
            for commit in commits {
                if r.apply_commit(&commit).is_err() {
                    continue;
                }
                if commit.checkpoint_reset {
                    load_dir2id_from_reader(r, &mut self.hardlink_dirs);
                }
                for &pgno in &commit.changed_pages {
                    let Some(tbl) = r.table_for_page(pgno).map(str::to_string) else {
                        continue;
                    };
                    if tbl.eq_ignore_ascii_case("dir2id") {
                        load_dir2id_from_reader(r, &mut self.hardlink_dirs);
                        continue;
                    }
                    if !(tbl.starts_with("image_hardlink_info_")
                        || tbl.starts_with("video_hardlink_info_")
                        || tbl.starts_with("file_hardlink_info_"))
                    {
                        continue;
                    }
                    let Some(schema) = r.schema(&tbl).cloned() else {
                        continue;
                    };
                    let Ok(rows) = r.read_leaf_page_rows(pgno, &schema) else {
                        continue;
                    };
                    let md5_col = schema.col_index("md5");
                    let fname_col = schema.col_index("file_name");
                    let d1_col = schema.col_index("dir1");
                    let d2_col = schema.col_index("dir2");
                    for row in rows {
                        let Some(md5) = row.get(md5_col).and_then(SqlValue::as_str) else {
                            continue;
                        };
                        let Some(fname) = row.get(fname_col).and_then(SqlValue::as_str) else {
                            continue;
                        };
                        let d1 = row
                            .get(d1_col)
                            .and_then(SqlValue::as_i64)
                            .and_then(|id| self.hardlink_dirs.get(&id));
                        let d2 = row
                            .get(d2_col)
                            .and_then(SqlValue::as_i64)
                            .and_then(|id| self.hardlink_dirs.get(&id));
                        let mut rel = self.wechat_dir.join("msg");
                        if tbl.starts_with("image_") {
                            rel = rel.join("attach");
                        } else if tbl.starts_with("video_") {
                            rel = rel.join("video");
                        } else {
                            rel = rel.join("file");
                        }
                        if let Some(s) = d1 {
                            rel = rel.join(s);
                        }
                        if let Some(s) = d2 {
                            rel = rel.join(s);
                        }
                        let key = md5.to_ascii_lowercase();
                        if tbl.starts_with("image_") {
                            new_entries.push((key.clone(), rel.join("Img").join(fname)));
                        }
                        new_entries.push((key, rel.join(fname)));
                    }
                }
            }
        }

        let mut touched_md5s: HashSet<String> = HashSet::new();
        let mut hist_paths: Vec<PathBuf> = Vec::new();
        for (key, path) in new_entries {
            if !self.hardlink_paths.contains_key(&key) {
                while self.hardlink_paths.len() >= MAX_HARDLINK_PATHS {
                    if let Some(evict) = self.hardlink_path_order.pop_front() {
                        self.hardlink_paths.remove(&evict);
                    } else {
                        break;
                    }
                }
                self.hardlink_path_order.push_back(key.clone());
            }
            let entry = self.hardlink_paths.entry(key.clone()).or_default();
            if !entry.contains(&path) {
                entry.push(path.clone());
                touched_md5s.insert(key);
            }
            hist_paths.push(path);
        }
        // Immediately wake any pending media items whose MD5 just appeared in hardlink.db-wal.
        if !touched_md5s.is_empty() {
            for pm in &mut self.pending_media {
                if let Some(ref md5) = pm.media_md5 {
                    if touched_md5s.contains(&md5.to_ascii_lowercase()) {
                        pm.next_probe_ms = 0;
                    }
                }
            }
        }
        // Also observe recently-written original media paths (filtered by mtime) so historical
        // videos/images downloaded on demand outside the 10m/30d windows are auto-upgraded.
        for path in hist_paths {
            self.observe_historical_media_path(path, now, true);
        }
    }

    fn cache_recent_voice(&mut self, svr_id: i64, bytes: Vec<u8>) -> bool {
        if self.recent_voices.contains_key(&svr_id) {
            return false;
        }
        while self.recent_voices.len() >= MAX_RECENT_VOICES {
            if let Some(evict_k) = self.recent_voice_order.pop_front() {
                self.recent_voices.remove(&evict_k);
            } else {
                break;
            }
        }
        self.recent_voices.insert(svr_id, bytes);
        self.recent_voice_order.push_back(svr_id);
        true
    }

    fn resolve_pending_voices(
        &mut self,
        newly_arrived_svrs: &[i64],
        now: i64,
        events: &mut Vec<RealtimeEvent>,
    ) {
        for &svr_id in newly_arrived_svrs {
            if let Some(pv) = self.pending_voices.remove(&svr_id) {
                if let Some(silk) = self.recent_voices.get(&svr_id) {
                    let sha = sha256_bytes(silk);
                    let len = silk.len();
                    let att = AttachmentInput {
                        slot: "main".into(),
                        role: "voice".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: None,
                        bytes: Some(len as u64),
                        mime: Some("audio/silk".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    };
                    events.push(RealtimeEvent {
                        kind: RealtimeEventKind::MediaUpgrade,
                        observed_ms: now,
                        shard: pv.shard,
                        record: build_media_upgrade_message(
                            pv.msg_key,
                            Some(pv.source_key),
                            pv.room_id,
                            Some(svr_id),
                            34,
                            0,
                            att,
                        ),
                        blobs: vec![RealtimeBlob {
                            sha256: sha,
                            bytes: len,
                            mime: Some("audio/silk".into()),
                            data: silk.clone(),
                        }],
                    });
                }
            }
        }
    }

    fn poll_media_shards(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        let names: Vec<String> = self.media_readers.keys().cloned().collect();
        let mut newly_arrived_svrs: Vec<i64> = Vec::new();

        for name in names {
            let mut extracted_voices: Vec<(i64, Vec<u8>)> = Vec::new();
            {
                let Some(r) = self.media_readers.get_mut(&name) else {
                    continue;
                };
                let Ok(commits) = r.poll_commits() else {
                    continue;
                };
                for commit in commits {
                    if r.apply_commit(&commit).is_err() {
                        continue;
                    }
                    let Some(schema) = r.schema("VoiceInfo").cloned() else {
                        continue;
                    };
                    let svr_col = schema.col_index("svr_id");
                    let data_col = schema.col_index("voice_data");

                    let mut candidate_rows = Vec::new();
                    let read_res: Result<()> = (|| {
                        if commit.checkpoint_reset && commit.changed_pages.is_empty() {
                            candidate_rows.extend(r.read_rightmost_leaf_rows("VoiceInfo")?);
                        } else {
                            for &pgno in &commit.changed_pages {
                                if r.table_for_page(pgno) == Some("VoiceInfo") {
                                    candidate_rows.extend(r.read_leaf_page_rows(pgno, &schema)?);
                                }
                            }
                        }
                        Ok(())
                    })();
                    if read_res.is_err() {
                        r.reset_poll();
                        break;
                    }

                    for row in candidate_rows {
                        let Some(svr_id) = row.get(svr_col).and_then(SqlValue::as_i64) else {
                            continue;
                        };
                        let Some(bytes) = row.get(data_col).and_then(SqlValue::as_bytes) else {
                            continue;
                        };
                        if svr_id <= 0 || bytes.is_empty() {
                            continue;
                        }
                        extracted_voices.push((svr_id, bytes.to_vec()));
                    }
                }
            }
            for (svr_id, bytes) in extracted_voices {
                if self.cache_recent_voice(svr_id, bytes) {
                    newly_arrived_svrs.push(svr_id);
                }
            }
        }

        self.resolve_pending_voices(&newly_arrived_svrs, now, events);
    }

    fn poll_message_shard(
        &mut self,
        shard_name: &str,
        now: i64,
        events: &mut Vec<RealtimeEvent>,
    ) -> Result<()> {
        let commits = {
            let Some(st) = self.msg_shards.get_mut(shard_name) else {
                return Ok(());
            };
            st.reader.poll_commits()?
        };

        for commit in commits {
            let mut batch_rows: Vec<(String, RawMsgRow)> = Vec::new();
            let is_biz;
            let id_to_name_snapshot;
            {
                let st = self.msg_shards.get_mut(shard_name).expect("shard exists");
                is_biz = st.is_biz;
                st.reader.apply_commit(&commit)?;

                // Refresh Name2Id if any sqlite_master page, Name2Id, or a checkpoint reset occurred.
                let name2id_touched = commit.checkpoint_reset
                    || commit
                        .changed_pages
                        .iter()
                        .any(|&p| {
                            st.reader.is_master_page(p)
                                || st.reader.table_for_page(p) == Some("Name2Id")
                        });
                if name2id_touched {
                    let id_to_name =
                        match load_name2id_from_reader(&mut st.reader, &mut self.md5_to_room) {
                            Ok(m) => m,
                            Err(err) => {
                                st.reader.reset_poll();
                                return Err(err);
                            }
                        };
                    st.id_to_name = Arc::new(id_to_name);
                }

                // Register any brand-new Msg_* tables created after startup.
                let new_tables: Vec<String> = st
                    .reader
                    .schemas()
                    .keys()
                    .filter(|k| k.starts_with("Msg_") && !st.tables.contains_key(*k))
                    .cloned()
                    .collect();
                for nt in new_tables {
                    st.tables.insert(nt, TableTrackState::default());
                }

                let read_res: Result<()> = (|| {
                    if commit.checkpoint_reset {
                        // After a WAL checkpoint, scan all rows > high_water_local_id (key-pruned
                        // B-tree range scan covering multi-page bursts) PLUS the rightmost leaf tail
                        // to catch any in-place recalls that landed right before checkpoint.
                        let table_entries: Vec<(String, i64)> = st
                            .tables
                            .iter()
                            .map(|(k, v)| (k.clone(), v.high_water_local_id))
                            .collect();
                        for (tbl, hw) in table_entries {
                            let Some(schema) = st.reader.schema(&tbl).cloned() else {
                                continue;
                            };
                            let mut seen_ids = HashSet::new();
                            for row in st.reader.read_rows_after_rowid(&tbl, hw)? {
                                if seen_ids.insert(row.rowid) {
                                    if let Some(parsed) = parse_msg_row(&row, &schema) {
                                        batch_rows.push((tbl.clone(), parsed));
                                    }
                                }
                            }
                            for row in st.reader.read_rightmost_leaf_rows(&tbl)? {
                                if seen_ids.insert(row.rowid) {
                                    if let Some(parsed) = parse_msg_row(&row, &schema) {
                                        batch_rows.push((tbl.clone(), parsed));
                                    }
                                }
                            }
                        }
                    } else {
                        let mut touched_leaf_pages: Vec<(String, u32)> = Vec::new();
                        for &pgno in &commit.changed_pages {
                            if let Some(tbl) = st.reader.table_for_page(pgno) {
                                if tbl.starts_with("Msg_") {
                                    touched_leaf_pages.push((tbl.to_string(), pgno));
                                }
                            }
                        }
                        for (tbl, pgno) in touched_leaf_pages {
                            let Some(schema) = st.reader.schema(&tbl).cloned() else {
                                continue;
                            };
                            for row in st.reader.read_leaf_page_rows(pgno, &schema)? {
                                if let Some(parsed) = parse_msg_row(&row, &schema) {
                                    batch_rows.push((tbl.clone(), parsed));
                                }
                            }
                        }
                    }
                    Ok(())
                })();
                if let Err(err) = read_res {
                    // Abort this commit BEFORE advancing `high_water_local_id` or `confirmed_cursor`
                    // and reset WAL poll state so the next tick retries cleanly.
                    st.reader.reset_poll();
                    return Err(err);
                }

                id_to_name_snapshot = Arc::clone(&st.id_to_name);
            }

            // Sort rows in chronological order within the commit.
            batch_rows.sort_by_key(|(_, p)| (p.sort_seq, p.local_id));

            for (tbl, parsed) in batch_rows {
                let fp = row_fingerprint(&parsed);
                let msg_type = parsed.msg_type();
                let emit_kind = {
                    let st = self.msg_shards.get_mut(shard_name).expect("shard exists");
                    let track = st.tables.entry(tbl.clone()).or_default();
                    let prev = track.fingerprints.get(&parsed.local_id).copied();
                    let is_new = parsed.local_id > track.high_water_local_id;
                    let is_changed = prev.is_some_and(|old| old != fp);
                    let is_untracked_recall = prev.is_none()
                        && !is_new
                        && matches!(msg_type, 10000 | 10002)
                        && extract_recall_newmsgid(&parsed.content_raw).is_some();

                    if !is_new && !is_changed && !is_untracked_recall {
                        continue;
                    }
                    if is_new {
                        track.high_water_local_id = parsed.local_id;
                    }
                    track.record_row_confirmation(&parsed);
                    if track.fingerprints.len() >= MAX_SEEN_FINGERPRINTS_PER_TABLE
                        && !track.fingerprints.contains_key(&parsed.local_id)
                    {
                        track.fingerprints.pop_first();
                    }
                    track.fingerprints.insert(parsed.local_id, fp);

                    if is_new {
                        RealtimeEventKind::Message
                    } else if matches!(msg_type, 10000 | 10002) {
                        RealtimeEventKind::Recall
                    } else {
                        RealtimeEventKind::MessageUpdate
                    }
                };

                self.emit_parsed_row(
                    shard_name,
                    &tbl,
                    is_biz,
                    &id_to_name_snapshot,
                    parsed,
                    emit_kind,
                    now,
                    events,
                )?;
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_parsed_row(
        &mut self,
        shard_name: &str,
        table: &str,
        is_biz: bool,
        id_to_name: &HashMap<i64, String>,
        row: RawMsgRow,
        mut kind: RealtimeEventKind,
        now: i64,
        events: &mut Vec<RealtimeEvent>,
    ) -> Result<()> {
        let room_id = resolve_room_id(table, &self.md5_to_room);
        let room_md5 = table
            .strip_prefix("Msg_")
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| md5_hex(&room_id));

        let msg_type = row.msg_type();
        let sub_type = row.sub_type();
        let real_sender_name = row
            .real_sender_id
            .and_then(|id| id_to_name.get(&id))
            .map(String::as_str);
        let source_key = format!(
            "{}:{shard_name}:{room_id}:{}",
            self.source_batch, row.local_id
        );
        let empty_emos = HashMap::new();
        let mut blobs_map: HashMap<String, Vec<u8>> = HashMap::new();
        let mut blob_mimes: HashMap<String, String> = HashMap::new();

        let self_wxid = self.wxid.clone();
        let normalized = normalize_wechat_message(
            NormalizeMessageInput {
                room_id: &room_id,
                self_wxid: &self_wxid,
                source_key,
                local_id: row.local_id,
                server_id: row.server_id,
                sort_seq: row.sort_seq,
                create_time: row.create_time,
                msg_type,
                sub_type,
                is_biz,
                content_raw: &row.content_raw,
                sender_hint: SenderHint::MacOs {
                    status: row.status,
                    real_sender_name,
                },
                emoticon_captions: &empty_emos,
                raw_source_tag: None,
            },
            |ctx, attachments| {
                // Voice (msg_type == 34): read directly from media_*.db-wal in-memory cache or queue pending.
                if msg_type == 34 && row.server_id > 0 {
                    if let Some(silk) = self.recent_voices.get(&row.server_id) {
                        let sha = sha256_bytes(silk);
                        let len = silk.len() as u64;
                        blobs_map.entry(sha.clone()).or_insert_with(|| silk.clone());
                        blob_mimes.insert(sha.clone(), "audio/silk".into());
                        attachments.push(AttachmentInput {
                            slot: "main".into(),
                            role: "voice".into(),
                            quality: "original".into(),
                            blob_sha256: Some(sha),
                            thumb_sha256: None,
                            bytes: Some(len),
                            mime: Some("audio/silk".into()),
                            filename: None,
                            duration_ms: None,
                            width: None,
                            height: None,
                        });
                    } else {
                        self.pending_voices.insert(
                            row.server_id,
                            PendingVoice {
                                msg_key: ctx.msg_key.to_string(),
                                source_key: ctx.source_key.to_string(),
                                room_id: room_id.clone(),
                                shard: shard_name.to_string(),
                                expires_ms: now + PENDING_VOICE_TTL_MS,
                            },
                        );
                    }
                }

                // Image / Video (msg_type == 3 | 43): targeted O(1) candidate probing (no recursive msg/ scan).
                if matches!(msg_type, 3 | 43) {
                    let role = if msg_type == 3 { "image" } else { "video" };
                    let media_md5 = row
                        .packed_info
                        .as_deref()
                        .and_then(|b| extract_media_md5_from_packed(b, msg_type))
                        .or_else(|| extract_xml_attr_md5(ctx.body_raw));

                    let mut resolved_att: Option<AttachmentInput> = None;
                    if let Some(ref md5) = media_md5 {
                        let candidates =
                            self.candidate_media_paths(&room_md5, row.create_time, role, md5);
                        let mut local_hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
                        local_hl.insert(md5.to_ascii_lowercase(), candidates);
                        let (att, track_upgrade) = resolve_media_attachment(
                            md5,
                            role,
                            &local_hl,
                            self.v2_key,
                            self.xor_tail,
                            &mut blobs_map,
                        );
                        if let (Some(sha), Some(mime)) = (&att.blob_sha256, &att.mime) {
                            blob_mimes.insert(sha.clone(), mime.clone());
                        }
                        if track_upgrade {
                            self.register_pending_media(PendingMedia {
                                msg_key: ctx.msg_key.to_string(),
                                source_key: ctx.source_key.to_string(),
                                room_id: room_id.clone(),
                                room_md5: room_md5.clone(),
                                local_id: row.local_id,
                                create_time: row.create_time,
                                shard: shard_name.to_string(),
                                role: role.to_string(),
                                media_md5: Some(md5.clone()),
                                filename: None,
                                current_quality: att.quality.clone(),
                                last_seen_path: None,
                                added_ms: now,
                                added_tick: self.poll_tick,
                                next_probe_ms: 0,
                                probe_count: 0,
                                expires_ms: now + PENDING_MEDIA_TTL_MS,
                            });
                        }
                        resolved_att = Some(att);
                    }

                    let needs_thumb = resolved_att
                        .as_ref()
                        .map(|a| a.blob_sha256.is_none())
                        .unwrap_or(true);
                    if needs_thumb {
                        if let Some((sha, len, bytes)) =
                            self.probe_cache_thumb(&room_md5, row.local_id, row.create_time)
                        {
                            blobs_map.entry(sha.clone()).or_insert(bytes);
                            blob_mimes.insert(sha.clone(), "image/jpeg".into());
                            resolved_att = Some(AttachmentInput {
                                slot: "main".into(),
                                role: role.into(),
                                quality: "thumb".into(),
                                blob_sha256: Some(sha.clone()),
                                thumb_sha256: Some(sha),
                                bytes: Some(len),
                                mime: Some("image/jpeg".into()),
                                filename: None,
                                duration_ms: None,
                                width: None,
                                height: None,
                            });
                        }
                    }
                    if let Some(att) = resolved_att {
                        attachments.push(att);
                    }
                }

                // Composite appmsg (type 49): file (6) and merged forward (19).
                if msg_type == 49 {
                    if sub_type == 6 {
                        if let Some(fname) = ctx.file_title {
                            if let Some((sha, len, bytes)) =
                                self.probe_chat_file(fname, row.create_time)
                            {
                                blobs_map.entry(sha.clone()).or_insert(bytes);
                                attachments.push(AttachmentInput {
                                    slot: "main".into(),
                                    role: "file".into(),
                                    quality: "original".into(),
                                    blob_sha256: Some(sha),
                                    thumb_sha256: None,
                                    bytes: Some(len),
                                    mime: None,
                                    filename: Some(fname.to_string()),
                                    duration_ms: None,
                                    width: None,
                                    height: None,
                                });
                            } else {
                                self.register_pending_media(PendingMedia {
                                    msg_key: ctx.msg_key.to_string(),
                                    source_key: ctx.source_key.to_string(),
                                    room_id: room_id.clone(),
                                    room_md5: room_md5.clone(),
                                    local_id: row.local_id,
                                    create_time: row.create_time,
                                    shard: shard_name.to_string(),
                                    role: "file".to_string(),
                                    media_md5: None,
                                    filename: Some(fname.to_string()),
                                    current_quality: "none".into(),
                                    last_seen_path: None,
                                    added_ms: now,
                                    added_tick: self.poll_tick,
                                    next_probe_ms: 0,
                                    probe_count: 0,
                                    expires_ms: now + PENDING_MEDIA_TTL_MS,
                                });
                            }
                        }
                    } else if sub_type == 19 {
                        let (rec_hl, rec_files) =
                            self.index_single_rec_dir(&room_md5, row.local_id, row.create_time);
                        stage_macos_forwarded_media(
                            ctx.body_raw,
                            &rec_hl,
                            &rec_files,
                            self.v2_key,
                            self.xor_tail,
                            &mut blobs_map,
                            attachments,
                        );
                    }
                }
                Ok(())
            },
        )?;

        if normalized.message.recalled || normalized.message.recall_target_server_id.is_some() {
            kind = RealtimeEventKind::Recall;
        }

        let blobs: Vec<RealtimeBlob> = blobs_map
            .into_iter()
            .map(|(sha, data)| RealtimeBlob {
                bytes: data.len(),
                mime: blob_mimes.get(&sha).cloned(),
                sha256: sha,
                data,
            })
            .collect();

        let is_live_row = self
            .replay_cutoff_ts
            .is_none_or(|cutoff| row.create_time >= cutoff);
        let group_rename_name =
            if is_live_row && matches!(msg_type, 10000 | 10002) && is_chatroom(&room_id) {
                crate::wechat::rich::extract_group_rename_name(&normalized.body_raw)
            } else {
                None
            };

        events.push(RealtimeEvent {
            kind,
            observed_ms: now,
            shard: shard_name.to_string(),
            record: IngestRecord::Message(normalized.message),
            blobs,
        });
        for art in normalized.articles {
            events.push(RealtimeEvent {
                kind: RealtimeEventKind::Article,
                observed_ms: now,
                shard: shard_name.to_string(),
                record: IngestRecord::Article(art),
                blobs: Vec::new(),
            });
        }

        if let Some(new_name) = group_rename_name {
            let entry = self.contact_names.entry(room_id.clone()).or_default();
            if entry.nickname.as_deref() != Some(new_name.as_str()) {
                entry.nickname = Some(new_name.clone());
                events.push(RealtimeEvent {
                    kind: RealtimeEventKind::ContactUpdate,
                    observed_ms: now,
                    shard: shard_name.to_string(),
                    record: IngestRecord::Contact(ContactInput {
                        handle: room_id,
                        kind: "group".into(),
                        nickname: Some(new_name),
                        ..Default::default()
                    }),
                    blobs: Vec::new(),
                });
            }
        }

        Ok(())
    }

    fn register_pending_media(&mut self, item: PendingMedia) {
        if let Some(existing) = self
            .pending_media
            .iter_mut()
            .find(|p| p.source_key == item.source_key && p.role == item.role)
        {
            existing.msg_key = item.msg_key;
            if media_quality_rank(&item.current_quality)
                > media_quality_rank(&existing.current_quality)
            {
                existing.current_quality = item.current_quality;
            }
            existing.expires_ms = existing.expires_ms.max(item.expires_ms);
            return;
        }
        self.pending_media.push(item);
    }

    fn poll_pending_media(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        let mut keep = Vec::with_capacity(self.pending_media.len());
        let pending = std::mem::take(&mut self.pending_media);

        for mut item in pending {
            if item.expires_ms <= now {
                continue;
            }
            let cur_rank = media_quality_rank(&item.current_quality);
            if cur_rank >= 2 {
                continue;
            }
            // Items registered earlier in this exact tick were already probed in emit_parsed_row;
            // keep next_probe_ms = 0 so the very next poll tick probes them immediately.
            if item.added_tick == self.poll_tick {
                keep.push(item);
                continue;
            }
            if now < item.next_probe_ms {
                keep.push(item);
                continue;
            }

            if item.role == "file" {
                let mut observed_new_stamp = false;
                if let Some(ref fname) = item.filename {
                    if let Some(path) =
                        find_chat_file_targeted(&self.wechat_dir, fname, item.create_time, now / 1000)
                    {
                        if let Some(stamp) = file_size_stamp(&path) {
                            if stamp.size > 0 && stamp.size <= MAX_REALTIME_FILE_BYTES {
                                // Require 2 consecutive matching (size, mtime) ticks so we never
                                // read a half-downloaded file.
                                if item.last_seen_path.as_ref() == Some(&(path.clone(), stamp)) {
                                    if let Ok(bytes) = fs::read(&path) {
                                        let sha = sha256_bytes(&bytes);
                                        let len = bytes.len();
                                        let att = AttachmentInput {
                                            slot: "main".into(),
                                            role: "file".into(),
                                            quality: "original".into(),
                                            blob_sha256: Some(sha.clone()),
                                            thumb_sha256: None,
                                            bytes: Some(len as u64),
                                            mime: None,
                                            filename: Some(fname.clone()),
                                            duration_ms: None,
                                            width: None,
                                            height: None,
                                        };
                                        events.push(RealtimeEvent {
                                            kind: RealtimeEventKind::MediaUpgrade,
                                            observed_ms: now,
                                            shard: item.shard.clone(),
                                            record: build_media_upgrade_message(
                                                item.msg_key.clone(),
                                                Some(item.source_key.clone()),
                                                item.room_id.clone(),
                                                None,
                                                49,
                                                6,
                                                att,
                                            ),
                                            blobs: vec![RealtimeBlob {
                                                sha256: sha,
                                                bytes: len,
                                                mime: None,
                                                data: bytes,
                                            }],
                                        });
                                        continue;
                                    }
                                } else {
                                    item.last_seen_path = Some((path, stamp));
                                    observed_new_stamp = true;
                                }
                            }
                        }
                    }
                }
                if observed_new_stamp {
                    // File just appeared/changed: probe promptly on next tick for stability confirmation.
                    item.next_probe_ms = 0;
                } else {
                    item.probe_count = item.probe_count.saturating_add(1);
                    item.next_probe_ms = now + next_media_backoff_ms(now, item.added_ms);
                }
                keep.push(item);
                continue;
            }

            let Some(ref md5) = item.media_md5 else {
                continue;
            };
            let candidates =
                self.candidate_media_paths(&item.room_md5, item.create_time, &item.role, md5);
            // Pre-check available quality via cheap stat() calls BEFORE reading/decrypting any
            // .dat file so waiting thumbnails never trigger a 250ms AES-128-ECB re-decrypt storm!
            let avail_rank = best_available_quality_for_role(&candidates, &item.role);

            let mut blobs_map: HashMap<String, Vec<u8>> = HashMap::new();
            let (mut att, still_pending) = if avail_rank > cur_rank {
                // For videos (.mp4), require size/mtime stability on the original mp4 candidate.
                if item.role == "video" && avail_rank >= 2 {
                    if let Some(mp4) = candidates.iter().find(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                    }) {
                        if let Some(stamp) = file_size_stamp(mp4) {
                            if item.last_seen_path.as_ref() != Some(&(mp4.clone(), stamp)) {
                                item.last_seen_path = Some((mp4.clone(), stamp));
                                item.next_probe_ms = 0;
                                keep.push(item);
                                continue;
                            }
                        }
                    }
                }
                let mut local_hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
                local_hl.insert(md5.to_ascii_lowercase(), candidates);
                resolve_media_attachment(
                    md5,
                    &item.role,
                    &local_hl,
                    self.v2_key,
                    self.xor_tail,
                    &mut blobs_map,
                )
            } else {
                (
                    AttachmentInput {
                        slot: "main".into(),
                        role: item.role.clone(),
                        quality: item.current_quality.clone(),
                        blob_sha256: None,
                        thumb_sha256: None,
                        bytes: None,
                        mime: None,
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    },
                    true,
                )
            };

            if att.blob_sha256.is_none() && cur_rank == 0 {
                if let Some((sha, len, bytes)) =
                    self.probe_cache_thumb(&item.room_md5, item.local_id, item.create_time)
                {
                    blobs_map.entry(sha.clone()).or_insert(bytes);
                    att = AttachmentInput {
                        slot: "main".into(),
                        role: item.role.clone(),
                        quality: "thumb".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: Some(sha),
                        bytes: Some(len),
                        mime: Some("image/jpeg".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    };
                }
            }

            if media_quality_rank(&att.quality) > cur_rank {
                item.current_quality = att.quality.clone();
                item.next_probe_ms = 0;
                item.probe_count = 0;
                let mime_hint = att.mime.clone();
                let blobs: Vec<RealtimeBlob> = blobs_map
                    .into_iter()
                    .map(|(sha, data)| RealtimeBlob {
                        bytes: data.len(),
                        mime: mime_hint.clone(),
                        sha256: sha,
                        data,
                    })
                    .collect();
                events.push(RealtimeEvent {
                    kind: RealtimeEventKind::MediaUpgrade,
                    observed_ms: now,
                    shard: item.shard.clone(),
                    record: build_media_upgrade_message(
                        item.msg_key.clone(),
                        Some(item.source_key.clone()),
                        item.room_id.clone(),
                        None,
                        if item.role == "image" { 3 } else { 43 },
                        0,
                        att,
                    ),
                    blobs,
                });
            } else {
                item.probe_count = item.probe_count.saturating_add(1);
                item.next_probe_ms = now + next_media_backoff_ms(now, item.added_ms);
            }

            if still_pending && media_quality_rank(&item.current_quality) < 2 {
                keep.push(item);
            }
        }

        self.pending_media = keep;
    }

    /// Build exact O(1) candidate paths for an image or video without scanning `msg/`.
    fn candidate_media_paths(
        &self,
        room_md5: &str,
        create_time: i64,
        role: &str,
        md5: &str,
    ) -> Vec<PathBuf> {
        let key = md5.to_ascii_lowercase();
        let extra = self
            .hardlink_paths
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        targeted_media_candidates(
            &self.wechat_dir,
            room_md5,
            create_time,
            now_ms() / 1000,
            role,
            md5,
            extra,
        )
    }

    fn probe_cache_thumb(
        &mut self,
        room_md5: &str,
        local_id: i64,
        create_time: i64,
    ) -> Option<(String, u64, Vec<u8>)> {
        let months = candidate_months(create_time, now_ms() / 1000);
        let prefix = format!("{local_id}_");
        for ym in &months {
            let dir = self
                .wechat_dir
                .join("cache")
                .join(ym)
                .join("Message")
                .join(room_md5)
                .join("Thumb");
            let Ok(md) = fs::metadata(&dir) else {
                continue;
            };
            let mtime_ns = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let needs_refresh = self
                .thumb_dir_cache
                .get(&dir)
                .is_none_or(|(cached_mt, _)| *cached_mt != mtime_ns);
            if needs_refresh {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut files = Vec::new();
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_file() {
                        files.push(p);
                    }
                }
                if self.thumb_dir_cache.len() >= MAX_THUMB_DIR_CACHE
                    && !self.thumb_dir_cache.contains_key(&dir)
                {
                    self.thumb_dir_cache.clear();
                }
                self.thumb_dir_cache.insert(dir.clone(), (mtime_ns, files));
            }
            if let Some((_, files)) = self.thumb_dir_cache.get(&dir) {
                for p in files {
                    let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if fname.starts_with(&prefix) {
                        if let Ok(raw) = fs::read(p) {
                            if raw.len() >= 16 {
                                let bytes = decode_dat(&raw, self.v2_key, self.xor_tail)
                                    .map(|(b, _)| b)
                                    .unwrap_or(raw);
                                let sha = sha256_bytes(&bytes);
                                let len = bytes.len() as u64;
                                return Some((sha, len, bytes));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn probe_chat_file(&self, filename: &str, create_time: i64) -> Option<(String, u64, Vec<u8>)> {
        let p = find_chat_file_targeted(&self.wechat_dir, filename, create_time, now_ms() / 1000)?;
        if !is_file_stable_for_ingest(&p) {
            return None;
        }
        let md = fs::metadata(&p).ok()?;
        if md.len() == 0 || md.len() > MAX_REALTIME_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(&p).ok()?;
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            && !is_complete_mp4(&bytes)
        {
            return None;
        }
        let sha = sha256_bytes(&bytes);
        let len = bytes.len() as u64;
        Some((sha, len, bytes))
    }

    fn index_single_rec_dir(
        &self,
        room_md5: &str,
        local_id: i64,
        create_time: i64,
    ) -> (HashMap<String, Vec<PathBuf>>, HashMap<String, PathBuf>) {
        let mut hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut files: HashMap<String, PathBuf> = HashMap::new();
        for ym in candidate_months(create_time, now_ms() / 1000) {
            let rec_dir = self
                .wechat_dir
                .join("msg/attach")
                .join(room_md5)
                .join(&ym)
                .join("Rec")
                .join(local_id.to_string());
            if !rec_dir.is_dir() {
                continue;
            }
            let mut stack = vec![rec_dir];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                            files.entry(fname.to_string()).or_insert_with(|| p.clone());
                            let stem = fname
                                .strip_suffix("_h.dat")
                                .or_else(|| fname.strip_suffix("_t.dat"))
                                .or_else(|| fname.strip_suffix("_b.dat"))
                                .or_else(|| fname.strip_suffix(".dat"))
                                .unwrap_or(fname)
                                .to_ascii_lowercase();
                            if !stem.is_empty() {
                                hl.entry(stem).or_default().push(p);
                            }
                        }
                    }
                }
            }
        }
        (hl, files)
    }
}

fn row_fingerprint(row: &RawMsgRow) -> RowFingerprint {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    row.content_raw.hash(&mut hasher);
    RowFingerprint {
        server_id: row.server_id,
        local_type: row.local_type,
        content_hash: hasher.finish(),
    }
}

fn parse_msg_row(row: &TableRow, schema: &TableSchema) -> Option<RawMsgRow> {
    let local_id = row
        .get(schema.col_index("local_id"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(row.rowid);
    let sort_seq = row
        .get(schema.col_index("sort_seq"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(local_id);
    let server_id = row
        .get(schema.col_index("server_id"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let local_type = row
        .get(schema.col_index("local_type"))
        .and_then(SqlValue::as_i64)?;
    let create_time = row
        .get(schema.col_index("create_time"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let wcdb_ct = row
        .get(schema.col_index("WCDB_CT_message_content"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let content_raw = match row.get(schema.col_index("message_content")) {
        Some(SqlValue::Text(s)) => s.clone(),
        Some(SqlValue::Blob(b)) => decode_content_bytes(b, wcdb_ct == 4).unwrap_or_default(),
        _ => String::new(),
    };
    let packed_info = match row.get(schema.col_index("packed_info_data")) {
        Some(SqlValue::Blob(b)) => Some(b.clone()),
        _ => None,
    };
    let status = row
        .get(schema.col_index("status"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let real_sender_id = row
        .get(schema.col_index("real_sender_id"))
        .and_then(SqlValue::as_i64);

    Some(RawMsgRow {
        local_id,
        sort_seq,
        server_id,
        local_type,
        create_time,
        content_raw,
        packed_info,
        status,
        real_sender_id,
    })
}

fn load_name2id_from_reader(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
) -> Result<HashMap<i64, String>> {
    let mut id_to_name = HashMap::new();
    let Some(schema) = reader.schema("Name2Id").cloned() else {
        return Ok(id_to_name);
    };
    let user_col = schema.col_index("user_name");
    for r in reader.read_table_rows("Name2Id")? {
        if let Some(u) = r.get(user_col).and_then(SqlValue::as_str) {
            if !u.is_empty() {
                md5_to_room.insert(md5_hex(u), u.to_string());
                id_to_name.insert(r.rowid, u.to_string());
            }
        }
    }
    Ok(id_to_name)
}

fn parse_contact_name_row(
    row: &TableRow,
    user_col: Option<usize>,
    alias_col: Option<usize>,
    remark_col: Option<usize>,
    nick_col: Option<usize>,
) -> Option<(String, ContactNameSnapshot)> {
    let username = row
        .get(user_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let alias_id = row
        .get(alias_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let remark = row
        .get(remark_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let nickname = row
        .get(nick_col)
        .and_then(SqlValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some((
        username,
        ContactNameSnapshot {
            alias_id,
            remark,
            nickname,
        },
    ))
}

fn load_contacts_from_reader(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
) {
    let Some(schema) = reader.schema("contact").cloned() else {
        return;
    };
    let user_col = schema.col_index("username");
    let alias_col = schema.col_index("alias");
    let remark_col = schema.col_index("remark");
    let nick_col = schema.col_index("nick_name");
    if let Ok(rows) = reader.read_table_rows("contact") {
        for r in rows {
            if let Some((u, snap)) =
                parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
            {
                md5_to_room.insert(md5_hex(&u), u.clone());
                contact_names.insert(u, snap);
            }
        }
    }
}

fn apply_contact_row_diff(
    username: String,
    snap: ContactNameSnapshot,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    md5_to_room.insert(md5_hex(&username), username.clone());
    match contact_names.get(&username) {
        Some(prev) if *prev == snap => return,
        None if snap.is_empty() => {
            contact_names.insert(username, snap);
            return;
        }
        _ => {}
    }
    contact_names.insert(username.clone(), snap.clone());
    if snap.is_empty() {
        return;
    }
    let kind = classify_contact_kind(&username).to_string();
    events.push(RealtimeEvent {
        kind: RealtimeEventKind::ContactUpdate,
        observed_ms: now,
        shard: "contact.db".into(),
        record: IngestRecord::Contact(ContactInput {
            handle: username,
            kind,
            alias_id: snap.alias_id,
            nickname: snap.nickname,
            remark: snap.remark,
            ..Default::default()
        }),
        blobs: Vec::new(),
    });
}

fn diff_contacts_from_reader(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    let Some(schema) = reader.schema("contact").cloned() else {
        return;
    };
    let user_col = schema.col_index("username");
    let alias_col = schema.col_index("alias");
    let remark_col = schema.col_index("remark");
    let nick_col = schema.col_index("nick_name");
    if let Ok(rows) = reader.read_table_rows("contact") {
        for r in rows {
            if let Some((u, snap)) =
                parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
            {
                apply_contact_row_diff(u, snap, md5_to_room, contact_names, now, events);
            }
        }
    }
}

fn diff_contacts_from_changed_pages(
    reader: &mut WalDbReader,
    changed_pages: &std::collections::BTreeSet<u32>,
    md5_to_room: &mut HashMap<String, String>,
    contact_names: &mut HashMap<String, ContactNameSnapshot>,
    now: i64,
    events: &mut Vec<RealtimeEvent>,
) {
    for &pgno in changed_pages {
        let Some(tbl) = reader.table_for_page(pgno).map(str::to_string) else {
            continue;
        };
        if !tbl.eq_ignore_ascii_case("contact") {
            continue;
        }
        let Some(schema) = reader.schema(&tbl).cloned() else {
            continue;
        };
        let user_col = schema.col_index("username");
        let alias_col = schema.col_index("alias");
        let remark_col = schema.col_index("remark");
        let nick_col = schema.col_index("nick_name");
        if let Ok(rows) = reader.read_leaf_page_rows(pgno, &schema) {
            for r in rows {
                if let Some((u, snap)) =
                    parse_contact_name_row(&r, user_col, alias_col, remark_col, nick_col)
                {
                    apply_contact_row_diff(u, snap, md5_to_room, contact_names, now, events);
                }
            }
        }
    }
}

fn load_md5_names_from_reader(
    reader: &mut WalDbReader,
    table: &str,
    col_name: &str,
    md5_to_room: &mut HashMap<String, String>,
) {
    let Some(schema) = reader.schema(table).cloned() else {
        return;
    };
    let col = schema.col_index(col_name);
    if let Ok(rows) = reader.read_table_rows(table) {
        for r in rows {
            if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                if !u.is_empty() {
                    md5_to_room.insert(md5_hex(u), u.to_string());
                }
            }
        }
    }
}

fn load_md5_names_from_changed_pages(
    reader: &mut WalDbReader,
    changed_pages: &std::collections::BTreeSet<u32>,
    allowed_tables: &[&str],
    col_name: &str,
    md5_to_room: &mut HashMap<String, String>,
) {
    for &pgno in changed_pages {
        let Some(tbl) = reader.table_for_page(pgno).map(str::to_string) else {
            continue;
        };
        if !allowed_tables
            .iter()
            .any(|t| t.eq_ignore_ascii_case(&tbl))
        {
            continue;
        }
        let Some(schema) = reader.schema(&tbl).cloned() else {
            continue;
        };
        let col = schema.col_index(col_name);
        if let Ok(rows) = reader.read_leaf_page_rows(pgno, &schema) {
            for r in rows {
                if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                    if !u.is_empty() {
                        md5_to_room.insert(md5_hex(u), u.to_string());
                    }
                }
            }
        }
    }
}

fn load_dir2id_from_reader(reader: &mut WalDbReader, dirs: &mut HashMap<i64, String>) {
    let Some(schema) = reader.schema("dir2id").cloned() else {
        return;
    };
    let col = schema.col_index("username");
    if let Ok(rows) = reader.read_table_rows("dir2id") {
        for r in rows {
            if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                dirs.insert(r.rowid, u.to_string());
            }
        }
    }
}

fn file_name_string(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn file_size_stamp(p: &Path) -> Option<FileSizeStamp> {
    let md = fs::metadata(p).ok()?;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileSizeStamp {
        size: md.len(),
        mtime_ns,
    })
}

/// Classify a path under `wechat_dir/msg/video/` or `wechat_dir/msg/attach/**/Img/` as an
/// original (non-thumbnail) video or image file, returning `(role, lowercase_stem)`.
fn classify_historical_media_path(wechat_dir: &Path, path: &Path) -> Option<(&'static str, String)> {
    let fname = path.file_name()?.to_str()?;
    let lower = fname.to_ascii_lowercase();
    if lower.starts_with('.') {
        return None;
    }

    let video_dir = wechat_dir.join("msg/video");
    if path.starts_with(&video_dir) {
        let stem = lower
            .strip_suffix("_raw.mp4")
            .or_else(|| lower.strip_suffix(".mp4"))?;
        if stem.is_empty() {
            return None;
        }
        return Some(("video", stem.to_string()));
    }

    let attach_dir = wechat_dir.join("msg/attach");
    if path.starts_with(&attach_dir) {
        if lower.ends_with("_t.dat") || lower.ends_with("_b.dat") {
            return None;
        }
        let in_img_dir = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("Img"));
        if !in_img_dir {
            return None;
        }
        let stem = lower
            .strip_suffix("_h.dat")
            .or_else(|| lower.strip_suffix(".dat"))?;
        if stem.is_empty() {
            return None;
        }
        return Some(("image", stem.to_string()));
    }

    None
}

fn sibling_thumb_paths(orig_path: &Path, role: &str, stem: &str) -> Vec<PathBuf> {
    let Some(dir) = orig_path.parent() else {
        return Vec::new();
    };
    if role == "video" {
        vec![
            dir.join(format!("{stem}_thumb.jpg")),
            dir.join(format!("{stem}.jpg")),
        ]
    } else {
        vec![
            dir.join(format!("{stem}_t.dat")),
            dir.join(format!("{stem}_b.dat")),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wechat::normalize::unix_ts_to_yyyy_mm;
    use rusqlite::Connection;
    use wx_store::{db::ArchiveDb, objects};

    #[test]
    fn realtime_collector_captures_text_recall_voice_and_image_upgrade() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let wx_dir = tmp.path().join("wx");
        let msg_dir = wx_dir.join("db_storage/message");
        let contact_dir = wx_dir.join("db_storage/contact");
        fs::create_dir_all(&msg_dir)?;
        fs::create_dir_all(&contact_dir)?;

        let room = "wxid_friend_rt";
        let room_md5 = md5_hex(room);
        let msg_tbl = format!("Msg_{room_md5}");

        let contact_conn = Connection::open(contact_dir.join("contact.db"))?;
        contact_conn.execute_batch(
            "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL;
             CREATE TABLE contact(username TEXT PRIMARY KEY, nick_name TEXT);
             INSERT INTO contact VALUES ('wxid_friend_rt', '小王');",
        )?;

        let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
        msg_conn.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
             CREATE TABLE \"{msg_tbl}\"(
               local_id INTEGER PRIMARY KEY,
               sort_seq INTEGER,
               server_id INTEGER,
               local_type INTEGER,
               create_time INTEGER,
               message_content TEXT,
               packed_info_data BLOB,
               status INTEGER,
               WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1000, 1, 1700000000, 'old baseline', NULL, 3, 0, 2);"
        ))?;

        let media_conn = Connection::open(msg_dir.join("media_0.db"))?;
        media_conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE VoiceInfo(chat_name_id INTEGER, svr_id INTEGER, voice_data BLOB);",
        )?;

        let mut rt = RealtimeCollector::open(
            RealtimeOptions {
                wechat_dir: wx_dir.clone(),
                wxid: "wxid_me".into(),
                source_batch: Some("rt1".into()),
                replay_since_ts: None,
            },
            [0u8; 32],
        )?;
        assert_eq!(rt.message_shard_count(), 1);
        assert_eq!(rt.media_shard_count(), 1);
        assert!(rt.poll_once()?.is_empty(), "baseline should emit nothing");

        // 1. Insert text message AND recall it in-place BEFORE the next poll!
        let ts = 1_765_000_000i64; // 2025-12
        msg_conn.execute(
            &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 2001, 1, ?1, '秒撤的秘密消息', NULL, 3, 0, 2)"),
            [ts],
        )?;
        msg_conn.execute(
            &format!(
                "UPDATE \"{msg_tbl}\" SET local_type = 10002, message_content = '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>2001</newmsgid><replacemsg><![CDATA[\"小王\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>' WHERE local_id = 2"
            ),
            [],
        )?;

        // 2. Insert a voice message (SILK arrives slightly later in media_0.db-wal) + an image message
        //    (thumbnail first, HD original later).
        let img_md5 = "0123456789abcdef0123456789abcdef";
        msg_conn.execute(
            &format!("INSERT INTO \"{msg_tbl}\" VALUES (3, 30, 2002, 34, ?1, '<msg><voicemsg/></msg>', NULL, 3, 0, 2)"),
            [ts + 1],
        )?;
        msg_conn.execute(
            &format!(
                "INSERT INTO \"{msg_tbl}\" VALUES (4, 40, 2003, 3, ?1, '<msg><img md5=\"{img_md5}\"/></msg>', NULL, 3, 0, 2)"
            ),
            [ts + 2],
        )?;

        let evs1 = rt.poll_once()?;
        // Expect: (1) original text for 2001, (2) in-place recall for 2001, (3) voice msg 2002, (4) image msg 2003
        assert_eq!(evs1.len(), 4);
        assert_eq!(evs1[0].kind, RealtimeEventKind::Message);
        assert_eq!(evs1[1].kind, RealtimeEventKind::Recall);
        assert_eq!(rt.pending_voice_count(), 1);
        assert_eq!(rt.pending_media_count(), 1);

        // Verify ingesting evs1 into ArchiveDb preserves original pre-recall text!
        let archive_tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(archive_tmp.path(), "personal")?;
        for ev in &evs1 {
            for b in &ev.blobs {
                let _ = objects::put_bytes(db.paths(), &b.data)?;
            }
            db.ingest_batch(std::slice::from_ref(&ev.record))?;
        }
        let (saved_text, saved_recalled): (String, i64) = db.conn().query_row(
            "SELECT text, recalled FROM messages WHERE msg_key = 'srv:wxid_friend_rt:2001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(saved_text, "秒撤的秘密消息");
        assert_eq!(saved_recalled, 1);

        // 3. Voice SILK lands in media_0.db-wal AND image _t.dat thumbnail lands on disk.
        let silk_bytes = b"\x02#!SILK_V3_realtime_audio_payload".to_vec();
        media_conn.execute("INSERT INTO VoiceInfo VALUES (2, 2002, ?1)", [&silk_bytes])?;

        let ym = unix_ts_to_yyyy_mm(ts + 2);
        let img_dir = wx_dir
            .join("msg/attach")
            .join(&room_md5)
            .join(&ym)
            .join("Img");
        fs::create_dir_all(&img_dir)?;
        let mut thumb_png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([20, 40, 60, 255])).write_to(
            &mut std::io::Cursor::new(&mut thumb_png),
            image::ImageFormat::Png,
        )?;
        // Plain XOR-encoded .dat thumbnail (key = 0x5A)
        let xor_thumb: Vec<u8> = thumb_png.iter().map(|b| b ^ 0x5A).collect();
        fs::write(img_dir.join(format!("{img_md5}_t.dat")), &xor_thumb)?;

        let evs2 = rt.poll_once()?;
        assert_eq!(
            evs2.len(),
            2,
            "must emit voice upgrade + image thumb upgrade"
        );
        assert!(evs2
            .iter()
            .all(|e| e.kind == RealtimeEventKind::MediaUpgrade));
        assert_eq!(rt.pending_voice_count(), 0);
        assert_eq!(rt.pending_media_count(), 1, "still waiting for HD original");

        // 4. HD original _h.dat lands on disk -> upgrades thumb -> original and clears pending queue!
        let mut hd_png = Vec::new();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 100, 50, 255])).write_to(
            &mut std::io::Cursor::new(&mut hd_png),
            image::ImageFormat::Png,
        )?;
        let xor_hd: Vec<u8> = hd_png.iter().map(|b| b ^ 0x5A).collect();
        fs::write(img_dir.join(format!("{img_md5}_h.dat")), &xor_hd)?;

        let evs3 = rt.poll_once()?;
        assert_eq!(evs3.len(), 1);
        assert_eq!(evs3[0].kind, RealtimeEventKind::MediaUpgrade);
        assert_eq!(evs3[0].blobs.len(), 2, "original + thumb blobs");
        assert_eq!(rt.pending_media_count(), 0);

        for ev in evs2.iter().chain(evs3.iter()) {
            for b in &ev.blobs {
                let _ = objects::put_bytes(db.paths(), &b.data)?;
            }
            db.ingest_batch(std::slice::from_ref(&ev.record))?;
        }
        let voice_q: String = db.conn().query_row(
            "SELECT a.quality FROM message_attachments a JOIN messages m ON m.id = a.message_id WHERE m.msg_key = 'srv:wxid_friend_rt:2002'",
            [],
            |r| r.get(0),
        )?;
        let img_q: String = db.conn().query_row(
            "SELECT a.quality FROM message_attachments a JOIN messages m ON m.id = a.message_id WHERE m.msg_key = 'srv:wxid_friend_rt:2003'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(voice_q, "original");
        assert_eq!(img_q, "original");
        Ok(())
    }

    #[test]
    fn realtime_collector_captures_hardlink_wal_image_and_delayed_chat_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let wx_dir = tmp.path().join("wx");
        let msg_dir = wx_dir.join("db_storage/message");
        let hl_dir = wx_dir.join("db_storage/hardlink");
        fs::create_dir_all(&msg_dir)?;
        fs::create_dir_all(&hl_dir)?;

        let room = "wxid_hl_peer";
        let room_md5 = md5_hex(room);
        let msg_tbl = format!("Msg_{room_md5}");

        let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
        msg_conn.execute_batch(&format!(
            "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, '{room}', 1);
             CREATE TABLE \"{msg_tbl}\"(
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );"
        ))?;

        let hl_conn = Connection::open(hl_dir.join("hardlink.db"))?;
        hl_conn.execute_batch(
            "PRAGMA page_size = 4096; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE dir2id(username TEXT);
             INSERT INTO dir2id(rowid, username) VALUES (1, 'legacy_room_dir');
             INSERT INTO dir2id(rowid, username) VALUES (2, '2024-01');
             CREATE TABLE image_hardlink_info_v4(md5 TEXT, file_name TEXT, dir1 INTEGER, dir2 INTEGER);",
        )?;

        let mut rt = RealtimeCollector::open(
            RealtimeOptions {
                wechat_dir: wx_dir.clone(),
                wxid: "wxid_me".into(),
                source_batch: Some("rt2".into()),
                replay_since_ts: None,
            },
            [0u8; 32],
        )?;

        // Image lives in an older deduplicated hardlink directory (not current YYYY-MM)!
        let dedup_md5 = "fedcba9876543210fedcba9876543210";
        let legacy_img_dir = wx_dir.join("msg/attach/legacy_room_dir/2024-01/Img");
        fs::create_dir_all(&legacy_img_dir)?;
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([9, 88, 177, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        fs::write(legacy_img_dir.join(format!("{dedup_md5}.dat")), &png)?;
        hl_conn.execute(
            "INSERT INTO image_hardlink_info_v4 VALUES (?1, ?2, 1, 2)",
            rusqlite::params![dedup_md5, format!("{dedup_md5}.dat")],
        )?;

        let ts = 1_765_000_100i64;
        let file_local_type: i64 = (6i64 << 32) | 49i64;
        msg_conn.execute(
            &format!("INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 3001, 3, ?1, '<msg><img md5=\"{dedup_md5}\"/></msg>', NULL, 3, 0, 1)"),
            [ts],
        )?;
        msg_conn.execute(
            &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 3002, ?1, ?2, '<msg><appmsg><title>合同.pdf</title></appmsg></msg>', NULL, 3, 0, 1)"),
            rusqlite::params![file_local_type, ts + 1],
        )?;

        let evs1 = rt.poll_once()?;
        assert_eq!(evs1.len(), 2);
        // Deduplicated hardlink image resolved immediately on first poll via hardlink.db-wal!
        assert_eq!(evs1[0].blobs.len(), 1);
        // Chat file not yet downloaded -> queued as pending.
        assert_eq!(evs1[1].blobs.len(), 0);
        assert_eq!(rt.pending_media_count(), 1);

        // Chat file lands on disk -> requires 2 stable ticks to avoid reading partial download.
        let ym = unix_ts_to_yyyy_mm(ts + 1);
        let file_dir = wx_dir.join("msg/file").join(&ym);
        fs::create_dir_all(&file_dir)?;
        fs::write(file_dir.join("合同.pdf"), b"%PDF-1.7\nrealtime contract\n")?;

        assert!(
            rt.poll_once()?.is_empty(),
            "first observation records size/mtime"
        );
        let evs2 = rt.poll_once()?;
        assert_eq!(evs2.len(), 1);
        assert_eq!(evs2[0].kind, RealtimeEventKind::MediaUpgrade);
        assert_eq!(evs2[0].blobs.len(), 1);
        assert_eq!(evs2[0].blobs[0].data, b"%PDF-1.7\nrealtime contract\n");
        assert_eq!(rt.pending_media_count(), 0);
        Ok(())
    }

    #[test]
    fn realtime_collector_syncs_group_name_changes_via_contact_wal_and_sysmsg() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let wx_dir = tmp.path().join("wx");
        let msg_dir = wx_dir.join("db_storage/message");
        let contact_dir = wx_dir.join("db_storage/contact");
        fs::create_dir_all(&msg_dir)?;
        fs::create_dir_all(&contact_dir)?;

        let room = "999888777@chatroom";
        let room_md5 = md5_hex(room);
        let msg_tbl = format!("Msg_{room_md5}");

        let contact_conn = Connection::open(contact_dir.join("contact.db"))?;
        contact_conn.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE contact(username TEXT PRIMARY KEY, alias TEXT, remark TEXT, nick_name TEXT);
             INSERT INTO contact VALUES ('wxid_other', '', '', 'Unchanged Friend');
             INSERT INTO contact VALUES ('{room}', '', '', '');"
        ))?;

        let msg_conn = Connection::open(msg_dir.join("message_0.db"))?;
        msg_conn.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
             CREATE TABLE \"{msg_tbl}\"(
               local_id INTEGER PRIMARY KEY,
               sort_seq INTEGER,
               server_id INTEGER,
               local_type INTEGER,
               create_time INTEGER,
               message_content TEXT,
               packed_info_data BLOB,
               status INTEGER,
               WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1000, 1, 1700000000, 'baseline', NULL, 3, 0, 2);"
        ))?;

        let mut rt = RealtimeCollector::open(
            RealtimeOptions {
                wechat_dir: wx_dir.clone(),
                wxid: "wxid_me".into(),
                source_batch: Some("rt_rename".into()),
                replay_since_ts: None,
            },
            [0u8; 32],
        )?;
        assert!(rt.poll_once()?.is_empty(), "baseline should emit nothing");

        // 1. Live rename sysmsg arrives in message_0.db-wal BEFORE contact.db updates!
        let rename_xml = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$"修改群名为“$remark$”]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_alice]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[已结算]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        msg_conn.execute(
            &format!("INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 2001, 10002, 1765000100, ?1, NULL, 3, 0, 2)"),
            [rename_xml],
        )?;

        let evs1 = rt.poll_once()?;
        assert_eq!(evs1.len(), 2, "expected message + ContactUpdate");
        assert_eq!(evs1[0].kind, RealtimeEventKind::Message);
        match &evs1[0].record {
            IngestRecord::Message(m) => {
                assert_eq!(m.text, "\"Alice\"修改群名为“已结算”");
            }
            other => panic!("expected Message, got {other:?}"),
        }
        assert_eq!(evs1[1].kind, RealtimeEventKind::ContactUpdate);
        match &evs1[1].record {
            IngestRecord::Contact(c) => {
                assert_eq!(c.handle, room);
                assert_eq!(c.kind, "group");
                assert_eq!(c.nickname.as_deref(), Some("已结算"));
            }
            other => panic!("expected Contact, got {other:?}"),
        }

        // 2. When contact.db-wal commits the SAME name, no duplicate ContactUpdate is emitted
        //    (and unchanged neighbor 'wxid_other' on the same leaf page is NOT emitted).
        contact_conn.execute(
            "UPDATE contact SET nick_name = '已结算' WHERE username = ?1",
            [room],
        )?;
        assert!(
            rt.poll_once()?.is_empty(),
            "matching contact.db commit should not emit duplicate"
        );

        // 3. Subsequent rename in contact.db-wal (e.g., another rename or user remark edit)
        //    emits exactly ONE ContactUpdate and updates ArchiveDb room title!
        contact_conn.execute(
            "UPDATE contact SET nick_name = '已归档' WHERE username = ?1",
            [room],
        )?;
        let evs2 = rt.poll_once()?;
        assert_eq!(evs2.len(), 1);
        assert_eq!(evs2[0].kind, RealtimeEventKind::ContactUpdate);

        let archive_tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(archive_tmp.path(), "personal")?;
        for ev in evs1.iter().chain(evs2.iter()) {
            db.ingest_batch(std::slice::from_ref(&ev.record))?;
        }
        let rooms = db.list_rooms(10)?;
        let r = rooms.iter().find(|r| r.room_id == room).expect("room exists");
        assert_eq!(r.title, "已归档");
        Ok(())
    }

    #[test]
    fn realtime_collector_preserves_cursors_and_recovers_after_transient_page_read_error(
    ) -> Result<()> {
        use crate::wechat::crypto::{create_reserved_sqlite_db, encrypt_page, PAGE_SIZE};

        let tmp = tempfile::tempdir()?;
        let wx_dir = tmp.path().join("wx");
        let msg_dir = wx_dir.join("db_storage/message");
        fs::create_dir_all(&msg_dir)?;

        let room = "wxid_friend_tear";
        let room_md5 = md5_hex(room);
        let msg_tbl = format!("Msg_{room_md5}");

        let plain_base = tmp.path().join("plain_base.db");
        {
            let c = create_reserved_sqlite_db(&plain_base)?;
            c.execute_batch(&format!(
                "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
                 INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
                 INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, '{room}', 1);
                 CREATE TABLE \"{msg_tbl}\"(
                   local_id INTEGER PRIMARY KEY,
                   sort_seq INTEGER,
                   server_id INTEGER,
                   local_type INTEGER,
                   create_time INTEGER,
                   message_content TEXT,
                   packed_info_data BLOB,
                   status INTEGER,
                   WCDB_CT_message_content INTEGER,
                   real_sender_id INTEGER
                 );
                 INSERT INTO \"{msg_tbl}\" VALUES (1, 10, 1001, 1, 1700000001, 'seed', NULL, 3, 0, 2);"
            ))?;
        }

        let big_body = "M".repeat(5_000);
        let plain_after = tmp.path().join("plain_after.db");
        fs::copy(&plain_base, &plain_after)?;
        {
            let c = Connection::open(&plain_after)?;
            c.execute(
                &format!(
                    "INSERT INTO \"{msg_tbl}\" VALUES (2, 20, 1002, 1, 1700000002, ?1, NULL, 3, 0, 2)"
                ),
                rusqlite::params![big_body],
            )?;
            c.execute(
                &format!(
                    "INSERT INTO \"{msg_tbl}\" VALUES (3, 30, 1003, 1, 1700000003, 'after-overflow', NULL, 3, 0, 2)"
                ),
                [],
            )?;
        }

        let raw_key = [0x55u8; 32];
        let salt = [0x99u8; 16];
        let iv = [0x77u8; 16];
        let mut kc = DerivedKeyCache::default();
        let (enc_key, mac_key) = kc.get_or_derive(&raw_key, &salt);

        let encrypt_all = |plain: &[u8]| -> Result<Vec<u8>> {
            let mut out = Vec::with_capacity(plain.len());
            for (pno, page) in plain.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
                out.extend_from_slice(&encrypt_page(
                    &enc_key, &mac_key, &salt, &iv, pno as u32, page,
                )?);
            }
            Ok(out)
        };

        let enc_base = encrypt_all(&fs::read(&plain_base)?)?;
        let enc_after = encrypt_all(&fs::read(&plain_after)?)?;
        assert!(
            enc_after.len() > enc_base.len(),
            "overflow row must allocate additional pages"
        );

        let db_path = msg_dir.join("message_0.db");
        fs::write(&db_path, &enc_base)?;

        let mut rt = RealtimeCollector::open(
            RealtimeOptions {
                wechat_dir: wx_dir.clone(),
                wxid: "wxid_me".into(),
                source_batch: Some("rt_tear".into()),
                replay_since_ts: None,
            },
            raw_key,
        )?;
        assert_eq!(
            rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
            1
        );

        // Simulate a concurrent checkpoint landing with a transiently torn encrypted overflow page
        // for row 2 while the leaf page containing rows 1, 2, 3 is otherwise intact.
        let total_pages = enc_after.len() / PAGE_SIZE;
        let mut torn_after = enc_after.clone();
        torn_after[(total_pages - 1) * PAGE_SIZE + 64] ^= 0xFF;
        fs::write(&db_path, &torn_after)?;

        let err = rt.poll_once();
        assert!(
            err.is_err(),
            "poll_once must propagate transient overflow page-read error instead of advancing cursors"
        );
        assert_eq!(
            rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
            1,
            "high_water_local_id must not advance on page-read failure"
        );
        assert!(
            rt.snapshot_confirmed_cursors().is_empty(),
            "confirmed_cursor must not advance on page-read failure"
        );

        // Heal the torn page and retry: both the overflow message (row 2) and row 3 must recover.
        fs::write(&db_path, &enc_after)?;
        let recovered = rt.poll_once()?;
        assert_eq!(recovered.len(), 2);
        let texts: Vec<&str> = recovered
            .iter()
            .filter_map(|e| match &e.record {
                IngestRecord::Message(m) => Some(m.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec![big_body.as_str(), "after-overflow"]);
        assert_eq!(
            rt.msg_shards["message_0.db"].tables[&msg_tbl].high_water_local_id,
            3
        );
        Ok(())
    }
}
