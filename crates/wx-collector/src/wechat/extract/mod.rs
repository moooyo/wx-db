//! Four-way incremental WeChat 4.2.1 extractor:
//! 1. `contact.db` + `session.db` + `head_image.db` (+ `md5(talker)` reverse map)
//! 2. `message_*.db` + `biz_message_*.db` (with 10-min / 50-row hot lookback + 60s deferral)
//! 3. `media_*.db` (`VoiceInfo` SILK blobs)
//! 4. `message_resource.db` + `hardlink.db` (media path resolution & `none`/`thumb` -> `original` upgrade)
mod aux_dbs;
mod media_upgrades;
mod messages;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};

pub use crate::wechat::normalize::md5_hex;
pub(crate) use crate::wechat::normalize::*;

pub(crate) use aux_dbs::push_hardlink_candidate_paths;
pub(crate) use media_upgrades::{resolve_media_attachment, stage_macos_forwarded_media};

use wx_protocol::{now_ms, IngestRecord};

use crate::wechat::{
    crypto::{open_decrypted_db_ro, DerivedKeyCache},
    media::{detect_xor_tail_key, discover_v2_aes_key},
    CollectorState, PendingUpgrade, ShardStamp, TableCursor,
};

use aux_dbs::{
    extract_contacts, extract_emoticons, extract_friend_requests, extract_head_images,
    extract_moment_notifications, extract_sessions, extract_solitaires, extract_transfers,
    load_emoticon_captions, load_hardlinks,
};
use media_upgrades::{
    check_pending_upgrades, check_pending_upgrades_targeted, index_msg_media_dirs,
    upsert_pending_upgrade,
};
#[cfg(test)]
use messages::extract_msg_table;
use messages::{populate_name2id, process_msg_rows, read_msg_table_rows, verify_msg_table_schema};

pub(super) const UPGRADE_WINDOW_MS: i64 = 30 * 24 * 3600 * 1000;

/// Lazy, filtered voice loader: avoids decrypting `media_*.db` on ticks with zero voice rows,
/// and when voices ARE needed, scans `media_*.db` newest-first and retains ONLY the requested
/// `server_id`s instead of loading all historical SILK audio across every shard into RAM.
pub(super) struct LazyVoiceStore<'a> {
    media_dbs: Vec<PathBuf>,
    raw_key: &'a [u8; 32],
    pub(super) key_cache: &'a mut DerivedKeyCache,
    voices: HashMap<i64, Vec<u8>>,
    checked_missing: HashSet<i64>,
}

