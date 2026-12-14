//! Plaintext, portable local recovery bundles. Do not mistake a local snapshot for an independent backup.
pub use crate::vault::ResourceGap;
use crate::{
    archive::{
        configure, coverage_revision, head, lock, new_dir, object_revision, read_identity, Archive,
        Fact, Identity,
    },
    model::validate_hash,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, DatabaseName, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const BUNDLE_FORMAT: &str = "wx-archive-bundle-6";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Object {
    pub hash: String,
    pub bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    pub archive: String,
    pub account: String,
    pub cut: i64,
    pub object_revision: i64,
    pub coverage_revision: i64,
    pub objects: Vec<Object>,
    pub missing: Vec<String>,
    pub resource_positions: u64,
    pub resource_gaps: Vec<ResourceGap>,
}
impl Inventory {
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty() && self.resource_gaps.is_empty()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: String,
    pub manifest_id: String,
    pub source_incarnation: String,
    pub created_at_ms: i64,
    pub complete: bool,
    pub database: Object,
    pub inventory: Inventory,
}
/// Published local snapshot cut metadata returned by [`Archive::backup_point`]
/// and [`Archive::verify_bundle`]. A local plaintext manifest is not an independent
/// backup or restore proof; `complete` only states whether all declared references
/// at this cut were present locally.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupPoint {
    pub manifest_id: String,
    pub source_incarnation: String,
    pub created_at_ms: i64,
    pub complete: bool,
    pub database: Object,
    #[serde(flatten)]
    pub inventory: Inventory,
}
impl BackupPoint {
    fn from_manifest(m: Manifest) -> Self {
        Self {
            manifest_id: m.manifest_id,
            source_incarnation: m.source_incarnation,
            created_at_ms: m.created_at_ms,
            complete: m.complete,
            database: m.database,
            inventory: m.inventory,
        }
    }
    pub fn is_complete(&self) -> bool {
        self.complete && self.inventory.is_complete()
    }
    pub fn require_complete(&self) -> Result<()> {
        ensure!(
            self.is_complete(),
            "incomplete snapshot cannot satisfy a complete backup cut"
        );
        Ok(())
    }
}
pub(crate) fn now_unix_ms() -> Result<i64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock precedes Unix epoch")?
        .as_millis();
    let ms = i64::try_from(millis).context("timestamp out of range")?;
    ensure!(ms > 0, "invalid manifest creation timestamp");
    Ok(ms)
}
pub(crate) fn validate_uuid(value: &str, label: &str) -> Result<()> {
    let parsed = Uuid::parse_str(value).with_context(|| format!("invalid {label}"))?;
    ensure!(parsed.to_string() == value, "non-canonical {label}");
    Ok(())
}
fn validate_manifest(manifest: &Manifest) -> Result<()> {
    ensure!(
        manifest.format == BUNDLE_FORMAT,
        "unsupported bundle format"
    );
    validate_uuid(&manifest.manifest_id, "manifest_id")?;
    validate_uuid(&manifest.source_incarnation, "source_incarnation")?;
    validate_uuid(&manifest.inventory.archive, "archive uid")?;
    ensure!(manifest.created_at_ms > 0, "invalid manifest created_at_ms");
    validate_hash(&manifest.database.hash)?;
    ensure!(manifest.inventory.cut >= 0, "invalid fact cut");
    ensure!(
        manifest.inventory.object_revision >= 0,
        "invalid object_revision"
    );
    ensure!(
        manifest.inventory.coverage_revision >= 0
            && manifest.inventory.coverage_revision <= manifest.inventory.cut,
        "invalid coverage_revision"
    );
    ensure!(
        manifest.complete == manifest.inventory.is_complete(),
        "manifest completeness does not match missing inventory"
    );
    Ok(())
}
fn verify_facts(db: &Connection, account: &str, strict: bool) -> Result<crate::vault::Closure> {
    let mut closure = crate::vault::Closure::default();
    let mut s = db.prepare(
        "SELECT uid,producer,generation,stream,record,version,observed,raw,seq FROM facts ORDER BY seq",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let raw = r.get_ref(7)?.as_blob()?;
        let f = Fact::parse(raw)?;
        crate::provenance::verify(db, &f, raw)?;
        closure.observe(db, r.get(8)?, &f)?;
        // Strict repositories abort on the first incomplete observation rather
        // than accumulating the entire set of gaps in memory.
        if strict {
            ensure!(
                closure.missing.is_empty() && closure.gaps.is_empty(),
                "incomplete resource inventory at observation {}",
                f.uid
            );
        }
        ensure!(
            f.account == account
                && f.uid == r.get_ref(0)?.as_str()?
                && f.producer == r.get_ref(1)?.as_str()?
                && f.generation == r.get_ref(2)?.as_str()?
                && f.stream == r.get_ref(3)?.as_str()?
                && f.record == r.get_ref(4)?.as_str()?
                && f.version == r.get_ref(5)?.as_i64()?
                && f.observed == r.get_ref(6)?.as_i64()?,
            "fact ownership mismatch"
        );
    }
    closure.check(db)?;
    Ok(closure)
}
fn load_and_verify_bundle(bundle: &Path) -> Result<(Manifest, Connection)> {
    ensure!(
        bundle.is_dir() && !bundle.is_symlink(),
        "expected a bundle directory"
    );
    let manifest_path = bundle.join("manifest.json");
    ensure!(
        manifest_path.is_file() && !manifest_path.is_symlink(),
        "missing or linked manifest"
    );
    let manifest: Manifest =
        serde_json::from_reader(File::open(&manifest_path)?).context("invalid bundle manifest")?;
    validate_manifest(&manifest)?;
    let p = bundle.join("facts.sqlite");
    check_file(&p, &manifest.database)?;
    let source = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let id = read_identity(&source)?;
    crate::scrub::check_portable(&source)?;
    ensure!(
        !source
            .prepare("SELECT 1 FROM incoming_claims LIMIT 1")?
            .exists([])?,
        "unexpected partial in snapshot"
    );
    ensure!(
        !source.query_row(
            "SELECT EXISTS(SELECT 1 FROM quarantined_objects)",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "snapshot contains quarantined originals"
    );
    ensure!(
        id.incarnation == manifest.source_incarnation,
        "manifest source_incarnation does not match snapshot"
    );
    ensure!(
        inventory(&source, &id)? == manifest.inventory,
        "manifest does not match snapshot"
    );
    Ok((manifest, source))
}
pub(crate) fn transfer(mut r: impl Read, mut w: impl Write) -> Result<Object> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    let mut bytes = 0;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        w.write_all(&buf[..n])?;
        bytes += n as u64;
    }
    w.flush()?;
    Ok(Object {
        bytes,
        hash: hex::encode(hasher.finalize()),
    })
}
pub(crate) fn check_file(path: &Path, expected: &Object) -> Result<()> {
    check_copy(path, expected, None)
}

