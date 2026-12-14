use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension};
use wx_core::EvidenceEventKind;

use crate::error::StoreError;
use crate::layout::set_file_mode_0600;
use crate::migrations::EVIDENCE_SCHEMA_V1;

/// New event queued for append-only persistence into `evidence.db`.
#[derive(Debug, Clone)]
pub struct NewEvidenceEvent {
    pub event_kind: EvidenceEventKind,
    pub natural_key: String,
    pub source_device: Option<String>,
    pub observed_at: i64,
    pub raw_payload: Vec<u8>,
}

/// Decompressed event read back from `evidence.db`.
#[derive(Debug, Clone)]
pub struct EvidenceRecord {
    pub seq: i64,
    pub event_kind: EvidenceEventKind,
    pub natural_key: String,
    pub source_device: Option<String>,
    pub observed_at: i64,
    pub payload: Vec<u8>,
}

/// Per-device, per-shard, per-talker physical extraction watermark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestCursor {
    pub device_id: String,
    pub source_shard: String,
    pub talker: String,
    pub last_local_id: i64,
    pub hot_window_checked: i64,
    pub known_row_count: i64,
}

/// Native SQLite handle for `evidence.db` (cold append-only source of truth).
pub struct EvidenceStore {
    conn: Connection,
}

impl EvidenceStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        configure_native_sqlite(&conn)?;
        conn.execute_batch(EVIDENCE_SCHEMA_V1)?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![now_unix()],
        )?;
        set_file_mode_0600(path)?;
        Ok(Self { conn })
    }

    /// Append a batch of events inside a single SQLite transaction.
    ///
    /// Duplicates matching `(event_kind, natural_key)` are silently ignored, making
    /// network retries and crash recovery strictly idempotent. Returns the number of
    /// newly inserted rows and the latest global `seq`.
    pub fn append_events(&mut self, events: &[NewEvidenceEvent]) -> Result<(usize, i64), StoreError> {
        let tx = self.conn.transaction()?;
        let mut inserted = 0usize;

        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO evidence_events
                 (event_kind, natural_key, source_device, observed_at, dict_id, payload_blob)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
            )?;

            for ev in events {
                let compressed = zstd::encode_all(ev.raw_payload.as_slice(), 3)
                    .map_err(|e| StoreError::Zstd(e.to_string()))?;
                let changed = stmt.execute(params![
                    ev.event_kind.as_str(),
                    ev.natural_key,
                    ev.source_device,
                    ev.observed_at,
                    compressed,
                ])?;
                inserted += changed;
            }
        }

        let latest_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM evidence_events",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok((inserted, latest_seq))
    }

    /// Read events with `seq > after_seq` in strictly ascending causal order.
    pub fn read_events_after(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<EvidenceRecord>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT seq, event_kind, natural_key, source_device, observed_at, payload_blob
             FROM evidence_events
             WHERE seq > ?1
             ORDER BY seq ASC
             LIMIT ?2",
        )?;

        let rows = stmt.query_map(params![after_seq, limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })?;

        let mut out = Vec::new();
        for item in rows {
            let (seq, kind_str, natural_key, source_device, observed_at, blob) = item?;
            let event_kind = EvidenceEventKind::from_str_checked(&kind_str).ok_or_else(|| {
                StoreError::InvalidData(format!("unknown event_kind '{kind_str}' at seq {seq}"))
            })?;
            let payload =
                zstd::decode_all(blob.as_slice()).map_err(|e| StoreError::Zstd(e.to_string()))?;
            out.push(EvidenceRecord {
                seq,
                event_kind,
                natural_key,
                source_device,
                observed_at,
                payload,
            });
        }
        Ok(out)
    }

    pub fn latest_seq(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM evidence_events",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn total_events(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM evidence_events", [], |r| r.get(0))?)
    }

    pub fn get_cursor(
        &self,
        device_id: &str,
        source_shard: &str,
        talker: &str,
    ) -> Result<Option<IngestCursor>, StoreError> {
        self.conn
            .query_row(
                "SELECT device_id, source_shard, talker, last_local_id, hot_window_checked, known_row_count
                 FROM ingest_cursors
                 WHERE device_id = ?1 AND source_shard = ?2 AND talker = ?3",
                params![device_id, source_shard, talker],
                |row| {
                    Ok(IngestCursor {
                        device_id: row.get(0)?,
                        source_shard: row.get(1)?,
                        talker: row.get(2)?,
                        last_local_id: row.get(3)?,
                        hot_window_checked: row.get(4)?,
                        known_row_count: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn upsert_cursor(&self, cursor: &IngestCursor) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO ingest_cursors
             (device_id, source_shard, talker, last_local_id, hot_window_checked, known_row_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (device_id, source_shard, talker) DO UPDATE SET
               last_local_id = excluded.last_local_id,
               hot_window_checked = excluded.hot_window_checked,
               known_row_count = excluded.known_row_count",
            params![
                cursor.device_id,
                cursor.source_shard,
                cursor.talker,
                cursor.last_local_id,
                cursor.hot_window_checked,
                cursor.known_row_count,
            ],
        )?;
        Ok(())
    }

    pub fn quick_integrity_check(&self) -> Result<bool, StoreError> {
        let res: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        Ok(res.eq_ignore_ascii_case("ok"))
    }
}

pub(crate) fn configure_native_sqlite(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;
         PRAGMA mmap_size = 268435456;",
    )?;
    Ok(())
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Create an atomic, WAL-consistent, defragmented online snapshot of any SQLite DB via `VACUUM INTO`.
pub fn vacuum_db_into(src: &Path, dst: &Path) -> Result<(), StoreError> {
    if dst.exists() {
        std::fs::remove_file(dst)?;
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(src)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let dst_str = dst
        .to_str()
        .ok_or_else(|| StoreError::InvalidData("non-utf8 backup destination path".into()))?;
    conn.execute("VACUUM INTO ?1", params![dst_str])?;
    set_file_mode_0600(dst)?;
    Ok(())
}
