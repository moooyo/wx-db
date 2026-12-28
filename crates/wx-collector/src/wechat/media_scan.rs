//! One-shot read-only scanner for local WeChat `msg/attach/**/Img/` and `msg/video/` directories
//! that checks sibling thumbnails against `/api/sync/attachments/upgrade-targets` and pushes any
//! already-downloaded local originals (`.dat`, `_h.dat`, `.mp4`, `_raw.mp4`) missing from or
//! higher-resolution than the remote archive.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Result};
use serde::Serialize;
use wx_protocol::{sha256_bytes, AttachmentInput, ThumbUpgradeMatch, ThumbUpgradeQuery};

use super::{
    media::{decode_dat, detect_xor_tail_key, discover_v2_aes_key},
    normalize::{build_media_upgrade_message, is_complete_mp4, is_file_stable_for_ingest},
    realtime::{
        classify_historical_media_path, compute_sibling_thumb_shas_with_keys, is_hd_image_path,
        is_upgrade_applicable,
    },
    spool::HttpSyncTransport,
};

const MAX_SCAN_FILE_BYTES: u64 = 128 * 1024 * 1024;
const QUERY_CHUNK_SIZE: usize = 128;
const FLUSH_BATCH_BYTES: usize = 32 * 1024 * 1024;
const FLUSH_BATCH_RECORDS: usize = 256;

#[derive(Debug, Clone)]
pub struct MediaUpgradeScanOptions {
    pub wechat_dir: PathBuf,
    pub wxid: String,
    /// Optional inclusive `YYYY-MM` lower bound (e.g. `"2026-12"`).
    pub since_month: Option<String>,
    /// When `true`, report upgradeable matches without uploading blobs or committing records.
    pub dry_run: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MediaUpgradeScanReport {
    pub files_scanned: usize,
    pub thumbs_hashed: usize,
    pub server_targets_matched: usize,
    pub upgraded_records: usize,
    pub blobs_staged: usize,
    pub skipped_already_best: usize,
    pub dry_run: bool,
}

struct DiskMediaCandidate {
    path: PathBuf,
    role: &'static str,
    stem: String,
    is_hd: bool,
    size: u64,
}

fn month_passes_filter(ym: &str, since_month: Option<&str>) -> bool {
    let Some(min_ym) = since_month else {
        return true;
    };
    ym >= min_ym
}

fn collect_disk_candidates(wechat_dir: &Path, since_month: Option<&str>) -> Vec<DiskMediaCandidate> {
    let mut best_by_key: HashMap<(PathBuf, &'static str, String), DiskMediaCandidate> =
        HashMap::new();

    let mut consider = |path: PathBuf| {
        let Some((role, stem)) = classify_historical_media_path(wechat_dir, &path) else {
            return;
        };
        if !is_file_stable_for_ingest(&path) {
            return;
        }
        let Ok(md) = fs::metadata(&path) else {
            return;
        };
        let size = md.len();
        if size == 0 || size > MAX_SCAN_FILE_BYTES {
            return;
        }
        let Some(parent) = path.parent().map(Path::to_path_buf) else {
            return;
        };
        let is_hd = role == "image" && is_hd_image_path(&path);
        let is_raw_mp4 = role == "video"
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with("_raw.mp4"));
        let priority = u8::from(is_hd || is_raw_mp4);
        let key = (parent, role, stem.clone());
        match best_by_key.get(&key) {
            Some(existing) => {
                let existing_priority = u8::from(
                    existing.is_hd
                        || (existing.role == "video"
                            && existing
                                .path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.to_ascii_lowercase().ends_with("_raw.mp4"))),
                );
                if priority > existing_priority || (priority == existing_priority && size > existing.size)
                {
                    best_by_key.insert(
                        key,
                        DiskMediaCandidate {
                            path,
                            role,
                            stem,
                            is_hd,
                            size,
                        },
                    );
                }
            }
            None => {
                best_by_key.insert(
                    key,
                    DiskMediaCandidate {
                        path,
                        role,
                        stem,
                        is_hd,
                        size,
                    },
                );
            }
        }
    };