// Only positive evidence of absence or damage is a health transition.
// Permission errors, interrupted reads and other transient failures are not.
fn open_copy(path: &Path, expected: &Object, owner: Option<&Archive>) -> Result<File> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => return Ok(File::open(path)?),
        Ok(_) => {
            if let Some(archive) = owner {
                archive.require_store()?;
                let db = &archive.db;
                crate::vault::quarantine(db, &expected.hash, "damaged")?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(archive) = owner {
                archive.require_store()?;
                let db = &archive.db;
                crate::vault::quarantine(db, &expected.hash, "missing")?;
            }
        }
        Err(e) => return Err(e.into()),
    }
    anyhow::bail!("required file missing or not regular: {}", path.display())
}

pub(crate) fn check_copy(path: &Path, expected: &Object, owner: Option<&Archive>) -> Result<()> {
    let file = open_copy(path, expected, owner)?;
    let got = transfer(file, std::io::sink())?;
    if let Some(archive) = owner {
        archive.require_store()?;
        let db = &archive.db;
        if got != *expected {
            crate::vault::quarantine(db, &expected.hash, "damaged")?;
        } else if crate::vault::quarantined(db, &expected.hash)? {
            crate::vault::verified(db, &expected.hash)?;
        }
    }
    ensure!(
        got == *expected,
        "file verification failed: {}",
        path.display()
    );
    Ok(())
}
pub(crate) fn object_path(root: &Path, hash: &str) -> Result<PathBuf> {
    validate_hash(hash)?;
    let dir = root.join("objects");
    ensure!(!dir.is_symlink(), "unexpected object directory link");
    let shard = dir.join(&hash[..2]);
    ensure!(!shard.is_symlink(), "unexpected object shard link");
    Ok(shard.join(hash))
}
fn publish(
    root: &Path,
    r: impl Read,
    expected: &Object,
    owner: Option<&Archive>,
) -> Result<Object> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    let obj = transfer(r, &mut tmp)?;
    if &obj != expected {
        if let Some(archive) = owner {
            archive.require_store()?;
            let db = &archive.db;
            crate::vault::quarantine(db, &expected.hash, "damaged")?;
        }
        anyhow::bail!("object digest or length mismatch");
    }
    let p = object_path(root, &obj.hash)?;
    let dir = p.parent().unwrap();
    fs::create_dir_all(dir)?;
    if p.try_exists()? {
        check_file(&p, &obj)?;
    } else {
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(&p)?;
        File::open(dir)?.sync_all()?;
        File::open(root.join("objects"))?.sync_all()?;
        File::open(root)?.sync_all()?;
    }
    Ok(obj)
}
fn check_snapshot(db: &Connection) -> Result<()> {
    let ok: String = db.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    ensure!(ok == "ok", "archive integrity check failed: {ok}");
    ensure!(
        !db.prepare("SELECT 1 FROM install_intents LIMIT 1")?
            .exists([])?,
        "unresolved publication intent; inspect custody"
    );
    ensure!(!db.prepare("SELECT 1 FROM blob_publications p LEFT JOIN local_copies c USING(blob_id) WHERE c.blob_id IS NULL LIMIT 1")?.exists([])?,"missing local copy metadata");
    Ok(())
}

