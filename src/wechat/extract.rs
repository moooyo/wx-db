//! Four-way incremental WeChat 4.2.1 extractor:
//! 1. `contact.db` + `session.db` + `head_image.db` (+ `md5(talker)` reverse map)
//! 2. `message_*.db` + `biz_message_*.db` (with 10-min / 50-row hot lookback + 60s deferral)
//! 3. `media_*.db` (`VoiceInfo` SILK blobs)
//! 4. `message_resource.db` + `hardlink.db` (media path resolution & `none`/`thumb` -> `original` upgrade)
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Result};
use md5::{Digest as _, Md5};
use quick_xml::{events::Event, Reader};
use rusqlite::{Connection, OptionalExtension};

use crate::{
    articles::push::extract_push_articles,
    db::{
        ArticleInput, AttachmentInput, ContactInput, EmoticonInput, EmoticonPackageInput,
        FriendRequestInput, IngestRecord, MessageInput, MomentNotificationInput, RoomMembersInput,
        SessionMetaInput, SolitaireInput,
    },
    objects,
    wechat::{
        crypto::{open_decrypted_db_ro, open_wal_reader_retry, DerivedKeyCache},
        media::{decode_dat, detect_xor_tail_key, discover_v2_aes_key},
        wal_btree::{SqlValue, TableRow, TableSchema, WalDbReader},
        CollectorState, PendingUpgrade, ShardStamp, TableCursor,
    },
};

const HOT_LOOKBACK_SECS: i64 = 14_400;
const DEFER_NO_SERVER_ID_SECS: i64 = 60;
const UPGRADE_WINDOW_MS: i64 = 30 * 24 * 3600 * 1000;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const LARGE_FILE_STABILITY_BYTES: u64 = 1024 * 1024;
const FILE_STABILITY_RECENCY_SECS: u64 = 2;

