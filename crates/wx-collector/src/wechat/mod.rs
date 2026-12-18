//! macOS WeChat 4.2.1 collector: memory-first spool with disk spillover (`state.json` +
//! transient `outbox/` + `staged/`), read-only `doctor`, standalone `collect`, and
//! HTTPS/2 backend `sync` / `watch`.
pub mod crypto;
pub mod extract;
pub mod ios;
pub mod keychain;
pub mod media;
pub mod normalize;
pub mod realtime;
pub use wx_protocol::rich;
pub mod sns;
pub mod spool;
pub mod wal_btree;

use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use fs4::FileExt;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use wx_protocol::now_ms;
#[cfg(feature = "local-store")]
use wx_store::{db::ArchiveDb, objects, search};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardStamp {
    pub db_mtime: u64,
    #[serde(default)]
    pub db_mtime_ns: u32,
    pub db_size: u64,
    pub wal_mtime: u64,
    #[serde(default)]
    pub wal_mtime_ns: u32,
    pub wal_size: u64,
    #[serde(default)]
    pub wal_salt: Option<[u8; 8]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCursor {
    pub last_sort_seq: i64,
    pub last_local_id: i64,
    #[serde(default)]
    pub max_local_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpgrade {
    pub msg_key: String,
    pub source_key: String,
    pub room_id: String,
    pub slot: String,
    pub role: String,
    pub media_md5: String,
    #[serde(default = "default_none_q")]
    pub current_quality: String,
    pub expires_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_time: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_paths: Vec<PathBuf>,
}

fn default_none_q() -> String {
    "none".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectorState {
    pub source_batch: String,
    #[serde(default)]
    pub shard_stamps: BTreeMap<String, ShardStamp>,
    #[serde(default)]
    pub cursors: BTreeMap<String, TableCursor>,
    #[serde(default)]
    pub pending_upgrades: Vec<PendingUpgrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_xor_tail: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sns_last_tid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sns_last_notif_local_id: Option<i64>,
}

impl Default for CollectorState {
    fn default() -> Self {
        Self {
            source_batch: format!("b{}", &Uuid::new_v4().to_string()[..8]),
            shard_stamps: BTreeMap::new(),
            cursors: BTreeMap::new(),
            pending_upgrades: Vec::new(),
            cached_xor_tail: None,
            sns_last_tid: None,
            sns_last_notif_local_id: None,
        }
    }
}

#[derive(Serialize)]
struct CompactCoreState<'a> {
    source_batch: &'a str,
    shard_stamps: &'a BTreeMap<String, ShardStamp>,
    cursors: &'a BTreeMap<String, TableCursor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached_xor_tail: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sns_last_tid: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sns_last_notif_local_id: Option<i64>,
}

impl CollectorState {
    pub fn pending_upgrades_path(state_path: &Path) -> PathBuf {
        state_path.with_file_name("pending_upgrades.json")
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut state = if path.exists() {
            let raw = fs::read_to_string(path)?;
            serde_json::from_str(&raw)?
        } else {
            Self::default()
        };
        let pu_path = Self::pending_upgrades_path(path);
        if pu_path.exists() {
            let raw = fs::read_to_string(&pu_path)?;
            state.pending_upgrades = serde_json::from_str(&raw)?;
        }
        Ok(state)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_if_dirty(path, None, false)
    }

    /// Persist `state.json` (compact, ~45 KiB without `pending_upgrades`) and sibling
    /// `pending_upgrades.json` (compact) independently, writing ONLY the file(s) that changed.
    pub fn save_if_dirty(
        &self,
        path: &Path,
        prev: Option<&CollectorState>,
        state_existed: bool,
    ) -> Result<()> {
        let parent = path.parent().unwrap_or(Path::new("."));
        let pu_path = Self::pending_upgrades_path(path);
        let pu_existed = pu_path.exists();
        let needs_split_migration = !pu_existed && !self.pending_upgrades.is_empty();

        let core_changed = !state_existed
            || needs_split_migration
            || prev.is_none_or(|p| {
                p.source_batch != self.source_batch
                    || p.shard_stamps != self.shard_stamps
                    || p.cursors != self.cursors
                    || p.cached_xor_tail != self.cached_xor_tail
                    || p.sns_last_tid != self.sns_last_tid
                    || p.sns_last_notif_local_id != self.sns_last_notif_local_id
            });
        let pu_changed = needs_split_migration
            || prev.is_none_or(|p| p.pending_upgrades != self.pending_upgrades);

        if !core_changed && !pu_changed {
            return Ok(());
        }
        fs::create_dir_all(parent)?;

        // `state.json` and `pending_upgrades.json` are idempotent local checkpoints (server
        // ingest is strictly idempotent). Atomic rename via NamedTempFile::persist without
        // F_FULLFSYNC (`sync_all`) avoids unnecessary SSD flush barriers on every checkpoint.
        if pu_changed {
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(&serde_json::to_vec(&self.pending_upgrades)?)?;
            tmp.flush()?;
            tmp.persist(&pu_path)?;
        }
        if core_changed {
            let core = CompactCoreState {
                source_batch: &self.source_batch,
                shard_stamps: &self.shard_stamps,
                cursors: &self.cursors,
                cached_xor_tail: self.cached_xor_tail,
                sns_last_tid: self.sns_last_tid.as_deref(),
                sns_last_notif_local_id: self.sns_last_notif_local_id,
            };
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(&serde_json::to_vec(&core)?)?;
            tmp.flush()?;
            tmp.persist(path)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub wechat_dir: String,
    pub shards_found: usize,
    pub shards_decrypted: usize,
    pub v2_key_detected: bool,
    pub xor_tail_key: Option<u8>,
    pub errors: Vec<String>,
}

/// Read-only diagnostic checking key validity, shard decryption, and media key detection.
pub fn doctor(wechat_dir: &Path, wxid: &str, raw_key: &[u8; 32]) -> Result<DoctorReport> {
    let mut cache = crypto::DerivedKeyCache::default();
    doctor_with_key_cache(wechat_dir, wxid, raw_key, &mut cache)
}

/// Same as [`doctor`], reusing a caller-owned warm [`crypto::DerivedKeyCache`].
pub fn doctor_with_key_cache(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    cache: &mut crypto::DerivedKeyCache,
) -> Result<DoctorReport> {
    let db_storage = wechat_dir.join("db_storage");
    ensure!(
        db_storage.is_dir(),
        "db_storage not found under {}",
        wechat_dir.display()
    );
    let mut shards = extract::find_matching_dbs(&db_storage.join("message"), "message_")?;
    shards.extend(extract::find_matching_dbs(
        &db_storage.join("message"),
        "biz_message_",
    )?);
    let contact = db_storage.join("contact/contact.db");
    if contact.exists() {
        shards.push(contact);
    }

    let mut decrypted = 0usize;
    let mut errors = Vec::new();
    for s in &shards {
        // Read-only SQLCipher VFS verifies SQLCipher key, page-0 HMAC, SQLite header,
        // committed WAL frames, and sqlite_master with ZERO temp disk writes.
        match crypto::open_decrypted_db_ro(s, raw_key, cache) {
            Ok(conn) => {
                let table_count: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if table_count == 0 {
                    errors.push(format!("{}: sqlite_master returned 0 tables", s.display()));
                } else {
                    decrypted += 1;
                }
            }
            Err(e) => errors.push(format!("{}: {e}", s.display())),
        }
    }

    Ok(DoctorReport {
        wechat_dir: wechat_dir.display().to_string(),
        shards_found: shards.len(),
        shards_decrypted: decrypted,
        v2_key_detected: media::discover_v2_aes_key(wechat_dir, wxid).is_some(),
        xor_tail_key: media::detect_xor_tail_key(&wechat_dir.join("msg/attach")),
        errors,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct CollectReport {
    pub records_extracted: usize,
    pub blobs_staged: usize,
    pub shards_scanned: usize,
    pub shards_skipped: usize,
    pub batch_file: Option<String>,
}

/// Write extracted blobs and records into the plain-file disk spool (`staged/` + `outbox/`).
fn write_extracted_to_disk_spool(
    spool_dir: &Path,
    extracted: &extract::ExtractOutput,
) -> Result<(usize, Option<String>)> {
    let outbox_dir = spool_dir.join("outbox");
    let staged_dir = spool_dir.join("staged");
    fs::create_dir_all(&outbox_dir)?;
    fs::create_dir_all(&staged_dir)?;

    let mut blobs_staged = 0usize;
    for (sha, bytes) in &extracted.staged_blobs {
        let shard = staged_dir.join(&sha[..2]);
        fs::create_dir_all(&shard)?;
        let dst = shard.join(sha);
        if !dst.exists() {
            let mut tmp = tempfile::NamedTempFile::new_in(&shard)?;
            tmp.write_all(bytes)?;
            match tmp.persist_noclobber(&dst) {
                Ok(_) => {}
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(e.error)
                        .with_context(|| format!("failed to stage blob {}", dst.display()));
                }
            }
            blobs_staged += 1;
        }
    }

    let batch_file = if !extracted.records.is_empty() {
        let batch_path = outbox_dir.join(format!(
            "batch-{}-{}-sync-{}.jsonl",
            now_ms(),
            std::process::id(),
            &Uuid::new_v4().to_string()[..8],
        ));
        let mut tmp = tempfile::NamedTempFile::new_in(&outbox_dir)?;
        {
            let mut writer = std::io::BufWriter::new(&mut tmp);
            for rec in &extracted.records {
                serde_json::to_writer(&mut writer, rec)?;
                writeln!(writer)?;
            }
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&batch_path)
            .map_err(|e| e.error)
            .with_context(|| format!("failed to persist outbox batch {}", batch_path.display()))?;
        Some(batch_path.display().to_string())
    } else {
        None
    };

    Ok((blobs_staged, batch_file))
}

/// Standalone single-Mac collect: extract directly into local `archive.db` + `objects/`.
#[cfg(feature = "local-store")]
pub fn collect_standalone(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state_path: &Path,
    db: &mut ArchiveDb,
    since_ts: Option<i64>,
) -> Result<CollectReport> {
    let state_existed = state_path.exists();
    let mut state = CollectorState::load(state_path)?;
    let prev_state = state.clone();
    let extracted = extract::extract_incremental(wechat_dir, wxid, raw_key, &mut state, since_ts)?;
    for bytes in extracted.staged_blobs.values() {
        let _ = objects::put_bytes(db.paths(), bytes)?;
    }
    let count = extracted.records.len();
    if count > 0 {
        db.ingest_batch(&extracted.records)?;
        search::sync_dirty(db)?;
    }
    state.save_if_dirty(state_path, Some(&prev_state), state_existed)?;
    Ok(CollectReport {
        records_extracted: count,
        blobs_staged: extracted.staged_blobs.len(),
        shards_scanned: extracted.shards_scanned,
        shards_skipped: extracted.shards_skipped,
        batch_file: None,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub collected: CollectReport,
    pub batches_delivered: usize,
}

/// Mac -> Linux incremental sync over HTTPS/2 with zero-disk-write online delivery:
/// 1. Drains any prior disk-spilled `outbox/*.jsonl` batches first (strict chronological order).
/// 2. Extracts changed shards strictly in RAM via read-only `wx-sqlcipher-vfs` (`open_decrypted_db_ro`).
/// 3. Always delivers `(staged_blobs, records)` directly over HTTPS (`HttpSyncTransport`, which
///    deduplicates via `/api/sync/blobs/missing`, streams large blobs via resumable chunked
///    uploads, and inlines small missing blobs into `ingest-stream` with zero local `staged/` or
///    `outbox/` writes). Spills to durable local disk spool ONLY on offline / network failure.
#[allow(clippy::too_many_arguments)]
pub fn sync_to_remote(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    spool_dir: &Path,
    server_url: &str,
    sync_token: &str,
    since_ts: Option<i64>,
) -> Result<SyncReport> {
    let mut key_cache = crypto::DerivedKeyCache::default();
    sync_to_remote_with_key_cache(
        wechat_dir,
        wxid,
        raw_key,
        spool_dir,
        server_url,
        sync_token,
        since_ts,
        &mut key_cache,
    )
}

/// Same as [`sync_to_remote`], reusing a caller-provided warm [`crypto::DerivedKeyCache`]
/// so PBKDF2-HMAC-SHA512 keys are never re-derived.
#[allow(clippy::too_many_arguments)]
pub fn sync_to_remote_with_key_cache(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    spool_dir: &Path,
    server_url: &str,
    sync_token: &str,
    since_ts: Option<i64>,
    key_cache: &mut crypto::DerivedKeyCache,
) -> Result<SyncReport> {
    let mut transport = spool::HttpSyncTransport::new(server_url, sync_token)?;
    sync_to_remote_with_transport(
        wechat_dir,
        wxid,
        raw_key,
        spool_dir,
        &mut transport,
        since_ts,
        key_cache,
        None,
    )
}

/// Same as [`sync_to_remote_with_key_cache`], reusing an already-pooled [`spool::HttpSyncTransport`]
/// (e.g. from the long-lived `watch` process) and optionally advancing gap-free `state.json` cursors
/// already delivered by the realtime watcher so steady-state catch-up skips redundant work.
#[allow(clippy::too_many_arguments)]
pub fn sync_to_remote_with_transport(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    spool_dir: &Path,
    transport: &mut spool::HttpSyncTransport,
    since_ts: Option<i64>,
    key_cache: &mut crypto::DerivedKeyCache,
    realtime_cursors: Option<&HashMap<String, (i64, TableCursor)>>,
) -> Result<SyncReport> {
    use spool::SpoolTransport as _;

    fs::create_dir_all(spool_dir)?;

    // Drain any previously spilled disk batches first to preserve chronological ordering.
    // (`deliver_disk_spool` uses a dedicated non-blocking `deliver.lock`, never `collect.lock`.)
    let delivered = transport.deliver_disk_spool(spool_dir)?;

    let state_path = spool_dir.join("state.json");
    let (state_existed, prev_state, state, extracted) = {
        let _lock = lock_spool(spool_dir)?;
        let state_existed = state_path.exists();
        let mut state = CollectorState::load(&state_path)?;
        let prev_state = state.clone();

        if since_ts.is_none() {
            if let Some(rt_cursors) = realtime_cursors {
                apply_realtime_cursors(&mut state, rt_cursors);
            }
        }

        let extracted = extract::extract_incremental_with_key_cache(
            wechat_dir, wxid, raw_key, &mut state, since_ts, key_cache,
        )?;
        if extracted.records.is_empty() {
            state.save_if_dirty(&state_path, Some(&prev_state), state_existed)?;
            return Ok(SyncReport {
                collected: CollectReport {
                    records_extracted: 0,
                    blobs_staged: 0,
                    shards_scanned: extracted.shards_scanned,
                    shards_skipped: extracted.shards_skipped,
                    batch_file: None,
                },
                batches_delivered: delivered,
            });
        }
        (state_existed, prev_state, state, extracted)
    };
    let records_extracted = extracted.records.len();

    // Online path: always deliver directly from RAM over HTTPS/2 without holding `collect.lock`
    // (deduplicating blobs via `/api/sync/blobs/missing` and chunked-uploading any missing >16 MiB
    // blobs directly from RAM). Only spill to local disk spool if remote delivery fails.
    let mut records_json = Vec::with_capacity(extracted.records.len());
    for rec in &extracted.records {
        records_json.push(serde_json::to_vec(rec)?);
    }
    let save_state = |updated: &CollectorState| -> Result<()> {
        let _lock = lock_spool(spool_dir)?;
        let now_existed = state_path.exists();
        if now_existed {
            let mut on_disk = CollectorState::load(&state_path)?;
            if on_disk != prev_state {
                let on_disk_before = on_disk.clone();
                merge_collector_state_monotonic(&mut on_disk, updated);
                return on_disk.save_if_dirty(&state_path, Some(&on_disk_before), true);
            }
        }
        updated.save_if_dirty(&state_path, Some(&prev_state), state_existed || now_existed)
    };

    match transport.deliver_memory_batch_raw(&extracted.staged_blobs, &records_json) {
        Ok(()) => {
            save_state(&state)?;
            Ok(SyncReport {
                collected: CollectReport {
                    records_extracted,
                    blobs_staged: extracted.staged_blobs.len(),
                    shards_scanned: extracted.shards_scanned,
                    shards_skipped: extracted.shards_skipped,
                    batch_file: None,
                },
                batches_delivered: delivered + 1,
            })
        }
        Err(http_err) => {
            // Offline / transient network error: spill durably to disk spool so nothing is lost.
            let _ = write_extracted_to_disk_spool(spool_dir, &extracted)?;
            save_state(&state)?;
            Err(http_err.context(
                "HTTPS sync failed; persisted batch to local disk spool for retry",
            ))
        }
    }
}

fn merge_collector_state_monotonic(on_disk: &mut CollectorState, updated: &CollectorState) {
    for (k, v) in &updated.shard_stamps {
        on_disk.shard_stamps.insert(k.clone(), v.clone());
    }
    for (k, cur) in &updated.cursors {
        let entry = on_disk.cursors.entry(k.clone()).or_default();
        if (cur.last_sort_seq, cur.last_local_id) > (entry.last_sort_seq, entry.last_local_id) {
            entry.last_sort_seq = cur.last_sort_seq;
            entry.last_local_id = cur.last_local_id;
        }
        if cur.max_local_id > entry.max_local_id {
            entry.max_local_id = cur.max_local_id;
        }
    }
    if updated.cached_xor_tail.is_some() {
        on_disk.cached_xor_tail = updated.cached_xor_tail;
    }
    if let Some(ref tid) = updated.sns_last_tid {
        if on_disk
            .sns_last_tid
            .as_deref()
            .is_none_or(|cur| tid.as_str() > cur)
        {
            on_disk.sns_last_tid = Some(tid.clone());
        }
    }
    if let Some(lid) = updated.sns_last_notif_local_id {
        if on_disk
            .sns_last_notif_local_id
            .is_none_or(|cur| lid > cur)
        {
            on_disk.sns_last_notif_local_id = Some(lid);
        }
    }
    if on_disk.pending_upgrades != updated.pending_upgrades {
        let mut seen: std::collections::HashSet<(String, String)> = updated
            .pending_upgrades
            .iter()
            .map(|u| (u.msg_key.clone(), u.slot.clone()))
            .collect();
        let mut merged = updated.pending_upgrades.clone();
        for u in &on_disk.pending_upgrades {
            if seen.insert((u.msg_key.clone(), u.slot.clone())) {
                merged.push(u.clone());
            }
        }
        on_disk.pending_upgrades = merged;
    }
}

/// Advance `state.cursors` using confirmed realtime cursors ONLY when `state.json` is already
/// caught up to the watcher's startup high-water mark (`existing.max_local_id >= startup_hw`),
/// guaranteeing zero skipped offline messages while avoiding redundant re-extraction in steady state.
pub(crate) fn apply_realtime_cursors(
    state: &mut CollectorState,
    realtime_cursors: &HashMap<String, (i64, TableCursor)>,
) {
    for (cursor_key, (startup_hw, rt_cur)) in realtime_cursors {
        if let Some(existing) = state.cursors.get_mut(cursor_key) {
            if existing.max_local_id >= *startup_hw {
                if (rt_cur.last_sort_seq, rt_cur.last_local_id)
                    > (existing.last_sort_seq, existing.last_local_id)
                {
                    existing.last_sort_seq = rt_cur.last_sort_seq;
                    existing.last_local_id = rt_cur.last_local_id;
                }
                if rt_cur.max_local_id > existing.max_local_id {
                    existing.max_local_id = rt_cur.max_local_id;
                }
            }
        }
    }
}

pub(crate) fn lock_spool(spool_dir: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(spool_dir.join("collect.lock"))?;
    f.lock_exclusive()
        .context("another wx-db wechat sync/collect is already running")?;
    Ok(f)
}

/// Non-blocking exclusive lock dedicated to draining disk-spilled `outbox/` batches.
/// Kept separate from `collect.lock` and never acquired by `spill_to_disk` so shutdown
/// spills can never deadlock behind an in-flight HTTPS upload.
pub(crate) fn try_lock_deliver(spool_dir: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(spool_dir.join("deliver.lock"))?;
    f.try_lock_exclusive()
        .context("another wx-db disk spool delivery is already in progress")?;
    Ok(f)
}

pub(crate) fn dir_has_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_file() || (p.is_dir() && dir_has_files(&p)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod sync_validation_tests {
    use super::*;

    #[test]
    fn validates_http_and_https_server_urls() {
        assert!(spool::validate_server_url("").is_err());
        assert!(spool::validate_server_url("ssh://archive.local").is_err());
        assert!(spool::validate_server_url("ftp://archive.local").is_err());
        assert_eq!(
            spool::validate_server_url("https://wx.example.com/").unwrap(),
            "https://wx.example.com"
        );
        assert_eq!(
            spool::validate_server_url("http://127.0.0.1:8787").unwrap(),
            "http://127.0.0.1:8787"
        );
    }

    #[test]
    fn split_collector_state_avoids_rewriting_pending_upgrades_when_only_stamps_change() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let state_path = dir.path().join("state.json");
        let pu_path = CollectorState::pending_upgrades_path(&state_path);

        let mut st = CollectorState::default();
        st.shard_stamps.insert(
            "message_0.db".into(),
            ShardStamp {
                db_mtime: 100,
                db_size: 4096,
                ..Default::default()
            },
        );
        st.pending_upgrades.push(PendingUpgrade {
            msg_key: "srv:r1:1".into(),
            source_key: "b1:message_0.db:r1:1".into(),
            room_id: "r1".into(),
            slot: "main".into(),
            role: "image".into(),
            media_md5: "deadbeef".into(),
            current_quality: "none".into(),
            expires_ms: 9_999_999,
            server_id: None,
            filename: None,
            create_time: None,
            candidate_paths: Vec::new(),
        });
        st.save_if_dirty(&state_path, None, false)?;
        assert!(pu_path.exists());
        assert!(
            !fs::read_to_string(&state_path)?.contains("deadbeef"),
            "state.json must stay compact without inline pending_upgrades"
        );

        let pu_meta_before = fs::metadata(&pu_path)?;
        let prev = st.clone();
        // Mutate ONLY shard_stamps; pending_upgrades is unchanged -> must NOT rewrite pending_upgrades.json.
        st.shard_stamps.get_mut("message_0.db").unwrap().db_mtime = 200;
        st.save_if_dirty(&state_path, Some(&prev), true)?;
        let pu_meta_after = fs::metadata(&pu_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                pu_meta_before.ino(),
                pu_meta_after.ino(),
                "unchanged pending_upgrades.json must not be rewritten on stamp-only updates"
            );
        }

        let reloaded = CollectorState::load(&state_path)?;
        assert_eq!(reloaded, st);
        Ok(())
    }

    #[test]
    fn apply_realtime_cursors_advances_only_when_provably_gap_free() {
        let mut st = CollectorState::default();
        // 1. Steady-state table: state.json caught up to startup_hw=200 -> advances cleanly to 250.
        st.cursors.insert(
            "message_0.db:Msg_steady".into(),
            TableCursor {
                last_sort_seq: 2000,
                last_local_id: 200,
                max_local_id: 200,
            },
        );
        // 2. Offline-gap table: state.json is at 100 while watch started at 200 -> MUST NOT advance!
        st.cursors.insert(
            "message_0.db:Msg_gap".into(),
            TableCursor {
                last_sort_seq: 1000,
                last_local_id: 100,
                max_local_id: 100,
            },
        );

        let mut rt = HashMap::new();
        rt.insert(
            "message_0.db:Msg_steady".into(),
            (
                200,
                TableCursor {
                    last_sort_seq: 2500,
                    last_local_id: 250,
                    max_local_id: 250,
                },
            ),
        );
        rt.insert(
            "message_0.db:Msg_gap".into(),
            (
                200,
                TableCursor {
                    last_sort_seq: 2100,
                    last_local_id: 210,
                    max_local_id: 210,
                },
            ),
        );
        // 3. Uninitialized table (absent from state.json) -> MUST NOT be inserted!
        rt.insert(
            "message_0.db:Msg_new".into(),
            (
                0,
                TableCursor {
                    last_sort_seq: 100,
                    last_local_id: 5,
                    max_local_id: 5,
                },
            ),
        );

        apply_realtime_cursors(&mut st, &rt);

        assert_eq!(st.cursors["message_0.db:Msg_steady"].max_local_id, 250);
        assert_eq!(st.cursors["message_0.db:Msg_steady"].last_sort_seq, 2500);
        assert_eq!(
            st.cursors["message_0.db:Msg_gap"].max_local_id, 100,
            "must never skip offline gap between state.json and watch startup"
        );
        assert!(
            !st.cursors.contains_key("message_0.db:Msg_new"),
            "must not synthesize cursor for table never backfilled by sync"
        );
    }
}
