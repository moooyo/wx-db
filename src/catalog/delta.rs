//! Compute the affected room-local components, not just the new edges of a revision.
use super::{dirty, publish_rows};
use crate::model::{Action, Claim, Current};
use anyhow::Result;
use rusqlite::{params, Transaction};
use std::collections::{BTreeMap, BTreeSet};

const MAX_KEYS: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub(super) fn replace_edges(
    tx: &Transaction<'_>,
    claim: &Claim,
    room: &str,
    anchor: &str,
    replacing: bool,
) -> Result<()> {
    if replacing {
        tx.prepare_cached("DELETE FROM server_refs WHERE anchor=?")?
            .execute([anchor])?;
        tx.prepare_cached("DELETE FROM anchor_refs WHERE anchor=?")?
            .execute([anchor])?;
    }
    let target = |value: &str| -> Result<()> {
        tx.prepare_cached("INSERT OR IGNORE INTO anchor_refs VALUES(?,?,?)")?
            .execute(params![anchor, room, value])?;
        Ok(())
    };
    match claim {
        Claim::Message(m) => {
            // The signed bit pattern is used for equality, never numeric ordering.
            for id in [m.server_id, m.reply, m.recall]
                .into_iter()
                .flatten()
                .filter(|id| *id != 0)
            {
                tx.prepare_cached("INSERT OR IGNORE INTO server_refs VALUES(?,?,?)")?
                    .execute(params![anchor, room, id as i64])?;
            }
        }
        Claim::Attachment(a) => target(&a.target)?,
        Claim::Decision(d) => match &d.action {
            Action::Note { target: id, .. } => target(id)?,
            Action::Merge { targets } => {
                for id in targets {
                    target(id)?;
                }
            }
            Action::Distinct { left, right } => {
                target(left)?;
                target(right)?;
            }
        },
        _ => unreachable!("only room claims have edges"),
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Delta(BTreeMap<String, Component>);

#[derive(Default)]
struct Component {
    anchors: BTreeSet<String>,
    queue: Vec<String>,
    servers: BTreeSet<i64>,
}
impl Component {
    fn add(&mut self, key: &str) {
        if self.anchors.len() <= MAX_KEYS && self.anchors.insert(key.to_owned()) {
            self.queue.push(key.to_owned());
        }
    }
    fn neighbors(&mut self, tx: &Transaction<'_>, room: &str, anchor: &str) -> Result<()> {
        // Visit each server ID once, including IDs whose original is still absent.
        let mut refs =
            tx.prepare_cached("SELECT server_id FROM server_refs WHERE anchor=? AND room=?")?;
        let mut ids = refs.query(params![anchor, room])?;
        while let Some(row) = ids.next()? {
            let id = row.get::<_, i64>(0)?;
            if self.servers.insert(id) {
                let mut stmt = tx.prepare_cached(
                    "SELECT anchor FROM server_refs WHERE room=? AND server_id=?",
                )?;
                let mut neighbors = stmt.query(params![room, id])?;
                while let Some(r) = neighbors.next()? {
                    self.add(r.get_ref(0)?.as_str()?);
                    if self.anchors.len() > MAX_KEYS {
                        return Ok(());
                    }
                }
            }
        }
        let mut stmt = tx.prepare_cached(
            "SELECT target FROM anchor_refs WHERE anchor=?1 AND room=?2
            UNION ALL SELECT anchor FROM anchor_refs WHERE room=?2 AND target=?1",
        )?;
        let mut neighbors = stmt.query(params![anchor, room])?;
        while let Some(row) = neighbors.next()? {
            self.add(row.get_ref(0)?.as_str()?);
            if self.anchors.len() > MAX_KEYS {
                break;
            }
        }
        Ok(())
    }
    fn project(mut self, tx: &Transaction<'_>, room: &str) -> Result<()> {
        let pending: bool = tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM dirty WHERE room=?)")?
            .query_row([room], |r| r.get(0))?;
        if pending {
            return Ok(());
        }
        // Earlier probes ran on pre-edit edges. Traverse again on the final graph.
        self.servers.clear();
        while let Some(anchor) = self.queue.pop() {
            if self.anchors.len() > MAX_KEYS {
                return dirty(tx, room);
            }
            self.neighbors(tx, room, &anchor)?;
        }
        let mut stmt =
            tx.prepare_cached("SELECT uid,value FROM claims WHERE anchor=? AND room=?")?;
        let mut rows = Vec::new();
        let mut bytes = 0;
        // Match full replay's ordering for actions, placements and conflict resolution.
        for anchor in self.anchors {
            let mut result = stmt.query(params![anchor, room])?;
            if let Some(row) = result.next()? {
                let raw = row.get_ref(1)?.as_str()?;
                bytes += raw.len();
                if bytes > MAX_BYTES {
                    return dirty(tx, room);
                }
                rows.push(Current {
                    anchor,
                    uid: row.get(0)?,
                    claim: serde_json::from_str(raw)?,
                });
            }
        }
        publish_rows(tx, room, &rows, false)
    }
}

impl Delta {
    pub(super) fn touch(
        &mut self,
        tx: &Transaction<'_>,
        room: &str,
        anchor: &str,
        replacing: bool,
    ) -> Result<()> {
        let component = self.0.entry(room.to_owned()).or_default();
        component.add(anchor);
        if replacing {
            // Seed the old side of every removed link before replacing its edges.
            // Otherwise a detached root can keep a stale quote, note or attachment.
            if component.anchors.len() <= MAX_KEYS {
                component.neighbors(tx, room, anchor)?;
            }
            tx.prepare_cached("DELETE FROM issues WHERE uid=(SELECT uid FROM claims WHERE anchor=?) AND room IS NOT NULL")?.execute([anchor])?;
        }
        Ok(())
    }
    pub(super) fn resolve(self, tx: &Transaction<'_>) -> Result<()> {
        for (room, component) in self.0 {
            component.project(tx, &room)?;
        }
        // A recognition or selection change only affects search passages. Do not
        // replay a relationship graph or rewrite message JSON to republish them.
        // Changed/deleted roots have already removed their invalidation via FK.
        let mut cursor = 0_i64;
        loop {
            let mut stmt =
                tx.prepare_cached("SELECT id FROM invalid WHERE id>=? ORDER BY id LIMIT 512")?;
            let ids = stmt
                .query_map([cursor], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ids.is_empty() {
                break;
            }
            for id in ids {
                tx.prepare_cached("INSERT INTO changes(id) VALUES(?)")?
                    .execute([id])?;
                let version = tx.last_insert_rowid();
                tx.prepare_cached("UPDATE messages SET version=? WHERE id=?")?
                    .execute(params![version, id])?;
                tx.prepare_cached("DELETE FROM skipped WHERE id=?")?
                    .execute([id])?;
                cursor = id + 1;
            }
        }
        tx.execute("DELETE FROM invalid", [])?;
        Ok(())
    }
}
