//! Bounded verification for a single local object store. Hashing runs outside
//! SQLite; only the archive owner can commit the observations and cursor.
use crate::{
    archive::ArchiveReader,
    custody::sync,
    journal::schema::now_unix_ms,
    recovery::{object_path, transfer, Object},
    vault, Archive,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::Serialize;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(crate) const MARKER: &str = ".store";
pub(crate) fn bind_store(root: &Path, incarnation: &str) -> Result<()> {
    let dir = root.join("objects");
    fs::create_dir_all(&dir)?;
    ensure!(!dir.is_symlink(), "unexpected store link");
    let mut marker = File::create_new(dir.join(MARKER))?;
    marker.write_all(incarnation.as_bytes())?;
    marker.sync_all()?;
    sync(&dir)?;
    sync(root)
}

fn check_store(root: &Path, incarnation: &str) -> Result<()> {
    let dir = root.join("objects");
    let marker = dir.join(MARKER);
    ensure!(
        fs::symlink_metadata(&dir)?.is_dir() && fs::symlink_metadata(&marker)?.is_file(),
        "invalid store directory or marker"
    );
    let mut value = Vec::new();
    File::open(marker)?.take(37).read_to_end(&mut value)?;
    ensure!(value == incarnation.as_bytes(), "wrong local object store");
    Ok(())
}

pub(crate) fn reset_local(db: &Connection) -> Result<()> {
    db.execute(
        "UPDATE local_copies SET generation=1,version=1 WHERE generation<>1 OR version<>1",
        [],
    )?;
    db.execute("UPDATE maintenance SET health_revision=0,cycle=0,through=0,cursor=0,faults=0,errors=0,checked_ms=0",[])?;
    Ok(())
}

pub(crate) fn check_portable(db: &Connection) -> Result<()> {
    ensure!(
        progress(db)? == Progress::default()
            && db.query_row(
                "SELECT count(*)=1 AND max(health_revision)=0 FROM maintenance",
                [],
                |r| r.get::<_, bool>(0)
            )?,
        "unexpected source maintenance state"
    );
    ensure!(
        !db.prepare("SELECT 1 FROM local_copies WHERE generation<>1 OR version<>1 LIMIT 1")?
            .exists([])?,
        "unexpected source replica state"
    );
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Clone, Copy)]
pub struct Progress {
    pub cycle: u64,
    pub through: u64,
    pub cursor: u64,
    pub faults: u64,
    pub errors: u64,
    pub checked_ms: i64,
}
#[derive(Debug, Serialize)]
pub struct Status {
    pub store_available: bool,
    pub health_revision: i64,
    pub quarantined: u64,
    pub progress: Progress,
}
#[derive(Debug, Serialize)]
pub struct Report {
    pub checked: usize,
    pub bytes_read: u64,
    pub damaged: Vec<String>,
    pub missing: Vec<String>,
    pub inconclusive: Vec<String>,
    pub cycle_finished: bool,
    pub status: Status,
}

fn read_progress(row: &rusqlite::Row<'_>) -> rusqlite::Result<Progress> {
    Ok(Progress {
        cycle: row.get(0)?,
        through: row.get(1)?,
        cursor: row.get(2)?,
        faults: row.get(3)?,
        errors: row.get(4)?,
        checked_ms: row.get(5)?,
    })
}
fn progress(db: &Connection) -> Result<Progress> {
    Ok(db.query_row(
        "SELECT cycle,through,cursor,faults,errors,checked_ms FROM maintenance WHERE singleton=1",
        [],
        read_progress,
    )?)
}

struct Task {
    revision: u64,
    generation: u64,
    version: u64,
    object: Object,
}

