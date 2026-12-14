//! Manual HTML and Chromium MHTML offline article importer (fallback for captcha/paywalled pages).
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
};

use anyhow::{ensure, Context, Result};
use serde::Serialize;

use crate::{
    article::{self, DocumentKind},
    articles::{
        fetch::{extract_plain_text, is_valid_image},
        push::normalize_article_url,
    },
    db::{ArchiveDb, ArticleInput, IngestRecord},
    mhtml, objects, search,
};

#[derive(Debug, Clone, Serialize)]
pub struct ArticleImportReport {
    pub canonical_key: String,
    pub capture_state: String,
    pub container_sha256: String,
    pub images_bound: usize,
    pub images_missing: usize,
}

/// Import a user-saved `.html` or `.mhtml` snapshot into `objects/` and `articles`.
pub fn import_file(
    db: &mut ArchiveDb,
    path: &Path,
    is_mhtml: bool,
    publisher_id: Option<&str>,
    url_override: Option<&str>,
    force: bool,
) -> Result<ArticleImportReport> {
    let raw = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let auto_mhtml = is_mhtml
        || matches!(
            path.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .as_deref(),
            Some("mhtml" | "mht")
        );
    import_bytes(db, &raw, auto_mhtml, publisher_id, url_override, force)
}

/// Import raw HTML or MHTML bytes (shared by CLI and Web drag-and-drop).
pub fn import_bytes(
    db: &mut ArchiveDb,
    raw: &[u8],
    is_mhtml: bool,
    publisher_id: Option<&str>,
    url_override: Option<&str>,
    force: bool,
) -> Result<ArticleImportReport> {
    let (container_sha, _) = objects::put_bytes(db.paths(), raw)?;

    let (html_bytes, container_location, mhtml_parts): (
        Vec<u8>,
        Option<String>,
        HashMap<String, Vec<u8>>,
    ) = if is_mhtml {
        let pkg = mhtml::parse(raw)?;
        let mut parts_by_loc: HashMap<String, Vec<u8>> = HashMap::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for p in &pkg.parts {
            if let Some(loc) = &p.location {
                *counts.entry(loc.clone()).or_default() += 1;
            }
        }
        for p in pkg.parts {
            if let Some(loc) = p.location {
                // Only bind exact, unique Content-Location parts.
                if counts.get(&loc) == Some(&1) && is_valid_image(&p.bytes) {
                    parts_by_loc.insert(loc, p.bytes);
                }
            }
        }
        (pkg.html, Some(pkg.location), parts_by_loc)
    } else {
        (raw.to_vec(), None, HashMap::new())
    };

    let doc = article::extract(&html_bytes)?;
    ensure!(
        matches!(
            doc.kind,
            DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery
        ),
        "HTML input classified as {:?} (not an extractable article body)",
        doc.kind
    );

    let raw_url = url_override
        .map(str::to_string)
        .or(container_location)
        .or_else(|| doc.hints.canonical_url.clone())
        .or_else(|| doc.hints.og_url.clone())
        .unwrap_or_else(|| format!("https://offline.local/{container_sha}"));

    let (canonical_key, canonical_url, _) = normalize_article_url(&raw_url)
        .unwrap_or_else(|| (format!("sha:{container_sha}"), raw_url.clone(), raw_url));

    let mut assets = BTreeMap::new();
    let mut missing = 0usize;
    for img in &doc.images {
        let Some(url) = img.url.as_deref() else {
            continue;
        };
        if let Some(bytes) = mhtml_parts.get(url) {
            let (sha, _) = objects::put_bytes(db.paths(), bytes)?;
            assets.insert(url.to_string(), sha);
        } else {
            missing += 1;
        }
    }

    let capture_state = if missing == 0 { "complete" } else { "partial" };
    let pub_id = publisher_id
        .map(str::to_string)
        .or_else(|| doc.byline.as_ref().and_then(|b| b.publisher.clone()))
        .unwrap_or_else(|| "manual".to_string());

    db.ingest_batch(&[IngestRecord::Article(ArticleInput {
        canonical_key: canonical_key.clone(),
        publisher_id: pub_id,
        publisher_name: doc.byline.as_ref().and_then(|b| b.publisher.clone()),
        title: doc.title.clone(),
        author: doc.byline.as_ref().and_then(|b| b.author.clone()),
        published_ts: None,
        canonical_url,
        capture_state: capture_state.to_string(),
        html_sha256: Some(container_sha.clone()),
        body_text: extract_plain_text(&doc),
        assets: assets.clone(),
        force,
        ref_msg_key: None,
        ref_item_index: 0,
    })])?;
    let _ = search::sync_dirty(db)?;

    Ok(ArticleImportReport {
        canonical_key,
        capture_state: capture_state.to_string(),
        container_sha256: container_sha,
        images_bound: assets.len(),
        images_missing: missing,
    })
}
