//! Encrypted strict and explicitly incomplete recovery points. No previous root or
//! mutable cache is needed for recovery. A point is not a retention decision.
mod drill;
mod evidence;
pub use drill::{drill, Drill};
pub use evidence::{CheckedEvidence, Evidence, EvidenceState, Revocation};
mod member;
pub use member::{verify_member, PointRepair, VerifiedMember};
mod salvage;
pub use salvage::{verify_salvage, GapCounts, Profile};
mod store;
use crate::{
    archive::{
        configure, coverage_revision, head, lock, new_dir, object_revision, read_identity,
        ArchiveReader,
    },
    custody::sync,
    recovery::{independent, now_unix_ms, object_path, validate_uuid, Object},
    Archive,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    path::Path,
    time::Duration,
};
use store::Store;
use uuid::Uuid;

/// Unknown or unresolved local inventory must not enter either profile.
#[derive(Debug)]
pub struct UnresolvedCustody;
impl std::fmt::Display for UnresolvedCustody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unresolved custody; inspect custody before protection")
    }
}
impl std::error::Error for UnresolvedCustody {}

/// Coarse, content-free milestones from a single protection or verification pass.
/// Not an integrity result. Callbacks must not wait for the writer or do I/O.
#[derive(Clone, Default)]
pub(crate) struct Progress(Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>);
impl Progress {
    fn new(f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Some(std::sync::Arc::new(f)))
    }
    pub(crate) fn advance(&self) -> io::Result<()> {
        if self.0.as_ref().is_some_and(|f| !f()) {
            return Err(io::Error::other("verification cancelled"));
        }
        Ok(())
    }
}

const FORMAT: &str = "wx-protected-2";
const SEGMENT: u64 = 8192;
const LINE: u64 = 1024;
const MAX_ROOT: u64 = 16384;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Ref {
    id: String,
    hash: String,
    bytes: u64,
    cipher: Object,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    revision: u64,
    hash: String,
    bytes: u64,
    codec: String,
    stored: Ref,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Root {
    format: String,
    manifest_id: String,
    created_at_ms: i64,
    archive: String,
    account: String,
    source_incarnation: String,
    cut: i64,
    object_revision: u64,
    coverage_revision: i64,
    resource_positions: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "salvage::read_counts"
    )]
    gaps: Option<GapCounts>,
    segment_size: u64,
    database: Ref,
    index: Ref,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Report {
    pub profile: Profile,
    pub complete: bool,
    pub gaps: GapCounts,
    pub authorizes_reclamation: bool,
    pub point: String,
    pub manifest_id: String,
    pub archive: String,
    pub source_incarnation: String,
    pub cut: i64,
    pub coverage_revision: i64,
    pub object_revision: u64,
    pub resource_positions: u64,
    pub segments: u64,
    pub verified_objects: u64,
    pub compressed_objects: u64,
    pub new_objects: u64,
    pub new_logical_bytes: u64,
}

impl Root {
    fn report(self, point: String, stats: Stats) -> Report {
        Report {
            profile: if self.gaps.is_some() {
                Profile::Salvage
            } else {
                Profile::Strict
            },
            complete: self.gaps.is_none(),
            gaps: self.gaps.unwrap_or_default(),
            authorizes_reclamation: false,
            point,
            manifest_id: self.manifest_id,
            archive: self.archive,
            source_incarnation: self.source_incarnation,
            cut: self.cut,
            coverage_revision: self.coverage_revision,
            object_revision: self.object_revision,
            resource_positions: self.resource_positions,
            segments: self.object_revision.div_ceil(SEGMENT),
            verified_objects: stats.verified,
            compressed_objects: stats.compressed,
            new_objects: stats.created,
            new_logical_bytes: stats.bytes,
        }
    }
}

#[derive(Default)]
struct Stats {
    verified: u64,
    compressed: u64,
    created: u64,
    bytes: u64,
}
impl Stats {
    fn add(&mut self, m: &Member, new: bool) -> Result<()> {
        self.verified += 1;
        self.compressed += u64::from(m.codec == "zstd");
        if new {
            self.created += 1;
            self.bytes = self.bytes.checked_add(m.bytes).context("size overflow")?;
        }
        Ok(())
    }
}

