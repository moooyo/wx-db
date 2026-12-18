//! Polite, allowlisted offline HTTP fetcher for observed official-account articles.
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use futures_util::stream::{self, StreamExt};
use reqwest::Client;
use serde::Serialize;
use url::Url;

use crate::{
    articles::extract::{self, DocumentKind},
    db::{ArchiveDb, ArchivePaths, ArticleInput, IngestRecord},
    media_http::is_valid_raster_image,
    net_guard::{self, BoundedReadError},
    objects, search,
};

const MAX_HTML_BYTES: usize = extract::MAX_INPUT_BYTES;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const IMAGE_FETCH_CONCURRENCY: usize = 5;
const SCHEDULED_IMAGE_DELAY: Duration = Duration::from_secs(2);

const DEFAULT_ALLOWED_HOSTS: &[&str] = &["mp.weixin.qq.com", "mmbiz.qpic.cn", "mmbiz.qlogo.cn"];

#[derive(Debug, Clone)]
pub struct FetchPolicy {
    pub allowed_hosts: Vec<String>,
    pub additional_image_hosts: Vec<String>,
    pub allow_private_ips: bool,
    pub min_delay_ms: u64,
    pub max_delay_ms: u64,
    pub page_timeout: Duration,
    pub image_timeout: Duration,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: DEFAULT_ALLOWED_HOSTS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            additional_image_hosts: vec![".qq.com".into(), "qpic.cn".into(), ".qpic.cn".into()],
            allow_private_ips: false,
            min_delay_ms: 2_000,
            max_delay_ms: 5_000,
            page_timeout: Duration::from_secs(30),
            image_timeout: Duration::from_secs(20),
        }
    }
}