/// Lazy, filtered voice loader: avoids decrypting `media_*.db` on ticks with zero voice rows,
/// and when voices ARE needed, scans `media_*.db` newest-first and retains ONLY the requested
/// `server_id`s instead of loading all historical SILK audio across every shard into RAM.
struct LazyVoiceStore<'a> {
    media_dbs: Vec<PathBuf>,
    raw_key: &'a [u8; 32],
    key_cache: &'a mut DerivedKeyCache,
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
    fn from_map(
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

    /// Scan `media_*.db` shards (newest first) and retain ONLY voice blobs whose `svr_id`
    /// appears in `needed`, stopping immediately once every requested ID is found.
    fn ensure_loaded_for(&mut self, needed: &HashSet<i64>) -> Result<()> {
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
            let mut reader = open_wal_reader_retry(media_db, self.raw_key, self.key_cache, None)?;
            if let Some(schema) = reader.schema("VoiceInfo").cloned() {
                let svr_col = schema.col_index("svr_id");
                let data_col = schema.col_index("voice_data");
                for row in reader.read_table_rows("VoiceInfo")? {
                    if let (Some(svrid), Some(bytes)) = (
                        row.get(svr_col).and_then(SqlValue::as_i64),
                        row.get(data_col).and_then(SqlValue::as_bytes),
                    ) {
                        if svrid > 0 && !bytes.is_empty() && missing.remove(&svrid) {
                            self.voices.insert(svrid, bytes.to_vec());
                            if missing.is_empty() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        self.checked_missing.extend(missing);
        Ok(())
    }

    fn get(&mut self, server_id: i64) -> Result<Option<&Vec<u8>>> {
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

/// Pure-in-memory `md5(username) -> username` reader via `WalDbReader` (zero temp disk writes)
/// used when `contact.db` / `session.db` have not changed since the previous sync.
fn load_md5_map_in_memory(
    db_path: &Path,
    tables_and_cols: &[(&str, &str)],
    raw_key: &[u8; 32],
    key_cache: &mut DerivedKeyCache,
    md5_to_room: &mut HashMap<String, String>,
) {
    let Ok(mut reader) =
        crate::wechat::wal_btree::WalDbReader::open(db_path, raw_key, key_cache, None)
    else {
        return;
    };
    for &(tbl, col) in tables_and_cols {
        let Some(col_idx) = reader
            .schema(tbl)
            .and_then(|s| s.columns.iter().position(|c| c.eq_ignore_ascii_case(col)))
        else {
            continue;
        };
        if let Ok(rows) = reader.read_table_rows(tbl) {
            for r in rows {
                if let Some(name) = r.values.get(col_idx).and_then(|v| v.as_str()) {
                    if !name.is_empty() {
                        md5_to_room.insert(md5_hex(name), name.to_string());
                    }
                }
            }
        }
    }
}

/// Pure-in-memory emoticon caption reader via `WalDbReader` (zero temp disk writes)
/// used when `emoticon.db` has not changed since the previous sync.
fn load_emoticon_captions_in_memory(
    db_path: &Path,
    raw_key: &[u8; 32],
    key_cache: &mut DerivedKeyCache,
    captions: &mut HashMap<String, String>,
) {
    let Ok(mut reader) =
        crate::wechat::wal_btree::WalDbReader::open(db_path, raw_key, key_cache, None)
    else {
        return;
    };
    let Some(schema) = reader.schema("kNonStoreEmoticonTable").cloned() else {
        return;
    };
    let Some(md5_idx) = schema
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("md5"))
    else {
        return;
    };
    let Some(cap_idx) = schema
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("caption"))
    else {
        return;
    };
    if let Ok(rows) = reader.read_table_rows("kNonStoreEmoticonTable") {
        for r in rows {
            if let (Some(md5), Some(cap)) = (
                r.values.get(md5_idx).and_then(|v| v.as_str()),
                r.values.get(cap_idx).and_then(|v| v.as_str()),
            ) {
                let cap = cap.trim();
                if !md5.is_empty() && !cap.is_empty() {
                    captions.insert(md5.to_ascii_lowercase(), cap.to_string());
                }
            }
        }
    }
}

/// Basic ISO BMFF / MP4 box integrity check: rejects truncated mid-download `.mp4` files where a
/// top-level box extends beyond EOF or no `moov`/`moof` metadata box is present yet.
pub(crate) fn is_complete_mp4(bytes: &[u8]) -> bool {
    if bytes.len() < 24 {
        return false;
    }
    let mut offset = 0usize;
    let mut saw_ftyp = false;
    let mut saw_movie = false;
    let mut boxes = 0usize;
    while offset + 8 <= bytes.len() {
        boxes += 1;
        if boxes > 1024 {
            break;
        }
        let size32 = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as u64;
        let kind = &bytes[offset + 4..offset + 8];
        let (box_len, hdr_len) = if size32 == 0 {
            ((bytes.len() - offset) as u64, 8usize)
        } else if size32 == 1 {
            if offset + 16 > bytes.len() {
                return false;
            }
            let size64 = u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            (size64, 16usize)
        } else {
            (size32, 8usize)
        };
        if box_len < hdr_len as u64 {
            return false;
        }
        let Some(next) = (offset as u64).checked_add(box_len) else {
            return false;
        };
        if next > bytes.len() as u64 {
            // Declared box extends beyond EOF -> file is still downloading / truncated!
            return false;
        }
        if kind == b"ftyp" {
            saw_ftyp = true;
        } else if kind == b"moov" || kind == b"moof" {
            saw_movie = true;
        }
        offset = next as usize;
    }
    saw_ftyp && saw_movie && offset == bytes.len()
}

/// Rejects 0-byte files, temporary download extensions, and large (>1 MiB) files modified within
/// the last 2 seconds so mid-download chat files are deferred to `pending_upgrades` instead of
/// being archived truncated.
pub(crate) fn is_file_stable_for_ingest(path: &Path) -> bool {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.ends_with(".downloading")
        || fname.ends_with(".tmp")
        || fname.ends_with(".part")
        || fname.ends_with(".crdownload")
    {
        return false;
    }
    let Ok(md) = fs::metadata(path) else {
        return false;
    };
    if md.len() == 0 {
        return false;
    }
    if md.len() >= LARGE_FILE_STABILITY_BYTES {
        if let Ok(modified) = md.modified() {
            if let Ok(age) = std::time::SystemTime::now().duration_since(modified) {
                if age.as_secs() < FILE_STABILITY_RECENCY_SECS {
                    return false;
                }
            }
        }
    }
    true
}

pub struct ExtractOutput {
    pub records: Vec<IngestRecord>,
    pub staged_blobs: HashMap<String, Vec<u8>>,
    pub shards_scanned: usize,
    pub shards_skipped: usize,
}

/// Extract incremental records & decoded media bytes from a macOS WeChat 4.2.1 account directory.
///
/// Decrypted SQLite databases are opened strictly in RAM via `WalDbReader` / in-memory SQLite
/// with zero temporary disk writes.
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
    let db_storage = wechat_dir.join("db_storage");
    ensure!(
        db_storage.is_dir(),
        "WeChat db_storage directory not found at {}",
        db_storage.display()
    );

    let now_ms = crate::db::now_ms();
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
        return Ok(out);
    }

    let v2_key = discover_v2_aes_key(wechat_dir, wxid);
    let xor_tail = resolve_xor_tail_cached(wechat_dir, state);

    // 0. Avatars from head_image.db (2,200+ contact/group avatars, ~12 MB total) — decrypted in RAM.
    let mut avatars_by_user: HashMap<String, String> = HashMap::new();
    if head_img_db.exists() && head_img_changed {
        let conn = open_decrypted_db_ro(&head_img_db, raw_key, key_cache)?;
        extract_head_images(&conn, &mut avatars_by_user, &mut out.staged_blobs)?;
        if let Some(st) = head_img_stamp {
            state.shard_stamps.insert("head_image.db".into(), st);
        }
    }

    // 1. Contacts & md5(talker) reverse map — strictly in RAM (zero disk write).
    let mut md5_to_room: HashMap<String, String> = HashMap::new();
    let mut label_names: HashMap<String, String> = HashMap::new();
    if contact_db.exists() {
        if contact_changed || head_img_changed {
            let conn = open_decrypted_db_ro(&contact_db, raw_key, key_cache)?;
            extract_contacts(
                &conn,
                &avatars_by_user,
                &mut md5_to_room,
                &mut label_names,
                &mut out.records,
            )?;
            if let Some(st) = contact_stamp {
                state.shard_stamps.insert("contact.db".into(), st);
            }
        } else if solitaire_changed || !changed_shards.is_empty() {
            load_md5_map_in_memory(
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
        if session_changed {
            let conn = open_decrypted_db_ro(&session_db, raw_key, key_cache)?;
            let before_len = out.records.len();
            extract_sessions(&conn, &mut md5_to_room, &mut out.records)?;
            if let Some(st) = session_stamp {
                if out.records.len() > before_len || !state.shard_stamps.contains_key("session.db") {
                    state.shard_stamps.insert("session.db".into(), st);
                } else {
                    // Zero SessionMeta records emitted: only commit stamp if other records/stamps
                    // are already dirtying state.json on this tick.
                    deferred_session_stamp = Some(st);
                }
            }
        } else if !changed_shards.is_empty() {
            load_md5_map_in_memory(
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
        if emoticon_changed {
            let ok = open_decrypted_db_ro(&emoticon_db, raw_key, key_cache).and_then(|conn| {
                load_emoticon_captions(&conn, &mut emoticon_captions)?;
                extract_emoticons(&conn, &emoticon_captions, &mut out.records)?;
                Ok(())
            });
            match ok {
                Ok(()) => {
                    if let Some(st) = emoticon_stamp {
                        state.shard_stamps.insert("emoticon.db".into(), st);
                    }
                }
                Err(err) => {
                    eprintln!("wx-db sync warning: emoticon.db extract failed (will retry): {err:#}");
                }
            }
        } else if !changed_shards.is_empty() {
            load_emoticon_captions_in_memory(
                &emoticon_db,
                raw_key,
                key_cache,
                &mut emoticon_captions,
            );
        }
    }

    // 1c. Transfers, red envelopes, and friend requests from general.db.
    //     Only advance shard_stamp when decrypt + extract succeed!
    if general_db.exists() && general_changed {
        let ok = open_decrypted_db_ro(&general_db, raw_key, key_cache).and_then(|conn| {
            extract_transfers(&conn, &mut out.records)?;
            extract_friend_requests(&conn, &label_names, &mut out.records)?;
            Ok(())
        });
        match ok {
            Ok(()) => {
                if let Some(st) = general_stamp {
                    state.shard_stamps.insert("general.db".into(), st);
                }
            }
            Err(err) => {
                eprintln!("wx-db sync warning: general.db extract failed (will retry): {err:#}");
            }
        }
    }

    // 1d. Moments & Moment interaction notifications from sns/sns.db + on-demand cache/*/Sns media.
    if sns_db.exists() && sns_changed {
        let conn = open_decrypted_db_ro(&sns_db, raw_key, key_cache)?;
        let mut sns_cache = crate::wechat::sns::SnsMediaCache::index(wechat_dir, v2_key, xor_tail);
        let _ = crate::wechat::sns::extract_moments_from_conn(
            &conn,
            &mut sns_cache,
            &mut state.sns_last_tid,
            since_ts,
            &mut out.records,
            &mut out.staged_blobs,
        )?;
        match extract_moment_notifications(
            &conn,
            &mut state.sns_last_notif_local_id,
            since_ts,
            &mut out.records,
        ) {
            Ok(()) => {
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
    }

    // 1e. Group Solitaires from solitaire/solitaire.db.
    //     Only advance shard_stamp when decrypt + extract succeed!
    if solitaire_db.exists() && solitaire_changed {
        let ok = open_decrypted_db_ro(&solitaire_db, raw_key, key_cache)
            .and_then(|conn| extract_solitaires(&conn, &md5_to_room, &mut out.records));
        match ok {
            Ok(()) => {
                if let Some(st) = solitaire_stamp {
                    state.shard_stamps.insert("solitaire.db".into(), st);
                }
            }
            Err(err) => {
                eprintln!("wx-db sync warning: solitaire.db extract failed (will retry): {err:#}");
            }
        }
    }

    // 2. Physical media lookup: only walk msg/ dirs when message shards changed (or full since_ts
    //    rescan); only decrypt hardlink.db when message shards changed or hardlink.db itself changed
    //    while disk media upgrades are pending.
    let mut hardlink_map: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut files_by_name: HashMap<String, PathBuf> = HashMap::new();
    let mut msg_thumbs: HashMap<(String, i64), PathBuf> = HashMap::new();
    let need_full_media_walk = since_ts.is_some() || !changed_shards.is_empty();
    let need_hardlink_db = need_full_media_walk || (hardlink_changed && has_pending_disk_media);
    if need_full_media_walk {
        index_msg_media_dirs(
            wechat_dir,
            &mut hardlink_map,
            &mut files_by_name,
            &mut msg_thumbs,
        );
    }
    if need_hardlink_db && hardlink_db.exists() {
        let conn = open_decrypted_db_ro(&hardlink_db, raw_key, key_cache)?;
        load_hardlinks(&conn, wechat_dir, &mut hardlink_map)?;
        if let Some(st) = hardlink_stamp {
            state.shard_stamps.insert("hardlink.db".into(), st);
        }
    }

    // 3. Embedded SILK voices from media_*.db (loaded lazily & filtered ONLY for voice server_ids
    //    referenced by this incremental batch).
    let mut voice_store = LazyVoiceStore::new(media_dbs, raw_key, key_cache);

    // 4. Re-check 30-day pending `none`/`thumb` media, voice, and chat file upgrades.
    check_pending_upgrades(
        wechat_dir,
        state,
        &hardlink_map,
        &files_by_name,
        &mut voice_store,
        v2_key,
        xor_tail,
        now_secs,
        now_ms,
        &mut out,
    )?;

    // 5. Scan changed message_*.db and biz_message_*.db shards incrementally directly via pure-safe
    //    `WalDbReader` (O(log N) on-demand page decrypt, ~1 MiB RAM, ZERO temp disk writes!).
    for (shard_path, shard_name, stamp) in changed_shards {
        out.shards_scanned += 1;

        let mut reader = open_wal_reader_retry(&shard_path, raw_key, voice_store.key_cache, None)?;

        // Load Name2Id inside shard for both md5(user_name) -> room_id and rowid -> real_sender.
        let id_to_name = populate_name2id_from_wal(&mut reader, &mut md5_to_room);

        let mut tables: Vec<String> = reader
            .schemas()
            .keys()
            .filter(|k| k.starts_with("Msg_"))
            .cloned()
            .collect();
        tables.sort();
        let mut shard_had_deferred = false;
        for tbl in tables {
            let Some(schema) = reader.schema(&tbl).cloned() else {
                continue;
            };
            verify_msg_table_schema_from_wal(&schema, &tbl)?;
            let room_id = resolve_room_id(&tbl, &md5_to_room);
            let is_biz = shard_name.starts_with("biz_message_");
            let cursor_key = format!("{shard_name}:{tbl}");
            let cur = state.cursors.get(&cursor_key).cloned().unwrap_or_default();

            let (new_cur, table_had_deferred) = extract_msg_table_from_wal(
                &mut reader,
                &schema,
                &shard_name,
                &tbl,
                &room_id,
                wxid,
                &id_to_name,
                is_biz,
                &state.source_batch,
                &cur,
                since_ts,
                now_secs,
                now_ms,
                &mut voice_store,
                &hardlink_map,
                &files_by_name,
                &msg_thumbs,
                &emoticon_captions,
                v2_key,
                xor_tail,
                &mut state.pending_upgrades,
                &mut out,
            )?;
            if table_had_deferred {
                shard_had_deferred = true;
            }
            if new_cur != cur {
                state.cursors.insert(cursor_key, new_cur);
            }
        }
        // Only save shard_stamp if no recent `server_id <= 0` row was deferred for 60s; otherwise
        // keep stamp old so the next tick revisits the shard and captures the deferred row.
        if !shard_had_deferred {
            state.shard_stamps.insert(shard_name, stamp);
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

    Ok(out)
}

fn resolve_xor_tail_cached(wechat_dir: &Path, state: &mut CollectorState) -> Option<u8> {
    if let Some(k) = state.cached_xor_tail {
        return Some(k);
    }
    let detected = detect_xor_tail_key(&wechat_dir.join("msg/attach"));
    if let Some(k) = detected {
        state.cached_xor_tail = Some(k);
    }
    detected
}

fn verify_msg_table_schema_from_wal(schema: &TableSchema, table: &str) -> Result<()> {
    for required in [
        "local_id",
        "sort_seq",
        "server_id",
        "local_type",
        "create_time",
        "message_content",
    ] {
        if schema.col_index(required).is_none() {
            bail!(
                "WeChat schema changed: table {table} missing required column {required:?} (aborting without advancing cursor)"
            );
        }
    }
    Ok(())
}

fn populate_name2id_from_wal(
    reader: &mut WalDbReader,
    md5_to_room: &mut HashMap<String, String>,
) -> HashMap<i64, String> {
    let mut id_to_name = HashMap::new();
    let Some(schema) = reader.schema("Name2Id").cloned() else {
        return id_to_name;
    };
    let Some(name_col) = schema.col_index("user_name") else {
        return id_to_name;
    };
    if let Ok(rows) = reader.read_table_rows("Name2Id") {
        for r in rows {
            if let Some(uname) = r.values.get(name_col).and_then(SqlValue::as_str) {
                if !uname.is_empty() {
                    md5_to_room.insert(md5_hex(uname), uname.to_string());
                    id_to_name.insert(r.rowid, uname.to_string());
                }
            }
        }
    }
    id_to_name
}

struct RawMsgRow {
    local_id: i64,
    sort_seq: i64,
    server_id: i64,
    local_type: i64,
    create_time: i64,
    content_raw: String,
    packed_info: Option<Vec<u8>>,
    status: i64,
    real_sender_id: Option<i64>,
}

fn decode_wal_msg_row(row: &TableRow, schema: &TableSchema) -> Result<Option<RawMsgRow>> {
    let local_id = row
        .get(schema.col_index("local_id"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(row.rowid);
    let Some(sort_seq) = row.get(schema.col_index("sort_seq")).and_then(SqlValue::as_i64) else {
        return Ok(None);
    };
    let server_id = row
        .get(schema.col_index("server_id"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let Some(local_type) = row
        .get(schema.col_index("local_type"))
        .and_then(SqlValue::as_i64)
    else {
        return Ok(None);
    };
    let Some(create_time) = row
        .get(schema.col_index("create_time"))
        .and_then(SqlValue::as_i64)
    else {
        return Ok(None);
    };
    let wcdb_ct = row
        .get(schema.col_index("WCDB_CT_message_content"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let content_raw = match row.get(schema.col_index("message_content")) {
        Some(SqlValue::Text(s)) => s.clone(),
        Some(SqlValue::Blob(b)) => decode_content_bytes(b, wcdb_ct == 4)?,
        _ => String::new(),
    };
    let packed_info = row
        .get(schema.col_index("packed_info_data"))
        .and_then(SqlValue::as_bytes)
        .map(|b| b.to_vec());
    let status = row
        .get(schema.col_index("status"))
        .and_then(SqlValue::as_i64)
        .unwrap_or(0);
    let real_sender_id = row
        .get(schema.col_index("real_sender_id"))
        .and_then(SqlValue::as_i64);

    Ok(Some(RawMsgRow {
        local_id,
        sort_seq,
        server_id,
        local_type,
        create_time,
        content_raw,
        packed_info,
        status,
        real_sender_id,
    }))
}

#[allow(clippy::too_many_arguments)]
fn extract_msg_table_from_wal(
    reader: &mut WalDbReader,
    schema: &TableSchema,
    shard_name: &str,
    table: &str,
    room_id: &str,
    self_wxid: &str,
    id_to_name: &HashMap<i64, String>,
    is_biz: bool,
    source_batch: &str,
    cursor: &TableCursor,
    since_ts: Option<i64>,
    now_secs: i64,
    now_ms: i64,
    voices: &mut LazyVoiceStore<'_>,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    files_by_name: &HashMap<String, PathBuf>,
    msg_thumbs: &HashMap<(String, i64), PathBuf>,
    emoticon_captions: &HashMap<String, String>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    pending_upgrades: &mut Vec<PendingUpgrade>,
    out: &mut ExtractOutput,
) -> Result<(TableCursor, bool)> {
    let lookback_ts = now_secs - HOT_LOOKBACK_SECS;
    let mut effective_max_local_id = cursor.max_local_id;

    let raw_wal_rows: Vec<TableRow> = if since_ts.is_some()
        || (cursor.max_local_id == 0 && cursor.last_sort_seq == 0)
    {
        reader.read_table_rows(table)?
    } else {
        // Fast O(log N) rightmost leaf check: skip dormant rooms in 1–3 page decrypts (~12 KiB)!
        let tail_rows = reader.read_rightmost_leaf_rows(table)?;
        if tail_rows.is_empty() {
            return Ok((cursor.clone(), false));
        }
        let max_rowid_in_tbl = tail_rows.iter().map(|r| r.rowid).max().unwrap_or(0);
        if effective_max_local_id == 0 && cursor.last_sort_seq > 0 {
            effective_max_local_id = max_rowid_in_tbl;
        }
        let ts_col = schema.col_index("create_time");
        let max_tail_ts = tail_rows
            .iter()
            .filter_map(|r| r.get(ts_col).and_then(SqlValue::as_i64))
            .max()
            .unwrap_or(0);
        if max_rowid_in_tbl <= effective_max_local_id && max_tail_ts < lookback_ts {
            let mut next_cur = cursor.clone();
            next_cur.max_local_id = effective_max_local_id;
            return Ok((next_cur, false));
        }

        // Active room: exponentially widen backward window from 256 rows instead of falling back
        // straight to a full table scan when > 256 messages occurred within the 4h recall window.
        let mut window: i64 = 256;
        loop {
            let min_probe = effective_max_local_id.saturating_sub(window);
            let rows = reader.read_rows_after_rowid(table, min_probe)?;
            let earliest_ts = rows
                .first()
                .and_then(|r| r.get(ts_col).and_then(SqlValue::as_i64))
                .unwrap_or(0);
            if min_probe <= 0 || earliest_ts < lookback_ts {
                break rows;
            }
            window = window.saturating_mul(4);
        }
    };

    let mut filtered: Vec<RawMsgRow> = Vec::new();
    for tr in &raw_wal_rows {
        let Some(row) = decode_wal_msg_row(tr, schema)? else {
            continue;
        };
        let keep = if let Some(since) = since_ts {
            row.create_time >= since
        } else {
            row.sort_seq > cursor.last_sort_seq
                || (row.sort_seq == cursor.last_sort_seq && row.local_id > cursor.last_local_id)
                || row.local_id > effective_max_local_id
                || row.create_time >= lookback_ts
        };
        if keep {
            filtered.push(row);
        }
    }
    filtered.sort_by_key(|r| (r.sort_seq, r.local_id));

    process_msg_rows(
        filtered,
        shard_name,
        table,
        room_id,
        self_wxid,
        id_to_name,
        is_biz,
        source_batch,
        cursor,
        effective_max_local_id,
        now_secs,
        now_ms,
        voices,
        hardlinks,
        files_by_name,
        msg_thumbs,
        emoticon_captions,
        v2_key,
        xor_tail,
        pending_upgrades,
        out,
    )
}

fn extract_contacts(
    conn: &Connection,
    avatars_by_user: &HashMap<String, String>,
    md5_to_room: &mut HashMap<String, String>,
    label_names: &mut HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "contact")? {
        return Ok(());
    }

    // Load friend label dictionary (`contact_label`).
    if table_exists(conn, "contact_label")? {
        if let Ok(mut stmt) = conn.prepare("SELECT label_id_, label_name_ FROM contact_label") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let lid: String = match r.get_ref(0) {
                        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        _ => continue,
                    };
                    if let Ok(name) = r.get::<_, String>(1) {
                        let clean = name.trim();
                        if !clean.is_empty() {
                            label_names.insert(lid, clean.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut room_member_nicks: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut room_nick_lookup: HashMap<(String, String), String> = HashMap::new();
    let mut room_owners: HashMap<String, String> = HashMap::new();
    if table_exists(conn, "chat_room")? {
        let has_owner = column_exists(conn, "chat_room", "owner")?;
        let sql = if has_owner {
            "SELECT username, owner, ext_buffer FROM chat_room"
        } else {
            "SELECT username, NULL, ext_buffer FROM chat_room"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get(0)?;
            md5_to_room.insert(md5_hex(&room), room.clone());
            if let Ok(Some(owner)) = r.get::<_, Option<String>>(1) {
                if !owner.is_empty() {
                    room_owners.insert(room.clone(), owner);
                }
            }
            if let Ok(Some(buf)) = r.get::<_, Option<Vec<u8>>>(2) {
                for (member, disp) in parse_room_data_proto(&buf) {
                    if !disp.is_empty() {
                        room_nick_lookup.insert((room.clone(), member.clone()), disp.clone());
                        room_member_nicks
                            .entry(member)
                            .or_default()
                            .push((room.clone(), disp));
                    }
                }
            }
        }
    }

    // Load full group memberships (`chatroom_member` joined via `name2id` / `chat_room` / `contact`).
    if table_exists(conn, "chatroom_member")? && table_exists(conn, "name2id")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT nr.username, nm.username
             FROM chatroom_member cm
             JOIN name2id nr ON nr.rowid = cm.room_id
             JOIN name2id nm ON nm.rowid = cm.member_id",
        ) {
            let mut by_room: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(room), Ok(member)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let disp = room_nick_lookup
                            .get(&(room.clone(), member.clone()))
                            .cloned();
                        by_room.entry(room).or_default().push((member, disp));
                    }
                }
            }
            for (room_id, members) in by_room {
                if !members.is_empty() {
                    records.push(IngestRecord::RoomMembers(RoomMembersInput {
                        room_id,
                        members,
                    }));
                }
            }
        }
    }

    // Load group announcements + editor + publish timestamp from chat_room_info_detail.
    let mut announcements: HashMap<String, (String, Option<String>, Option<i64>)> = HashMap::new();
    if table_exists(conn, "chat_room_info_detail")? {
        let has_editor = column_exists(conn, "chat_room_info_detail", "announcement_editor_")?;
        let has_ts = column_exists(conn, "chat_room_info_detail", "announcement_publish_time_")?;
        let sql = format!(
            "SELECT username_, announcement_, {}, {} FROM chat_room_info_detail WHERE announcement_ IS NOT NULL",
            if has_editor { "announcement_editor_" } else { "NULL" },
            if has_ts { "announcement_publish_time_" } else { "NULL" }
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(u), Ok(ann)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let clean = ann.trim();
                        if !clean.is_empty() {
                            let editor = r
                                .get::<_, Option<String>>(2)
                                .ok()
                                .flatten()
                                .filter(|s| !s.is_empty());
                            let ts = r.get::<_, Option<i64>>(3).ok().flatten().filter(|&t| t > 0);
                            announcements.insert(u, (clean.to_string(), editor, ts));
                        }
                    }
                }
            }
        }
    }

    // Load official-account extra metadata from biz_info.
    let mut biz_extra: HashMap<String, serde_json::Value> = HashMap::new();
    if table_exists(conn, "biz_info")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT username, home_url, brand_info, external_info FROM biz_info WHERE username IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(u) = r.get::<_, String>(0) {
                        let home = r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        let brand = r
                            .get::<_, Option<String>>(2)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        let ext = r
                            .get::<_, Option<String>>(3)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        if home.is_some() || brand.is_some() || ext.is_some() {
                            biz_extra.insert(
                                u,
                                serde_json::json!({
                                    "home_url": home,
                                    "brand_info": brand,
                                    "external_info": ext,
                                }),
                            );
                        }
                    }
                }
            }
        }
    }

    let has_extra = column_exists(conn, "contact", "extra_buffer")?;
    let sql = if has_extra {
        "SELECT username, alias, remark, nick_name, extra_buffer FROM contact WHERE username IS NOT NULL"
    } else {
        "SELECT username, alias, remark, nick_name, NULL FROM contact WHERE username IS NOT NULL"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let username: String = r.get(0)?;
        if username.is_empty() {
            continue;
        }
        md5_to_room.insert(md5_hex(&username), username.clone());
        let kind = classify_contact_kind(&username);
        let room_nicknames = room_member_nicks.remove(&username).unwrap_or_default();
        let avatar_sha256 = avatars_by_user.get(&username).cloned();
        let (announcement, announcement_editor, announcement_ts) =
            match announcements.remove(&username) {
                Some((a, e, t)) => (Some(a), e, t),
                None => (None, None, None),
            };
        let owner = room_owners.remove(&username);
        let parsed_extra = r
            .get::<_, Option<Vec<u8>>>(4)
            .ok()
            .flatten()
            .map(|buf| parse_contact_extra_proto(&buf, label_names));

        let signature = parsed_extra.as_ref().and_then(|e| e.signature.clone());
        let region = parsed_extra.as_ref().and_then(|e| e.region.clone());
        let labels_json = parsed_extra.as_ref().and_then(|e| {
            (!e.labels.is_empty())
                .then(|| serde_json::to_string(&e.labels).ok())
                .flatten()
        });
        let extra_json = {
            let mut obj = serde_json::Map::new();
            if let Some(ex) = parsed_extra {
                if let Some(desc) = ex.remark_desc {
                    obj.insert("remark_desc".into(), serde_json::Value::String(desc));
                }
                if let Some(ph) = ex.phone {
                    obj.insert("phone".into(), serde_json::Value::String(ph));
                }
                if let Some(bg) = ex.sns_bg_url {
                    obj.insert("sns_bg_url".into(), serde_json::Value::String(bg));
                }
            }
            if let Some(biz) = biz_extra.remove(&username) {
                obj.insert("biz_info".into(), biz);
            }
            (!obj.is_empty())
                .then(|| serde_json::to_string(&serde_json::Value::Object(obj)).ok())
                .flatten()
        };

        records.push(IngestRecord::Contact(ContactInput {
            handle: username,
            kind: kind.into(),
            alias_id: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
            remark: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
            nickname: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
            avatar_sha256,
            announcement,
            announcement_editor,
            announcement_ts,
            owner,
            signature,
            region,
            labels_json,
            extra_json,
            room_nicknames,
            raw_json: None,
        }));
    }
    Ok(())
}

pub(crate) fn classify_contact_kind(username: &str) -> &'static str {
    if username.ends_with("@chatroom") || username.ends_with("@im.chatroom") {
        "group"
    } else if username.starts_with("gh_") {
        "biz"
    } else if matches!(username, "notifymessage" | "weixin" | "fmessage") {
        "service"
    } else {
        "person"
    }
}

#[derive(Default)]
struct ContactExtraInfo {
    signature: Option<String>,
    region: Option<String>,
    remark_desc: Option<String>,
    sns_bg_url: Option<String>,
    phone: Option<String>,
    labels: Vec<String>,
}

fn parse_contact_extra_proto(
    buf: &[u8],
    label_names: &HashMap<String, String>,
) -> ContactExtraInfo {
    let mut info = ContactExtraInfo::default();
    let mut country = String::new();
    let mut province = String::new();
    let mut city = String::new();

    for (fnum, val) in proto_fields(buf) {
        let ProtoVal::Bytes(slice) = val else {
            continue;
        };
        let Ok(s) = std::str::from_utf8(slice) else {
            continue;
        };
        let clean = s.trim();
        if clean.is_empty() {
            continue;
        }
        match fnum {
            4 => info.signature = Some(clean.to_string()),
            5 => country = clean.to_string(),
            6 => province = clean.to_string(),
            7 => city = clean.to_string(),
            9 if clean.starts_with("http") => info.sns_bg_url = Some(clean.to_string()),
            14 => info.remark_desc = Some(clean.to_string()),
            30 => {
                for raw_id in clean.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                    let name = label_names
                        .get(raw_id)
                        .cloned()
                        .unwrap_or_else(|| raw_id.to_string());
                    if !info.labels.contains(&name) {
                        info.labels.push(name);
                    }
                }
            }
            33 | 43 if info.phone.is_none() => {
                let printable: String = clean
                    .chars()
                    .filter(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | ' '))
                    .collect();
                let p = printable.trim();
                if p.len() >= 7 {
                    info.phone = Some(p.to_string());
                }
            }
            _ => {}
        }
    }

    let parts: Vec<&str> = [country.as_str(), province.as_str(), city.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if !parts.is_empty() {
        info.region = Some(parts.join(" "));
    }
    info
}

fn extract_head_images(
    conn: &Connection,
    avatars: &mut HashMap<String, String>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Result<()> {
    if !table_exists(conn, "head_image")? {
        return Ok(());
    }
    let mut stmt = conn
        .prepare("SELECT username, image_buffer FROM head_image WHERE image_buffer IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if let (Ok(user), Ok(bytes)) = (r.get::<_, String>(0), r.get::<_, Vec<u8>>(1)) {
            if !user.is_empty() && bytes.len() >= 16 {
                let sha = objects::sha256_bytes(&bytes);
                staged_blobs.entry(sha.clone()).or_insert(bytes);
                avatars.insert(user, sha);
            }
        }
    }
    Ok(())
}

fn load_emoticon_captions(conn: &Connection, captions: &mut HashMap<String, String>) -> Result<()> {
    for (tbl, md5_col, cap_col) in [
        ("kNonStoreEmoticonTable", "md5", "caption"),
        ("kStoreEmoticonCaptionsTable", "md5_", "caption_"),
    ] {
        if !table_exists(conn, tbl)? {
            continue;
        }
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT {md5_col}, {cap_col} FROM \"{tbl}\" WHERE {cap_col} IS NOT NULL"
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(m), Ok(c)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let clean = c.trim();
                        if !clean.is_empty() {
                            captions
                                .entry(m.to_ascii_lowercase())
                                .or_insert_with(|| clean.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn extract_transfers(conn: &Connection, records: &mut Vec<IngestRecord>) -> Result<()> {
    if table_exists(conn, "transferTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT transfer_id, session_name, pay_payer, pay_receiver, message_server_id,
                    pay_sub_type, begin_transfer_time, last_modified_time
             FROM transferTable WHERE transfer_id IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(tid) = r.get::<_, String>(0) {
                        if tid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::Transfer(crate::db::TransferInput {
                            transfer_id: tid,
                            kind: "transfer".into(),
                            room_id: r
                                .get::<_, Option<String>>(1)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            payer: r
                                .get::<_, Option<String>>(2)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            receiver: r
                                .get::<_, Option<String>>(3)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            server_id: r.get(4).ok().flatten(),
                            status_code: r.get(5).ok().flatten(),
                            begin_ts: r.get(6).ok().flatten(),
                            modified_ts: r.get(7).ok().flatten(),
                            raw_json: None,
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "redEnvelopeTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT send_id, session_name, sender_user_name, message_server_id, hb_status
             FROM redEnvelopeTable WHERE send_id IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(sid) = r.get::<_, String>(0) {
                        if sid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::Transfer(crate::db::TransferInput {
                            transfer_id: format!("hb:{sid}"),
                            kind: "red_envelope".into(),
                            room_id: r.get(1).ok().flatten(),
                            payer: r.get(2).ok().flatten(),
                            receiver: None,
                            server_id: r.get(3).ok().flatten(),
                            status_code: r.get(4).ok().flatten(),
                            begin_ts: None,
                            modified_ts: None,
                            raw_json: None,
                        }));
                    }
                }
            }
        }
    }
    Ok(())
}

fn extract_emoticons(
    conn: &Connection,
    captions: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if table_exists(conn, "kStoreEmoticonPackageTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT package_id_, package_name_, author_, introduction_, copyright_, store_icon_url_, panel_url_, install_time_
             FROM kStoreEmoticonPackageTable WHERE package_id_ IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(pid) = r.get::<_, String>(0) {
                        if pid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::EmoticonPackage(EmoticonPackageInput {
                            package_id: pid,
                            name: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            author: r.get(2).ok().flatten().filter(|s: &String| !s.is_empty()),
                            introduction: r
                                .get(3)
                                .ok()
                                .flatten()
                                .filter(|s: &String| !s.is_empty()),
                            copyright: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                            icon_url: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                            panel_url: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                            install_ts: r.get(7).ok().flatten().filter(|&t| t > 0),
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "kStoreEmoticonFilesTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5_, package_id_, type_ FROM kStoreEmoticonFilesTable WHERE md5_ IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(md5) = r.get::<_, String>(0) {
                        let key = md5.to_ascii_lowercase();
                        if key.len() != 32 {
                            continue;
                        }
                        records.push(IngestRecord::Emoticon(EmoticonInput {
                            caption: captions.get(&key).cloned(),
                            md5: key,
                            package_id: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            emoticon_type: r.get(2).ok().flatten(),
                            blob_sha256: None,
                            cdn_url: None,
                            thumb_url: None,
                            encrypt_url: None,
                            aes_key: None,
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "kNonStoreEmoticonTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5, product_id, caption, type, cdn_url, thumb_url, encrypt_url, aes_key
             FROM kNonStoreEmoticonTable WHERE md5 IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(md5) = r.get::<_, String>(0) {
                        let key = md5.to_ascii_lowercase();
                        if key.len() != 32 {
                            continue;
                        }
                        let cap = r
                            .get::<_, Option<String>>(2)
                            .ok()
                            .flatten()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| captions.get(&key).cloned());
                        records.push(IngestRecord::Emoticon(EmoticonInput {
                            md5: key,
                            package_id: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            caption: cap,
                            emoticon_type: r.get(3).ok().flatten(),
                            blob_sha256: None,
                            cdn_url: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                            thumb_url: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                            encrypt_url: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                            aes_key: r.get(7).ok().flatten().filter(|s: &String| !s.is_empty()),
                        }));
                    }
                }
            }
        }
    }
    Ok(())
}

fn extract_friend_requests(
    conn: &Connection,
    label_names: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "FMessageTable")? {
        return Ok(());
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT user_name_, type_, timestamp_, content_, is_sender_, scene_, remark_, label_ids_
         FROM FMessageTable WHERE user_name_ IS NOT NULL",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                let Ok(username) = r.get::<_, String>(0) else {
                    continue;
                };
                if username.is_empty() {
                    continue;
                }
                let ts: i64 = r.get::<_, Option<i64>>(2).ok().flatten().unwrap_or(0);
                let raw_labels: Option<String> = r.get(7).ok().flatten();
                let labels_json = raw_labels.and_then(|s| {
                    let mapped: Vec<String> = s
                        .split(',')
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .map(|id| {
                            label_names
                                .get(id)
                                .cloned()
                                .unwrap_or_else(|| id.to_string())
                        })
                        .collect();
                    (!mapped.is_empty())
                        .then(|| serde_json::to_string(&mapped).ok())
                        .flatten()
                });
                records.push(IngestRecord::FriendRequest(FriendRequestInput {
                    username,
                    req_type: r.get(1).ok().flatten(),
                    ts,
                    content: r.get(3).ok().flatten().filter(|s: &String| !s.is_empty()),
                    is_sender: r.get::<_, Option<i64>>(4).ok().flatten().unwrap_or(0) != 0,
                    scene: r.get(5).ok().flatten(),
                    remark: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                    labels_json,
                }));
            }
        }
    }
    Ok(())
}

fn extract_moment_notifications(
    conn: &Connection,
    last_notif_local_id: &mut Option<i64>,
    since_ts: Option<i64>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    // Match SnsMessage_* (e.g. SnsMessage_tmp3) dynamically.
    let mut tbls = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'SnsMessage%'")
    {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(name) = r.get::<_, String>(0) {
                    tbls.push(name);
                }
            }
        }
    }
    let min_local_id = if since_ts.is_none() {
        *last_notif_local_id
    } else {
        None
    };
    let mut max_seen = *last_notif_local_id;
    for tbl in tbls {
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT local_id, feed_id, type, create_time, from_username, from_nickname, to_username, to_nickname, content FROM \"{tbl}\""
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(local_id) = r.get::<_, i64>(0) else {
                        continue;
                    };
                    if max_seen.is_none_or(|m| local_id > m) {
                        max_seen = Some(local_id);
                    }
                    if let Some(prev) = min_local_id {
                        if local_id <= prev {
                            continue;
                        }
                    }
                    let ts = r.get::<_, Option<i64>>(3).ok().flatten().unwrap_or(0);
                    if let Some(since) = since_ts {
                        if ts > 0 && ts < since {
                            continue;
                        }
                    }
                    let feed_id = match r.get_ref(1) {
                        Ok(rusqlite::types::ValueRef::Integer(n)) => Some(n.to_string()),
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            Some(String::from_utf8_lossy(b).into_owned())
                        }
                        _ => None,
                    };
                    records.push(IngestRecord::MomentNotification(MomentNotificationInput {
                        local_id,
                        feed_id,
                        notif_type: r.get(2).ok().flatten(),
                        ts,
                        from_user: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                        from_nick: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                        to_user: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                        to_nick: r.get(7).ok().flatten().filter(|s: &String| !s.is_empty()),
                        content: r.get(8).ok().flatten().filter(|s: &String| !s.is_empty()),
                    }));
                }
            }
        }
    }
    if since_ts.is_none() {
        *last_notif_local_id = max_seen;
    }
    Ok(())
}