fn write_line(out: &mut impl Write, item: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(item)?;
    ensure!(bytes.len() < LINE as usize, "oversized inventory entry");
    out.write_all(&bytes)?;
    out.write_all(b"\n")?;
    Ok(())
}
fn read_line<T: DeserializeOwned>(input: &mut impl BufRead) -> Result<T> {
    let mut bytes = Vec::new();
    input.take(LINE).read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.pop() == Some(b'\n') && !bytes.contains(&b'\r'),
        "missing or oversized inventory entry"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

/// Each completed group is immutable. A short tail is frozen per cut; the
/// directory of segment references is itself a streamed, checked member.
struct Segments<'a> {
    store: &'a Store,
    archive: &'a str,
    index: File,
    buffer: Vec<u8>,
    count: u64,
}
impl<'a> Segments<'a> {
    fn new(store: &'a Store, archive: &'a str) -> Result<Self> {
        Ok(Self {
            store,
            archive,
            index: tempfile::tempfile()?,
            buffer: Vec::new(),
            count: 0,
        })
    }
    fn push(&mut self, m: &Member) -> Result<()> {
        ensure!(
            m.revision == self.count + 1,
            "nonconsecutive segment member"
        );
        self.append(m)
    }
    fn omit(&mut self, m: &salvage::Omission) -> Result<()> {
        ensure!(m.revision == self.count + 1, "nonconsecutive omission");
        self.append(m)
    }
    fn append(&mut self, m: &impl Serialize) -> Result<()> {
        write_line(&mut self.buffer, m)?;
        self.count += 1;
        if self.count.is_multiple_of(SEGMENT) {
            self.seal()?;
        }
        Ok(())
    }
    fn seal(&mut self) -> Result<()> {
        let reference = self.store.segment(self.archive, &self.buffer)?;
        write_line(&mut self.index, &reference)?;
        self.buffer.clear();
        Ok(())
    }
    fn finish(mut self) -> Result<Ref> {
        if !self.buffer.is_empty() {
            self.seal()?;
        }
        self.store.metadata("index", self.archive, self.index)
    }
}

fn snapshot(
    reader: &ArchiveReader,
    dest: &Path,
    profile: Profile,
    progress: &Progress,
) -> Result<Connection> {
    // Pin only the SQLite backup phase in the WAL. The long encryption and
    // verification pass uses the private copy, never the owner connection.
    let mut snap = Connection::open(dest)?;
    {
        let source = reader.0.db.unchecked_transaction()?;
        ensure!(
            read_identity(&source)? == *reader.0.identity(),
            "archive identity changed"
        );
        let backup = Backup::new(&source, &mut snap)?;
        let mut retries = 0;
        loop {
            match backup.step(512)? {
                StepResult::Done => break,
                StepResult::More => {
                    progress.advance()?;
                    retries = 0;
                }
                StepResult::Busy | StepResult::Locked if retries < 100 => {
                    retries += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => anyhow::bail!("snapshot stopped: {other:?}"),
            }
        }
    }
    snap.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA journal_mode=DELETE; DELETE FROM incoming_claims;",
    )?;
    if profile == Profile::Salvage {
        // No live repair ticket may travel with a portable omission.
        snap.execute(
            "UPDATE quarantined_objects SET ticket='omitted:'||blob_id",
            [],
        )?;
    }
    crate::scrub::reset_local(&snap)?;
    snap.execute_batch("PRAGMA query_only=ON;")?;
    Ok(snap)
}

