//! The only authoritative database. Appending facts never calls a parser, indexer or service.
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const FORMAT: i64 = 6;
const MAGIC: i64 = 0x57584442;
const MAX_FACT: usize = 16 * 1024 * 1024;
const SCHEMA: &str = r#"
CREATE TABLE identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), uid TEXT NOT NULL, account TEXT NOT NULL, incarnation TEXT NOT NULL) STRICT;
CREATE TABLE facts(
 seq INTEGER PRIMARY KEY, uid TEXT NOT NULL UNIQUE, producer TEXT NOT NULL,
 generation TEXT NOT NULL, stream TEXT NOT NULL, record TEXT NOT NULL,
 version INTEGER NOT NULL CHECK(version>0), observed INTEGER NOT NULL,
 raw BLOB NOT NULL, UNIQUE(producer,generation,stream,record,version)
) STRICT;
CREATE INDEX by_stream ON facts(stream,seq);
CREATE TRIGGER immutable_update BEFORE UPDATE ON facts BEGIN SELECT RAISE(ABORT,'immutable fact'); END;
CREATE TRIGGER immutable_delete BEFORE DELETE ON facts BEGIN SELECT RAISE(ABORT,'immutable fact'); END;
CREATE TABLE object_revisions(singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL CHECK(revision>=0)) STRICT;
"#;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Fact {
    pub uid: String,
    pub account: String,
    pub producer: String,
    pub generation: String,
    pub stream: String,
    pub record: String,
    pub version: i64,
    pub observed: i64,
    pub payload: Value,
}
impl Fact {
    pub fn parse(raw: &[u8]) -> Result<Self> {
        ensure!(raw.len() <= MAX_FACT, "fact exceeds size budget");
        ensure!(
            !raw.contains(&b'\n') && !raw.contains(&b'\r'),
            "expected single-line JSON"
        );
        let f: Self = serde_json::from_slice(raw).context("invalid fact envelope")?;
        for s in [
            &f.uid,
            &f.account,
            &f.producer,
            &f.generation,
            &f.stream,
            &f.record,
        ] {
            validate_name(s)?;
        }
        ensure!(
            f.version > 0 && f.payload.is_object(),
            "invalid record version or payload"
        );
        Ok(f)
    }
    pub fn anchor(&self) -> String {
        anchor(&[
            &self.account,
            &self.producer,
            &self.generation,
            &self.stream,
            &self.record,
        ])
    }
}
pub(crate) fn validate_name(s: &str) -> Result<()> {
    ensure!(
        !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control),
        "empty, oversized or invalid identifier"
    );
    Ok(())
}
pub(crate) fn anchor(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"wx-db:anchor:1");
    for s in parts {
        hash.update((s.len() as u64).to_be_bytes());
        hash.update(s.as_bytes());
    }
    hex::encode(hash.finalize())
}
#[derive(Deserialize, Serialize, Debug)]
pub struct Receipt {
    pub archive: String,
    pub incarnation: String,
    pub accepted: Vec<String>,
    pub inserted: usize,
    pub head: i64,
}
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uid: String,
    pub account: String,
    pub incarnation: String,
}

pub struct Archive {
    pub(crate) root: PathBuf,
    pub(crate) db: Connection,
    identity: Identity,
    _owner: File,
    // The owner never reclaims an original automatically. A protection pass
    // pins this single store against the only operation replacing live bytes.
    pub(crate) budget: Option<crate::capacity::Budget>,
    pub(crate) copy_fence: std::sync::Arc<std::sync::RwLock<()>>,
}

/// A separate, read-only SQLite connection for snapshots and media reads inside
/// the owning process. The cloned descriptor keeps the owner lock alive.
pub struct ArchiveReader(pub(crate) Archive);
impl ArchiveReader {
    /// Shared access to the query-only archive for independent projection workers.
    pub fn archive(&self) -> &Archive {
        &self.0
    }

