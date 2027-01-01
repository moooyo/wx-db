//! Crash-safe, idempotent lossless compaction for existing archived article HTML and image blobs.
//!
//! - HTML blobs: re-compresses archived HTML at zstd level 15 when savings >= 3%.
//! - Image blobs: re-encodes PNG and animated GIF blobs to strictly lossless WebP (`-lossless 1`)
//!   when strictly smaller, preserving all 8 reference sites and removing old files only when
//!   zero references remain after SQLite commit.

use std::{fs, io::Read as _, path::Path};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::{
    db::{ArchiveDb, ArticleBlobKind, ArticleBlobReplacement},
    objects,
};

const COMPACT_COMMIT_BATCH: usize = 20;
/// Require at least 3% reduction before rewriting an HTML blob so already-level-15 blobs are
/// idempotently skipped on subsequent runs.
const HTML_MIN_SAVINGS_NUM: usize = 97;
const HTML_MIN_SAVINGS_DEN: usize = 100;

#[derive(Debug, Clone, Copy)]
pub struct CompactOptions {
    pub compact_html: bool,
    pub compact_images: bool,
    /// Maximum number of candidate blobs to compact (0 = unlimited).
    pub limit: usize,
    pub dry_run: bool,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self {
            compact_html: true,
            compact_images: true,
            limit: 0,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CompactReport {
    pub scanned_html: usize,
    pub compacted_html: usize,
    pub scanned_images: usize,
    pub compacted_images: usize,
    pub skipped: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub bytes_saved: u64,
    pub blobs_removed: usize,
    pub dry_run: bool,
}

/// Lock-free batched compaction accepting an async commit callback so long-running `wx-server`
/// routes brief per-batch commits through `WriteActor` without holding `write.lock` during CPU work.
pub async fn compact_article_blobs_with_commit<F, Fut, P>(
    root: &Path,
    opts: CompactOptions,
    mut commit: F,
    mut on_progress: P,
) -> Result<CompactReport>
where
    F: FnMut(
        Box<
            dyn FnOnce(&mut ArchiveDb) -> Result<crate::db::ArticleBlobReplaceOutcome>
                + Send
                + 'static,
        >,
    ) -> Fut,
    Fut: std::future::Future<Output = Result<crate::db::ArticleBlobReplaceOutcome>>,
    P: FnMut(u64, u64),
{
    let root_ro = root.to_path_buf();
    let (paths, html_shas, image_shas) = tokio::task::spawn_blocking(move || -> Result<_> {
        let ro = ArchiveDb::open_readonly(&root_ro)?;
        let paths = ro.paths().clone();
        let html_shas: Vec<String> = if opts.compact_html {
            ro.conn()
                .prepare(
                    "SELECT DISTINCT html_sha256 FROM articles
                     WHERE html_sha256 IS NOT NULL ORDER BY html_sha256",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        let image_shas: Vec<String> = if opts.compact_images {
            ro.conn()
                .prepare(
                    "SELECT DISTINCT blob_sha256 FROM article_assets ORDER BY blob_sha256",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        Ok((paths, html_shas, image_shas))
    })
    .await
    .context("compact snapshot task panicked")??;

    let mut report = CompactReport {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let total = (html_shas.len() + image_shas.len()) as u64;
    let mut done = 0u64;
    on_progress(0, total);
    let mut remaining_budget = if opts.limit == 0 {
        usize::MAX
    } else {
        opts.limit
    };

    // 1. Compact archived HTML blobs (re-compress at zstd level 15 when >= 3% smaller).
    for chunk in html_shas.chunks(COMPACT_COMMIT_BATCH) {
        if remaining_budget == 0 {
            break;
        }
        let take = chunk.len().min(remaining_budget);
        let slice = chunk[..take].to_vec();
        let paths_c = paths.clone();
        let dry_run = opts.dry_run;
        let batch = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut tracker = objects::BatchSyncTracker::new();
            let mut reps = Vec::new();
            let mut scanned = 0usize;
            let mut skipped = 0usize;
            let mut before = 0u64;
            let mut after = 0u64;
            for old_sha in slice {
                scanned += 1;
                let Ok(path) = objects::object_path(&paths_c, &old_sha) else {
                    skipped += 1;
                    continue;
                };
                let Ok(disk_bytes) = fs::read(&path) else {
                    skipped += 1;
                    continue;
                };
                let old_len = disk_bytes.len();
                let Ok(raw_html) = super::decode_archived_html(disk_bytes) else {
                    skipped += 1;
                    continue;
                };
                // Skip raw MHTML containers; only recompress UTF-8 HTML documents.
                if raw_html.starts_with(b"MIME-Version:") || raw_html.starts_with(b"From: ") {
                    skipped += 1;
                    continue;
                }
                let Ok(recompressed) = super::encode_archived_html(&raw_html) else {
                    skipped += 1;
                    continue;
                };
                if recompressed.len() * HTML_MIN_SAVINGS_DEN >= old_len * HTML_MIN_SAVINGS_NUM {
                    skipped += 1;
                    continue;
                }
                let new_len = recompressed.len() as u64;
                before += old_len as u64;
                after += new_len;
                let new_sha = if dry_run {
                    objects::sha256_bytes(&recompressed)
                } else {
                    tracker.put_bytes_staged(&paths_c, &recompressed)?.0
                };
                if new_sha == old_sha {
                    skipped += 1;
                    continue;
                }
                reps.push(ArticleBlobReplacement {
                    kind: ArticleBlobKind::Html,
                    old_sha,
                    new_sha,
                    new_bytes: new_len,
                    new_mime: None,
                    new_media_kind: Some("html".into()),
                });
            }
            let synced = if dry_run || reps.is_empty() {
                None
            } else {
                Some(tracker.flush_confirmed(&paths_c)?)
            };
            Ok((reps, synced, scanned, skipped, before, after))
        })
        .await
        .context("html compact worker panicked")??;

        let (reps, synced, scanned, skipped, before, after) = batch;
        report.scanned_html += scanned;
        report.skipped += skipped;
        report.bytes_before += before;
        report.bytes_after += after;
        report.bytes_saved += before.saturating_sub(after);
        if opts.dry_run {
            report.compacted_html += reps.len();
            remaining_budget = remaining_budget.saturating_sub(reps.len());
        } else if let Some(synced) = synced {
            let count = reps.len();
            let outcome = commit(Box::new(move |db| {
                db.replace_article_blobs_with_synced_objects(&reps, synced)
            }))
            .await?;
            report.compacted_html += outcome.replaced;
            report.blobs_removed += outcome.blobs_removed;
            remaining_budget = remaining_budget.saturating_sub(count);
        }
        done = (done + take as u64).min(total);
        on_progress(done, total);
    }

    // 2. Compact PNG and animated GIF article image blobs to lossless WebP.
    for chunk in image_shas.chunks(COMPACT_COMMIT_BATCH) {
        if remaining_budget == 0 {
            break;
        }
        let chunk_len = chunk.len() as u64;
        let slice = chunk.to_vec();
        let paths_c = paths.clone();
        let dry_run = opts.dry_run;
        let max_compactions = remaining_budget;
        let batch = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut tracker = objects::BatchSyncTracker::new();
            let mut reps = Vec::new();
            let mut scanned = 0usize;
            let mut skipped = 0usize;
            let mut before = 0u64;
            let mut after = 0u64;
            for old_sha in slice {
                if reps.len() >= max_compactions {
                    break;
                }
                let Ok(path) = objects::object_path(&paths_c, &old_sha) else {
                    continue;
                };
                // Fast 16-byte header peek so JPEG/WebP blobs are skipped without reading full files.
                let mut head = [0u8; 16];
                let Ok(mut f) = fs::File::open(&path) else {
                    continue;
                };
                let n = f.read(&mut head).unwrap_or(0);
                if !super::compress::is_png_bytes(&head[..n])
                    && !super::compress::is_gif_bytes(&head[..n])
                {
                    continue;
                }
                scanned += 1;
                let Ok(raw) = fs::read(&path) else {
                    skipped += 1;
                    continue;
                };
                let old_len = raw.len();
                let optimized = super::compress::optimize_lossless_image(raw);
                if optimized.len() >= old_len || !super::compress::is_webp_bytes(&optimized) {
                    skipped += 1;
                    continue;
                }
                let new_len = optimized.len() as u64;
                before += old_len as u64;
                after += new_len;
                let new_sha = if dry_run {
                    objects::sha256_bytes(&optimized)
                } else {
                    tracker.put_bytes_staged(&paths_c, &optimized)?.0
                };
                if new_sha == old_sha {
                    skipped += 1;
                    continue;
                }
                reps.push(ArticleBlobReplacement {
                    kind: ArticleBlobKind::Asset,
                    old_sha,
                    new_sha,
                    new_bytes: new_len,
                    new_mime: Some("image/webp".into()),
                    new_media_kind: Some("image".into()),
                });
            }
            let synced = if dry_run || reps.is_empty() {
                None
            } else {
                Some(tracker.flush_confirmed(&paths_c)?)
            };
            Ok((reps, synced, scanned, skipped, before, after))
        })
        .await
        .context("image compact worker panicked")??;

        let (reps, synced, scanned, skipped, before, after) = batch;
        report.scanned_images += scanned;
        report.skipped += skipped;
        report.bytes_before += before;
        report.bytes_after += after;
        report.bytes_saved += before.saturating_sub(after);
        if opts.dry_run {
            report.compacted_images += reps.len();
            remaining_budget = remaining_budget.saturating_sub(reps.len());
        } else if let Some(synced) = synced {
            let count = reps.len();
            let outcome = commit(Box::new(move |db| {
                db.replace_article_blobs_with_synced_objects(&reps, synced)
            }))
            .await?;
            report.compacted_images += outcome.replaced;
            report.blobs_removed += outcome.blobs_removed;
            remaining_budget = remaining_budget.saturating_sub(count);
        }
        done = (done + chunk_len).min(total);
        on_progress(done, total);
    }

    Ok(report)
}

/// Offline CLI convenience wrapper opening `ArchiveDb` directly under `write.lock` per commit batch.
pub async fn compact_article_blobs_lock_free(
    root: &Path,
    opts: CompactOptions,
) -> Result<CompactReport> {
    let root_rw = root.to_path_buf();
    compact_article_blobs_with_commit(
        root,
        opts,
        move |apply| {
            let root_rw = root_rw.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let mut db = ArchiveDb::open(&root_rw)?;
                    apply(&mut db)
                })
                .await
                .context("compact commit task panicked")?
            }
        },
        |_, _| {},
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ArticleInput, IngestRecord};

    #[tokio::test]
    async fn compact_recompresses_plain_html_removes_orphan_and_stays_idempotent() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "owner_test")?;
        let raw_html = format!(
            "<!DOCTYPE html><html><body><div id=\"js_article\"><div id=\"js_content\">{}</div></div></body></html>",
            "<p>Repetitive article paragraph for lossless zstd compaction verification.</p>".repeat(400)
        );
        let (old_sha, _) = objects::put_bytes(db.paths(), raw_html.as_bytes())?;
        let old_path = objects::object_path(db.paths(), &old_sha)?;
        db.ingest_batch(&[IngestRecord::Article(ArticleInput {
            canonical_key: "mp:compact:1:1".into(),
            publisher_id: "gh_compact".into(),
            publisher_name: Some("Desk".into()),
            title: Some("Compact Test".into()),
            author: None,
            published_ts: Some(1_700_000_000),
            canonical_url: "https://mp.weixin.qq.com/s/compact-test".into(),
            capture_state: "complete".into(),
            html_sha256: Some(old_sha.clone()),
            body_text: "Repetitive article paragraph".into(),
            assets: Default::default(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        })])?;
        drop(db);

        let r1 = compact_article_blobs_lock_free(
            tmp.path(),
            CompactOptions {
                compact_html: true,
                compact_images: false,
                limit: 0,
                dry_run: false,
            },
        )
        .await?;
        assert_eq!(r1.scanned_html, 1);
        assert_eq!(r1.compacted_html, 1);
        assert_eq!(r1.blobs_removed, 1);
        assert!(r1.bytes_saved > 0);
        assert!(!old_path.exists());

        // Decoded HTML is byte-for-byte identical, and archive verification is clean.
        let db = ArchiveDb::open_readonly(tmp.path())?;
        let new_sha: String = db.conn().query_row(
            "SELECT html_sha256 FROM articles WHERE canonical_key = 'mp:compact:1:1'",
            [],
            |r| r.get(0),
        )?;
        assert_ne!(new_sha, old_sha);
        let stored = fs::read(objects::object_path(db.paths(), &new_sha)?)?;
        assert_eq!(super::super::decode_archived_html(stored)?, raw_html.as_bytes());
        drop(db);

        let verify = objects::verify_blobs_readonly(tmp.path())?;
        assert!(verify.missing.is_empty());
        assert!(verify.corrupt.is_empty());

        // Second run is idempotent: already at zstd-15, zero rewrites.
        let r2 = compact_article_blobs_lock_free(
            tmp.path(),
            CompactOptions {
                compact_html: true,
                compact_images: false,
                limit: 0,
                dry_run: false,
            },
        )
        .await?;
        assert_eq!(r2.compacted_html, 0);
        assert_eq!(r2.skipped, 1);
        Ok(())
    }
}