/// Neither file names nor observations are accepted from clients.
pub struct Plan {
    root: PathBuf,
    incarnation: String,
    before: Progress,
    active: Progress,
    tasks: Vec<Task>,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    ctime: i64,
    nanos: i64,
    mode: u32,
}
fn stamp(path: &Path) -> io::Result<Option<Stamp>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(Some(Stamp {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            ctime: m.ctime(),
            nanos: m.ctime_nsec(),
            mode: m.mode(),
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

enum Outcome {
    Verified,
    Missing,
    Damaged,
    Inconclusive,
}
struct Observation {
    outcome: Outcome,
    stamp: Option<Stamp>,
    bytes: u64,
}

fn verify(path: &Path, object: &Object) -> Result<Observation> {
    let before = stamp(path)?;
    let mut bytes = 0;
    let outcome = match &before {
        None => Outcome::Missing,
        Some(m) if m.size != object.bytes || !fs::symlink_metadata(path)?.is_file() => {
            Outcome::Damaged
        }
        Some(_) => {
            let actual = transfer(
                File::open(path)?.take(object.bytes.saturating_add(1)),
                io::sink(),
            )?;
            bytes = actual.bytes;
            if actual == *object {
                Outcome::Verified
            } else {
                Outcome::Damaged
            }
        }
    };
    ensure!(stamp(path)? == before, "copy changed during verification");
    Ok(Observation {
        outcome,
        stamp: before,
        bytes,
    })
}

pub struct Batch {
    plan: Plan,
    observations: Vec<Observation>,
}
impl Plan {
    pub fn check(self) -> Result<Batch> {
        check_store(&self.root, &self.incarnation)?;
        let mut observations = Vec::with_capacity(self.tasks.len());
        for task in &self.tasks {
            let path = object_path(&self.root, &task.object.hash)?;
            observations.push(verify(&path, &task.object).unwrap_or(Observation {
                outcome: Outcome::Inconclusive,
                stamp: None,
                bytes: 0,
            }));
        }
        check_store(&self.root, &self.incarnation)?;
        Ok(Batch {
            plan: self,
            observations,
        })
    }
}

impl ArchiveReader {
    pub fn scrub_status(&self) -> Result<Status> {
        self.0.scrub_status()
    }
    pub fn plan_scrub(&self, limit: usize, budget: u64) -> Result<Plan> {
        self.0.plan_scrub(limit, budget)
    }
}
impl Archive {
    pub fn store_available(&self) -> bool {
        self.require_store().is_ok()
    }
    pub(crate) fn require_store(&self) -> Result<()> {
        check_store(&self.root, &self.identity().incarnation)
            .context("object store unavailable; check the original volume")
    }
    pub fn scrub_status(&self) -> Result<Status> {
        let store_available = self.store_available();
        Ok(self.db.query_row(
            "SELECT cycle,through,cursor,faults,errors,checked_ms,health_revision,
            (SELECT count(*) FROM quarantined_objects) FROM maintenance WHERE singleton=1",
            [],
            |r| {
                Ok(Status {
                    store_available,
                    health_revision: r.get(6)?,
                    quarantined: r.get(7)?,
                    progress: read_progress(r)?,
                })
            },
        )?)
    }
    /// A new cycle freezes the publication high-water mark. One oversized file
    /// may exceed the soft byte budget so a large original can never starve.
    pub fn plan_scrub(&self, limit: usize, budget: u64) -> Result<Plan> {
        ensure!(
            (1..=256).contains(&limit) && budget > 0,
            "expected 1..256 objects and a positive byte budget"
        );
        self.require_store()?;
        let before = progress(&self.db)?;
        let head = self.object_revision()? as u64;
        ensure!(before.through <= head, "invalid scrub cut");
        let active = if before.cursor == before.through && head > 0 {
            Progress {
                cycle: before.cycle + 1,
                through: head,
                ..Default::default()
            }
        } else {
            before
        };
        let mut stmt=self.db.prepare("SELECT p.revision,b.digest,p.bytes,c.generation,c.version
            FROM blob_publications p JOIN blob_identities b USING(blob_id) JOIN local_copies c USING(blob_id)
            WHERE p.revision>? AND p.revision<=? ORDER BY p.revision LIMIT ?")?;
        let mut rows = stmt.query(params![active.cursor, active.through, limit])?;
        let mut tasks = Vec::new();
        let mut total = 0u64;
        while let Some(row) = rows.next()? {
            let revision = row.get(0)?;
            ensure!(
                revision == active.cursor + 1 + tasks.len() as u64,
                "nonconsecutive publication or missing replica metadata"
            );
            let bytes = row.get(2)?;
            if !tasks.is_empty() && total.saturating_add(bytes) > budget {
                break;
            }
            total = total.checked_add(bytes).context("batch length overflow")?;
            tasks.push(Task {
                revision,
                generation: row.get(3)?,
                version: row.get(4)?,
                object: Object {
                    hash: hex::encode(row.get::<_, Vec<u8>>(1)?),
                    bytes,
                },
            });
        }
        ensure!(
            !tasks.is_empty() || active.cursor == active.through,
            "missing publication in scrub range"
        );
        Ok(Plan {
            root: self.root.clone(),
            incarnation: self.identity().incarnation.clone(),
            before,
            active,
            tasks,
        })
    }
    /// Reject obsolete evidence as a whole; do not advance past the raced item.
    /// A background pass may withhold bytes but cannot silently clear quarantine.
    pub fn apply_scrub(&mut self, batch: Batch) -> Result<Report> {
        let _space = self.reserve(crate::capacity::Work::Facts, 1024 * 1024)?;
        let Batch { plan, observations } = batch;
        self.require_store()?;
        ensure!(
            plan.incarnation == self.identity().incarnation && plan.root == self.root,
            "wrong scrub owner"
        );
        let mut p = plan.active;
        let mut damaged = vec![];
        let mut missing = vec![];
        let mut inconclusive = vec![];
        let mut bytes_read = 0u64;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(progress(&tx)? == plan.before, "superseded scrub batch");
        for (task, observed) in plan.tasks.iter().zip(observations) {
            let h = &task.object.hash;
            let current=tx.prepare_cached("SELECT 1 FROM blob_publications p JOIN blob_identities b USING(blob_id)
                JOIN local_copies c USING(blob_id) WHERE p.revision=? AND b.digest=? AND p.bytes=? AND c.generation=? AND c.version=?")?
                .exists(params![task.revision,hex::decode(h)?,task.object.bytes,task.generation,task.version])?;
            ensure!(current, "stale replica verification");
            if !matches!(observed.outcome, Outcome::Inconclusive) {
                ensure!(
                    stamp(&object_path(&self.root, h)?)? == observed.stamp,
                    "file changed before scrub commit"
                );
            }
            match observed.outcome {
                Outcome::Verified => {}
                Outcome::Missing => {
                    vault::quarantine(&tx, h, "missing")?;
                    missing.push(h.clone());
                }
                Outcome::Damaged => {
                    vault::quarantine(&tx, h, "damaged")?;
                    damaged.push(h.clone());
                }
                Outcome::Inconclusive => inconclusive.push(h.clone()),
            }
            bytes_read = bytes_read.saturating_add(observed.bytes);
            p.cursor = task.revision;
        }
        if !plan.tasks.is_empty() {
            p.faults += (missing.len() + damaged.len()) as u64;
            p.errors += inconclusive.len() as u64;
            p.checked_ms = now_unix_ms();
            tx.execute("UPDATE maintenance SET cycle=?,through=?,cursor=?,faults=?,errors=?,checked_ms=? WHERE singleton=1",params![p.cycle,p.through,p.cursor,p.faults,p.errors,p.checked_ms])?;
        }
        check_store(&self.root, &plan.incarnation)?;
        tx.commit()?;
        Ok(Report {
            checked: plan.tasks.len(),
            bytes_read,
            damaged,
            missing,
            inconclusive,
            cycle_finished: p.cycle > 0 && p.cursor == p.through,
            status: self.scrub_status()?,
        })
    }
    pub fn scrub(&mut self, limit: usize, budget: u64) -> Result<Report> {
        let batch = self.plan_scrub(limit, budget)?.check()?;
        self.apply_scrub(batch)
    }
}
