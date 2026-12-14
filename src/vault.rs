//! Content keys precede byte publication. Resource coordinates belong to immutable
//! observations, never to a Catalog generation or the current message projection.
use crate::{archive::validate_name, model::validate_hash, Fact};
use anyhow::{ensure, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE blob_identities(
    blob_id INTEGER PRIMARY KEY,
    digest BLOB NOT NULL UNIQUE CHECK(length(digest)=32)
) STRICT;
CREATE TABLE blob_publications(
    revision INTEGER PRIMARY KEY CHECK(revision>0),
    blob_id INTEGER NOT NULL UNIQUE REFERENCES blob_identities(blob_id),
    bytes INTEGER NOT NULL CHECK(bytes>=0)
) STRICT;
-- Local single-copy quarantine. Never infer another host's health from a snapshot.
CREATE TABLE quarantined_objects(
    blob_id INTEGER PRIMARY KEY REFERENCES blob_publications(blob_id),
    reason TEXT NOT NULL CHECK(reason IN ('missing','damaged')),
    ticket TEXT NOT NULL UNIQUE DEFAULT (lower(hex(randomblob(16))))
) STRICT;
-- An incoming prefix is resumable only under its recorded content contract.
CREATE TABLE incoming_claims(
    digest BLOB PRIMARY KEY CHECK(length(digest)=32),
    bytes INTEGER NOT NULL CHECK(bytes>=0),
    owner_uid TEXT NOT NULL REFERENCES facts(uid), slot TEXT NOT NULL
) STRICT;
CREATE TABLE install_intents(
    token TEXT PRIMARY KEY, source TEXT NOT NULL CHECK(source IN ('put','transfer','repair')),
    digest BLOB CHECK(length(digest)=32), bytes INTEGER CHECK(bytes>=0),
    ticket TEXT, CHECK((source='repair')=(ticket IS NOT NULL)),
    CHECK((digest IS NULL)=(bytes IS NULL)), CHECK(source='put' OR digest IS NOT NULL)
) STRICT;
CREATE UNIQUE INDEX one_install_per_digest ON install_intents(digest) WHERE digest IS NOT NULL;
CREATE TABLE local_copies(
    blob_id INTEGER PRIMARY KEY REFERENCES blob_publications(blob_id),
    generation INTEGER NOT NULL CHECK(generation>0), version INTEGER NOT NULL CHECK(version>0)
) STRICT;
-- Local maintenance is reset when exporting a snapshot or activating a restore.
CREATE TABLE maintenance(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    health_revision INTEGER NOT NULL DEFAULT 0 CHECK(health_revision>=0),
    cycle INTEGER NOT NULL DEFAULT 0 CHECK(cycle>=0),
    through INTEGER NOT NULL DEFAULT 0 CHECK(through>=0),
    cursor INTEGER NOT NULL DEFAULT 0 CHECK(cursor BETWEEN 0 AND through),
    faults INTEGER NOT NULL DEFAULT 0 CHECK(faults BETWEEN 0 AND cursor),
    errors INTEGER NOT NULL DEFAULT 0 CHECK(errors BETWEEN 0 AND cursor-faults),
    checked_ms INTEGER NOT NULL DEFAULT 0 CHECK(checked_ms>=0)
) STRICT;
INSERT INTO maintenance(singleton) VALUES(1);
CREATE TRIGGER health_changed AFTER UPDATE OF version ON local_copies
WHEN OLD.version<>NEW.version BEGIN
    UPDATE maintenance SET health_revision=health_revision+1 WHERE singleton=1;
END;
CREATE TRIGGER first_copy AFTER INSERT ON blob_publications BEGIN
    INSERT INTO local_copies VALUES(NEW.blob_id,1,1);
END;
CREATE TRIGGER copy_blocked AFTER INSERT ON quarantined_objects BEGIN
    UPDATE local_copies SET version=version+1 WHERE blob_id=NEW.blob_id;
END;
CREATE TRIGGER copy_changed AFTER UPDATE OF reason ON quarantined_objects BEGIN
    UPDATE local_copies SET version=version+1 WHERE blob_id=NEW.blob_id;
END;
CREATE TRIGGER copy_verified AFTER DELETE ON quarantined_objects BEGIN
    UPDATE local_copies SET version=version+1 WHERE blob_id=OLD.blob_id;
END;
CREATE TABLE resource_declarations(
    owner_seq INTEGER NOT NULL REFERENCES facts(seq),
    slot TEXT NOT NULL, node TEXT NOT NULL, role TEXT NOT NULL, representation TEXT NOT NULL,
    expected_blob INTEGER REFERENCES blob_identities(blob_id),
    expected_bytes INTEGER CHECK(expected_bytes>=0),
    PRIMARY KEY(owner_seq,slot)
) STRICT, WITHOUT ROWID;
CREATE INDEX resource_reverse ON resource_declarations(expected_blob) WHERE expected_blob IS NOT NULL;
-- Target UID may arrive after the binding observation. Never guess a target by digest.
CREATE TABLE resource_bindings(
    evidence_seq INTEGER PRIMARY KEY REFERENCES facts(seq),
    owner_uid TEXT NOT NULL, slot TEXT NOT NULL,
    blob_id INTEGER NOT NULL REFERENCES blob_identities(blob_id)
) STRICT;
CREATE INDEX binding_target ON resource_bindings(owner_uid,slot,blob_id);
CREATE INDEX binding_blob ON resource_bindings(blob_id);
"#;

const EVIDENCE_TABLES: &[&str] = &[
    "blob_identities",
    "blob_publications",
    "resource_declarations",
    "resource_bindings",
];

/// An archive with missing immutability guards must not be activated for writes.
pub(crate) fn check_schema(db: &Connection) -> Result<()> {
    db.prepare("SELECT digest,bytes,revision FROM blob_identities JOIN blob_publications USING(blob_id) LIMIT 0")?;
    db.prepare("SELECT blob_id,reason,ticket FROM quarantined_objects LIMIT 0")?;
    db.prepare("SELECT token,source,digest,bytes,ticket FROM install_intents LIMIT 0")?;
    db.prepare("SELECT digest,bytes,owner_uid,slot FROM incoming_claims LIMIT 0")?;
    db.prepare("SELECT blob_id,generation,version FROM local_copies LIMIT 0")?;
    ensure!(db.query_row("SELECT count(*) FROM sqlite_schema WHERE type='trigger' AND name IN ('first_copy','copy_blocked','copy_changed','copy_verified','health_changed')",[],|r| r.get::<_,u64>(0))? == 5,"missing local copy guard");
    db.query_row("SELECT health_revision,cycle,through,cursor,faults,errors,checked_ms FROM maintenance WHERE singleton=1",[],|_|Ok(()))?;
    db.prepare("SELECT owner_seq,slot,node,role,representation,expected_blob,expected_bytes FROM resource_declarations LIMIT 0")?;
    db.prepare("SELECT evidence_seq,owner_uid,slot,blob_id FROM resource_bindings LIMIT 0")?;
    let mut trigger =
        db.prepare("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND tbl_name=? AND name=?")?;
    for table in EVIDENCE_TABLES {
        for op in ["update", "delete"] {
            ensure!(
                trigger.exists(params![table, format!("{table}_{op}")])?,
                "missing vault immutability guard"
            );
        }
    }
    Ok(())
}

pub(crate) fn initialize(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(SCHEMA)?;
    for name in EVIDENCE_TABLES {
        tx.execute_batch(&format!("CREATE TRIGGER {name}_update BEFORE UPDATE ON {name} BEGIN SELECT RAISE(ABORT,'immutable vault evidence'); END;
          CREATE TRIGGER {name}_delete BEFORE DELETE ON {name} BEGIN SELECT RAISE(ABORT,'immutable vault evidence'); END;"))?;
    }
    Ok(())
}

pub(crate) fn intern(tx: &Transaction<'_>, hash: &str) -> Result<i64> {
    validate_hash(hash)?;
    let digest = hex::decode(hash)?;
    tx.prepare_cached(
        "INSERT INTO blob_identities(digest) VALUES(?) ON CONFLICT(digest) DO NOTHING",
    )?
    .execute([&digest])?;
    Ok(tx
        .prepare_cached("SELECT blob_id FROM blob_identities WHERE digest=?")?
        .query_row([digest], |r| r.get(0))?)
}

pub(crate) fn published_size(db: &Connection, hash: &str) -> Result<Option<u64>> {
    validate_hash(hash)?;
    Ok(db.prepare_cached("SELECT p.bytes FROM blob_identities b JOIN blob_publications p USING(blob_id) WHERE b.digest=?")?
        .query_row([hex::decode(hash)?], |r|r.get(0)).optional()?)
}

/// Local health belongs to this owner, not to the logical content or a receipt.
/// The owner serializes all full verifications; readers only consult this table.
pub(crate) fn quarantine(db: &Connection, hash: &str, reason: &str) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO quarantined_objects(blob_id,reason)
         SELECT blob_id,? FROM blob_identities JOIN blob_publications USING(blob_id) WHERE digest=?
         ON CONFLICT(blob_id) DO UPDATE SET reason=excluded.reason,ticket=excluded.ticket WHERE reason<>excluded.reason",
    )?
    .execute(params![reason, hex::decode(hash)?])?;
    Ok(())
}

pub(crate) fn verified(db: &Connection, hash: &str) -> Result<()> {
    db.prepare_cached(
        "DELETE FROM quarantined_objects WHERE blob_id=(SELECT blob_id FROM blob_identities WHERE digest=?)",
    )?.execute([hex::decode(hash)?])?;
    Ok(())
}

pub(crate) fn quarantined(db: &Connection, hash: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT 1 FROM blob_identities JOIN quarantined_objects USING(blob_id) WHERE digest=?",
        )?
        .exists([hex::decode(hash)?])?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResourceList {
    version: u32,
    complete: bool,
    items: Vec<Resource>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Resource {
    slot: String,
    node: String,
    role: String,
    representation: String,
    hash: Option<String>,
    bytes: Option<i64>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    owner: String,
    slot: String,
    hash: String,
}

struct Claims {
    items: Vec<Resource>,
    binding: Option<Binding>,
    complete: bool,
}

// The reserved resource list is part of the typed payload so Journal capture and
// retransmission preserve it verbatim as a value. Native single-object streams
// cannot suppress their own declaration with an empty list.
fn claims(f: &Fact) -> Result<Claims> {
    let claims = parse_claims(&f.stream, &f.payload)?;
    if let Some(binding) = &claims.binding {
        ensure!(binding.owner != f.uid, "self-targeted resource binding");
    }
    Ok(claims)
}

pub(crate) fn validate_payload(stream: &str, payload: &serde_json::Value) -> Result<()> {
    parse_claims(stream, payload).map(drop)
}

/// A transfer must name a declared position and its exact expected bytes.
/// Unknown content cannot be satisfied by guessing from a filename or URL.
pub(crate) fn transfer_key(f: &Fact, slot: Option<&str>, size: u64) -> Result<(String, String)> {
    if f.stream == "attachment" {
        crate::model::Claim::parse(f)?;
    } else {
        ensure!(
            slot.is_some(),
            "a declared resource requires an explicit slot"
        );
    }
    let r = claims(f)?
        .items
        .into_iter()
        .find(|item| slot.is_none_or(|s| s == item.slot))
        .ok_or_else(|| anyhow::anyhow!("undeclared resource slot"))?;
    ensure!(
        r.bytes.is_none_or(|n| n as u64 == size),
        "resource length mismatch"
    );
    let hash = r
        .hash
        .ok_or_else(|| anyhow::anyhow!("resource has no expected content key"))?;
    Ok((r.slot, hash))
}

fn parse_claims(stream: &str, payload: &serde_json::Value) -> Result<Claims> {
    let mut result = Claims {
        items: Vec::new(),
        binding: None,
        complete: true,
    };
    let explicit = payload.get("resources");
    match stream {
        "attachment" | "statement" => {
            ensure!(explicit.is_none(), "unexpected second resource contract");
            let hash = payload["hash"]
                .as_str()
                .filter(|h| validate_hash(h).is_ok());
            let (slot, role) = if stream == "attachment" {
                (payload["slot"].as_str(), payload["role"].as_str())
            } else {
                (Some("statement"), Some("original"))
            };
            if let (Some(hash), Some(slot), Some(role)) = (hash, slot, role) {
                if validate_name(slot).is_ok() && validate_name(role).is_ok() {
                    result.items.push(Resource {
                        slot: slot.into(),
                        node: "root".into(),
                        role: role.into(),
                        representation: "source".into(),
                        hash: Some(hash.into()),
                        bytes: None,
                    });
                }
            }
            result.complete = !result.items.is_empty();
        }
        "resource_binding" => {
            let b: Binding = serde_json::from_value(payload.clone())?;
            validate_name(&b.owner)?;
            validate_name(&b.slot)?;
            validate_hash(&b.hash)?;
            result.binding = Some(b);
        }
        _ => {
            if let Some(raw) = explicit {
                let list: ResourceList = serde_json::from_value(raw.clone())?;
                ensure!(
                    list.version == 1 && list.items.len() <= 4096,
                    "invalid resource contract version or size"
                );
                let mut slots = HashSet::new();
                for item in &list.items {
                    for s in [&item.node, &item.slot, &item.role, &item.representation] {
                        validate_name(s)?;
                    }
                    ensure!(slots.insert(&item.slot), "duplicate resource slot");
                    if let Some(h) = &item.hash {
                        validate_hash(h)?;
                    }
                    ensure!(
                        item.bytes.is_none_or(|n| n >= 0),
                        "negative expected length"
                    );
                }
                result.items = list.items;
                result.complete = list.complete;
            } else {
                result.complete = matches!(
                    stream,
                    "message"
                        | "name"
                        | "coverage"
                        | "derivation"
                        | "selection"
                        | "ledger_decision"
                        | "decision"
                );
            }
        }
    }
    Ok(result)
}

pub(crate) fn register(tx: &Transaction<'_>, seq: i64, f: &Fact) -> Result<()> {
    let c = claims(f)?;
    for r in c.items {
        let expected = r.hash.as_deref().map(|h| intern(tx, h)).transpose()?;
        tx.prepare_cached("INSERT INTO resource_declarations VALUES(?,?,?,?,?,?,?)")?
            .execute(params![
                seq,
                r.slot,
                r.node,
                r.role,
                r.representation,
                expected,
                r.bytes
            ])?;
    }
    if let Some(b) = c.binding {
        let id = intern(tx, &b.hash)?;
        tx.prepare_cached("INSERT INTO resource_bindings VALUES(?,?,?,?)")?
            .execute(params![seq, b.owner, b.slot, id])?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceGap {
    pub owner: String,
    pub slot: Option<String>,
    pub reason: String,
}

#[derive(Default)]
pub(crate) struct Closure {
    pub missing: BTreeSet<String>,
    pub gaps: Vec<ResourceGap>,
    pub positions: u64,
    bindings: u64,
}
impl Closure {
    fn gap(&mut self, uid: &str, slot: Option<&str>, reason: &str) {
        self.gaps.push(ResourceGap {
            owner: uid.into(),
            slot: slot.map(String::from),
            reason: reason.into(),
        });
    }

    /// Re-derive normalized declarations and explicit binding claims from preserved
    /// input, including superseded facts. Check total counts to catch extra rows.
    pub fn observe(&mut self, db: &Connection, seq: i64, f: &Fact) -> Result<()> {
        let c = claims(f)?;
        if !c.complete {
            self.gap(&f.uid, None, "incomplete_inventory");
        }
        for r in c.items {
            self.positions += 1;
            let stored = db.prepare_cached(
                "SELECT d.slot,d.node,d.role,d.representation,b.digest,d.expected_bytes
                 FROM resource_declarations d LEFT JOIN blob_identities b ON b.blob_id=d.expected_blob
                 WHERE d.owner_seq=? AND d.slot=?",
            )?.query_row(params![seq,r.slot],|row| {
                Ok(Resource {
                    slot:row.get(0)?, node:row.get(1)?, role:row.get(2)?, representation:row.get(3)?,
                    hash:row.get::<_,Option<Vec<u8>>>(4)?.map(hex::encode), bytes:row.get(5)?
                })
            })?;
            ensure!(
                r == stored,
                "resource declaration differs from original fact"
            );
            let mut candidates = db.prepare_cached(
                "SELECT DISTINCT b.digest FROM resource_bindings e JOIN blob_identities b USING(blob_id)
                 WHERE e.owner_uid=? AND e.slot=? LIMIT 2",
            )?;
            let mut rows = candidates.query(params![f.uid, r.slot])?;
            let first = rows
                .next()?
                .map(|row| row.get::<_, Vec<u8>>(0))
                .transpose()?
                .map(hex::encode);
            let conflict =
                rows.next()?.is_some() || matches!((&r.hash, &first), (Some(a), Some(b)) if a != b);
            if conflict {
                self.gap(&f.uid, Some(&r.slot), "binding_conflict");
            }
            if let Some(hash) = r.hash.or(first.filter(|_| !conflict)) {
                match published_size(db, &hash)? {
                    None => {
                        self.missing.insert(hash);
                    }
                    Some(size) if r.bytes.is_some_and(|v| v as u64 != size) => {
                        self.gap(&f.uid, Some(&r.slot), "length_conflict")
                    }
                    Some(_) => {}
                }
            } else if !conflict {
                self.gap(&f.uid, Some(&r.slot), "unknown_content");
            }
        }
        if let Some(b) = c.binding {
            self.bindings += 1;
            let (stored, found) = db
                .prepare_cached(
                    "SELECT e.owner_uid,e.slot,k.digest,d.owner_seq IS NOT NULL
                FROM resource_bindings e JOIN blob_identities k USING(blob_id)
                LEFT JOIN facts f ON f.uid=e.owner_uid
                LEFT JOIN resource_declarations d ON d.owner_seq=f.seq AND d.slot=e.slot
                WHERE e.evidence_seq=?",
                )?
                .query_row([seq], |row| {
                    Ok((
                        Binding {
                            owner: row.get(0)?,
                            slot: row.get(1)?,
                            hash: hex::encode(row.get::<_, Vec<u8>>(2)?),
                        },
                        row.get::<_, bool>(3)?,
                    ))
                })?;
            ensure!(b == stored, "binding differs from original fact");
            if !found {
                self.gap(&b.owner, Some(&b.slot), "unresolved_target");
            }
            if published_size(db, &b.hash)?.is_none() {
                self.missing.insert(b.hash);
            }
        }
        Ok(())
    }
    pub fn check(&mut self, db: &Connection) -> Result<()> {
        self.gaps.sort_unstable_by(|a, b| {
            (&a.owner, &a.slot, &a.reason).cmp(&(&b.owner, &b.slot, &b.reason))
        });
        self.gaps.dedup();
        let unused = db
            .prepare(
                "SELECT 1 FROM blob_identities b
            WHERE NOT EXISTS(SELECT 1 FROM blob_publications p WHERE p.blob_id=b.blob_id)
              AND NOT EXISTS(SELECT 1 FROM resource_declarations d WHERE d.expected_blob=b.blob_id)
              AND NOT EXISTS(SELECT 1 FROM resource_bindings e WHERE e.blob_id=b.blob_id) LIMIT 1",
            )?
            .exists([])?;
        ensure!(!unused, "orphaned content identity");
        let counts: (u64,u64) = db.query_row(
            "SELECT (SELECT count(*) FROM resource_declarations), (SELECT count(*) FROM resource_bindings)",
            [], |r|Ok((r.get(0)?,r.get(1)?)),
        )?;
        ensure!(
            counts == (self.positions, self.bindings),
            "unexpected resource evidence"
        );
        ensure!(
            !db.prepare("PRAGMA foreign_key_check")?.exists([])?,
            "invalid archive foreign key"
        );
        Ok(())
    }
}
