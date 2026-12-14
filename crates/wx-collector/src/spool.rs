use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use wx_core::EvidenceEventKind;

use crate::error::CollectorError;

/// Default maximum disk budget for the local collector spool (512 MiB).
pub const DEFAULT_SPOOL_MAX_BYTES: u64 = 512 * 1024 * 1024;

const SPOOL_DB_FILENAME: &str = "collector_spool.db";
const SPOOL_MEDIA_DIRNAME: &str = "spool_media";

const SPOOL_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS spool_events (
    spool_seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    event_kind      TEXT NOT NULL,
    natural_key     TEXT NOT NULL UNIQUE,
    talker          TEXT NOT NULL,
    source_shard    TEXT NOT NULL,
    source_local_id INTEGER NOT NULL,
    observed_at     INTEGER NOT NULL,
    payload_zstd    BLOB NOT NULL,
    byte_len        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_spool_events_talker_seq
    ON spool_events (source_shard, talker, spool_seq);

CREATE TABLE IF NOT EXISTS pending_media (
    sha256      TEXT PRIMARY KEY,
    ext         TEXT NOT NULL,
    staged_path TEXT,
    source_path TEXT,
    byte_size   INTEGER NOT NULL,
    created_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS collector_cursors (
    device_id       TEXT NOT NULL,
    source_shard    TEXT NOT NULL,
    talker          TEXT NOT NULL,
    last_local_id   INTEGER NOT NULL DEFAULT 0,
    known_row_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (device_id, source_shard, talker)
);
"#;

/// Input event to be Zstd-compressed and enqueued into the persistent local spool.
#[derive(Debug, Clone)]
pub struct SpoolEventInput {
    pub event_kind: EvidenceEventKind,
    pub natural_key: String,
    pub talker: String,
    pub source_shard: String,
    pub source_local_id: i64,
    pub observed_at: i64,
    pub raw_payload: Vec<u8>,
}

/// Decompressed event peeked from `spool_events` in strict `spool_seq ASC` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpoolEventRecord {
    pub spool_seq: i64,
    pub event_kind: EvidenceEventKind,
    pub natural_key: String,
    pub talker: String,
    pub source_shard: String,
    pub source_local_id: i64,
    pub observed_at: i64,
    pub raw_payload: Vec<u8>,
    pub byte_len: usize,
}

/// Pending media entry awaiting server handshake deduplication and upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMediaRecord {
    pub sha256: String,
    pub ext: String,
    pub staged_path: Option<PathBuf>,
    pub source_path: Option<PathBuf>,
    pub byte_size: u64,
    pub created_at: i64,
}

impl PendingMediaRecord {
    /// Read raw media bytes from the staged copy if present, otherwise stream from the source path.
    pub fn read_bytes(&self) -> Result<Vec<u8>, CollectorError> {
        if let Some(ref staged) = self.staged_path {
            return Ok(fs::read(staged)?);
        }
        if let Some(ref source) = self.source_path {
            return Ok(fs::read(source)?);
        }
        Err(CollectorError::InvalidMedia(format!(
            "pending media '{}' has neither staged_path nor source_path",
            self.sha256
        )))
    }
}

/// Extraction watermark persisted locally in `collector_cursors`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectorCursor {
    pub device_id: String,
    pub source_shard: String,
    pub talker: String,
    pub last_local_id: i64,
    pub known_row_count: i64,
}

/// Point-in-time queue depth and disk footprint of the local collector spool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpoolStats {
    pub pending_events: usize,
    pub pending_media: usize,
    pub spool_bytes: u64,
}

/// Bounded persistent offline buffer (`collector_spool.db` + `spool_media/`).
///
/// Guarantees zero message loss during server disconnects while bounding macOS disk
/// usage via `spool_max_bytes`, `PRAGMA auto_vacuum = INCREMENTAL`, and `WAL TRUNCATE`
/// reclamation whenever the queue drains to empty.
pub struct CollectorSpool {
    conn: Connection,
    root_dir: PathBuf,
    db_path: PathBuf,
    media_dir: PathBuf,
    spool_max_bytes: u64,
}

