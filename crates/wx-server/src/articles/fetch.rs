//! Polite, allowlisted offline HTTP fetcher for observed official-account articles.
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use tokio::time::Instant;
use url::Url;

mod network;
pub use network::ArticleRequestGate;
use network::{ArticleHttp, DownloadStats, FetchErr, RequestKind};

use crate::{
    articles::extract::{self, ChallengeEvidence, DocumentKind},
    db::{ArchiveDb, ArchivePaths, ArticleInput, IngestRecord},
    media_http::is_valid_raster_image,
    objects, search,
};

const MAX_HTML_BYTES: usize = extract::MAX_INPUT_BYTES;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const SCHEDULED_CAPTURE_LIMIT: usize = 2;
const SCHEDULED_CAPTURE_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;
const SCHEDULED_CAPTURE_NETWORK_BUDGET: Duration = Duration::from_secs(50);
const SCHEDULED_REFILL_NETWORK_BUDGET: Duration = Duration::from_secs(4 * 60);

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
    pub request_gate: Arc<ArticleRequestGate>,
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
            request_gate: Arc::default(),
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
    pub rate_limited: usize,
    pub budget_exhausted: bool,
    pub source_paused: bool,
    pub downloaded_bytes: u64,
    pub elapsed_ms: u64,
}

#[cfg(test)]
#[test]
fn extended_hosts_are_allowed_only_for_article_images() {
    use crate::net_guard;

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

struct BackoffUpdate {
    state: String,
    attempts: i64,
    last_error: Option<String>,
}

struct FetchBatchOutcome {
    report: FetchReport,
    batch_records: Vec<IngestRecord>,
    synced_objects: objects::ConfirmedObjects,
    /// `(article_id, Some(update))` to backoff, or `None` to clear.
    backoff_updates: Vec<(i64, Option<BackoffUpdate>)>,
    has_searchable_changes: bool,
}

struct FetchOneResult {
    state: String,
    record: IngestRecord,
    pause_source: bool,
    permanent_failure: bool,
    failure_reason: Option<String>,
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let trimmed = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let start = trimmed
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(trimmed.len());
    let head = &trimmed[start..trimmed.len().min(start + 512)];
    if head.len() >= 4 && head[..4].eq_ignore_ascii_case(b"<svg") {
        return true;
    }
    if head.len() >= 5 && head[..5].eq_ignore_ascii_case(b"<?xml") {
        return head.windows(4).any(|w| w.eq_ignore_ascii_case(b"<svg"));
    }
    false
}

pub(crate) fn strip_url_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

pub(crate) fn is_unsigned_long_wechat_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    parsed
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case("mp.weixin.qq.com"))
        && parsed.path() == "/s"
        && parsed.query().is_some()
        && !parsed
            .query_pairs()
            .any(|(k, v)| k == "chksm" && !v.is_empty())
}

enum FetchOneError {
    Transient,
    Permanent,
    Budget,
    Paused,
}

impl From<FetchErr> for FetchOneError {
    fn from(error: FetchErr) -> Self {
        match error {
            FetchErr::Oversize => Self::Permanent,
            FetchErr::Other => Self::Transient,
            FetchErr::Budget => Self::Budget,
            FetchErr::Paused => Self::Paused,
        }
    }
}

#[derive(Clone, Copy)]
pub enum FetchSelection {
    Pending,
    ScheduledCapture,
    RefillNext,
    RefillArticle(i64),
    SingleArticle(i64),
}

impl FetchSelection {
    fn archived_only(self) -> bool {
        matches!(self, Self::RefillNext | Self::RefillArticle(_))
    }
}