fn extract_solitaires(
    conn: &Connection,
    md5_to_room: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    let mut tbls = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Solitaire_%'")
    {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(name) = r.get::<_, String>(0) {
                    tbls.push(name);
                }
            }
        }
    }
    for tbl in tbls {
        let hash = tbl.strip_prefix("Solitaire_").unwrap_or("");
        let room_id = md5_to_room.get(&hash.to_ascii_lowercase()).cloned();
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT sid, header, footer, content, solitaire_string, active_time FROM \"{tbl}\""
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let sid = match r.get_ref(0) {
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
                        _ => continue,
                    };
                    if sid.is_empty() {
                        continue;
                    }
                    let header: Option<String> = r.get(1).ok().flatten();
                    let footer: Option<String> = r.get(2).ok().flatten();
                    let content_raw: String = r
                        .get::<_, Option<String>>(3)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let sol_str: String = r
                        .get::<_, Option<String>>(4)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let content = if !sol_str.trim().is_empty() {
                        sol_str
                    } else {
                        content_raw
                    };
                    let title = header
                        .as_deref()
                        .and_then(|h| h.lines().next())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    records.push(IngestRecord::Solitaire(SolitaireInput {
                        sid,
                        room_id: room_id.clone(),
                        title,
                        header: header.filter(|s| !s.trim().is_empty()),
                        footer: footer.filter(|s| !s.trim().is_empty()),
                        content,
                        active_ts: r.get(5).ok().flatten(),
                    }));
                }
            }
        }
    }
    Ok(())
}

