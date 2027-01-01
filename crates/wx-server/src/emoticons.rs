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
const MAX_FETCH_ATTEMPTS: i64 = 5;
const BACKOFF_SCHEDULE_MS: [i64; 5] = [
    60 * 60 * 1000,           // 1h
    4 * 60 * 60 * 1000,       // 4h
    24 * 60 * 60 * 1000,      // 24h
    7 * 24 * 60 * 60 * 1000,  // 7d
    30 * 24 * 60 * 60 * 1000, // 30d
];

fn backoff_delay_ms(attempts: i64) -> i64 {
    let idx = (attempts.saturating_sub(1).max(0) as usize).min(BACKOFF_SCHEDULE_MS.len() - 1);
    BACKOFF_SCHEDULE_MS[idx]
}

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
    failed_md5s: Vec<String>,
}

fn query_pending_emoticons(db: &ArchiveDb, limit: usize) -> Result<Vec<PendingEmoticon>> {
    let now = crate::db::now_ms();
    let mut stmt = db.conn().prepare(
        "SELECT e.md5, e.cdn_url, e.encrypt_url, e.aes_key, e.thumb_url
         FROM emoticons e
         LEFT JOIN emoticon_fetch_state efs ON efs.md5 = e.md5
         WHERE e.blob_sha256 IS NULL
           AND (e.cdn_url IS NOT NULL OR e.encrypt_url IS NOT NULL OR e.thumb_url IS NOT NULL)
           AND (efs.next_retry_ms IS NULL OR (efs.attempts < ?2 AND efs.next_retry_ms <= ?1))
         ORDER BY (e.cdn_url IS NOT NULL) DESC, e.updated_ms DESC
         LIMIT ?3",
    )?;
    let out = stmt
        .query_map(
            rusqlite::params![now, MAX_FETCH_ATTEMPTS, limit as i64],
            |r| {
                Ok(PendingEmoticon {
                    md5: r.get(0)?,
                    cdn_url: r.get(1)?,
                    encrypt_url: r.get(2)?,
                    aes_key: r.get(3)?,
                    thumb_url: r.get(4)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(out)
}

fn count_remaining_emoticons(db: &ArchiveDb) -> usize {
    let now = crate::db::now_ms();
    db.conn()
        .query_row(
            "SELECT COUNT(*) FROM emoticons e
             LEFT JOIN emoticon_fetch_state efs ON efs.md5 = e.md5
             WHERE e.blob_sha256 IS NULL
               AND (e.cdn_url IS NOT NULL OR e.encrypt_url IS NOT NULL OR e.thumb_url IS NOT NULL)
               AND (efs.next_retry_ms IS NULL OR (efs.attempts < ?2 AND efs.next_retry_ms <= ?1))",
            rusqlite::params![now, MAX_FETCH_ATTEMPTS],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
}

fn commit_emoticon_fetch_outcome(
    db: &mut ArchiveDb,
    db_updates: &[(String, String, u64, String)],
    failed_md5s: &[String],
) -> Result<()> {
    if !db_updates.is_empty() {
        db.set_emoticon_blobs_batch(db_updates)?;
    }
    if db_updates.is_empty() && failed_md5s.is_empty() {
        return Ok(());
    }
    let now = crate::db::now_ms();
    let tx = db.conn().unchecked_transaction()?;
    if !db_updates.is_empty() {
        let mut del = tx.prepare("DELETE FROM emoticon_fetch_state WHERE md5 = ?1")?;
        for (md5, _, _, _) in db_updates {
            del.execute([md5.to_ascii_lowercase()])?;
        }
    }
    if !failed_md5s.is_empty() {
        let mut get_attempts =
            tx.prepare("SELECT attempts FROM emoticon_fetch_state WHERE md5 = ?1")?;
        let mut upsert = tx.prepare(
            "INSERT INTO emoticon_fetch_state (md5, attempts, next_retry_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(md5) DO UPDATE SET
                 attempts = excluded.attempts,
                 next_retry_ms = excluded.next_retry_ms",
        )?;
        for md5 in failed_md5s {
            let md5_lc = md5.to_ascii_lowercase();
            let prev: i64 = get_attempts
                .query_row([&md5_lc], |r| r.get(0))
                .unwrap_or(0);
            let next_attempts = prev.saturating_add(1);
            let next_retry_ms = now.saturating_add(backoff_delay_ms(next_attempts));
            upsert.execute(rusqlite::params![md5_lc, next_attempts, next_retry_ms])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Lock-free three-phase emoticon downloader:
/// 1. Read-only snapshot of pending emoticons (zero `write.lock`; returns early if empty).
///
/// Accepts an async commit callback so `wx-server` routes Phase-3 commits through its persistent
/// `WriteActor` without acquiring a second `write.lock`.
pub async fn fetch_pending_with_commit<F, Fut, P>(
    root: &Path,
    policy: &EmoticonFetchPolicy,
    limit: usize,
    commit: F,
    on_progress: P,
) -> Result<EmoticonFetchReport>
where
    F: FnOnce(Box<dyn FnOnce(&mut ArchiveDb) -> Result<EmoticonFetchReport> + Send + 'static>) -> Fut,
    Fut: std::future::Future<Output = Result<EmoticonFetchReport>>,
    P: FnMut(u64, u64),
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

    let mut outcome =
        execute_emoticon_fetch_batch(&paths, policy, candidates, on_progress).await?;

    if !outcome.db_updates.is_empty() || !outcome.failed_md5s.is_empty() {
        commit(Box::new(move |db| {
            commit_emoticon_fetch_outcome(db, &outcome.db_updates, &outcome.failed_md5s)?;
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
/// 3. Brief `write.lock` acquisition solely when committing newly downloaded blob bindings or failure backoff.
pub async fn fetch_pending_lock_free(
    root: &Path,
    policy: &EmoticonFetchPolicy,
    limit: usize,
) -> Result<EmoticonFetchReport> {
    let root_rw = root.to_path_buf();
    fetch_pending_with_commit(
        root,
        policy,
        limit,
        move |apply| async move {
            tokio::task::spawn_blocking(move || -> Result<EmoticonFetchReport> {
                let mut db = ArchiveDb::open(&root_rw)?;
                apply(&mut db)
            })
            .await
            .context("emoticon commit task panicked")?
        },
        |_, _| {},
    )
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
    let mut outcome =
        execute_emoticon_fetch_batch(&paths, policy, candidates, |_, _| {}).await?;

    if !outcome.db_updates.is_empty() || !outcome.failed_md5s.is_empty() {
        commit_emoticon_fetch_outcome(db, &outcome.db_updates, &outcome.failed_md5s)?;
    }

    outcome.report.remaining = count_remaining_emoticons(db);
    Ok(outcome.report)
}

async fn execute_emoticon_fetch_batch<P: FnMut(u64, u64)>(
    paths: &ArchivePaths,
    policy: &EmoticonFetchPolicy,
    candidates: Vec<PendingEmoticon>,
    mut on_progress: P,
) -> Result<EmoticonFetchBatchOutcome> {
    let client = build_client(policy)?;
    let tracker = Arc::new(Mutex::new(objects::BatchSyncTracker::new()));

    let total = candidates.len() as u64;
    on_progress(0, total);
    let mut report = EmoticonFetchReport::default();
    let mut db_updates: Vec<(String, String, u64, String)> = Vec::new();
    let mut failed_md5s: Vec<String> = Vec::new();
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
            failed_md5s.push(md5);
            report.failed += 1;
        }
        on_progress((idx + 1) as u64, total);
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

    Ok(EmoticonFetchBatchOutcome {
        report,
        db_updates,
        failed_md5s,
    })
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

    #[tokio::test]
    async fn failed_emoticons_enter_backoff_and_do_not_starve_later_pending() -> Result<()> {
        use axum::{http::StatusCode, routing::get, Router};

        // Minimal PNG header sufficient for `sniff_image_mime`.
        const FAKE_PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];

        let fail_first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_first);
        let app = Router::new()
            .route(
                "/flaky",
                get(move || {
                    let flag = Arc::clone(&fail_flag);
                    async move {
                        if flag.load(std::sync::atomic::Ordering::Acquire) {
                            (StatusCode::NOT_FOUND, Vec::<u8>::new())
                        } else {
                            (StatusCode::OK, FAKE_PNG.to_vec())
                        }
                    }
                }),
            )
            .route("/ok", get(|| async { (StatusCode::OK, FAKE_PNG.to_vec()) }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let dead_md5 = "11111111111111111111111111111111";
        let good_md5 = "22222222222222222222222222222222";
        db.ingest_batch(&[
            crate::db::IngestRecord::Emoticon(crate::db::EmoticonInput {
                md5: dead_md5.into(),
                package_id: None,
                caption: None,
                emoticon_type: None,
                blob_sha256: None,
                cdn_url: Some(format!("http://{addr}/flaky")),
                thumb_url: None,
                encrypt_url: None,
                aes_key: None,
            }),
            crate::db::IngestRecord::Emoticon(crate::db::EmoticonInput {
                md5: good_md5.into(),
                package_id: None,
                caption: None,
                emoticon_type: None,
                blob_sha256: None,
                cdn_url: Some(format!("http://{addr}/ok")),
                thumb_url: None,
                encrypt_url: None,
                aes_key: None,
            }),
        ])?;
        // Ensure `dead_md5` sorts ahead of `good_md5` by `updated_ms DESC`.
        db.conn().execute(
            "UPDATE emoticons SET updated_ms = 2000 WHERE md5 = ?1",
            [dead_md5],
        )?;
        db.conn().execute(
            "UPDATE emoticons SET updated_ms = 1000 WHERE md5 = ?1",
            [good_md5],
        )?;

        let policy = EmoticonFetchPolicy {
            allowed_hosts: vec!["127.0.0.1".into()],
            allow_private_ips: true,
            delay_ms: 0,
            ..Default::default()
        };

        // Batch 1 (limit=1): attempts `dead_md5`, fails, enters backoff; `good_md5` remains eligible.
        let r1 = fetch_pending(&mut db, &policy, 1).await?;
        assert_eq!(r1.attempted, 1);
        assert_eq!(r1.downloaded, 0);
        assert_eq!(r1.failed, 1);
        assert_eq!(r1.remaining, 1);

        let (attempts, next_retry_ms): (i64, i64) = db.conn().query_row(
            "SELECT attempts, next_retry_ms FROM emoticon_fetch_state WHERE md5 = ?1",
            [dead_md5],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(attempts, 1);
        assert!(next_retry_ms > crate::db::now_ms());

        // Batch 2 (limit=1): skips `dead_md5` in backoff and downloads `good_md5`.
        let r2 = fetch_pending(&mut db, &policy, 1).await?;
        assert_eq!(r2.attempted, 1);
        assert_eq!(r2.downloaded, 1);
        assert_eq!(r2.failed, 0);
        assert_eq!(r2.remaining, 0);

        // Batch 3: nothing eligible while `dead_md5` is in backoff.
        let r3 = fetch_pending(&mut db, &policy, 10).await?;
        assert_eq!(r3.attempted, 0);
        assert_eq!(r3.remaining, 0);

        // Once backoff expires and the URL recovers, download succeeds and clears fetch state.
        fail_first.store(false, std::sync::atomic::Ordering::Release);
        db.conn().execute(
            "UPDATE emoticon_fetch_state SET next_retry_ms = 0 WHERE md5 = ?1",
            [dead_md5],
        )?;
        let r4 = fetch_pending(&mut db, &policy, 10).await?;
        assert_eq!(r4.attempted, 1);
        assert_eq!(r4.downloaded, 1);
        assert_eq!(r4.failed, 0);
        assert_eq!(r4.remaining, 0);

        let state_rows: i64 = db.conn().query_row(
            "SELECT COUNT(*) FROM emoticon_fetch_state WHERE md5 = ?1",
            [dead_md5],
            |r| r.get(0),
        )?;
        assert_eq!(state_rows, 0);

        server.abort();
        Ok(())
    }
}
