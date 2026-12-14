//! Inventory of chat view directories. A non-current directory may be a
//! candidate, failed build, reader pin or rollback copy. Never infer ownership
//! or permission to remove it from its name or size.
use crate::Archive;
use anyhow::{ensure, Result};
use serde::Serialize;
use std::{collections::BTreeMap, fs, io, os::unix::fs::MetadataExt, path::Path};
use uuid::Uuid;

#[derive(Debug, Default, Serialize)]
pub struct Size {
    logical_bytes: u64,
    allocated_bytes: u64,
}
impl Size {
    fn add(&mut self, other: &Size) {
        self.logical_bytes = self.logical_bytes.saturating_add(other.logical_bytes);
        self.allocated_bytes = self.allocated_bytes.saturating_add(other.allocated_bytes);
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Generations {
    pub count: usize,
    pub incomplete_pairs: usize,
    pub unknown_entries: usize,
    pub current: Option<String>,
    pub active: Size,
    pub other: Size,
    pub estimated_rebuild_bytes: u64,
}

fn epoch(s: &str) -> bool {
    Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s)
}

fn measure(path: &Path, unknown: &mut usize) -> Result<Size> {
    // Both layouts use flat generation directories. Skip unknown subtrees,
    // including links; their space still contributes to filesystem pressure.
    let mut total = Size::default();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let m = match entry.metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if m.is_file() {
            total.add(&Size {
                logical_bytes: m.len(),
                allocated_bytes: m.blocks().saturating_mul(512),
            });
        } else {
            *unknown += 1;
        }
    }
    Ok(total)
}

impl Archive {
    pub fn generations(&self) -> Result<Generations> {
        let mut report = Generations::default();
        let mut pairs = BTreeMap::<String, (u8, Size)>::new();
        ensure!(!self.root.join("indexes").is_symlink(), "linked index root");
        for (bit, name) in [(1, "catalog"), (2, "indexes/messages")] {
            let dir = self.root.join(name);
            ensure!(!dir.is_symlink(), "linked generation root");
            if !dir.try_exists()? {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let name = entry.file_name();
                if bit == 1 && name == "current" && kind.is_file() && entry.metadata()?.len() == 36
                {
                    if let Ok(id) = fs::read_to_string(entry.path()) {
                        if epoch(&id) {
                            report.current = Some(id);
                            continue;
                        }
                    }
                }
                if let Some(id) = name.to_str().filter(|id| kind.is_dir() && epoch(id)) {
                    let (mask, size) = pairs.entry(id.to_owned()).or_default();
                    *mask |= bit;
                    size.add(&measure(&entry.path(), &mut report.unknown_entries)?);
                } else {
                    report.unknown_entries += 1;
                }
            }
        }
        report.count = pairs.len();
        for (id, (mask, size)) in pairs {
            report.incomplete_pairs += usize::from(mask != 3);
            if Some(&id) == report.current.as_ref() {
                report.active = size;
            } else {
                report.other.add(&size);
            }
        }
        // A scheduling estimate, not a promise that a large replay will fit.
        let bytes = report.active.logical_bytes;
        report.estimated_rebuild_bytes = (64 * 1024 * 1024).max(bytes.saturating_add(bytes / 2));
        Ok(report)
    }
}
