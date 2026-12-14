//! Salvage is a separate, explicit recovery profile. The frozen database is
//! authoritative for both open declarations and previously published losses.
//! Never convert a read, authentication, or destination failure into a gap.
use super::{Report, Root, Store, FORMAT};
use crate::{
    archive::Identity,
    recovery::{check_repository_snapshot, independent, verify_facts, Object},
};
use anyhow::{ensure, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    io::{BufWriter, Write},
    path::Path,
};

pub(super) const SALVAGE: &str = "wx-salvage-1";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Strict,
    Salvage,
}

impl Profile {
    pub(super) fn format(self) -> &'static str {
        match self {
            Self::Strict => FORMAT,
            Self::Salvage => SALVAGE,
        }
    }

    pub(super) fn validate(self, root: &Root) -> Result<()> {
        ensure!(
            root.format == self.format() && root.gaps.is_some() == (self == Self::Salvage),
            "wrong point profile; strict and salvage are not interchangeable"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GapCounts {
    /// Unpublished identities, counted once per content digest.
    pub missing_objects: u64,
    /// Per-observation inventory, binding and length discrepancies.
    pub resource_gaps: u64,
    /// Previously published originals withheld at the frozen cut.
    pub omitted_publications: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Omission {
    pub revision: u64,
    pub hash: String,
    pub bytes: u64,
    pub omitted: String,
}

impl Omission {
    pub fn expected(revision: u64, object: &Object, reason: String) -> Self {
        Self {
            revision,
            hash: object.hash.clone(),
            bytes: object.bytes,
            omitted: reason,
        }
    }
}

pub(super) fn read_counts<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<GapCounts>, D::Error> {
    GapCounts::deserialize(d).map(Some)
}

// Keep only one observation's exceptions in RAM. Missing digests are already
// unique in the content dictionary; closure.check rejects unreachable entries.
pub(super) fn inspect(
    db: &Connection,
    id: &Identity,
    profile: Profile,
    report: Option<(&str, &mut dyn Write)>,
    progress: &super::Progress,
) -> Result<(u64, Option<GapCounts>)> {
    check_repository_snapshot(db)?;
    let mut counts = GapCounts::default();
    let strict = profile == Profile::Strict;
    let (point, mut writer) = match report {
        Some((point, writer)) => (point, Some(writer)),
        None => ("", None),
    };
    let mut rows_seen = 0u64;
    let closure = verify_facts(db, &id.account, |fact, c| {
        rows_seen += 1;
        if rows_seen.is_multiple_of(512) {
            progress.advance()?;
        }
        if strict {
            ensure!(
                c.gaps.is_empty() && c.missing.is_empty(),
                "incomplete resource inventory at observation {}",
                fact.uid
            );
        }
        counts.resource_gaps += c.gaps.len() as u64;
        if let Some(out) = writer.as_mut() {
            for gap in &c.gaps {
                let row = json!({"point":point,"kind":"resource","observation":fact.uid,
                    "owner":gap.owner,"slot":gap.slot,"reason":gap.reason});
                serde_json::to_writer(&mut **out, &row)?;
                out.write_all(b"\n")?;
            }
        }
        c.gaps.clear();
        c.missing.clear();
        Ok(())
    })?;
    let mut blocked = db.prepare(
        "SELECT revision,digest,bytes,reason,ticket='omitted:'||q.blob_id
         FROM quarantined_objects q JOIN blob_publications p USING(blob_id)
         JOIN blob_identities b USING(blob_id) ORDER BY revision",
    )?;
    let mut rows = blocked.query([])?;
    while let Some(row) = rows.next()? {
        ensure!(!strict, "snapshot contains quarantined originals");
        let reason = row.get_ref(3)?.as_str()?;
        ensure!(
            row.get::<_, bool>(4)? && matches!(reason, "missing" | "damaged"),
            "nonportable quarantine"
        );
        counts.omitted_publications += 1;
        if let Some(out) = writer.as_mut() {
            let entry = json!({"point":point,"kind":"omitted","revision":row.get::<_,u64>(0)?,
                "hash":hex::encode(row.get_ref(1)?.as_blob()?),"bytes":row.get::<_,u64>(2)?,"reason":reason});
            serde_json::to_writer(&mut **out, &entry)?;
            out.write_all(b"\n")?;
        }
    }
    if strict {
        return Ok((closure.positions, None));
    }
    let mut missing = db.prepare(
        "SELECT digest FROM blob_identities b WHERE NOT EXISTS
         (SELECT 1 FROM blob_publications p WHERE p.blob_id=b.blob_id) ORDER BY digest",
    )?;
    let mut rows = missing.query([])?;
    while let Some(row) = rows.next()? {
        counts.missing_objects += 1;
        if let Some(out) = writer.as_mut() {
            let entry = json!({"point":point,"kind":"unpublished","hash":hex::encode(row.get_ref(0)?.as_blob()?)});
            serde_json::to_writer(&mut **out, &entry)?;
            out.write_all(b"\n")?;
        }
    }
    ensure!(
        counts != GapCounts::default(),
        "no gaps; create a strict point instead"
    );
    Ok((closure.positions, Some(counts)))
}

/// The optional plaintext ledger is published only after all expected healthy
/// members have authenticated. Never overwrite an earlier operator report.
pub fn verify_salvage(
    repo: &Path,
    point: &str,
    identity: &Path,
    gap_report: Option<&Path>,
) -> Result<Report> {
    let store = Store::open(repo, identity, false)?;
    let work = tempfile::tempdir()?;
    independent(repo, work.path())?;
    let output = gap_report
        .map(|path| -> Result<_> {
            independent(repo, path)?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Ok(tempfile::NamedTempFile::new_in(parent)?)
        })
        .transpose()?;
    let mut writer = output.map(BufWriter::new);
    let result = super::recover(
        &store,
        point,
        work.path(),
        false,
        Profile::Salvage,
        writer.as_mut().map(|f| f as &mut dyn Write),
        None,
    )?;
    if let (Some(w), Some(path)) = (writer, gap_report) {
        let file = w.into_inner().map_err(|e| e.into_error())?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)?;
        crate::custody::sync(
            path.parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
    }
    Ok(result)
}
