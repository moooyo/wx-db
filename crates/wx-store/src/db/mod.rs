//! Authoritative SQLite `archive.db`, single global `write.lock`, monotonic upserts,
//! snapshot export, persistent maintenance job state, and true deletion (`purge`).
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs4::FileExt;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::objects;

pub const SCHEMA_VERSION: i64 = 1;

/// Default minimum blob size (10 KiB) eligible for automatic chat-image OCR and coverage metrics.
pub const DEFAULT_OCR_MIN_BYTES: i64 = 10_240;
/// Minimum thumbnail blob size (1 KiB) eligible for cross-message same-image original reuse and
/// HD secondary upgrades. WeChat generates ~883-byte uniform blank JPEG thumbnails for some cropped
/// or solid-color screenshots that collide across unrelated images.
pub const MIN_REUSE_THUMB_BYTES: i64 = 1_024;
const EXTENSIONS_VERSION: i64 = 16;
const STALE_INCOMING_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Convert Unix seconds to proleptic Gregorian `(year, month, day)` in UTC without invoking
/// SQLite `strftime` per row (matches `strftime('%Y-%m-%d', ts, 'unixepoch')`).
pub fn civil_from_unix_secs(unix_secs: i64) -> (i32, u32, u32) {
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

mod maintenance;
mod queries;
mod schema;
mod types;
mod upserts;
#[cfg(test)]
mod tests;

pub use types::*;
pub use upserts::{is_group_room_id, parse_message_meta_rich};
use schema::{
    ensure_extensions, EMOTICON_FETCH_STATE_SCHEMA, INDEX_APPEND_SCHEMA, INDEX_REBUILD_SCHEMA,
    SCHEMA,
};
use upserts::*;

pub use wx_protocol::wire::now_ms;

/// Canonical directory layout for a single-account archive root.
#[derive(Debug, Clone)]
pub struct ArchivePaths {
    root: PathBuf,
}

impl ArchivePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("archive.db")
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub fn incoming_dir(&self) -> PathBuf {
        self.root.join("incoming")
    }

    pub fn views_dir(&self) -> PathBuf {
        self.root.join("views")
    }

    pub fn tantivy_link(&self) -> PathBuf {
        self.views_dir().join("tantivy")
    }

    pub fn vector_dir(&self) -> PathBuf {
        self.views_dir().join("vector")
    }

    pub fn vector_lock_path(&self) -> PathBuf {
        self.views_dir().join("vector.lock")
    }

    pub fn derivatives_dir(&self) -> PathBuf {
        self.views_dir().join("derivatives")
    }

    pub fn local_state_path(&self) -> PathBuf {
        self.root.join("local_state.json")
    }

    pub fn write_lock_path(&self) -> PathBuf {
        self.root.join("write.lock")
    }
}

/// Snapshot of purged and blocklisted blob digests for fast O(1) sync filtering.
#[derive(Debug, Clone, Default)]
pub struct BlockedBlobFilter {
    blocklist_hashes: HashSet<String>,
    purged_shas: HashSet<String>,
}

impl BlockedBlobFilter {
    pub fn is_blocked(&self, sha256: &str) -> bool {
        if self.purged_shas.contains(sha256) {
            return true;
        }
        !self.blocklist_hashes.is_empty()
            && self
                .blocklist_hashes
                .contains(&objects::sha256_bytes(sha256.as_bytes()))
    }
}

/// Host-local operational state (never backed up; recreated cleanly on a new machine).
/// Kept tiny (<1 KiB); per-blob enrichment attempts live in SQLite `enrich_attempts`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalState {
    #[serde(default)]
    pub last_verify_ms: Option<i64>,
    #[serde(default)]
    pub last_backup_ms: Option<i64>,
    #[serde(default)]
    pub last_ingest_ms: Option<i64>,
    #[serde(default)]
    pub corrupt_blobs: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveMeta {
    pub archive_uid: String,
    pub account: String,
    pub schema_ver: i64,
    pub created_ms: i64,
}

/// Lock-free streaming snapshot handle prepared on an open read-write `ArchiveDb`.
///
/// Dropping this handle releases the WAL read pin (if pinned) or deletes the disk-backed fallback
/// backup file.
pub struct SnapshotStreamHandle {
    pub path: PathBuf,
    pub bytes: u64,
    pub corrupt_blobs: BTreeSet<String>,
    pin_conn: Option<Connection>,
    cleanup_path: Option<PathBuf>,
}

