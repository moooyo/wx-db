//! Pending media resolution, historical media auto-upgrade, hardlink/voice WAL polling, and
//! attachment decoding helpers for [`RealtimeCollector`].

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::Result;

use wx_protocol::{now_ms, sha256_bytes, AttachmentInput, ThumbUpgradeMatch};

use crate::wechat::{
    extract::{push_hardlink_candidate_paths, resolve_media_attachment},
    media::decode_dat,
    normalize::{
        best_available_quality_for_role, build_media_upgrade_message, candidate_months,
        find_chat_file_targeted, is_complete_mp4, is_file_stable_for_ingest, media_quality_rank,
        targeted_media_candidates,
    },
    wal_btree::{SqlValue, WalDbReader},
};

use super::{RealtimeBlob, RealtimeCollector, RealtimeEvent, RealtimeEventKind};

const MAX_RECENT_VOICES: usize = 256;
const MAX_HARDLINK_PATHS: usize = 4096;
const MAX_THUMB_DIR_CACHE: usize = 256;
const MAX_REALTIME_FILE_BYTES: u64 = 128 * 1024 * 1024;
const HISTORICAL_CANDIDATE_TTL_MS: i64 = 5 * 60 * 1000;
const HISTORICAL_MTIME_WINDOW_MS: i64 = 5 * 60 * 1000;
const MAX_HISTORICAL_CANDIDATES: usize = 256;
const MAX_SETTLED_HISTORICAL_PATHS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileSizeStamp {
    size: u64,
    mtime_ns: u128,
}

#[derive(Debug, Clone)]
pub(super) struct HistoricalMediaCandidate {
    path: PathBuf,
    role: &'static str,
    stem: String,
    is_hd: bool,
    last_seen_stamp: Option<FileSizeStamp>,
    added_ms: i64,
    next_probe_ms: i64,
    expires_ms: i64,
}

/// Stabilized newly-downloaded local original media file whose sibling thumbnail SHA-256(s) are
/// ready to be checked against `/api/sync/attachments/upgrade-targets` before reading or uploading
/// the original file.
#[derive(Debug, Clone)]
pub struct ReadyHistoricalUpgrade {
    pub path: PathBuf,
    pub stamp: (u64, u128),
    pub role: String,
    pub is_hd: bool,
    pub thumb_sha256s: Vec<String>,
}

impl ReadyHistoricalUpgrade {
    /// Conservative lower bound of decoded image bytes for newly downloaded HD `_h.dat` files
    /// (subtracting the max 31-byte V1/V2 header + PKCS7 padding so an already-archived `_h.dat`
    /// never false-positives on itself).
    pub fn upgrade_candidate_bytes(&self) -> Option<u64> {
        if !self.is_hd {
            return None;
        }
        let lower = self.stamp.0.saturating_sub(32);
        (lower > 0).then_some(lower)
    }
}

pub(super) struct PendingMedia {
    pub(super) msg_key: String,
    pub(super) source_key: String,
    pub(super) room_id: String,
    pub(super) room_md5: String,
    pub(super) local_id: i64,
    pub(super) create_time: i64,
    pub(super) shard: String,
    pub(super) role: String,
    pub(super) media_md5: Option<String>,
    pub(super) filename: Option<String>,
    pub(super) current_quality: String,
    pub(super) last_seen_path: Option<(PathBuf, FileSizeStamp)>,
    pub(super) added_ms: i64,
    pub(super) added_tick: u64,
    pub(super) next_probe_ms: i64,
    pub(super) probe_count: u32,
    pub(super) expires_ms: i64,
}

fn next_media_backoff_ms(now: i64, added_ms: i64) -> i64 {
    let age = now.saturating_sub(added_ms);
    if age < 10_000 {
        1_000
    } else if age < 60_000 {
        5_000
    } else {
        15_000
    }
}