pub(crate) fn strict_positions(db: &Connection, id: &Identity) -> Result<u64> {
    check_snapshot(db)?;
    crate::scrub::check_portable(db)?;
    ensure!(
        !db.prepare("SELECT 1 FROM quarantined_objects LIMIT 1")?
            .exists([])?,
        "snapshot contains quarantined originals"
    );
    ensure!(
        !db.prepare("SELECT 1 FROM incoming_claims LIMIT 1")?
            .exists([])?,
        "unexpected partial in snapshot"
    );
    Ok(verify_facts(db, &id.account, true)?.positions)
}

fn inventory(db: &Connection, id: &Identity) -> Result<Inventory> {
    check_snapshot(db)?;
    let cut = head(db)?;
    let obj_rev = object_revision(db)?;
    let cov_rev = coverage_revision(db)?;
    ensure!(
        cov_rev >= 0 && cov_rev <= cut,
        "coverage revision exceeds fact cut"
    );
    let mut stmt = db.prepare(
        "SELECT digest,bytes,revision FROM blob_identities JOIN blob_publications USING(blob_id) ORDER BY digest",
    )?;
    let mut objects = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let hash = hex::encode(r.get_ref(0)?.as_blob()?);
        validate_hash(&hash)?;
        let revision: i64 = r.get(2)?;
        ensure!(
            (1..=obj_rev).contains(&revision),
            "object revision out of range"
        );
        objects.push(Object {
            hash,
            bytes: r.get(1)?,
        });
    }
    // The revision primary key, bounds and count prove continuity without sorting a second array.
    ensure!(
        objects.len() as i64 == obj_rev,
        "object revision count mismatch"
    );
    let closure = verify_facts(db, &id.account, false)?;
    Ok(Inventory {
        archive: id.uid.clone(),
        account: id.account.clone(),
        cut,
        object_revision: obj_rev,
        coverage_revision: cov_rev,
        objects,
        missing: closure.missing.into_iter().collect(),
        resource_positions: closure.positions,
        resource_gaps: closure.gaps,
    })
}
fn copy_objects(inv: &Inventory, src: &Path, dest: &Path, owner: Option<&Archive>) -> Result<()> {
    for obj in &inv.objects {
        let path = object_path(src, &obj.hash)?;
        if let Some(archive) = owner {
            archive.require_store()?;
            let db = &archive.db;
            ensure!(
                !crate::vault::quarantined(db, &obj.hash)?,
                "object quarantined; run audit after repair"
            );
        }
        publish(
            dest,
            open_copy(&path, obj, owner)
                .with_context(|| format!("opening required object {}", obj.hash))?,
            obj,
            owner,
        )?;
    }
    Ok(())
}
pub(crate) fn independent(src: &Path, dest: &Path) -> Result<()> {
    let parent = dest.parent().context("missing destination parent")?;
    let base = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let from = src.canonicalize()?;
    let to = base
        .canonicalize()?
        .join(dest.file_name().context("invalid destination")?);
    ensure!(
        !to.starts_with(&from) && !from.starts_with(&to),
        "use separate non-nested roots"
    );
    Ok(())
}
impl Archive {
    pub(crate) fn record_object(
        &mut self,
        obj: Object,
        token: &str,
        replaced: bool,
    ) -> Result<Object> {
        validate_hash(&obj.hash)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let is_transfer:bool=tx.query_row("DELETE FROM install_intents WHERE token=? AND digest=? AND bytes=? RETURNING source='transfer'",
            params![token, hex::decode(&obj.hash)?, obj.bytes],|r|r.get(0)).context("publication intent mismatch")?;
        if is_transfer {
            tx.execute(
                "DELETE FROM incoming_claims WHERE digest=?",
                [hex::decode(&obj.hash)?],
            )?;
        }
        if let Some(existing) = crate::vault::published_size(&tx, &obj.hash)? {
            if replaced {
                tx.execute("UPDATE local_copies SET generation=generation+1,version=version+1 WHERE blob_id=(SELECT blob_id FROM blob_identities WHERE digest=?)", [hex::decode(&obj.hash)?])?;
            }
            ensure!(
                existing == obj.bytes,
                "existing object size mismatch for {}",
                obj.hash
            );
            crate::vault::verified(&tx, &obj.hash)?;
            tx.commit()?;
            return Ok(obj);
        }
        let blob_id = crate::vault::intern(&tx, &obj.hash)?;
        let next_rev: i64 = tx.query_row(
            "UPDATE object_revisions SET revision = revision + 1 WHERE singleton = 1 RETURNING revision",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO blob_publications(blob_id,bytes,revision) VALUES(?1,?2,?3)",
            params![blob_id, obj.bytes, next_rev],
        )?;
        tx.commit()?;
        Ok(obj)
    }
    /// Local copies blocked by a prior verification, not a count of all possible damage.
    pub fn quarantined_count(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM quarantined_objects", [], |r| r.get(0))?)
    }
    pub fn object(&self, hash: &str) -> Result<File> {
        self.require_store()?;
        let path = object_path(&self.root, hash)?;
        ensure!(
            !crate::vault::quarantined(&self.db, hash)?,
            "object quarantined"
        );
        let size = crate::vault::published_size(&self.db, hash)?.context("object not published")?;
        ensure!(
            !path.is_symlink() && path.is_file() && path.metadata()?.len() == size,
            "object missing or damaged"
        );
        Ok(File::open(path)?)
    }
    pub fn audit(&self) -> Result<Inventory> {
        let inv = inventory(&self.db, self.identity())?;
        let mut first_error = None;
        self.require_store()?;
        for obj in &inv.objects {
            self.require_store()?;
            if let Err(e) = check_copy(&object_path(&self.root, &obj.hash)?, obj, Some(self)) {
                first_error.get_or_insert(e);
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        ensure!(
            self.reverse_scan()?.clean(),
            "unregistered files; inspect custody"
        );
        Ok(inv)
    }
    /// A bundle is valid only after atomic publication of its manifest.
    pub fn backup(&self, dest: &Path) -> Result<Inventory> {
        Ok(self.backup_point(dest)?.inventory)
    }
    /// Publish a local snapshot bundle and return its manifest identifier and cut metadata.
    pub fn backup_point(&self, dest: &Path) -> Result<BackupPoint> {
        independent(&self.root, dest)?;
        ensure!(
            self.reverse_scan()?.clean(),
            "unresolved custody; inspect custody before backup"
        );
        new_dir(dest)?;
        let guard = lock(dest)?;
        ensure!(fs::read_dir(dest)?.next().is_none(), "destination changed");
        let p = dest.join("facts.sqlite");
        self.db.backup(DatabaseName::Main, &p, None)?;
        let snap = Connection::open(&p)?;
        snap.execute_batch("PRAGMA journal_mode=DELETE;")?;
        // In-flight byte claims are local work, not portable recovery evidence.
        snap.execute("DELETE FROM incoming_claims", [])?;
        crate::scrub::reset_local(&snap)?;
        let id = read_identity(&snap)?;
        let inv = inventory(&snap, &id)?;
        drop(snap);
        copy_objects(&inv, &self.root, dest, Some(self))?;
        let f = File::open(p)?;
        f.sync_all()?;
        let database = transfer(f, std::io::sink())?;
        let complete = inv.is_complete();
        let manifest = Manifest {
            format: BUNDLE_FORMAT.into(),
            manifest_id: Uuid::new_v4().to_string(),
            source_incarnation: id.incarnation,
            created_at_ms: now_unix_ms()?,
            complete,
            database,
            inventory: inv,
        };
        validate_manifest(&manifest)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
        serde_json::to_writer_pretty(&mut tmp, &manifest)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(dest.join("manifest.json"))?;
        guard.sync_all()?;
        Ok(BackupPoint::from_manifest(manifest))
    }
    /// Cross-validate a bundle's manifest, snapshot database, fact envelopes, and object files.
    pub fn verify_bundle(bundle: &Path) -> Result<BackupPoint> {
        let (manifest, _source) = load_and_verify_bundle(bundle)?;
        for obj in &manifest.inventory.objects {
            check_file(&object_path(bundle, &obj.hash)?, obj)?;
        }
        Ok(BackupPoint::from_manifest(manifest))
    }
    /// Verify a bundle and reject incomplete cuts with missing declared objects.
    pub fn verify_complete_bundle(bundle: &Path) -> Result<BackupPoint> {
        let point = Self::verify_bundle(bundle)?;
        point.require_complete()?;
        Ok(point)
    }
    pub fn restore(bundle: &Path, dest: &Path) -> Result<Self> {
        independent(bundle, dest)?;
        let (manifest, source) = load_and_verify_bundle(bundle)?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let tmp = tempfile::Builder::new()
            .prefix(".restore-")
            .tempdir_in(parent)?;
        copy_objects(&manifest.inventory, bundle, tmp.path(), None)?;
        let dbpath = tmp.path().join("archive.db");
        source.backup(DatabaseName::Main, &dbpath, None)?;
        let c = Connection::open(&dbpath)?;
        configure(&c, true)?;
        let mut next_incarnation = Uuid::new_v4().to_string();
        while next_incarnation == manifest.source_incarnation {
            next_incarnation = Uuid::new_v4().to_string();
        }
        c.execute("UPDATE identity SET incarnation=?", [&next_incarnation])?;
        crate::scrub::reset_local(&c)?;
        crate::scrub::bind_store(tmp.path(), &next_incarnation)?;
        drop(c);
        let recovered = Self::open(tmp.path())?;
        ensure!(
            recovered.identity().uid == manifest.inventory.archive
                && recovered.identity().incarnation == next_incarnation
                && recovered.identity().incarnation != manifest.source_incarnation,
            "restored archive identity invalid"
        );
        ensure!(
            recovered.audit()? == manifest.inventory,
            "restored facts do not match bundle"
        );
        drop(recovered);
        new_dir(dest)?;
        let guard = lock(dest)?;
        ensure!(fs::read_dir(dest)?.next().is_none(), "destination changed");
        fs::rename(tmp.path(), dest)?;
        File::open(parent)?.sync_all()?;
        drop(guard);
        Self::open(dest)
    }
}
