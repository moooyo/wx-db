//! Single-owner publication, crash replay and explicit repair. Nothing is inferred
//! from an unregistered filename. Directory enumeration is a maintenance operation.
use crate::{
    archive::Identity,
    model::validate_hash,
    recovery::{check_file, object_path, transfer, Object},
    Archive,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepairRequest {
    pub archive: Identity,
    pub object: Object,
    pub generation: u64,
    pub version: u64,
    pub ticket: String,
}

fn directory(path: &Path) -> Result<()> {
    ensure!(!path.is_symlink(), "unexpected custody directory link");
    fs::create_dir_all(path)?;
    ensure!(path.is_dir(), "invalid custody directory");
    Ok(())
}

pub(crate) fn sync(path: &Path) -> Result<()> {
    File::open(path)?.sync_all()?;
    Ok(())
}

pub(crate) fn scratch(dir: &Path, token: &str) -> Result<PathBuf> {
    ensure!(
        Uuid::parse_str(token)?.simple().to_string() == token,
        "invalid installation token"
    );
    ensure!(!dir.is_symlink(), "unexpected scratch directory link");
    Ok(dir.join(format!("{token}.tmp")))
}

impl Archive {
    pub fn pending_installs(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM install_intents", [], |r| r.get(0))?)
    }

    pub fn repair_request(&self, hash: &str) -> Result<RepairRequest> {
        validate_hash(hash)?;
        self.db
            .query_row(
                "SELECT bytes,generation,version,ticket FROM quarantined_objects
            JOIN local_copies USING(blob_id) JOIN blob_publications USING(blob_id)
            JOIN blob_identities USING(blob_id) WHERE digest=?",
                [hex::decode(hash)?],
                |r| {
                    Ok(RepairRequest {
                        archive: self.identity().clone(),
                        object: Object {
                            hash: hash.into(),
                            bytes: r.get(0)?,
                        },
                        generation: r.get(1)?,
                        version: r.get(2)?,
                        ticket: r.get(3)?,
                    })
                },
            )
            .context("no active repair request; run audit first")
    }

    /// The ticket fences stale repairs, even for a second loss on the same host.
    pub fn repair(&mut self, request: &RepairRequest, source: impl Read) -> Result<Object> {
        self.repair_with(request, |file| {
            transfer(source.take(request.object.bytes.saturating_add(1)), file)
        })
    }

    /// The producer must finish verification before returning a measured object.
    /// Only this installation path can seal or switch the staged file.
    pub(crate) fn repair_with(
        &mut self,
        request: &RepairRequest,
        write: impl FnOnce(&mut File) -> Result<Object>,
    ) -> Result<Object> {
        ensure!(
            self.repair_request(&request.object.hash)? == *request,
            "stale or mismatched repair request"
        );
        self.require_store()?;
        self.resume_installs()?;
        let fence = self.copy_fence.clone();
        let _guard = fence
            .try_write()
            .map_err(|_| anyhow::anyhow!("store pinned by snapshot"))?;
        self.install_with(Some(request), write)
    }

    pub fn put_object(&mut self, reader: impl Read) -> Result<Object> {
        self.install_with(None, |file| transfer(reader, file))
    }

    fn install_with(
        &mut self,
        repair: Option<&RepairRequest>,
        write: impl FnOnce(&mut File) -> Result<Object>,
    ) -> Result<Object> {
        if let Some(r) = repair {
            ensure!(
                self.repair_request(&r.object.hash)? == *r,
                "repair superseded during recovery"
            );
        } else {
            self.require_store()?;
            self.resume_installs()?;
        }
        let dir = self.root.join("pending");
        directory(&dir)?;
        let token = Uuid::new_v4().simple().to_string();
        let path = scratch(&dir, &token)?;
        // An unsealed input has no trusted digest. A restart must never publish a prefix.
        self.db.execute(
            "INSERT INTO install_intents(token,source) VALUES(?,'put')",
            [&token],
        )?;
        let mut created = false;
        let prepared = (|| -> Result<Object> {
            let mut file = File::create_new(&path)?;
            created = true;
            let obj = write(&mut file)?;
            if let Some(r) = repair {
                ensure!(obj == r.object, "repair digest or length mismatch");
            }
            ensure!(
                !self
                    .db
                    .prepare_cached("SELECT 1 FROM install_intents WHERE digest=?")?
                    .exists([hex::decode(&obj.hash)?])?,
                "unresolved installation for this digest"
            );
            self.require_store()?;
            let dest = object_path(&self.root, &obj.hash)?;
            if repair.is_none() && (dest.try_exists()? || dest.is_symlink()) {
                crate::recovery::check_copy(&dest, &obj, Some(self))?;
            }
            file.sync_all()?;
            sync(&dir)?;
            sync(&self.root)?;
            Ok(obj)
        })();
        let obj = match prepared {
            Ok(obj) => obj,
            Err(e) => {
                // This invocation owns only its own unsealed scratch file.
                if created && path.is_file() && !path.is_symlink() {
                    fs::remove_file(&path)?;
                }
                self.db.execute(
                    "DELETE FROM install_intents WHERE token=? AND digest IS NULL",
                    [&token],
                )?;
                return Err(e);
            }
        };
        let ticket = repair.map(|r| r.ticket.as_str());
        ensure!(self.db.execute("UPDATE install_intents SET digest=?,bytes=?,ticket=?,source=? WHERE token=? AND digest IS NULL",
            params![hex::decode(&obj.hash)?,obj.bytes,ticket,if repair.is_some(){"repair"}else{"put"},token])?==1,"lost publication intent");
        self.finish_install(&token, &path, obj, ticket, false)
    }

    /// The transport verifies its resumable prefix before handing it to the installer.
    pub(crate) fn publish_verified(&mut self, partial: &Path, obj: Object) -> Result<()> {
        let token = Uuid::new_v4().simple().to_string();
        ensure!(
            partial
                == self
                    .root
                    .join("incoming")
                    .join(format!("{}.part", obj.hash)),
            "wrong partial"
        );
        sync(partial)?;
        sync(partial.parent().unwrap())?;
        sync(&self.root)?;
        self.db.execute(
            "INSERT INTO install_intents(token,source,digest,bytes) VALUES(?,'transfer',?,?)",
            params![token, hex::decode(&obj.hash)?, obj.bytes],
        )?;
        self.finish_install(&token, partial, obj, None, false)?;
        Ok(())
    }

    fn finish_install(
        &mut self,
        token: &str,
        temp: &Path,
        obj: Object,
        ticket: Option<&str>,
        replay: bool,
    ) -> Result<Object> {
        self.require_store()?;
        let dest = object_path(&self.root, &obj.hash)?;
        let shard = dest.parent().unwrap();
        directory(shard)?;
        ensure!(
            !temp.is_symlink() && !dest.is_symlink(),
            "linked installation path"
        );
        ensure!(
            Uuid::parse_str(token)?.simple().to_string() == token,
            "invalid installation token"
        );
        let present = dest.try_exists()?;
        let mut installed = false;
        if let Some(key) = ticket {
            ensure!(
                self.repair_request(&obj.hash)?.ticket == key,
                "repair no longer current"
            );
            if present {
                ensure!(dest.is_file(), "repair target is not a regular file");
                if transfer(File::open(&dest)?, std::io::sink())? != obj {
                    check_file(temp, &obj)?;
                    let dir = self.root.join("suspect");
                    directory(&dir)?;
                    let saved = dir.join(token);
                    if !saved.try_exists()? {
                        fs::hard_link(&dest, &saved)?;
                    }
                    ensure!(
                        !saved.is_symlink()
                            && saved.is_file()
                            && transfer(File::open(&dest)?, std::io::sink())?
                                == transfer(File::open(&saved)?, std::io::sink())?,
                        "suspect copy changed"
                    );
                    sync(&saved)?;
                    sync(&dir)?;
                    sync(&self.root)?;
                    fs::remove_file(&dest)?;
                }
            }
        }
        if dest.try_exists()? {
            check_file(&dest, &obj)?;
        } else {
            if replay {
                check_file(temp, &obj)?;
            }
            // link(2) installs without replacing a name, also across a process crash.
            fs::hard_link(temp, &dest)?;
            installed = true;
        }
        sync(&dest)?;
        sync(shard)?;
        sync(&self.root.join("objects"))?;
        sync(&self.root)?;
        if temp.try_exists()? {
            if replay {
                check_file(temp, &obj)?;
            }
            fs::remove_file(temp)?;
            sync(temp.parent().unwrap())?;
        }
        self.record_object(obj, token, installed || ticket.is_some() || replay)
    }

    // Only the exclusive writer may replay unsealed puts. Preserve the exact
    // scratch inode before retiring its name; a crash between the two links
    // is replayable. No digest, publication or receipt is inferred here.
    fn preserve_unsealed(&self, token: &str) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        self.require_store()?;
        let pending = self.root.join("pending");
        let temp = scratch(&pending, token)?;
        let dir = self.root.join("suspect");
        let saved = dir.join(format!("unsealed-{token}"));
        ensure!(!dir.is_symlink(), "linked suspect directory");
        match fs::symlink_metadata(&temp) {
            Ok(meta) => {
                ensure!(meta.is_file(), "invalid unsealed input");
                directory(&dir)?;
                match fs::hard_link(&temp, &saved) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(e) => return Err(e.into()),
                }
                let dst = fs::symlink_metadata(&saved)?;
                ensure!(
                    dst.is_file() && (meta.dev(), meta.ino()) == (dst.dev(), dst.ino()),
                    "conflicting interrupted input"
                );
                sync(&saved)?;
                sync(&dir)?;
                sync(&self.root)?;
                self.require_store()?;
                fs::remove_file(&temp)?;
                sync(&pending)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Before create, or after durable preservation but before the
                // intent was retired. Do not follow an unexpected link.
                match fs::symlink_metadata(&saved) {
                    Ok(m) => {
                        ensure!(m.is_file(), "invalid interrupted input");
                        sync(&pending)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
        self.db.execute(
            "DELETE FROM install_intents WHERE token=? AND source='put' AND digest IS NULL",
            [token],
        )?;
        Ok(())
    }

    pub(crate) fn resume_installs(&mut self) -> Result<()> {
        if self.pending_installs()? == 0 {
            return Ok(());
        }
        let mut cursor = String::new();
        while let Some(token) = self.db.query_row(
            "SELECT token FROM install_intents WHERE digest IS NULL AND token>? ORDER BY token LIMIT 1",
            [&cursor], |row| row.get::<_,String>(0),
        ).optional()? {
            if self.preserve_unsealed(&token).is_err() {
                eprintln!("Interrupted input requires review; protection remains blocked");
            }
            cursor = token;
        }
        let mut after = String::new();
        loop {
            let row = self
                .db
                .query_row(
                    "SELECT token,source,digest,bytes,ticket FROM install_intents
                 WHERE digest IS NOT NULL AND token>? ORDER BY token LIMIT 1",
                    [&after],
                    |r| {
                        let obj = Object {
                            hash: hex::encode(r.get::<_, Vec<u8>>(2)?),
                            bytes: r.get(3)?,
                        };
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            obj,
                            r.get::<_, Option<String>>(4)?,
                        ))
                    },
                )
                .optional()?;
            let Some((token, source, obj, ticket)) = row else {
                break;
            };
            let fence = self.copy_fence.clone();
            let _guard = if ticket.is_some() {
                let Ok(lock) = fence.try_write() else {
                    after = token;
                    continue;
                };
                Some(lock)
            } else {
                None
            };
            let temp = if source == "transfer" {
                let incoming = self.root.join("incoming");
                ensure!(!incoming.is_symlink(), "linked incoming directory");
                incoming.join(format!("{}.part", obj.hash))
            } else {
                scratch(&self.root.join("pending"), &token)?
            };
            // A bad intent blocks a complete backup, not access to other originals.
            if let Err(err) = self.finish_install(&token, &temp, obj, ticket.as_deref(), true) {
                eprintln!("Publication {token} requires review: {err:#}");
            }
            after = token;
        }
        Ok(())
    }
}

/// Counts cover the complete scan. Diagnostic names are deliberately sampled.
#[derive(Default, Debug, Serialize)]
pub struct CustodyReport {
    pub pending_installs: u64,
    pub registered: u64,
    pub unavailable: u64,
    pub unregistered: u64,
    pub unregistered_bytes: u64,
    pub partials: u64,
    pub partial_bytes: u64,
    pub preserved_suspects: u64,
    pub interrupted_inputs: u64,
    pub interrupted_bytes: u64,
    pub examples: Vec<String>,
}
impl CustodyReport {
    pub fn clean(&self) -> bool {
        self.pending_installs == 0 && self.unavailable == 0 && self.unregistered == 0
    }
    fn unknown(&mut self, root: &Path, entry: &fs::DirEntry) -> Result<()> {
        self.unregistered += 1;
        if entry.file_type()?.is_file() {
            self.unregistered_bytes += entry.metadata()?.len();
        }
        if self.examples.len() < 32 {
            self.examples.push(
                entry
                    .path()
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        Ok(())
    }
}

/// Never follow a symlink while walking directories. Unknown data is reported, not deleted.
pub(crate) fn walk(dir: &Path, mut visit: impl FnMut(fs::DirEntry) -> Result<()>) -> Result<()> {
    ensure!(!dir.is_symlink(), "linked custody directory");
    if dir.try_exists()? {
        for entry in fs::read_dir(dir)? {
            visit(entry?)?;
        }
    }
    Ok(())
}

impl Archive {
    /// Reverse sweep is deliberately separate from normal object reads and from
    /// ingest. Backups and full audits may not silently ignore orphaned originals.
    pub(crate) fn reverse_scan(&self) -> Result<CustodyReport> {
        self.reverse_scan_with(&Default::default())
    }
    pub(crate) fn reverse_scan_with(
        &self,
        progress: &crate::protection::Progress,
    ) -> Result<CustodyReport> {
        self.require_store()?;
        let mut visited = 0u64;
        let mut report = CustodyReport {
            pending_installs: self.pending_installs()?,
            ..Default::default()
        };
        walk(&self.root.join("objects"), |shard| {
            let prefix = shard.file_name();
            if prefix == crate::scrub::MARKER {
                return Ok(());
            }
            if !shard.file_type()?.is_dir()
                || !prefix.to_str().is_some_and(|s| {
                    s.len() == 2
                        && s.bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
            {
                return report.unknown(&self.root, &shard);
            }
            walk(&shard.path(), |file| {
                visited += 1;
                if visited.is_multiple_of(512) {
                    progress.advance()?;
                }
                let name = file.file_name();
                if let Some(hash) = name.to_str().filter(|h| validate_hash(h).is_ok()) {
                    if file.file_type()?.is_file()
                        && prefix == hash[..2]
                        && crate::vault::published_size(&self.db, hash)?.is_some()
                    {
                        return Ok(());
                    }
                }
                report.unknown(&self.root, &file)
            })
        })?;
        walk(&self.root.join("pending"), |file| {
            report.unknown(&self.root, &file)
        })?;
        walk(&self.root.join("incoming"), |file| {
            let name = file.file_name();
            if let Some(hash) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".part"))
                .filter(|h| validate_hash(h).is_ok())
            {
                if file.file_type()?.is_file() {
                    let bytes = file.metadata()?.len();
                    if self
                        .db
                        .prepare_cached(
                            "SELECT 1 FROM incoming_claims WHERE digest=? AND bytes>=?",
                        )?
                        .exists(params![hex::decode(hash)?, bytes])?
                    {
                        report.partials += 1;
                        report.partial_bytes += bytes;
                        return Ok(());
                    }
                }
            }
            report.unknown(&self.root, &file)
        })?;
        walk(&self.root.join("suspect"), |file| {
            if file.file_type()?.is_file() {
                report.preserved_suspects += 1;
                if file
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("unsealed-"))
                {
                    report.interrupted_inputs += 1;
                    report.interrupted_bytes += file.metadata()?.len();
                }
                Ok(())
            } else {
                report.unknown(&self.root, &file)
            }
        })?;
        Ok(report)
    }

    pub fn custody(&self) -> Result<CustodyReport> {
        let mut report = self.reverse_scan()?;
        let mut stmt = self.db.prepare(
            "SELECT digest,bytes FROM blob_identities JOIN blob_publications USING(blob_id)",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let obj = Object {
                hash: hex::encode(r.get::<_, Vec<u8>>(0)?),
                bytes: r.get(1)?,
            };
            self.require_store()?;
            let path = object_path(&self.root, &obj.hash)?;
            report.registered += 1;
            if let Err(err) = crate::recovery::check_copy(&path, &obj, Some(self)) {
                if !crate::vault::quarantined(&self.db, &obj.hash)? {
                    return Err(err);
                }
                report.unavailable += 1;
                if report.examples.len() < 32 {
                    report.examples.push(obj.hash);
                }
            }
        }
        Ok(report)
    }
}
