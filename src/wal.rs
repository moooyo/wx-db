//! Non-blocking SQLite WAL checkpoint sampling.
//!
//! Uses `PRAGMA wal_checkpoint(PASSIVE)` so sampling never waits on readers or
//! writers and never truncates the WAL file.
use crate::{journal::schema::now_unix_ms, Archive};
use anyhow::{bail, ensure, Result};
use rusqlite::{Connection, DatabaseName};
use serde::Serialize;

/// Point-in-time observation returned by a passive WAL checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Sample {
    pub sampled_ms: i64,
    pub busy: bool,
    pub log_frames: u64,
    pub checkpointed_frames: u64,
    pub pending_frames: u64,
}

/// Sample WAL checkpoint progress on an open SQLite connection using
/// `PRAGMA wal_checkpoint(PASSIVE)`.
///
/// Never blocks waiting for concurrent readers or writers and never truncates
/// the WAL file. Returns an error if the connection is query-only, not in WAL
/// mode, or blocked before the WAL could be inspected (to avoid falsely
/// reporting zero backlog).
pub(crate) fn sample_connection(db: &Connection) -> Result<Sample> {
    ensure!(
        !db.is_readonly(DatabaseName::Main)?,
        "cannot sample WAL checkpoint on a read-only connection"
    );
    let query_only: i64 = db.query_row("PRAGMA query_only", [], |r| r.get(0))?;
    ensure!(
        query_only == 0,
        "cannot sample WAL checkpoint on a query-only connection"
    );

    let (busy, log, checkpointed): (i64, i64, i64) =
        db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    let sampled_ms = now_unix_ms();

    if log == -1 && checkpointed == -1 {
        if busy != 0 {
            bail!("WAL checkpoint blocked before inspecting WAL");
        }
        let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "database is not in WAL mode"
        );
        return Ok(Sample {
            sampled_ms,
            busy: false,
            log_frames: 0,
            checkpointed_frames: 0,
            pending_frames: 0,
        });
    }

    ensure!(
        log >= 0 && checkpointed >= 0 && checkpointed <= log,
        "unexpected wal_checkpoint(PASSIVE) result: ({busy}, {log}, {checkpointed})"
    );
    let log_frames = log as u64;
    let checkpointed_frames = checkpointed as u64;
    Ok(Sample {
        sampled_ms,
        busy: busy != 0,
        log_frames,
        checkpointed_frames,
        pending_frames: log_frames - checkpointed_frames,
    })
}

/// Sample WAL checkpoint progress on the archive's authoritative connection.
pub fn sample(archive: &Archive) -> Result<Sample> {
    sample_connection(&archive.db)
}

impl Archive {
    /// Connection-local write activity, not a durable fact or publication cut.
    /// Includes claim, quarantine and maintenance changes without a new fact.
    pub fn total_changes(&self) -> u64 {
        self.db.total_changes()
    }

    /// Sample WAL checkpoint progress on this archive connection.
    pub fn sample_wal(&self) -> Result<Sample> {
        sample(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, OpenFlags};
    use serde_json::json;

    fn make_fact(i: usize) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "uid": format!("fact-{i}"),
            "account": "acct",
            "producer": "prod",
            "generation": "gen-1",
            "stream": "room:1",
            "record": format!("rec-{i}"),
            "version": 1,
            "observed": 1_700_000_000_000i64 + i as i64,
            "payload": {"body": "x".repeat(4096)}
        }))
        .unwrap()
    }

    #[test]
    fn no_wal_frames_reported_accurately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x INT);")
                .unwrap();
        }
        // After a clean close, SQLite removes the -wal file; reopening has no WAL frames.
        let db = Connection::open(&path).unwrap();
        let s = sample_connection(&db).unwrap();
        assert!(!s.busy);
        assert_eq!(s.log_frames, 0);
        assert_eq!(s.checkpointed_frames, 0);
        assert_eq!(s.pending_frames, 0);
        assert!(s.sampled_ms > 0);
    }

    #[test]
    fn archive_sample_tracks_reader_backlog_and_catchup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("archive");
        let mut archive = Archive::init(&root, "acct").unwrap();

        // Initial clean sample works via both free function and method.
        let initial = sample(&archive).unwrap();
        assert!(!initial.busy);
        assert_eq!(initial.pending_frames, 0);
        assert_eq!(initial.checkpointed_frames, initial.log_frames);

        // Write a first batch into WAL, then pin a reader snapshot at that point.
        let first_batch: Vec<Vec<u8>> = (0..4).map(make_fact).collect();
        assert_eq!(archive.append(&first_batch).unwrap().inserted, 4);

        let reader =
            Connection::open_with_flags(root.join("archive.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 4);

        // Write more facts past the reader's snapshot so passive checkpoint stops early.
        let second_batch: Vec<Vec<u8>> = (4..20).map(make_fact).collect();
        assert_eq!(archive.append(&second_batch).unwrap().inserted, 16);

        let blocked = archive.sample_wal().unwrap();
        assert!(blocked.log_frames > 0);
        assert!(blocked.checkpointed_frames > 0);
        assert!(blocked.pending_frames > 0);
        assert_eq!(
            blocked.pending_frames,
            blocked.log_frames - blocked.checkpointed_frames
        );

        // Release the reader snapshot and verify passive checkpoint catches up.
        reader.execute_batch("COMMIT;").unwrap();
        drop(reader);

        let caught_up = sample(&archive).unwrap();
        assert!(!caught_up.busy);
        assert_eq!(caught_up.pending_frames, 0);
        assert_eq!(caught_up.checkpointed_frames, caught_up.log_frames);
        assert!(caught_up.log_frames >= blocked.log_frames);
    }

    #[test]
    fn rejects_query_only_non_wal_and_active_write_tx() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("archive");
        let archive = Archive::init(&root, "acct").unwrap();
        let reader = archive.reader().unwrap();
        assert!(sample(reader.archive()).is_err());

        let ro_db =
            Connection::open_with_flags(root.join("archive.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        assert!(sample_connection(&ro_db).is_err());

        let non_wal = Connection::open_in_memory().unwrap();
        assert!(sample_connection(&non_wal).is_err());

        // An open write transaction on the same connection prevents checkpointing;
        // must fail rather than falsely reporting zero backlog.
        let tx_db = Connection::open(dir.path().join("tx.db")).unwrap();
        tx_db
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x INT);")
            .unwrap();
        tx_db
            .execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (1);")
            .unwrap();
        assert!(sample_connection(&tx_db).is_err());
        tx_db.execute_batch("COMMIT;").unwrap();
        let ok = sample_connection(&tx_db).unwrap();
        assert!(!ok.busy);
        assert_eq!(ok.pending_frames, 0);
    }

    #[test]
    fn sample_serializes_expected_fields_and_is_copy() {
        let s = Sample {
            sampled_ms: 1_700_000_000_000,
            busy: true,
            log_frames: 10,
            checkpointed_frames: 4,
            pending_frames: 6,
        };
        let copy: Sample = s;
        assert_eq!(s, copy);
        let value = serde_json::to_value(s).unwrap();
        assert_eq!(
            value,
            json!({
                "sampled_ms": 1_700_000_000_000i64,
                "busy": true,
                "log_frames": 10,
                "checkpointed_frames": 4,
                "pending_frames": 6
            })
        );
    }
}