    pub fn head(&self) -> Result<i64> {
        self.0.head()
    }
    pub fn store_available(&self) -> bool {
        self.0.store_available()
    }
    pub fn object(&self, hash: &str) -> Result<File> {
        self.0.object(hash)
    }
}
impl Archive {
    pub fn reader(&self) -> Result<ArchiveReader> {
        let db = Connection::open_with_flags(
            self.root.join("archive.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
        ensure!(
            read_identity(&db)? == self.identity,
            "archive changed while opening reader"
        );
        Ok(ArchiveReader(Archive {
            root: self.root.clone(),
            identity: self.identity.clone(),
            db,
            _owner: self._owner.try_clone()?,
            budget: self.budget.clone(),
            copy_fence: self.copy_fence.clone(),
        }))
    }
}

pub(crate) fn configure(c: &Connection, permanent: bool) -> Result<()> {
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    c.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL;")?;
    c.pragma_update(
        None,
        "synchronous",
        if permanent { "FULL" } else { "NORMAL" },
    )?;
    if permanent {
        c.pragma_update(None, "fullfsync", true)?;
    } else {
        // Bounded page cache for random anchor updates; avoid a checkpoint per room.
        c.execute_batch("PRAGMA cache_size=-65536; PRAGMA mmap_size=268435456; PRAGMA wal_autocheckpoint=16384;")?;
    }
    let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    let sync: i64 = c.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
    ensure!(
        mode == "wal" && sync == if permanent { 2 } else { 1 },
        "required SQLite settings unavailable"
    );
    Ok(())
}

pub(crate) fn new_dir(root: &Path) -> Result<()> {
    if root.try_exists()? {
        ensure!(
            root.is_dir() && !root.is_symlink() && fs::read_dir(root)?.next().is_none(),
            "destination must be empty"
        );
    } else {
        fs::create_dir_all(root)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
pub(crate) fn lock(root: &Path) -> Result<File> {
    let f = File::open(root)?;
    f.try_lock().context("archive is busy")?;
    Ok(f)
}
pub(crate) fn read_identity(c: &Connection) -> Result<Identity> {
    let app: i64 = c.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    ensure!(
        app == MAGIC && version == FORMAT,
        "not a recognized current archive"
    );
    let i: Identity = c.query_row(
        "SELECT uid,account,incarnation FROM identity WHERE singleton=1",
        [],
        |r| {
            Ok(Identity {
                uid: r.get(0)?,
                account: r.get(1)?,
                incarnation: r.get(2)?,
            })
        },
    )?;
    validate_name(&i.account)?;
    Uuid::parse_str(&i.uid)?;
    Uuid::parse_str(&i.incarnation)?;
    c.prepare(
        "SELECT seq,uid,producer,generation,stream,record,version,observed,raw FROM facts LIMIT 0",
    )?;
    crate::vault::check_schema(c)?;
    c.prepare("SELECT producer,generation,namespace,source_schema FROM source_bindings LIMIT 0")?;
    let rev: i64 = c.query_row(
        "SELECT revision FROM object_revisions WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    ensure!(rev >= 0, "invalid object publication revision");
    Ok(i)
}
impl Archive {
    pub fn init(root: &Path, account: &str) -> Result<Self> {
        validate_name(account)?;
        new_dir(root)?;
        let owner = lock(root)?;
        ensure!(fs::read_dir(root)?.next().is_none(), "destination changed");
        let mut db = Connection::open(root.join("archive.db"))?;
        configure(&db, true)?;
        let tx = db.transaction()?;
        tx.pragma_update(None, "application_id", MAGIC)?;
        tx.pragma_update(None, "user_version", FORMAT)?;
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(crate::provenance::SCHEMA)?;
        crate::vault::initialize(&tx)?;
        tx.execute(
            "INSERT INTO identity VALUES(1,?1,?2,?3)",
            params![
                Uuid::new_v4().to_string(),
                account,
                Uuid::new_v4().to_string()
            ],
        )?;
        tx.execute("INSERT INTO object_revisions VALUES(1,0)", [])?;
        tx.commit()?;
        let identity = read_identity(&db)?;
        crate::scrub::bind_store(root, &identity.incarnation)?;
        owner.sync_all()?;
        Ok(Self {
            root: root.to_owned(),
            db,
            identity,
            _owner: owner,
            budget: None,
            copy_fence: Default::default(),
        })
    }
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_with_budget(root, None)
    }

    /// Activate the service admission policy before replaying any sealed installs.
    pub fn open_owner(root: &Path, reserve: u64) -> Result<Self> {
        Self::open_with_budget(root, Some(reserve))
    }

    fn open_with_budget(root: &Path, reserve: Option<u64>) -> Result<Self> {
        ensure!(
            root.is_dir() && !root.is_symlink(),
            "expected an archive directory"
        );
        let owner = lock(root)?;
        let path = root.join("archive.db");
        ensure!(
            path.is_file() && !path.is_symlink(),
            "missing archive; initialize explicitly"
        );
        let probe = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let identity = read_identity(&probe)?;
        drop(probe);
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        ensure!(
            identity == read_identity(&db)?,
            "identity changed while opening"
        );
        configure(&db, true)?;
        let mut archive = Self {
            root: root.to_owned(),
            db,
            identity,
            _owner: owner,
            budget: None,
            copy_fence: Default::default(),
        };
        if let Some(bytes) = reserve {
            archive.enable_admission(bytes)?;
        }
        if archive.store_available() && archive.pending_installs()? > 0 {
            let _recovery = archive.reserve(crate::capacity::Work::Facts, 1024 * 1024)?;
            archive.resume_installs()?;
        }
        Ok(archive)
    }
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
    pub fn head(&self) -> Result<i64> {
        head(&self.db)
    }
    pub fn object_revision(&self) -> Result<i64> {
        object_revision(&self.db)
    }
    pub fn health_revision(&self) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT health_revision FROM maintenance WHERE singleton=1",
            [],
            |r| r.get(0),
        )?)
    }
    pub fn coverage_revision(&self) -> Result<i64> {
        coverage_revision(&self.db)
    }
    pub fn append(&mut self, lines: &[Vec<u8>]) -> Result<Receipt> {
        self.append_batch(lines, false)
    }

    pub(crate) fn append_recovery_event(&mut self, fact: &Fact) -> Result<()> {
        ensure!(
            fact.producer == "owner-recovery" && fact.generation == self.identity.incarnation,
            "wrong recovery authority"
        );
        self.append_batch(&[serde_json::to_vec(fact)?], true)?;
        Ok(())
    }

    fn append_batch(&mut self, lines: &[Vec<u8>], local_recovery: bool) -> Result<Receipt> {
        ensure!(
            lines.len() <= 1024 && lines.iter().map(Vec::len).sum::<usize>() <= 32 * 1024 * 1024,
            "batch exceeds budget"
        );
        let bytes = lines.iter().map(|line| line.len() as u64).sum::<u64>();
        let _space = self.reserve(crate::capacity::Work::Facts, bytes * 4 + 1024 * 1024)?;
        let mut accepted = Vec::with_capacity(lines.len());
        let mut inserted = 0;
        let tx = self.db.transaction()?;
        for raw in lines {
            let f = Fact::parse(raw)?;
            ensure!(f.account == self.identity.account, "account mismatch");
            crate::provenance::bind(&tx, &f, raw)?;
            let n = tx
                .prepare_cached(
                    "INSERT INTO facts(uid,producer,generation,stream,record,version,observed,raw)
                 VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(uid) DO NOTHING
                 ON CONFLICT(producer,generation,stream,record,version) DO NOTHING",
                )?
                .execute(params![
                    f.uid,
                    f.producer,
                    f.generation,
                    f.stream,
                    f.record,
                    f.version,
                    f.observed,
                    raw
                ])?;
            if n == 0 {
                use crate::provenance::Conflict;
                let equal: Option<bool> = tx
                    .query_row(
                        "SELECT raw=? FROM facts WHERE uid=?",
                        params![raw, f.uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                match equal {
                    Some(true) => {}
                    Some(false) => bail!(Conflict::Uid(f.uid)),
                    None => {
                        let collision:bool=tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM facts WHERE producer=? AND generation=? AND stream=? AND record=? AND version=?)",
                            params![f.producer,f.generation,f.stream,f.record,f.version],|r|r.get(0))?;
                        ensure!(collision, "insert did not persist an observation");
                        bail!(Conflict::Version(f.uid));
                    }
                }
            }
            if n == 1 {
                // Ordinary ingress may retry identical observations, but must
                // not mint or withdraw evidence in the current owner namespace.
                ensure!(
                    local_recovery
                        || f.producer != "owner-recovery"
                        || f.generation != self.identity.incarnation,
                    "reserved local recovery evidence"
                );
                crate::vault::register(&tx, tx.last_insert_rowid(), &f)?;
            }
            inserted += n;
            accepted.push(f.uid);
        }
        let head = head(&tx)?;
        tx.commit()?;
        Ok(Receipt {
            archive: self.identity.uid.clone(),
            incarnation: self.identity.incarnation.clone(),
            accepted,
            inserted,
            head,
        })
    }
    /// Each bounded batch is atomic; retrying an interrupted file is safe.
    pub fn import(&mut self, input: impl BufRead) -> Result<usize> {
        import_batches(input, |batch| Ok(self.append(&batch)?.inserted))
    }
    pub fn export(&self, mut output: impl Write) -> Result<()> {
        let mut stmt = self.db.prepare("SELECT raw FROM facts ORDER BY seq")?;
        let mut rs = stmt.query([])?;
        while let Some(r) = rs.next()? {
            let raw = r.get_ref(0)?.as_blob()?;
            if raw.contains(&b'\n') {
                bail!("multiline observation cannot be exported as JSONL");
            }
            output.write_all(raw)?;
            output.write_all(b"\n")?;
        }
        output.flush()?;
        Ok(())
    }
    pub fn statements(&self) -> Result<Vec<String>> {
        let mut q = self.db.prepare("SELECT DISTINCT json_extract(CAST(raw AS TEXT),'$.payload.hash') FROM facts WHERE stream='statement' ORDER BY 1")?;
        let rows = q.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn raw(&self, uid: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .db
            .query_row("SELECT raw FROM facts WHERE uid=?", [uid], |r| r.get(0))
            .optional()?)
    }
}
pub(crate) fn head(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(MAX(seq),0) FROM facts", [], |r| r.get(0))?)
}
pub(crate) fn object_revision(c: &Connection) -> Result<i64> {
    let rev: i64 = c.query_row(
        "SELECT revision FROM object_revisions WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    ensure!(rev >= 0, "invalid object publication revision");
    Ok(rev)
}
pub(crate) fn coverage_revision(c: &Connection) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM facts WHERE stream='coverage'",
        [],
        |r| r.get(0),
    )?)
}