/// Stream the frozen publication table in primary key order. No map of all
/// objects, gaps, segments or revisions is kept in the repository writer.
fn publications(
    db: &Connection,
    expected: u64,
    mut visit: impl FnMut(u64, Object, bool, Option<String>) -> Result<()>,
) -> Result<()> {
    let mut stmt=db.prepare("SELECT p.revision,b.digest,p.bytes,
        EXISTS(SELECT 1 FROM resource_declarations d WHERE d.expected_blob=p.blob_id AND d.role IN ('html','document')),q.reason
        FROM blob_publications p CROSS JOIN blob_identities b ON b.blob_id=p.blob_id
        LEFT JOIN quarantined_objects q ON q.blob_id=p.blob_id ORDER BY p.revision")?;
    let mut rows = stmt.query([])?;
    let mut n = 0;
    while let Some(r) = rows.next()? {
        n += 1;
        ensure!(
            n <= expected && r.get::<_, u64>(0)? == n,
            "publication sequence discontinuity"
        );
        let digest = r.get_ref(1)?.as_blob()?;
        ensure!(digest.len() == 32, "incorrect digest length");
        visit(
            n,
            Object {
                hash: hex::encode(digest),
                bytes: r.get(2)?,
            },
            r.get(3)?,
            r.get(4)?,
        )?;
    }
    ensure!(n == expected, "wrong publication count");
    Ok(())
}

impl Archive {
    pub fn protect(&self, repo: &Path, identity: &Path) -> Result<Report> {
        self.reader()?.protect(repo, identity)
    }
}

impl ArchiveReader {
    /// A cloned owner descriptor keeps the store exclusively owned until this
    /// job ends. New publications are append-only; replacement is fenced.
    pub fn protect(&self, repo: &Path, identity: &Path) -> Result<Report> {
        self.protect_as(repo, identity, Profile::Strict)
    }
    pub fn protect_as(&self, repo: &Path, identity: &Path, profile: Profile) -> Result<Report> {
        self.protect_inner(repo, identity, profile, Progress::default(), || Ok(()))
    }
    pub fn protect_with_progress(
        &self,
        repo: &Path,
        identity: &Path,
        profile: Profile,
        advance: impl Fn() + Send + Sync + 'static,
    ) -> Result<Report> {
        self.protect_inner(
            repo,
            identity,
            profile,
            Progress::new(move || {
                advance();
                true
            }),
            || Ok(()),
        )
    }

    fn protect_inner(
        &self,
        repo: &Path,
        identity: &Path,
        profile: Profile,
        progress: Progress,
        after_cut: impl FnOnce() -> Result<()>,
    ) -> Result<Report> {
        let _owner_space = self.0.maintenance(1024 * 1024)?;
        independent(&self.0.root, repo)?;
        independent(&self.0.root, identity)?;
        // The frozen database, not this preflight sweep, selects members. A
        // concurrent incomplete install can cause a safe retry, never adoption.
        ensure!(
            self.0.reverse_scan_with(&progress)?.clean(),
            UnresolvedCustody
        );
        progress.advance()?;
        let repo_volume = if repo.try_exists()? {
            repo
        } else {
            repo.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
        };
        let _metadata_space = self.0.reserve_at(repo_volume, 16 * 1024 * 1024)?;
        let mut store = Store::open(repo, identity, true)?;
        store.budget = self.0.budget.clone();
        store.progress = progress.clone();
        let _pin = self
            .0
            .copy_fence
            .read()
            .map_err(|_| anyhow::anyhow!("copy fence unavailable"))?;
        let work = tempfile::tempdir()?;
        independent(repo, work.path())?;
        independent(&self.0.root, work.path())?;
        let path = work.path().join("facts.sqlite");
        let database_bytes: u64 = self.0.db.query_row(
            "SELECT page_count * page_size FROM pragma_page_count,pragma_page_size",
            [],
            |r| r.get(0),
        )?;
        let _scratch_space = self
            .0
            .reserve_at(work.path(), database_bytes.saturating_mul(2))?;
        let snap = snapshot(self, &path, profile, &progress)?;
        progress.advance()?;
        let id = read_identity(&snap)?;
        let created_at_ms = now_unix_ms()?;
        after_cut()?;
        let (positions, gaps) = salvage::inspect(&snap, &id, profile, None, &progress)?;
        let cut = head(&snap)?;
        let count = object_revision(&snap)?.try_into()?;
        let coverage = coverage_revision(&snap)?;
        let database = store.metadata("database", &id.uid, File::open(&path)?)?;
        let mut segments = Segments::new(&store, &id.uid)?;
        let mut stats = Stats::default();
        publications(&snap, count, |revision, obj, document, omitted| {
            if let Some(reason) = omitted {
                return segments.omit(&salvage::Omission::expected(revision, &obj, reason));
            }
            let _encoding_space = if document {
                self.0
                    .reserve_at(work.path(), obj.bytes.saturating_add(1024 * 1024))?
            } else {
                None
            };
            let file = self.object(&obj.hash)?;
            let (m, new) = store.original(&id.uid, revision, obj, file, document)?;
            stats.add(&m, new)?;
            progress.advance()?;
            segments.push(&m)
        })?;
        self.0.require_store()?;
        let index = segments.finish()?;
        let root = Root {
            format: profile.format().into(),
            gaps,
            manifest_id: Uuid::new_v4().to_string(),
            created_at_ms,
            archive: id.uid,
            account: id.account,
            source_incarnation: id.incarnation,
            cut,
            object_revision: count,
            coverage_revision: coverage,
            resource_positions: positions,
            segment_size: SEGMENT,
            database,
            index,
        };
        let point = store.publish(&root)?;
        Ok(root.report(point, stats))
    }
}

fn snapshot_from(
    store: &Store,
    root: &Root,
    path: &Path,
    profile: Profile,
    report: Option<(&str, &mut dyn Write)>,
) -> Result<Connection> {
    profile.validate(root)?;
    ensure!(
        root.segment_size == SEGMENT && root.created_at_ms > 0,
        "unsupported repository point"
    );
    validate_uuid(&root.manifest_id, "manifest id")?;
    validate_uuid(&root.source_incarnation, "source incarnation")?;
    validate_uuid(&root.archive, "archive uid")?;
    let mut out = File::create_new(path)?;
    store.read(&root.database, i64::MAX as u64, &mut out)?;
    out.sync_all()?;
    drop(out);
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON")?;
    let id = read_identity(&db)?;
    ensure!(
        id.uid == root.archive
            && id.incarnation == root.source_incarnation
            && id.account == root.account,
        "snapshot source mismatch"
    );
    let (positions, gaps) = salvage::inspect(&db, &id, profile, report, &store.progress)?;
    ensure!(
        head(&db)? == root.cut
            && object_revision(&db)? as u64 == root.object_revision
            && coverage_revision(&db)? == root.coverage_revision
            && positions == root.resource_positions
            && gaps == root.gaps,
        "snapshot coordinates or gap counts mismatch"
    );
    Ok(db)
}

fn recover(
    store: &Store,
    point: &str,
    work: &Path,
    install: bool,
    profile: Profile,
    report: Option<&mut dyn Write>,
    owner: Option<&Archive>,
) -> Result<Report> {
    let root = store.root(point)?;
    // Live rechecks use the authenticated frozen lengths, not the current
    // size of the source. The database and index coexist during the walk.
    let _scratch = if let Some(a) = owner {
        let id = a.identity();
        ensure!(
            root.archive == id.uid
                && root.account == id.account
                && root.source_incarnation == id.incarnation,
            "point belongs to another archive instance"
        );
        a.reserve_at(work, root.database.bytes.saturating_add(root.index.bytes))?
    } else {
        None
    };
    let path = work.join("archive.db");
    let db = snapshot_from(store, &root, &path, profile, report.map(|out| (point, out)))?;
    let count = root.object_revision;
    let mut index = member::index_reader(store, &root.index, count)?;
    let mut segment = Vec::new();
    let mut offset = 0;
    let mut stats = Stats::default();
    publications(&db, count, |revision, obj, _, omitted| {
        if (revision - 1).is_multiple_of(SEGMENT) {
            ensure!(offset == segment.len(), "extra segment members");
            let reference: Ref = read_line(&mut index)?;
            segment.clear();
            store.read(
                &reference,
                LINE * SEGMENT.min(count - revision + 1),
                &mut segment,
            )?;
            offset = 0;
        }
        let mut input = &segment[offset..];
        if let Some(reason) = omitted {
            let omission: salvage::Omission = read_line(&mut input)?;
            ensure!(
                omission == salvage::Omission::expected(revision, &obj, reason),
                "omission differs from frozen quarantine"
            );
            offset = segment.len() - input.len();
            return Ok(());
        }
        let m: Member = read_line(&mut input)?;
        offset = segment.len() - input.len();
        ensure!(
            m.revision == revision && m.hash == obj.hash && m.bytes == obj.bytes,
            "segment disagrees with frozen database"
        );
        if install {
            let dest = object_path(work, &obj.hash)?;
            let shard = dest.parent().unwrap();
            fs::create_dir_all(shard)?;
            let mut out = File::create_new(&dest)?;
            store.decode(&m, &mut out)?;
            out.sync_all()?;
            sync(shard)?;
        } else {
            // A compressed member uses its own temporary encoded file.
            let _encoded = match owner {
                Some(a) if m.codec == "zstd" => a.reserve_at(work, m.stored.bytes)?,
                _ => None,
            };
            store.decode(&m, io::sink())?;
        }
        store.progress.advance()?;
        stats.add(&m, false)
    })?;
    ensure!(
        offset == segment.len() && index.fill_buf()?.is_empty(),
        "extra index or segment entries"
    );
    drop(db);
    if install {
        if stats.verified > 0 {
            sync(&work.join("objects"))?;
        }
        let mut c = Connection::open(&path)?;
        configure(&c, true)?;
        let tx = c.transaction()?;
        let incarnation = Uuid::new_v4().to_string();
        tx.execute("UPDATE identity SET incarnation=?", [&incarnation])?;
        if profile == Profile::Salvage {
            // Originals omitted by the source are missing locally. The source
            // reason remains in the frozen point; new tickets fence all repairs.
            tx.execute("UPDATE quarantined_objects SET ticket=lower(hex(randomblob(16))), reason='missing'",[])?;
        }
        crate::scrub::reset_local(&tx)?;
        crate::scrub::bind_store(work, &incarnation)?;
        tx.commit()?;
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(c);
        sync(&path)?;
        sync(work)?;
    }
    Ok(root.report(point.into(), stats))
}

pub fn verify(repo: &Path, point: &str, identity: &Path) -> Result<Report> {
    verify_strict(repo, point, identity, None, Progress::default())
}

fn verify_strict(
    repo: &Path,
    point: &str,
    identity: &Path,
    owner: Option<&Archive>,
    progress: Progress,
) -> Result<Report> {
    let _maintenance = if let Some(a) = owner {
        independent(&a.root, repo)?;
        independent(&a.root, identity)?;
        ensure!(
            !std::env::temp_dir()
                .canonicalize()?
                .starts_with(a.root.canonicalize()?),
            "use a scratch directory outside the archive"
        );
        a.maintenance(1024 * 1024)?
    } else {
        None
    };
    let mut store = Store::open(repo, identity, false)?;
    store.progress = progress;
    let work = tempfile::tempdir()?;
    independent(repo, work.path())?;
    if let Some(a) = owner {
        independent(&a.root, work.path())?;
    }
    recover(
        &store,
        point,
        work.path(),
        false,
        Profile::Strict,
        None,
        owner,
    )
}

pub fn restore(
    repo: &Path,
    point: &str,
    identity: &Path,
    target: &Path,
) -> Result<(Archive, Report)> {
    restore_as(repo, point, identity, target, Profile::Strict)
}

pub fn restore_as(
    repo: &Path,
    point: &str,
    identity: &Path,
    target: &Path,
    profile: Profile,
) -> Result<(Archive, Report)> {
    independent(repo, target)?;
    let store = Store::open(repo, identity, false)?;
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new()
        .prefix(".protected-restore-")
        .tempdir_in(parent)?;
    let report = recover(&store, point, tmp.path(), true, profile, None, None)?;
    let candidate = Archive::open(tmp.path())?;
    ensure!(
        candidate.identity().uid == report.archive
            && candidate.identity().incarnation != report.source_incarnation,
        "restore identity mismatch"
    );
    drop(candidate);
    new_dir(target)?;
    let _guard = lock(target)?;
    ensure!(
        fs::read_dir(target)?.next().is_none(),
        "restore target changed"
    );
    fs::rename(tmp.path(), target)?;
    sync(parent)?;
    Ok((Archive::open(target)?, report))
}

/// Equality here means identical immutable evidence, not equality of local row IDs,
/// source incarnations, recovery-point timestamps or on-disk representations.
#[derive(Debug, Serialize)]
pub struct Difference {
    pub before: String,
    pub after: String,
    pub before_profile: Profile,
    pub after_profile: Profile,
    pub before_gaps: GapCounts,
    pub after_gaps: GapCounts,
    /// Set difference of verified payloads, independent of publication history.
    pub recoverable_added: u64,
    pub recoverable_removed: u64,
    pub facts_added: u64,
    pub facts_removed: u64,
    pub uid_conflicts: u64,
    pub objects_added: u64,
    pub objects_removed: u64,
}

pub fn diff(repo: &Path, before: &str, after: &str, identity: &Path) -> Result<Difference> {
    diff_as(
        repo,
        (before, Profile::Strict),
        (after, Profile::Strict),
        identity,
    )
}

pub fn diff_as(
    repo: &Path,
    before: (&str, Profile),
    after: (&str, Profile),
    identity: &Path,
) -> Result<Difference> {
    let store = Store::open(repo, identity, false)?;
    let left = tempfile::tempdir()?;
    let right = tempfile::tempdir()?;
    independent(repo, left.path())?;
    independent(repo, right.path())?;
    let a = recover(&store, before.0, left.path(), false, before.1, None, None)?;
    let b = recover(&store, after.0, right.path(), false, after.1, None, None)?;
    ensure!(a.archive == b.archive, "cannot compare unrelated archives");
    let db = Connection::open_with_flags(
        left.path().join("archive.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=FILE;")?;
    db.execute(
        "ATTACH DATABASE ? AS newer",
        [right
            .path()
            .join("archive.db")
            .to_str()
            .context("invalid scratch path")?],
    )?;
    let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, u64>(0));
    let common = count("SELECT count(*) FROM main.facts f JOIN newer.facts n ON n.uid=f.uid")?;
    let conflicts = count(
        "SELECT count(*) FROM main.facts f JOIN newer.facts n ON n.uid=f.uid WHERE f.raw<>n.raw",
    )?;
    let (objects, recoverable): (u64, u64) = db.query_row(
        "SELECT count(*),count(*) FILTER (WHERE l.blob_id IS NULL AND r.blob_id IS NULL)
         FROM main.blob_publications p
         JOIN main.blob_identities x ON x.blob_id=p.blob_id
         JOIN newer.blob_identities y ON y.digest=x.digest
         JOIN newer.blob_publications q ON q.blob_id=y.blob_id AND q.bytes=p.bytes
         LEFT JOIN main.quarantined_objects l ON l.blob_id=p.blob_id
         LEFT JOIN newer.quarantined_objects r ON r.blob_id=q.blob_id",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Difference {
        before: a.point,
        after: b.point,
        before_profile: a.profile,
        after_profile: b.profile,
        before_gaps: a.gaps,
        after_gaps: b.gaps,
        recoverable_added: b.verified_objects - recoverable,
        recoverable_removed: a.verified_objects - recoverable,
        facts_added: count("SELECT count(*) FROM newer.facts")? - common,
        facts_removed: count("SELECT count(*) FROM main.facts")? - common,
        uid_conflicts: conflicts,
        objects_added: b.object_revision - objects,
        objects_removed: a.object_revision - objects,
    })
}

#[cfg(test)]
mod tests;