    // 1. `msg/attach/<room_md5>/<YYYY-MM>/Img/`
    let attach_dir = wechat_dir.join("msg/attach");
    if let Ok(rooms) = fs::read_dir(&attach_dir) {
        for room_ent in rooms.flatten() {
            let room_path = room_ent.path();
            if !room_path.is_dir() {
                continue;
            }
            let Ok(months) = fs::read_dir(&room_path) else {
                continue;
            };
            for ym_ent in months.flatten() {
                let ym_name = ym_ent.file_name();
                let Some(ym) = ym_name.to_str() else {
                    continue;
                };
                if !month_passes_filter(ym, since_month) {
                    continue;
                }
                let img_dir = ym_ent.path().join("Img");
                let Ok(files) = fs::read_dir(&img_dir) else {
                    continue;
                };
                for f_ent in files.flatten() {
                    let p = f_ent.path();
                    if p.is_file() {
                        consider(p);
                    }
                }
            }
        }
    }

    // 2. `msg/video/<YYYY-MM>/`
    let video_dir = wechat_dir.join("msg/video");
    if let Ok(months) = fs::read_dir(&video_dir) {
        for ym_ent in months.flatten() {
            let ym_name = ym_ent.file_name();
            let Some(ym) = ym_name.to_str() else {
                continue;
            };
            if !month_passes_filter(ym, since_month) {
                continue;
            }
            let Ok(files) = fs::read_dir(ym_ent.path()) else {
                continue;
            };
            for f_ent in files.flatten() {
                let p = f_ent.path();
                if p.is_file() {
                    consider(p);
                }
            }
        }
    }

