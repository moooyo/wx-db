//! Attachment placement, deterministic enrichment selection and coverage of the imported cut.
use crate::{
    model::{Attachment, Claim, Derivation, Root},
    Archive, Catalog,
};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Serialize)]
pub struct MediaItem {
    pub attachment: Attachment,
    pub available: bool,
    pub selected: Vec<Derivation>,
    pub candidates: Vec<CandidateInfo>,
    pub unresolved_kinds: Vec<String>,
}
#[derive(Debug, Serialize)]
pub struct CandidateInfo {
    pub kind: String,
    pub model: String,
    pub observation: String,
    pub selected: bool,
}
#[derive(Debug, Default, Serialize)]
pub struct Coverage {
    pub declared_ranges: Vec<RangeStatus>,
    pub archive_cut: i64,
    pub source_coverage: &'static str,
    pub current_placements: usize,
    pub referenced_objects: usize,
    pub unavailable_objects: usize,
    pub pending_by_kind: BTreeMap<String, usize>,
    pub unresolved_selections: usize,
    pub unbound_claims: usize,
    pub unsupported_documents: usize,
}
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct RangeClaim {
    pub relation: String,
    pub start: String,
    pub end: String,
    pub policy: String,
    pub state: crate::journal::CoverageState,
    pub scanned: usize,
}
#[derive(Debug, Serialize)]
pub struct RangeStatus {
    pub source_namespace: String,
    pub source_schema_version: String,
    pub producer: String,
    pub generation: String,
    pub observed: i64,
    pub range: RangeClaim,
}
#[derive(Default)]
pub(crate) struct Choices {
    pub selected: Vec<Derivation>,
    pub candidates: Vec<CandidateInfo>,
    pub unresolved: Vec<String>,
}
impl Catalog {
    /// Each decision identifies an immutable observation UID, not an unstable model rank.
    /// Do not silently use a different output when a selection becomes unavailable.
    pub(crate) fn choices(&self, hash: &str) -> Result<Choices> {
        let mut remaining = usize::MAX;
        self.choices_bounded(hash, &mut remaining)
    }
    pub(crate) fn choices_bounded(&self, hash: &str, remaining: &mut usize) -> Result<Choices> {
        let mut s=self.db.prepare_cached("SELECT uid,value FROM claims WHERE blob=(SELECT id FROM catalog_blobs WHERE digest=?) AND kind IN ('derivation','selection') ORDER BY anchor")?;
        let mut rs = s.query([hex::decode(hash)?])?;
        let mut paths = BTreeMap::<String, BTreeMap<String, Derivation>>::new();
        let mut picks = BTreeMap::<String, BTreeSet<String>>::new();
        while let Some(row) = rs.next()? {
            let raw = row.get_ref(1)?.as_str()?;
            *remaining = remaining
                .checked_sub(raw.len())
                .ok_or(crate::search::ImageQueryTooBroad)?;
            match serde_json::from_str(raw)? {
                Claim::Derivation(d) => {
                    paths
                        .entry(d.kind.clone())
                        .or_default()
                        .insert(row.get(0)?, d);
                }
                Claim::Selection(d) => {
                    picks.entry(d.kind).or_default().insert(d.observation);
                }
                _ => unreachable!(),
            }
        }
        let mut choices = Choices::default();
        for (kind, candidates) in paths {
            let selected = match picks.remove(&kind) {
                None if candidates.len() == 1 => candidates.keys().next().cloned(),
                Some(ids) if ids.len() == 1 => ids.into_iter().next(),
                _ => None,
            };
            if selected
                .as_ref()
                .is_none_or(|id| !candidates.contains_key(id))
            {
                choices.unresolved.push(kind);
            }
            for (observation, d) in candidates {
                let chosen = selected.as_ref() == Some(&observation);
                choices.candidates.push(CandidateInfo {
                    observation,
                    kind: d.kind.clone(),
                    model: d.model.clone(),
                    selected: chosen,
                });
                if chosen {
                    choices.selected.push(d);
                }
            }
        }
        choices.unresolved.extend(picks.into_keys());
        Ok(choices)
    }
    /// Report only on explicit demand; opening each referenced file is not a health probe.
    pub fn media_coverage(&self, reader: &crate::archive::ArchiveReader) -> Result<Coverage> {
        self.coverage(&reader.0)
    }
    pub fn media(
        &self,
        reader: &crate::archive::ArchiveReader,
        handle: &str,
    ) -> Result<Vec<MediaItem>> {
        self.check(&reader.0)?;
        let root = self.get(handle)?;
        root.attachments
            .into_iter()
            .map(|attachment| {
                let available = reader.object(&attachment.hash).is_ok();
                let choices = self.choices(&attachment.hash)?;
                Ok(MediaItem {
                    attachment,
                    available,
                    selected: choices.selected,
                    candidates: choices.candidates,
                    unresolved_kinds: choices.unresolved,
                })
            })
            .collect()
    }
    pub fn coverage(&self, a: &Archive) -> Result<Coverage> {
        self.check(a)?;
        let archive_cut = self.cut()?.0;
        ensure!(
            archive_cut == a.head()? && !self.has_dirty_rooms()?,
            "refresh the catalog before reporting coverage"
        );
        let mut report = Coverage {
            archive_cut,
            source_coverage: "imported_facts_only",
            ..Default::default()
        };
        let mut stmt = self
            .db
            .prepare("SELECT uid,value FROM claims WHERE kind='coverage' ORDER BY anchor")?;
        let mut ranges = stmt.query([])?;
        while let Some(row) = ranges.next()? {
            let raw = a
                .raw(row.get_ref(0)?.as_str()?)?
                .ok_or_else(|| anyhow::anyhow!("missing source range fact"))?;
            let f = crate::Fact::parse(&raw)?;
            if let Claim::Coverage(range) = serde_json::from_str(row.get_ref(1)?.as_str()?)? {
                let (source_namespace,source_schema_version)=a.db.query_row(
                    "SELECT namespace,source_schema FROM source_bindings WHERE producer=? AND generation=?",
                    rusqlite::params![f.producer,f.generation],|r|Ok((r.get(0)?,r.get(1)?)))?;
                report.declared_ranges.push(RangeStatus {
                    source_namespace,
                    source_schema_version,
                    producer: f.producer,
                    generation: f.generation,
                    observed: f.observed,
                    range,
                });
            }
        }
        report.unbound_claims = self.db.query_row(
            "SELECT COUNT(*) FROM issues WHERE reason='pending_attachment'",
            [],
            |r| r.get(0),
        )?;
        report.unsupported_documents =
            self.db
                .query_row("SELECT COUNT(*) FROM skipped", [], |r| r.get(0))?;
        let mut stmt = self
            .db
            .prepare("SELECT json FROM messages WHERE id IN (SELECT id FROM binding)")?;
        let mut rows = stmt.query([])?;
        let mut kinds = BTreeMap::<String, BTreeSet<String>>::new();
        while let Some(r) = rows.next()? {
            let root: Root = serde_json::from_str(r.get_ref(0)?.as_str()?)?;
            for placement in root.attachments {
                report.current_placements += 1;
                let types = kinds.entry(placement.hash).or_default();
                let kind = match placement.media_kind.as_deref() {
                    Some("image") => "ocr",
                    Some("voice" | "audio") => "voice",
                    Some("file") => "file",
                    _ => continue,
                };
                types.insert(kind.to_string());
            }
        }
        report.referenced_objects = kinds.len();
        for (hash, mut types) in kinds {
            if a.object(&hash).is_err() {
                report.unavailable_objects += 1;
            }
            let choices = self.choices(&hash)?;
            report.unresolved_selections += choices.unresolved.len();
            for d in choices.selected {
                types.remove(&d.kind);
            }
            for k in types {
                *report.pending_by_kind.entry(k).or_default() += 1;
            }
        }
        Ok(report)
    }
}
