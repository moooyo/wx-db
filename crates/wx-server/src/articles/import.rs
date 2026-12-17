//! Manual HTML and Chromium MHTML offline article importer (fallback for captcha/paywalled pages).
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
};

use anyhow::{ensure, Context, Result};
use serde::Serialize;

use crate::{
    articles::{
        extract::{self, DocumentKind},
        mhtml,
        push::normalize_article_url,
        render,
    },
    db::{ArchiveDb, ArticleInput, IngestRecord},
    media_http::is_valid_raster_image,
    objects, search,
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
    // Parse and validate BEFORE writing anything to `objects/` so malformed, captcha, or notice
    // inputs never leak orphan blobs on disk.
    type ParsedContainer<'a> = (Cow<'a, [u8]>, Option<String>, HashMap<String, Vec<u8>>);
    let (html_bytes, container_location, mhtml_parts): ParsedContainer<'_> = if is_mhtml {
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
                if counts.get(&loc) == Some(&1) && is_valid_raster_image(&p.bytes) {
                    parts_by_loc.insert(loc, p.bytes);
                }
            }
        }
        (Cow::Owned(pkg.html), Some(pkg.location), parts_by_loc)
    } else {
        (Cow::Borrowed(raw), None, HashMap::new())
    };

    let doc = extract::extract(&html_bytes)?;
    ensure!(
        matches!(
            doc.kind,
            DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery
        ),
        "HTML input classified as {:?} (not an extractable article body)",
        doc.kind
    );

    let mut tracker = objects::BatchSyncTracker::new();
    let (container_sha, _) = tracker.put_bytes_staged(db.paths(), raw)?;

    let raw_url = url_override
        .map(str::to_string)
        .or(container_location)
        .or_else(|| doc.hints.canonical_url.clone())
        .or_else(|| doc.hints.og_url.clone())
        .unwrap_or_else(|| format!("https://offline.local/{container_sha}"));

    let (canonical_key, canonical_url, _) = normalize_article_url(&raw_url)
        .unwrap_or_else(|| (format!("sha:{container_sha}"), raw_url.clone(), raw_url));

    let mut assets = BTreeMap::new();
    let mut seen_urls = HashSet::new();
    let mut missing = 0usize;
    for img in &doc.images {
        let Some(url) = img.url.as_deref() else {
            continue;
        };
        if !seen_urls.insert(url) {
            continue;
        }
        if let Some(bytes) = mhtml_parts.get(url) {
            let (sha, _) = tracker.put_bytes_staged(db.paths(), bytes)?;
            assets.insert(url.to_string(), sha);
        } else {
            missing += 1;
        }
    }

    // Flush container + all newly staged images in a single durability barrier before DB commit.
    let synced_objects = tracker.flush_confirmed(db.paths())?;

    // Best-effort pre-population of the cached extracted Document AST derivative.
    let _ = render::write_cached_article_doc(db.paths(), &container_sha, &doc);

    let capture_state = if missing == 0 { "complete" } else { "partial" };
    let pub_id = publisher_id
        .map(str::to_string)
        .or_else(|| doc.byline.as_ref().and_then(|b| b.publisher.clone()))
        .unwrap_or_else(|| "manual".to_string());

    db.ingest_batch_with_synced_objects(
        &[IngestRecord::Article(ArticleInput {
            canonical_key: canonical_key.clone(),
            publisher_id: pub_id,
            publisher_name: doc.byline.as_ref().and_then(|b| b.publisher.clone()),
            title: doc.title.clone(),
            author: doc.byline.as_ref().and_then(|b| b.author.clone()),
            published_ts: None,
            canonical_url,
            capture_state: capture_state.to_string(),
            html_sha256: Some(container_sha.clone()),
            body_text: doc.plain_text(),
            assets: assets.clone(),
            force,
            ref_msg_key: None,
            ref_item_index: 0,
        })],
        synced_objects,
    )?;
    let has_dirty: bool = db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM index_dirty LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    if has_dirty {
        let _ = search::sync_dirty(db)?;
    }

    Ok(ArticleImportReport {
        canonical_key,
        capture_state: capture_state.to_string(),
        container_sha256: container_sha,
        images_bound: assets.len(),
        images_missing: missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_import_writes_zero_orphan_blobs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let unrelated = b"<!DOCTYPE html><html><head><title>Not an article</title></head><body><p>hi</p></body></html>";
        let res = import_bytes(&mut db, unrelated, false, None, None, false);
        assert!(res.is_err());

        let objects_dir = db.paths().objects_dir();
        let mut file_count = 0usize;
        if objects_dir.is_dir() {
            for entry in fs::read_dir(&objects_dir)? {
                let p = entry?.path();
                if p.is_dir() {
                    file_count += fs::read_dir(p)?.count();
                } else {
                    file_count += 1;
                }
            }
        }
        assert_eq!(
            file_count, 0,
            "rejected HTML import must not leak orphan blobs into objects/"
        );
        Ok(())
    }
}