impl RealtimeCollector {
    /// Return the earliest timestamp (ms) at which any pending or historical media item is
    /// scheduled to be probed next, or `None` if no media items are waiting.
    pub fn next_pending_media_probe_ms(&self) -> Option<i64> {
        let pm = self.pending_media.iter().map(|p| p.next_probe_ms).min();
        let hm = self
            .historical_candidates
            .iter()
            .map(|c| c.next_probe_ms)
            .min();
        match (pm, hm) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub fn historical_candidate_count(&self) -> usize {
        self.historical_candidates.len()
    }

    /// Record a newly observed original media file path (`.mp4`, `_raw.mp4`, `.dat`, `_h.dat`)
    /// from FSEvents or `hardlink.db-wal` as a candidate for on-demand historical upgrade.
    ///
    /// When `require_recent_mtime` is true (used for `hardlink.db-wal` B-tree leaf-page reads),
    /// files whose `max(mtime, ctime)` is older than [`HISTORICAL_MTIME_WINDOW_MS`] are skipped
    /// with a single `stat()` call so co-located older leaf rows never trigger reads or network
    /// traffic while newly hardlinked cross-room files (which preserve an older `mtime` but have a
    /// fresh `ctime`) are still observed.
    pub fn observe_historical_media_path(
        &mut self,
        path: PathBuf,
        now: i64,
        require_recent_mtime: bool,
    ) {
        let Some((role, stem)) = classify_historical_media_path(&self.wechat_dir, &path) else {
            return;
        };
        if self.is_active_pending_md5(&stem) {
            return;
        }
        let Some((stamp, activity_ms)) = file_stamp_and_activity_ms(&path) else {
            return;
        };
        if stamp.size == 0 {
            return;
        }
        if require_recent_mtime && activity_ms < now.saturating_sub(HISTORICAL_MTIME_WINDOW_MS) {
            return;
        }
        if self.settled_historical_paths.get(&path) == Some(&stamp) {
            return;
        }
        if let Some(existing) = self.historical_candidates.iter_mut().find(|c| c.path == path) {
            existing.next_probe_ms = existing.next_probe_ms.min(now);
            existing.expires_ms = now + HISTORICAL_CANDIDATE_TTL_MS;
            return;
        }
        if self.historical_candidates.len() >= MAX_HISTORICAL_CANDIDATES {
            self.historical_candidates.remove(0);
        }
        let is_hd = is_hd_image_path(&path);
        self.historical_candidates.push(HistoricalMediaCandidate {
            path,
            role,
            stem,
            is_hd,
            last_seen_stamp: Some(stamp),
            added_ms: now,
            // Wait 1s before second stat() so in-progress downloads stabilize before hashing thumbs.
            next_probe_ms: now + 1_000,
            expires_ms: now + HISTORICAL_CANDIDATE_TTL_MS,
        });
    }

    fn is_active_pending_md5(&self, stem: &str) -> bool {
        self.pending_media.iter().any(|pm| {
            pm.media_md5
                .as_deref()
                .is_some_and(|m| m.eq_ignore_ascii_case(stem))
        })
    }

    /// Probe due historical media candidates whose `(size, mtime)` has stabilized, read ONLY their
    /// tiny sibling thumbnail(s) (`_thumb.jpg` / `_t.dat`), and return ready thumbnail hashes to
    /// query against `/api/sync/attachments/upgrade-targets`.
    pub fn drain_ready_historical_candidates(&mut self, now: i64) -> Vec<ReadyHistoricalUpgrade> {
        if self.historical_candidates.is_empty() {
            return Vec::new();
        }
        let mut ready = Vec::new();
        let mut keep = Vec::with_capacity(self.historical_candidates.len());
        let pending = std::mem::take(&mut self.historical_candidates);

        for mut cand in pending {
            if now >= cand.expires_ms {
                continue;
            }
            if self.is_active_pending_md5(&cand.stem) {
                continue;
            }
            if now < cand.next_probe_ms {
                keep.push(cand);
                continue;
            }
            let Some(stamp) = file_size_stamp(&cand.path) else {
                cand.next_probe_ms = now + next_media_backoff_ms(now, cand.added_ms);
                keep.push(cand);
                continue;
            };
            if stamp.size == 0 || stamp.size > MAX_REALTIME_FILE_BYTES {
                continue;
            }
            if self.settled_historical_paths.get(&cand.path) == Some(&stamp) {
                continue;
            }
            if cand.last_seen_stamp != Some(stamp) || !is_file_stable_for_ingest(&cand.path) {
                cand.last_seen_stamp = Some(stamp);
                cand.next_probe_ms = now + next_media_backoff_ms(now, cand.added_ms);
                keep.push(cand);
                continue;
            }

            let thumb_shas = compute_sibling_thumb_shas_with_keys(
                &cand.path,
                cand.role,
                &cand.stem,
                self.v2_key,
                self.xor_tail,
            );
            if thumb_shas.is_empty() {
                self.mark_historical_settled(&cand.path, (stamp.size, stamp.mtime_ns));
                continue;
            }
            ready.push(ReadyHistoricalUpgrade {
                path: cand.path,
                stamp: (stamp.size, stamp.mtime_ns),
                role: cand.role.to_string(),
                is_hd: cand.is_hd,
                thumb_sha256s: thumb_shas,
            });
        }

        self.historical_candidates = keep;
        ready
    }

    /// Record `(path, stamp)` as settled in bounded RAM cache so repeat WAL/FSEvents notifications
    /// perform zero reads, zero network requests, and zero server writes.
    pub fn mark_historical_settled(&mut self, path: &Path, stamp: (u64, u128)) {
        let fs_stamp = FileSizeStamp {
            size: stamp.0,
            mtime_ns: stamp.1,
        };
        let key = path.to_path_buf();
        if !self.settled_historical_paths.contains_key(&key) {
            while self.settled_historical_paths.len() >= MAX_SETTLED_HISTORICAL_PATHS {
                if let Some(evict) = self.settled_historical_order.pop_front() {
                    self.settled_historical_paths.remove(&evict);
                } else {
                    break;
                }
            }
            self.settled_historical_order.push_back(key.clone());
        }
        self.settled_historical_paths.insert(key, fs_stamp);
    }

    /// Re-queue a historical candidate after a transient server lookup error without marking it
    /// settled.
    pub fn requeue_historical_candidate(&mut self, item: ReadyHistoricalUpgrade, now: i64) {
        let Some((role, stem)) = classify_historical_media_path(&self.wechat_dir, &item.path) else {
            return;
        };
        if self.historical_candidates.iter().any(|c| c.path == item.path) {
            return;
        }
        if self.historical_candidates.len() >= MAX_HISTORICAL_CANDIDATES {
            return;
        }
        self.historical_candidates.push(HistoricalMediaCandidate {
            path: item.path,
            role,
            stem,
            is_hd: item.is_hd,
            last_seen_stamp: Some(FileSizeStamp {
                size: item.stamp.0,
                mtime_ns: item.stamp.1,
            }),
            added_ms: now,
            next_probe_ms: now + 10_000,
            expires_ms: now + HISTORICAL_CANDIDATE_TTL_MS,
        });
    }

    /// Read and validate the local original file ONLY for confirmed server upgrade targets and
    /// materialize `MediaUpgrade` events carrying a single shared `RealtimeBlob`.
    pub fn materialize_historical_upgrades(
        &self,
        ready: &ReadyHistoricalUpgrade,
        matches: &[ThumbUpgradeMatch],
        now: i64,
    ) -> Vec<RealtimeEvent> {
        if matches.is_empty() {
            return Vec::new();
        }
        let Ok(md) = fs::metadata(&ready.path) else {
            return Vec::new();
        };
        if md.len() == 0 || md.len() > MAX_REALTIME_FILE_BYTES {
            return Vec::new();
        }
        let Ok(raw) = fs::read(&ready.path) else {
            return Vec::new();
        };
        let (bytes, mime): (Vec<u8>, String) = if ready.role == "video" {
            if !is_complete_mp4(&raw) {
                return Vec::new();
            }
            (raw, "video/mp4".to_string())
        } else {
            let Ok((decoded, dec_mime)) = decode_dat(&raw, self.v2_key, self.xor_tail) else {
                return Vec::new();
            };
            (decoded, dec_mime.to_string())
        };

        let sha = sha256_bytes(&bytes);
        let len = bytes.len() as u64;
        let applicable: Vec<&ThumbUpgradeMatch> = matches
            .iter()
            .filter(|m| is_upgrade_applicable(m, &sha, len))
            .collect();
        if applicable.is_empty() {
            return Vec::new();
        }

        let mut blob_opt = Some(RealtimeBlob {
            sha256: sha.clone(),
            bytes: bytes.len(),
            mime: Some(mime.clone()),
            data: bytes,
        });

        let mut events = Vec::with_capacity(applicable.len());
        for m in applicable {
            let att = AttachmentInput {
                slot: m.slot.clone(),
                role: m.role.clone(),
                quality: "original".into(),
                blob_sha256: Some(sha.clone()),
                thumb_sha256: Some(m.thumb_sha256.clone()),
                bytes: Some(len),
                mime: Some(mime.clone()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            };
            events.push(RealtimeEvent {
                kind: RealtimeEventKind::MediaUpgrade,
                observed_ms: now,
                shard: "historical".into(),
                record: build_media_upgrade_message(
                    m.msg_key.clone(),
                    m.source_key.clone(),
                    m.room_id.clone(),
                    None,
                    m.msg_type,
                    0,
                    att,
                ),
                blobs: blob_opt.take().into_iter().collect(),
            });
        }
        events
    }

    pub(super) fn poll_hardlinks(&mut self, now: i64) {
        let mut new_entries: Vec<(String, PathBuf)> = Vec::new();
        {
            let Some(r) = self.hardlink_reader.as_mut() else {
                return;
            };
            let Ok(commits) = r.poll_commits() else {
                return;
            };
            for commit in commits {
                if r.apply_commit(&commit).is_err() {
                    continue;
                }
                if commit.checkpoint_reset {
                    load_dir2id_from_reader(r, &mut self.hardlink_dirs);
                }
                for &pgno in &commit.changed_pages {
                    let Some(tbl) = r.table_for_page(pgno).map(str::to_string) else {
                        continue;
                    };
                    if tbl.eq_ignore_ascii_case("dir2id") {
                        load_dir2id_from_reader(r, &mut self.hardlink_dirs);
                        continue;
                    }
                    if !(tbl.starts_with("image_hardlink_info_")
                        || tbl.starts_with("video_hardlink_info_")
                        || tbl.starts_with("file_hardlink_info_"))
                    {
                        continue;
                    }
                    let Some(schema) = r.schema(&tbl).cloned() else {
                        continue;
                    };
                    let Ok(rows) = r.read_leaf_page_rows(pgno, &schema) else {
                        continue;
                    };
                    let md5_col = schema.col_index("md5");
                    let fname_col = schema.col_index("file_name");
                    let d1_col = schema.col_index("dir1");
                    let d2_col = schema.col_index("dir2");
                    for row in rows {
                        let Some(md5) = row.get(md5_col).and_then(SqlValue::as_str) else {
                            continue;
                        };
                        let Some(fname) = row.get(fname_col).and_then(SqlValue::as_str) else {
                            continue;
                        };
                        let d1 = row
                            .get(d1_col)
                            .and_then(SqlValue::as_i64)
                            .and_then(|id| self.hardlink_dirs.get(&id))
                            .map(String::as_str);
                        let d2 = row
                            .get(d2_col)
                            .and_then(SqlValue::as_i64)
                            .and_then(|id| self.hardlink_dirs.get(&id))
                            .map(String::as_str);
                        let key = md5.to_ascii_lowercase();
                        let mut paths = Vec::with_capacity(2);
                        push_hardlink_candidate_paths(
                            &self.wechat_dir,
                            &tbl,
                            d1,
                            d2,
                            fname,
                            &mut paths,
                        );
                        for p in paths {
                            new_entries.push((key.clone(), p));
                        }
                    }
                }
            }
        }

        let mut touched_md5s: HashSet<String> = HashSet::new();
        let mut hist_paths: Vec<PathBuf> = Vec::new();
        for (key, path) in new_entries {
            if !self.hardlink_paths.contains_key(&key) {
                while self.hardlink_paths.len() >= MAX_HARDLINK_PATHS {
                    if let Some(evict) = self.hardlink_path_order.pop_front() {
                        self.hardlink_paths.remove(&evict);
                    } else {
                        break;
                    }
                }
                self.hardlink_path_order.push_back(key.clone());
            }
            let entry = self.hardlink_paths.entry(key.clone()).or_default();
            if !entry.contains(&path) {
                entry.push(path.clone());
                touched_md5s.insert(key);
            }
            hist_paths.push(path);
        }
        // Immediately wake any pending media items whose MD5 just appeared in hardlink.db-wal.
        if !touched_md5s.is_empty() {
            for pm in &mut self.pending_media {
                if let Some(ref md5) = pm.media_md5 {
                    if touched_md5s.contains(&md5.to_ascii_lowercase()) {
                        pm.next_probe_ms = 0;
                    }
                }
            }
        }
        // Also observe recently-written original media paths (filtered by mtime) so historical
        // videos/images downloaded on demand outside the 10m/30d windows are auto-upgraded.
        for path in hist_paths {
            self.observe_historical_media_path(path, now, true);
        }
    }

    pub(super) fn cache_recent_voice(&mut self, svr_id: i64, bytes: Vec<u8>) -> bool {
        if self.recent_voices.contains_key(&svr_id) {
            return false;
        }
        while self.recent_voices.len() >= MAX_RECENT_VOICES {
            if let Some(evict_k) = self.recent_voice_order.pop_front() {
                self.recent_voices.remove(&evict_k);
            } else {
                break;
            }
        }
        self.recent_voices.insert(svr_id, bytes);
        self.recent_voice_order.push_back(svr_id);
        true
    }

    pub(super) fn resolve_pending_voices(
        &mut self,
        newly_arrived_svrs: &[i64],
        now: i64,
        events: &mut Vec<RealtimeEvent>,
    ) {
        for &svr_id in newly_arrived_svrs {
            if let Some(pv) = self.pending_voices.remove(&svr_id) {
                if let Some(silk) = self.recent_voices.get(&svr_id) {
                    let sha = sha256_bytes(silk);
                    let len = silk.len();
                    let att = AttachmentInput {
                        slot: "main".into(),
                        role: "voice".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: None,
                        bytes: Some(len as u64),
                        mime: Some("audio/silk".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    };
                    events.push(RealtimeEvent {
                        kind: RealtimeEventKind::MediaUpgrade,
                        observed_ms: now,
                        shard: pv.shard,
                        record: build_media_upgrade_message(
                            pv.msg_key,
                            Some(pv.source_key),
                            pv.room_id,
                            Some(svr_id),
                            34,
                            0,
                            att,
                        ),
                        blobs: vec![RealtimeBlob {
                            sha256: sha,
                            bytes: len,
                            mime: Some("audio/silk".into()),
                            data: silk.clone(),
                        }],
                    });
                }
            }
        }
    }

    pub(super) fn poll_media_shards(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        let names: Vec<String> = self.media_readers.keys().cloned().collect();
        let mut newly_arrived_svrs: Vec<i64> = Vec::new();

        for name in names {
            let mut extracted_voices: Vec<(i64, Vec<u8>)> = Vec::new();
            {
                let Some(r) = self.media_readers.get_mut(&name) else {
                    continue;
                };
                let Ok(commits) = r.poll_commits() else {
                    continue;
                };
                for commit in commits {
                    if r.apply_commit(&commit).is_err() {
                        continue;
                    }
                    let Some(schema) = r.schema("VoiceInfo").cloned() else {
                        continue;
                    };
                    let svr_col = schema.col_index("svr_id");
                    let data_col = schema.col_index("voice_data");

                    let mut candidate_rows = Vec::new();
                    let read_res: Result<()> = (|| {
                        if commit.checkpoint_reset && commit.changed_pages.is_empty() {
                            candidate_rows.extend(r.read_rightmost_leaf_rows("VoiceInfo")?);
                        } else {
                            for &pgno in &commit.changed_pages {
                                if r.table_for_page(pgno) == Some("VoiceInfo") {
                                    candidate_rows.extend(r.read_leaf_page_rows(pgno, &schema)?);
                                }
                            }
                        }
                        Ok(())
                    })();
                    if read_res.is_err() {
                        r.reset_poll();
                        break;
                    }

                    for row in candidate_rows {
                        let Some(svr_id) = row.get(svr_col).and_then(SqlValue::as_i64) else {
                            continue;
                        };
                        let Some(bytes) = row.get(data_col).and_then(SqlValue::as_bytes) else {
                            continue;
                        };
                        if svr_id <= 0 || bytes.is_empty() {
                            continue;
                        }
                        extracted_voices.push((svr_id, bytes.to_vec()));
                    }
                }
            }
            for (svr_id, bytes) in extracted_voices {
                if self.cache_recent_voice(svr_id, bytes) {
                    newly_arrived_svrs.push(svr_id);
                }
            }
        }

        self.resolve_pending_voices(&newly_arrived_svrs, now, events);
    }

    pub(super) fn register_pending_media(&mut self, item: PendingMedia) {
        if let Some(existing) = self
            .pending_media
            .iter_mut()
            .find(|p| p.source_key == item.source_key && p.role == item.role)
        {
            existing.msg_key = item.msg_key;
            if media_quality_rank(&item.current_quality)
                > media_quality_rank(&existing.current_quality)
            {
                existing.current_quality = item.current_quality;
            }
            existing.expires_ms = existing.expires_ms.max(item.expires_ms);
            return;
        }
        self.pending_media.push(item);
    }

    pub(super) fn poll_pending_media(&mut self, now: i64, events: &mut Vec<RealtimeEvent>) {
        let mut keep = Vec::with_capacity(self.pending_media.len());
        let pending = std::mem::take(&mut self.pending_media);

        for mut item in pending {
            if item.expires_ms <= now {
                continue;
            }
            let cur_rank = media_quality_rank(&item.current_quality);
            if cur_rank >= 2 {
                continue;
            }
            // Items registered earlier in this exact tick were already probed in emit_parsed_row;
            // keep next_probe_ms = 0 so the very next poll tick probes them immediately.
            if item.added_tick == self.poll_tick {
                keep.push(item);
                continue;
            }
            if now < item.next_probe_ms {
                keep.push(item);
                continue;
            }

            if item.role == "file" {
                let mut observed_new_stamp = false;
                if let Some(ref fname) = item.filename {
                    if let Some(path) =
                        find_chat_file_targeted(&self.wechat_dir, fname, item.create_time, now / 1000)
                    {
                        if let Some(stamp) = file_size_stamp(&path) {
                            if stamp.size > 0 && stamp.size <= MAX_REALTIME_FILE_BYTES {
                                // Require 2 consecutive matching (size, mtime) ticks so we never
                                // read a half-downloaded file.
                                if item.last_seen_path.as_ref() == Some(&(path.clone(), stamp)) {
                                    if let Ok(bytes) = fs::read(&path) {
                                        let sha = sha256_bytes(&bytes);
                                        let len = bytes.len();
                                        let att = AttachmentInput {
                                            slot: "main".into(),
                                            role: "file".into(),
                                            quality: "original".into(),
                                            blob_sha256: Some(sha.clone()),
                                            thumb_sha256: None,
                                            bytes: Some(len as u64),
                                            mime: None,
                                            filename: Some(fname.clone()),
                                            duration_ms: None,
                                            width: None,
                                            height: None,
                                        };
                                        events.push(RealtimeEvent {
                                            kind: RealtimeEventKind::MediaUpgrade,
                                            observed_ms: now,
                                            shard: item.shard.clone(),
                                            record: build_media_upgrade_message(
                                                item.msg_key.clone(),
                                                Some(item.source_key.clone()),
                                                item.room_id.clone(),
                                                None,
                                                49,
                                                6,
                                                att,
                                            ),
                                            blobs: vec![RealtimeBlob {
                                                sha256: sha,
                                                bytes: len,
                                                mime: None,
                                                data: bytes,
                                            }],
                                        });
                                        continue;
                                    }
                                } else {
                                    item.last_seen_path = Some((path, stamp));
                                    observed_new_stamp = true;
                                }
                            }
                        }
                    }
                }
                if observed_new_stamp {
                    // File just appeared/changed: probe promptly on next tick for stability confirmation.
                    item.next_probe_ms = 0;
                } else {
                    item.probe_count = item.probe_count.saturating_add(1);
                    item.next_probe_ms = now + next_media_backoff_ms(now, item.added_ms);
                }
                keep.push(item);
                continue;
            }

            let Some(ref md5) = item.media_md5 else {
                continue;
            };
            let candidates =
                self.candidate_media_paths(&item.room_md5, item.create_time, &item.role, md5);
            // Pre-check available quality via cheap stat() calls BEFORE reading/decrypting any
            // .dat file so waiting thumbnails never trigger a 250ms AES-128-ECB re-decrypt storm!
            let avail_rank = best_available_quality_for_role(&candidates, &item.role);

            let mut blobs_map: HashMap<String, Vec<u8>> = HashMap::new();
            let (mut att, still_pending) = if avail_rank > cur_rank {
                // For videos (.mp4), require size/mtime stability on the original mp4 candidate.
                if item.role == "video" && avail_rank >= 2 {
                    if let Some(mp4) = candidates.iter().find(|p| {
                        p.is_file()
                            && p.extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                    }) {
                        if let Some(stamp) = file_size_stamp(mp4) {
                            if item.last_seen_path.as_ref() != Some(&(mp4.clone(), stamp)) {
                                item.last_seen_path = Some((mp4.clone(), stamp));
                                item.next_probe_ms = 0;
                                keep.push(item);
                                continue;
                            }
                        }
                    }
                }
                let mut local_hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
                local_hl.insert(md5.to_ascii_lowercase(), candidates);
                resolve_media_attachment(
                    md5,
                    &item.role,
                    &local_hl,
                    self.v2_key,
                    self.xor_tail,
                    &mut blobs_map,
                )
            } else {
                (
                    AttachmentInput {
                        slot: "main".into(),
                        role: item.role.clone(),
                        quality: item.current_quality.clone(),
                        blob_sha256: None,
                        thumb_sha256: None,
                        bytes: None,
                        mime: None,
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    },
                    true,
                )
            };

            if att.blob_sha256.is_none() && cur_rank == 0 {
                if let Some((sha, len, bytes)) =
                    self.probe_cache_thumb(&item.room_md5, item.local_id, item.create_time)
                {
                    blobs_map.entry(sha.clone()).or_insert(bytes);
                    att = AttachmentInput {
                        slot: "main".into(),
                        role: item.role.clone(),
                        quality: "thumb".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: Some(sha),
                        bytes: Some(len),
                        mime: Some("image/jpeg".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    };
                }
            }

            if media_quality_rank(&att.quality) > cur_rank {
                item.current_quality = att.quality.clone();
                item.next_probe_ms = 0;
                item.probe_count = 0;
                let mime_hint = att.mime.clone();
                let blobs: Vec<RealtimeBlob> = blobs_map
                    .into_iter()
                    .map(|(sha, data)| RealtimeBlob {
                        bytes: data.len(),
                        mime: mime_hint.clone(),
                        sha256: sha,
                        data,
                    })
                    .collect();
                events.push(RealtimeEvent {
                    kind: RealtimeEventKind::MediaUpgrade,
                    observed_ms: now,
                    shard: item.shard.clone(),
                    record: build_media_upgrade_message(
                        item.msg_key.clone(),
                        Some(item.source_key.clone()),
                        item.room_id.clone(),
                        None,
                        if item.role == "image" { 3 } else { 43 },
                        0,
                        att,
                    ),
                    blobs,
                });
            } else {
                item.probe_count = item.probe_count.saturating_add(1);
                item.next_probe_ms = now + next_media_backoff_ms(now, item.added_ms);
            }

            if still_pending && media_quality_rank(&item.current_quality) < 2 {
                keep.push(item);
            }
        }

        self.pending_media = keep;
    }

    /// Build exact O(1) candidate paths for an image or video without scanning `msg/`.
    pub(super) fn candidate_media_paths(
        &self,
        room_md5: &str,
        create_time: i64,
        role: &str,
        md5: &str,
    ) -> Vec<PathBuf> {
        let key = md5.to_ascii_lowercase();
        let extra = self
            .hardlink_paths
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        targeted_media_candidates(
            &self.wechat_dir,
            room_md5,
            create_time,
            now_ms() / 1000,
            role,
            md5,
            extra,
        )
    }

    pub(super) fn probe_cache_thumb(
        &mut self,
        room_md5: &str,
        local_id: i64,
        create_time: i64,
    ) -> Option<(String, u64, Vec<u8>)> {
        let months = candidate_months(create_time, now_ms() / 1000);
        let prefix = format!("{local_id}_");
        for ym in &months {
            let dir = self
                .wechat_dir
                .join("cache")
                .join(ym)
                .join("Message")
                .join(room_md5)
                .join("Thumb");
            let Ok(md) = fs::metadata(&dir) else {
                continue;
            };
            let mtime_ns = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let needs_refresh = self
                .thumb_dir_cache
                .get(&dir)
                .is_none_or(|(cached_mt, _)| *cached_mt != mtime_ns);
            if needs_refresh {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut files = Vec::new();
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_file() {
                        files.push(p);
                    }
                }
                if self.thumb_dir_cache.len() >= MAX_THUMB_DIR_CACHE
                    && !self.thumb_dir_cache.contains_key(&dir)
                {
                    self.thumb_dir_cache.clear();
                }
                self.thumb_dir_cache.insert(dir.clone(), (mtime_ns, files));
            }
            if let Some((_, files)) = self.thumb_dir_cache.get(&dir) {
                for p in files {
                    let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    if fname.starts_with(&prefix) {
                        if let Ok(raw) = fs::read(p) {
                            if raw.len() >= 16 {
                                let bytes = decode_dat(&raw, self.v2_key, self.xor_tail)
                                    .map(|(b, _)| b)
                                    .unwrap_or(raw);
                                let sha = sha256_bytes(&bytes);
                                let len = bytes.len() as u64;
                                return Some((sha, len, bytes));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    pub(super) fn probe_chat_file(&self, filename: &str, create_time: i64) -> Option<(String, u64, Vec<u8>)> {
        let p = find_chat_file_targeted(&self.wechat_dir, filename, create_time, now_ms() / 1000)?;
        if !is_file_stable_for_ingest(&p) {
            return None;
        }
        let md = fs::metadata(&p).ok()?;
        if md.len() == 0 || md.len() > MAX_REALTIME_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(&p).ok()?;
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            && !is_complete_mp4(&bytes)
        {
            return None;
        }
        let sha = sha256_bytes(&bytes);
        let len = bytes.len() as u64;
        Some((sha, len, bytes))
    }

    pub(super) fn index_single_rec_dir(
        &self,
        room_md5: &str,
        local_id: i64,
        create_time: i64,
    ) -> (HashMap<String, Vec<PathBuf>>, HashMap<String, PathBuf>) {
        let mut hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut files: HashMap<String, PathBuf> = HashMap::new();
        for ym in candidate_months(create_time, now_ms() / 1000) {
            let rec_dir = self
                .wechat_dir
                .join("msg/attach")
                .join(room_md5)
                .join(&ym)
                .join("Rec")
                .join(local_id.to_string());
            if !rec_dir.is_dir() {
                continue;
            }
            let mut stack = vec![rec_dir];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                for ent in entries.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                            files.entry(fname.to_string()).or_insert_with(|| p.clone());
                            let stem = fname
                                .strip_suffix("_h.dat")
                                .or_else(|| fname.strip_suffix("_t.dat"))
                                .or_else(|| fname.strip_suffix("_b.dat"))
                                .or_else(|| fname.strip_suffix(".dat"))
                                .unwrap_or(fname)
                                .to_ascii_lowercase();
                            if !stem.is_empty() {
                                hl.entry(stem).or_default().push(p);
                            }
                        }
                    }
                }
            }
        }
        (hl, files)
    }
}

pub(super) fn load_dir2id_from_reader(reader: &mut WalDbReader, dirs: &mut HashMap<i64, String>) {
    let Some(schema) = reader.schema("dir2id").cloned() else {
        return;
    };
    let col = schema.col_index("username");
    if let Ok(rows) = reader.read_table_rows("dir2id") {
        for r in rows {
            if let Some(u) = r.get(col).and_then(SqlValue::as_str) {
                dirs.insert(r.rowid, u.to_string());
            }
        }
    }
}

pub(crate) fn is_hd_image_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().ends_with("_h.dat"))
}

pub(crate) fn is_upgrade_applicable(
    m: &ThumbUpgradeMatch,
    decoded_sha: &str,
    decoded_len: u64,
) -> bool {
    if m.blob_sha256.as_deref() == Some(decoded_sha) {
        return false;
    }
    if m.quality.as_deref() == Some("original")
        && m.blob_bytes.is_some_and(|existing| existing >= decoded_len)
    {
        return false;
    }
    true
}

pub(crate) fn compute_sibling_thumb_shas_with_keys(
    orig_path: &Path,
    role: &str,
    stem: &str,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
) -> Vec<String> {
    let mut out = Vec::new();
    for tp in sibling_thumb_paths(orig_path, role, stem) {
        if !tp.is_file() {
            continue;
        }
        let Ok(raw) = fs::read(&tp) else {
            continue;
        };
        if raw.len() < 16 || raw.len() as u64 > 8 * 1024 * 1024 {
            continue;
        }
        let decoded = if role == "image" {
            match decode_dat(&raw, v2_key, xor_tail) {
                Ok((bytes, _)) => bytes,
                Err(_) => continue,
            }
        } else {
            raw
        };
        let sha = sha256_bytes(&decoded);
        if !out.contains(&sha) {
            out.push(sha);
        }
    }
    out
}

fn file_size_stamp(p: &Path) -> Option<FileSizeStamp> {
    file_stamp_and_activity_ms(p).map(|(stamp, _)| stamp)
}

fn file_stamp_and_activity_ms(p: &Path) -> Option<(FileSizeStamp, i64)> {
    let md = fs::metadata(p).ok()?;
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mtime_ms = (mtime_ns / 1_000_000) as i64;
    #[cfg(unix)]
    let activity_ms = {
        use std::os::unix::fs::MetadataExt as _;
        let ctime_ms = md
            .ctime()
            .saturating_mul(1_000)
            .saturating_add(md.ctime_nsec() / 1_000_000);
        mtime_ms.max(ctime_ms)
    };
    #[cfg(not(unix))]
    let activity_ms = mtime_ms;

    Some((
        FileSizeStamp {
            size: md.len(),
            mtime_ns,
        },
        activity_ms,
    ))
}

/// Classify a path under `wechat_dir/msg/video/` or `wechat_dir/msg/attach/**/Img/` as an
/// original (non-thumbnail) video or image file, returning `(role, lowercase_stem)`.
pub(crate) fn classify_historical_media_path(
    wechat_dir: &Path,
    path: &Path,
) -> Option<(&'static str, String)> {
    let fname = path.file_name()?.to_str()?;
    let lower = fname.to_ascii_lowercase();
    if lower.starts_with('.') {
        return None;
    }

    let video_dir = wechat_dir.join("msg/video");
    if path.starts_with(&video_dir) {
        let stem = lower
            .strip_suffix("_raw.mp4")
            .or_else(|| lower.strip_suffix(".mp4"))?;
        if stem.is_empty() {
            return None;
        }
        return Some(("video", stem.to_string()));
    }

    let attach_dir = wechat_dir.join("msg/attach");
    if path.starts_with(&attach_dir) {
        if lower.ends_with("_t.dat") || lower.ends_with("_b.dat") {
            return None;
        }
        let in_img_dir = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("Img"));
        if !in_img_dir {
            return None;
        }
        let stem = lower
            .strip_suffix("_h.dat")
            .or_else(|| lower.strip_suffix(".dat"))?;
        if stem.is_empty() {
            return None;
        }
        return Some(("image", stem.to_string()));
    }

    None
}

fn sibling_thumb_paths(orig_path: &Path, role: &str, stem: &str) -> Vec<PathBuf> {
    let Some(dir) = orig_path.parent() else {
        return Vec::new();
    };
    if role == "video" {
        vec![
            dir.join(format!("{stem}_thumb.jpg")),
            dir.join(format!("{stem}.jpg")),
        ]
    } else {
        vec![
            dir.join(format!("{stem}_t.dat")),
            dir.join(format!("{stem}_b.dat")),
        ]
    }
}