impl Drop for SnapshotStreamHandle {
    fn drop(&mut self) {
        if let Some(conn) = self.pin_conn.take() {
            let _ = conn.execute_batch("COMMIT;");
            drop(conn);
        }
        if let Some(p) = self.cleanup_path.take() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// Handle to `archive.db`. Read-write instances hold the single global `write.lock`.
pub struct ArchiveDb {
    paths: ArchivePaths,
    conn: Connection,
    meta: ArchiveMeta,
    _lock: Option<File>,
}

impl ArchiveDb {
    /// Initialize a brand-new archive root. Refuses to overwrite an existing `archive.db`.
    pub fn init(root: &Path, account: &str) -> Result<Self> {
        ensure!(!account.trim().is_empty(), "account name must not be empty");
        let paths = ArchivePaths::new(root);
        ensure!(
            !paths.db_path().exists(),
            "archive already exists at {}",
            paths.db_path().display()
        );
        fs::create_dir_all(paths.objects_dir())?;
        fs::create_dir_all(paths.incoming_dir())?;
        fs::create_dir_all(paths.derivatives_dir())?;

        let lock = acquire_write_lock(&paths)?;
        let conn = Connection::open(paths.db_path())?;
        configure_conn(&conn, false)?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(INDEX_APPEND_SCHEMA)?;
        conn.execute_batch(INDEX_REBUILD_SCHEMA)?;
        conn.execute_batch(EMOTICON_FETCH_STATE_SCHEMA)?;
        conn.pragma_update(None, "user_version", EXTENSIONS_VERSION)?;

        let meta = ArchiveMeta {
            archive_uid: Uuid::new_v4().to_string(),
            account: account.trim().to_string(),
            schema_ver: SCHEMA_VERSION,
            created_ms: now_ms(),
        };
        conn.execute(
            "INSERT INTO meta (singleton, archive_uid, account, schema_ver, created_ms)
             VALUES (1, ?1, ?2, ?3, ?4)",
            params![
                meta.archive_uid,
                meta.account,
                meta.schema_ver,
                meta.created_ms
            ],
        )?;

        let db = Self {
            paths,
            conn,
            meta,
            _lock: Some(lock),
        };
        db.save_local_state(&LocalState::default())?;
        Ok(db)
    }

    /// Open an existing archive read-write under the single global `write.lock`.
    pub fn open(root: &Path) -> Result<Self> {
        let paths = ArchivePaths::new(root);
        ensure!(
            paths.db_path().exists(),
            "archive not found at {} (run `wx-db init` first)",
            paths.db_path().display()
        );
        let lock = acquire_write_lock(&paths)?;
        let mut conn = Connection::open(paths.db_path())?;
        configure_conn(&conn, false)?;
        let meta = load_meta(&conn)?;
        ensure!(
            meta.schema_ver == SCHEMA_VERSION,
            "unsupported archive.db schema_ver {} (expected {})",
            meta.schema_ver,
            SCHEMA_VERSION
        );
        ensure_extensions(&mut conn)?;
        Ok(Self {
            paths,
            conn,
            meta,
            _lock: Some(lock),
        })
    }

    /// Open an existing archive strictly read-only without acquiring `write.lock`.
    pub fn open_readonly(root: &Path) -> Result<Self> {
        let paths = ArchivePaths::new(root);
        ensure!(
            paths.db_path().exists(),
            "archive not found at {}",
            paths.db_path().display()
        );
        let conn = Connection::open_with_flags(
            paths.db_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        configure_conn(&conn, true)?;
        let meta = load_meta(&conn)?;
        ensure!(
            meta.schema_ver == SCHEMA_VERSION,
            "unsupported archive.db schema_ver {} (expected {})",
            meta.schema_ver,
            SCHEMA_VERSION
        );
        Ok(Self {
            paths,
            conn,
            meta,
            _lock: None,
        })
    }

    pub fn paths(&self) -> &ArchivePaths {
        &self.paths
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn meta(&self) -> &ArchiveMeta {
        &self.meta
    }

    /// Return SQLite's `PRAGMA data_version`, which increments whenever any other connection
    /// (including external CLI processes) commits a write transaction to `archive.db`.
    pub fn data_version(&self) -> Result<i64> {
        self.conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .map_err(Into::into)
    }

    /// Load a single message's archival raw JSON, transparently decoding zstd bytes from cold
    /// `message_raw` when present or falling back to legacy inline `messages.raw_json`.
    pub fn load_message_raw_json(&self, message_id: i64) -> Result<Option<String>> {
        let row: Option<(String, Option<Vec<u8>>)> = self
            .conn
            .query_row(
                "SELECT m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(legacy, zstd_blob)| resolve_raw_json(legacy, zstd_blob.as_deref())))
    }

    /// Load all archival raw JSON payloads for messages of a given `msg_type` (e.g. `47` stickers).
    pub fn load_raw_json_by_msg_type(&self, msg_type: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.raw_json, mr.raw_zstd
             FROM messages m
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE m.msg_type = ?1",
        )?;
        let rows = stmt
            .query_map([msg_type], |r| {
                let legacy: String = r.get(0)?;
                let zstd_blob: Option<Vec<u8>> = r.get(1)?;
                Ok(resolve_raw_json(legacy, zstd_blob.as_deref()))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Resolve the archive owner's real WeChat handle (e.g. `wxid_...`).
    /// `meta.account` often stores a logical archive label such as `"personal"`,
    /// so prefer the first outgoing non-group message's `sender` and fall back to `meta.account`.
    pub fn self_wxid(&self) -> Option<String> {
        if let Ok(sender) = self.conn.query_row(
            "SELECT sender FROM messages
             WHERE outgoing = 1
               AND length(sender) > 0
               AND sender NOT LIKE '%@chatroom'
               AND sender NOT LIKE '%@im.chatroom'
             LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            let trimmed = sender.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let acct = self.meta.account.trim();
        if !acct.is_empty() {
            Some(acct.to_string())
        } else {
            None
        }
    }

    pub fn load_local_state(&self) -> Result<LocalState> {
        let from_db: Option<String> = self
            .conn
            .query_row(
                "SELECT val FROM local_ops WHERE key = 'local_state'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);
        Ok(from_db
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default())
    }

    pub fn save_local_state(&self, state: &LocalState) -> Result<()> {
        let body = serde_json::to_string(state)?;
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO local_ops (key, val, updated_ms)
             VALUES ('local_state', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET val = excluded.val, updated_ms = excluded.updated_ms",
            params![body, now],
        )?;
        Ok(())
    }

    /// Record completion of a named maintenance job in the persistent `maintenance_jobs` table.
    pub fn record_maintenance_job_finish(
        &self,
        name: &str,
        started_ms: i64,
        finished_ms: i64,
        last_error: Option<&str>,
        last_error_code: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO maintenance_jobs (name, last_started_ms, last_finished_ms, last_error, last_error_code, run_count, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?3)
             ON CONFLICT(name) DO UPDATE SET
               last_started_ms = excluded.last_started_ms,
               last_finished_ms = excluded.last_finished_ms,
               last_error = excluded.last_error,
               last_error_code = excluded.last_error_code,
               run_count = maintenance_jobs.run_count + 1,
               updated_ms = excluded.updated_ms
             WHERE excluded.last_finished_ms >= COALESCE(maintenance_jobs.last_finished_ms, 0)",
            params![name, started_ms, finished_ms, last_error, last_error_code],
        )?;
        Ok(())
    }

    /// Load all persisted maintenance job history rows from `maintenance_jobs`.
    pub fn list_maintenance_jobs(&self) -> Result<Vec<MaintenanceJobRow>> {
        if let Ok(mut st) = self.conn.prepare(
            "SELECT name, last_started_ms, last_finished_ms, last_error, last_error_code, run_count
             FROM maintenance_jobs
             ORDER BY name ASC",
        ) {
            let rows = st
                .query_map([], |r| {
                    Ok(MaintenanceJobRow {
                        name: r.get(0)?,
                        last_started_ms: r.get(1)?,
                        last_finished_ms: r.get(2)?,
                        last_error: r.get(3)?,
                        last_error_code: r.get(4)?,
                        run_count: r.get(5)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            return Ok(rows);
        }
        // Strictly read-only pre-v16 archives lack `last_error_code`; preserve existing rows.
        let mut st = match self.conn.prepare(
            "SELECT name, last_started_ms, last_finished_ms, last_error, run_count
             FROM maintenance_jobs
             ORDER BY name ASC",
        ) {
            Ok(s) => s,
            Err(_) => return Ok(Vec::new()),
        };
        let rows = st
            .query_map([], |r| {
                Ok(MaintenanceJobRow {
                    name: r.get(0)?,
                    last_started_ms: r.get(1)?,
                    last_finished_ms: r.get(2)?,
                    last_error: r.get(3)?,
                    last_error_code: None,
                    run_count: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Apply a batch of records with monotonic upsert semantics in a single SQLite transaction.
    pub fn ingest_batch(&mut self, records: &[IngestRecord]) -> Result<IngestStats> {
        self.ingest_batch_with_synced_objects(records, objects::ConfirmedObjects::default())
    }

    /// Ingest a batch whose supplied objects have already passed the publication barrier.
    pub fn ingest_batch_with_synced_objects(
        &mut self,
        records: &[IngestRecord],
        objects::ConfirmedObjects(mut synced): objects::ConfirmedObjects,
    ) -> Result<IngestStats> {
        let mut stats = IngestStats::default();
        if records.is_empty() {
            return Ok(stats);
        }

        // 1. Collect all referenced blob hashes and inspect incoming/ outside the write transaction.
        let mut referenced_blobs: BTreeMap<String, BlobHint> = BTreeMap::new();
        for rec in records {
            rec.collect_blob_hints(&mut referenced_blobs);
        }

        let mut blocked_blobs: BTreeSet<String> = BTreeSet::new();
        let mut candidate_shas: Vec<String> = Vec::with_capacity(referenced_blobs.len());

        // Preload all purge_blocklist entries (by entity_kind) & purged blob hashes in 2 queries
        // instead of per-record SHA-256 + SQLite point lookups inside the write transaction.
        let blocklist_by_kind: HashMap<String, HashSet<String>> = {
            let mut st = self
                .conn
                .prepare("SELECT entity_kind, key_hash FROM purge_blocklist")?;
            let mut rows = st.query([])?;
            let mut map: HashMap<String, HashSet<String>> = HashMap::new();
            while let Some(r) = rows.next()? {
                let kind: String = r.get(0)?;
                let hash: String = r.get(1)?;
                map.entry(kind).or_default().insert(hash);
            }
            map
        };
        let is_in_blocklist = |kind: &str, key: &str| -> bool {
            blocklist_by_kind.get(kind).is_some_and(|set| {
                !set.is_empty() && set.contains(&objects::sha256_bytes(key.as_bytes()))
            })
        };
        let purged_shas: BTreeSet<String> = {
            // Repeat `status != 'present'` so SQLite matches partial index `idx_blobs_non_present`
            // instead of scanning the entire `blobs` table on every sync ingest.
            let mut st = self.conn.prepare(
                "SELECT sha256 FROM blobs WHERE status = 'purged' AND status != 'present'",
            )?;
            let rows = st
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<BTreeSet<_>, _>>()?;
            rows
        };

        for sha in referenced_blobs.keys() {
            objects::validate_sha256(sha)?;
            let is_blocked = is_in_blocklist("blob", sha) || purged_shas.contains(sha);
            if is_blocked {
                objects::remove_incoming(&self.paths, sha);
                blocked_blobs.insert(sha.clone());
                stats.skipped_blocklisted += 1;
                continue;
            }
            candidate_shas.push(sha.clone());
        }

        if candidate_shas.iter().any(|sha| !synced.contains(sha)) {
            synced.extend(self.registered_present_blobs(&candidate_shas)?);
        }
        let install_res =
            objects::install_batch_from_incoming(&self.paths, &candidate_shas, &synced)?;
        let installed_blobs = install_res.present;
        let newly_installed_from_incoming = install_res.newly_installed;
        stats.blobs_installed = installed_blobs.len();

        let now = now_ms();
        let tx = self.conn.transaction()?;

        // 2. Upsert all referenced blobs FIRST so PRAGMA foreign_keys = ON always succeeds.
        for (sha, hint) in &referenced_blobs {
            if blocked_blobs.contains(sha) {
                continue;
            }
            let (status, bytes) = if let Some(&len) = installed_blobs.get(sha) {
                ("present", len as i64)
            } else {
                ("missing", hint.bytes.unwrap_or(0) as i64)
            };
            upsert_blob_tx(
                &tx,
                sha,
                bytes,
                hint.mime.as_deref(),
                hint.media_kind.as_deref(),
                status,
                now,
            )?;
        }

        // 3. Apply each record monotonically (deferring unresolved article_refs until all
        //    messages in this batch have been inserted).
        let mut deferred_article_refs: Vec<(i64, String, i64)> = Vec::new();
        let mut first_inserted_message = None::<i64>;
        for rec in records {
            match rec {
                IngestRecord::Blob(b) => {
                    if blocked_blobs.contains(&b.sha256) {
                        continue;
                    }
                    if b.ocr_text.is_some() || b.transcript_text.is_some() {
                        update_blob_enrichment_tx(
                            &tx,
                            &b.sha256,
                            b.ocr_text.as_deref(),
                            b.transcript_text.as_deref(),
                            b.transcript_segments_json.as_deref(),
                            b.enrich_model.as_deref(),
                            true,
                        )?;
                    }
                }
                IngestRecord::Contact(c) => {
                    upsert_contact_tx(&tx, c, &blocked_blobs, now)?;
                    stats.contacts_upserted += 1;
                }
                IngestRecord::Message(m) => {
                    if is_in_blocklist("message", &m.msg_key) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    if let Some(id) = upsert_message_tx(&tx, m, &blocked_blobs, now)? {
                        first_inserted_message =
                            Some(first_inserted_message.map_or(id, |first| first.min(id)));
                    }
                    stats.messages_upserted += 1;
                }
                IngestRecord::Recall {
                    room_id,
                    target_server_id,
                } => {
                    if mark_recalled_by_server_id_tx(&tx, room_id, *target_server_id, now)? {
                        stats.recalls_applied += 1;
                    }
                }
                IngestRecord::Article(a) => {
                    if is_in_blocklist("article", &a.canonical_key) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    let (art_id, unresolved_ref) = upsert_article_tx(&tx, a, &blocked_blobs, now)?;
                    if let Some((ref_key, item_idx)) = unresolved_ref {
                        deferred_article_refs.push((art_id, ref_key, item_idx));
                    }
                    stats.articles_upserted += 1;
                }
                IngestRecord::Statement(s) => {
                    if blocked_blobs.contains(&s.blob_sha256) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    upsert_statement_tx(&tx, s, now)?;
                    stats.statements_upserted += 1;
                }
                IngestRecord::Moment(m) => {
                    if is_in_blocklist("moment", &m.tid) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    upsert_moment_tx(&tx, m, &blocked_blobs, now)?;
                    stats.moments_upserted += 1;
                }
                IngestRecord::Transfer(t) => {
                    upsert_transfer_tx(&tx, t, now)?;
                    stats.transfers_upserted += 1;
                }
                IngestRecord::RoomMembers(rm) => {
                    upsert_room_members_tx(&tx, rm, now)?;
                    stats.room_members_upserted += rm.members.len();
                }
                IngestRecord::SessionMeta(sm) => {
                    upsert_session_meta_tx(&tx, sm, now)?;
                    stats.sessions_upserted += 1;
                }
                IngestRecord::FriendRequest(fr) => {
                    upsert_friend_request_tx(&tx, fr, now)?;
                    stats.friend_requests_upserted += 1;
                }
                IngestRecord::MomentNotification(mn) => {
                    upsert_moment_notification_tx(&tx, mn, now)?;
                    stats.moment_notifications_upserted += 1;
                }
                IngestRecord::Solitaire(sol) => {
                    upsert_solitaire_tx(&tx, sol, now)?;
                    stats.solitaires_upserted += 1;
                }
                IngestRecord::EmoticonPackage(ep) => {
                    upsert_emoticon_package_tx(&tx, ep, now)?;
                    stats.emoticon_packages_upserted += 1;
                }
                IngestRecord::Emoticon(em) => {
                    upsert_emoticon_tx(&tx, em, &blocked_blobs, now)?;
                    stats.emoticons_upserted += 1;
                }
            }
        }

        if let Some(first_id) = first_inserted_message {
            tx.execute(
                "INSERT INTO index_append (singleton, first_id) VALUES (1, ?1)
                 ON CONFLICT(singleton) DO UPDATE SET first_id = excluded.first_id
                 WHERE excluded.first_id < index_append.first_id",
                [first_id],
            )?;
            // A purged tail can leave gaps below the rebuild's original maximum ID.
            tx.execute(
                "UPDATE index_rebuild SET first_reused_id = ?1
                 WHERE singleton = 1 AND through >= ?1
                   AND (first_reused_id IS NULL OR first_reused_id > ?1)",
                [first_id],
            )?;
        }

        for (article_id, ref_key, item_index) in deferred_article_refs {
            let msg_row: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, room_id FROM messages WHERE msg_key = ?1",
                    [&ref_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((mid, m_room_id)) = msg_row {
                tx.execute(
                    "INSERT OR IGNORE INTO article_refs (article_id, message_id, item_index, room_id)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![article_id, mid, item_index, m_room_id],
                )?;
            }
        }

        tx.commit()?;

        // Best-effort cleanup of stale unreferenced incoming/ orphans (> 7 days) only when
        // this batch actually moved newly uploaded files out of `incoming/` (rate-limited).
        if newly_installed_from_incoming > 0 {
            let _ = objects::maybe_sweep_stale_incoming(&self.paths, STALE_INCOMING_AGE);
        }

        Ok(stats)
    }

    /// Import a local billing CSV directly into `objects/` and `statements`.
    pub fn import_csv(
        &mut self,
        path: &Path,
        source: &str,
        period_start: Option<i64>,
        period_end: Option<i64>,
        note: Option<String>,
    ) -> Result<StatementImportReport> {
        let (sha256, bytes) = objects::put_file(&self.paths, path)?;
        let filename = path.file_name().map(|s| s.to_string_lossy().to_string());
        let rec = IngestRecord::Statement(StatementInput {
            blob_sha256: sha256.clone(),
            bytes: Some(bytes),
            source: source.to_string(),
            period_start,
            period_end,
            filename,
            note,
        });
        let stats = self.ingest_batch(&[rec])?;
        Ok(StatementImportReport {
            sha256,
            bytes,
            inserted: stats.statements_upserted,
        })
    }

    /// Import raw billing CSV bytes directly into `objects/` and `statements`.
    pub fn import_csv_bytes(
        &mut self,
        raw: &[u8],
        filename: Option<String>,
        source: &str,
        note: Option<String>,
    ) -> Result<StatementImportReport> {
        let (sha256, bytes) = objects::put_bytes(&self.paths, raw)?;
        let rec = IngestRecord::Statement(StatementInput {
            blob_sha256: sha256.clone(),
            bytes: Some(bytes),
            source: source.to_string(),
            period_start: None,
            period_end: None,
            filename,
            note,
        });
        let stats = self.ingest_batch(&[rec])?;
        Ok(StatementImportReport {
            sha256,
            bytes,
            inserted: stats.statements_upserted,
        })
    }

    /// Update owner notes or tags and refresh search only when an annotation changed.
    pub fn set_annotation(
        &mut self,
        entity_kind: &str,
        id: i64,
        note: Option<Option<&str>>,
        tags: Option<&[String]>,
    ) -> Result<()> {
        let table = match entity_kind {
            "message" => "messages",
            "article" => "articles",
            "moment" => "moments",
            _ => bail!("entity_kind must be 'message', 'article', or 'moment'"),
        };
        if note.is_none() && tags.is_none() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let old_note: Option<String> = tx
            .query_row(&format!("SELECT note FROM {table} WHERE id = ?1"), [id], |r| {
                r.get(0)
            })
            .optional()?
            .ok_or_else(|| anyhow!("{entity_kind} {id} not found"))?;
        let tags_changed = match tags {
            Some(tags) => sync_entity_tags_tx(&tx, entity_kind, id, tags)?,
            None => false,
        };
        let new_note = note.unwrap_or(old_note.as_deref());
        if tags_changed || new_note != old_note.as_deref() {
            tx.execute(
                &format!("UPDATE {table} SET note = ?1, updated_ms = ?2 WHERE id = ?3"),
                params![new_note, now_ms(), id],
            )?;
            match entity_kind {
                "article" => sync_article_fts_tx(&tx, id)?,
                "moment" => sync_moment_fts_tx(&tx, id)?,
                _ => enqueue_dirty_tx(&tx, entity_kind, id, "upsert")?,
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Rebuild transactional SQLite FTS5 indexes for `articles` and `moments` in-place.
    /// Returns `(articles_indexed, moments_indexed)`.
    pub fn rebuild_sqlite_fts(&self) -> Result<(u64, u64)> {
        let tx = self.conn.unchecked_transaction()?;
        let counts = rebuild_sqlite_fts_tx(&tx)?;
        tx.commit()?;
        Ok(counts)
    }

    /// Export a consistent portable SQLite snapshot via the SQLite Online Backup API into a
    /// sibling temp file + atomic rename (preserving page layout for Restic chunk deduplication
    /// and avoiding full index rebuild / temp sort writes), and optionally write known corrupt
    /// object paths for `restic backup --exclude-file`.
    pub fn snapshot(&self, dest: &Path, corrupt_exclude: Option<&Path>) -> Result<SnapshotReport> {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let tmp_name = format!(
            ".archive-snapshot-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        );
        let tmp_path = parent.join(tmp_name);
        let backup_res = (|| -> Result<()> {
            let mut dst_conn = Connection::open(&tmp_path)?;
            dst_conn.execute_batch(
                "PRAGMA journal_mode = OFF;
                 PRAGMA synchronous = OFF;
                 PRAGMA temp_store = MEMORY;",
            )?;
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst_conn)?;
            backup.run_to_completion(4096, Duration::ZERO, None)?;
            Ok(())
        })();
        if let Err(err) = backup_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        File::open(&tmp_path)?.sync_all()?;
        fs::rename(&tmp_path, dest)?;

        let bytes = fs::metadata(dest)?.len();
        let state = self.load_local_state()?;
        let corrupt_count = state.corrupt_blobs.len();

        write_corrupt_exclude_file(&state, corrupt_exclude)?;

        let mut updated = state;
        updated.last_backup_ms = Some(now_ms());
        let _ = self.save_local_state(&updated);

        Ok(SnapshotReport {
            dest: dest.display().to_string(),
            bytes,
            corrupt_excluded: corrupt_count,
        })
    }

    /// Stream a consistent SQLite snapshot directly into `writer` (e.g. `stdout` piped to
    /// `restic backup --stdin --stdin-filename archive.db`) with zero temporary DB disk writes.
    ///
    /// Briefly acquires `write.lock` to run `PRAGMA wal_checkpoint(TRUNCATE)`, opens a read-only
    /// transaction pinning WAL `READ_LOCK(0)` so concurrent writers append to `-wal` without
    /// modifying `archive.db`, releases `write.lock`, and streams `archive.db` lock-free.
    /// Prepare a consistent, lock-free streaming snapshot on an already-open read-write `ArchiveDb`.
    ///
    /// Records `last_backup_ms` *before* attempting `PRAGMA wal_checkpoint(TRUNCATE)` so the main
    /// `archive.db` file contains the latest metadata with zero trailing WAL frames, then pins
    /// WAL `READ_LOCK(0)` on a dedicated read-only connection so the caller can release/resume
    /// writes immediately while streaming the file.
    ///
    /// If an external reader prevents WAL truncation, falls back to an online backup into a
    /// disk-backed temporary file under the archive root (never `/dev/shm`, avoiding OOM on
    /// multi-10-GB archives).
    pub fn prepare_snapshot_stream(&self) -> Result<SnapshotStreamHandle> {
        let paths = self.paths().clone();
        let state = self.load_local_state()?;
        let corrupt_blobs = state.corrupt_blobs.clone();

        // Persist `last_backup_ms` BEFORE truncating the WAL so the checkpointed `archive.db`
        // includes the timestamp without immediately appending a new WAL frame afterwards.
        let mut updated = state;
        updated.last_backup_ms = Some(now_ms());
        let _ = self.save_local_state(&updated);

        // Attempt up to ~1s to truncate WAL so the main `archive.db` file is a complete snapshot.
        let mut wal_truncated = false;
        for attempt in 0..10 {
            let (busy, log_frames, _ckpt): (i64, i64, i64) = self.conn.query_row(
                "PRAGMA wal_checkpoint(TRUNCATE)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if busy == 0 && log_frames == 0 {
                wal_truncated = true;
                break;
            }
            if attempt + 1 < 10 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        if wal_truncated {
            // Pin WAL READ_LOCK(0) before returning so concurrent writers only append to `-wal`
            // and cannot checkpoint over `archive.db` while the caller streams it.
            let pin_conn = Connection::open_with_flags(
                paths.db_path(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            pin_conn.execute_batch("PRAGMA query_only = ON; BEGIN DEFERRED;")?;
            let _: i64 = pin_conn.query_row(
                "SELECT singleton FROM meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )?;
            let bytes = fs::metadata(paths.db_path())?.len();
            Ok(SnapshotStreamHandle {
                path: paths.db_path(),
                bytes,
                corrupt_blobs,
                pin_conn: Some(pin_conn),
                cleanup_path: None,
            })
        } else {
            // Fallback when a long-lived reader blocks WAL truncation: run an online backup to a
            // disk-backed temp file under the archive root (never `/dev/shm` tmpfs).
            let tmp_path = paths.root().join(format!(
                ".wx-db-stream-snap-{}-{}.db",
                std::process::id(),
                Uuid::new_v4()
            ));
            let backup_res = (|| -> Result<()> {
                let mut dst_conn = Connection::open(&tmp_path)?;
                dst_conn.execute_batch(
                    "PRAGMA journal_mode = OFF;
                     PRAGMA synchronous = OFF;
                     PRAGMA temp_store = MEMORY;",
                )?;
                let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst_conn)?;
                backup.run_to_completion(4096, Duration::ZERO, None)?;
                Ok(())
            })();
            if let Err(err) = backup_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
            let bytes = fs::metadata(&tmp_path)?.len();
            Ok(SnapshotStreamHandle {
                path: tmp_path.clone(),
                bytes,
                corrupt_blobs,
                pin_conn: None,
                cleanup_path: Some(tmp_path),
            })
        }
    }

    /// Stream a consistent snapshot of `archive.db` directly into `writer` (e.g., stdout piped to
    /// `restic backup --stdin --stdin-filename archive.db`) with zero temporary DB disk writes.
    ///
    /// Falls back to a disk-backed online backup temp file only if active readers prevent WAL
    /// truncation.
    pub fn snapshot_to_writer<W: Write>(
        root: &Path,
        writer: &mut W,
        corrupt_exclude: Option<&Path>,
    ) -> Result<SnapshotReport> {
        let db = Self::open(root)?;
        let handle = db.prepare_snapshot_stream()?;
        let corrupt_count = handle.corrupt_blobs.len();
        let state = LocalState {
            corrupt_blobs: handle.corrupt_blobs.clone(),
            ..Default::default()
        };
        write_corrupt_exclude_file(&state, corrupt_exclude)?;
        // Release `write.lock` immediately; streaming now runs completely lock-free.
        drop(db);

        let mut src = File::open(&handle.path)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut bytes = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            bytes += n as u64;
        }
        writer.flush()?;
        drop(handle);

        Ok(SnapshotReport {
            dest: "-".to_string(),
            bytes,
            corrupt_excluded: corrupt_count,
        })
    }

    /// Delete a blob's physical bytes and derived OCR/transcript text while keeping message text;
    /// marks `blobs.status = 'purged'` and enqueues referencing messages for search re-indexing.
    pub fn purge_blob(
        &mut self,
        sha256: &str,
        reason: &str,
        block_rescan: bool,
    ) -> Result<PurgeBlobReport> {
        objects::validate_sha256(sha256)?;
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE blobs SET
               status = 'purged',
               purged_ms = ?1,
               purge_reason = ?2,
               ocr_text = NULL,
               transcript_text = NULL,
               transcript_segments_json = NULL,
               enrich_model = NULL
             WHERE sha256 = ?3",
            params![now, reason, sha256],
        )?;
        ensure!(changed == 1, "blob {sha256} not found in archive.db");
        tx.execute(
            "INSERT INTO index_dirty (entity_kind, entity_id, op)
             SELECT DISTINCT 'message', a.message_id, 'upsert'
             FROM message_attachments a
             WHERE a.blob_sha256 = ?1 OR a.thumb_sha256 = ?1
             ON CONFLICT(entity_kind, entity_id) DO UPDATE SET op = excluded.op
             WHERE index_dirty.op IS NOT excluded.op",
            [sha256],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO index_rebuild_changes (message_id)
             SELECT DISTINCT a.message_id
             FROM message_attachments a
             JOIN index_rebuild r ON r.singleton = 1 AND a.message_id <= r.through
             WHERE a.blob_sha256 = ?1 OR a.thumb_sha256 = ?1",
            [sha256],
        )?;
        if block_rescan {
            insert_blocklist_tx(&tx, "blob", sha256, now)?;
        }
        tx.commit()?;

        objects::remove_object_and_derivatives(&self.paths, sha256)?;
        objects::remove_incoming(&self.paths, sha256);

        let mut state = self.load_local_state()?;
        state.corrupt_blobs.remove(sha256);
        self.save_local_state(&state)?;

        let rel = format!("objects/{}/{}", &sha256[..2], sha256);
        Ok(PurgeBlobReport {
            sha256: sha256.to_string(),
            restic_command: format!(
                "restic rewrite --exclude \"{rel}\" && restic forget --tag rewrite --prune"
            ),
        })
    }

    /// Completely erase a message, article, or moment, enqueue search deletion, and delete any blobs
    /// that have zero remaining references across all 8 reference sites.
    pub fn purge_record(
        &mut self,
        entity_kind: &str,
        id: i64,
        block_rescan: bool,
        vacuum: bool,
    ) -> Result<PurgeRecordReport> {
        ensure!(
            matches!(entity_kind, "message" | "article" | "moment"),
            "entity_kind must be 'message', 'article', or 'moment'"
        );
        let now = now_ms();
        let tx = self.conn.transaction()?;

        let mut candidate_blobs: BTreeSet<String> = BTreeSet::new();
        let record_key: String;
        let mut msg_vector_hint: Option<(u64, i64)> = None;

        if entity_kind == "message" {
            let (mk, rid, ts): (String, String, i64) = tx
                .query_row(
                    "SELECT msg_key, room_id, sent_ts FROM messages WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| anyhow!("message {id} not found"))?;
            record_key = mk;
            msg_vector_hint = Some((crate::search::stable_ord(&rid), ts));
            {
                let mut stmt = tx.prepare(
                    "SELECT blob_sha256, thumb_sha256 FROM message_attachments WHERE message_id = ?1",
                )?;
                let mut rows = stmt.query([id])?;
                while let Some(r) = rows.next()? {
                    if let Some(s) = r.get::<_, Option<String>>(0)? {
                        candidate_blobs.insert(s);
                    }
                    if let Some(s) = r.get::<_, Option<String>>(1)? {
                        candidate_blobs.insert(s);
                    }
                }
            }
            tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        } else if entity_kind == "article" {
            let (ck, html): (String, Option<String>) = tx
                .query_row(
                    "SELECT canonical_key, html_sha256 FROM articles WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| anyhow!("article {id} not found"))?;
            record_key = ck;
            if let Some(h) = html {
                candidate_blobs.insert(h);
            }
            for sha in load_article_assets_tx(&tx, id)?.into_values() {
                if objects::validate_sha256(&sha).is_ok() {
                    candidate_blobs.insert(sha);
                }
            }
            tx.execute("DELETE FROM articles WHERE id = ?1", [id])?;
        } else {
            record_key = tx
                .query_row("SELECT tid FROM moments WHERE id = ?1", [id], |r| r.get(0))
                .optional()?
                .ok_or_else(|| anyhow!("moment {id} not found"))?;
            {
                let mut stmt = tx.prepare(
                    "SELECT blob_sha256 FROM moment_media WHERE moment_id = ?1",
                )?;
                let mut rows = stmt.query([id])?;
                while let Some(r) = rows.next()? {
                    let s: String = r.get(0)?;
                    if objects::validate_sha256(&s).is_ok() {
                        candidate_blobs.insert(s);
                    }
                }
            }
            tx.execute("DELETE FROM moments WHERE id = ?1", [id])?;
        }

        tx.execute(
            "DELETE FROM entity_tags WHERE entity_kind = ?1 AND entity_id = ?2",
            params![entity_kind, id],
        )?;
        match entity_kind {
            "article" => {
                tx.execute("DELETE FROM articles_fts WHERE rowid = ?1", [id])?;
            }
            "moment" => {
                tx.execute("DELETE FROM moments_fts WHERE rowid = ?1", [id])?;
            }
            _ => {
                enqueue_dirty_tx(&tx, entity_kind, id, "delete")?;
            }
        }
        if block_rescan {
            insert_blocklist_tx(&tx, entity_kind, &record_key, now)?;
        }

        // Check ALL 8 blob reference sites before deleting any physical file!
        let mut deleted_blobs = Vec::new();
        for sha in candidate_blobs {
            if blob_ref_count_tx(&tx, &sha)? == 0 {
                tx.execute("DELETE FROM blobs WHERE sha256 = ?1", [&sha])?;
                deleted_blobs.push(sha);
            }
        }

        tx.commit()?;

        // True deletion: tombstone and zero-fill derived semantic vectors if `views/vector/` exists.
        let _ = crate::vector::purge_entity_if_present(
            &self.paths,
            entity_kind,
            id,
            msg_vector_hint,
        );

        if !deleted_blobs.is_empty() {
            let mut state = self.load_local_state()?;
            let mut state_dirty = false;
            for sha in &deleted_blobs {
                objects::remove_object_and_derivatives(&self.paths, sha)?;
                if state.corrupt_blobs.remove(sha) {
                    state_dirty = true;
                }
            }
            if state_dirty {
                self.save_local_state(&state)?;
            }
        }

        if vacuum {
            self.conn.execute("VACUUM", [])?;
        }

        Ok(PurgeRecordReport {
            entity_kind: entity_kind.to_string(),
            id,
            deleted_blobs,
            blocklisted: block_rescan,
        })
    }

    pub fn list_present_blobs(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT sha256, bytes FROM blobs WHERE status = 'present' ORDER BY sha256")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let len: i64 = r.get(1)?;
            out.push((sha, len as u64));
        }
        Ok(out)
    }

    /// Select already archived objects in one query; callers must still check the files exist.
    pub fn registered_present_blobs(&self, shas: &[String]) -> Result<HashSet<String>> {
        if shas.is_empty() {
            return Ok(HashSet::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT sha256 FROM blobs WHERE status = 'present'
             AND sha256 IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = stmt.query([serde_json::to_string(shas)?])?;
        let mut present = HashSet::new();
        while let Some(row) = rows.next()? {
            present.insert(row.get(0)?);
        }
        Ok(present)
    }

    pub fn blob_status_and_len(&self, sha256: &str) -> Result<Option<(String, u64)>> {
        let res = self
            .conn
            .query_row(
                "SELECT status, bytes FROM blobs WHERE sha256 = ?1",
                [sha256],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()?;
        Ok(res)
    }

    pub fn update_blob_enrichment(
        &mut self,
        sha256: &str,
        ocr_text: Option<&str>,
        transcript_text: Option<&str>,
        transcript_segments_json: Option<&str>,
        enrich_model: Option<&str>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let affected = update_blob_enrichment_tx(
            &tx,
            sha256,
            ocr_text,
            transcript_text,
            transcript_segments_json,
            enrich_model,
            true,
        )?;
        tx.commit()?;
        Ok(affected)
    }

    /// Atomically commit enriched blob texts AND non-ok `enrich_attempts` (`empty` / `err:...`)
    /// in a single SQLite transaction without rewriting `local_state.json`.
    pub fn commit_enrich_batch_opts(
        &mut self,
        items: &[BlobEnrichBatchItem],
        kind: &str,
        non_ok_attempts: &[(String, String)],
        enrich_model: Option<&str>,
        enqueue_dirty: bool,
    ) -> Result<usize> {
        if items.is_empty() && non_ok_attempts.is_empty() {
            return Ok(0);
        }
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut total_affected = 0usize;
        for item in items {
            total_affected += update_blob_enrichment_tx(
                &tx,
                &item.sha256,
                item.ocr_text.as_deref(),
                item.transcript_text.as_deref(),
                item.transcript_segments_json.as_deref(),
                enrich_model,
                enqueue_dirty,
            )?;
            if !kind.is_empty() {
                tx.execute(
                    "DELETE FROM enrich_attempts WHERE kind = ?1 AND blob_sha256 = ?2",
                    params![kind, item.sha256],
                )?;
            }
        }
        if !kind.is_empty() && !non_ok_attempts.is_empty() {
            let mut prev_stmt = tx.prepare(
                "SELECT attempts FROM enrich_attempts WHERE kind = ?1 AND blob_sha256 = ?2",
            )?;
            let mut stmt = tx.prepare(
                "INSERT INTO enrich_attempts (kind, blob_sha256, outcome, model, attempted_ms, attempts, next_retry_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(kind, blob_sha256) DO UPDATE SET
                   outcome = excluded.outcome,
                   model = excluded.model,
                   attempted_ms = excluded.attempted_ms,
                   attempts = excluded.attempts,
                   next_retry_ms = excluded.next_retry_ms",
            )?;
            for (sha, outcome) in non_ok_attempts {
                let prev_attempts: i64 = prev_stmt
                    .query_row(params![kind, sha], |r| r.get(0))
                    .optional()?
                    .unwrap_or(0);
                let next_attempts = prev_attempts.saturating_add(1);
                // Permanent non-retryable outcomes (`empty`, `err:missing_file`, `err:decode:...`)
                // stay at `next_retry_ms = 0`; transient engine/HTTP failures get exponential
                // backoff (5m -> 15m -> 1h -> 6h -> 24h) up to 5 automatic retries.
                let is_transient = outcome.starts_with("err:")
                    && !outcome.starts_with("err:missing_file")
                    && !outcome.starts_with("err:decode:");
                let next_retry_ms = if is_transient && next_attempts <= 5 {
                    let backoff_secs: i64 = match next_attempts {
                        1 => 5 * 60,
                        2 => 15 * 60,
                        3 => 60 * 60,
                        4 => 6 * 3600,
                        _ => 24 * 3600,
                    };
                    now.saturating_add(backoff_secs * 1000)
                } else {
                    0
                };
                stmt.execute(params![
                    kind,
                    sha,
                    outcome,
                    enrich_model,
                    now,
                    next_attempts,
                    next_retry_ms
                ])?;
            }
        }
        tx.commit()?;
        Ok(total_affected)
    }

    /// Returns `true` if `sha256` was previously purged (`blobs.status = 'purged'`) or appears in
    /// `purge_blocklist` under `entity_kind = 'blob'`.
    pub fn is_blob_blocked(&self, sha256: &str) -> Result<bool> {
        if is_blocklisted_tx(&self.conn, "blob", sha256)? {
            return Ok(true);
        }
        let purged: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM blobs WHERE sha256 = ?1 AND status = 'purged'",
                [sha256],
                |r| r.get(0),
            )
            .optional()?;
        Ok(purged.is_some())
    }

    /// Snapshot all purged and blocklisted blob SHA-256 digests so sync endpoints can filter
    /// candidate uploads in O(1) without per-hash SQLite queries.
    pub fn blocked_blob_filter(&self) -> Result<BlockedBlobFilter> {
        let mut blocklist_hashes = HashSet::new();
        {
            let mut st = self
                .conn
                .prepare("SELECT key_hash FROM purge_blocklist WHERE entity_kind = 'blob'")?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                blocklist_hashes.insert(r.get::<_, String>(0)?);
            }
        }
        let mut purged_shas = HashSet::new();
        {
            // Repeat `status != 'present'` so SQLite matches partial index `idx_blobs_non_present`
            // instead of full-scanning `blobs` on every `/api/sync/*` preflight.
            let mut st = self.conn.prepare(
                "SELECT sha256 FROM blobs WHERE status = 'purged' AND status != 'present'",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                purged_shas.insert(r.get::<_, String>(0)?);
            }
        }
        Ok(BlockedBlobFilter {
            blocklist_hashes,
            purged_shas,
        })
    }

}