impl CollectorSpool {
    /// Open or initialize a bounded collector spool under `root_dir`.
    pub fn open(root_dir: &Path, max_bytes: u64) -> Result<Self, CollectorError> {
        let media_dir = root_dir.join(SPOOL_MEDIA_DIRNAME);
        fs::create_dir_all(&media_dir)?;
        set_dir_mode_0700(root_dir)?;
        set_dir_mode_0700(&media_dir)?;

        let db_path = root_dir.join(SPOOL_DB_FILENAME);
        let conn = Connection::open(&db_path)?;
        // Set auto_vacuum before schema creation so SQLite enables incremental vacuuming on new DBs.
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;",
        )?;
        conn.execute_batch(SPOOL_SCHEMA_SQL)?;
        set_file_mode_0600(&db_path)?;

        Ok(Self {
            conn,
            root_dir: root_dir.to_path_buf(),
            db_path,
            media_dir,
            spool_max_bytes: max_bytes,
        })
    }

    /// Open a collector spool using `DEFAULT_SPOOL_MAX_BYTES` (512 MiB).
    pub fn open_default(root_dir: &Path) -> Result<Self, CollectorError> {
        Self::open(root_dir, DEFAULT_SPOOL_MAX_BYTES)
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }

    pub fn max_bytes(&self) -> u64 {
        self.spool_max_bytes
    }

    /// Zstd-compress and enqueue events in a single transaction, idempotently ignoring
    /// any duplicate `natural_key`. Message events are never blocked by media staging caps.
    pub fn enqueue_events(&mut self, items: &[SpoolEventInput]) -> Result<usize, CollectorError> {
        if items.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.transaction()?;
        let mut inserted = 0usize;

        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO spool_events
                 (event_kind, natural_key, talker, source_shard, source_local_id, observed_at, payload_zstd, byte_len)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;

            for item in items {
                let compressed = zstd::encode_all(item.raw_payload.as_slice(), 3)
                    .map_err(|e| CollectorError::Zstd(e.to_string()))?;
                let byte_len = compressed.len() as i64;
                let changed = stmt.execute(params![
                    item.event_kind.as_str(),
                    item.natural_key,
                    item.talker,
                    item.source_shard,
                    item.source_local_id,
                    item.observed_at,
                    compressed,
                    byte_len,
                ])?;
                inserted += changed;
            }
        }

        tx.commit()?;
        Ok(inserted)
    }

    /// Stage a small media blob (thumbnail, voice note, receipt) inside `spool_media/`.
    ///
    /// Respects `spool_max_bytes`: if writing this blob would exceed the cap, returns
    /// `Ok(false)` without writing to disk so Mac SSD stays bounded while message events
    /// continue queuing uninterrupted.
    pub fn stage_small_media(
        &self,
        sha256: &str,
        ext: &str,
        bytes: &[u8],
    ) -> Result<bool, CollectorError> {
        validate_token(sha256, "sha256")?;
        let clean_ext = sanitize_ext(ext)?;

        // Idempotent shortcut if this hash is already staged on disk.
        let existing_staged: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT staged_path FROM pending_media WHERE sha256 = ?1",
                params![sha256],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(Some(path_str)) = existing_staged {
            if Path::new(&path_str).exists() {
                return Ok(true);
            }
        }

        let current_bytes = self.current_spool_bytes()?;
        let needed = bytes.len() as u64;
        if current_bytes.saturating_add(needed) > self.spool_max_bytes {
            return Ok(false);
        }

        let filename = if clean_ext.is_empty() {
            sha256.to_string()
        } else {
            format!("{sha256}.{clean_ext}")
        };
        let target_path = self.media_dir.join(&filename);
        let tmp_path = self.media_dir.join(format!("{filename}.tmp"));

        fs::write(&tmp_path, bytes)?;
        fs::rename(&tmp_path, &target_path)?;
        set_file_mode_0600(&target_path)?;

        let staged_str = target_path.to_string_lossy().to_string();
        self.conn.execute(
            "INSERT INTO pending_media (sha256, ext, staged_path, source_path, byte_size, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4, ?5)
             ON CONFLICT(sha256) DO UPDATE SET
                ext = excluded.ext,
                staged_path = excluded.staged_path,
                byte_size = excluded.byte_size",
            params![
                sha256,
                clean_ext,
                staged_str,
                bytes.len() as i64,
                now_unix()
            ],
        )?;

        Ok(true)
    }

    /// Register a large media asset as a metadata pointer without duplicating its bytes
    /// into `spool_media/`. The pusher streams directly from `source_path` once online.
    pub fn register_large_media_pointer(
        &self,
        sha256: &str,
        ext: &str,
        source_path: &Path,
        byte_size: u64,
    ) -> Result<(), CollectorError> {
        validate_token(sha256, "sha256")?;
        let clean_ext = sanitize_ext(ext)?;
        let source_str = source_path.to_string_lossy().to_string();

        self.conn.execute(
            "INSERT INTO pending_media (sha256, ext, staged_path, source_path, byte_size, created_at)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5)
             ON CONFLICT(sha256) DO UPDATE SET
                source_path = COALESCE(pending_media.source_path, excluded.source_path)",
            params![sha256, clean_ext, source_str, byte_size as i64, now_unix()],
        )?;
        Ok(())
    }

    /// Peek up to `limit` queued events strictly ordered by `spool_seq ASC`,
    /// preserving strict per-talker serial delivery without skipping ahead.
    pub fn peek_serial_batch(&self, limit: usize) -> Result<Vec<SpoolEventRecord>, CollectorError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT spool_seq, event_kind, natural_key, talker, source_shard,
                    source_local_id, observed_at, payload_zstd, byte_len
             FROM spool_events
             ORDER BY spool_seq ASC
             LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Vec<u8>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (
                spool_seq,
                kind_str,
                natural_key,
                talker,
                source_shard,
                source_local_id,
                observed_at,
                payload_zstd,
                byte_len,
            ) = row?;

            let event_kind = EvidenceEventKind::from_str_checked(&kind_str).ok_or_else(|| {
                CollectorError::Snapshot(format!("unknown spool event_kind '{kind_str}'"))
            })?;
            let raw_payload = zstd::decode_all(payload_zstd.as_slice())
                .map_err(|e| CollectorError::Zstd(e.to_string()))?;

            out.push(SpoolEventRecord {
                spool_seq,
                event_kind,
                natural_key,
                talker,
                source_shard,
                source_local_id,
                observed_at,
                raw_payload,
                byte_len: byte_len.max(0) as usize,
            });
        }

        Ok(out)
    }

    /// List up to `limit` pending media items ordered oldest-first.
    pub fn list_pending_media(
        &self,
        limit: usize,
    ) -> Result<Vec<PendingMediaRecord>, CollectorError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT sha256, ext, staged_path, source_path, byte_size, created_at
             FROM pending_media
             ORDER BY created_at ASC, sha256 ASC
             LIMIT ?1",
        )?;

        let rows = stmt.query_map(params![limit as i64], |row| {
            let staged: Option<String> = row.get(2)?;
            let source: Option<String> = row.get(3)?;
            let byte_size: i64 = row.get(4)?;
            Ok(PendingMediaRecord {
                sha256: row.get(0)?,
                ext: row.get(1)?,
                staged_path: staged.map(PathBuf::from),
                source_path: source.map(PathBuf::from),
                byte_size: byte_size.max(0) as u64,
                created_at: row.get(5)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Delete server-acknowledged events from `spool_events`.
    ///
    /// When `acked_seqs` is non-empty, deletes those specific sequence IDs (bounded by
    /// `max_spool_seq` when `max_spool_seq > 0`); when `acked_seqs` is empty and
    /// `max_spool_seq > 0`, deletes all rows with `spool_seq <= max_spool_seq`.
    ///
    /// Whenever the event queue drains to empty, runs `PRAGMA incremental_vacuum;` and
    /// `PRAGMA wal_checkpoint(TRUNCATE);` to reclaim disk space for macOS.
    pub fn ack_events(
        &mut self,
        max_spool_seq: i64,
        acked_seqs: &[i64],
    ) -> Result<usize, CollectorError> {
        let deleted = {
            let tx = self.conn.transaction()?;
            let mut count = 0usize;

            if !acked_seqs.is_empty() {
                let mut stmt = tx.prepare_cached(
                    "DELETE FROM spool_events WHERE spool_seq = ?1",
                )?;
                for &seq in acked_seqs {
                    if max_spool_seq <= 0 || seq <= max_spool_seq {
                        count += stmt.execute(params![seq])?;
                    }
                }
            } else if max_spool_seq > 0 {
                count += tx.execute(
                    "DELETE FROM spool_events WHERE spool_seq <= ?1",
                    params![max_spool_seq],
                )?;
            }

            tx.commit()?;
            count
        };

        let remaining: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM spool_events", [], |r| r.get(0))?;
        if remaining == 0 {
            self.reclaim_space()?;
        }

        Ok(deleted)
    }

    /// Acknowledge uploaded or server-deduplicated media hashes: deletes any transient
    /// staged file in `spool_media/` (never touching original `source_path` files) and
    /// removes the rows from `pending_media`.
    pub fn ack_media(&self, sha256s: &[String]) -> Result<(), CollectorError> {
        if sha256s.is_empty() {
            return Ok(());
        }

        for sha in sha256s {
            let staged_path: Option<Option<String>> = self
                .conn
                .query_row(
                    "SELECT staged_path FROM pending_media WHERE sha256 = ?1",
                    params![sha],
                    |row| row.get(0),
                )
                .optional()?;

            if let Some(Some(path_str)) = staged_path {
                let path = Path::new(&path_str);
                if let Err(err) = fs::remove_file(path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        return Err(CollectorError::Io(err));
                    }
                }
            }

            self.conn.execute(
                "DELETE FROM pending_media WHERE sha256 = ?1",
                params![sha],
            )?;
        }

        Ok(())
    }

    /// Read a persisted collector extraction cursor.
    pub fn get_cursor(
        &self,
        device_id: &str,
        source_shard: &str,
        talker: &str,
    ) -> Result<Option<CollectorCursor>, CollectorError> {
        let res = self
            .conn
            .query_row(
                "SELECT device_id, source_shard, talker, last_local_id, known_row_count
                 FROM collector_cursors
                 WHERE device_id = ?1 AND source_shard = ?2 AND talker = ?3",
                params![device_id, source_shard, talker],
                |row| {
                    Ok(CollectorCursor {
                        device_id: row.get(0)?,
                        source_shard: row.get(1)?,
                        talker: row.get(2)?,
                        last_local_id: row.get(3)?,
                        known_row_count: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(res)
    }

    /// Insert or update a local collector extraction cursor.
    pub fn upsert_cursor(&self, cursor: &CollectorCursor) -> Result<(), CollectorError> {
        self.conn.execute(
            "INSERT INTO collector_cursors (device_id, source_shard, talker, last_local_id, known_row_count)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(device_id, source_shard, talker) DO UPDATE SET
                last_local_id = excluded.last_local_id,
                known_row_count = excluded.known_row_count",
            params![
                cursor.device_id,
                cursor.source_shard,
                cursor.talker,
                cursor.last_local_id,
                cursor.known_row_count,
            ],
        )?;
        Ok(())
    }

    /// Return pending queue counts and total on-disk spool footprint (`collector_spool.db`
    /// + WAL + staged media files).
    pub fn stats(&self) -> Result<SpoolStats, CollectorError> {
        let pending_events: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM spool_events", [], |r| r.get(0))?;
        let pending_media: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM pending_media", [], |r| r.get(0))?;
        let spool_bytes = self.current_spool_bytes()?;

        Ok(SpoolStats {
            pending_events: pending_events.max(0) as usize,
            pending_media: pending_media.max(0) as usize,
            spool_bytes,
        })
    }

    fn reclaim_space(&self) -> Result<(), CollectorError> {
        // PRAGMA incremental_vacuum yields one row per freed page; iterate until SQLITE_DONE
        // so every freelist page is actually released before checkpointing.
        {
            let mut stmt = self.conn.prepare("PRAGMA incremental_vacuum")?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
        }
        {
            let mut stmt = self.conn.prepare("PRAGMA wal_checkpoint(TRUNCATE)")?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
        }
        Ok(())
    }

    fn current_spool_bytes(&self) -> Result<u64, CollectorError> {
        let mut total = file_len_or_zero(&self.db_path)?;
        total = total.saturating_add(file_len_or_zero(&wal_path(&self.db_path))?);

        if self.media_dir.exists() {
            for entry in fs::read_dir(&self.media_dir)? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
        Ok(total)
    }
}

fn wal_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

fn file_len_or_zero(path: &Path) -> Result<u64, CollectorError> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(CollectorError::Io(err)),
    }
}

fn validate_token(val: &str, field: &str) -> Result<(), CollectorError> {
    if val.is_empty()
        || val.contains('/')
        || val.contains('\\')
        || val.contains("..")
        || val.contains('\0')
    {
        return Err(CollectorError::InvalidMedia(format!(
            "invalid {field}: '{val}'"
        )));
    }
    Ok(())
}

fn sanitize_ext(ext: &str) -> Result<String, CollectorError> {
    let trimmed = ext.trim().trim_start_matches('.');
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(CollectorError::InvalidMedia(format!(
            "invalid media extension: '{ext}'"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn set_dir_mode_0700(path: &Path) -> Result<(), CollectorError> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_dir_mode_0700(_path: &Path) -> Result<(), CollectorError> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode_0600(path: &Path) -> Result<(), CollectorError> {
    use std::os::unix::fs::PermissionsExt;
    if path.exists() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_file_mode_0600(_path: &Path) -> Result<(), CollectorError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed ^ 0x9e37_79b9_7f4a_7c15;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.push((x & 0xff) as u8);
        }
        out
    }

    #[test]
    fn spool_enqueue_ack_and_reclaim_space() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = CollectorSpool::open(dir.path(), DEFAULT_SPOOL_MAX_BYTES).unwrap();

        // Enqueue 120 events with incompressible payloads so DB + WAL grows noticeably.
        let mut items = Vec::new();
        for i in 1..=120_i64 {
            items.push(SpoolEventInput {
                event_kind: EvidenceEventKind::WxMsg,
                natural_key: format!("wx:mac:message_0.db:wxid_alice:{i}:100{i}:deadbeef"),
                talker: "wxid_alice".to_string(),
                source_shard: "message_0.db".to_string(),
                source_local_id: i,
                observed_at: 1_700_000_000 + i,
                raw_payload: pseudo_random_bytes(i as u64, 4096),
            });
        }

        let inserted = spool.enqueue_events(&items).unwrap();
        assert_eq!(inserted, 120);

        // Re-enqueuing the same natural_keys must be idempotent.
        let dup_inserted = spool.enqueue_events(&items[..10]).unwrap();
        assert_eq!(dup_inserted, 0);

        let before_stats = spool.stats().unwrap();
        assert_eq!(before_stats.pending_events, 120);
        assert!(
            before_stats.spool_bytes > 200_000,
            "expected grown spool bytes, got {}",
            before_stats.spool_bytes
        );

        // Drain strictly in spool_seq ASC batches.
        let mut prev_seq = 0_i64;
        let mut seen_local_ids = Vec::new();
        loop {
            let batch = spool.peek_serial_batch(40).unwrap();
            if batch.is_empty() {
                break;
            }
            let seqs: Vec<i64> = batch.iter().map(|e| e.spool_seq).collect();
            for rec in &batch {
                assert!(rec.spool_seq > prev_seq, "strict ascending spool_seq");
                prev_seq = rec.spool_seq;
                seen_local_ids.push(rec.source_local_id);
            }
            let max_seq = *seqs.last().unwrap();
            let deleted = spool.ack_events(max_seq, &seqs).unwrap();
            assert_eq!(deleted, batch.len());
        }

        assert_eq!(seen_local_ids, (1..=120_i64).collect::<Vec<_>>());

        let after_stats = spool.stats().unwrap();
        assert_eq!(after_stats.pending_events, 0);
        assert_eq!(
            file_len_or_zero(&wal_path(&dir.path().join(SPOOL_DB_FILENAME))).unwrap(),
            0,
            "WAL file must be truncated to 0 bytes after drain"
        );
        assert!(
            after_stats.spool_bytes < before_stats.spool_bytes / 2,
            "incremental_vacuum + wal_checkpoint(TRUNCATE) must reclaim disk space: before={}, after={}",
            before_stats.spool_bytes,
            after_stats.spool_bytes
        );
    }

    #[test]
    fn spool_caps_media_staging_without_blocking_messages() {
        let dir = tempfile::tempdir().unwrap();
        // Initialize and close once so schema creation is checkpointed before measuring baseline.
        drop(CollectorSpool::open(dir.path(), DEFAULT_SPOOL_MAX_BYTES).unwrap());
        let baseline = file_len_or_zero(&dir.path().join(SPOOL_DB_FILENAME)).unwrap();
        let cap = baseline + 64 * 1024;
        let mut spool = CollectorSpool::open(dir.path(), cap).unwrap();

        // A 32 KiB thumbnail fits within the 64 KiB headroom.
        let small_ok = spool
            .stage_small_media("aaa111", "jpg", &vec![0xAB; 32 * 1024])
            .unwrap();
        assert!(small_ok);
        assert_eq!(spool.stats().unwrap().pending_media, 1);

        // A 40 KiB blob would push total bytes over cap -> returns Ok(false) without error.
        let over_cap = spool
            .stage_small_media("bbb222", "jpg", &vec![0xCD; 40 * 1024])
            .unwrap();
        assert!(!over_cap, "media staging over spool_max_bytes must return Ok(false)");
        assert_eq!(spool.stats().unwrap().pending_media, 1);
        assert!(!spool.media_dir().join("bbb222.jpg").exists());

        // Large media pointer registration still succeeds without duplicating bytes into spool_media/.
        let external_file = dir.path().join("external_video.mp4");
        fs::write(&external_file, b"big video bytes").unwrap();
        spool
            .register_large_media_pointer("ccc333", "mp4", &external_file, 50_000_000)
            .unwrap();
        assert_eq!(spool.stats().unwrap().pending_media, 2);

        // Message events must still enqueue unimpeded even while media staging is at cap.
        let msg_inserted = spool
            .enqueue_events(&[SpoolEventInput {
                event_kind: EvidenceEventKind::WxMsg,
                natural_key: "wx:mac:message_0.db:wxid_bob:1:9001:abcd".to_string(),
                talker: "wxid_bob".to_string(),
                source_shard: "message_0.db".to_string(),
                source_local_id: 1,
                observed_at: 1_700_000_100,
                raw_payload: b"{\"text\":\"must not be dropped\"}".to_vec(),
            }])
            .unwrap();
        assert_eq!(msg_inserted, 1);
        assert_eq!(spool.stats().unwrap().pending_events, 1);

        // Acking staged media deletes the file in spool_media/ and leaves external source intact.
        spool
            .ack_media(&["aaa111".to_string(), "ccc333".to_string()])
            .unwrap();
        assert_eq!(spool.stats().unwrap().pending_media, 0);
        assert!(!spool.media_dir().join("aaa111.jpg").exists());
        assert!(
            external_file.exists(),
            "ack_media must never delete external source_path files"
        );
    }
}