impl FetchPolicy {
    fn image_hosts(&self) -> Vec<String> {
        self.allowed_hosts
            .iter()
            .chain(&self.additional_image_hosts)
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FetchReport {
    pub attempted: usize,
    pub completed: usize,
    pub partial: usize,
    pub blocked: usize,
    pub deleted: usize,
    pub failed: usize,
}

#[cfg(test)]
#[test]
fn extended_hosts_are_allowed_only_for_article_images() {
    let policy = FetchPolicy::default();
    let images = policy.image_hosts();
    for url in [
        "https://res.wx.qq.com/emoji.png",
        "https://cdn.qq.com/image.png",
        "https://qpic.cn/image.png",
        "https://mmecoa.qpic.cn/image.png",
        "https://nested.cdn.qpic.cn/image.png",
    ] {
        let parsed = Url::parse(url).unwrap();
        assert!(net_guard::validate_target_url(&parsed, &images, false).is_ok());
        assert!(net_guard::validate_target_url(&parsed, &policy.allowed_hosts, false).is_err());
    }
    let existing = Url::parse("https://mmbiz.qpic.cn/image.png").unwrap();
    assert!(net_guard::validate_target_url(&existing, &images, false).is_ok());
    assert!(net_guard::validate_target_url(&existing, &policy.allowed_hosts, false).is_ok());
    for url in [
        "https://qq.com/image.png",
        "https://notqq.com/image.png",
        "https://qq.com.example.org/image.png",
        "https://notqpic.cn/image.png",
        "https://qpic.cn.example.org/image.png",
    ] {
        let parsed = Url::parse(url).unwrap();
        assert!(net_guard::validate_target_url(&parsed, &images, false).is_err());
    }
}

const MAX_ARTICLE_FETCH_ATTEMPTS: i64 = 6;

fn next_backoff_ms(state: &str, attempts: i64) -> i64 {
    if state == "partial" && attempts <= 1 {
        // Allow one prompt retry for transient image CDN errors before exponential backoff.
        return 0;
    }
    match attempts {
        0 | 1 => 60 * 60 * 1000,      // 1 hour
        2 => 6 * 60 * 60 * 1000,      // 6 hours
        3 => 24 * 60 * 60 * 1000,     // 24 hours
        4 => 72 * 60 * 60 * 1000,     // 3 days
        _ => 7 * 24 * 60 * 60 * 1000, // 7 days
    }
}

struct PendingRow {
    id: i64,
    attempts: i64,
    canonical_key: String,
    publisher_id: String,
    publisher_name: Option<String>,
    canonical_url: String,
    capture_state: String,
    html_sha256: Option<String>,
    assets: BTreeMap<String, String>,
}

struct FetchBatchOutcome {
    report: FetchReport,
    batch_records: Vec<IngestRecord>,
    synced_objects: objects::ConfirmedObjects,
    /// `(article_id, Some((capture_state, new_attempts))` to backoff, or `None` to clear.
    backoff_updates: Vec<(i64, Option<(String, i64)>)>,
    has_searchable_changes: bool,
}

enum FetchOneError {
    Transient,
    Permanent,
}

enum FetchErr {
    Oversize,
    Other,
}

#[derive(Clone, Copy)]
pub enum FetchSelection {
    Pending,
    RefillNext,
    RefillArticle(i64),
}

impl FetchSelection {
    fn archived_only(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

fn query_pending_rows(db: &ArchiveDb, limit: usize, selection: FetchSelection) -> Result<Vec<PendingRow>> {
    let now = crate::db::now_ms();
    // Keep scheduled refills in their own queue, honoring the existing attempt cap and backoff.
    let (clause, binds) = match selection {
        FetchSelection::Pending => (
            "WHERE a.capture_state IN ('pending', 'partial', 'failed', 'blocked')
               AND (a.capture_state = 'pending' OR (
                   COALESCE(fs.attempts, 0) < ?1 AND COALESCE(fs.next_retry_ms, 0) <= ?2
               ))
             ORDER BY CASE a.capture_state
                        WHEN 'pending' THEN 0 WHEN 'partial' THEN 1 WHEN 'failed' THEN 2 ELSE 3
                      END, COALESCE(fs.attempts, 0), a.updated_ms
             LIMIT ?3",
            vec![MAX_ARTICLE_FETCH_ATTEMPTS, now, limit as i64],
        ),
        FetchSelection::RefillNext => (
            "WHERE a.capture_state = 'partial' AND a.html_sha256 IS NOT NULL
               AND COALESCE(fs.attempts, 0) < ?1 AND COALESCE(fs.next_retry_ms, 0) <= ?2
             ORDER BY a.updated_ms, a.id LIMIT 1",
            vec![MAX_ARTICLE_FETCH_ATTEMPTS, now],
        ),
        FetchSelection::RefillArticle(id) => (
            "WHERE a.id = ?1 AND a.capture_state = 'partial' AND a.html_sha256 IS NOT NULL",
            vec![id],
        ),
    };
    let mut stmt = db.conn().prepare(&format!(
        "SELECT a.id, COALESCE(fs.attempts, 0), a.canonical_key, a.publisher_id,
                a.publisher_name, a.canonical_url, a.capture_state, a.html_sha256
         FROM articles a LEFT JOIN article_fetch_state fs ON fs.article_id = a.id {clause}"
    ))?;
    let mut collected = stmt
        .query_map(
            rusqlite::params_from_iter(binds),
            |r| {
                Ok(PendingRow {
                    id: r.get(0)?,
                    attempts: r.get(1)?,
                    canonical_key: r.get(2)?,
                    publisher_id: r.get(3)?,
                    publisher_name: r.get(4)?,
                    canonical_url: r.get(5)?,
                    capture_state: r.get(6)?,
                    html_sha256: r.get(7)?,
                    assets: BTreeMap::new(),
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for row in &mut collected {
        row.assets = db.article_assets_map(row.id)?;
    }
    Ok(collected)
}

/// Three-phase article fetcher accepting an async commit callback so long-running `wx-server`
/// routes Phase-3 commits through its persistent `WriteActor` without acquiring a second `write.lock`.
pub async fn fetch_pending_with_commit<F, Fut>(
    root: &Path,
    policy: &FetchPolicy,
    limit: usize,
    selection: FetchSelection,
    commit: F,
) -> Result<FetchReport>
where
    F: FnOnce(Box<dyn FnOnce(&mut ArchiveDb) -> Result<FetchReport> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<FetchReport>>,
{
    let root_ro = root.to_path_buf();
    let (paths, rows) = tokio::task::spawn_blocking(move || -> Result<_> {
        let ro = ArchiveDb::open_readonly(&root_ro)?;
        let paths = ro.paths().clone();
        let rows = query_pending_rows(&ro, limit, selection)?;
        if matches!(selection, FetchSelection::RefillArticle(_)) && rows.is_empty() {
            anyhow::bail!("target article has no partial capture with archived HTML");
        }
        Ok((paths, rows))
    })
    .await
    .context("article fetch snapshot task panicked")??;

    if rows.is_empty() {
        return Ok(FetchReport::default());
    }

    let expected_html = if selection.archived_only() {
        rows[0].html_sha256.clone().map(|sha| (rows[0].id, sha))
    } else {
        None
    };
    let outcome = execute_fetch_batch(&paths, policy, rows, selection).await?;
    commit(Box::new(move |db| {
        if let Some((id, sha)) = expected_html {
            let unchanged: bool = db.conn().query_row(
                "SELECT EXISTS(SELECT 1 FROM articles WHERE id = ?1 AND capture_state = 'partial' AND html_sha256 = ?2)",
                rusqlite::params![id, sha],
                |r| r.get(0),
            )?;
            anyhow::ensure!(unchanged, "target article changed during image refill");
        }
        commit_fetch_batch(db, outcome)
    }))
    .await
}

/// Lock-free three-phase article fetcher:
/// 1. Read-only query of pending candidates (zero `write.lock`; returns early if empty).
/// 2. Polite HTTP fetches + bounded concurrent image downloads + batched object sync (zero `write.lock`).
/// 3. Brief `write.lock` acquisition solely to commit DB records, backoff state, and dirty index updates.
pub async fn fetch_pending_lock_free(
    root: &Path,
    policy: &FetchPolicy,
    limit: usize,
) -> Result<FetchReport> {
    let root_rw = root.to_path_buf();
    fetch_pending_with_commit(root, policy, limit, FetchSelection::Pending, move |apply| async move {
        tokio::task::spawn_blocking(move || -> Result<FetchReport> {
            let mut db = ArchiveDb::open(&root_rw)?;
            apply(&mut db)
        })
        .await
        .context("article fetch commit task panicked")?
    })
    .await
}

/// Fetch up to `limit` pending/partial/failed/blocked articles and persist offline HTML + images.
pub async fn fetch_pending(
    db: &mut ArchiveDb,
    policy: &FetchPolicy,
    limit: usize,
) -> Result<FetchReport> {
    let rows = query_pending_rows(db, limit, FetchSelection::Pending)?;
    if rows.is_empty() {
        return Ok(FetchReport::default());
    }

    let paths = db.paths().clone();
    let outcome = execute_fetch_batch(&paths, policy, rows, FetchSelection::Pending).await?;
    commit_fetch_batch(db, outcome)
}

async fn execute_fetch_batch(
    paths: &ArchivePaths,
    policy: &FetchPolicy,
    rows: Vec<PendingRow>,
    selection: FetchSelection,
) -> Result<FetchBatchOutcome> {
    let client = build_client(&policy.allowed_hosts, policy.allow_private_ips)?;
    let image_hosts = policy.image_hosts();
    let image_client = build_client(&image_hosts, policy.allow_private_ips)?;
    let tracker = Arc::new(Mutex::new(objects::BatchSyncTracker::new()));
    let mut report = FetchReport::default();
    let mut batch_records: Vec<IngestRecord> = Vec::with_capacity(rows.len());
    let mut backoff_updates: Vec<(i64, Option<(String, i64)>)> = Vec::with_capacity(rows.len());
    let mut has_searchable_changes = false;
    let mut fetched_html_any = false;

    for row in rows {
        let has_local_html = if row.capture_state == "partial" {
            if let Some(sha) = &row.html_sha256 {
                match objects::object_path(paths, sha) {
                    Ok(p) => tokio::fs::try_exists(&p).await.unwrap_or(false),
                    Err(_) => false,
                }
            } else {
                false
            }
        } else {
            false
        };

        if !has_local_html {
            if fetched_html_any && policy.max_delay_ms > 0 {
                let span = policy.max_delay_ms.saturating_sub(policy.min_delay_ms);
                let jitter = if span > 0 {
                    (crate::db::now_ms().unsigned_abs()) % (span + 1)
                } else {
                    0
                };
                tokio::time::sleep(Duration::from_millis(policy.min_delay_ms + jitter)).await;
            }
            fetched_html_any = true;
        }
        report.attempted += 1;

        match fetch_one(
            paths,
            &tracker,
            (&client, &policy.allowed_hosts),
            (&image_client, &image_hosts),
            policy,
            &row,
            selection,
        )
        .await
        {
            Ok((state, record)) => {
                match state.as_str() {
                    "complete" => {
                        report.completed += 1;
                        has_searchable_changes = true;
                        backoff_updates.push((row.id, None));
                    }
                    "deleted" => {
                        report.deleted += 1;
                        backoff_updates.push((row.id, None));
                    }
                    "partial" => {
                        report.partial += 1;
                        has_searchable_changes = true;
                        backoff_updates.push((row.id, Some((state, row.attempts + 1))));
                    }
                    "blocked" => {
                        report.blocked += 1;
                        backoff_updates.push((row.id, Some((state, row.attempts + 1))));
                    }
                    _ => {
                        report.failed += 1;
                        backoff_updates.push((row.id, Some((state, row.attempts + 1))));
                    }
                }
                batch_records.push(record);
            }
            Err(_) if matches!(selection, FetchSelection::RefillArticle(_)) => {
                anyhow::bail!("could not refill images from the archived article");
            }
            Err(err) if matches!(selection, FetchSelection::RefillNext) => {
                // Leave the archived article intact. Back off so a broken original cannot
                // monopolize the small scheduled queue.
                let attempts = match err {
                    FetchOneError::Permanent => MAX_ARTICLE_FETCH_ATTEMPTS,
                    FetchOneError::Transient => row.attempts + 1,
                };
                backoff_updates.push((row.id, Some(("partial".into(), attempts))));
                report.failed += 1;
            }
            Err(err) => {
                let next_attempts = match err {
                    FetchOneError::Permanent => MAX_ARTICLE_FETCH_ATTEMPTS,
                    FetchOneError::Transient => row.attempts + 1,
                };
                batch_records.push(IngestRecord::Article(ArticleInput {
                    canonical_key: row.canonical_key,
                    publisher_id: row.publisher_id,
                    publisher_name: row.publisher_name,
                    title: None,
                    author: None,
                    published_ts: None,
                    canonical_url: row.canonical_url,
                    capture_state: "failed".into(),
                    html_sha256: row.html_sha256,
                    body_text: String::new(),
                    assets: BTreeMap::new(),
                    force: false,
                    ref_msg_key: None,
                    ref_item_index: 0,
                }));
                backoff_updates.push((row.id, Some(("failed".into(), next_attempts))));
                report.failed += 1;
            }
        }
    }

    let synced_objects = flush_tracker(paths, &tracker).await?;

    Ok(FetchBatchOutcome {
        report,
        batch_records,
        synced_objects,
        backoff_updates,
        has_searchable_changes,
    })
}

fn commit_fetch_batch(db: &mut ArchiveDb, outcome: FetchBatchOutcome) -> Result<FetchReport> {
    if !outcome.batch_records.is_empty() {
        db.ingest_batch_with_synced_objects(&outcome.batch_records, outcome.synced_objects)?;
    }

    if !outcome.backoff_updates.is_empty() {
        let done_ms = crate::db::now_ms();
        let conn = db.conn();
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        let res = (|| -> Result<()> {
            let mut upsert_stmt = conn.prepare(
                "INSERT INTO article_fetch_state (article_id, attempts, next_retry_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(article_id) DO UPDATE SET
                   attempts = excluded.attempts,
                   next_retry_ms = excluded.next_retry_ms",
            )?;
            let mut delete_stmt =
                conn.prepare("DELETE FROM article_fetch_state WHERE article_id = ?1")?;
            for (art_id, next_state) in outcome.backoff_updates {
                if let Some((st, att)) = next_state {
                    let retry_at = done_ms.saturating_add(next_backoff_ms(&st, att));
                    upsert_stmt.execute(rusqlite::params![art_id, att, retry_at])?;
                } else {
                    delete_stmt.execute([art_id])?;
                }
            }
            Ok(())
        })();
        match res {
            Ok(()) => conn.execute_batch("COMMIT;")?,
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                return Err(e);
            }
        }
    }

    if outcome.has_searchable_changes {
        let has_dirty: bool = db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM index_dirty LIMIT 1)",
            [],
            |r| r.get(0),
        )?;
        if has_dirty {
            let _ = search::sync_dirty(db)?;
        }
    }

    Ok(outcome.report)
}

async fn stage_blob(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
    bytes: Vec<u8>,
) -> Result<String> {
    let paths = paths.clone();
    let tracker = Arc::clone(tracker);
    tokio::task::spawn_blocking(move || -> Result<String> {
        let mut guard = tracker
            .lock()
            .map_err(|_| anyhow!("batch sync tracker mutex poisoned"))?;
        let (sha, _) = guard.put_bytes_staged(&paths, &bytes)?;
        Ok(sha)
    })
    .await
    .context("blob stage task panicked")?
}

async fn flush_tracker(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
) -> Result<objects::ConfirmedObjects> {
    let paths = paths.clone();
    let tracker = Arc::clone(tracker);
    tokio::task::spawn_blocking(move || {
        let mut guard = tracker
            .lock()
            .map_err(|_| anyhow!("batch sync tracker mutex poisoned"))?;
        guard.flush_confirmed(&paths)
    })
    .await
    .context("batch sync flush task panicked")?
}

fn classify_extract_error(err: anyhow::Error) -> FetchOneError {
    let msg = err.to_string();
    if msg.contains("MAX_INPUT_BYTES") || msg.contains("pre-parse bound") {
        FetchOneError::Permanent
    } else {
        FetchOneError::Transient
    }
}

async fn fetch_one(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
    page: (&Client, &[String]),
    image: (&Client, &[String]),
    policy: &FetchPolicy,
    row: &PendingRow,
    selection: FetchSelection,
) -> std::result::Result<(String, IngestRecord), FetchOneError> {
    let archived_only = selection.archived_only();
    let scheduled = matches!(selection, FetchSelection::RefillNext);
    // If partial and HTML already exists on disk, reuse saved HTML and retry only missing images!
    let cached_html = if row.capture_state == "partial" {
        if let Some(sha) = &row.html_sha256 {
            let path = objects::object_path(paths, sha).map_err(|_| FetchOneError::Transient)?;
            tokio::fs::read(&path)
                .await
                .ok()
                .map(|bytes| (bytes, Some(sha.clone())))
        } else {
            None
        }
    } else {
        None
    };
    let (html_bytes, existing_html_sha) = match cached_html {
        Some((raw, sha)) => (super::mhtml::parse_html_only(&raw).unwrap_or(raw), sha),
        None if archived_only => return Err(FetchOneError::Permanent),
        None => {
            let bytes = fetch_bounded(
                page.0,
                page.1,
                policy.allow_private_ips,
                &row.canonical_url,
                MAX_HTML_BYTES,
                policy.page_timeout,
            )
            .await
            .map_err(|e| match e {
                FetchErr::Oversize => FetchOneError::Permanent,
                FetchErr::Other => FetchOneError::Transient,
            })?;
            (bytes, None)
        }
    };

    // Classify HTML BEFORE writing to objects/ so dynamic captcha/error pages never leak orphan blobs.
    let doc = extract::extract(&html_bytes).map_err(classify_extract_error)?;
    if archived_only
        && !matches!(
            doc.kind,
            DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery
        )
    {
        return Err(FetchOneError::Permanent);
    }
    let mut assets = row.assets.clone();

    let (capture_state, body_text, html_sha) = match doc.kind {
        DocumentKind::Challenge => ("blocked".to_string(), String::new(), row.html_sha256.clone()),
        DocumentKind::Notice => ("deleted".to_string(), String::new(), row.html_sha256.clone()),
        DocumentKind::PaywallPreview
        | DocumentKind::UnsupportedTemplate
        | DocumentKind::Unrelated => {
            let html_str = String::from_utf8_lossy(&html_bytes);
            let st = if html_str.contains("wappoc_appmsgcaptcha") || html_str.contains("环境异常")
            {
                "blocked"
            } else {
                "failed"
            };
            (st.to_string(), String::new(), row.html_sha256.clone())
        }
        DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery => {
            let saved_sha = match existing_html_sha {
                Some(s) => s,
                None => stage_blob(paths, tracker, html_bytes)
                    .await
                    .map_err(|_| FetchOneError::Transient)?,
            };

            // Deduplicate image URLs within this article so repeated (including failing) URLs
            // are fetched at most once.
            let mut seen_urls: HashSet<String> = HashSet::new();
            let mut missing_urls: Vec<String> = Vec::new();
            for img in &doc.images {
                let Some(url) = img.url.as_deref() else {
                    continue;
                };
                if assets.contains_key(url) {
                    continue;
                }
                if seen_urls.insert(url.to_string()) {
                    missing_urls.push(url.to_string());
                }
            }

            let mut missing_any = false;
            if !missing_urls.is_empty() {
                let mut img_stream = stream::iter(missing_urls.into_iter().enumerate())
                    .map(|(index, url)| async move {
                        if scheduled && index > 0 {
                            tokio::time::sleep(SCHEDULED_IMAGE_DELAY).await;
                        }
                        match fetch_bounded(
                            image.0,
                            image.1,
                            policy.allow_private_ips,
                            &url,
                            MAX_IMAGE_BYTES,
                            policy.image_timeout,
                        )
                        .await
                        {
                            Ok(img_bytes) if is_valid_raster_image(&img_bytes) => {
                                let sha = stage_blob(paths, tracker, img_bytes).await?;
                                Ok::<(String, Option<String>), anyhow::Error>((url, Some(sha)))
                            }
                            _ => Ok((url, None)),
                        }
                    })
                    .buffer_unordered(if scheduled { 1 } else { IMAGE_FETCH_CONCURRENCY });

                while let Some(res) = img_stream.next().await {
                    match res {
                        Ok((url, Some(sha))) => {
                            assets.insert(url, sha);
                        }
                        Ok((_, None)) => {
                            missing_any = true;
                        }
                        Err(_) => {
                            return Err(FetchOneError::Transient);
                        }
                    }
                }
            }

            let st = if missing_any { "partial" } else { "complete" };
            (st.to_string(), doc.plain_text(), Some(saved_sha))
        }
    };

    let record = IngestRecord::Article(ArticleInput {
        canonical_key: row.canonical_key.clone(),
        publisher_id: row.publisher_id.clone(),
        publisher_name: doc
            .byline
            .as_ref()
            .and_then(|b| b.publisher.clone())
            .or_else(|| row.publisher_name.clone()),
        title: doc.title.clone(),
        author: doc.byline.as_ref().and_then(|b| b.author.clone()),
        published_ts: None,
        canonical_url: row.canonical_url.clone(),
        capture_state: capture_state.clone(),
        html_sha256: html_sha,
        body_text,
        assets,
        force: false,
        ref_msg_key: None,
        ref_item_index: 0,
    });

    Ok((capture_state, record))
}

fn build_client(allowed_hosts: &[String], allow_private_ips: bool) -> Result<Client> {
    net_guard::build_allowlisted_client(
        allowed_hosts.to_vec(),
        allow_private_ips,
        MAX_REDIRECTS,
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        None,
    )
}

async fn fetch_bounded(
    client: &Client,
    allowed_hosts: &[String],
    allow_private_ips: bool,
    raw_url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Vec<u8>, FetchErr> {
    let parsed = Url::parse(raw_url).map_err(|_| FetchErr::Other)?;
    net_guard::validate_target_url(&parsed, allowed_hosts, allow_private_ips)
        .map_err(|_| FetchErr::Other)?;

    let resp = client
        .get(parsed)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
        .timeout(timeout)
        .send()
        .await
        .map_err(|_| FetchErr::Other)?;
    if !resp.status().is_success() {
        return Err(FetchErr::Other);
    }
    net_guard::read_bounded_body(resp, max_bytes)
        .await
        .map_err(|e| match e {
            BoundedReadError::Oversize => FetchErr::Oversize,
            BoundedReadError::Transport => FetchErr::Other,
        })
}
