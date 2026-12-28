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

mod contacts;
mod media;
#[cfg(test)]
mod tests;
pub mod watch;

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{ensure, Result};
use serde::Serialize;
use uuid::Uuid;

use wx_protocol::{now_ms, sha256_bytes, AttachmentInput, ContactInput, IngestRecord};

use crate::wechat::{
    crypto::DerivedKeyCache,
    extract::{find_matching_dbs, resolve_media_attachment, stage_macos_forwarded_media},
    media::{detect_xor_tail_key, discover_v2_aes_key},
    normalize::{
        decode_content_bytes, extract_media_md5_from_packed, extract_recall_newmsgid,
        extract_xml_attr_md5, is_chatroom, md5_hex, normalize_wechat_message, resolve_room_id,
        NormalizeMessageInput, RawMsgRow, SenderHint,
    },
    wal_btree::{SqlValue, TableRow, TableSchema, WalDbReader},
    TableCursor,
};

use contacts::{load_contacts_from_reader, load_md5_names_from_reader, ContactNameSnapshot};
pub(crate) use media::{
    classify_historical_media_path, compute_sibling_thumb_shas_with_keys, is_hd_image_path,
    is_upgrade_applicable,
};
use media::{
    load_dir2id_from_reader, FileSizeStamp, HistoricalMediaCandidate, PendingMedia,
};

pub use media::ReadyHistoricalUpgrade;
pub use watch::{
    open_watch_session, run_watch, run_watch_session, run_watch_with_control, WatchConfig,
    WatchControlCommand, WatchControlHandle, WatchEventSink, WatchSession, WatchStatus,
};

const PENDING_MEDIA_TTL_MS: i64 = 10 * 60 * 1000;
const PENDING_VOICE_TTL_MS: i64 = 5 * 60 * 1000;
const MAX_SEEN_FINGERPRINTS_PER_TABLE: usize = 2048;
const SHARD_DISCOVERY_INTERVAL_MS: i64 = 30_000;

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

fn file_name_string(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}