fn query_pending_rows(
    db: &ArchiveDb,
    limit: usize,
    selection: FetchSelection,
) -> Result<Vec<PendingRow>> {
    const COLUMNS: &str = "a.id, COALESCE(fs.attempts, 0), a.canonical_key, a.publisher_id,
        a.publisher_name, a.canonical_url, a.capture_state, a.html_sha256";
    let now = crate::db::now_ms();
    let select = |clause: &str, binds: Vec<i64>| {
        (
            format!(
                "SELECT {COLUMNS}
                 FROM articles a LEFT JOIN article_fetch_state fs ON fs.article_id = a.id {clause}"
            ),
            binds,
        )
    };
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<PendingRow> {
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
    };
    let mut collected = if matches!(selection, FetchSelection::ScheduledCapture) {
        let cap = limit.min(SCHEDULED_CAPTURE_LIMIT);
        if cap == 0 {
            return Ok(Vec::new());
        }
        // Capture recent articles (last 30 days) newest-first using partial index
        // `idx_articles_capture_pub` (`(capture_state, published_ts DESC, id DESC) WHERE published_ts IS NOT NULL`):
        // prioritize fresh `pending` rows first, then fill any remaining budget with due `failed`/`blocked` retries.
        // Always skip unsigned long `/s?...` WeChat URLs lacking `chksm=`.
        const UNSIGNED_WECHAT_GUARD: &str =
            "NOT (a.canonical_url LIKE '%://mp.weixin.qq.com/s?%' AND a.canonical_url NOT LIKE '%chksm=%')";
        let now_secs = now / 1000;
        let min_pub = now_secs - SCHEDULED_CAPTURE_MAX_AGE_SECS;
        let (pending_sql, pending_binds) = select(
            &format!(
                "WHERE a.capture_state = 'pending'
                   AND a.published_ts IS NOT NULL
                   AND a.published_ts BETWEEN ?1 AND ?2
                   AND {UNSIGNED_WECHAT_GUARD}
                 ORDER BY a.published_ts DESC, a.id DESC
                 LIMIT ?3"
            ),
            vec![min_pub, now_secs, cap as i64],
        );
        let mut rows = db
            .conn()
            .prepare(&pending_sql)?
            .query_map(rusqlite::params_from_iter(pending_binds), map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.len() < cap {
            let rem = (cap - rows.len()) as i64;
            let (retry_sql, retry_binds) = select(
                &format!(
                    "WHERE a.capture_state IN ('failed', 'blocked')
                       AND a.published_ts IS NOT NULL
                       AND a.published_ts BETWEEN ?1 AND ?2
                       AND {UNSIGNED_WECHAT_GUARD}
                       AND COALESCE(fs.attempts, 0) < ?3
                       AND COALESCE(fs.next_retry_ms, 0) <= ?4
                     ORDER BY a.published_ts DESC, a.id DESC
                     LIMIT ?5"
                ),
                vec![min_pub, now_secs, MAX_ARTICLE_FETCH_ATTEMPTS, now, rem],
            );
            let retries = db
                .conn()
                .prepare(&retry_sql)?
                .query_map(rusqlite::params_from_iter(retry_binds), map_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows.extend(retries);
        }
        rows
    } else {
        let (sql, binds) = match selection {
            FetchSelection::ScheduledCapture => unreachable!(),
            FetchSelection::Pending => select(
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
            FetchSelection::RefillNext => select(
                "WHERE a.capture_state = 'partial' AND a.html_sha256 IS NOT NULL
                   AND COALESCE(fs.attempts, 0) < ?1 AND COALESCE(fs.next_retry_ms, 0) <= ?2
                 ORDER BY a.updated_ms, a.id LIMIT 1",
                vec![MAX_ARTICLE_FETCH_ATTEMPTS, now],
            ),
            FetchSelection::RefillArticle(id) => select(
                "WHERE a.id = ?1 AND a.capture_state = 'partial' AND a.html_sha256 IS NOT NULL",
                vec![id],
            ),
            FetchSelection::SingleArticle(id) => select(
                "WHERE a.id = ?1 AND a.capture_state != 'complete'",
                vec![id],
            ),
        };
        let mut stmt = db.conn().prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), map_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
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
    fetch_pending_with_commit_with_progress(root, policy, limit, selection, commit, |_, _| {}).await
}

/// Three-phase article fetcher with incremental `(done, total)` progress reporting.
pub async fn fetch_pending_with_commit_with_progress<F, Fut, P>(
    root: &Path,
    policy: &FetchPolicy,
    limit: usize,
    selection: FetchSelection,
    commit: F,
    on_progress: P,
) -> Result<FetchReport>
where
    F: FnOnce(Box<dyn FnOnce(&mut ArchiveDb) -> Result<FetchReport> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<FetchReport>>,
    P: FnMut(u64, u64),
{
    let root_ro = root.to_path_buf();
    let (paths, rows) = tokio::task::spawn_blocking(move || -> Result<_> {
        let ro = ArchiveDb::open_readonly(&root_ro)?;
        let paths = ro.paths().clone();
        let rows = query_pending_rows(&ro, limit, selection)?;
        if matches!(selection, FetchSelection::RefillArticle(_)) && rows.is_empty() {
            anyhow::bail!("target article has no partial capture with archived HTML");
        }
        if matches!(selection, FetchSelection::SingleArticle(_)) && rows.is_empty() {
            anyhow::bail!("target article not found or already complete");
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
    let outcome = execute_fetch_batch(&paths, policy, rows, selection, on_progress).await?;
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
    let outcome =
        execute_fetch_batch(&paths, policy, rows, FetchSelection::Pending, |_, _| {}).await?;
    commit_fetch_batch(db, outcome)
}

async fn execute_fetch_batch<P: FnMut(u64, u64)>(
    paths: &ArchivePaths,
    policy: &FetchPolicy,
    rows: Vec<PendingRow>,
    selection: FetchSelection,
    mut on_progress: P,
) -> Result<FetchBatchOutcome> {
    let started = Instant::now();
    let deadline = match selection {
        FetchSelection::ScheduledCapture => Some(started + SCHEDULED_CAPTURE_NETWORK_BUDGET),
        FetchSelection::RefillNext => Some(started + SCHEDULED_REFILL_NETWORK_BUDGET),
        _ => None,
    };
    let http = ArticleHttp::new(policy, deadline)?;
    let tracker = Arc::new(Mutex::new(objects::BatchSyncTracker::new()));
    let mut report = FetchReport::default();
    let mut downloads = DownloadStats::default();
    let total_articles = rows.len() as u64;
    let mut completed_articles = 0u64;
    if !selection.archived_only() {
        on_progress(0, total_articles);
    }
    let mut batch_records: Vec<IngestRecord> = Vec::with_capacity(rows.len());
    let mut backoff_updates: Vec<(i64, Option<BackoffUpdate>)> = Vec::with_capacity(rows.len());
    let mut has_searchable_changes = false;
    let mut fetched_html_any = false;
    let mut source_paused = false;

    for row in rows {
        if http.budget_exhausted() {
            downloads.budget_exhausted = true;
            break;
        }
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

        if matches!(selection, FetchSelection::Pending) && !has_local_html {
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

        let image_progress = selection.archived_only().then_some(&mut on_progress);
        match fetch_one(
            paths,
            &tracker,
            &http,
            policy,
            &row,
            selection,
            &mut downloads,
            image_progress,
        )
        .await
        {
            Ok(FetchOneResult {
                state,
                record,
                pause_source,
                permanent_failure,
                failure_reason,
            }) => {
                source_paused |= pause_source;
                if state == "partial"
                    && row.capture_state == "partial"
                    && (downloads.budget_exhausted || downloads.paused)
                    && matches!(&record, IngestRecord::Article(article) if article.assets == row.assets)
                {
                    break;
                }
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
                        if !downloads.budget_exhausted && !downloads.paused {
                            backoff_updates.push((
                                row.id,
                                Some(BackoffUpdate {
                                    state,
                                    attempts: row.attempts + 1,
                                    last_error: Some("partial_images".into()),
                                }),
                            ));
                        }
                    }
                    "blocked" => {
                        report.blocked += 1;
                        backoff_updates.push((
                            row.id,
                            Some(BackoffUpdate {
                                state,
                                attempts: row.attempts + 1,
                                last_error: failure_reason,
                            }),
                        ));
                    }
                    _ => {
                        report.failed += 1;
                        let next_attempts = if permanent_failure {
                            MAX_ARTICLE_FETCH_ATTEMPTS
                        } else {
                            row.attempts + 1
                        };
                        backoff_updates.push((
                            row.id,
                            Some(BackoffUpdate {
                                state,
                                attempts: next_attempts,
                                last_error: failure_reason,
                            }),
                        ));
                    }
                }
                batch_records.push(record);
                if !selection.archived_only() {
                    completed_articles += 1;
                    on_progress(completed_articles, total_articles);
                }
                if pause_source || downloads.budget_exhausted || downloads.paused {
                    break;
                }
            }
            Err(FetchOneError::Budget | FetchOneError::Paused) => break,
            Err(_) if matches!(selection, FetchSelection::RefillArticle(_)) => {
                anyhow::bail!("could not refill images from the archived article");
            }
            Err(err) if matches!(selection, FetchSelection::RefillNext) => {
                // Leave the archived article intact. Back off so a broken original cannot
                // monopolize the small scheduled queue.
                let (attempts, reason) = match err {
                    FetchOneError::Permanent => (MAX_ARTICLE_FETCH_ATTEMPTS, "oversize_html"),
                    FetchOneError::Transient => (row.attempts + 1, "fetch_error"),
                    FetchOneError::Budget | FetchOneError::Paused => unreachable!("handled above"),
                };
                backoff_updates.push((
                    row.id,
                    Some(BackoffUpdate {
                        state: "partial".into(),
                        attempts,
                        last_error: Some(reason.into()),
                    }),
                ));
                report.failed += 1;
            }
            Err(err) => {
                let (next_attempts, reason) = match err {
                    FetchOneError::Permanent => (MAX_ARTICLE_FETCH_ATTEMPTS, "oversize_html"),
                    FetchOneError::Transient => (row.attempts + 1, "fetch_error"),
                    FetchOneError::Budget | FetchOneError::Paused => unreachable!("handled above"),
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
                backoff_updates.push((
                    row.id,
                    Some(BackoffUpdate {
                        state: "failed".into(),
                        attempts: next_attempts,
                        last_error: Some(reason.into()),
                    }),
                ));
                report.failed += 1;
                if !selection.archived_only() {
                    completed_articles += 1;
                    on_progress(completed_articles, total_articles);
                }
            }
        }
    }

    let synced_objects = flush_tracker(paths, &tracker).await?;
    report.rate_limited = downloads.rate_limited;
    report.budget_exhausted = downloads.budget_exhausted;
    report.source_paused = downloads.paused || source_paused;
    report.downloaded_bytes = downloads.bytes;
    report.elapsed_ms = started.elapsed().as_millis() as u64;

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
                "INSERT INTO article_fetch_state (article_id, attempts, next_retry_ms, last_error)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(article_id) DO UPDATE SET
                   attempts = excluded.attempts,
                   next_retry_ms = excluded.next_retry_ms,
                   last_error = excluded.last_error",
            )?;
            let mut delete_stmt =
                conn.prepare("DELETE FROM article_fetch_state WHERE article_id = ?1")?;
            for (art_id, next_state) in outcome.backoff_updates {
                if let Some(upd) = next_state {
                    let retry_at = done_ms.saturating_add(next_backoff_ms(&upd.state, upd.attempts));
                    upsert_stmt.execute(rusqlite::params![
                        art_id,
                        upd.attempts,
                        retry_at,
                        upd.last_error
                    ])?;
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

async fn stage_image_blob(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
    bytes: Vec<u8>,
) -> Result<String> {
    let paths = paths.clone();
    let tracker = Arc::clone(tracker);
    tokio::task::spawn_blocking(move || -> Result<String> {
        let optimized = super::compress::optimize_lossless_image(bytes);
        let mut guard = tracker
            .lock()
            .map_err(|_| anyhow!("batch sync tracker mutex poisoned"))?;
        let (sha, _) = guard.put_bytes_staged(&paths, &optimized)?;
        Ok(sha)
    })
    .await
    .context("blob stage task panicked")?
}

async fn stage_html_blob(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
    html_bytes: Vec<u8>,
) -> Result<String> {
    let paths = paths.clone();
    let tracker = Arc::clone(tracker);
    tokio::task::spawn_blocking(move || -> Result<String> {
        let compressed = super::encode_archived_html(&html_bytes)?;
        let mut guard = tracker
            .lock()
            .map_err(|_| anyhow!("batch sync tracker mutex poisoned"))?;
        let (sha, _) = guard.put_bytes_staged(&paths, &compressed)?;
        Ok(sha)
    })
    .await
    .context("html blob stage task panicked")?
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

async fn fetch_one<P: FnMut(u64, u64)>(
    paths: &ArchivePaths,
    tracker: &Arc<Mutex<objects::BatchSyncTracker>>,
    http: &ArticleHttp<'_>,
    policy: &FetchPolicy,
    row: &PendingRow,
    selection: FetchSelection,
    downloads: &mut DownloadStats,
    mut on_image_progress: Option<&mut P>,
) -> std::result::Result<FetchOneResult, FetchOneError> {
    let archived_only = selection.archived_only();
    // If partial and HTML already exists on disk, reuse saved HTML and retry only missing images!
    let cached_html = if row.capture_state == "partial" {
        if let Some(sha) = &row.html_sha256 {
            let path = objects::object_path(paths, sha).map_err(|_| FetchOneError::Transient)?;
            match tokio::fs::metadata(&path).await {
                Ok(meta) => {
                    if meta.len() > MAX_HTML_BYTES as u64 {
                        return Err(FetchOneError::Permanent);
                    }
                    use tokio::io::AsyncReadExt as _;
                    let file = tokio::fs::File::open(&path)
                        .await
                        .map_err(|_| FetchOneError::Transient)?;
                    let mut bytes = Vec::with_capacity(meta.len() as usize);
                    file.take((MAX_HTML_BYTES as u64).saturating_add(1))
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(|_| FetchOneError::Transient)?;
                    if bytes.len() > MAX_HTML_BYTES {
                        return Err(FetchOneError::Permanent);
                    }
                    Some((bytes, Some(sha.clone())))
                }
                Err(_) => None,
            }
        } else {
            None
        }
    } else {
        None
    };
    let (html_bytes, existing_html_sha, page_host, doc) = match cached_html {
        Some((raw, sha)) => {
            // Offload zstd decompression, MHTML parsing, and HTML5 DOM extraction from Tokio workers.
            let (html, doc) = tokio::task::spawn_blocking(move || {
                let decoded =
                    super::decode_archived_html(raw).map_err(|_| FetchOneError::Permanent)?;
                let html = super::mhtml::parse_html_only(&decoded).unwrap_or(decoded);
                let doc = extract::extract(&html).map_err(classify_extract_error)?;
                Ok::<_, FetchOneError>((html, doc))
            })
            .await
            .map_err(|_| FetchOneError::Transient)??;
            (html, sha, None, doc)
        }
        None if archived_only => return Err(FetchOneError::Permanent),
        None => {
            let page = http
                .fetch(
                    RequestKind::Page,
                    &row.canonical_url,
                    MAX_HTML_BYTES,
                    policy.page_timeout,
                    downloads,
                )
                .await?;
            // Classify HTML BEFORE writing to objects/ so dynamic captcha/error pages never leak
            // orphan blobs, offloading up to 16 MiB HTML5 DOM parsing off Tokio workers.
            let page_bytes = page.bytes;
            let (html, doc_res) = tokio::task::spawn_blocking(move || {
                let doc = extract::extract(&page_bytes).map_err(classify_extract_error);
                (page_bytes, doc)
            })
            .await
            .map_err(|_| FetchOneError::Transient)?;
            (html, None, Some(page.host), doc_res?)
        }
    };
    if archived_only
        && !matches!(
            doc.kind,
            DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery
        )
    {
        return Err(FetchOneError::Permanent);
    }
    let mut pause_source = false;
    if let Some(host) = page_host.as_deref() {
        if let Some(evidence) = doc.challenge_evidence {
            if is_unsigned_long_wechat_url(&row.canonical_url) {
                eprintln!(
                    "[article-classify] result=blocked evidence={} scope=unsigned_url response_bytes={}",
                    evidence.label(),
                    html_bytes.len(),
                );
            } else if evidence == ChallengeEvidence::VerificationScript {
                let sustained = policy.request_gate.note_verify_script_challenge(host);
                let scope = if sustained { "sustained" } else { "intermittent" };
                eprintln!(
                    "[article-classify] result=blocked evidence={} scope={scope} response_bytes={}",
                    evidence.label(),
                    html_bytes.len(),
                );
                pause_source = true;
            } else {
                eprintln!(
                    "[article-classify] result=blocked evidence={} response_bytes={}",
                    evidence.label(),
                    html_bytes.len(),
                );
                policy.request_gate.pause_challenge(host);
                pause_source = true;
            }
        } else {
            policy.request_gate.clear_verify_script_streak(host);
            if matches!(
                doc.kind,
                DocumentKind::UnsupportedTemplate
                    | DocumentKind::Unrelated
                    | DocumentKind::PaywallPreview
            ) {
                let keyword_only = std::str::from_utf8(&html_bytes).is_ok_and(|html| {
                    html.contains("wappoc_appmsgcaptcha") || html.contains("环境异常")
                });
                let evidence = if keyword_only {
                    "keyword_only"
                } else {
                    "no_verification_evidence"
                };
                eprintln!(
                    "[article-classify] result=failed document_kind={:?} evidence={evidence} response_bytes={}",
                    doc.kind,
                    html_bytes.len(),
                );
            }
        }
    }
    let permanent_failure = matches!(
        doc.kind,
        DocumentKind::UnsupportedTemplate | DocumentKind::PaywallPreview
    );
    let mut assets = row.assets.clone();

    let (capture_state, body_text, html_sha) = match doc.kind {
        DocumentKind::Challenge => ("blocked".to_string(), String::new(), row.html_sha256.clone()),
        DocumentKind::Notice => ("deleted".to_string(), String::new(), row.html_sha256.clone()),
        DocumentKind::PaywallPreview
        | DocumentKind::UnsupportedTemplate
        | DocumentKind::Unrelated => ("failed".to_string(), String::new(), row.html_sha256.clone()),
        DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery => {
            let saved_sha = match existing_html_sha {
                Some(s) => s,
                None => stage_html_blob(paths, tracker, html_bytes)
                    .await
                    .map_err(|_| FetchOneError::Transient)?,
            };

            // Deduplicate image URLs by fragment-stripped base URL so WeChat's `#imgIndex=N`
            // suffixes on repeated icons only trigger one HTTP request and reuse the blob hash
            // across every matching slot. Skip decorative SVG URLs (mmbiz_svg / mmecoa_svg).
            let mut base_to_sha: HashMap<String, String> = HashMap::new();
            for (saved_url, sha) in &assets {
                base_to_sha
                    .entry(strip_url_fragment(saved_url).to_string())
                    .or_insert_with(|| sha.clone());
            }
            let mut group_idx: HashMap<String, usize> = HashMap::new();
            let mut missing_groups: Vec<(String, Vec<String>)> = Vec::new();
            for img in &doc.images {
                let Some(url) = img.url.as_deref() else {
                    continue;
                };
                if extract::is_svg_image_url(url) || assets.contains_key(url) {
                    continue;
                }
                let base = strip_url_fragment(url);
                if let Some(sha) = base_to_sha.get(base) {
                    assets.insert(url.to_string(), sha.clone());
                    continue;
                }
                if let Some(&idx) = group_idx.get(base) {
                    let raw_urls = &mut missing_groups[idx].1;
                    if !raw_urls.iter().any(|u| u == url) {
                        raw_urls.push(url.to_string());
                    }
                } else {
                    let idx = missing_groups.len();
                    group_idx.insert(base.to_string(), idx);
                    missing_groups.push((base.to_string(), vec![url.to_string()]));
                }
            }

            let total_imgs = missing_groups.len() as u64;
            if let Some(cb) = on_image_progress.as_deref_mut() {
                cb(0, total_imgs);
            }
            let mut missing_any = false;
            for (idx, (base_url, raw_urls)) in missing_groups.into_iter().enumerate() {
                match http
                    .fetch(
                        RequestKind::Image,
                        &base_url,
                        MAX_IMAGE_BYTES,
                        policy.image_timeout,
                        downloads,
                    )
                    .await
                {
                    Ok(image) if is_valid_raster_image(&image.bytes) => {
                        let sha = stage_image_blob(paths, tracker, image.bytes)
                            .await
                            .map_err(|_| FetchOneError::Transient)?;
                        for raw_url in raw_urls {
                            assets.insert(raw_url, sha.clone());
                        }
                    }
                    Ok(image) if looks_like_svg(&image.bytes) => {
                        // Never store or serve raw SVG from `/blob/`; skip decorative SVG responses
                        // without trapping the article in an infinite partial refill loop.
                    }
                    Err(FetchErr::Budget | FetchErr::Paused) => {
                        missing_any = true;
                        break;
                    }
                    _ => missing_any = true,
                }
                if let Some(cb) = on_image_progress.as_deref_mut() {
                    cb((idx + 1) as u64, total_imgs);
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

    let failure_reason = if doc.challenge_evidence.is_some()
        && is_unsigned_long_wechat_url(&row.canonical_url)
    {
        Some("unsigned_url".into())
    } else {
        doc.failure_reason.clone()
    };

    Ok(FetchOneResult {
        state: capture_state,
        record,
        pause_source,
        permanent_failure,
        failure_reason,
    })
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn scheduled_capture_prioritizes_recent_pending_then_due_retries() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "test")?;
        let now_ms = crate::db::now_ms();
        let now = now_ms / 1000;
        let within_30d = Some(now - 20 * 24 * 60 * 60);
        let older_than_30d = Some(now - 31 * 24 * 60 * 60);
        let future = Some(now + 600);
        let insert = |id: i64, updated_ms: i64, published_ts: Option<i64>, state: &str| {
            db.conn().execute(
                "INSERT INTO articles (id, canonical_key, publisher_id, canonical_url,
                                        published_ts, capture_state, updated_ms)
                 VALUES (?1, 'test:' || ?1, 'publisher', 'https://example.test/article', ?2, ?3, ?4)",
                rusqlite::params![id, published_ts, state, updated_ms],
            )
        };
        let set_fetch_state = |id: i64, attempts: i64, next_retry_ms: i64| {
            db.conn().execute(
                "INSERT INTO article_fetch_state (article_id, attempts, next_retry_ms)
                 VALUES (?1, ?2, ?3)",
                rusqlite::params![id, attempts, next_retry_ms],
            )
        };
        for id in 1..=5 {
            insert(id, id, older_than_30d, "pending")?;
        }
        insert(13, 0, Some(now - 60), "pending")?;
        insert(14, 14, Some(now - 30), "pending")?;
        insert(15, 15, within_30d, "pending")?;
        insert(16, 16, future, "pending")?;
        insert(17, 17, None, "pending")?;
        insert(18, -1, Some(now - 10), "partial")?;
        // Due retryable failed & blocked rows within 30d.
        insert(19, -1, Some(now - 10), "failed")?;
        set_fetch_state(19, 1, now_ms - 1_000)?;
        insert(20, -1, Some(now - 20), "blocked")?;
        set_fetch_state(20, 1, now_ms - 1_000)?;
        // Backed-off (future next_retry_ms) and exhausted (attempts >= max) rows must be skipped.
        insert(21, -1, Some(now - 5), "failed")?;
        set_fetch_state(21, 1, now_ms + 3_600_000)?;
        insert(22, -1, Some(now - 5), "failed")?;
        set_fetch_state(22, MAX_ARTICLE_FETCH_ATTEMPTS, now_ms - 1_000)?;
        // Older (>30d) failed row must also be skipped.
        insert(23, -1, older_than_30d, "failed")?;
        set_fetch_state(23, 1, now_ms - 1_000)?;

        let ids = |limit| -> Result<Vec<i64>> {
            Ok(
                query_pending_rows(&db, limit, FetchSelection::ScheduledCapture)?
                    .into_iter()
                    .map(|row| row.id)
                    .collect(),
            )
        };
        // Fresh pending rows always precede retries (newest first, capped at 2).
        assert_eq!(ids(100)?, vec![14, 13]);
        assert_eq!(ids(1)?, vec![14]);
        assert!(ids(0)?.is_empty());

        db.conn().execute(
            "UPDATE articles SET capture_state = 'complete' WHERE id IN (13, 14)",
            [],
        )?;
        // Remaining pending row (15) still beats newer due failed row (19).
        assert_eq!(ids(100)?, vec![15, 19]);

        db.conn()
            .execute("UPDATE articles SET capture_state = 'complete' WHERE id = 15", [])?;
        // Once pending is drained, due 30d failed/blocked rows are retried newest-first.
        assert_eq!(ids(100)?, vec![19, 20]);

        db.conn().execute(
            "UPDATE articles SET capture_state = 'complete' WHERE id IN (19, 20)",
            [],
        )?;
        // Older (>30d), future, undated, partial, backed-off, and exhausted rows are excluded.
        assert!(ids(100)?.is_empty());
        Ok(())
    }

    #[test]
    fn looks_like_svg_detects_xml_and_plain_svg_payloads() {
        assert!(looks_like_svg(b"  <svg xmlns=\"http://www.w3.org/2000/svg\"></svg>"));
        assert!(looks_like_svg(
            b"\xEF\xBB\xBF<?xml version=\"1.0\"?><svg viewBox=\"0 0 10 10\"/>"
        ));
        assert!(!looks_like_svg(b"\x89PNG\r\n\x1a\n"));
        assert!(!looks_like_svg(b"<html><body>not svg</body></html>"));
    }

    #[test]
    fn verify_script_challenge_escalates_only_on_consecutive_hits() {
        let gate = ArticleRequestGate::default();
        assert!(!gate.note_verify_script_challenge("mp.weixin.qq.com"));
        // A clean page fetch resets the streak.
        gate.clear_verify_script_streak("mp.weixin.qq.com");
        assert!(!gate.note_verify_script_challenge("mp.weixin.qq.com"));
        // Second consecutive hit escalates to sustained 24-hour pause.
        assert!(gate.note_verify_script_challenge("mp.weixin.qq.com"));
    }

    #[test]
    fn queue_article_refetch_clears_fetch_state_and_single_article_selects_older_rows() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "test")?;
        let now_ms = crate::db::now_ms();
        let old_pub = (now_ms / 1000) - 90 * 24 * 60 * 60;
        db.conn().execute(
            "INSERT INTO articles (id, canonical_key, publisher_id, canonical_url,
                                    published_ts, capture_state, updated_ms)
             VALUES (42, 'test:42', 'pub', 'https://mp.weixin.qq.com/s/old-slug', ?1, 'failed', ?2)",
            rusqlite::params![old_pub, now_ms],
        )?;
        db.conn().execute(
            "INSERT INTO article_fetch_state (article_id, attempts, next_retry_ms)
             VALUES (42, 6, ?1)",
            [now_ms + 86_400_000],
        )?;

        assert!(db.queue_article_refetch(42)?);
        let state: String = db
            .conn()
            .query_row("SELECT capture_state FROM articles WHERE id = 42", [], |r| {
                r.get(0)
            })?;
        assert_eq!(state, "pending");
        let fs_cnt: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM article_fetch_state WHERE article_id = 42",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(fs_cnt, 0);

        // ScheduledCapture still ignores >30d articles, while SingleArticle selects it directly.
        assert!(query_pending_rows(&db, 10, FetchSelection::ScheduledCapture)?.is_empty());
        let rows = query_pending_rows(&db, 1, FetchSelection::SingleArticle(42))?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 42);
        assert_eq!(rows[0].attempts, 0);
        Ok(())
    }

    #[test]
    fn unsigned_long_wechat_urls_are_detected_and_skipped_by_scheduled_capture() -> Result<()> {
        assert!(is_unsigned_long_wechat_url(
            "https://mp.weixin.qq.com/s?__biz=MzA=&mid=1&idx=1&sn=abc"
        ));
        assert!(is_unsigned_long_wechat_url(
            "https://mp.weixin.qq.com/s?__biz=MzA=&mid=1&idx=1&sn=abc&chksm="
        ));
        assert!(!is_unsigned_long_wechat_url(
            "https://mp.weixin.qq.com/s?__biz=MzA=&mid=1&idx=1&sn=abc&chksm=deadbeef"
        ));
        assert!(!is_unsigned_long_wechat_url(
            "https://mp.weixin.qq.com/s/sqh-HPM7CxxvelNpWviY9g"
        ));
        assert!(!is_unsigned_long_wechat_url(
            "https://example.test/s?__biz=MzA=&mid=1"
        ));

        let tmp = tempfile::tempdir()?;
        let db = ArchiveDb::init(tmp.path(), "test")?;
        let now = crate::db::now_ms() / 1000;
        let insert = |id: i64, url: &str, published_ts: i64| {
            db.conn().execute(
                "INSERT INTO articles (id, canonical_key, publisher_id, canonical_url,
                                        published_ts, capture_state, updated_ms)
                 VALUES (?1, 'test:' || ?1, 'publisher', ?2, ?3, 'pending', ?1)",
                rusqlite::params![id, url, published_ts],
            )
        };
        insert(
            1,
            "https://mp.weixin.qq.com/s?__biz=MzA=&mid=1&idx=1&sn=unsigned",
            now - 10,
        )?;
        insert(
            2,
            "https://mp.weixin.qq.com/s?__biz=MzA=&mid=2&idx=1&sn=signed&chksm=abc123",
            now - 20,
        )?;
        insert(
            3,
            "https://mp.weixin.qq.com/s/sqh-HPM7CxxvelNpWviY9g",
            now - 8 * 24 * 60 * 60,
        )?;
        let ids: Vec<i64> = query_pending_rows(&db, 10, FetchSelection::ScheduledCapture)?
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec![2, 3]);
        Ok(())
    }
}