    let mut out: Vec<DiskMediaCandidate> = best_by_key.into_values().collect();
    // Process HD `_h.dat` (and larger) candidates before mid-res `.dat` so cross-room duplicates
    // sharing the same thumbnail always upgrade directly to the highest-resolution local copy.
    out.sort_by(|a, b| {
        b.is_hd
            .cmp(&a.is_hd)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

/// Scan local WeChat `msg/attach/**/Img/` and `msg/video/` folders, query the remote archive for
/// any attachments still at `thumb` (or smaller mid-res `.dat` when local `_h.dat` exists), and
/// upload/commit only the missing upgrades.
pub async fn scan_media_upgrades_async(
    opts: &MediaUpgradeScanOptions,
    transport: &HttpSyncTransport,
) -> Result<MediaUpgradeScanReport> {
    if let Some(ref ym) = opts.since_month {
        ensure!(
            ym.len() == 7 && ym.as_bytes()[4] == b'-',
            "since_month must be formatted as YYYY-MM (got {ym:?})"
        );
    }

    let v2_key = discover_v2_aes_key(&opts.wechat_dir, &opts.wxid);
    let xor_tail = detect_xor_tail_key(&opts.wechat_dir.join("msg/attach"));
    let candidates = collect_disk_candidates(&opts.wechat_dir, opts.since_month.as_deref());

    let mut report = MediaUpgradeScanReport {
        files_scanned: candidates.len(),
        dry_run: opts.dry_run,
        ..MediaUpgradeScanReport::default()
    };
    if candidates.is_empty() {
        return Ok(report);
    }

    let mut batch_blobs: HashMap<String, Vec<u8>> = HashMap::new();
    let mut batch_blob_bytes = 0usize;
    let mut batch_records_json: Vec<Vec<u8>> = Vec::new();
    let mut seen_staged_blobs: HashSet<String> = HashSet::new();
    let mut upgraded_msg_slots: HashSet<(String, String)> = HashSet::new();

    for chunk in candidates.chunks(QUERY_CHUNK_SIZE) {
        let mut prepared: Vec<(&DiskMediaCandidate, Vec<String>)> = Vec::with_capacity(chunk.len());
        let mut queries: Vec<ThumbUpgradeQuery> = Vec::new();
        for cand in chunk {
            let thumb_shas = compute_sibling_thumb_shas_with_keys(
                &cand.path,
                cand.role,
                &cand.stem,
                v2_key,
                xor_tail,
            );
            if thumb_shas.is_empty() {
                continue;
            }
            report.thumbs_hashed += thumb_shas.len();
            let candidate_bytes = if cand.is_hd {
                let lower = cand.size.saturating_sub(32);
                (lower > 0).then_some(lower)
            } else {
                None
            };
            for sha in &thumb_shas {
                queries.push(ThumbUpgradeQuery {
                    thumb_sha256: sha.clone(),
                    role: cand.role.to_string(),
                    candidate_bytes,
                });
            }
            prepared.push((cand, thumb_shas));
        }
        if queries.is_empty() {
            continue;
        }

        let matches = transport.query_thumb_upgrade_targets_async(&queries).await?;
        if matches.is_empty() {
            continue;
        }
        let mut by_key: HashMap<(String, String), Vec<ThumbUpgradeMatch>> = HashMap::new();
        for m in matches {
            by_key
                .entry((m.role.clone(), m.thumb_sha256.clone()))
                .or_default()
                .push(m);
        }

        for (cand, thumb_shas) in prepared {
            let mut cand_matches: Vec<ThumbUpgradeMatch> = Vec::new();
            let mut seen_local: HashSet<(String, String)> = HashSet::new();
            for sha in &thumb_shas {
                if let Some(list) = by_key.get(&(cand.role.to_string(), sha.clone())) {
                    for m in list {
                        let key = (m.msg_key.clone(), m.slot.clone());
                        if seen_local.insert(key) {
                            cand_matches.push(m.clone());
                        }
                    }
                }
            }
            if cand_matches.is_empty() {
                continue;
            }
            report.server_targets_matched += cand_matches.len();

            let Ok(raw) = fs::read(&cand.path) else {
                continue;
            };
            let (bytes, mime): (Vec<u8>, String) = if cand.role == "video" {
                if !is_complete_mp4(&raw) {
                    continue;
                }
                (raw, "video/mp4".to_string())
            } else {
                let Ok((decoded, dec_mime)) = decode_dat(&raw, v2_key, xor_tail) else {
                    continue;
                };
                (decoded, dec_mime.to_string())
            };

            let sha = sha256_bytes(&bytes);
            let len = bytes.len() as u64;
            let mut applicable = Vec::new();
            for m in cand_matches {
                if !is_upgrade_applicable(&m, &sha, len) {
                    report.skipped_already_best += 1;
                    continue;
                }
                if upgraded_msg_slots.insert((m.msg_key.clone(), m.slot.clone())) {
                    applicable.push(m);
                }
            }
            if applicable.is_empty() {
                continue;
            }

            report.upgraded_records += applicable.len();
            if seen_staged_blobs.insert(sha.clone()) {
                report.blobs_staged += 1;
            }
            if opts.dry_run {
                continue;
            }

            if !batch_blobs.contains_key(&sha) {
                batch_blob_bytes = batch_blob_bytes.saturating_add(bytes.len());
                batch_blobs.insert(sha.clone(), bytes);
            }
            for m in applicable {
                let att = AttachmentInput {
                    slot: m.slot,
                    role: m.role,
                    quality: "original".into(),
                    blob_sha256: Some(sha.clone()),
                    thumb_sha256: Some(m.thumb_sha256),
                    bytes: Some(len),
                    mime: Some(mime.clone()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                };
                let rec = build_media_upgrade_message(
                    m.msg_key,
                    m.source_key,
                    m.room_id,
                    None,
                    m.msg_type,
                    0,
                    att,
                );
                batch_records_json.push(serde_json::to_vec(&rec)?);
            }

            if batch_blob_bytes >= FLUSH_BATCH_BYTES
                || batch_records_json.len() >= FLUSH_BATCH_RECORDS
            {
                transport
                    .deliver_memory_batch_raw_async(&batch_blobs, &batch_records_json)
                    .await?;
                batch_blobs.clear();
                batch_blob_bytes = 0;
                batch_records_json.clear();
            }
        }
    }

    if !opts.dry_run && !batch_records_json.is_empty() {
        transport
            .deliver_memory_batch_raw_async(&batch_blobs, &batch_records_json)
            .await?;
    }

    Ok(report)
}
