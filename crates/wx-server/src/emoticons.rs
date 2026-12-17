//! Polite allowlisted downloader for archiving WeChat emoticon originals into `objects/`.
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use aes::Aes128;
use anyhow::{anyhow, bail, ensure, Context, Result};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use serde::Serialize;
use url::Url;

use crate::{
    db::{ArchiveDb, ArchivePaths},
    net_guard::{self, BoundedReadError},
    objects,
};

type Aes128CbcDec = cbc::Decryptor<Aes128>;

const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Clone)]
pub struct EmoticonFetchPolicy {
    pub allowed_hosts: Vec<String>,
    pub allow_private_ips: bool,
    pub delay_ms: u64,
    pub timeout_secs: u64,
    pub max_bytes: usize,
}

impl Default for EmoticonFetchPolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: vec![
                "wxapp.tc.qq.com".into(),
                "emoji.qpic.cn".into(),
                "vweixinf.tc.qq.com".into(),
                "mmbiz.qpic.cn".into(),
                "stodownload.weixin.qq.com".into(),
                "szextshort.weixin.qq.com".into(),
                "res.wx.qq.com".into(),
                "wx.qlogo.cn".into(),
                ".wechat.com".into(),
                ".weixin.qq.com".into(),
                ".qpic.cn".into(),
            ],
            allow_private_ips: false,
            delay_ms: 150,
            timeout_secs: 15,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EmoticonFetchReport {
    pub attempted: usize,
    pub downloaded: usize,
    pub failed: usize,
    pub remaining: usize,
}

/// Seed any `<emoji md5="..." cdnurl="...">` found in archived `msg_type = 47` messages into `emoticons`
/// so chat stickers from friends can also be archived offline alongside `emoticon.db`.
pub fn seed_from_messages(db: &mut ArchiveDb) -> Result<usize> {
    let rows = db.load_raw_json_by_msg_type(47)?;
    let mut records = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in rows {
        let body = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| {
                v.get("content")
                    .and_then(|c| c.as_str())
                    .map(str::to_string)
            })
            .unwrap_or(raw);
        let Some(md5) = extract_xml_attr(&body, "md5").filter(|m| m.len() == 32) else {
            continue;
        };
        let md5_lc = md5.to_ascii_lowercase();
        if !seen.insert(md5_lc.clone()) {
            continue;
        }
        let cdn_url = extract_xml_attr(&body, "cdnurl").filter(|u| u.starts_with("http"));
        let thumb_url = extract_xml_attr(&body, "thumburl").filter(|u| u.starts_with("http"));
        let encrypt_url = extract_xml_attr(&body, "encrypturl").filter(|u| u.starts_with("http"));
        let aes_key = extract_xml_attr(&body, "aeskey").filter(|k| !k.is_empty());
        if cdn_url.is_none() && encrypt_url.is_none() && thumb_url.is_none() {
            continue;
        }
        records.push(crate::db::IngestRecord::Emoticon(
            crate::db::EmoticonInput {
                md5: md5_lc,
                package_id: extract_xml_attr(&body, "productid").filter(|s| !s.is_empty()),
                caption: None,
                emoticon_type: None,
                blob_sha256: None,
                cdn_url,
                thumb_url,
                encrypt_url,
                aes_key,
            },
        ));
    }
    let n = records.len();
    if !records.is_empty() {
        db.ingest_batch(&records)?;
    }
    Ok(n)
}

struct PendingEmoticon {
    md5: String,
    cdn_url: Option<String>,
    encrypt_url: Option<String>,
    aes_key: Option<String>,
    thumb_url: Option<String>,
}

struct EmoticonFetchBatchOutcome {
    report: EmoticonFetchReport,
    db_updates: Vec<(String, String, u64, String)>,
}

