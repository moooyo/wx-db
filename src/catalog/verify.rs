//! Reconstruct one room from immutable envelopes without consulting projected claims.
use super::Catalog;
use crate::{
    archive::validate_name,
    model::{key, resolve, Action, Claim, Current},
    Archive, Fact,
};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct RoomAudit {
    pub archive_cut: i64,
    pub claims: usize,
    pub messages: usize,
    pub issues: usize,
    pub placements: usize,
}
impl Catalog {
    /// This is an explicit offline audit, not a health probe. Scan all relevant
    /// streams: filtering by room before selecting versions would resurrect moves.
    pub fn audit_room(&self, archive: &Archive, room: &str) -> Result<RoomAudit> {
        validate_name(room)?;
        self.check(archive)?;
        let archive_cut = self.cut()?.0;
        ensure!(
            archive_cut == archive.head()? && !self.has_dirty_rooms()?,
            "catalog is not caught up"
        );
        let mut stmt = archive.db.prepare(
            "SELECT raw FROM facts WHERE stream IN ('message','attachment','decision')
             ORDER BY producer,generation,stream,record,version",
        )?;
        let mut rows = stmt.query([])?;
        let mut current = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let fact = Fact::parse(row.get_ref(0)?.as_blob()?)?;
            let Ok(claim) = Claim::parse(&fact) else {
                continue;
            };
            let anchor = fact.anchor();
            if claim.room() == Some(room) {
                current.insert(
                    anchor.clone(),
                    (
                        fact.version,
                        Current {
                            anchor,
                            uid: fact.uid,
                            claim,
                        },
                    ),
                );
            } else {
                current.remove(&anchor);
            }
        }
        let mut claims = self.db.prepare(
            "SELECT anchor,uid,value,version,lower(hex(b.digest)) FROM claims c LEFT JOIN catalog_blobs b ON c.blob=b.id WHERE room=? ORDER BY anchor",
        )?;
        let mut actual = claims.query([room])?;
        // Missing reverse edges can be invisible in today's messages but break
        // tomorrow's correction. Check the stored edges against the envelopes.
        let mut servers = self
            .db
            .prepare("SELECT anchor,server_id FROM server_refs WHERE room=?")?;
        let mut servers = servers
            .query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeSet<(String, i64)>>>()?;
        let mut targets = self
            .db
            .prepare("SELECT anchor,target FROM anchor_refs WHERE room=?")?;
        let mut targets = targets
            .query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeSet<(String, String)>>>()?;
        for (version, item) in current.values() {
            let Some(row) = actual.next()? else {
                anyhow::bail!("missing room claim")
            };
            ensure!(
                row.get_ref(0)?.as_str()? == item.anchor
                    && row.get_ref(1)?.as_str()? == item.uid
                    && row.get_ref(2)?.as_str()? == serde_json::to_string(&item.claim)?
                    && row.get::<_, i64>(3)? == *version,
                "room claim mismatch"
            );
            let mut expect_target = |target: &str| -> Result<()> {
                ensure!(
                    targets.remove(&(item.anchor.clone(), target.to_owned())),
                    "missing anchor dependency"
                );
                Ok(())
            };
            match &item.claim {
                Claim::Message(m) => {
                    let ids = [m.server_id, m.reply, m.recall]
                        .into_iter()
                        .flatten()
                        .filter(|id| *id != 0)
                        .collect::<BTreeSet<_>>();
                    for id in ids {
                        ensure!(
                            servers.remove(&(item.anchor.clone(), id as i64)),
                            "missing server dependency"
                        );
                    }
                }
                Claim::Attachment(a) => {
                    ensure!(
                        row.get_ref(4)?.as_str()? == a.hash,
                        "wrong attachment dependency"
                    );
                    expect_target(&a.target)?;
                }
                Claim::Decision(d) => match &d.action {
                    Action::Note { target, .. } => expect_target(target)?,
                    Action::Merge { targets } => {
                        for target in targets {
                            expect_target(target)?;
                        }
                    }
                    Action::Distinct { left, right } => {
                        expect_target(left)?;
                        expect_target(right)?;
                    }
                },
                _ => unreachable!(),
            }
        }
        ensure!(
            servers.is_empty() && targets.is_empty(),
            "extra room dependencies"
        );
        ensure!(actual.next()?.is_none(), "extra room claim");
        let claims = current.len();
        let expected = resolve(
            &current
                .into_values()
                .map(|(_, row)| row)
                .collect::<Vec<_>>(),
        );
        let issues = expected
            .issues
            .into_iter()
            .map(|i| (i.uid, i.reason.to_owned()))
            .collect::<BTreeSet<_>>();
        let mut stmt = self
            .db
            .prepare("SELECT uid,reason FROM issues WHERE room=?")?;
        let actual = stmt
            .query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<BTreeSet<(String, String)>>>()?;
        ensure!(actual == issues, "room issue mismatch");
        let mut aliases = self
            .db
            .prepare("SELECT alias FROM handles WHERE id=? ORDER BY alias")?;
        let mut objects = self
            .db
            .prepare("SELECT lower(hex(b.digest)) FROM binding r JOIN catalog_blobs b ON b.id=r.blob WHERE r.id=? ORDER BY b.digest")?;
        let mut stmt = self.db.prepare(
            "SELECT id,handle,time,ordering,json FROM messages WHERE room=? ORDER BY handle",
        )?;
        let mut actual = stmt.query([room])?;
        let mut placements = 0;
        for (handle, root) in &expected.roots {
            let Some(row) = actual.next()? else {
                anyhow::bail!("missing room message")
            };
            let id = key(handle);
            ensure!(
                row.get::<_, i64>(0)? == id
                    && row.get_ref(1)?.as_str()? == handle
                    && row.get::<_, i64>(2)? == root.message.time
                    && row.get::<_, i64>(3)? == root.message.order
                    && row.get_ref(4)?.as_str()? == serde_json::to_string(root)?,
                "room message mismatch"
            );
            let bound = aliases
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            ensure!(bound == root.anchors, "room handle mismatch");
            let hashes = objects
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<BTreeSet<_>>>()?;
            ensure!(
                hashes == root.attachments.iter().map(|a| a.hash.clone()).collect(),
                "room object binding mismatch"
            );
            placements += root.attachments.len();
        }
        ensure!(actual.next()?.is_none(), "extra room message");
        Ok(RoomAudit {
            archive_cut,
            claims,
            messages: expected.roots.len(),
            issues: issues.len(),
            placements,
        })
    }
}