// Both the CLI and the asynchronous drop reader use the same framing and
// transaction boundaries. A large file never has to occupy the owner thread.
pub(crate) fn import_batches(
    mut input: impl BufRead,
    mut apply: impl FnMut(Vec<Vec<u8>>) -> Result<usize>,
) -> Result<usize> {
    use std::io::Read;
    let mut batch = vec![];
    let mut len = 0;
    let mut total = 0;
    let mut line = 0;
    loop {
        let mut raw = vec![];
        let read = (&mut input)
            .take((MAX_FACT + 2) as u64)
            .read_until(b'\n', &mut raw)?;
        if read == 0 {
            break;
        }
        line += 1;
        if raw.last() == Some(&b'\n') {
            raw.pop();
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
        }
        if raw.is_empty() {
            continue;
        }
        ensure!(raw.len() <= MAX_FACT, "oversized line {line}");
        if batch.len() >= 512 || len + raw.len() > 32 * 1024 * 1024 {
            total += apply(std::mem::take(&mut batch))
                .with_context(|| format!("batch before line {line}"))?;
            len = 0;
        }
        len += raw.len();
        batch.push(raw);
    }
    if !batch.is_empty() {
        total += apply(batch).with_context(|| format!("batch ending on line {line}"))?;
    }
    Ok(total)
}
