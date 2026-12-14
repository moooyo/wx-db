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

const SCHEMA: &str = r#"
CREATE TABLE state(singleton INTEGER PRIMARY KEY CHECK(singleton=1),archive TEXT NOT NULL,incarnation TEXT NOT NULL,epoch TEXT NOT NULL,consumed INTEGER NOT NULL DEFAULT 0) STRICT;
CREATE TABLE claims(anchor TEXT PRIMARY KEY, version INTEGER NOT NULL, uid TEXT NOT NULL, room TEXT, kind TEXT NOT NULL, blob TEXT, value TEXT NOT NULL) STRICT;
CREATE INDEX rooms ON claims(room,anchor);
CREATE INDEX declared_ranges ON claims(anchor) WHERE kind='coverage';
CREATE TABLE server_refs(anchor TEXT NOT NULL,room TEXT NOT NULL,server_id INTEGER NOT NULL,PRIMARY KEY(anchor,server_id)) STRICT, WITHOUT ROWID;
CREATE INDEX server_targets ON server_refs(room,server_id);
CREATE INDEX blobs ON claims(blob,kind) WHERE blob IS NOT NULL;
CREATE TABLE names(anchor TEXT NOT NULL,version INTEGER NOT NULL,uid TEXT NOT NULL,name TEXT NOT NULL,PRIMARY KEY(anchor,version)) STRICT;
CREATE TABLE dirty(room TEXT PRIMARY KEY) STRICT;
CREATE TABLE issues(uid TEXT NOT NULL,room TEXT,reason TEXT NOT NULL,PRIMARY KEY(uid,reason)) STRICT;
CREATE INDEX affected ON issues(room);
CREATE TABLE ordinals(id INTEGER PRIMARY KEY,value TEXT NOT NULL UNIQUE) STRICT;
CREATE TABLE changes(seq INTEGER PRIMARY KEY, id INTEGER NOT NULL) STRICT;
CREATE TABLE messages(id INTEGER PRIMARY KEY,handle TEXT NOT NULL UNIQUE,version INTEGER NOT NULL,room TEXT NOT NULL,time INTEGER NOT NULL,ordering INTEGER NOT NULL,json TEXT NOT NULL) STRICT;
CREATE INDEX timeline ON messages(room,ordering,time,handle);
CREATE TABLE skipped(id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,reason TEXT NOT NULL) STRICT;
CREATE TABLE handles(alias TEXT PRIMARY KEY, id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE) STRICT;
CREATE INDEX owner ON handles(id);
CREATE TABLE invalid(id INTEGER PRIMARY KEY) STRICT;
CREATE TABLE binding(id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,hash TEXT NOT NULL,PRIMARY KEY(id,hash)) STRICT;
CREATE INDEX object_roots ON binding(hash,id);
"#;
pub struct Catalog {
    pub(crate) db: Connection,
    pub epoch: String,
}
#[derive(Debug, Serialize)]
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
    Ok(Catalog { db, epoch })
}
impl Catalog {
    pub(crate) fn stage(archive: &Archive) -> Result<Self> {
        let mut c = fresh(&archive.root.join("catalog"), archive)?;
        c.advance(archive)?;
        Ok(c)
    }
    pub(crate) fn activate(&self, archive: &Archive) -> Result<()> {
        self.check(archive)?;
        let ready: bool = self.db.query_row(
            "SELECT consumed=? AND NOT EXISTS(SELECT 1 FROM dirty) FROM state",
            [archive.head()?],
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
        let mut c = Self { db, epoch };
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
    pub(crate) fn cut(&self) -> Result<(i64, u64, bool)> {
        Ok(self.db.query_row("SELECT consumed, (SELECT coalesce(max(seq),0) FROM changes), EXISTS(SELECT 1 FROM issues) OR EXISTS(SELECT 1 FROM dirty) OR EXISTS(SELECT 1 FROM skipped) FROM state WHERE singleton=1", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)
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
        // Optimize small deltas only. Initial import is grouped by room for write locality.
        let small_delta = seq > 0 && cut - seq <= 512;
        while seq < cut {
            let mut s = archive.db.prepare_cached(
                "SELECT seq,raw FROM facts WHERE seq>? AND seq<=? ORDER BY seq LIMIT 512",
            )?;
            let mut rs = s.query(params![seq, cut])?;
            let tx = self.db.transaction()?;
            while let Some(row) = rs.next()? {
                seq = row.get(0)?;
                let f = Fact::parse(row.get_ref(1)?.as_blob()?)?;
                apply_claim(&tx, &f, small_delta)?;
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
            "SELECT value FROM claims WHERE kind='derivation' AND blob=? ORDER BY anchor",
        )?;
        let mut rs = s.query([hash])?;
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
fn apply_claim(tx: &Transaction<'_>, f: &Fact, small_delta: bool) -> Result<()> {
    if matches!(f.stream.as_str(), "statement" | "ledger_decision") {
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
    if let Claim::Name(n) = &claim {
        tx.execute(
            "INSERT INTO names VALUES(?,?,?,?)",
            params![a, f.version, f.uid, serde_json::to_string(n)?],
        )?;
    }
    let old: Option<(i64, Option<String>, Option<String>)> = tx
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
                invalidate_object(tx, prev)?;
            }
        }
    }
    tx.prepare_cached("INSERT INTO claims VALUES(?,?,?,?,?,?,?) ON CONFLICT(anchor) DO UPDATE SET version=excluded.version,uid=excluded.uid,room=excluded.room,blob=excluded.blob,value=excluded.value")?.execute(params![a,f.version,f.uid,room,f.stream,blob,serde_json::to_string(&claim)?])?;
    if let Claim::Message(m) = &claim {
        if old.is_some() {
            tx.prepare_cached("DELETE FROM server_refs WHERE anchor=?")?
                .execute([&a])?;
        }
        // Probe before inserting this row: a matching ID may be a duplicate, a
        // pending quote or a recall. The i64 bit pattern preserves u64 equality.
        // Any attachment or owner action targeting a not-yet-seen anchor has
        // a pending issue unless the room already awaits recomputation.
        let independent = small_delta
            && old.is_none()
            && m.reply.is_none()
            && m.recall.is_none()
            && !tx
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM dirty WHERE room=?1)
                 OR EXISTS(SELECT 1 FROM issues WHERE room=?1)
                 OR EXISTS(SELECT 1 FROM server_refs WHERE room=?1 AND server_id=?2)",
                )?
                .query_row(params![m.room, m.server_id.map(|id| id as i64)], |row| {
                    row.get::<_, bool>(0)
                })?;
        for id in [m.server_id, m.reply, m.recall]
            .into_iter()
            .flatten()
            .filter(|id| *id != 0)
        {
            tx.prepare_cached("INSERT OR IGNORE INTO server_refs VALUES(?,?,?)")?
                .execute(params![a, m.room, id as i64])?;
        }
        if independent {
            ordinal(tx, &m.room)?;
            let resolved = resolve(&[Current {
                uid: f.uid.clone(),
                anchor: a.clone(),
                claim,
            }]);
            let root = resolved.roots.get(&a).context("missing independent root")?;
            return insert_root(tx, root);
        }
    }
    if let Some(r) = room {
        dirty(tx, r)?;
    }
    if matches!(f.stream.as_str(), "derivation" | "selection") {
        if let Some(hash) = blob {
            invalidate_object(tx, hash)?;
        }
    }
    Ok(())
}
fn dirty(tx: &Transaction<'_>, room: &str) -> Result<()> {
    tx.prepare_cached("INSERT OR IGNORE INTO dirty VALUES(?)")?
        .execute([room])?;
    Ok(())
}
fn invalidate_object(tx: &Transaction<'_>, hash: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO invalid SELECT id FROM binding WHERE hash=?",
        [hash],
    )?;
    tx.execute("INSERT OR IGNORE INTO dirty SELECT DISTINCT room FROM claims WHERE kind='attachment' AND blob=?",[hash])?;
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
    let resolved = resolve(&rows);
    ordinal(tx, room)?;
    tx.execute("DELETE FROM issues WHERE room=?", [room])?;
    for i in resolved.issues {
        tx.prepare_cached("INSERT OR IGNORE INTO issues VALUES(?,?,?)")?
            .execute(params![i.uid, room, i.reason])?;
    }
    // Re-evaluate the room as a set, but only publish changes for roots that differ.
    let mut updated = resolved.roots;
    let mut obsolete = Vec::new();
    let mut previous = tx.prepare(
        "SELECT id,handle,json,id IN (SELECT id FROM invalid) FROM messages WHERE room=?",
    )?;
    let mut existing = previous.query([room])?;
    while let Some(row) = existing.next()? {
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
    }
    drop(existing);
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
            .execute(params![id, a.hash])?;
    }
    Ok(())
}