fn query_pending_emoticons(db: &ArchiveDb, limit: usize) -> Result<Vec<PendingEmoticon>> {
    let mut stmt = db.conn().prepare(
        "SELECT md5, cdn_url, encrypt_url, aes_key, thumb_url
         FROM emoticons
         WHERE blob_sha256 IS NULL
           AND (cdn_url IS NOT NULL OR encrypt_url IS NOT NULL OR thumb_url IS NOT NULL)
         ORDER BY (cdn_url IS NOT NULL) DESC, updated_ms DESC
         LIMIT ?1",
    )?;
    let out = stmt
        .query_map([limit as i64], |r| {
            Ok(PendingEmoticon {
                md5: r.get(0)?,
                cdn_url: r.get(1)?,
                encrypt_url: r.get(2)?,
                aes_key: r.get(3)?,
                thumb_url: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

fn count_remaining_emoticons(db: &ArchiveDb) -> usize {
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM emoticons
             WHERE blob_sha256 IS NULL
               AND (cdn_url IS NOT NULL OR encrypt_url IS NOT NULL OR thumb_url IS NOT NULL)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
}

/// Lock-free three-phase emoticon downloader:
/// 1. Read-only snapshot of pending emoticons (zero `write.lock`; returns early if empty).
///
/// Accepts an async commit callback so `wx-server` routes Phase-3 commits through its persistent
/// `WriteActor` without acquiring a second `write.lock`.
pub async fn fetch_pending_with_commit<F, Fut>(
    root: &Path,
    policy: &EmoticonFetchPolicy,
    limit: usize,
    commit: F,
) -> Result<EmoticonFetchReport>
where
    F: FnOnce(Box<dyn FnOnce(&mut ArchiveDb) -> Result<EmoticonFetchReport> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<EmoticonFetchReport>>,
{
    let root_ro = root.to_path_buf();
    let (paths, candidates) = tokio::task::spawn_blocking(move || -> Result<_> {
        let ro = ArchiveDb::open_readonly(&root_ro)?;
        let paths = ro.paths().clone();
        let candidates = query_pending_emoticons(&ro, limit)?;
        Ok((paths, candidates))
    })
    .await
    .context("emoticon snapshot task panicked")??;

    if candidates.is_empty() {
        return Ok(EmoticonFetchReport::default());
    }

    let mut outcome = execute_emoticon_fetch_batch(&paths, policy, candidates).await?;

    if !outcome.db_updates.is_empty() {
        commit(Box::new(move |db| {
            db.set_emoticon_blobs_batch(&outcome.db_updates)?;
            outcome.report.remaining = count_remaining_emoticons(db);
            Ok(outcome.report)
        }))
        .await
    } else {
        let root_ro2 = root.to_path_buf();
        outcome.report.remaining = tokio::task::spawn_blocking(move || -> Result<usize> {
            let ro = ArchiveDb::open_readonly(&root_ro2)?;
            Ok(count_remaining_emoticons(&ro))
        })
        .await
        .context("emoticon count task panicked")??;
        Ok(outcome.report)
    }
}

/// 2. Polite HTTP downloads + batched object sync via `BatchSyncTracker` (zero `write.lock`).
/// 3. Brief `write.lock` acquisition solely when committing newly downloaded blob bindings.
pub async fn fetch_pending_lock_free(
    root: &Path,
    policy: &EmoticonFetchPolicy,
    limit: usize,
) -> Result<EmoticonFetchReport> {
    let root_rw = root.to_path_buf();
    fetch_pending_with_commit(root, policy, limit, move |apply| async move {
        tokio::task::spawn_blocking(move || -> Result<EmoticonFetchReport> {
            let mut db = ArchiveDb::open(&root_rw)?;
            apply(&mut db)
        })
        .await
        .context("emoticon commit task panicked")?
    })
    .await
}

/// Download pending emoticon originals from allowlisted WeChat CDN hosts into `objects/`.
pub async fn fetch_pending(
    db: &mut ArchiveDb,
    policy: &EmoticonFetchPolicy,
    limit: usize,
) -> Result<EmoticonFetchReport> {
    let candidates = query_pending_emoticons(db, limit)?;
    if candidates.is_empty() {
        return Ok(EmoticonFetchReport::default());
    }

    let paths = db.paths().clone();
    let mut outcome = execute_emoticon_fetch_batch(&paths, policy, candidates).await?;

    if !outcome.db_updates.is_empty() {
        db.set_emoticon_blobs_batch(&outcome.db_updates)?;
    }

    outcome.report.remaining = count_remaining_emoticons(db);
    Ok(outcome.report)
}

async fn execute_emoticon_fetch_batch(
    paths: &ArchivePaths,
    policy: &EmoticonFetchPolicy,
    candidates: Vec<PendingEmoticon>,
) -> Result<EmoticonFetchBatchOutcome> {
    let client = build_client(policy)?;
    let tracker = Arc::new(Mutex::new(objects::BatchSyncTracker::new()));

    let mut report = EmoticonFetchReport::default();
    let mut db_updates: Vec<(String, String, u64, String)> = Vec::new();
    for (
        idx,
        PendingEmoticon {
            md5,
            cdn_url,
            encrypt_url,
            aes_key,
            thumb_url,
        },
    ) in candidates.into_iter().enumerate()
    {
        if idx > 0 && policy.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(policy.delay_ms)).await;
        }
        report.attempted += 1;

        let mut downloaded: Option<(Vec<u8>, &'static str)> = None;

        if let Some(u) = cdn_url.as_deref() {
            if let Ok(b) = download_allowlisted(&client, u, policy).await {
                if let Some(mime) = sniff_image_mime(&b) {
                    downloaded = Some((b, mime));
                }
            }
        }
        if downloaded.is_none() {
            if let (Some(u), Some(akey)) = (encrypt_url.as_deref(), aes_key.as_deref()) {
                if let Ok(enc) = download_allowlisted(&client, u, policy).await {
                    if let Ok(dec) = decrypt_cdn_emoticon(&enc, akey) {
                        if let Some(mime) = sniff_image_mime(&dec) {
                            downloaded = Some((dec, mime));
                        }
                    }
                }
            }
        }
        if downloaded.is_none() {
            if let Some(u) = thumb_url.as_deref() {
                if let Ok(b) = download_allowlisted(&client, u, policy).await {
                    if let Some(mime) = sniff_image_mime(&b) {
                        downloaded = Some((b, mime));
                    }
                }
            }
        }

        if let Some((bytes, mime)) = downloaded {
            let paths_stage = paths.clone();
            let tracker_stage = Arc::clone(&tracker);
            let (sha, len) = tokio::task::spawn_blocking(move || -> Result<(String, u64)> {
                let mut guard = tracker_stage
                    .lock()
                    .map_err(|_| anyhow!("emoticon batch sync tracker mutex poisoned"))?;
                guard.put_bytes_staged(&paths_stage, &bytes)
            })
            .await
            .context("emoticon blob stage task panicked")??;
            db_updates.push((md5, sha, len, mime.to_string()));
            report.downloaded += 1;
        } else {
            report.failed += 1;
        }
    }

    let paths_flush = paths.clone();
    let tracker_flush = Arc::clone(&tracker);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut guard = tracker_flush
            .lock()
            .map_err(|_| anyhow!("emoticon batch sync tracker mutex poisoned"))?;
        guard.flush(&paths_flush)
    })
    .await
    .context("emoticon batch sync flush task panicked")??;

    Ok(EmoticonFetchBatchOutcome { report, db_updates })
}

fn build_client(policy: &EmoticonFetchPolicy) -> Result<reqwest::Client> {
    net_guard::build_allowlisted_client(
        policy.allowed_hosts.clone(),
        policy.allow_private_ips,
        MAX_REDIRECTS,
        "MicroMessenger",
        Some(Duration::from_secs(policy.timeout_secs)),
    )
    .context("failed to build emoticon HTTP client")
}

async fn download_allowlisted(
    client: &reqwest::Client,
    raw_url: &str,
    policy: &EmoticonFetchPolicy,
) -> Result<Vec<u8>> {
    let url = Url::parse(&raw_url.replace("&amp;", "&"))?;
    net_guard::validate_target_url(&url, &policy.allowed_hosts, policy.allow_private_ips)?;
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    if let Some(cl) = resp.content_length() {
        ensure!(
            cl > 0 && cl <= policy.max_bytes as u64,
            "invalid payload Content-Length {cl}"
        );
    }
    let out = net_guard::read_bounded_body(resp, policy.max_bytes)
        .await
        .map_err(|e| match e {
            BoundedReadError::Oversize => {
                anyhow::anyhow!("emoticon payload exceeded {} byte cap", policy.max_bytes)
            }
            BoundedReadError::Transport => anyhow::anyhow!("emoticon download failed"),
        })?;
    ensure!(!out.is_empty(), "empty emoticon payload");
    Ok(out)
}

pub fn decrypt_cdn_emoticon(ciphertext: &[u8], aes_key: &str) -> Result<Vec<u8>> {
    let key_bytes: Vec<u8> = if aes_key.len() == 32 {
        hex::decode(aes_key)?
    } else {
        aes_key.as_bytes().to_vec()
    };
    ensure!(key_bytes.len() == 16, "expected 16-byte AES key");
    let key: [u8; 16] = key_bytes.try_into().unwrap();
    let mut buf = ciphertext.to_vec();
    let pt = Aes128CbcDec::new(&key.into(), &key.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| anyhow::anyhow!("AES-128-CBC decrypt failed"))?;
    Ok(pt.to_vec())
}

pub use wx_protocol::{rich::extract_xml_attr, sniff::sniff_image_mime};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_blocks_lookalike_and_non_http_and_private_ips() {
        let pol = EmoticonFetchPolicy::default();
        assert!(net_guard::host_matches_allowlist(
            "cdn.wechat.com",
            &pol.allowed_hosts
        ));
        assert!(net_guard::host_matches_allowlist(
            "mmbiz.qpic.cn",
            &pol.allowed_hosts
        ));
        assert!(!net_guard::host_matches_allowlist(
            "evilwechat.com",
            &pol.allowed_hosts
        ));
        assert!(!net_guard::host_matches_allowlist(
            ".wechat.com",
            &pol.allowed_hosts
        ));
        assert!(!net_guard::host_matches_allowlist(
            "127.0.0.1",
            &pol.allowed_hosts
        ));

        let bad_scheme = Url::parse("file:///etc/passwd").unwrap();
        assert!(net_guard::validate_target_url(&bad_scheme, &pol.allowed_hosts, false).is_err());

        let localhost = Url::parse("http://127.0.0.1:8788/ocr").unwrap();
        assert!(net_guard::validate_target_url(&localhost, &["127.0.0.1".into()], false).is_err());
    }
}
