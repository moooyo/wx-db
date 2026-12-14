//! Plaintext, portable local recovery bundles. Do not mistake a local snapshot for an independent backup.
use crate::{
    archive::{configure, head, lock, new_dir, read_identity, Archive, Fact, Identity},
    model::validate_hash,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, DatabaseName, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Object {
    pub hash: String,
    pub bytes: u64,
}
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Inventory {
    pub archive: String,
    pub account: String,
    pub cut: i64,
    pub objects: Vec<Object>,
    pub missing: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Manifest {
    format: String,
    database: Object,
    inventory: Inventory,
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
    let mut stmt = db.prepare("SELECT hash,bytes FROM objects ORDER BY hash")?;
    let objects = stmt
        .query_map([], |r| {
            Ok(Object {
                hash: r.get(0)?,
                bytes: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt=db.prepare("SELECT DISTINCT json_extract(CAST(raw AS TEXT),'$.payload.hash') AS h FROM facts WHERE stream IN ('attachment','statement') AND typeof(h)='text' AND h NOT IN (SELECT hash FROM objects) ORDER BY h")?;
    let missing = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(Inventory {
        archive: id.uid.clone(),
        account: id.account.clone(),
        cut: head(db)?,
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
    fn record_object(&self, obj: Object) -> Result<Object> {
        self.db.execute(
            "INSERT INTO objects VALUES(?,?) ON CONFLICT(hash) DO NOTHING",
            params![obj.hash, obj.bytes],
        )?;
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
        let mut s = self.db.prepare("SELECT uid,raw FROM facts ORDER BY seq")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let f = Fact::parse(r.get_ref(1)?.as_blob()?)?;
            ensure!(
                f.account == inv.account && f.uid == r.get_ref(0)?.as_str()?,
                "fact ownership mismatch"
            );
        }
        Ok(inv)
    }
    /// A bundle is valid only after atomic publication of its manifest.
    pub fn backup(&self, dest: &Path) -> Result<Inventory> {
        independent(&self.root, dest)?;
        new_dir(dest)?;
        let guard = lock(dest)?;
        ensure!(fs::read_dir(dest)?.next().is_none(), "destination changed");
        let p = dest.join("facts.sqlite");
        self.db.backup(DatabaseName::Main, &p, None)?;
        let snap = Connection::open(&p)?;
        snap.execute_batch("PRAGMA journal_mode=DELETE;")?;
        let inv = inventory(&snap, &read_identity(&snap)?)?;
        drop(snap);
        copy_objects(&inv, &self.root, dest)?;
        let f = File::open(p)?;
        f.sync_all()?;
        let database = transfer(f, std::io::sink())?;
        let manifest = Manifest {
            format: "wx-archive-bundle-2".into(),
            database,
            inventory: inv,
        };
        let mut tmp = tempfile::NamedTempFile::new_in(dest)?;
        serde_json::to_writer_pretty(&mut tmp, &manifest)?;
        tmp.as_file().sync_all()?;
        tmp.persist_noclobber(dest.join("manifest.json"))?;
        guard.sync_all()?;
        Ok(manifest.inventory)
    }
    pub fn restore(bundle: &Path, dest: &Path) -> Result<Self> {
        independent(bundle, dest)?;
        let manifest: Manifest =
            serde_json::from_reader(File::open(bundle.join("manifest.json"))?)?;
        ensure!(
            manifest.format == "wx-archive-bundle-2",
            "unsupported bundle format"
        );
        let p = bundle.join("facts.sqlite");
        check_file(&p, &manifest.database)?;
        let source = Connection::open_with_flags(&p, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let id = read_identity(&source)?;
        ensure!(
            inventory(&source, &id)? == manifest.inventory,
            "manifest does not match snapshot"
        );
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
        c.execute(
            "UPDATE identity SET incarnation=?",
            [Uuid::new_v4().to_string()],
        )?;
        drop(c);
        let recovered = Self::open(tmp.path())?;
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