impl<'a> LazyVoiceStore<'a> {
    fn new(
        media_dbs: Vec<PathBuf>,
        raw_key: &'a [u8; 32],
        key_cache: &'a mut DerivedKeyCache,
    ) -> Self {
        Self {
            media_dbs,
            raw_key,
            key_cache,
            voices: HashMap::new(),
            checked_missing: HashSet::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn from_map(
        voices: HashMap<i64, Vec<u8>>,
        raw_key: &'a [u8; 32],
        key_cache: &'a mut DerivedKeyCache,
    ) -> Self {
        Self {
            media_dbs: Vec::new(),
            raw_key,
            key_cache,
            voices,
            checked_missing: HashSet::new(),
        }
    }

    /// Query `media_*.db` shards (newest first) via VFS `WHERE svr_id IN (...)` so looking up a
    /// handful of voice IDs avoids decrypting every historical overflow audio blob in `VoiceInfo`.
    pub(super) fn ensure_loaded_for(&mut self, needed: &HashSet<i64>) -> Result<()> {
        let mut missing: HashSet<i64> = needed
            .iter()
            .copied()
            .filter(|id| *id > 0 && !self.voices.contains_key(id) && !self.checked_missing.contains(id))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        for media_db in self.media_dbs.iter().rev() {
            if missing.is_empty() {
                break;
            }
            let db_label = media_db
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let ids: Vec<i64> = missing.iter().copied().collect();
            let found = with_db_read_retry(&db_label, || {
                let conn = open_decrypted_db_ro(media_db, self.raw_key, self.key_cache)?;
                if !table_exists(&conn, "VoiceInfo")? {
                    return Ok(Vec::new());
                }
                let mut found = Vec::new();
                for chunk in ids.chunks(500) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(",");
                    let sql = format!(
                        "SELECT svr_id, voice_data FROM VoiceInfo WHERE svr_id IN ({placeholders}) AND voice_data IS NOT NULL"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
                    while let Some(r) = rows.next()? {
                        let svrid: i64 = r.get(0)?;
                        let bytes: Vec<u8> = r.get(1)?;
                        if svrid > 0 && !bytes.is_empty() {
                            found.push((svrid, bytes));
                        }
                    }
                }
                Ok(found)
            })?;
            for (svrid, bytes) in found {
                if missing.remove(&svrid) {
                    self.voices.insert(svrid, bytes);
                }
            }
        }
        self.checked_missing.extend(missing);
        Ok(())
    }

    pub(super) fn get(&mut self, server_id: i64) -> Result<Option<&Vec<u8>>> {
        if server_id <= 0 {
            return Ok(None);
        }
        if !self.voices.contains_key(&server_id) && !self.checked_missing.contains(&server_id) {
            let mut single = HashSet::with_capacity(1);
            single.insert(server_id);
            self.ensure_loaded_for(&single)?;
        }
        Ok(self.voices.get(&server_id))
    }
}

/// Read-only VFS `md5(username) -> username` loader (zero temp disk writes) used when
/// `contact.db` / `session.db` have not changed since the previous sync.
fn load_md5_map(
    db_path: &Path,
    tables_and_cols: &[(&str, &str)],
    raw_key: &[u8; 32],
    key_cache: &mut DerivedKeyCache,
    md5_to_room: &mut HashMap<String, String>,
) {
    let db_label = db_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let Ok(loaded) = with_db_read_retry(&db_label, || {
        let conn = open_decrypted_db_ro(db_path, raw_key, key_cache)?;
        let mut local = HashMap::new();
        for &(tbl, col) in tables_and_cols {
            if !table_exists(&conn, tbl)? || !column_exists(&conn, tbl, col)? {
                continue;
            }
            let mut stmt = conn.prepare(&format!(
                "SELECT \"{col}\" FROM \"{tbl}\" WHERE \"{col}\" IS NOT NULL"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                if let Ok(name) = r.get::<_, String>(0) {
                    if !name.is_empty() {
                        local.insert(md5_hex(&name), name);
                    }
                }
            }
        }
        Ok(local)
    }) else {
        return;
    };
    md5_to_room.extend(loaded);
}

pub struct ExtractOutput {
    pub records: Vec<IngestRecord>,
    pub staged_blobs: HashMap<String, Vec<u8>>,
    pub shards_scanned: usize,
    pub shards_skipped: usize,
}

/// Extract incremental records & decoded media bytes from a macOS WeChat 4.2.1 account directory.
///
/// Decrypted SQLite databases are opened strictly read-only via `wx-sqlcipher-vfs`
/// (`open_decrypted_db_ro`) with zero temporary disk writes.
pub fn extract_incremental(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state: &mut CollectorState,
    since_ts: Option<i64>,
) -> Result<ExtractOutput> {
    let mut key_cache = DerivedKeyCache::default();
    extract_incremental_with_key_cache(wechat_dir, wxid, raw_key, state, since_ts, &mut key_cache)
}

#[allow(dead_code)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct MediaScanStats {
    pub(super) dir_scans: usize,
    pub(super) hardlink_loads: usize,
    pub(super) xor_tail_scans: usize,
}

/// On-demand media directory & `hardlink.db` index scoped to a single extraction tick.
///
/// Keeps text-only ticks and targeted O(1) media hits completely free of `hardlink.db` decryption
/// and recursive `msg/` / `cache/*/Message/` directory walks, falling back lazily only on a miss.
pub(super) struct LazyMediaIndex<'a> {
    pub(super) wechat_dir: &'a Path,
    hardlink_db: PathBuf,
    raw_key: &'a [u8; 32],
    xor_tail: Option<Option<u8>>,
    hardlinks_loaded: bool,
    pub(super) dirs_indexed: bool,
    pub(super) hardlink_map: HashMap<String, Vec<PathBuf>>,
    pub(super) files_by_name: HashMap<String, PathBuf>,
    pub(super) msg_thumbs: HashMap<(String, i64), PathBuf>,
    stats: MediaScanStats,
}

impl<'a> LazyMediaIndex<'a> {
    fn new(
        wechat_dir: &'a Path,
        hardlink_db: PathBuf,
        raw_key: &'a [u8; 32],
        cached_xor_tail: Option<u8>,
    ) -> Self {
        Self {
            wechat_dir,
            hardlink_db,
            raw_key,
            xor_tail: cached_xor_tail.map(Some),
            hardlinks_loaded: false,
            dirs_indexed: false,
            hardlink_map: HashMap::new(),
            files_by_name: HashMap::new(),
            msg_thumbs: HashMap::new(),
            stats: MediaScanStats::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn empty(wechat_dir: &'a Path, raw_key: &'a [u8; 32]) -> Self {
        Self {
            wechat_dir,
            hardlink_db: PathBuf::new(),
            raw_key,
            xor_tail: Some(None),
            hardlinks_loaded: true,
            dirs_indexed: true,
            hardlink_map: HashMap::new(),
            files_by_name: HashMap::new(),
            msg_thumbs: HashMap::new(),
            stats: MediaScanStats::default(),
        }
    }

    pub(super) fn xor_tail(&mut self) -> Option<u8> {
        *self.xor_tail.get_or_insert_with(|| {
            self.stats.xor_tail_scans += 1;
            detect_xor_tail_key(&self.wechat_dir.join("msg/attach"))
        })
    }

    fn cached_xor_tail(&self) -> Option<u8> {
        self.xor_tail.flatten()
    }

    pub(super) fn ensure_hardlinks(&mut self, key_cache: &mut DerivedKeyCache) -> Result<()> {
        if self.hardlinks_loaded {
            return Ok(());
        }
        if !self.hardlink_db.exists() {
            self.hardlinks_loaded = true;
            return Ok(());
        }
        self.stats.hardlink_loads += 1;
        let loaded = with_db_read_retry("hardlink.db", || {
            let conn = open_decrypted_db_ro(&self.hardlink_db, self.raw_key, key_cache)?;
            let mut local_map = HashMap::new();
            load_hardlinks(&conn, self.wechat_dir, &mut local_map)?;
            Ok(local_map)
        })?;
        for (k, paths) in loaded {
            self.hardlink_map.entry(k).or_default().extend(paths);
        }
        self.hardlinks_loaded = true;
        Ok(())
    }

    pub(super) fn ensure_dirs_indexed(&mut self) {
        if self.dirs_indexed {
            return;
        }
        self.dirs_indexed = true;
        self.stats.dir_scans += 1;
        index_msg_media_dirs(
            self.wechat_dir,
            &mut self.hardlink_map,
            &mut self.files_by_name,
            &mut self.msg_thumbs,
        );
    }
}

/// Same as [`extract_incremental`], reusing a caller-owned warm [`DerivedKeyCache`] so repeated
/// periodic catch-up syncs inside `watch` skip PBKDF2-HMAC-SHA512 key derivation.
pub fn extract_incremental_with_key_cache(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state: &mut CollectorState,
    since_ts: Option<i64>,
    key_cache: &mut DerivedKeyCache,
) -> Result<ExtractOutput> {
    extract_incremental_with_progress(
        wechat_dir, wxid, raw_key, state, since_ts, key_cache, None,
    )
}

/// Same as [`extract_incremental_with_key_cache`], optionally reporting per-shard/DB extraction
/// progress to an in-memory [`crate::wechat::progress::SyncProgressReporter`].
pub fn extract_incremental_with_progress(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state: &mut CollectorState,
    since_ts: Option<i64>,
    key_cache: &mut DerivedKeyCache,
    progress: Option<&crate::wechat::progress::SyncProgressReporter>,
) -> Result<ExtractOutput> {
    extract_incremental_inner_with_progress(
        wechat_dir, wxid, raw_key, state, since_ts, key_cache, progress,
    )
    .map(|(out, _)| out)
}

#[cfg(test)]
pub(super) fn extract_incremental_inner(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state: &mut CollectorState,
    since_ts: Option<i64>,
    key_cache: &mut DerivedKeyCache,
) -> Result<(ExtractOutput, MediaScanStats)> {
    extract_incremental_inner_with_progress(
        wechat_dir, wxid, raw_key, state, since_ts, key_cache, None,
    )
}

pub(super) fn extract_incremental_inner_with_progress(
    wechat_dir: &Path,
    wxid: &str,
    raw_key: &[u8; 32],
    state: &mut CollectorState,
    since_ts: Option<i64>,
    key_cache: &mut DerivedKeyCache,
    progress: Option<&crate::wechat::progress::SyncProgressReporter>,
) -> Result<(ExtractOutput, MediaScanStats)> {
    let db_storage = wechat_dir.join("db_storage");
    ensure!(
        db_storage.is_dir(),
        "WeChat db_storage directory not found at {}",
        db_storage.display()
    );

    let now_ms = now_ms();
    let now_secs = now_ms / 1000;

    let mut out = ExtractOutput {
        records: Vec::new(),
        staged_blobs: HashMap::new(),
        shards_scanned: 0,
        shards_skipped: 0,
    };

    // Determine which message shards actually changed before decrypting helper DBs.
    let mut msg_shards = find_matching_dbs(&db_storage.join("message"), "message_")?;
    msg_shards.extend(find_matching_dbs(
        &db_storage.join("message"),
        "biz_message_",
    )?);

    let mut changed_shards = Vec::new();
    for shard_path in msg_shards {
        let shard_name = shard_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let stamp = shard_stamp(&shard_path)?;
        if since_ts.is_none() && state.shard_stamps.get(&shard_name) == Some(&stamp) {
            out.shards_skipped += 1;
            continue;
        }
        changed_shards.push((shard_path, shard_name, stamp));
    }

    let contact_db = db_storage.join("contact/contact.db");
    let contact_stamp = if contact_db.exists() {
        Some(shard_stamp(&contact_db)?)
    } else {
        None
    };
    let contact_changed =
        since_ts.is_some() || contact_stamp.as_ref() != state.shard_stamps.get("contact.db");

    let head_img_db = db_storage.join("head_image/head_image.db");
    let head_img_stamp = if head_img_db.exists() {
        Some(shard_stamp(&head_img_db)?)
    } else {
        None
    };
    let head_img_changed =
        since_ts.is_some() || head_img_stamp.as_ref() != state.shard_stamps.get("head_image.db");

    let sns_db = db_storage.join("sns/sns.db");
    let sns_stamp = if sns_db.exists() {
        Some(shard_stamp(&sns_db)?)
    } else {
        None
    };
    let sns_changed = since_ts.is_some() || sns_stamp.as_ref() != state.shard_stamps.get("sns.db");

    let general_db = db_storage.join("general/general.db");
    let general_stamp = if general_db.exists() {
        Some(shard_stamp(&general_db)?)
    } else {
        None
    };
    let general_changed =
        since_ts.is_some() || general_stamp.as_ref() != state.shard_stamps.get("general.db");

    let session_db = db_storage.join("session/session.db");
    let session_stamp = if session_db.exists() {
        Some(shard_stamp(&session_db)?)
    } else {
        None
    };
    let session_changed =
        since_ts.is_some() || session_stamp.as_ref() != state.shard_stamps.get("session.db");

    let emoticon_db = db_storage.join("emoticon/emoticon.db");
    let emoticon_stamp = if emoticon_db.exists() {
        Some(shard_stamp(&emoticon_db)?)
    } else {
        None
    };
    let emoticon_changed =
        since_ts.is_some() || emoticon_stamp.as_ref() != state.shard_stamps.get("emoticon.db");

    let solitaire_db = db_storage.join("solitaire/solitaire.db");
    let solitaire_stamp = if solitaire_db.exists() {
        Some(shard_stamp(&solitaire_db)?)
    } else {
        None
    };
    let solitaire_changed =
        since_ts.is_some() || solitaire_stamp.as_ref() != state.shard_stamps.get("solitaire.db");

    let hardlink_db = db_storage.join("hardlink/hardlink.db");
    let hardlink_stamp = if hardlink_db.exists() {
        Some(shard_stamp(&hardlink_db)?)
    } else {
        None
    };
    let hardlink_changed =
        since_ts.is_some() || hardlink_stamp.as_ref() != state.shard_stamps.get("hardlink.db");

    let media_dbs = find_matching_dbs(&db_storage.join("message"), "media_")?;
    let mut media_stamps: Vec<(String, ShardStamp)> = Vec::new();
    let mut media_changed = since_ts.is_some();
    for mdb in &media_dbs {
        let mname = mdb
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("media.db")
            .to_string();
        let st = shard_stamp(mdb)?;
        if state.shard_stamps.get(&mname) != Some(&st) {
            media_changed = true;
        }
        media_stamps.push((mname, st));
    }

    let has_pending_voice = state.pending_upgrades.iter().any(|u| u.role == "voice");
    let has_pending_disk_media = state.pending_upgrades.iter().any(|u| u.role != "voice");

    // Fast path: no DB shard (including hardlink.db) changed -> zero DB decryption I/O and zero
    // recursive `msg/`/`cache/` tree walks! If disk media upgrades are pending, probe only their
    // O(pending) targeted candidate paths directly.
    if changed_shards.is_empty()
        && !contact_changed
        && !head_img_changed
        && !sns_changed
        && !general_changed
        && !session_changed
        && !emoticon_changed
        && !solitaire_changed
        && !(media_changed && has_pending_voice)
        && !(hardlink_changed && has_pending_disk_media)
    {
        if has_pending_disk_media {
            let v2_key = discover_v2_aes_key(wechat_dir, wxid);
            check_pending_upgrades_targeted(
                wechat_dir, state, v2_key, now_secs, now_ms, &mut out,
            );
        }
        return Ok((out, MediaScanStats::default()));
    }

    let run_head_img = head_img_db.exists() && head_img_changed;
    let run_contact = contact_db.exists() && (contact_changed || head_img_changed);
    let run_session = session_db.exists() && session_changed;
    let run_emoticon = emoticon_db.exists() && emoticon_changed;
    let run_general = general_db.exists() && general_changed;
    let run_sns = sns_db.exists() && sns_changed;
    let run_solitaire = solitaire_db.exists() && solitaire_changed;
    let aux_and_shard_units = usize::from(run_head_img)
        + usize::from(run_contact)
        + usize::from(run_session)
        + usize::from(run_emoticon)
        + usize::from(run_general)
        + usize::from(run_sns)
        + usize::from(run_solitaire)
        + changed_shards.len();
    let total_extract_units = aux_and_shard_units.max(1);
    if let Some(rep) = progress {
        rep.begin_incremental(state.cursors.len(), total_extract_units);
        rep.begin_extract(total_extract_units);
    }

    let v2_key = discover_v2_aes_key(wechat_dir, wxid);
    let mut media_index = LazyMediaIndex::new(wechat_dir, hardlink_db, raw_key, state.cached_xor_tail);

    // 0. Avatars from head_image.db (2,200+ contact/group avatars, ~12 MB total) — decrypted in RAM.
    let mut avatars_by_user: HashMap<String, String> = HashMap::new();
    if run_head_img {
        let (local_avatars, local_blobs) = with_db_read_retry("head_image.db", || {
            let conn = open_decrypted_db_ro(&head_img_db, raw_key, key_cache)?;
            let mut local_avatars = HashMap::new();
            let mut local_blobs = HashMap::new();
            extract_head_images(&conn, &mut local_avatars, &mut local_blobs)?;
            Ok((local_avatars, local_blobs))
        })?;
        avatars_by_user.extend(local_avatars);
        out.staged_blobs.extend(local_blobs);
        if let Some(st) = head_img_stamp {
            state.shard_stamps.insert("head_image.db".into(), st);
        }
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    // 1. Contacts & md5(talker) reverse map — strictly in RAM (zero disk write).
    let mut md5_to_room: HashMap<String, String> = HashMap::new();
    let mut label_names: HashMap<String, String> = HashMap::new();
    if contact_db.exists() {
        if run_contact {
            let (local_md5, local_labels, local_records) = with_db_read_retry("contact.db", || {
                let conn = open_decrypted_db_ro(&contact_db, raw_key, key_cache)?;
                let mut local_md5 = HashMap::new();
                let mut local_labels = HashMap::new();
                let mut local_records = Vec::new();
                extract_contacts(
                    &conn,
                    &avatars_by_user,
                    &mut local_md5,
                    &mut local_labels,
                    &mut local_records,
                )?;
                Ok((local_md5, local_labels, local_records))
            })?;
            md5_to_room.extend(local_md5);
            label_names.extend(local_labels);
            out.records.extend(local_records);
            if let Some(st) = contact_stamp {
                state.shard_stamps.insert("contact.db".into(), st);
            }
            if let Some(rep) = progress {
                rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
            }
        } else if solitaire_changed || !changed_shards.is_empty() {
            load_md5_map(
                &contact_db,
                &[("contact", "username"), ("chat_room", "username")],
                raw_key,
                key_cache,
                &mut md5_to_room,
            );
        }
    }
    let mut deferred_session_stamp: Option<ShardStamp> = None;
    if session_db.exists() {
        if run_session {
            let before_len = out.records.len();
            let (local_md5, local_records) = with_db_read_retry("session.db", || {
                let conn = open_decrypted_db_ro(&session_db, raw_key, key_cache)?;
                let mut local_md5 = HashMap::new();
                let mut local_records = Vec::new();
                extract_sessions(&conn, &mut local_md5, &mut local_records)?;
                Ok((local_md5, local_records))
            })?;
            md5_to_room.extend(local_md5);
            out.records.extend(local_records);
            if let Some(st) = session_stamp {
                if out.records.len() > before_len || !state.shard_stamps.contains_key("session.db") {
                    state.shard_stamps.insert("session.db".into(), st);
                } else {
                    // Zero SessionMeta records emitted: only commit stamp if other records/stamps
                    // are already dirtying state.json on this tick.
                    deferred_session_stamp = Some(st);
                }
            }
            if let Some(rep) = progress {
                rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
            }
        } else if !changed_shards.is_empty() {
            load_md5_map(
                &session_db,
                &[("SessionTable", "username")],
                raw_key,
                key_cache,
                &mut md5_to_room,
            );
        }
    }

    // 1b. Emoticon captions, store packages, and custom sticker metadata from emoticon.db.
    //     Only advance shard_stamp when decrypt + extract succeed!
    let mut emoticon_captions: HashMap<String, String> = HashMap::new();
    if emoticon_db.exists() {
        if run_emoticon {
            let ok = with_db_read_retry("emoticon.db", || {
                let conn = open_decrypted_db_ro(&emoticon_db, raw_key, key_cache)?;
                let mut local_captions = HashMap::new();
                let mut local_records = Vec::new();
                load_emoticon_captions(&conn, &mut local_captions)?;
                extract_emoticons(&conn, &local_captions, &mut local_records)?;
                Ok((local_captions, local_records))
            });
            match ok {
                Ok((local_captions, local_records)) => {
                    emoticon_captions.extend(local_captions);
                    out.records.extend(local_records);
                    if let Some(st) = emoticon_stamp {
                        state.shard_stamps.insert("emoticon.db".into(), st);
                    }
                }
                Err(err) => {
                    eprintln!("wx-db sync warning: emoticon.db extract failed (will retry): {err:#}");
                }
            }
            if let Some(rep) = progress {
                rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
            }
        } else if !changed_shards.is_empty() {
            if let Ok(local_captions) = with_db_read_retry("emoticon.db", || {
                let conn = open_decrypted_db_ro(&emoticon_db, raw_key, key_cache)?;
                let mut local_captions = HashMap::new();
                load_emoticon_captions(&conn, &mut local_captions)?;
                Ok(local_captions)
            }) {
                emoticon_captions.extend(local_captions);
            }
        }
    }

    // 1c. Transfers, red envelopes, and friend requests from general.db.
    //     Only advance shard_stamp when decrypt + extract succeed!
    if run_general {
        let ok = with_db_read_retry("general.db", || {
            let conn = open_decrypted_db_ro(&general_db, raw_key, key_cache)?;
            let mut local_records = Vec::new();
            extract_transfers(&conn, &mut local_records)?;
            extract_friend_requests(&conn, &label_names, &mut local_records)?;
            Ok(local_records)
        });
        match ok {
            Ok(local_records) => {
                out.records.extend(local_records);
                if let Some(st) = general_stamp {
                    state.shard_stamps.insert("general.db".into(), st);
                }
            }
            Err(err) => {
                eprintln!("wx-db sync warning: general.db extract failed (will retry): {err:#}");
            }
        }
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    // 1d. Moments & Moment interaction notifications from sns/sns.db + on-demand cache/*/Sns media.
    //     Phase 1 reads all SQLite rows and closes `sns.db` immediately; Phase 2 scans and decodes
    //     `cache/*/Sns` media without holding the VFS connection open.
    if run_sns {
        let (moments_batch, notif_res) = with_db_read_retry("sns.db", || {
            let conn = open_decrypted_db_ro(&sns_db, raw_key, key_cache)?;
            let moments_batch = crate::wechat::sns::read_moments_from_conn(
                &conn,
                state.sns_last_tid.as_deref(),
                since_ts,
            )?;
            let mut notif_id = state.sns_last_notif_local_id;
            let mut notif_records = Vec::new();
            let notif_res = extract_moment_notifications(
                &conn,
                &mut notif_id,
                since_ts,
                &mut notif_records,
            )
            .map(|()| (notif_id, notif_records));
            Ok((moments_batch, notif_res))
        })?;
        let sns_xor = if moments_batch.has_media() {
            media_index.xor_tail()
        } else {
            media_index.cached_xor_tail()
        };
        let mut sns_cache = crate::wechat::sns::SnsMediaCache::index(wechat_dir, v2_key, sns_xor);
        let _ = crate::wechat::sns::resolve_and_emit_moments(
            moments_batch,
            &mut sns_cache,
            &mut state.sns_last_tid,
            since_ts,
            &mut out.records,
            &mut out.staged_blobs,
        );
        match notif_res {
            Ok((notif_id, notif_records)) => {
                out.records.extend(notif_records);
                state.sns_last_notif_local_id = notif_id;
                if let Some(st) = sns_stamp {
                    state.shard_stamps.insert("sns.db".into(), st);
                }
            }
            Err(err) => {
                eprintln!(
                    "wx-db sync warning: sns.db notification extract failed (will retry): {err:#}"
                );
            }
        }
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    // 1e. Group Solitaires from solitaire/solitaire.db.
    //     Only advance shard_stamp when decrypt + extract succeed!
    if run_solitaire {
        let ok = with_db_read_retry("solitaire.db", || {
            let conn = open_decrypted_db_ro(&solitaire_db, raw_key, key_cache)?;
            let mut local_records = Vec::new();
            extract_solitaires(&conn, &md5_to_room, &mut local_records)?;
            Ok(local_records)
        });
        match ok {
            Ok(local_records) => {
                out.records.extend(local_records);
                if let Some(st) = solitaire_stamp {
                    state.shard_stamps.insert("solitaire.db".into(), st);
                }
            }
            Err(err) => {
                eprintln!("wx-db sync warning: solitaire.db extract failed (will retry): {err:#}");
            }
        }
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    // 2. Embedded SILK voices from media_*.db (loaded lazily & filtered ONLY for voice server_ids
    //    referenced by this incremental batch).
    let mut voice_store = LazyVoiceStore::new(media_dbs, raw_key, key_cache);

    // 3. Re-check 30-day pending `none`/`thumb` media, voice, and chat file upgrades.
    //    Tries targeted O(1) paths first; only opens `hardlink.db` or walks media dirs lazily on miss.
    check_pending_upgrades(
        state,
        &mut media_index,
        &mut voice_store,
        v2_key,
        hardlink_changed,
        since_ts.is_some(),
        now_secs,
        now_ms,
        &mut out,
    )?;
    if aux_and_shard_units == 0 {
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    // 4. Scan changed message_*.db and biz_message_*.db shards incrementally via the read-only
    //    SQLCipher VFS (`WHERE local_id > ?` O(log N) B-tree seek, ~1 MiB RAM, ZERO temp files!).
    //    Phase 1 reads incremental rows for all tables and drops the VFS connection immediately;
    //    Phase 2 normalizes rows and decodes media/voices/hardlinks without holding the shard open.
    for (shard_path, shard_name, stamp) in changed_shards {
        out.shards_scanned += 1;

        let (shard_md5, id_to_name, scanned_tables) = with_db_read_retry(&shard_name, || {
            let conn = open_decrypted_db_ro(&shard_path, raw_key, voice_store.key_cache)?;

            // Load Name2Id inside shard for both md5(user_name) -> room_id and rowid -> real_sender.
            let mut shard_md5 = HashMap::new();
            let id_to_name = populate_name2id(&conn, &mut shard_md5);

            let mut tables = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE 'Msg\\_%' ESCAPE '\\' ORDER BY name",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    tables.push(r.get::<_, String>(0)?);
                }
            }
            let mut scanned_tables = Vec::new();
            for tbl in tables {
                verify_msg_table_schema(&conn, &tbl)?;
                let cursor_key = format!("{shard_name}:{tbl}");
                let cur = state.cursors.get(&cursor_key).cloned().unwrap_or_default();
                let (effective_max_local_id, raw_rows) =
                    read_msg_table_rows(&conn, &tbl, &cur, since_ts, now_secs)?;
                if !raw_rows.is_empty() || effective_max_local_id != cur.max_local_id {
                    scanned_tables.push((tbl, cursor_key, cur, effective_max_local_id, raw_rows));
                }
            }
            Ok((shard_md5, id_to_name, scanned_tables))
        })?;

        md5_to_room.extend(shard_md5);

        let is_biz = shard_name.starts_with("biz_message_");
        let mut shard_out = ExtractOutput {
            records: Vec::new(),
            staged_blobs: HashMap::new(),
            shards_scanned: 0,
            shards_skipped: 0,
        };
        let mut shard_cursors: Vec<(String, TableCursor)> = Vec::new();
        let mut shard_pending: Vec<PendingUpgrade> = Vec::new();
        let mut shard_had_deferred = false;

        for (tbl, cursor_key, cur, effective_max_local_id, raw_rows) in scanned_tables {
            let room_id = resolve_room_id(&tbl, &md5_to_room);
            let (new_cur, table_had_deferred) = process_msg_rows(
                raw_rows,
                &shard_name,
                &tbl,
                &room_id,
                wxid,
                &id_to_name,
                is_biz,
                &state.source_batch,
                &cur,
                effective_max_local_id,
                now_secs,
                now_ms,
                &mut voice_store,
                &mut media_index,
                &emoticon_captions,
                v2_key,
                &mut shard_pending,
                &mut shard_out,
            )?;
            if table_had_deferred {
                shard_had_deferred = true;
            }
            if new_cur != cur {
                shard_cursors.push((cursor_key, new_cur));
            }
        }

        out.records.extend(shard_out.records);
        out.staged_blobs.extend(shard_out.staged_blobs);
        for (k, c) in shard_cursors {
            state.cursors.insert(k, c);
        }
        for p in shard_pending {
            upsert_pending_upgrade(&mut state.pending_upgrades, p);
        }
        // Only save shard_stamp if no recent `server_id <= 0` row was deferred for 60s;
        // otherwise keep stamp old so the next tick revisits the shard and captures the
        // deferred row.
        if !shard_had_deferred {
            state.shard_stamps.insert(shard_name, stamp);
        }
        if let Some(rep) = progress {
            rep.advance_extract_unit(out.records.len(), out.staged_blobs.len());
        }
    }

    if state.cached_xor_tail.is_none() {
        if let Some(k) = media_index.cached_xor_tail() {
            state.cached_xor_tail = Some(k);
        }
    }

    if let Some(st) = hardlink_stamp {
        let still_pending_disk_media = state.pending_upgrades.iter().any(|u| u.role != "voice");
        if media_index.hardlinks_loaded
            || (hardlink_changed && has_pending_disk_media && !still_pending_disk_media)
        {
            state.shard_stamps.insert("hardlink.db".into(), st);
        }
    }

    if let Some(st) = deferred_session_stamp {
        if !out.records.is_empty() || out.shards_scanned > 0 {
            state.shard_stamps.insert("session.db".into(), st);
        }
    }

    if media_changed {
        for (mname, st) in media_stamps {
            state.shard_stamps.insert(mname, st);
        }
    }

    Ok((out, media_index.stats))
}

const DB_READ_RETRY_BACKOFFS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(150),
    std::time::Duration::from_millis(350),
];

fn with_db_read_retry<T>(db_label: &str, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    let mut attempt = 0usize;
    loop {
        match op() {
            Ok(val) => return Ok(val),
            Err(err)
                if attempt < DB_READ_RETRY_BACKOFFS.len() && is_transient_db_read_error(&err) =>
            {
                std::thread::sleep(DB_READ_RETRY_BACKOFFS[attempt]);
                attempt += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {db_label}"));
            }
        }
    }
}

fn is_transient_db_read_error(err: &anyhow::Error) -> bool {
    for cause in err.chain() {
        if let Some(rusqlite::Error::SqliteFailure(ffi_err, _)) =
            cause.downcast_ref::<rusqlite::Error>()
        {
            if ffi_err.code == rusqlite::ErrorCode::DatabaseCorrupt
                || matches!(
                    ffi_err.extended_code,
                    rusqlite::ffi::SQLITE_IOERR_READ | rusqlite::ffi::SQLITE_IOERR_SHORT_READ
                )
            {
                return true;
            }
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if io_err.kind() == std::io::ErrorKind::UnexpectedEof {
                return true;
            }
        }
    }
    let full = format!("{err:#}");
    full.contains("WAL header checksum mismatch") || full.contains("database file changed")
}

pub(super) fn resolve_xor_tail_cached(wechat_dir: &Path, state: &mut CollectorState) -> Option<u8> {
    if let Some(k) = state.cached_xor_tail {
        return Some(k);
    }
    let detected = detect_xor_tail_key(&wechat_dir.join("msg/attach"));
    if let Some(k) = detected {
        state.cached_xor_tail = Some(k);
    }
    detected
}

pub fn find_matching_dbs(dir: &Path, prefix: &str) -> Result<Vec<PathBuf>> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if let Some(rest) = s.strip_prefix(prefix).and_then(|r| r.strip_suffix(".db")) {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

fn shard_stamp(db_path: &Path) -> Result<ShardStamp> {
    use std::io::Read as _;
    let m = fs::metadata(db_path)?;
    let (db_mtime, db_mtime_ns) = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let db_size = m.len();

    let wal = PathBuf::from(format!("{}-wal", db_path.display()));
    let (wal_mtime, wal_mtime_ns, wal_size, wal_salt) = if let Ok(wm) = fs::metadata(&wal) {
        let (mt, ns) = wm
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()))
            .unwrap_or((0, 0));
        let salt = if wm.len() >= 24 {
            fs::File::open(&wal).ok().and_then(|mut f| {
                let mut hdr = [0u8; 24];
                f.read_exact(&mut hdr).ok()?;
                let s: [u8; 8] = hdr[16..24].try_into().ok()?;
                Some(s)
            })
        } else {
            None
        };
        (mt, ns, wm.len(), salt)
    } else {
        (0, 0, 0, None)
    };
    Ok(ShardStamp {
        db_mtime,
        db_mtime_ns,
        db_size,
        wal_mtime,
        wal_mtime_ns,
        wal_size,
        wal_salt,
    })
}
