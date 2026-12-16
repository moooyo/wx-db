//! Polite allowlisted downloader for archiving WeChat emoticon originals into `objects/`.
use std::{net::ToSocketAddrs, sync::Arc, time::Duration};

use aes::Aes128;
use anyhow::{anyhow, bail, ensure, Context, Result};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use md5::{Digest as _, Md5};
use reqwest::{redirect::Policy, Url};
use serde::Serialize;

use crate::{
    articles::fetch::{is_non_public_ip, PublicIpResolver},
    db::ArchiveDb,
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
    let rows: Vec<String> = {
        let mut stmt = db
            .conn()
            .prepare("SELECT raw_json FROM messages WHERE msg_type = 47")?;
        let out = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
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

/// Download pending emoticon originals from allowlisted WeChat CDN hosts into `objects/`.
pub async fn fetch_pending(
    db: &mut ArchiveDb,
    policy: &EmoticonFetchPolicy,
    limit: usize,
) -> Result<EmoticonFetchReport> {
    let candidates: Vec<PendingEmoticon> = {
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
        out
    };

    let client = build_client(policy)?;

    let mut report = EmoticonFetchReport::default();
    let mut touched_shards: std::collections::HashSet<String> = std::collections::HashSet::new();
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

        let mut downloaded_bytes: Option<Vec<u8>> = None;

        if let Some(u) = cdn_url.as_deref() {
            if let Ok(b) = download_allowlisted(&client, u, policy).await {
                if sniff_image_mime(&b).is_some() {
                    downloaded_bytes = Some(b);
                }
            }
        }
        if downloaded_bytes.is_none() {
            if let (Some(u), Some(akey)) = (encrypt_url.as_deref(), aes_key.as_deref()) {
                if let Ok(enc) = download_allowlisted(&client, u, policy).await {
                    if let Ok(dec) = decrypt_cdn_emoticon(&enc, akey) {
                        if sniff_image_mime(&dec).is_some() {
                            downloaded_bytes = Some(dec);
                        }
                    }
                }
            }
        }
        if downloaded_bytes.is_none() {
            if let Some(u) = thumb_url.as_deref() {
                if let Ok(b) = download_allowlisted(&client, u, policy).await {
                    if sniff_image_mime(&b).is_some() {
                        downloaded_bytes = Some(b);
                    }
                }
            }
        }

        if let Some(bytes) = downloaded_bytes {
            let mime = sniff_image_mime(&bytes).unwrap_or("application/octet-stream");
            let _actual_md5 = hex::encode(Md5::digest(&bytes));
            let (sha, len, shard) = objects::put_bytes_deferred_dir_sync(db.paths(), &bytes)?;
            if let Some(s) = shard {
                touched_shards.insert(s);
            }
            db_updates.push((md5, sha, len, mime.to_string()));
            report.downloaded += 1;
        } else {
            report.failed += 1;
        }
    }

    if !touched_shards.is_empty() {
        objects::sync_shard_dirs(db.paths(), &touched_shards)?;
    }
    if !db_updates.is_empty() {
        db.set_emoticon_blobs_batch(&db_updates)?;
    }

    report.remaining = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM emoticons
             WHERE blob_sha256 IS NULL
               AND (cdn_url IS NOT NULL OR encrypt_url IS NOT NULL OR thumb_url IS NOT NULL)",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize;
    Ok(report)
}

fn build_client(policy: &EmoticonFetchPolicy) -> Result<reqwest::Client> {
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
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(policy.timeout_secs))
        .redirect(redirect)
        .user_agent("MicroMessenger");
    if !allow_priv {
        builder = builder.dns_resolver(Arc::new(PublicIpResolver));
    }
    builder
        .build()
        .context("failed to build emoticon HTTP client")
}

fn host_matches_allowlist(host: &str, allowed_hosts: &[String]) -> bool {
    let host_lc = host.to_ascii_lowercase();
    allowed_hosts.iter().any(|h| {
        let h_lc = h.to_ascii_lowercase();
        if h_lc.starts_with('.') {
            host_lc.ends_with(&h_lc) && host_lc.len() > h_lc.len()
        } else {
            host_lc == h_lc
        }
    })
}

fn validate_target_url(url: &Url, allowed_hosts: &[String], allow_private_ips: bool) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "unsupported scheme {}",
        url.scheme()
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow!("URL missing host"))?
        .to_ascii_lowercase();
    ensure!(
        host_matches_allowlist(&host, allowed_hosts),
        "host {host:?} not in allowlist"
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

async fn download_allowlisted(
    client: &reqwest::Client,
    raw_url: &str,
    policy: &EmoticonFetchPolicy,
) -> Result<Vec<u8>> {
    let url = Url::parse(&raw_url.replace("&amp;", "&"))?;
    validate_target_url(&url, &policy.allowed_hosts, policy.allow_private_ips)?;
    let mut resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    if let Some(cl) = resp.content_length() {
        ensure!(
            cl > 0 && cl <= policy.max_bytes as u64,
            "invalid payload Content-Length {cl}"
        );
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        ensure!(
            out.len() + chunk.len() <= policy.max_bytes,
            "emoticon payload exceeded {} byte cap",
            policy.max_bytes
        );
        out.extend_from_slice(&chunk);
    }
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

pub fn sniff_image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("image/png")
    } else if b.starts_with(b"GIF8") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"wxgf") {
        Some("image/wxgf")
    } else {
        None
    }
}

pub fn extract_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let pos = xml.find(&needle)?;
    let rest = &xml[pos + needle.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].replace("&amp;", "&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_blocks_lookalike_and_non_http_and_private_ips() {
        let pol = EmoticonFetchPolicy::default();
        assert!(host_matches_allowlist("cdn.wechat.com", &pol.allowed_hosts));
        assert!(host_matches_allowlist("mmbiz.qpic.cn", &pol.allowed_hosts));
        assert!(!host_matches_allowlist(
            "evilwechat.com",
            &pol.allowed_hosts
        ));
        assert!(!host_matches_allowlist(".wechat.com", &pol.allowed_hosts));
        assert!(!host_matches_allowlist("127.0.0.1", &pol.allowed_hosts));

        let bad_scheme = Url::parse("file:///etc/passwd").unwrap();
        assert!(validate_target_url(&bad_scheme, &pol.allowed_hosts, false).is_err());

        let localhost = Url::parse("http://127.0.0.1:8788/ocr").unwrap();
        assert!(validate_target_url(&localhost, &["127.0.0.1".into()], false).is_err());
    }
}
