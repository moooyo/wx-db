//! Media directory indexing, attachment resolution, forwarded record staging, and 30-day pending
//! upgrade probing.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;

use wx_protocol::{sha256_bytes, AttachmentInput};

use crate::wechat::{
    media::decode_dat,
    normalize::{
        best_available_quality_for_role, build_media_upgrade_message, candidate_months,
        find_chat_file_targeted, is_complete_mp4, is_file_stable_for_ingest, md5_hex,
        media_quality_rank, targeted_media_candidates,
    },
    CollectorState, PendingUpgrade,
};

use super::{resolve_xor_tail_cached, ExtractOutput, LazyMediaIndex, LazyVoiceStore};

pub(super) fn append_unique_paths(dst: &mut Vec<PathBuf>, src: &[PathBuf]) -> bool {
    let mut added = false;
    for p in src {
        if !dst.contains(p) {
            dst.push(p.clone());
            added = true;
        }
    }
    added
}

pub(super) fn find_msg_thumb_targeted(
    wechat_dir: &Path,
    room_md5: &str,
    local_id: i64,
    create_time: i64,
    now_secs: i64,
) -> Option<PathBuf> {
    for ym in candidate_months(create_time, now_secs) {
        let thumb_dir = wechat_dir
            .join("cache")
            .join(ym)
            .join("Message")
            .join(room_md5)
            .join("Thumb");
        let Ok(entries) = fs::read_dir(&thumb_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                if fname
                    .split('_')
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                    == Some(local_id)
                {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// Fast direct filesystem index of `msg/attach/`, `msg/video/`, `msg/file/`,
/// and `cache/*/Message/{Bubble,Thumb}/` so every `.dat` image, `.mp4` video,
/// cached bubble/thumb preview, and downloaded file is resolved by MD5, filename, or `(room_md5, local_id)`.
pub(super) fn index_msg_media_dirs(
    wechat_dir: &Path,
    by_md5: &mut HashMap<String, Vec<PathBuf>>,
    files_by_name: &mut HashMap<String, PathBuf>,
    msg_thumbs: &mut HashMap<(String, i64), PathBuf>,
) {
    walk_media_dir(&wechat_dir.join("msg/attach"), by_md5, files_by_name, 0, false);
    walk_media_dir(&wechat_dir.join("msg/record"), by_md5, files_by_name, 0, true);
    walk_media_dir(&wechat_dir.join("msg/video"), by_md5, files_by_name, 0, false);
    walk_file_dir(&wechat_dir.join("msg/file"), files_by_name, 0);
    // Scan `cache/*/Message/<room_md5>/{Bubble,Thumb}/`.
    if let Ok(months) = fs::read_dir(wechat_dir.join("cache")) {
        for m in months.flatten() {
            let msg_dir = m.path().join("Message");
            if !msg_dir.is_dir() {
                continue;
            }
            if let Ok(rooms) = fs::read_dir(&msg_dir) {
                for r in rooms.flatten() {
                    let rpath = r.path();
                    if !rpath.is_dir() {
                        continue;
                    }
                    let room_md5 = r.file_name().to_string_lossy().to_ascii_lowercase();
                    let bubble = rpath.join("Bubble");
                    if bubble.is_dir() {
                        walk_media_dir(&bubble, by_md5, files_by_name, 0, false);
                    }
                    let thumb = rpath.join("Thumb");
                    if let Ok(tfiles) = fs::read_dir(&thumb) {
                        for tf in tfiles.flatten() {
                            let tp = tf.path();
                            if !tp.is_file() {
                                continue;
                            }
                            if let Some(fname) = tp.file_name().and_then(|s| s.to_str()) {
                                if let Some(lid_str) = fname.split('_').next() {
                                    if let Ok(lid) = lid_str.parse::<i64>() {
                                        msg_thumbs.entry((room_md5.clone(), lid)).or_insert(tp);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn walk_media_dir(
    dir: &Path,
    by_md5: &mut HashMap<String, Vec<PathBuf>>,
    files_by_name: &mut HashMap<String, PathBuf>,
    depth: usize,
    in_record_dir: bool,
) {
    if depth > 7 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let dir_name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let child_is_rec = in_record_dir || dir_name == "rec" || dir_name == "record";
            walk_media_dir(&p, by_md5, files_by_name, depth + 1, child_is_rec);
        } else if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
            let fl = fname.to_ascii_lowercase();
            let stem = fl
                .strip_suffix("_t.dat")
                .or_else(|| fl.strip_suffix("_b.dat"))
                .or_else(|| fl.strip_suffix("_h.dat"))
                .or_else(|| fl.strip_suffix("_thumb.dat"))
                .or_else(|| fl.strip_suffix(".dat"))
                .or_else(|| fl.strip_suffix("_thumb.jpg"))
                .or_else(|| fl.strip_suffix("_t.jpg"))
                .or_else(|| fl.strip_suffix(".mp4"))
                .or_else(|| fl.strip_suffix(".mov"))
                .or_else(|| fl.strip_suffix(".jpeg"))
                .or_else(|| fl.strip_suffix(".jpg"))
                .or_else(|| fl.strip_suffix(".png"))
                .or_else(|| fl.strip_suffix(".gif"))
                .or_else(|| fl.strip_suffix(".webp"));
            if let Some(s) = stem {
                let is_md5 = s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
                if is_md5 || (in_record_dir && !s.is_empty()) {
                    by_md5.entry(s.to_string()).or_default().push(p.clone());
                }
            }
            if in_record_dir && !fl.ends_with(".dat") {
                files_by_name.entry(fname.to_string()).or_insert(p);
            }
        }
    }
}

fn walk_file_dir(dir: &Path, files: &mut HashMap<String, PathBuf>, depth: usize) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let parent_dir = dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            walk_file_dir(&p, files, depth + 1);
        } else if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
            // Index both month-scoped `YYYY-MM/<filename>` (prevents cross-month collisions for
            // generic names like `resume.pdf`) and bare `<filename>` fallback.
            if let Some(ref ym) = parent_dir {
                if ym.len() == 7 && ym.as_bytes()[4] == b'-' {
                    files.entry(format!("{ym}/{fname}")).or_insert_with(|| p.clone());
                }
            }
            files.entry(fname.to_string()).or_insert(p);
        }
    }
}

pub(super) fn lookup_chat_file<'a>(
    files_by_name: &'a HashMap<String, PathBuf>,
    fname: &str,
    create_time: i64,
) -> Option<&'a PathBuf> {
    for ym in candidate_months(create_time, create_time) {
        if let Some(p) = files_by_name.get(&format!("{ym}/{fname}")) {
            return Some(p);
        }
    }
    files_by_name.get(fname)
}

pub(super) fn try_stage_chat_file(
    fp: &Path,
    fname: &str,
    slot: &str,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Option<AttachmentInput> {
    if !is_file_stable_for_ingest(fp) {
        return None;
    }
    let bytes = fs::read(fp).ok()?;
    let mp4_ok = !fp
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
        || is_complete_mp4(&bytes);
    if !mp4_ok {
        return None;
    }
    let sha = sha256_bytes(&bytes);
    let len = bytes.len() as u64;
    staged_blobs.entry(sha.clone()).or_insert(bytes);
    Some(AttachmentInput {
        slot: slot.into(),
        role: "file".into(),
        quality: "original".into(),
        blob_sha256: Some(sha),
        thumb_sha256: None,
        bytes: Some(len),
        mime: None,
        filename: Some(fname.to_string()),
        duration_ms: None,
        width: None,
        height: None,
    })
}

pub(super) fn upsert_pending_upgrade(pending: &mut Vec<PendingUpgrade>, item: PendingUpgrade) {
    if let Some(existing) = pending.iter_mut().find(|p| {
        p.slot == item.slot && (p.msg_key == item.msg_key || p.source_key == item.source_key)
    }) {
        if item.msg_key.starts_with("srv:") && !existing.msg_key.starts_with("srv:") {
            existing.msg_key = item.msg_key;
        }
        if media_quality_rank(&item.current_quality) > media_quality_rank(&existing.current_quality)
        {
            existing.current_quality = item.current_quality;
        }
        if existing.create_time.is_none() {
            existing.create_time = item.create_time;
        }
        for p in item.candidate_paths {
            if !existing.candidate_paths.contains(&p) {
                existing.candidate_paths.push(p);
            }
        }
        // Keep the earliest expiry so repeated hot-lookback scans never extend TTL indefinitely.
        existing.expires_ms = existing.expires_ms.min(item.expires_ms);
    } else {
        pending.push(item);
    }
}

fn drain_active_pending_upgrades(
    pending: &mut Vec<PendingUpgrade>,
    now_ms: i64,
) -> Vec<PendingUpgrade> {
    // Collapse any pre-existing duplicates before probing disk so bloated state.json heals in place.
    let mut deduped: Vec<PendingUpgrade> = Vec::with_capacity(pending.len());
    for up in pending.drain(..) {
        if up.expires_ms < now_ms {
            continue;
        }
        upsert_pending_upgrade(&mut deduped, up);
    }
    deduped
}

fn try_resolve_pending_file(
    up: &PendingUpgrade,
    wechat_dir: &Path,
    files_by_name: Option<&HashMap<String, PathBuf>>,
    now_secs: i64,
    out: &mut ExtractOutput,
) -> bool {
    let Some(fname) = up.filename.as_deref() else {
        return false;
    };
    let ts = up.create_time.unwrap_or(now_secs);
    let found_path = files_by_name
        .and_then(|map| lookup_chat_file(map, fname, ts).cloned())
        .or_else(|| find_chat_file_targeted(wechat_dir, fname, ts, now_secs));
    if let Some(att) = found_path
        .and_then(|fp| try_stage_chat_file(&fp, fname, &up.slot, &mut out.staged_blobs))
    {
        out.records.push(build_media_upgrade_message(
            up.msg_key.clone(),
            Some(up.source_key.clone()),
            up.room_id.clone(),
            None,
            49,
            6,
            att,
        ));
        true
    } else {
        false
    }
}

/// Probe a pending image/video upgrade against targeted candidate paths.
/// Returns `true` if the item should remain in `pending_upgrades`.
fn probe_pending_media(
    up: &mut PendingUpgrade,
    wechat_dir: &Path,
    v2_key: Option<[u8; 16]>,
    get_xor_tail: impl FnOnce() -> Option<u8>,
    now_secs: i64,
    out: &mut ExtractOutput,
) -> bool {
    let cur_rank = media_quality_rank(&up.current_quality);
    let room_md5 = md5_hex(&up.room_id);
    let ts = up.create_time.unwrap_or(now_secs);
    let candidates = targeted_media_candidates(
        wechat_dir,
        &room_md5,
        ts,
        now_secs,
        &up.role,
        &up.media_md5,
        &up.candidate_paths,
    );
    let avail_rank = best_available_quality_for_role(&candidates, &up.role);
    if avail_rank <= cur_rank {
        return true;
    }
    let xor_tail = get_xor_tail();
    let (att, still_pending) = resolve_media_attachment_paths(
        &up.role,
        &candidates,
        v2_key,
        xor_tail,
        &mut out.staged_blobs,
    );
    if media_quality_rank(&att.quality) > cur_rank {
        up.current_quality = att.quality.clone();
        out.records.push(build_media_upgrade_message(
            up.msg_key.clone(),
            Some(up.source_key.clone()),
            up.room_id.clone(),
            None,
            if up.role == "image" { 3 } else { 43 },
            0,
            att,
        ));
    }
    still_pending
}

/// Fast-path O(pending) targeted probe when no DB shard (including `hardlink.db`) changed:
/// avoids decrypting `hardlink.db` and avoids recursive `msg/`/`cache/` directory walks.
pub(super) fn check_pending_upgrades_targeted(
    wechat_dir: &Path,
    state: &mut CollectorState,
    v2_key: Option<[u8; 16]>,
    now_secs: i64,
    now_ms: i64,
    out: &mut ExtractOutput,
) {
    let deduped = drain_active_pending_upgrades(&mut state.pending_upgrades, now_ms);
    let mut xor_tail_opt: Option<Option<u8>> = state.cached_xor_tail.map(Some);
    let mut keep = Vec::new();
    for mut up in deduped {
        if up.role == "voice" {
            keep.push(up);
            continue;
        }
        if up.role == "file" {
            if !try_resolve_pending_file(&up, wechat_dir, None, now_secs, out) {
                keep.push(up);
            }
            continue;
        }
        let still_pending = probe_pending_media(
            &mut up,
            wechat_dir,
            v2_key,
            || *xor_tail_opt.get_or_insert_with(|| resolve_xor_tail_cached(wechat_dir, state)),
            now_secs,
            out,
        );
        if still_pending {
            keep.push(up);
        }
    }
    state.pending_upgrades = keep;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn check_pending_upgrades(
    state: &mut CollectorState,
    media_index: &mut LazyMediaIndex<'_>,
    voices: &mut LazyVoiceStore<'_>,
    v2_key: Option<[u8; 16]>,
    hardlink_changed: bool,
    full_rescan: bool,
    now_secs: i64,
    now_ms: i64,
    out: &mut ExtractOutput,
) -> Result<()> {
    let deduped = drain_active_pending_upgrades(&mut state.pending_upgrades, now_ms);
    let needed_voices: HashSet<i64> = deduped
        .iter()
        .filter(|u| u.role == "voice")
        .filter_map(|u| u.server_id)
        .filter(|&id| id > 0)
        .collect();
    if !needed_voices.is_empty() {
        voices.ensure_loaded_for(&needed_voices)?;
    }

    let mut keep = Vec::new();
    for mut up in deduped {
        if up.role == "voice" {
            if let Some(svrid) = up.server_id {
                if let Some(silk) = voices.get(svrid)? {
                    let sha = sha256_bytes(silk);
                    let len = silk.len() as u64;
                    out.staged_blobs
                        .entry(sha.clone())
                        .or_insert_with(|| silk.clone());
                    let att = AttachmentInput {
                        slot: up.slot.clone(),
                        role: "voice".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha),
                        thumb_sha256: None,
                        bytes: Some(len),
                        mime: Some("audio/silk".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    };
                    out.records.push(build_media_upgrade_message(
                        up.msg_key.clone(),
                        Some(up.source_key.clone()),
                        up.room_id.clone(),
                        Some(svrid),
                        34,
                        0,
                        att,
                    ));
                    continue;
                }
            }
            keep.push(up);
            continue;
        }

        if up.role == "file" {
            // Try O(1) targeted path first; only fall back to full dir index if already indexed or full rescan.
            let resolved = try_resolve_pending_file(&up, media_index.wechat_dir, None, now_secs, out)
                || {
                    if full_rescan {
                        media_index.ensure_dirs_indexed();
                    }
                    media_index.dirs_indexed
                        && try_resolve_pending_file(
                            &up,
                            media_index.wechat_dir,
                            Some(&media_index.files_by_name),
                            now_secs,
                            out,
                        )
                };
            if !resolved {
                keep.push(up);
            }
            continue;
        }

        let wechat_dir = media_index.wechat_dir;
        let mut still_pending = probe_pending_media(
            &mut up,
            wechat_dir,
            v2_key,
            || media_index.xor_tail(),
            now_secs,
            out,
        );
        if still_pending && (hardlink_changed || full_rescan) {
            media_index.ensure_hardlinks(voices.key_cache)?;
            let md5_key = up.media_md5.to_ascii_lowercase();
            let added = media_index
                .hardlink_map
                .get(&md5_key)
                .is_some_and(|hl_paths| append_unique_paths(&mut up.candidate_paths, hl_paths));
            if added {
                still_pending = probe_pending_media(
                    &mut up,
                    wechat_dir,
                    v2_key,
                    || media_index.xor_tail(),
                    now_secs,
                    out,
                );
            }
        }
        if still_pending && full_rescan {
            media_index.ensure_dirs_indexed();
            let md5_key = up.media_md5.to_ascii_lowercase();
            let added = media_index
                .hardlink_map
                .get(&md5_key)
                .is_some_and(|idx_paths| append_unique_paths(&mut up.candidate_paths, idx_paths));
            if added {
                still_pending = probe_pending_media(
                    &mut up,
                    wechat_dir,
                    v2_key,
                    || media_index.xor_tail(),
                    now_secs,
                    out,
                );
            }
        }
        if still_pending {
            keep.push(up);
        }
    }
    state.pending_upgrades = keep;
    Ok(())
}

/// Resolve and stage embedded media/file attachments referenced by a `(49, 19)` merged-forward XML
/// from macOS `msg/attach/.../Rec/`, `msg/record/`, `hardlink.db`, and `msg/file/`.
pub(crate) fn stage_macos_forwarded_media(
    xml: &str,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    files_by_name: &HashMap<String, PathBuf>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    staged: &mut HashMap<String, Vec<u8>>,
    attachments: &mut Vec<AttachmentInput>,
) {
    let refs = crate::wechat::rich::extract_forwarded_media_refs(xml);
    if refs.is_empty() {
        return;
    }

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (ref_idx, r) in refs.into_iter().enumerate() {
        let dedup_key = if !r.dataid.is_empty() {
            format!("id:{}", r.dataid.to_ascii_lowercase())
        } else if let Some(m) = &r.fullmd5 {
            format!("md5:{m}")
        } else if let Some(f) = &r.filename {
            format!("file:{f}")
        } else {
            continue;
        };
        if !seen.insert(dedup_key) {
            continue;
        }
        // Stable slot key anchored to the XML item's fixed index (`ref_idx`) rather than found
        // count, so late-downloaded earlier items never shift later items' slot names and misbind.
        let stable_slot = format!("fwd_{ref_idx}");

        let role = match r.datatype.as_str() {
            "2" => "image",
            "3" => "voice",
            "4" => "video",
            "8" => "file",
            _ => continue,
        };

        let mut cand_paths: Vec<PathBuf> = Vec::new();
        if let Some(m) = &r.fullmd5 {
            if let Some(ps) = hardlinks.get(m) {
                cand_paths.extend(ps.iter().cloned());
            }
        }
        if !r.dataid.is_empty() {
            if let Some(ps) = hardlinks.get(&r.dataid.to_ascii_lowercase()) {
                cand_paths.extend(ps.iter().cloned());
            }
        }
        if let Some(fname) = &r.filename {
            if let Some(fp) = files_by_name.get(fname) {
                cand_paths.push(fp.clone());
            }
        }

        let mut thumb_paths: Vec<PathBuf> = Vec::new();
        if let Some(tm) = &r.thumb_md5 {
            if let Some(ps) = hardlinks.get(tm) {
                thumb_paths.extend(ps.iter().cloned());
            }
        }

        let mut best_orig: Option<PathBuf> = None;
        let mut best_thumb: Option<PathBuf> = None;
        for p in cand_paths {
            if !p.is_file() {
                continue;
            }
            let fl = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_thumb = fl.ends_with("_t.dat")
                || fl.ends_with("_b.dat")
                || fl.ends_with("_thumb.dat")
                || fl.ends_with("_thumb.jpg")
                || fl.ends_with("_t.jpg");
            if is_thumb {
                best_thumb.get_or_insert(p);
            } else if fl.ends_with("_h.dat") || best_orig.is_none() {
                best_orig = Some(p);
            }
        }
        for p in thumb_paths {
            if p.is_file() {
                best_thumb.get_or_insert(p);
            }
        }

        let load_file = |p: &Path, expect_image: bool, staged: &mut HashMap<String, Vec<u8>>|
            -> Option<(String, u64, Option<String>)> {
            let raw = fs::read(p).ok()?;
            if raw.is_empty() {
                return None;
            }
            let fl = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let try_decode_img = expect_image
                || fl.ends_with(".dat")
                || fl.ends_with(".jpg")
                || fl.ends_with(".jpeg")
                || fl.ends_with(".png")
                || fl.ends_with(".gif")
                || fl.ends_with(".webp");
            let (bytes, mime) = if try_decode_img {
                if let Ok((dec, m)) = decode_dat(&raw, v2_key, xor_tail) {
                    (dec, Some(m.to_string()))
                } else if expect_image {
                    return None;
                } else {
                    (raw, guess_forwarded_mime(&fl))
                }
            } else {
                (raw, guess_forwarded_mime(&fl))
            };
            let sha = sha256_bytes(&bytes);
            let len = bytes.len() as u64;
            staged.entry(sha.clone()).or_insert(bytes);
            Some((sha, len, mime))
        };

        // Keep `dataid` in `filename` when available so Web ForwardPopover binds the attachment inline
        let att_name = if !r.dataid.is_empty() {
            Some(r.dataid.clone())
        } else {
            r.filename.clone()
        };

        let thumb_sha = best_thumb
            .as_deref()
            .and_then(|tp| load_file(tp, true, staged).map(|(s, _, _)| s));

        if let Some(op) = best_orig {
            if let Some((sha, len, mime)) = load_file(&op, role == "image", staged) {
                attachments.push(AttachmentInput {
                    slot: stable_slot.clone(),
                    role: role.into(),
                    quality: "original".into(),
                    blob_sha256: Some(sha),
                    thumb_sha256: thumb_sha,
                    bytes: Some(len),
                    mime,
                    filename: att_name,
                    duration_ms: None,
                    width: None,
                    height: None,
                });
                continue;
            }
        }

        if let Some(ts) = thumb_sha {
            let tlen = staged.get(&ts).map(|b| b.len() as u64);
            attachments.push(AttachmentInput {
                slot: stable_slot,
                role: role.into(),
                quality: "thumb".into(),
                blob_sha256: Some(ts.clone()),
                thumb_sha256: Some(ts),
                bytes: tlen,
                mime: Some("image/jpeg".into()),
                filename: att_name,
                duration_ms: None,
                width: None,
                height: None,
            });
        }
    }
}

fn guess_forwarded_mime(fl: &str) -> Option<String> {
    if fl.ends_with(".mp4") {
        Some("video/mp4".into())
    } else if fl.ends_with(".mov") {
        Some("video/quicktime".into())
    } else if fl.ends_with(".pdf") {
        Some("application/pdf".into())
    } else if fl.ends_with(".wav") {
        Some("audio/wav".into())
    } else if fl.ends_with(".mp3") {
        Some("audio/mpeg".into())
    } else {
        None
    }
}

pub(crate) fn resolve_media_attachment(
    md5: &str,
    role: &str,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    staged: &mut HashMap<String, Vec<u8>>,
) -> (AttachmentInput, bool) {
    let paths = hardlinks
        .get(&md5.to_ascii_lowercase())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    resolve_media_attachment_paths(role, paths, v2_key, xor_tail, staged)
}

pub(super) fn resolve_media_attachment_paths(
    role: &str,
    paths: &[PathBuf],
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    staged: &mut HashMap<String, Vec<u8>>,
) -> (AttachmentInput, bool) {
    let mut best_orig: Option<PathBuf> = None;
    let mut best_thumb: Option<PathBuf> = None;

    for p in paths {
        if !p.is_file() {
            continue;
        }
        let fname_lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_thumb_name = fname_lower.ends_with("_t.dat")
            || fname_lower.ends_with("_b.dat")
            || fname_lower.ends_with("_thumb.jpg")
            || (role == "video"
                && (fname_lower.ends_with(".jpg")
                    || fname_lower.ends_with(".jpeg")
                    || fname_lower.ends_with(".png")
                    || fname_lower.ends_with(".dat")));
        if is_thumb_name {
            best_thumb.get_or_insert_with(|| p.clone());
        } else if fname_lower.ends_with("_h.dat")
            || (role == "video" && fname_lower.ends_with(".mp4"))
            || best_orig.is_none()
        {
            best_orig = Some(p.clone());
        }
    }

    let load = |p: &Path, staged: &mut HashMap<String, Vec<u8>>| -> Option<(String, u64, String)> {
        if !is_file_stable_for_ingest(p) {
            return None;
        }
        let raw = fs::read(p).ok()?;
        let fname_lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_img_file = role == "image"
            || fname_lower.ends_with(".dat")
            || fname_lower.ends_with(".jpg")
            || fname_lower.ends_with(".jpeg")
            || fname_lower.ends_with(".png")
            || raw.starts_with(&[0xFF, 0xD8, 0xFF])
            || raw.starts_with(&[0x89, 0x50, 0x4E, 0x47])
            || raw.starts_with(b"GIF8")
            || (raw.len() >= 12 && &raw[..4] == b"RIFF" && &raw[8..12] == b"WEBP");
        let (bytes, mime) = if is_img_file {
            decode_dat(&raw, v2_key, xor_tail).ok()?
        } else {
            if fname_lower.ends_with(".mp4") && !is_complete_mp4(&raw) {
                return None;
            }
            (raw, "video/mp4")
        };
        let sha = sha256_bytes(&bytes);
        let len = bytes.len() as u64;
        staged.entry(sha.clone()).or_insert(bytes);
        Some((sha, len, mime.to_string()))
    };

    if let Some(op) = best_orig {
        if let Some((sha, len, mime)) = load(&op, staged) {
            // Guard: if a video candidate actually decoded as an image cover, treat it as `thumb`.
            if role == "video" && mime.starts_with("image/") {
                return (
                    AttachmentInput {
                        slot: "main".into(),
                        role: role.into(),
                        quality: "thumb".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: Some(sha),
                        bytes: Some(len),
                        mime: Some(mime),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    },
                    true,
                );
            }
            let thumb_sha = best_thumb.and_then(|tp| load(&tp, staged).map(|(s, _, _)| s));
            return (
                AttachmentInput {
                    slot: "main".into(),
                    role: role.into(),
                    quality: "original".into(),
                    blob_sha256: Some(sha),
                    thumb_sha256: thumb_sha,
                    bytes: Some(len),
                    mime: Some(mime),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                },
                false,
            );
        }
    }
    if let Some(tp) = best_thumb {
        if let Some((sha, len, mime)) = load(&tp, staged) {
            return (
                AttachmentInput {
                    slot: "main".into(),
                    role: role.into(),
                    quality: "thumb".into(),
                    blob_sha256: Some(sha.clone()),
                    thumb_sha256: Some(sha),
                    bytes: Some(len),
                    mime: Some(mime),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                },
                true, // track 30-day upgrade to original
            );
        }
    }
    (
        AttachmentInput {
            slot: "main".into(),
            role: role.into(),
            quality: "none".into(),
            blob_sha256: None,
            thumb_sha256: None,
            bytes: None,
            mime: None,
            filename: None,
            duration_ms: None,
            width: None,
            height: None,
        },
        true, // track 30-day appearance of thumbnail/original
    )
}
