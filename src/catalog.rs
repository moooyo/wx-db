//! A replaceable, coordinated projection. A dirty room and a processed cursor commit together.
use crate::{
    archive::{configure, Archive, Fact},
    model::{key, resolve, Claim, Current, Derivation, Name, Root},
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::Serialize;
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};
use uuid::Uuid;

mod reader;
pub use reader::ReadLimit;
mod delta;
mod verify;
use delta::Delta;
pub use verify::RoomAudit;

const SCHEMA: &str = r#"
PRAGMA user_version=2;
CREATE TABLE state(singleton INTEGER PRIMARY KEY CHECK(singleton=1),archive TEXT NOT NULL,incarnation TEXT NOT NULL,epoch TEXT NOT NULL,consumed INTEGER NOT NULL DEFAULT 0,name_seq INTEGER NOT NULL DEFAULT 0) STRICT;
CREATE TABLE catalog_blobs(id INTEGER PRIMARY KEY, digest BLOB NOT NULL UNIQUE CHECK(length(digest)=32)) STRICT;
CREATE TABLE claims(anchor TEXT PRIMARY KEY, version INTEGER NOT NULL, uid TEXT NOT NULL, room TEXT, kind TEXT NOT NULL, blob INTEGER REFERENCES catalog_blobs(id), value TEXT NOT NULL) STRICT;
CREATE INDEX rooms ON claims(room,anchor);
CREATE INDEX declared_ranges ON claims(anchor) WHERE kind='coverage';
-- Both directions must use two equality terms; a room-only probe scans the whole chat.
CREATE TABLE server_refs(anchor TEXT NOT NULL,room TEXT NOT NULL,server_id INTEGER NOT NULL,PRIMARY KEY(anchor,room,server_id)) STRICT, WITHOUT ROWID;
CREATE INDEX server_targets ON server_refs(room,server_id);
CREATE TABLE anchor_refs(anchor TEXT NOT NULL,room TEXT NOT NULL,target TEXT NOT NULL,PRIMARY KEY(anchor,room,target)) STRICT, WITHOUT ROWID;
CREATE INDEX anchor_targets ON anchor_refs(room,target);
CREATE INDEX blobs ON claims(blob,kind) WHERE blob IS NOT NULL;
CREATE TABLE names(anchor TEXT NOT NULL,version INTEGER NOT NULL,uid TEXT NOT NULL,name TEXT NOT NULL,PRIMARY KEY(anchor,version)) STRICT;
CREATE TABLE dirty(room TEXT PRIMARY KEY) STRICT;
CREATE TABLE issues(uid TEXT NOT NULL,room TEXT,reason TEXT NOT NULL,PRIMARY KEY(uid,reason)) STRICT;
CREATE INDEX affected ON issues(room,uid);
CREATE TABLE ordinals(id INTEGER PRIMARY KEY,value TEXT NOT NULL UNIQUE) STRICT;
CREATE TABLE changes(seq INTEGER PRIMARY KEY, id INTEGER NOT NULL) STRICT;
CREATE TABLE messages(id INTEGER PRIMARY KEY,handle TEXT NOT NULL UNIQUE,version INTEGER NOT NULL,room TEXT NOT NULL,time INTEGER NOT NULL,ordering INTEGER NOT NULL,json TEXT NOT NULL) STRICT;
CREATE INDEX timeline ON messages(room,ordering,time,handle);
CREATE TABLE skipped(id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,reason TEXT NOT NULL) STRICT;
CREATE TABLE handles(alias TEXT PRIMARY KEY, id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE) STRICT;
CREATE INDEX owner ON handles(id);
CREATE TABLE invalid(id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE) STRICT;
CREATE TABLE binding(id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,blob INTEGER NOT NULL REFERENCES catalog_blobs(id),PRIMARY KEY(id,blob)) STRICT, WITHOUT ROWID;
CREATE INDEX object_roots ON binding(blob,id);
"#;
pub struct Catalog {
    pub(crate) limit: Option<ReadLimit>,
    pub(crate) db: Connection,
    pub epoch: String,
}
#[derive(Debug, Serialize, serde::Deserialize)]
pub struct Health {
    pub consumed: i64,
    pub messages: i64,
    pub unresolved: i64,
    pub dirty_rooms: i64,
    pub changes: i64,
    pub names: i64,
}
#[derive(Debug, Clone, Serialize)]
pub struct PersonName {
    pub current: bool,
    pub name: Name,
    pub version: i64,
    pub uid: String,
}
fn fresh(dir: &Path, archive: &Archive) -> Result<Catalog> {
    fs::create_dir_all(dir)?;
    let epoch = Uuid::new_v4().to_string();
    let path = dir.join(&epoch);
    fs::create_dir(&path)?;
    let db = Connection::open(path.join("catalog.db"))?;
    configure(&db, false)?;
    db.execute_batch(SCHEMA)?;
    db.execute(
        "INSERT INTO state(singleton,archive,incarnation,epoch) VALUES(1,?,?,?)",
        params![
            archive.identity().uid,
            archive.identity().incarnation,
            epoch
        ],
    )?;
    Ok(Catalog {
        db,
        epoch,
        limit: None,
    })
}
impl Catalog {
    pub(crate) fn stage(archive: &Archive) -> Result<Self> {
        let mut c = fresh(&archive.root.join("catalog"), archive)?;
        c.advance(archive)?;
        Ok(c)
    }
    pub(crate) fn activate(&self, archive: &Archive) -> Result<()> {
        self.check(archive)?;
        // The independent projector publishes its own internally consistent
        // prefix. New commits are coalesced by the owner and caught up next.
        // Offline activation still requires equality under the exclusive writer.
        let ready: bool = self.db.query_row(
            "SELECT consumed<=?1 AND (consumed=?1 OR ?2) AND NOT EXISTS(SELECT 1 FROM dirty) FROM state",
            params![archive.head()?,archive.db.is_readonly(rusqlite::DatabaseName::Main)?],
            |r| r.get(0),
        )?;
        ensure!(ready, "catalog behind the archive");
        let dir = archive.root.join("catalog");
        let mut pointer = tempfile::NamedTempFile::new_in(&dir)?;
        pointer.write_all(self.epoch.as_bytes())?;
        pointer.as_file().sync_all()?;
        pointer.persist(dir.join("current"))?;
        File::open(&dir)?.sync_all()?;
        Ok(())
    }
    pub fn rebuild(archive: &Archive) -> Result<Self> {
        let c = Self::stage(archive)?;
        c.activate(archive)?;
        Ok(c)
    }
    pub fn open(archive: &Archive) -> Result<Self> {
        let dir = archive.root.join("catalog");
        let pointer = dir.join("current");
        if !pointer.try_exists()? {
            return Self::rebuild(archive);
        }
        let epoch = fs::read_to_string(pointer)?;
        Uuid::parse_str(&epoch)?;
        let db = Connection::open_with_flags(
            dir.join(&epoch).join("catalog.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .context("catalog missing; run rebuild")?;
        let format: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        ensure!(format == 2, "catalog format changed; run rebuild");
        let mut c = Self {
            db,
            epoch,
            limit: None,
        };
        c.check(archive)?;
        configure(&c.db, false)?;
        c.advance(archive)?;
        Ok(c)
    }
    pub(crate) fn check(&self, archive: &Archive) -> Result<()> {
        let ok: bool = self.db.query_row(
            "SELECT archive=? AND incarnation=? AND epoch=? AND consumed<=? FROM state WHERE singleton=1",
            params![archive.identity().uid, archive.identity().incarnation, self.epoch, archive.head()?],
            |r| r.get(0),
        )?;
        ensure!(ok, "catalog mismatch; run rebuild");
        Ok(())
    }
    pub(crate) fn has_dirty_rooms(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT EXISTS(SELECT 1 FROM dirty)", [], |r| r.get(0))?)
    }
    pub(crate) fn cut(&self) -> Result<(i64, u64, bool)> {
        Ok(self.db.query_row("SELECT consumed, (SELECT coalesce(max(seq),0) FROM changes), EXISTS(SELECT 1 FROM issues) OR EXISTS(SELECT 1 FROM dirty) OR EXISTS(SELECT 1 FROM skipped) FROM state WHERE singleton=1", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)
    }
    /// This cut belongs to the projection, not a concurrently advancing owner.
    pub fn consumed(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT consumed FROM state", [], |r| r.get(0))?)
    }
    /// Append-only name revisions. The browser can detect new aliases without
    /// scanning all messages or historical names on every inbox notification.
    pub fn name_seq(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT name_seq FROM state", [], |r| r.get(0))?)
    }
    pub fn health(&self) -> Result<Health> {
        Ok(self.db.query_row("SELECT consumed,(SELECT count(*) FROM messages),(SELECT count(*) FROM issues)+(SELECT count(*) FROM skipped),(SELECT count(*) FROM dirty),(SELECT coalesce(max(seq),0) FROM changes),(SELECT count(*) FROM names) FROM state",[],|r|Ok(Health{consumed:r.get(0)?,messages:r.get(1)?,unresolved:r.get(2)?,dirty_rooms:r.get(3)?,changes:r.get(4)?,names:r.get(5)?}))?)
    }
    pub fn issues(&self) -> Result<Vec<(String, String)>> {
        let mut s = self
            .db
            .prepare("SELECT uid,reason FROM issues UNION ALL SELECT handle AS uid,reason FROM skipped JOIN messages USING(id) ORDER BY uid,reason")?;
        let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
    pub fn advance(&mut self, archive: &Archive) -> Result<()> {
        self.check(archive)?;
        let mut seq = self.cut()?.0;
        let cut = archive.head()?;
        // Small updates resolve their entire affected graph in the cursor transaction.
        // Bulk imports and interrupted room replays retain durable dirty markers.
        let small_delta = seq > 0 && cut - seq <= 512;
        while seq < cut {
            let mut s = archive.db.prepare_cached(
                "SELECT seq,raw FROM facts WHERE seq>? AND seq<=? ORDER BY seq LIMIT 512",
            )?;
            let mut rs = s.query(params![seq, cut])?;
            let tx = self.db.transaction()?;
            let mut delta = small_delta.then(Delta::default);
            while let Some(row) = rs.next()? {
                seq = row.get(0)?;
                let f = Fact::parse(row.get_ref(1)?.as_blob()?)?;
                apply_claim(&tx, &f, delta.as_mut())?;
            }
            if let Some(delta) = delta {
                delta.resolve(&tx)?;
            }
            tx.execute("UPDATE state SET consumed=?", [seq])?;
            tx.commit()?;
        }
        while let Some(room) = self
            .db
            .query_row("SELECT room FROM dirty ORDER BY room LIMIT 1", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
        {
            let tx = self.db.transaction()?;
            recompute(&tx, &room)?;
            tx.execute("DELETE FROM dirty WHERE room=?", [room])?;
            tx.commit()?;
        }
        Ok(())
    }
    pub fn names(&self) -> Result<Vec<PersonName>> {
        let mut s=self.db.prepare("SELECT n.version=c.version,n.name,n.version,n.uid FROM names n JOIN claims c USING(anchor) ORDER BY n.anchor,n.version")?;
        let mut rs = s.query([])?;
        let mut out = vec![];
        while let Some(r) = rs.next()? {
            out.push(PersonName {
                current: r.get(0)?,
                name: serde_json::from_str(r.get_ref(1)?.as_str()?)?,
                version: r.get(2)?,
                uid: r.get(3)?,
            });
        }
        Ok(out)
    }
    pub fn get(&self, handle: &str) -> Result<Root> {
        ensure!(!self.has_dirty_rooms()?, "catalog reconciliation pending");
        let json: String = self
            .db
            .query_row(
                "SELECT m.json FROM messages m JOIN handles h USING(id) WHERE h.alias=?",
                [handle],
                |r| r.get(0),
            )
            .context("unknown message handle")?;
        Ok(serde_json::from_str(&json)?)
    }
    pub fn timeline(&self, room: &str, limit: usize) -> Result<Vec<Root>> {
        ensure!(!self.has_dirty_rooms()?, "catalog reconciliation pending");
        let mut s=self.db.prepare("SELECT json FROM messages WHERE room=? ORDER BY ordering DESC,time DESC,handle DESC LIMIT ?")?;
        let mut rs = s.query(params![room, limit.min(500)])?;
        read_roots(&mut rs)
    }
    pub fn context(&self, handle: &str, radius: usize) -> Result<Vec<Root>> {
        let root = self.get(handle)?;
        let m = &root.message;
        let n = radius.min(100);
        let mut s=self.db.prepare("WITH prev AS (SELECT * FROM messages WHERE room=?1 AND (ordering,time,handle)<(?2,?3,?4) ORDER BY ordering DESC,time DESC,handle DESC LIMIT ?5), next AS (SELECT * FROM messages WHERE room=?1 AND (ordering,time,handle)>=(?2,?3,?4) ORDER BY ordering,time,handle LIMIT ?6) SELECT json FROM (SELECT * FROM prev UNION ALL SELECT * FROM next) ORDER BY ordering,time,handle")?;
        let mut rs = s.query(params![m.room, m.order, m.time, root.handle, n, n + 1])?;
        read_roots(&mut rs)
    }
    pub fn derivations(&self, hash: &str) -> Result<Vec<Derivation>> {
        let mut s = self.db.prepare(
            "SELECT value FROM claims WHERE kind='derivation' AND blob=(SELECT id FROM catalog_blobs WHERE digest=?) ORDER BY anchor",
        )?;
        let mut rs = s.query([hex::decode(hash)?])?;
        let mut out = vec![];
        while let Some(r) = rs.next()? {
            if let Claim::Derivation(v) = serde_json::from_str(r.get_ref(0)?.as_str()?)? {
                out.push(v);
            }
        }
        Ok(out)
    }
}
fn read_roots(rs: &mut rusqlite::Rows<'_>) -> Result<Vec<Root>> {
    let mut v = vec![];
    while let Some(r) = rs.next()? {
        v.push(serde_json::from_str(r.get_ref(0)?.as_str()?)?);
    }
    Ok(v)
}
/// Local to this projection generation. No Archive or Journal integer crosses here.
fn catalog_blob(tx: &Transaction<'_>, hash: &str) -> Result<i64> {
    let digest = hex::decode(hash)?;
    tx.prepare_cached(
        "INSERT INTO catalog_blobs(digest) VALUES(?) ON CONFLICT(digest) DO NOTHING",
    )?
    .execute([&digest])?;
    Ok(tx
        .prepare_cached("SELECT id FROM catalog_blobs WHERE digest=?")?
        .query_row([digest], |row| row.get(0))?)
}
fn apply_claim(tx: &Transaction<'_>, f: &Fact, delta: Option<&mut Delta>) -> Result<()> {
    if matches!(
        f.stream.as_str(),
        "statement" | "ledger_decision" | "resource_binding"
    ) {
        return Ok(());
    }
    if f.producer == "owner-recovery"
        && matches!(f.stream.as_str(), "recovery_drill" | "recovery_revocation")
    {
        return Ok(());
    }
    if f.stream == "article_capture" && f.producer == "owner-html" && f.generation == "offline-1" {
        if serde_json::from_value::<crate::snapshots::Capture>(f.payload["capture"].clone())
            .is_err()
        {
            tx.execute(
                "INSERT INTO issues(uid,reason) VALUES(?,'invalid_capture')",
                [&f.uid],
            )?;
        }
        return Ok(());
    }
    if f.stream == "received_push" {
        let issue = match f.payload["xml"]
            .as_str()
            .and_then(|xml| crate::push::parse(xml.as_bytes()).ok())
        {
            None => "invalid_push",
            Some(push) if !push.gaps.is_empty() => "push_gaps",
            Some(_) => return Ok(()),
        };
        tx.execute(
            "INSERT INTO issues(uid,reason) VALUES(?,?)",
            params![f.uid, issue],
        )?;
        return Ok(());
    }
    let claim = match Claim::parse(f) {
        Ok(c) => c,
        Err(_) => {
            tx.execute(
                "INSERT INTO issues(uid,reason) VALUES(?,'unsupported_or_invalid')",
                [&f.uid],
            )?;
            return Ok(());
        }
    };
    let a = f.anchor();
    let room = claim.room();
    let blob = match &claim {
        Claim::Derivation(d) => Some(&d.hash),
        Claim::Selection(d) => Some(&d.hash),
        Claim::Attachment(m) => Some(&m.hash),
        _ => None,
    };
    let blob = blob.map(|hash| catalog_blob(tx, hash)).transpose()?;
    if let Claim::Name(n) = &claim {
        tx.execute("UPDATE state SET name_seq=name_seq+1", [])?;
        tx.execute(
            "INSERT INTO names VALUES(?,?,?,?)",
            params![a, f.version, f.uid, serde_json::to_string(n)?],
        )?;
    }
    let old: Option<(i64, Option<String>, Option<i64>)> = tx
        .prepare_cached("SELECT version,room,blob FROM claims WHERE anchor=?")?
        .query_row([&a], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((v, r, h)) = &old {
        if *v > f.version {
            return Ok(());
        }
        if r.as_deref() != room {
            if let Some(prev) = r {
                dirty(tx, prev)?;
                if let Some(next) = room {
                    dirty(tx, next)?;
                }
                // A move can bring a handle into a room sorted before its former owner.
                if f.stream == "message" {
                    tx.execute(
                        "INSERT INTO changes(id) SELECT id FROM handles WHERE alias=?",
                        [&a],
                    )?;
                    tx.execute(
                        "DELETE FROM messages WHERE id IN (SELECT id FROM handles WHERE alias=?)",
                        [&a],
                    )?;
                }
            }
        }
        if matches!(f.stream.as_str(), "derivation" | "selection") {
            if let Some(prev) = h {
                invalidate_object(tx, *prev, delta.is_some())?;
            }
        }
    }
    let incremental = delta.is_some();
    if let Some(r) = room {
        if let Some(changes) = delta {
            changes.touch(tx, r, &a, old.is_some())?;
        } else {
            dirty(tx, r)?;
        }
        delta::replace_edges(tx, &claim, r, &a, old.is_some())?;
    }
    tx.prepare_cached("INSERT INTO claims VALUES(?,?,?,?,?,?,?) ON CONFLICT(anchor) DO UPDATE SET version=excluded.version,uid=excluded.uid,room=excluded.room,blob=excluded.blob,value=excluded.value")?.execute(params![a,f.version,f.uid,room,f.stream,blob,serde_json::to_string(&claim)?])?;
    if matches!(f.stream.as_str(), "derivation" | "selection") {
        if let Some(hash) = blob {
            invalidate_object(tx, hash, incremental)?;
        }
    }
    Ok(())
}
fn dirty(tx: &Transaction<'_>, room: &str) -> Result<()> {
    tx.prepare_cached("INSERT OR IGNORE INTO dirty VALUES(?)")?
        .execute([room])?;
    Ok(())
}
fn invalidate_object(tx: &Transaction<'_>, blob: i64, incremental: bool) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO invalid SELECT id FROM binding WHERE blob=?",
        [blob],
    )?;
    if !incremental {
        tx.execute("INSERT OR IGNORE INTO dirty SELECT DISTINCT room FROM claims WHERE kind='attachment' AND blob=?",[blob])?;
    }
    Ok(())
}
fn ordinal(tx: &Transaction<'_>, s: &str) -> Result<()> {
    tx.prepare_cached("INSERT INTO ordinals(value) VALUES(?) ON CONFLICT(value) DO NOTHING")?
        .execute([s])?;
    Ok(())
}
fn recompute(tx: &Transaction<'_>, room: &str) -> Result<()> {
    let mut stmt =
        tx.prepare("SELECT anchor,uid,value FROM claims WHERE room=? ORDER BY anchor")?;
    let mut rs = stmt.query([room])?;
    let mut rows = vec![];
    while let Some(r) = rs.next()? {
        rows.push(Current {
            anchor: r.get(0)?,
            uid: r.get(1)?,
            claim: serde_json::from_str(r.get_ref(2)?.as_str()?)?,
        });
    }
    publish_rows(tx, room, &rows, true)
}
fn publish_rows(tx: &Transaction<'_>, room: &str, rows: &[Current], full: bool) -> Result<()> {
    let resolved = resolve(rows);
    ordinal(tx, room)?;
    if full {
        tx.execute("DELETE FROM issues WHERE room=?", [room])?;
    } else {
        let mut remove = tx.prepare_cached("DELETE FROM issues WHERE uid=? AND room=?")?;
        for row in rows {
            remove.execute(params![row.uid, room])?;
        }
    }
    for i in resolved.issues {
        tx.prepare_cached("INSERT OR IGNORE INTO issues VALUES(?,?,?)")?
            .execute(params![i.uid, room, i.reason])?;
    }
    // Re-evaluate the room as a set, but only publish changes for roots that differ.
    let mut updated = resolved.roots;
    let mut obsolete = Vec::new();
    let mut compare = |row: &rusqlite::Row<'_>| -> Result<()> {
        let h = row.get_ref(1)?.as_str()?;
        if !row.get::<_, bool>(3)?
            && updated
                .get(h)
                .map(serde_json::to_string)
                .transpose()?
                .as_deref()
                == Some(row.get_ref(2)?.as_str()?)
        {
            updated.remove(h);
        } else {
            obsolete.push((row.get::<_, i64>(0)?, !updated.contains_key(h)));
        }
        Ok(())
    };
    if full {
        let mut previous = tx.prepare(
            "SELECT id,handle,json,id IN (SELECT id FROM invalid) FROM messages WHERE room=?",
        )?;
        let mut existing = previous.query([room])?;
        while let Some(row) = existing.next()? {
            compare(row)?;
        }
    } else {
        // Every old root handle is itself a physical message anchor, even after a split.
        let mut previous=tx.prepare_cached("SELECT id,handle,json,id IN (SELECT id FROM invalid) FROM messages WHERE handle=? AND room=?")?;
        for item in rows {
            if matches!(item.claim, Claim::Message(_)) {
                if let Some(row) = previous.query(params![item.anchor, room])?.next()? {
                    compare(row)?;
                }
            }
        }
    }
    for (id, deleted) in obsolete {
        if deleted {
            tx.prepare_cached("INSERT INTO changes(id) VALUES(?)")?
                .execute([id])?;
        }
        tx.prepare_cached("DELETE FROM invalid WHERE id=?")?
            .execute([id])?;
        tx.prepare_cached("DELETE FROM messages WHERE id=?")?
            .execute([id])?;
    }
    for r in updated.values() {
        insert_root(tx, r)?;
    }
    Ok(())
}
fn insert_root(tx: &Transaction<'_>, r: &Root) -> Result<()> {
    let h = &r.handle;
    let m = &r.message;
    let room = &m.room;
    ordinal(tx, &m.sender)?;
    let id = key(h);
    tx.prepare_cached("INSERT INTO changes(id) VALUES(?)")?
        .execute([id])?;
    let v = tx.last_insert_rowid();
    tx.prepare_cached("INSERT INTO messages VALUES(?,?,?,?,?,?,?)")?
        .execute(params![
            id,
            h,
            v,
            room,
            m.time,
            m.order,
            serde_json::to_string(&r)?
        ])?;
    for alias in &r.anchors {
        tx.prepare_cached("INSERT INTO handles VALUES(?,?)")?
            .execute(params![alias, id])?;
    }
    for a in &r.attachments {
        tx.prepare_cached("INSERT OR IGNORE INTO binding VALUES(?,?)")?
            .execute(params![id, catalog_blob(tx, &a.hash)?])?;
    }
    Ok(())
}