fn extract_sessions(
    conn: &Connection,
    md5_to_room: &mut HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "SessionTable")? {
        return Ok(());
    }
    let has_hidden = column_exists(conn, "SessionTable", "is_hidden")?;
    let has_draft = column_exists(conn, "SessionTable", "draft")?;
    let sql = format!(
        "SELECT username, {}, {} FROM SessionTable WHERE username IS NOT NULL",
        if has_hidden { "is_hidden" } else { "0" },
        if has_draft { "draft" } else { "NULL" },
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let u: String = r.get(0)?;
        if u.is_empty() {
            continue;
        }
        md5_to_room.insert(md5_hex(&u), u.clone());
        let is_hidden = r.get::<_, Option<i64>>(1).ok().flatten().unwrap_or(0) != 0;
        let draft = r
            .get::<_, Option<String>>(2)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        if is_hidden || draft.is_some() {
            records.push(IngestRecord::SessionMeta(SessionMetaInput {
                room_id: u,
                is_hidden,
                draft,
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
fn populate_name2id(
    conn: &Connection,
    md5_to_room: &mut HashMap<String, String>,
) -> HashMap<i64, String> {
    let mut id_to_name = HashMap::new();
    if !table_exists(conn, "Name2Id").unwrap_or(false) {
        return id_to_name;
    }
    if let Ok(mut stmt) =
        conn.prepare("SELECT rowid, user_name FROM Name2Id WHERE user_name IS NOT NULL")
    {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let (Ok(id), Ok(u)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                    if !u.is_empty() {
                        md5_to_room.insert(md5_hex(&u), u.clone());
                        id_to_name.insert(id, u);
                    }
                }
            }
        }
    }
    id_to_name
}

fn load_hardlinks(
    conn: &Connection,
    wechat_dir: &Path,
    map: &mut HashMap<String, Vec<PathBuf>>,
) -> Result<()> {
    let mut dirs: HashMap<i64, String> = HashMap::new();
    if table_exists(conn, "dir2id")? {
        let mut stmt = conn.prepare("SELECT rowid, username FROM dir2id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if let (Ok(id), Ok(name)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                dirs.insert(id, name);
            }
        }
    }
    for tbl in [
        "image_hardlink_info_v4",
        "image_hardlink_info_v3",
        "video_hardlink_info_v4",
        "video_hardlink_info_v3",
        "file_hardlink_info_v4",
        "file_hardlink_info_v3",
    ] {
        if !table_exists(conn, tbl)? {
            continue;
        }
        let sql = format!("SELECT md5, file_name, dir1, dir2 FROM \"{tbl}\" WHERE md5 IS NOT NULL");
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(md5) = r.get::<_, String>(0) else {
                        continue;
                    };
                    let Ok(fname) = r.get::<_, String>(1) else {
                        continue;
                    };
                    let d1 = r.get::<_, i64>(2).ok().and_then(|id| dirs.get(&id));
                    let d2 = r.get::<_, i64>(3).ok().and_then(|id| dirs.get(&id));
                    let mut rel = wechat_dir.join("msg");
                    if tbl.starts_with("image_") {
                        rel = rel.join("attach");
                    } else if tbl.starts_with("video_") {
                        rel = rel.join("video");
                    } else {
                        rel = rel.join("file");
                    }
                    if let Some(s) = d1 {
                        rel = rel.join(s);
                    }
                    if let Some(s) = d2 {
                        rel = rel.join(s);
                    }
                    let key = md5.to_ascii_lowercase();
                    if tbl.starts_with("image_") {
                        map.entry(key.clone())
                            .or_default()
                            .push(rel.join("Img").join(&fname));
                    }
                    map.entry(key).or_default().push(rel.join(&fname));
                }
            }
        }
    }
    Ok(())
}

