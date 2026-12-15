//! Polite, allowlisted offline HTTP fetcher for observed official-account articles.
use std::{
    collections::BTreeMap,
    fs,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
    Client,
};
use serde::Serialize;
use url::Url;

use crate::{
    article::{self, Document, DocumentKind},
    db::{ArchiveDb, ArticleInput, IngestRecord},
    objects, search,
};

const MAX_HTML_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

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

struct PendingRow {
    canonical_key: String,
    publisher_id: String,
    publisher_name: Option<String>,
    canonical_url: String,
    capture_state: String,
    html_sha256: Option<String>,
    assets_json: Option<String>,
}

/// Fetch up to `limit` pending/partial/failed/blocked articles and persist offline HTML + images.
pub async fn fetch_pending(
    db: &mut ArchiveDb,
    policy: &FetchPolicy,
    limit: usize,
) -> Result<FetchReport> {
    let rows: Vec<PendingRow> = {
        let mut stmt = db.conn().prepare(
            "SELECT canonical_key, publisher_id, publisher_name, canonical_url,
                    capture_state, html_sha256, assets_json
             FROM articles
             WHERE capture_state IN ('pending', 'partial', 'failed', 'blocked')
             ORDER BY CASE capture_state
                        WHEN 'pending' THEN 0
                        WHEN 'partial' THEN 1
                        WHEN 'failed'  THEN 2
                        ELSE 3
                      END ASC,
                      updated_ms ASC
             LIMIT ?1",
        )?;
        let collected = stmt
            .query_map([limit as i64], |r| {
                Ok(PendingRow {
                    canonical_key: r.get(0)?,
                    publisher_id: r.get(1)?,
                    publisher_name: r.get(2)?,
                    canonical_url: r.get(3)?,
                    capture_state: r.get(4)?,
                    html_sha256: r.get(5)?,
                    assets_json: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        collected
    };

    let client = build_client(policy)?;
    let mut report = FetchReport::default();

    for (idx, row) in rows.into_iter().enumerate() {
        if idx > 0 && policy.max_delay_ms > 0 {
            let span = policy.max_delay_ms.saturating_sub(policy.min_delay_ms);
            let jitter = if span > 0 {
                (crate::db::now_ms().unsigned_abs()) % (span + 1)
            } else {
                0
            };
            tokio::time::sleep(Duration::from_millis(policy.min_delay_ms + jitter)).await;
        }
        report.attempted += 1;

        let outcome = fetch_one(db, &client, policy, &row).await;
        match outcome {
            Ok(state) => match state.as_str() {
                "complete" => report.completed += 1,
                "partial" => report.partial += 1,
                "blocked" => report.blocked += 1,
                "deleted" => report.deleted += 1,
                _ => report.failed += 1,
            },
            Err(_) => {
                let _ = db.ingest_batch(&[IngestRecord::Article(ArticleInput {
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
                })]);
                report.failed += 1;
            }
        }
    }

    let _ = search::sync_dirty(db)?;
    Ok(report)
}

async fn fetch_one(
    db: &mut ArchiveDb,
    client: &Client,
    policy: &FetchPolicy,
    row: &PendingRow,
) -> Result<String> {
    // If partial and HTML already exists on disk, reuse saved HTML and retry only missing images!
    let (html_bytes, html_sha) = if row.capture_state == "partial" {
        if let Some(sha) = &row.html_sha256 {
            let path = objects::object_path(db.paths(), sha)?;
            if path.exists() {
                (fs::read(&path)?, sha.clone())
            } else {
                let bytes = fetch_bounded(
                    client,
                    policy,
                    &row.canonical_url,
                    MAX_HTML_BYTES,
                    policy.page_timeout,
                )
                .await?;
                let (s, _) = objects::put_bytes(db.paths(), &bytes)?;
                (bytes, s)
            }
        } else {
            let bytes = fetch_bounded(
                client,
                policy,
                &row.canonical_url,
                MAX_HTML_BYTES,
                policy.page_timeout,
            )
            .await?;
            let (s, _) = objects::put_bytes(db.paths(), &bytes)?;
            (bytes, s)
        }
    } else {
        let bytes = fetch_bounded(
            client,
            policy,
            &row.canonical_url,
            MAX_HTML_BYTES,
            policy.page_timeout,
        )
        .await?;
        let (s, _) = objects::put_bytes(db.paths(), &bytes)?;
        (bytes, s)
    };

    let doc = article::extract(&html_bytes)?;
    let mut assets: BTreeMap<String, String> = row
        .assets_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let (capture_state, body_text) = match doc.kind {
        DocumentKind::Challenge => ("blocked".to_string(), String::new()),
        DocumentKind::Notice => ("deleted".to_string(), String::new()),
        DocumentKind::PaywallPreview
        | DocumentKind::UnsupportedTemplate
        | DocumentKind::Unrelated => {
            let html_str = String::from_utf8_lossy(&html_bytes);
            if html_str.contains("wappoc_appmsgcaptcha") || html_str.contains("环境异常") {
                ("blocked".to_string(), String::new())
            } else {
                ("failed".to_string(), String::new())
            }
        }
        DocumentKind::RichText | DocumentKind::ShortText | DocumentKind::Gallery => {
            let mut missing_any = false;
            for img in &doc.images {
                let Some(url) = img.url.as_deref() else {
                    continue;
                };
                if assets.contains_key(url) {
                    continue;
                }
                match fetch_bounded(client, policy, url, MAX_IMAGE_BYTES, policy.image_timeout)
                    .await
                {
                    Ok(img_bytes) if is_valid_image(&img_bytes) => {
                        let (sha, _) = objects::put_bytes(db.paths(), &img_bytes)?;
                        assets.insert(url.to_string(), sha);
                    }
                    _ => {
                        missing_any = true;
                    }
                }
            }
            let st = if missing_any { "partial" } else { "complete" };
            (st.to_string(), extract_plain_text(&doc))
        }
    };

    db.ingest_batch(&[IngestRecord::Article(ArticleInput {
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
        html_sha256: Some(html_sha),
        body_text,
        assets,
        force: false,
        ref_msg_key: None,
        ref_item_index: 0,
    })])?;

    Ok(capture_state)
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
) -> Result<Vec<u8>> {
    let parsed = Url::parse(raw_url).context("invalid URL")?;
    validate_target_url(&parsed, &policy.allowed_hosts, policy.allow_private_ips)?;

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
        .context("HTTP request failed")?;
    ensure!(
        resp.status().is_success(),
        "HTTP status {}",
        resp.status().as_u16()
    );
    if let Some(cl) = resp.content_length() {
        ensure!(
            cl <= max_bytes as u64,
            "response Content-Length {cl} exceeds limit {max_bytes}"
        );
    }

    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        ensure!(
            out.len() + chunk.len() <= max_bytes,
            "response body exceeded {max_bytes} byte cap"
        );
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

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
        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = (host.as_str(), port)
            .to_socket_addrs()
            .with_context(|| format!("DNS lookup failed for {host}"))?;
        for addr in addrs {
            if is_non_public_ip(addr.ip()) {
                bail!("refusing non-public IP {} for host {host}", addr.ip());
            }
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
}
