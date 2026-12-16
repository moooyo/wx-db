//! Polite, allowlisted offline HTTP fetcher for observed official-account articles.
use std::{
    collections::{BTreeMap, HashSet},
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures_util::stream::{self, StreamExt};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
    Client,
};
use serde::Serialize;
use url::{Host, Url};

use crate::{
    article::{self, Document, DocumentKind},
    db::{ArchiveDb, ArchivePaths, ArticleInput, IngestRecord},
    objects, search,
};

const MAX_HTML_BYTES: usize = article::MAX_INPUT_BYTES;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const IMAGE_FETCH_CONCURRENCY: usize = 5;

const DEFAULT_ALLOWED_HOSTS: &[&str] = &["mp.weixin.qq.com", "mmbiz.qpic.cn", "mmbiz.qlogo.cn"];

#[derive(Debug, Clone)]
pub struct FetchPolicy {
    pub allowed_hosts: Vec<String>,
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
            allow_private_ips: false,
            min_delay_ms: 2_000,
            max_delay_ms: 5_000,
            page_timeout: Duration::from_secs(30),
            image_timeout: Duration::from_secs(20),
        }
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
    assets_json: Option<String>,
}

struct FetchBatchOutcome {
    report: FetchReport,
    batch_records: Vec<IngestRecord>,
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

fn query_pending_rows(db: &ArchiveDb, limit: usize) -> Result<Vec<PendingRow>> {
    let now_ms = crate::db::now_ms();
    let mut stmt = db.conn().prepare(
        "SELECT a.id, COALESCE(fs.attempts, 0), a.canonical_key, a.publisher_id,
                a.publisher_name, a.canonical_url, a.capture_state, a.html_sha256,
                a.assets_json
         FROM articles a
         LEFT JOIN article_fetch_state fs ON fs.article_id = a.id
         WHERE a.capture_state IN ('pending', 'partial', 'failed', 'blocked')
           AND (
             a.capture_state = 'pending'
             OR (
               COALESCE(fs.attempts, 0) < ?1
               AND COALESCE(fs.next_retry_ms, 0) <= ?2
             )
           )
         ORDER BY CASE a.capture_state
                    WHEN 'pending' THEN 0
                    WHEN 'partial' THEN 1
                    WHEN 'failed'  THEN 2
                    ELSE 3
                  END ASC,
                  COALESCE(fs.attempts, 0) ASC,
                  a.updated_ms ASC
         LIMIT ?3",
    )?;
    let collected = stmt
        .query_map(
            rusqlite::params![MAX_ARTICLE_FETCH_ATTEMPTS, now_ms, limit as i64],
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
                    assets_json: r.get(8)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(collected)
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
    let (paths, rows) = {
        let ro = ArchiveDb::open_readonly(root)?;
        let paths = ro.paths().clone();
        let rows = query_pending_rows(&ro, limit)?;
        (paths, rows)
    };

    if rows.is_empty() {
        return Ok(FetchReport::default());
    }

    let outcome = execute_fetch_batch(&paths, policy, rows).await?;

    let mut db = ArchiveDb::open(root)?;
    commit_fetch_batch(&mut db, outcome)
}

/// Fetch up to `limit` pending/partial/failed/blocked articles and persist offline HTML + images.
pub async fn fetch_pending(
    db: &mut ArchiveDb,
    policy: &FetchPolicy,
    limit: usize,
) -> Result<FetchReport> {
    let rows = query_pending_rows(db, limit)?;
    if rows.is_empty() {
        return Ok(FetchReport::default());
    }

    let paths = db.paths().clone();
    let outcome = execute_fetch_batch(&paths, policy, rows).await?;
    commit_fetch_batch(db, outcome)
}

async fn execute_fetch_batch(
    paths: &ArchivePaths,
    policy: &FetchPolicy,
    rows: Vec<PendingRow>,
) -> Result<FetchBatchOutcome> {
    let client = build_client(policy)?;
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

        match fetch_one(paths, &tracker, &client, policy, &row).await {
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

    flush_tracker(paths, &tracker).await?;

    Ok(FetchBatchOutcome {
        report,
        batch_records,
        backoff_updates,
        has_searchable_changes,
    })
}

fn commit_fetch_batch(db: &mut ArchiveDb, outcome: FetchBatchOutcome) -> Result<FetchReport> {
    if !outcome.batch_records.is_empty() {
        db.ingest_batch(&outcome.batch_records)?;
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
) -> Result<()> {
    let paths = paths.clone();
    let tracker = Arc::clone(tracker);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut guard = tracker
            .lock()
            .map_err(|_| anyhow!("batch sync tracker mutex poisoned"))?;
        guard.flush(&paths)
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
    client: &Client,
    policy: &FetchPolicy,
    row: &PendingRow,
) -> std::result::Result<(String, IngestRecord), FetchOneError> {
    // If partial and HTML already exists on disk, reuse saved HTML and retry only missing images!
    let (html_bytes, existing_html_sha) = if row.capture_state == "partial" {
        if let Some(sha) = &row.html_sha256 {
            let path = objects::object_path(paths, sha).map_err(|_| FetchOneError::Transient)?;
            match tokio::fs::read(&path).await {
                Ok(bytes) => (bytes, Some(sha.clone())),
                Err(_) => {
                    let bytes = fetch_bounded(
                        client,
                        policy,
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
            }
        } else {
            let bytes = fetch_bounded(
                client,
                policy,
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
    } else {
        let bytes = fetch_bounded(
            client,
            policy,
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
    };

    // Classify HTML BEFORE writing to objects/ so dynamic captcha/error pages never leak orphan blobs.
    let doc = article::extract(&html_bytes).map_err(classify_extract_error)?;
    let mut assets: BTreeMap<String, String> = row
        .assets_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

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
                let mut img_stream = stream::iter(missing_urls)
                    .map(|url| async move {
                        match fetch_bounded(
                            client,
                            policy,
                            &url,
                            MAX_IMAGE_BYTES,
                            policy.image_timeout,
                        )
                        .await
                        {
                            Ok(img_bytes) if is_valid_image(&img_bytes) => {
                                let sha = stage_blob(paths, tracker, img_bytes).await?;
                                Ok::<(String, Option<String>), anyhow::Error>((url, Some(sha)))
                            }
                            _ => Ok((url, None)),
                        }
                    })
                    .buffer_unordered(IMAGE_FETCH_CONCURRENCY);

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
            (st.to_string(), extract_plain_text(&doc), Some(saved_sha))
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

pub fn extract_plain_text(doc: &Document) -> String {
    let mut parts = Vec::new();
    for node in &doc.nodes {
        let t = node.text.trim();
        if !t.is_empty() {
            parts.push(t);
        }
    }
    parts.join("\n")
}

pub fn is_valid_image(bytes: &[u8]) -> bool {
    matches!(
        image::guess_format(bytes),
        Ok(image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::WebP
            | image::ImageFormat::Gif)
    )
}

/// Custom reqwest DNS resolver that rejects any non-public IP at connect time,
/// preventing DNS-rebinding TOCTOU between preflight validation and socket connect.
pub(crate) struct PublicIpResolver;

impl Resolve for PublicIpResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            if addrs.is_empty() {
                return Err(std::io::Error::other(format!(
                    "DNS lookup returned no addresses for {host}"
                ))
                .into());
            }
            for addr in &addrs {
                if is_non_public_ip(addr.ip()) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("refusing non-public IP {} for host {host}", addr.ip()),
                    )
                    .into());
                }
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_client(policy: &FetchPolicy) -> Result<Client> {
    let allowed = policy.allowed_hosts.clone();
    let allow_priv = policy.allow_private_ips;
    let redirect = Policy::custom(move |attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error(anyhow!("too many redirects"));
        }
        if let Err(err) = validate_target_url(attempt.url(), &allowed, allow_priv) {
            return attempt.error(err);
        }
        attempt.follow()
    });
    let mut builder = Client::builder()
        .redirect(redirect)
        .user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
    if !allow_priv {
        builder = builder.dns_resolver(Arc::new(PublicIpResolver));
    }
    builder.build().context("failed to build HTTP client")
}

async fn fetch_bounded(
    client: &Client,
    policy: &FetchPolicy,
    raw_url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> std::result::Result<Vec<u8>, FetchErr> {
    let parsed = Url::parse(raw_url).map_err(|_| FetchErr::Other)?;
    validate_target_url(&parsed, &policy.allowed_hosts, policy.allow_private_ips)
        .map_err(|_| FetchErr::Other)?;

    let mut resp = client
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
    if let Some(cl) = resp.content_length() {
        if cl > max_bytes as u64 {
            return Err(FetchErr::Oversize);
        }
    }

    let initial_cap = resp
        .content_length()
        .map(|cl| (cl as usize).min(max_bytes))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|_| FetchErr::Other)? {
        if out.len() + chunk.len() > max_bytes {
            return Err(FetchErr::Oversize);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Zero-network preflight validation of URL scheme, host allowlist, and literal non-public IPs.
/// Domain DNS resolution and resolved-IP verification happen asynchronously at connect time via
/// [`PublicIpResolver`], avoiding blocking DNS calls on Tokio workers and DNS-rebinding TOCTOU.
fn validate_target_url(url: &Url, allowed_hosts: &[String], allow_private_ips: bool) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "unsupported URL scheme {}",
        url.scheme()
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_ascii_lowercase();
    ensure!(
        allowed_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host)),
        "host {host:?} is not in allowlist"
    );

    if !allow_private_ips {
        match url.host() {
            Some(Host::Ipv4(v4)) if is_non_public_ip(IpAddr::V4(v4)) => {
                bail!("refusing non-public IP {v4} for host {host}");
            }
            Some(Host::Ipv6(v6)) if is_non_public_ip(IpAddr::V6(v6)) => {
                bail!("refusing non-public IP {v6} for host {host}");
            }
            Some(Host::Domain(d))
                if d.eq_ignore_ascii_case("localhost")
                    || d.to_ascii_lowercase().ends_with(".localhost") =>
            {
                bail!("refusing localhost host {host}");
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT / Tailscale 100.64.0.0/10
                || (o[0] == 198 && (o[1] & 0xfe) == 18) // Benchmark 198.18.0.0/15
                || o[0] >= 240 // Reserved / Class E
        }
        IpAddr::V6(v6) => {
            if let Some(mapped_v4) = v6.to_ipv4_mapped() {
                return is_non_public_ip(IpAddr::V4(mapped_v4));
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // Unique local fc00::/7
                || (seg[0] & 0xffc0) == 0xfe80 // Link-local fe80::/10
                || (seg[0] == 0x2001 && seg[1] == 0x0db8) // Documentation 2001:db8::/32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn non_public_ip_blocks_private_cgnat_and_v4_mapped_v6() {
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 1, 2))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(
            100, 127, 255, 254
        ))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))));
        assert!(is_non_public_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "::ffff:10.0.0.5".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "::ffff:100.64.1.2".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(is_non_public_ip(IpAddr::V6(
            "fc00::1".parse::<Ipv6Addr>().unwrap()
        )));
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(!is_non_public_ip(IpAddr::V4(Ipv4Addr::new(100, 128, 0, 1))));
    }

    #[test]
    fn validate_target_url_rejects_literal_private_ips_without_dns() {
        let allowed = vec![
            "mp.weixin.qq.com".to_string(),
            "127.0.0.1".to_string(),
            "[::1]".to_string(),
            "localhost".to_string(),
        ];
        assert!(validate_target_url(
            &Url::parse("https://mp.weixin.qq.com/s/abc").unwrap(),
            &allowed,
            false
        )
        .is_ok());
        assert!(validate_target_url(
            &Url::parse("http://127.0.0.1:8080/s/abc").unwrap(),
            &allowed,
            false
        )
        .is_err());
        assert!(validate_target_url(
            &Url::parse("http://[::1]:8080/s/abc").unwrap(),
            &allowed,
            false
        )
        .is_err());
        assert!(validate_target_url(
            &Url::parse("http://localhost:8080/s/abc").unwrap(),
            &allowed,
            false
        )
        .is_err());
        assert!(validate_target_url(
            &Url::parse("http://127.0.0.1:8080/s/abc").unwrap(),
            &allowed,
            true
        )
        .is_ok());
    }
}
