//! Import one owner-supplied container. A MIME location is a local lookup
//! key, never a request target, filesystem path, or assertion about a publisher.
use super::{decode_image, sha256_hex, Archive, Capture, Origin};
use crate::{
    article::{Document, MAX_URL_BYTES},
    mhtml::{self, Package},
};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Serialize)]
pub struct ImportedPage {
    #[serde(flatten)]
    pub capture: Capture,
    pub parts: usize,
    pub positions: Vec<Position>,
}

#[derive(Debug, Serialize)]
pub struct Position {
    pub slot: String,
    /// One-based resource ordinal, excluding the first (HTML) part.
    pub part: Option<usize>,
    pub status: &'static str,
}

pub(super) struct Input<'a> {
    pub raw: &'a [u8],
    pub parsed: &'a Package,
    pub positions: Vec<Position>,
    // Part index -> digest. Decode a repeated location once per import.
    pub originals: BTreeMap<usize, String>,
}

fn absolute(value: &str) -> bool {
    value.len() <= MAX_URL_BYTES
        && !value.contains(['\\', '#'])
        && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        && value
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.starts_with('/'))
        && url::Url::parse(value).is_ok_and(|u| {
            matches!(u.scheme(), "http" | "https")
                && u.has_host()
                && u.username().is_empty()
                && u.password().is_none()
        })
}

impl Input<'_> {
    pub(super) fn match_images(&mut self, doc: &Document) {
        let mut locations = HashMap::new();
        locations.insert(self.parsed.location.as_str(), None);
        for (idx, part) in self.parsed.parts.iter().enumerate() {
            if let Some(key) = part.location.as_deref() {
                locations
                    .entry(key)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(idx));
            }
        }
        let mut inspected = HashMap::new();
        for image in &doc.images {
            let mut part = None;
            let status = match image.url.as_deref() {
                Some(key) if absolute(key) && image.source.as_deref() != Some("srcset") => {
                    match locations.get(key).copied() {
                        None => "missing",
                        Some(None) => "ambiguous",
                        Some(Some(idx)) => {
                            part = Some(idx + 1);
                            *inspected.entry(idx).or_insert_with(|| {
                                let source = &self.parsed.parts[idx];
                                if !matches!(
                                    source.mime.as_str(),
                                    "image/png" | "image/jpeg" | "image/webp"
                                ) {
                                    return "unsupported_type";
                                }
                                match decode_image(&source.bytes) {
                                    Ok(mime) if mime == source.mime => {
                                        self.originals.insert(idx, sha256_hex(&source.bytes));
                                        "matched"
                                    }
                                    Ok(_) => "type_mismatch",
                                    Err(_) => "invalid_image",
                                }
                            })
                        }
                    }
                }
                _ => "unsupported_reference",
            };
            self.positions.push(Position {
                slot: image.slot.clone(),
                part,
                status,
            });
        }
    }
}

impl Archive {
    /// An explicit offline import, not an assertion that every resource was saved.
    pub fn capture_mhtml(&mut self, origin: Origin, raw: &[u8]) -> Result<ImportedPage> {
        let parsed = mhtml::parse(raw)?;
        ensure!(
            absolute(&parsed.location),
            "expected an absolute HTTP(S) HTML Content-Location"
        );
        let mut input = Input {
            raw,
            parsed: &parsed,
            positions: vec![],
            originals: BTreeMap::new(),
        };
        let capture = self.capture_page(origin, &parsed.html, Some(&mut input))?;
        Ok(ImportedPage {
            capture,
            parts: parsed.parts.len(),
            positions: input.positions,
        })
    }
}
