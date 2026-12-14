//! Plaintext, portable local recovery bundles. Do not mistake a local snapshot for an independent backup.
use crate::{
    archive::{
        configure, coverage_revision, head, lock, new_dir, object_revision, read_identity, Archive,
        Fact, Identity,
    },
    model::validate_hash,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{
    params, Connection, DatabaseName, OpenFlags, OptionalExtension, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const BUNDLE_FORMAT: &str = "wx-archive-bundle-3";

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
        self.complete && self.inventory.missing.is_empty()
    }
    pub fn require_complete(&self) -> Result<()> {
        ensure!(
            self.is_complete(),
            "incomplete snapshot cannot satisfy a complete backup cut"
        );
        Ok(())
    }
}
fn now_unix_ms() -> Result<i64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock precedes Unix epoch")?
        .as_millis();
    let ms = i64::try_from(millis).context("timestamp out of range")?;
    ensure!(ms > 0, "invalid manifest creation timestamp");
    Ok(ms)
}
fn validate_uuid(value: &str, label: &str) -> Result<()> {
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
        manifest.complete == manifest.inventory.missing.is_empty(),
        "manifest completeness does not match missing inventory"
    );
    Ok(())
}
fn verify_facts(db: &Connection, account: &str) -> Result<()> {
    let mut s = db.prepare(
        "SELECT uid,producer,generation,stream,record,version,observed,raw FROM facts ORDER BY seq",
    )?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let raw = r.get_ref(7)?.as_blob()?;
        let f = Fact::parse(raw)?;
        crate::provenance::verify(db, &f, raw)?;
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
    Ok(())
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
    ensure!(
        id.incarnation == manifest.source_incarnation,
        "manifest source_incarnation does not match snapshot"
    );
    ensure!(
        inventory(&source, &id)? == manifest.inventory,
        "manifest does not match snapshot"
    );
    verify_facts(&source, &id.account)?;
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
fn check_file(path: &Path, expected: &Object) -> Result<()> {
    ensure!(
        path.is_file() && !path.is_symlink(),
        "required file missing: {}",
        path.display()
    );
    let got = transfer(File::open(path)?, std::io::sink())?;
    ensure!(
        got == *expected,
        "file verification failed: {}",
        path.display()
    );
    Ok(())
}
fn object_path(root: &Path, hash: &str) -> Result<PathBuf> {
    validate_hash(hash)?;
    let dir = root.join("objects");
    ensure!(!dir.is_symlink(), "unexpected object directory link");
    let shard = dir.join(&hash[..2]);
    ensure!(!shard.is_symlink(), "unexpected object shard link");
    Ok(shard.join(hash))
}
fn publish(root: &Path, r: impl Read, expected: Option<&Object>) -> Result<Object> {
    let mut tmp = tempfile::NamedTempFile::new_in(root)?;
    let obj = transfer(r, &mut tmp)?;
    if let Some(e) = expected {
        ensure!(&obj == e, "object digest or length mismatch");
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
fn inventory(db: &Connection, id: &Identity) -> Result<Inventory> {
    let ok: String = db.query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))?;
    ensure!(ok == "ok", "archive integrity check failed: {ok}");
    let cut = head(db)?;
    let obj_rev = object_revision(db)?;
    let cov_rev = coverage_revision(db)?;
    ensure!(
        cov_rev >= 0 && cov_rev <= cut,
        "coverage revision exceeds fact cut"
    );
    let mut stmt = db.prepare("SELECT hash,bytes,revision FROM objects ORDER BY hash")?;
    let mut objects = Vec::new();
    let mut seen_revs = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let hash: String = r.get(0)?;
        let bytes: u64 = r.get(1)?;
        let rev: i64 = r.get(2)?;
        validate_hash(&hash)?;
        ensure!(rev >= 1 && rev <= obj_rev, "object revision out of range");
        seen_revs.push(rev);
        objects.push(Object { hash, bytes });
    }
    ensure!(
        seen_revs.len() as i64 == obj_rev,
        "object revision count mismatch"
    );
    seen_revs.sort_unstable();
    for (idx, rev) in seen_revs.iter().enumerate() {
        ensure!(
            *rev == (idx as i64) + 1,
            "non-contiguous object publication revision"
        );
    }
    let mut stmt = db.prepare(
        "SELECT DISTINCT json_extract(CAST(raw AS TEXT),'$.payload.hash') AS h \
         FROM facts \
         WHERE stream IN ('attachment','statement') \
           AND typeof(h)='text' \
           AND h NOT IN (SELECT hash FROM objects) \
         ORDER BY h",
    )?;
    let missing = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(Inventory {
        archive: id.uid.clone(),
        account: id.account.clone(),
        cut,
        object_revision: obj_rev,
        coverage_revision: cov_rev,
        objects,
        missing,
    })
}
fn copy_objects(inv: &Inventory, src: &Path, dest: &Path) -> Result<()> {
    for obj in &inv.objects {
        let path = object_path(src, &obj.hash)?;
        ensure!(!path.is_symlink(), "unexpected linked object");
        publish(
            dest,
            File::open(&path).with_context(|| format!("missing required object {}", obj.hash))?,
            Some(obj),
        )?;
    }
    Ok(())
}
fn independent(src: &Path, dest: &Path) -> Result<()> {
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
    pub fn put_object(&mut self, reader: impl Read) -> Result<Object> {
        let obj = publish(&self.root, reader, None)?;
        self.record_object(obj)
    }
    /// Move verified bytes under the exclusive writer lock without copying them.
    /// A crash before the manifest commit may require a replay from offset zero.
    pub(crate) fn publish_verified(&mut self, partial: &Path, obj: Object) -> Result<()> {
        let path = object_path(&self.root, &obj.hash)?;
        let shard = path.parent().unwrap();
        fs::create_dir_all(shard)?;
        File::open(partial)?.sync_all()?;
        if path.try_exists()? {
            check_file(&path, &obj)?;
            fs::remove_file(partial)?;
        } else {
            fs::rename(partial, &path)?;
        }
        File::open(shard)?.sync_all()?;
        File::open(partial.parent().unwrap())?.sync_all()?;
        File::open(self.root.join("objects"))?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        self.record_object(obj)?;
        Ok(())
    }
    fn record_object(&mut self, obj: Object) -> Result<Object> {
        validate_hash(&obj.hash)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = tx
            .query_row(
                "SELECT bytes FROM objects WHERE hash=?1",
                [&obj.hash],
                |r| r.get::<_, u64>(0),
            )
            .optional()?
        {
            ensure!(
                existing == obj.bytes,
                "existing object size mismatch for {}",
                obj.hash
            );
            return Ok(obj);
        }
        let next_rev: i64 = tx.query_row(
            "UPDATE object_revisions SET revision = revision + 1 WHERE singleton = 1 RETURNING revision",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO objects(hash,bytes,revision) VALUES(?1,?2,?3)",
            params![obj.hash, obj.bytes, next_rev],
        )?;
        tx.commit()?;
        Ok(obj)
    }
    pub fn object(&self, hash: &str) -> Result<File> {
        let path = object_path(&self.root, hash)?;
        let size: u64 =
            self.db
                .query_row("SELECT bytes FROM objects WHERE hash=?", [hash], |r| {
                    r.get(0)
                })?;
        ensure!(
            !path.is_symlink() && path.is_file() && path.metadata()?.len() == size,
            "object missing or damaged"
        );
        Ok(File::open(path)?)
    }
    pub fn audit(&self) -> Result<Inventory> {
        let inv = inventory(&self.db, self.identity())?;
        for obj in &inv.objects {
            check_file(&object_path(&self.root, &obj.hash)?, obj)?;
        }
        verify_facts(&self.db, &inv.account)?;
        Ok(inv)
    }
    /// A bundle is valid only after atomic publication of its manifest.
    pub fn backup(&self, dest: &Path) -> Result<Inventory> {
        Ok(self.backup_point(dest)?.inventory)
    }
    /// Publish a local snapshot bundle and return its manifest identifier and cut metadata.
    pub fn backup_point(&self, dest: &Path) -> Result<BackupPoint> {
        independent(&self.root, dest)?;
        new_dir(dest)?;
        let guard = lock(dest)?;
        ensure!(fs::read_dir(dest)?.next().is_none(), "destination changed");
        let p = dest.join("facts.sqlite");
        self.db.backup(DatabaseName::Main, &p, None)?;
        let snap = Connection::open(&p)?;
        snap.execute_batch("PRAGMA journal_mode=DELETE;")?;
        let id = read_identity(&snap)?;
        let inv = inventory(&snap, &id)?;
        verify_facts(&snap, &id.account)?;
        drop(snap);
        copy_objects(&inv, &self.root, dest)?;
        let f = File::open(p)?;
        f.sync_all()?;
        let database = transfer(f, std::io::sink())?;
        let complete = inv.missing.is_empty();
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
        copy_objects(&manifest.inventory, bundle, tmp.path())?;
        let dbpath = tmp.path().join("archive.db");
        source.backup(DatabaseName::Main, &dbpath, None)?;
        let c = Connection::open(&dbpath)?;
        configure(&c, true)?;
        let mut next_incarnation = Uuid::new_v4().to_string();
        while next_incarnation == manifest.source_incarnation {
            next_incarnation = Uuid::new_v4().to_string();
        }
        c.execute("UPDATE identity SET incarnation=?", [&next_incarnation])?;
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
