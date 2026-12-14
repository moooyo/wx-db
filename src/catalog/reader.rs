//! Read-only, request-scoped Catalog snapshots. A WAL transaction is pinned
//! by the first SELECT, not by BEGIN. Never lend the projection connection.
use super::Catalog;
use crate::archive::ArchiveReader;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct ReadLimit {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}
impl ReadLimit {
    pub fn until(deadline: Instant) -> Self {
        Self {
            deadline,
            cancelled: Arc::default(),
        }
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn expired(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }
    pub fn check(&self) -> Result<()> {
        ensure!(!self.expired(), "read expired");
        Ok(())
    }
    fn install(&self, db: &Connection) -> Result<()> {
        db.busy_timeout(Duration::from_millis(100))?;
        let limit = self.clone();
        db.progress_handler(2000, Some(move || limit.expired()));
        Ok(())
    }
}

impl Catalog {
    pub fn sample_wal(&self) -> Result<crate::wal::Sample> {
        crate::wal::sample_connection(&self.db)
    }

    /// Pin this exact generation and cut while the caller still owns its
    /// publication guard. Dropping the private connection releases the cut.
    pub fn read_snapshot(&self, reader: &ArchiveReader, limit: ReadLimit) -> Result<Self> {
        limit.check()?;
        let path = self.db.path().context("catalog has no local path")?;
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        limit.install(&db)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=FILE; PRAGMA query_only=ON; BEGIN DEFERRED;")?;
        let identity = reader.archive().identity();
        let matches: bool = db.query_row(
            "SELECT archive=? AND incarnation=? AND epoch=? AND consumed=? AND name_seq=?
             AND NOT EXISTS(SELECT 1 FROM dirty) FROM state WHERE singleton=1",
            params![
                identity.uid,
                identity.incarnation,
                self.epoch,
                self.consumed()?,
                self.name_seq()?
            ],
            |r| r.get(0),
        )?;
        ensure!(matches, "catalog snapshot unavailable");
        Ok(Self {
            db,
            epoch: self.epoch.clone(),
            limit: Some(limit),
        })
    }
    pub(crate) fn check_limit(&self) -> Result<()> {
        if let Some(limit) = &self.limit {
            limit.check()?;
        }
        Ok(())
    }
}

impl ArchiveReader {
    /// Restrict the private connection only. Object checks remain live: an old
    /// Catalog snapshot must not hide a more recent quarantine.
    pub fn limited(&self, limit: &ReadLimit) -> Result<ArchiveReader> {
        limit.check()?;
        let reader = self.archive().reader()?;
        limit.install(&reader.0.db)?;
        Ok(reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Archive;

    #[test]
    fn expired_snapshot_rejects_open_and_interrupts_sql_without_poisoning_projection() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let a = Archive::init(temp.path(), "lab")?;
        let reader = a.reader()?;
        let c = Catalog::open(&a)?;
        assert!(c
            .read_snapshot(&reader, ReadLimit::until(Instant::now()))
            .is_err());
        let limit = ReadLimit::until(Instant::now() + Duration::from_secs(1));
        let view = c.read_snapshot(&reader, limit.clone())?;
        assert!(view.db.is_readonly(rusqlite::DatabaseName::Main)?);
        assert!(view.db.execute("DELETE FROM state", []).is_err());
        limit.cancel();
        let error=view.db.query_row("WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<1000000) SELECT sum(x) FROM n",[],|r|r.get::<_,i64>(0)).unwrap_err();
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::OperationInterrupted)
        );
        drop(view);
        assert_eq!(c.consumed()?, 0);
        Ok(())
    }
}