/// Fast direct filesystem index of `msg/attach/`, `msg/video/`, `msg/file/`,
/// and `cache/*/Message/{Bubble,Thumb}/` so every `.dat` image, `.mp4` video,
/// cached bubble/thumb preview, and downloaded file is resolved by MD5, filename, or `(room_md5, local_id)`.
fn index_msg_media_dirs(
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

fn lookup_chat_file<'a>(
    files_by_name: &'a HashMap<String, PathBuf>,
    fname: &str,
    create_time: i64,
) -> Option<&'a PathBuf> {
    for ym in crate::wechat::realtime::candidate_months(create_time, create_time) {
        if let Some(p) = files_by_name.get(&format!("{ym}/{fname}")) {
            return Some(p);
        }
    }
    files_by_name.get(fname)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn extract_msg_table(
    conn: &Connection,
    shard_name: &str,
    table: &str,
    room_id: &str,
    self_wxid: &str,
    id_to_name: &HashMap<i64, String>,
    is_biz: bool,
    source_batch: &str,
    cursor: &TableCursor,
    since_ts: Option<i64>,
    now_secs: i64,
    now_ms: i64,
    voices: &mut LazyVoiceStore<'_>,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    files_by_name: &HashMap<String, PathBuf>,
    msg_thumbs: &HashMap<(String, i64), PathBuf>,
    emoticon_captions: &HashMap<String, String>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    pending_upgrades: &mut Vec<PendingUpgrade>,
    out: &mut ExtractOutput,
) -> Result<(TableCursor, bool)> {
    let has_packed = column_exists(conn, table, "packed_info_data")?;
    let has_status = column_exists(conn, table, "status")?;
    let has_wcdb_ct = column_exists(conn, table, "WCDB_CT_message_content")?;
    let has_real_sender = column_exists(conn, table, "real_sender_id")?;
    let packed_col = if has_packed {
        "packed_info_data"
    } else {
        "NULL"
    };
    let status_col = if has_status { "status" } else { "0" };
    let ct_col = if has_wcdb_ct {
        "WCDB_CT_message_content"
    } else {
        "0"
    };
    let real_sender_col = if has_real_sender {
        "real_sender_id"
    } else {
        "NULL"
    };

    let mut effective_max_local_id = cursor.max_local_id;
    if since_ts.is_none() && effective_max_local_id == 0 && cursor.last_sort_seq > 0 {
        effective_max_local_id = conn
            .query_row(
                &format!("SELECT COALESCE(MAX(local_id), 0) FROM \"{table}\""),
                [],
                |r| r.get(0),
            )
            .unwrap_or(cursor.last_local_id);
    }

    let sql = if let Some(since) = since_ts {
        format!(
            "SELECT local_id, sort_seq, server_id, local_type, create_time, message_content,
                    {packed_col}, {status_col}, {ct_col}, {real_sender_col}
             FROM \"{table}\"
             WHERE create_time >= {since}
             ORDER BY sort_seq ASC, local_id ASC"
        )
    } else {
        let lookback_ts = now_secs - HOT_LOOKBACK_SECS;
        format!(
            "SELECT local_id, sort_seq, server_id, local_type, create_time, message_content,
                    {packed_col}, {status_col}, {ct_col}, {real_sender_col}
             FROM \"{table}\"
             WHERE sort_seq > ?1
                OR (sort_seq = ?1 AND local_id > ?2)
                OR local_id > ?3
                OR create_time >= {lookback_ts}
             ORDER BY sort_seq ASC, local_id ASC"
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = if since_ts.is_some() {
        stmt.query([])?
    } else {
        stmt.query(rusqlite::params![
            cursor.last_sort_seq,
            cursor.last_local_id,
            effective_max_local_id
        ])?
    };

    let mut raw_rows = Vec::new();
    while let Some(r) = rows.next()? {
        let wcdb_ct: i64 = r.get::<_, Option<i64>>(8)?.unwrap_or(0);
        raw_rows.push(RawMsgRow {
            local_id: r.get(0)?,
            sort_seq: r.get(1)?,
            server_id: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            local_type: r.get(3)?,
            create_time: r.get(4)?,
            content_raw: read_content_string(r.get_ref(5)?, wcdb_ct == 4)?,
            packed_info: r.get(6).ok().flatten(),
            status: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            real_sender_id: r.get(9).ok().flatten(),
        });
    }

    process_msg_rows(
        raw_rows,
        shard_name,
        table,
        room_id,
        self_wxid,
        id_to_name,
        is_biz,
        source_batch,
        cursor,
        effective_max_local_id,
        now_secs,
        now_ms,
        voices,
        hardlinks,
        files_by_name,
        msg_thumbs,
        emoticon_captions,
        v2_key,
        xor_tail,
        pending_upgrades,
        out,
    )
}

#[allow(clippy::too_many_arguments)]
fn process_msg_rows(
    raw_rows: Vec<RawMsgRow>,
    shard_name: &str,
    table: &str,
    room_id: &str,
    self_wxid: &str,
    id_to_name: &HashMap<i64, String>,
    is_biz: bool,
    source_batch: &str,
    cursor: &TableCursor,
    effective_max_local_id: i64,
    now_secs: i64,
    now_ms: i64,
    voices: &mut LazyVoiceStore<'_>,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    files_by_name: &HashMap<String, PathBuf>,
    msg_thumbs: &HashMap<(String, i64), PathBuf>,
    emoticon_captions: &HashMap<String, String>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    pending_upgrades: &mut Vec<PendingUpgrade>,
    out: &mut ExtractOutput,
) -> Result<(TableCursor, bool)> {
    let mut next_cur = TableCursor {
        last_sort_seq: cursor.last_sort_seq,
        last_local_id: cursor.last_local_id,
        max_local_id: effective_max_local_id,
    };
    let needed_voices: HashSet<i64> = raw_rows
        .iter()
        .filter(|r| (r.local_type & 0xFFFF_FFFF) == 34 && r.server_id > 0)
        .map(|r| r.server_id)
        .collect();
    if !needed_voices.is_empty() {
        voices.ensure_loaded_for(&needed_voices)?;
    }
    let mut had_deferred = false;
    for raw in raw_rows {
        let local_id = raw.local_id;
        let sort_seq = raw.sort_seq;
        let server_id = raw.server_id;
        let local_type = raw.local_type;
        let create_time = raw.create_time;

        // Defer brand-new messages without server_id (< 60s old) by one tick so they arrive with
        // server_id. Never advance the cursor or shard_stamp past a deferred row!
        if server_id <= 0 && (now_secs - create_time).abs() < DEFER_NO_SERVER_ID_SECS {
            had_deferred = true;
            continue;
        }

        let content_raw = raw.content_raw;
        let packed_info = raw.packed_info;
        let status = raw.status;
        let real_sender_id = raw.real_sender_id;

        let msg_type = local_type & 0xFFFF_FFFF;
        let sub_type = (local_type >> 32) & 0xFFFF_FFFF;

        let is_group = is_chatroom(room_id);
        let (mut sender, mut outgoing, body_raw) =
            if let Some(real_name) = real_sender_id.and_then(|id| id_to_name.get(&id)) {
                let is_self = !self_wxid.is_empty() && real_name == self_wxid;
                let body = if is_group && !is_self {
                    if let Some(stripped) = content_raw.strip_prefix(&format!("{real_name}:\n")) {
                        stripped.to_string()
                    } else {
                        split_group_sender(room_id, &content_raw, status).1
                    }
                } else {
                    content_raw.clone()
                };
                (real_name.clone(), is_self, body)
            } else if status == 2 && !self_wxid.is_empty() {
                (self_wxid.to_string(), true, content_raw.clone())
            } else {
                let (fallback_sender, body) = split_group_sender(room_id, &content_raw, status);
                let is_self = !self_wxid.is_empty() && fallback_sender == self_wxid;
                (fallback_sender, is_self, body)
            };
        // Older chatroom video messages sometimes store the chatroom ID in `real_sender_id`
        // while carrying the true sender in `<videomsg fromusername = "..." />`.
        if is_group && sender == room_id && msg_type == 43 {
            if let Some(from_u) = crate::wechat::rich::extract_xml_attr(&body_raw, "fromusername") {
                if !is_chatroom(&from_u) {
                    outgoing = !self_wxid.is_empty() && from_u == self_wxid;
                    sender = from_u;
                }
            }
        }
        let source_key = format!("{source_batch}:{shard_name}:{room_id}:{local_id}");
        let msg_key = if server_id > 0 {
            format!("srv:{room_id}:{server_id}")
        } else {
            format!("loc:{source_key}")
        };

        let mut attachments = Vec::new();
        let mut reply_to_key = None;
        let mut forwarded_json = None;
        let mut clean_text = body_raw.clone();
        let recall_target_server_id = if matches!(msg_type, 10000 | 10002) {
            extract_recall_newmsgid(&body_raw)
        } else {
            None
        };
        let recalled = matches!(msg_type, 10000 | 10002)
            && recall_target_server_id.is_some_and(|target| server_id <= 0 || target == server_id);

        // Voice attachment from media_*.db (loaded lazily; late arrivals tracked in pending_upgrades).
        if msg_type == 34 {
            clean_text.clear();
            if let Some(silk) = voices.get(server_id)? {
                let sha = objects::sha256_bytes(silk);
                let len = silk.len() as u64;
                out.staged_blobs
                    .entry(sha.clone())
                    .or_insert_with(|| silk.clone());
                attachments.push(AttachmentInput {
                    slot: "main".into(),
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
                });
            } else if server_id > 0 && (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000) {
                upsert_pending_upgrade(
                    pending_upgrades,
                    PendingUpgrade {
                        msg_key: msg_key.clone(),
                        source_key: source_key.clone(),
                        room_id: room_id.to_string(),
                        slot: "main".into(),
                        role: "voice".into(),
                        media_md5: String::new(),
                        current_quality: "none".into(),
                        expires_ms: now_ms + UPGRADE_WINDOW_MS,
                        server_id: Some(server_id),
                        filename: None,
                        create_time: Some(create_time),
                        candidate_paths: Vec::new(),
                    },
                );
            }
        }

        // Image / video media via packed_info_data MD5 or XML md5="..." -> disk/hardlink lookup,
        // with fallback to `cache/*/Message/<room_md5>/Thumb/<local_id>_*_thumb.jpg`.
        if matches!(msg_type, 3 | 43) {
            clean_text.clear();
            let role = if msg_type == 3 { "image" } else { "video" };
            let media_md5 = packed_info
                .as_deref()
                .and_then(|b| extract_media_md5_from_packed(b, msg_type))
                .or_else(|| extract_xml_attr_md5(&body_raw));
            let mut resolved_att: Option<AttachmentInput> = None;
            if let Some(md5) = media_md5 {
                let (att, track_upgrade) = resolve_media_attachment(
                    &md5,
                    role,
                    hardlinks,
                    v2_key,
                    xor_tail,
                    &mut out.staged_blobs,
                );
                if track_upgrade && (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000) {
                    let candidate_paths = hardlinks
                        .get(&md5.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_default();
                    upsert_pending_upgrade(
                        pending_upgrades,
                        PendingUpgrade {
                            msg_key: msg_key.clone(),
                            source_key: source_key.clone(),
                            room_id: room_id.to_string(),
                            slot: "main".into(),
                            role: role.into(),
                            media_md5: md5,
                            current_quality: att.quality.clone(),
                            expires_ms: now_ms + UPGRADE_WINDOW_MS,
                            server_id: None,
                            filename: None,
                            create_time: Some(create_time),
                            candidate_paths,
                        },
                    );
                }
                resolved_att = Some(att);
            }
            // Fallback to cache/*/Message/<room_md5>/Thumb/<local_id>_*_thumb.jpg if no blob yet.
            let needs_thumb = resolved_att
                .as_ref()
                .map(|a| a.blob_sha256.is_none())
                .unwrap_or(true);
            if needs_thumb {
                let room_md5 = table
                    .strip_prefix("Msg_")
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_else(|| md5_hex(room_id));
                if let Some(tp) = msg_thumbs.get(&(room_md5, local_id)) {
                    if let Ok(bytes) = fs::read(tp) {
                        if bytes.len() >= 16 {
                            let sha = objects::sha256_bytes(&bytes);
                            let len = bytes.len() as u64;
                            out.staged_blobs.entry(sha.clone()).or_insert(bytes);
                            resolved_att = Some(AttachmentInput {
                                slot: "main".into(),
                                role: role.into(),
                                quality: "thumb".into(),
                                blob_sha256: Some(sha.clone()),
                                thumb_sha256: Some(sha),
                                bytes: Some(len),
                                mime: Some("image/jpeg".into()),
                                filename: None,
                                duration_ms: None,
                                width: None,
                                height: None,
                            });
                        }
                    }
                }
            }
            if let Some(att) = resolved_att {
                attachments.push(att);
            }
        }

        // Composite appmsg (type 49): quote (57), forwarded record (19), file (6), article push/share (5).
        let mut deferred_articles: Vec<IngestRecord> = Vec::new();
        if msg_type == 49 {
            if sub_type == 6 {
                if let Some(fname) = extract_appmsg_title(&body_raw) {
                    clean_text = fname.clone();
                    let mut staged_file = false;
                    if let Some(fp) = lookup_chat_file(files_by_name, &fname, create_time) {
                        if is_file_stable_for_ingest(fp) {
                            if let Ok(bytes) = fs::read(fp) {
                                let mp4_ok = !fp
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                                    || is_complete_mp4(&bytes);
                                if mp4_ok {
                                    let sha = objects::sha256_bytes(&bytes);
                                    let len = bytes.len() as u64;
                                    out.staged_blobs.entry(sha.clone()).or_insert(bytes);
                                    attachments.push(AttachmentInput {
                                        slot: "main".into(),
                                        role: "file".into(),
                                        quality: "original".into(),
                                        blob_sha256: Some(sha),
                                        thumb_sha256: None,
                                        bytes: Some(len),
                                        mime: None,
                                        filename: Some(fname.clone()),
                                        duration_ms: None,
                                        width: None,
                                        height: None,
                                    });
                                    staged_file = true;
                                }
                            }
                        }
                    }
                    if !staged_file && (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000) {
                        upsert_pending_upgrade(
                            pending_upgrades,
                            PendingUpgrade {
                                msg_key: msg_key.clone(),
                                source_key: source_key.clone(),
                                room_id: room_id.to_string(),
                                slot: "main".into(),
                                role: "file".into(),
                                media_md5: String::new(),
                                current_quality: "none".into(),
                                expires_ms: now_ms + UPGRADE_WINDOW_MS,
                                server_id: None,
                                filename: Some(fname),
                                create_time: Some(create_time),
                                candidate_paths: Vec::new(),
                            },
                        );
                    }
                }
            } else if sub_type == 57 {
                if let Some((title, refer_srv)) =
                    crate::wechat::rich::extract_quote_fields(&body_raw)
                {
                    clean_text = title;
                    if let Some(svrid) = refer_srv {
                        reply_to_key = Some(format!("srv:{room_id}:{svrid}"));
                    }
                }
            } else if sub_type == 19 {
                let (title, items) = crate::wechat::rich::extract_forwarded_record(&body_raw);
                if let Some(t) = title {
                    clean_text = t;
                }
                if !items.is_empty() {
                    forwarded_json = Some(serde_json::to_string(&items)?);
                }
                stage_macos_forwarded_media(
                    &body_raw,
                    hardlinks,
                    files_by_name,
                    v2_key,
                    xor_tail,
                    &mut out.staged_blobs,
                    &mut attachments,
                );
            }

            // Collect official-account pushes (biz_message_*) and chat-shared articles (sub_type == 5).
            // Emit AFTER the referencing Message so `article_refs` always resolves on first ingest!
            if is_biz || sub_type == 5 {
                for item in extract_push_articles(&body_raw) {
                    deferred_articles.push(IngestRecord::Article(ArticleInput {
                        canonical_key: item.canonical_key,
                        publisher_id: room_id.to_string(),
                        publisher_name: None,
                        title: item.title,
                        author: item.author,
                        published_ts: item.pub_time.or(Some(create_time)),
                        canonical_url: item.fetch_url,
                        capture_state: "pending".into(),
                        html_sha256: None,
                        body_text: String::new(),
                        assets: BTreeMap::new(),
                        force: false,
                        ref_msg_key: Some(msg_key.clone()),
                        ref_item_index: item.item_index,
                    }));
                }
            }
        }

        // Convert remaining rich XML types (stickers, video channels, mini-programs, transfers,
        // red envelopes, locations, contact cards, VoIP, system/pat notices) into readable text.
        if !(msg_type == 49 && matches!(sub_type, 6 | 19 | 57)) {
            let rich = crate::wechat::rich::parse_rich_message(
                msg_type,
                sub_type,
                &body_raw,
                emoticon_captions,
            );
            if let Some(readable) = rich.readable_text {
                clean_text = readable;
            }
        }

        let raw_json = serde_json::json!({
            "local_id": local_id,
            "server_id": server_id,
            "msg_type": msg_type,
            "sub_type": sub_type,
            "content": body_raw,
        })
        .to_string();

        out.records.push(IngestRecord::Message(MessageInput {
            msg_key,
            source_key: Some(source_key),
            room_id: room_id.to_string(),
            sender,
            server_id: (server_id > 0).then_some(server_id),
            msg_type,
            sub_type,
            sent_ts: create_time,
            sort_seq,
            outgoing,
            recalled,
            text: clean_text,
            reply_to_key,
            forwarded_json,
            recall_target_server_id,
            raw_json,
            attachments,
        }));
        out.records.extend(deferred_articles);

        if !had_deferred {
            if (sort_seq, local_id) > (next_cur.last_sort_seq, next_cur.last_local_id) {
                next_cur.last_sort_seq = sort_seq;
                next_cur.last_local_id = local_id;
            }
            if local_id > next_cur.max_local_id {
                next_cur.max_local_id = local_id;
            }
        }
    }

    Ok((next_cur, had_deferred))
}

pub(crate) fn extract_recall_newmsgid(xml: &str) -> Option<i64> {
    if !xml.contains("revokemsg") && !xml.contains("newmsgid") {
        return None;
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_tag = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = true;
            }
            Ok(Event::Text(t)) if in_tag => {
                if let Ok(v) = t.unescape() {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::CData(c)) if in_tag => {
                if let Ok(v) = std::str::from_utf8(c.as_ref()) {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::End(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

pub(crate) fn media_quality_rank(q: &str) -> u8 {
    match q {
        "original" => 2,
        "thumb" => 1,
        _ => 0,
    }
}

pub(crate) fn best_available_quality_for_role(paths: &[PathBuf], role: &str) -> u8 {
    let mut best = 0u8;
    for p in paths {
        if !p.is_file() {
            continue;
        }
        let fname_lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_thumb = fname_lower.ends_with("_t.dat")
            || fname_lower.ends_with("_b.dat")
            || fname_lower.ends_with("_thumb.jpg")
            || (role == "video"
                && (fname_lower.ends_with(".jpg")
                    || fname_lower.ends_with(".jpeg")
                    || fname_lower.ends_with(".png")
                    || fname_lower.ends_with(".dat")));
        if is_thumb {
            best = best.max(1);
        } else {
            return 2;
        }
    }
    best
}

/// Build exact O(1) candidate media paths for an image or video without scanning `msg/`.
pub(crate) fn targeted_media_candidates(
    wechat_dir: &Path,
    room_md5: &str,
    create_time: i64,
    now_secs: i64,
    role: &str,
    md5: &str,
    extra_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let key = md5.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };

    for p in extra_paths {
        push(p.clone());
    }

    let months = crate::wechat::realtime::candidate_months(create_time, now_secs);
    if role == "image" {
        for ym in &months {
            let img_dir = wechat_dir
                .join("msg/attach")
                .join(room_md5)
                .join(ym)
                .join("Img");
            push(img_dir.join(format!("{key}_h.dat")));
            push(img_dir.join(format!("{key}.dat")));
            push(img_dir.join(format!("{key}_t.dat")));
            push(img_dir.join(format!("{key}_b.dat")));
        }
    } else {
        for ym in &months {
            let vid_dir = wechat_dir.join("msg/video").join(ym);
            push(vid_dir.join(format!("{key}.mp4")));
            push(vid_dir.join(format!("{key}_raw.mp4")));
            push(vid_dir.join(format!("{key}_thumb.jpg")));
            push(vid_dir.join(format!("{key}.jpg")));
        }
    }
    out
}

fn find_chat_file_targeted(
    wechat_dir: &Path,
    filename: &str,
    create_time: i64,
    now_secs: i64,
) -> Option<PathBuf> {
    if filename.is_empty() || filename.contains('/') || filename.contains('\\') {
        return None;
    }
    for ym in crate::wechat::realtime::candidate_months(create_time, now_secs) {
        let p = wechat_dir.join("msg/file").join(ym).join(filename);
        if p.is_file() {
            return Some(p);
        }
    }
    let direct = wechat_dir.join("msg/file").join(filename);
    if direct.is_file() {
        return Some(direct);
    }
    None
}

fn upsert_pending_upgrade(pending: &mut Vec<PendingUpgrade>, item: PendingUpgrade) {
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

/// Fast-path O(pending) targeted probe when no DB shard (including `hardlink.db`) changed:
/// avoids decrypting `hardlink.db` and avoids recursive `msg/`/`cache/` directory walks.
fn check_pending_upgrades_targeted(
    wechat_dir: &Path,
    state: &mut CollectorState,
    v2_key: Option<[u8; 16]>,
    now_secs: i64,
    now_ms: i64,
    out: &mut ExtractOutput,
) {
    let mut deduped: Vec<PendingUpgrade> = Vec::with_capacity(state.pending_upgrades.len());
    for up in state.pending_upgrades.drain(..) {
        if up.expires_ms < now_ms {
            continue;
        }
        upsert_pending_upgrade(&mut deduped, up);
    }
    let mut xor_tail_opt: Option<Option<u8>> = state.cached_xor_tail.map(Some);
    let mut keep = Vec::new();
    for mut up in deduped {
        if up.role == "voice" {
            keep.push(up);
            continue;
        }
        if up.role == "file" {
            let mut resolved = false;
            if let Some(fname) = up.filename.as_deref() {
                let ts = up.create_time.unwrap_or(now_secs);
                if let Some(fp) = find_chat_file_targeted(wechat_dir, fname, ts, now_secs) {
                    if is_file_stable_for_ingest(&fp) {
                        if let Ok(bytes) = fs::read(&fp) {
                            let mp4_ok = !fp
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                                || is_complete_mp4(&bytes);
                            if mp4_ok {
                                let sha = objects::sha256_bytes(&bytes);
                                let len = bytes.len() as u64;
                                out.staged_blobs.entry(sha.clone()).or_insert(bytes);
                                out.records.push(IngestRecord::Message(MessageInput {
                                    msg_key: up.msg_key.clone(),
                                    source_key: Some(up.source_key.clone()),
                                    room_id: up.room_id.clone(),
                                    sender: String::new(),
                                    server_id: None,
                                    msg_type: 49,
                                    sub_type: 6,
                                    sent_ts: 0,
                                    sort_seq: 0,
                                    outgoing: false,
                                    recalled: false,
                                    text: String::new(),
                                    reply_to_key: None,
                                    forwarded_json: None,
                                    recall_target_server_id: None,
                                    raw_json: "{}".into(),
                                    attachments: vec![AttachmentInput {
                                        slot: up.slot.clone(),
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
                                    }],
                                }));
                                resolved = true;
                            }
                        }
                    }
                }
            }
            if !resolved {
                keep.push(up);
            }
            continue;
        }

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
            keep.push(up);
            continue;
        }
        let xor_tail = *xor_tail_opt.get_or_insert_with(|| resolve_xor_tail_cached(wechat_dir, state));
        let mut local_hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
        local_hl.insert(up.media_md5.to_ascii_lowercase(), candidates);
        let (att, still_pending) = resolve_media_attachment(
            &up.media_md5,
            &up.role,
            &local_hl,
            v2_key,
            xor_tail,
            &mut out.staged_blobs,
        );
        if media_quality_rank(&att.quality) > cur_rank {
            up.current_quality = att.quality.clone();
            out.records.push(IngestRecord::Message(MessageInput {
                msg_key: up.msg_key.clone(),
                source_key: Some(up.source_key.clone()),
                room_id: up.room_id.clone(),
                sender: String::new(),
                server_id: None,
                msg_type: if up.role == "image" { 3 } else { 43 },
                sub_type: 0,
                sent_ts: 0,
                sort_seq: 0,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![att],
            }));
        }
        if still_pending {
            keep.push(up);
        }
    }
    state.pending_upgrades = keep;
}

#[allow(clippy::too_many_arguments)]
fn check_pending_upgrades(
    wechat_dir: &Path,
    state: &mut CollectorState,
    hardlinks: &HashMap<String, Vec<PathBuf>>,
    files_by_name: &HashMap<String, PathBuf>,
    voices: &mut LazyVoiceStore<'_>,
    v2_key: Option<[u8; 16]>,
    xor_tail: Option<u8>,
    now_secs: i64,
    now_ms: i64,
    out: &mut ExtractOutput,
) -> Result<()> {
    // Collapse any pre-existing duplicates before probing disk so bloated state.json heals in place.
    let mut deduped: Vec<PendingUpgrade> = Vec::with_capacity(state.pending_upgrades.len());
    for up in state.pending_upgrades.drain(..) {
        if up.expires_ms < now_ms {
            continue;
        }
        upsert_pending_upgrade(&mut deduped, up);
    }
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
                    let sha = objects::sha256_bytes(silk);
                    let len = silk.len() as u64;
                    out.staged_blobs
                        .entry(sha.clone())
                        .or_insert_with(|| silk.clone());
                    out.records.push(IngestRecord::Message(MessageInput {
                        msg_key: up.msg_key.clone(),
                        source_key: Some(up.source_key.clone()),
                        room_id: up.room_id.clone(),
                        sender: String::new(),
                        server_id: Some(svrid),
                        msg_type: 34,
                        sub_type: 0,
                        sent_ts: 0,
                        sort_seq: 0,
                        outgoing: false,
                        recalled: false,
                        text: String::new(),
                        reply_to_key: None,
                        forwarded_json: None,
                        recall_target_server_id: None,
                        raw_json: "{}".into(),
                        attachments: vec![AttachmentInput {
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
                        }],
                    }));
                    continue;
                }
            }
            keep.push(up);
            continue;
        }

        if up.role == "file" {
            let mut resolved = false;
            if let Some(fname) = up.filename.as_deref() {
                let ts = up.create_time.unwrap_or(now_secs);
                let found_path = lookup_chat_file(files_by_name, fname, ts)
                    .cloned()
                    .or_else(|| find_chat_file_targeted(wechat_dir, fname, ts, now_secs));
                if let Some(fp) = found_path {
                    if is_file_stable_for_ingest(&fp) {
                        if let Ok(bytes) = fs::read(&fp) {
                            let mp4_ok = !fp
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
                                || is_complete_mp4(&bytes);
                            if mp4_ok {
                                let sha = objects::sha256_bytes(&bytes);
                                let len = bytes.len() as u64;
                                out.staged_blobs.entry(sha.clone()).or_insert(bytes);
                                out.records.push(IngestRecord::Message(MessageInput {
                                    msg_key: up.msg_key.clone(),
                                    source_key: Some(up.source_key.clone()),
                                    room_id: up.room_id.clone(),
                                    sender: String::new(),
                                    server_id: None,
                                    msg_type: 49,
                                    sub_type: 6,
                                    sent_ts: 0,
                                    sort_seq: 0,
                                    outgoing: false,
                                    recalled: false,
                                    text: String::new(),
                                    reply_to_key: None,
                                    forwarded_json: None,
                                    recall_target_server_id: None,
                                    raw_json: "{}".into(),
                                    attachments: vec![AttachmentInput {
                                        slot: up.slot.clone(),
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
                                    }],
                                }));
                                resolved = true;
                            }
                        }
                    }
                }
            }
            if !resolved {
                keep.push(up);
            }
            continue;
        }

        // Merge any newly discovered hardlink paths into `up.candidate_paths` for future fast-path probes.
        let md5_key = up.media_md5.to_ascii_lowercase();
        if let Some(hl_paths) = hardlinks.get(&md5_key) {
            for p in hl_paths {
                if !up.candidate_paths.contains(p) {
                    up.candidate_paths.push(p.clone());
                }
            }
        }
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

        let cur_rank = media_quality_rank(&up.current_quality);
        let avail_rank = best_available_quality_for_role(&candidates, &up.role);
        if avail_rank <= cur_rank {
            // Nothing newer on disk yet -> skip decoding completely.
            keep.push(up);
            continue;
        }
        let mut local_hl: HashMap<String, Vec<PathBuf>> = HashMap::new();
        local_hl.insert(md5_key, candidates);
        let (att, still_pending) = resolve_media_attachment(
            &up.media_md5,
            &up.role,
            &local_hl,
            v2_key,
            xor_tail,
            &mut out.staged_blobs,
        );
        if media_quality_rank(&att.quality) > cur_rank {
            up.current_quality = att.quality.clone();
            out.records.push(IngestRecord::Message(MessageInput {
                msg_key: up.msg_key.clone(),
                source_key: Some(up.source_key.clone()),
                room_id: up.room_id.clone(),
                sender: String::new(),
                server_id: None,
                msg_type: if up.role == "image" { 3 } else { 43 },
                sub_type: 0,
                sent_ts: 0,
                sort_seq: 0,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![att],
            }));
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
            let sha = objects::sha256_bytes(&bytes);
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
    let candidates = hardlinks.get(&md5.to_ascii_lowercase());
    let mut best_orig: Option<PathBuf> = None;
    let mut best_thumb: Option<PathBuf> = None;

    if let Some(paths) = candidates {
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
        let sha = objects::sha256_bytes(&bytes);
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

pub(crate) fn decode_content_bytes(b: &[u8], is_zstd: bool) -> Result<String> {
    if is_zstd || b.starts_with(&ZSTD_MAGIC) {
        let dec = zstd::stream::decode_all(b)?;
        Ok(String::from_utf8_lossy(&dec).into_owned())
    } else {
        Ok(String::from_utf8_lossy(b).into_owned())
    }
}

#[cfg(test)]
fn read_content_string(val: rusqlite::types::ValueRef<'_>, is_zstd: bool) -> Result<String> {
    match val {
        rusqlite::types::ValueRef::Null => Ok(String::new()),
        rusqlite::types::ValueRef::Text(b) => Ok(String::from_utf8_lossy(b).into_owned()),
        rusqlite::types::ValueRef::Blob(b) => decode_content_bytes(b, is_zstd),
        _ => Ok(String::new()),
    }
}

pub(crate) fn is_chatroom(room_id: &str) -> bool {
    room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom")
}

pub(crate) fn split_group_sender(room_id: &str, content: &str, status: i64) -> (String, String) {
    if is_chatroom(room_id) && status != 2 {
        if let Some(idx) = content.find(":\n") {
            let candidate = &content[..idx];
            if !candidate.is_empty() && candidate.len() <= 64 && !candidate.contains(' ') {
                return (candidate.to_string(), content[idx + 2..].to_string());
            }
        }
    }
    (room_id.to_string(), content.to_string())
}

/// Minimal protobuf parser for `RoomDataProto` (`repeated tag 1 { tag 1: user_name, tag 2: display_name }`).
fn parse_room_data_proto(buf: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (field, wire) in proto_fields(buf) {
        if field == 1 {
            if let ProtoVal::Bytes(sub) = wire {
                let mut user = String::new();
                let mut disp = String::new();
                for (sf, sw) in proto_fields(sub) {
                    if let ProtoVal::Bytes(b) = sw {
                        if sf == 1 {
                            user = String::from_utf8_lossy(b).into_owned();
                        } else if sf == 2 {
                            disp = String::from_utf8_lossy(b).into_owned();
                        }
                    }
                }
                if !user.is_empty() {
                    out.push((user, disp));
                }
            }
        }
    }
    out
}

/// Extract 32-char lowercase media MD5 from `packed_info_data` protobuf (`image`: 3->4, `video`: 4->8)
/// or embedded `\x12\x22\x0a\x20` + 32-hex ASCII marker.
pub(crate) fn extract_media_md5_from_packed(buf: &[u8], msg_type: i64) -> Option<String> {
    let (outer_tag, inner_tag) = if msg_type == 3 { (3, 4) } else { (4, 8) };
    for (f, w) in proto_fields(buf) {
        if f == outer_tag {
            if let ProtoVal::Bytes(sub) = w {
                for (sf, sw) in proto_fields(sub) {
                    if sf == inner_tag {
                        if let ProtoVal::Bytes(b) = sw {
                            if b.len() == 32 && b.iter().all(|c| c.is_ascii_hexdigit()) {
                                return Some(String::from_utf8_lossy(b).to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
    }
    const MARKER: &[u8; 4] = b"\x12\x22\x0a\x20";
    if let Some(pos) = buf.windows(4).position(|w| w == MARKER) {
        let start = pos + 4;
        if buf.len() >= start + 32 {
            let cand = &buf[start..start + 32];
            if cand.iter().all(|c| c.is_ascii_hexdigit()) {
                return Some(String::from_utf8_lossy(cand).to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract `md5="..."` or `newmd5="..."` 32-hex attribute from WeChat image/video XML
/// (tolerating optional whitespace around `=`, as in `<videomsg md5 = "..." />`).
pub(crate) fn extract_xml_attr_md5(xml: &str) -> Option<String> {
    for attr in ["md5", "newmd5", "rawmd5"] {
        if let Some(val) = crate::wechat::rich::extract_xml_attr(xml, attr) {
            if val.len() == 32 && val.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(val.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract `<appmsg><title>...</title>` for file attachments (`sub_type = 6`).
pub(crate) fn extract_appmsg_title(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                stack.push(String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase());
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if stack.ends_with(&["appmsg".into(), "title".into()]) {
                    if let Ok(t) = e.unescape() {
                        let s = t.trim();
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

enum ProtoVal<'a> {
    Varint,
    Bytes(&'a [u8]),
    Fixed,
}

fn proto_fields(mut buf: &[u8]) -> Vec<(u32, ProtoVal<'_>)> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let Some((tag, rest)) = read_varint(buf) else {
            break;
        };
        buf = rest;
        let field = (tag >> 3) as u32;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                let Some((_, r)) = read_varint(buf) else {
                    break;
                };
                buf = r;
                out.push((field, ProtoVal::Varint));
            }
            1 => {
                if buf.len() < 8 {
                    break;
                }
                buf = &buf[8..];
                out.push((field, ProtoVal::Fixed));
            }
            2 => {
                let Some((len, r)) = read_varint(buf) else {
                    break;
                };
                let len = len as usize;
                if r.len() < len {
                    break;
                }
                out.push((field, ProtoVal::Bytes(&r[..len])));
                buf = &r[len..];
            }
            5 => {
                if buf.len() < 4 {
                    break;
                }
                buf = &buf[4..];
                out.push((field, ProtoVal::Fixed));
            }
            _ => break,
        }
    }
    out
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        val |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some((val, &buf[i + 1..]));
        }
        shift += 7;
    }
    None
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn column_exists(conn: &Connection, table: &str, col: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if r.get::<_, String>(1)? == col {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn resolve_room_id(table_name: &str, map: &HashMap<String, String>) -> String {
    let md5 = table_name
        .strip_prefix("Msg_")
        .unwrap_or(table_name)
        .to_ascii_lowercase();
    map.get(&md5)
        .cloned()
        .unwrap_or_else(|| format!("unknown:{md5}"))
}

pub fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_real_sender_and_outgoing_from_name2id() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (10, 'wxid_me', 0);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (394, 'friend_a', 1);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (500, 'member_b', 0);
             CREATE TABLE Msg_dm(
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO Msg_dm VALUES (1, 10, 1001, 1, 1700000001, 'self status 3', NULL, 3, 0, 10);
             INSERT INTO Msg_dm VALUES (2, 11, 1002, 1, 1700000002, 'friend status 3', NULL, 3, 0, 394);
             INSERT INTO Msg_dm VALUES (3, 12, 1003, 1, 1700000003, 'self status 2', NULL, 2, 0, 10);
             CREATE TABLE Msg_grp(
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO Msg_grp VALUES (1, 20, 2001, 1, 1700000010, 'member_b:\nhello group', NULL, 3, 0, 500);
             INSERT INTO Msg_grp VALUES (2, 21, 2002, 1, 1700000011, 'note:\nmy own msg', NULL, 3, 0, 10);",
        )?;

        let mut md5_to_room = HashMap::new();
        let id_to_name = populate_name2id(&conn, &mut md5_to_room);
        let raw_key = [0u8; 32];
        let mut kc = DerivedKeyCache::default();
        let mut empty_voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
        let empty_hl = HashMap::new();
        let empty_files = HashMap::new();
        let empty_thumbs = HashMap::new();
        let empty_emos = HashMap::new();
        let mut pending = Vec::new();
        let mut out = ExtractOutput {
            records: Vec::new(),
            staged_blobs: HashMap::new(),
            shards_scanned: 0,
            shards_skipped: 0,
        };

        extract_msg_table(
            &conn,
            "message_0.db",
            "Msg_dm",
            "friend_a",
            "wxid_me",
            &id_to_name,
            false,
            "b1",
            &TableCursor::default(),
            Some(0),
            1_800_000_000,
            1_800_000_000_000,
            &mut empty_voices,
            &empty_hl,
            &empty_files,
            &empty_thumbs,
            &empty_emos,
            None,
            None,
            &mut pending,
            &mut out,
        )?;
        extract_msg_table(
            &conn,
            "message_0.db",
            "Msg_grp",
            "123@chatroom",
            "wxid_me",
            &id_to_name,
            false,
            "b1",
            &TableCursor::default(),
            Some(0),
            1_800_000_000,
            1_800_000_000_000,
            &mut empty_voices,
            &empty_hl,
            &empty_files,
            &empty_thumbs,
            &empty_emos,
            None,
            None,
            &mut pending,
            &mut out,
        )?;

        let msgs: Vec<&MessageInput> = out
            .records
            .iter()
            .filter_map(|r| match r {
                IngestRecord::Message(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(msgs.len(), 5);
        // DM: self status=3 -> sender=wxid_me, outgoing=true
        assert_eq!(msgs[0].sender, "wxid_me");
        assert!(msgs[0].outgoing);
        // DM: friend status=3 -> sender=friend_a, outgoing=false
        assert_eq!(msgs[1].sender, "friend_a");
        assert!(!msgs[1].outgoing);
        // DM: self status=2 -> sender=wxid_me, outgoing=true
        assert_eq!(msgs[2].sender, "wxid_me");
        assert!(msgs[2].outgoing);
        // Group: member_b prefix stripped, outgoing=false
        assert_eq!(msgs[3].sender, "member_b");
        assert!(!msgs[3].outgoing);
        assert_eq!(msgs[3].text, "hello group");
        // Group: self message preserves user's own `note:\n` text, outgoing=true
        assert_eq!(msgs[4].sender, "wxid_me");
        assert!(msgs[4].outgoing);
        assert_eq!(msgs[4].text, "note:\nmy own msg");
        Ok(())
    }

    #[test]
    fn macos_forwarded_record_media_stages_rec_images_and_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let rec_dir = tmp
            .path()
            .join("msg/attach/aabbccdd00112233445566778899aabb/2026-12/Rec/42");
        fs::create_dir_all(&rec_dir)?;

        // Valid minimal PNG bytes (decode_dat passes through raw PNG directly)
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 125, 79, 255]));
        let mut png_bytes = Vec::new();
        img.write_to(
            &mut std::io::Cursor::new(&mut png_bytes),
            image::ImageFormat::Png,
        )?;
        let img2 = image::RgbaImage::from_pixel(2, 2, image::Rgba([180, 68, 43, 255]));
        let mut png2_bytes = Vec::new();
        img2.write_to(
            &mut std::io::Cursor::new(&mut png2_bytes),
            image::ImageFormat::Png,
        )?;

        fs::write(rec_dir.join("rec_img_1.dat"), &png_bytes)?;
        fs::write(rec_dir.join("rec_img_1_t.dat"), &png_bytes)?;
        fs::write(
            rec_dir.join("0123456789abcdef0123456789abcdef.dat"),
            &png2_bytes,
        )?;
        fs::write(rec_dir.join("会议纪要.pdf"), b"%PDF-1.4\n% demo\n")?;

        let mut by_md5 = HashMap::new();
        let mut files_by_name = HashMap::new();
        let mut msg_thumbs = HashMap::new();
        index_msg_media_dirs(tmp.path(), &mut by_md5, &mut files_by_name, &mut msg_thumbs);

        let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><recorditem><![CDATA[
            <recordinfo><datalist>
                <dataitem datatype="2" dataid="rec_img_1">
                    <sourcename>林知夏</sourcename>
                </dataitem>
                <dataitem datatype="8" dataid="rec_file_1">
                    <sourcename>王可</sourcename>
                    <datatitle>会议纪要.pdf</datatitle>
                </dataitem>
                <dataitem datatype="17" dataid="rec_nested_1">
                    <sourcename>陈一舟</sourcename>
                    <recordxml><recordinfo><datalist>
                        <dataitem datatype="2" dataid="rec_inner_img">
                            <sourcename>周屿</sourcename>
                            <fullmd5>0123456789abcdef0123456789abcdef</fullmd5>
                        </dataitem>
                    </datalist></recordinfo></recordxml>
                </dataitem>
            </datalist></recordinfo>
        ]]></recorditem></appmsg></msg>"#;

        let mut staged = HashMap::new();
        let mut atts = Vec::new();
        stage_macos_forwarded_media(
            xml,
            &by_md5,
            &files_by_name,
            None,
            None,
            &mut staged,
            &mut atts,
        );

        assert_eq!(atts.len(), 3);
        assert_eq!(atts[0].slot, "fwd_0");
        assert_eq!(atts[0].role, "image");
        assert_eq!(atts[0].filename.as_deref(), Some("rec_img_1"));
        assert!(atts[0].blob_sha256.is_some());
        assert!(atts[0].thumb_sha256.is_some());

        assert_eq!(atts[1].slot, "fwd_1");
        assert_eq!(atts[1].role, "file");
        assert_eq!(atts[1].filename.as_deref(), Some("rec_file_1"));
        assert_eq!(atts[1].mime.as_deref(), Some("application/pdf"));

        assert_eq!(atts[2].slot, "fwd_2");
        assert_eq!(atts[2].role, "image");
        assert_eq!(atts[2].filename.as_deref(), Some("rec_inner_img"));
        assert!(staged.len() >= 3);
        Ok(())
    }

    #[test]
    fn extract_distinguishes_in_place_and_independent_recalls() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE Name2Id(user_name TEXT PRIMARY KEY, is_session INTEGER);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (1, 'wxid_me', 0);
             INSERT INTO Name2Id(rowid, user_name, is_session) VALUES (2, 'friend_a', 1);
             CREATE TABLE Msg_dm(
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO Msg_dm VALUES (
               1, 10, 5001, 10002, 1700000001,
               '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>5001</newmsgid><replacemsg><![CDATA[\"张三\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>',
               NULL, 3, 0, 2
             );
             INSERT INTO Msg_dm VALUES (
               2, 11, 5002, 10002, 1700000002,
               '<sysmsg type=\"revokemsg\"><revokemsg><newmsgid>5000</newmsgid><replacemsg><![CDATA[\"张三\" 撤回了一条消息]]></replacemsg></revokemsg></sysmsg>',
               NULL, 3, 0, 2
             );",
        )?;

        let mut md5_to_room = HashMap::new();
        let id_to_name = populate_name2id(&conn, &mut md5_to_room);
        let raw_key = [0u8; 32];
        let mut kc = DerivedKeyCache::default();
        let mut empty_voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
        let empty_hl = HashMap::new();
        let empty_files = HashMap::new();
        let empty_thumbs = HashMap::new();
        let empty_emos = HashMap::new();
        let mut pending = Vec::new();
        let mut out = ExtractOutput {
            records: Vec::new(),
            staged_blobs: HashMap::new(),
            shards_scanned: 0,
            shards_skipped: 0,
        };

        extract_msg_table(
            &conn,
            "message_0.db",
            "Msg_dm",
            "friend_a",
            "wxid_me",
            &id_to_name,
            false,
            "b1",
            &TableCursor::default(),
            Some(0),
            1_800_000_000,
            1_800_000_000_000,
            &mut empty_voices,
            &empty_hl,
            &empty_files,
            &empty_thumbs,
            &empty_emos,
            None,
            None,
            &mut pending,
            &mut out,
        )?;

        let msgs: Vec<&MessageInput> = out
            .records
            .iter()
            .filter_map(|r| match r {
                IngestRecord::Message(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(msgs.len(), 2);
        // Row 1: in-place recall (newmsgid == server_id) -> recalled = true
        assert!(msgs[0].recalled);
        assert_eq!(msgs[0].recall_target_server_id, Some(5001));
        // Row 2: independent recall notice (newmsgid != server_id) -> notice itself not recalled
        assert!(!msgs[1].recalled);
        assert_eq!(msgs[1].recall_target_server_id, Some(5000));
        Ok(())
    }

    #[test]
    fn upsert_pending_upgrade_deduplicates_and_keeps_earliest_expiry() {
        let mut pending = Vec::new();
        let mk = |q: &str, exp: i64, msg_key: &str| PendingUpgrade {
            msg_key: msg_key.into(),
            source_key: "b1:message_0.db:room1:7".into(),
            room_id: "room1".into(),
            slot: "main".into(),
            role: "image".into(),
            media_md5: "aabbcc".into(),
            current_quality: q.into(),
            expires_ms: exp,
            server_id: None,
            filename: None,
            create_time: None,
            candidate_paths: Vec::new(),
        };
        upsert_pending_upgrade(&mut pending, mk("none", 1_000_000, "loc:b1:message_0.db:room1:7"));
        upsert_pending_upgrade(&mut pending, mk("none", 2_000_000, "srv:room1:99"));
        upsert_pending_upgrade(&mut pending, mk("thumb", 3_000_000, "srv:room1:99"));
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].msg_key, "srv:room1:99");
        assert_eq!(pending[0].current_quality, "thumb");
        assert_eq!(
            pending[0].expires_ms, 1_000_000,
            "expiry must not extend on repeated rescans"
        );
    }

    #[test]
    fn incremental_cursor_captures_out_of_order_history_and_holds_on_deferred_rows() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE Msg_dm(
               local_id INTEGER PRIMARY KEY, sort_seq INTEGER, server_id INTEGER,
               local_type INTEGER, create_time INTEGER, message_content TEXT,
               packed_info_data BLOB, status INTEGER, WCDB_CT_message_content INTEGER,
               real_sender_id INTEGER
             );
             INSERT INTO Msg_dm VALUES (1, 1000, 1001, 1, 1700000001, 'initial', NULL, 3, 0, NULL);
             -- Out-of-order backfilled history row: older sort_seq & create_time, higher local_id!
             INSERT INTO Msg_dm VALUES (2, 500, 1002, 1, 1690000000, 'migrated history', NULL, 3, 0, NULL);",
        )?;
        let raw_key = [0u8; 32];
        let mut kc = DerivedKeyCache::default();
        let mut voices = LazyVoiceStore::from_map(HashMap::new(), &raw_key, &mut kc);
        let id_to_name = HashMap::new();
        let empty_hl = HashMap::new();
        let empty_files = HashMap::new();
        let empty_thumbs = HashMap::new();
        let empty_emos = HashMap::new();
        let mut pending = Vec::new();
        let mut out = ExtractOutput {
            records: Vec::new(),
            staged_blobs: HashMap::new(),
            shards_scanned: 0,
            shards_skipped: 0,
        };

        let cur0 = TableCursor {
            last_sort_seq: 1000,
            last_local_id: 1,
            max_local_id: 1,
        };
        let (cur1, deferred1) = extract_msg_table(
            &conn,
            "message_0.db",
            "Msg_dm",
            "friend_a",
            "wxid_me",
            &id_to_name,
            false,
            "b1",
            &cur0,
            None,
            1_800_000_000,
            1_800_000_000_000,
            &mut voices,
            &empty_hl,
            &empty_files,
            &empty_thumbs,
            &empty_emos,
            None,
            None,
            &mut pending,
            &mut out,
        )?;
        assert!(!deferred1);
        assert_eq!(cur1.max_local_id, 2);
        assert_eq!(out.records.len(), 1, "must capture out-of-order local_id=2");

        // Now insert a brand-new server_id=0 row (<60s old) + a subsequent server_id>0 row:
        // cursor must NOT advance past the deferred row and had_deferred must be true.
        conn.execute(
            "INSERT INTO Msg_dm VALUES (3, 1001, 0, 1, 1799999990, 'pending send', NULL, 2, 0, NULL)",
            [],
        )?;
        conn.execute(
            "INSERT INTO Msg_dm VALUES (4, 1002, 1004, 1, 1799999995, 'after pending', NULL, 3, 0, NULL)",
            [],
        )?;
        out.records.clear();
        let (cur2, deferred2) = extract_msg_table(
            &conn,
            "message_0.db",
            "Msg_dm",
            "friend_a",
            "wxid_me",
            &id_to_name,
            false,
            "b1",
            &cur1,
            None,
            1_800_000_000,
            1_800_000_000_000,
            &mut voices,
            &empty_hl,
            &empty_files,
            &empty_thumbs,
            &empty_emos,
            None,
            None,
            &mut pending,
            &mut out,
        )?;
        assert!(deferred2);
        assert_eq!(cur2, cur1, "cursor must not advance past deferred server_id=0 row");
        Ok(())
    }

    #[test]
    fn mp4_completeness_rejects_truncated_download_and_accepts_valid_boxes() {
        // Complete minimal MP4: 16B ftyp + 16B moov + 12B mdat = 44B
        let mut valid = Vec::new();
        valid.extend_from_slice(&16u32.to_be_bytes());
        valid.extend_from_slice(b"ftypisom\0\0\0\0");
        valid.extend_from_slice(&16u32.to_be_bytes());
        valid.extend_from_slice(b"moov\0\0\0\0\0\0\0\0");
        valid.extend_from_slice(&12u32.to_be_bytes());
        valid.extend_from_slice(b"mdat1234");
        assert!(is_complete_mp4(&valid));

        // Truncated MP4: mdat claims 5000 bytes but only 4 bytes are on disk
        let mut truncated = valid[..32].to_vec();
        truncated.extend_from_slice(&5000u32.to_be_bytes());
        truncated.extend_from_slice(b"mdat1234");
        assert!(!is_complete_mp4(&truncated));

        // Missing moov/moof (typical progressive download before tail moov arrives)
        let mut no_moov = Vec::new();
        no_moov.extend_from_slice(&16u32.to_be_bytes());
        no_moov.extend_from_slice(b"ftypisom\0\0\0\0");
        no_moov.extend_from_slice(&12u32.to_be_bytes());
        no_moov.extend_from_slice(b"mdat1234");
        assert!(!is_complete_mp4(&no_moov));
    }

    #[test]
    fn extract_sessions_ignores_sort_timestamp_and_emits_only_hidden_or_draft() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE SessionTable (
                username TEXT,
                sort_timestamp INTEGER,
                last_timestamp INTEGER,
                is_hidden INTEGER,
                draft TEXT
            );
            INSERT INTO SessionTable VALUES ('wxid_sort_gt_last', 1797435222, 1797434727, 0, '');
            INSERT INTO SessionTable VALUES ('wxid_draft', 1797435000, 1797435000, 0, 'unsent');
            INSERT INTO SessionTable VALUES ('wxid_hidden', 1797434000, 1797434000, 1, NULL);",
        )?;
        let mut md5_to_room = HashMap::new();
        let mut records = Vec::new();
        extract_sessions(&conn, &mut md5_to_room, &mut records)?;

        assert_eq!(
            md5_to_room.get(&md5_hex("wxid_sort_gt_last")).map(String::as_str),
            Some("wxid_sort_gt_last")
        );
        assert_eq!(records.len(), 2);
        let rooms: Vec<&str> = records
            .iter()
            .filter_map(|r| match r {
                IngestRecord::SessionMeta(sm) => Some(sm.room_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(rooms, vec!["wxid_draft", "wxid_hidden"]);
        Ok(())
    }
}
