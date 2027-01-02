//! Message table (`Msg_*` / `BizMsg_*`) schema verification, cursor scanning, and row normalization.

use std::{
    collections::{HashMap, HashSet},
    fs,
};

use anyhow::{bail, Result};
use rusqlite::{Connection, OptionalExtension};

use wx_protocol::{sha256_bytes, AttachmentInput, IngestRecord};

use crate::wechat::{
    media::decode_dat,
    normalize::{
        best_available_quality_for_role, column_exists, decode_content_bytes,
        extract_media_md5_from_packed, extract_xml_attr_md5, find_chat_file_targeted, md5_hex,
        normalize_wechat_message, path_stays_within_root, resolve_existing_file_within_root,
        table_exists, targeted_media_candidates, NormalizeMessageInput, RawMsgRow, SenderHint,
    },
    PendingUpgrade, TableCursor,
};

use super::{
    media_upgrades::{
        append_unique_paths, find_msg_thumb_targeted, lookup_chat_file,
        resolve_media_attachment_paths, stage_macos_forwarded_media, try_stage_chat_file,
        upsert_pending_upgrade,
    },
    ExtractOutput, LazyMediaIndex, LazyVoiceStore, UPGRADE_WINDOW_MS,
};

const HOT_LOOKBACK_SECS: i64 = 14_400;
const DEFER_NO_SERVER_ID_SECS: i64 = 60;

pub(super) fn verify_msg_table_schema(conn: &Connection, table: &str) -> Result<()> {
    let mut existing = HashSet::new();
    let mut stmt = conn.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        existing.insert(r.get::<_, String>(1)?.to_ascii_lowercase());
    }
    for required in [
        "local_id",
        "sort_seq",
        "server_id",
        "local_type",
        "create_time",
        "message_content",
    ] {
        if !existing.contains(required) {
            bail!(
                "WeChat schema changed: table {table} missing required column {required:?} (aborting without advancing cursor)"
            );
        }
    }
    Ok(())
}

pub(super) fn populate_name2id(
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

fn read_sql_msg_row(r: &rusqlite::Row<'_>) -> Result<RawMsgRow> {
    let wcdb_ct: i64 = r.get::<_, Option<i64>>(8)?.unwrap_or(0);
    Ok(RawMsgRow {
        local_id: r.get(0)?,
        sort_seq: r.get(1)?,
        server_id: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
        local_type: r.get(3)?,
        create_time: r.get(4)?,
        content_raw: read_content_string(r.get_ref(5)?, wcdb_ct == 4)?,
        packed_info: r.get(6).ok().flatten(),
        status: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        real_sender_id: r.get(9).ok().flatten(),
    })
}

/// Read incremental `RawMsgRow`s from one `Msg_*` table using strictly SQLite queries (no media I/O)
/// so the caller can close the read-only VFS connection before decoding attachments on disk.
pub(super) fn read_msg_table_rows(
    conn: &Connection,
    table: &str,
    cursor: &TableCursor,
    since_ts: Option<i64>,
    now_secs: i64,
) -> Result<(i64, Vec<RawMsgRow>)> {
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

    let lookback_ts = now_secs - HOT_LOOKBACK_SECS;
    let mut effective_max_local_id = cursor.max_local_id;
    let mut raw_rows = Vec::new();

    if let Some(since) = since_ts {
        let sql = format!(
            "SELECT local_id, sort_seq, server_id, local_type, create_time, message_content,
                    {packed_col}, {status_col}, {ct_col}, {real_sender_col}
             FROM \"{table}\"
             WHERE create_time >= ?1
             ORDER BY sort_seq ASC, local_id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([since])?;
        while let Some(r) = rows.next()? {
            raw_rows.push(read_sql_msg_row(r)?);
        }
    } else if cursor.max_local_id == 0 && cursor.last_sort_seq == 0 {
        let sql = format!(
            "SELECT local_id, sort_seq, server_id, local_type, create_time, message_content,
                    {packed_col}, {status_col}, {ct_col}, {real_sender_col}
             FROM \"{table}\"
             ORDER BY sort_seq ASC, local_id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            raw_rows.push(read_sql_msg_row(r)?);
        }
    } else {
        // Fast O(log N) rightmost-leaf probe: skip dormant rooms in 1–3 page decrypts (~12 KiB)!
        let tail: Option<(Option<i64>, Option<i64>)> = conn
            .query_row(
                &format!(
                    "SELECT MAX(local_id), MAX(create_time)
                     FROM (SELECT local_id, create_time FROM \"{table}\" ORDER BY local_id DESC LIMIT 64)"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((Some(max_rowid_in_tbl), max_tail_ts_opt)) = tail else {
            return Ok((cursor.max_local_id, Vec::new()));
        };
        if effective_max_local_id == 0 && cursor.last_sort_seq > 0 {
            effective_max_local_id = max_rowid_in_tbl;
        }
        let max_tail_ts = max_tail_ts_opt.unwrap_or(0);
        if max_rowid_in_tbl <= effective_max_local_id && max_tail_ts < lookback_ts {
            return Ok((effective_max_local_id, Vec::new()));
        }

        // Active room: exponentially widen backward window with O(log N) `WHERE local_id > ?`
        // B-tree seeks instead of running an unindexed full-table scan.
        let mut window: i64 = 256;
        let min_probe = loop {
            let probe = effective_max_local_id.saturating_sub(window);
            if probe <= 0 {
                break 0;
            }
            let earliest_ts: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT create_time FROM \"{table}\" WHERE local_id > ?1 ORDER BY local_id ASC LIMIT 1"
                    ),
                    [probe],
                    |r| r.get(0),
                )
                .optional()?;
            if earliest_ts.unwrap_or(0) < lookback_ts {
                break probe;
            }
            window = window.saturating_mul(4);
        };

        let sql = format!(
            "SELECT local_id, sort_seq, server_id, local_type, create_time, message_content,
                    {packed_col}, {status_col}, {ct_col}, {real_sender_col}
             FROM \"{table}\"
             WHERE local_id > ?1"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([min_probe])?;
        while let Some(r) = rows.next()? {
            let row = read_sql_msg_row(r)?;
            let keep = row.sort_seq > cursor.last_sort_seq
                || (row.sort_seq == cursor.last_sort_seq && row.local_id > cursor.last_local_id)
                || row.local_id > effective_max_local_id
                || row.create_time >= lookback_ts;
            if keep {
                raw_rows.push(row);
            }
        }
        raw_rows.sort_by_key(|r| (r.sort_seq, r.local_id));
    }

    Ok((effective_max_local_id, raw_rows))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn extract_msg_table(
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
    media_index: &mut LazyMediaIndex<'_>,
    emoticon_captions: &HashMap<String, String>,
    v2_key: Option<[u8; 16]>,
    pending_upgrades: &mut Vec<PendingUpgrade>,
    out: &mut ExtractOutput,
) -> Result<(TableCursor, bool)> {
    let (effective_max_local_id, raw_rows) =
        read_msg_table_rows(conn, table, cursor, since_ts, now_secs)?;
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
        media_index,
        emoticon_captions,
        v2_key,
        pending_upgrades,
        out,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn process_msg_rows(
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
    media_index: &mut LazyMediaIndex<'_>,
    emoticon_captions: &HashMap<String, String>,
    v2_key: Option<[u8; 16]>,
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
        .filter(|r| r.msg_type() == 34 && r.server_id > 0)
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
        let create_time = raw.create_time;

        // Defer brand-new messages without server_id (< 60s old) by one tick so they arrive with
        // server_id. Never advance the cursor or shard_stamp past a deferred row!
        if server_id <= 0 && (now_secs - create_time).abs() < DEFER_NO_SERVER_ID_SECS {
            had_deferred = true;
            continue;
        }

        let msg_type = raw.msg_type();
        let sub_type = raw.sub_type();
        let real_sender_name = raw
            .real_sender_id
            .and_then(|id| id_to_name.get(&id))
            .map(String::as_str);
        let source_key = format!("{source_batch}:{shard_name}:{room_id}:{local_id}");

        let normalized = normalize_wechat_message(
            NormalizeMessageInput {
                room_id,
                self_wxid,
                source_key,
                local_id,
                server_id,
                sort_seq,
                create_time,
                msg_type,
                sub_type,
                is_biz,
                content_raw: &raw.content_raw,
                sender_hint: SenderHint::MacOs {
                    status: raw.status,
                    real_sender_name,
                },
                emoticon_captions,
                raw_source_tag: None,
            },
            |ctx, attachments| {
                // Voice attachment from media_*.db (loaded lazily; late arrivals tracked in pending_upgrades).
                if msg_type == 34 {
                    if let Some(silk) = voices.get(server_id)? {
                        let sha = sha256_bytes(silk);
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
                    } else if server_id > 0 && (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000)
                    {
                        upsert_pending_upgrade(
                            pending_upgrades,
                            PendingUpgrade {
                                msg_key: ctx.msg_key.to_string(),
                                source_key: ctx.source_key.to_string(),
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

                // Image / video media via packed_info_data MD5 or XML md5="..." -> targeted O(1)
                // lookup first, lazily falling back to hardlink.db and media dir index only on miss,
                // then falling back to `cache/*/Message/<room_md5>/Thumb/<local_id>_*_thumb.jpg`.
                if matches!(msg_type, 3 | 43) {
                    let role = if msg_type == 3 { "image" } else { "video" };
                    let room_md5 = table
                        .strip_prefix("Msg_")
                        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                        .map(|s| s.to_ascii_lowercase())
                        .unwrap_or_else(|| md5_hex(room_id));
                    let media_md5 = raw
                        .packed_info
                        .as_deref()
                        .and_then(|b| extract_media_md5_from_packed(b, msg_type))
                        .or_else(|| extract_xml_attr_md5(ctx.body_raw));
                    let mut resolved_att: Option<AttachmentInput> = None;
                    if let Some(md5) = media_md5 {
                        let md5_lower = md5.to_ascii_lowercase();
                        let mut candidates = targeted_media_candidates(
                            media_index.wechat_dir,
                            &room_md5,
                            create_time,
                            now_secs,
                            role,
                            &md5,
                            &[],
                        );
                        let mut resolved_pair: Option<(AttachmentInput, bool)> = None;
                        if best_available_quality_for_role(&candidates, role) >= 2 {
                            let xor = media_index.xor_tail();
                            let pair = resolve_media_attachment_paths(
                                role,
                                &candidates,
                                v2_key,
                                xor,
                                &mut out.staged_blobs,
                            );
                            if !pair.1 {
                                resolved_pair = Some(pair);
                            }
                        }
                        if resolved_pair.is_none() {
                            media_index.ensure_hardlinks(voices.key_cache)?;
                            if let Some(hl_paths) = media_index.hardlink_map.get(&md5_lower) {
                                let safe_hl: Vec<_> = hl_paths
                                    .iter()
                                    .filter(|p| path_stays_within_root(media_index.wechat_dir, p))
                                    .cloned()
                                    .collect();
                                append_unique_paths(&mut candidates, &safe_hl);
                            }
                            if best_available_quality_for_role(&candidates, role) >= 2 {
                                let xor = media_index.xor_tail();
                                let pair = resolve_media_attachment_paths(
                                    role,
                                    &candidates,
                                    v2_key,
                                    xor,
                                    &mut out.staged_blobs,
                                );
                                if !pair.1 {
                                    resolved_pair = Some(pair);
                                }
                            }
                        }
                        if resolved_pair.is_none() {
                            media_index.ensure_dirs_indexed();
                            if let Some(idx_paths) = media_index.hardlink_map.get(&md5_lower) {
                                let safe_idx: Vec<_> = idx_paths
                                    .iter()
                                    .filter(|p| path_stays_within_root(media_index.wechat_dir, p))
                                    .cloned()
                                    .collect();
                                append_unique_paths(&mut candidates, &safe_idx);
                            }
                            let xor = if best_available_quality_for_role(&candidates, role) > 0 {
                                media_index.xor_tail()
                            } else {
                                None
                            };
                            resolved_pair = Some(resolve_media_attachment_paths(
                                role,
                                &candidates,
                                v2_key,
                                xor,
                                &mut out.staged_blobs,
                            ));
                        }
                        let (att, track_upgrade) = resolved_pair.expect("resolved_pair populated");
                        if track_upgrade && (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000) {
                            let candidate_paths = media_index
                                .hardlink_map
                                .get(&md5_lower)
                                .map(|paths| {
                                    paths
                                        .iter()
                                        .filter(|p| {
                                            path_stays_within_root(media_index.wechat_dir, p)
                                        })
                                        .cloned()
                                        .collect()
                                })
                                .unwrap_or_default();
                            upsert_pending_upgrade(
                                pending_upgrades,
                                PendingUpgrade {
                                    msg_key: ctx.msg_key.to_string(),
                                    source_key: ctx.source_key.to_string(),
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
                    let needs_thumb = resolved_att
                        .as_ref()
                        .map(|a| a.blob_sha256.is_none())
                        .unwrap_or(true);
                    if needs_thumb {
                        let thumb_path = find_msg_thumb_targeted(
                            media_index.wechat_dir,
                            &room_md5,
                            local_id,
                            create_time,
                            now_secs,
                        )
                        .or_else(|| {
                            media_index.ensure_dirs_indexed();
                            media_index.msg_thumbs.get(&(room_md5, local_id)).cloned()
                        })
                        .and_then(|tp| {
                            resolve_existing_file_within_root(media_index.wechat_dir, &tp)
                        });
                        if let Some(tp) = thumb_path {
                            if let Ok(raw) = fs::read(&tp) {
                                if raw.len() >= 16 {
                                    let xor = media_index.xor_tail();
                                    let (bytes, mime) = decode_dat(&raw, v2_key, xor)
                                        .map(|(b, m)| (b, m.to_string()))
                                        .unwrap_or_else(|_| (raw, "image/jpeg".to_string()));
                                    let sha = sha256_bytes(&bytes);
                                    let len = bytes.len() as u64;
                                    out.staged_blobs.entry(sha.clone()).or_insert(bytes);
                                    resolved_att = Some(AttachmentInput {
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
                                    });
                                }
                            }
                        }
                    }
                    if let Some(att) = resolved_att {
                        attachments.push(att);
                    }
                }

                // Composite appmsg (type 49): file (6) and forwarded media (19).
                if msg_type == 49 {
                    if sub_type == 6 {
                        if let Some(fname) = ctx.file_title {
                            let staged = find_chat_file_targeted(
                                media_index.wechat_dir,
                                fname,
                                create_time,
                                now_secs,
                            )
                            .and_then(|fp| {
                                resolve_existing_file_within_root(media_index.wechat_dir, &fp)
                            })
                            .and_then(|fp| {
                                try_stage_chat_file(&fp, fname, "main", &mut out.staged_blobs)
                            })
                            .or_else(|| {
                                media_index.ensure_dirs_indexed();
                                lookup_chat_file(&media_index.files_by_name, fname, create_time)
                                    .and_then(|fp| {
                                        resolve_existing_file_within_root(
                                            media_index.wechat_dir,
                                            fp,
                                        )
                                    })
                                    .and_then(|fp| {
                                        try_stage_chat_file(
                                            &fp,
                                            fname,
                                            "main",
                                            &mut out.staged_blobs,
                                        )
                                    })
                            });
                            if let Some(att) = staged {
                                attachments.push(att);
                            } else if (now_secs - create_time) <= (UPGRADE_WINDOW_MS / 1000) {
                                upsert_pending_upgrade(
                                    pending_upgrades,
                                    PendingUpgrade {
                                        msg_key: ctx.msg_key.to_string(),
                                        source_key: ctx.source_key.to_string(),
                                        room_id: room_id.to_string(),
                                        slot: "main".into(),
                                        role: "file".into(),
                                        media_md5: String::new(),
                                        current_quality: "none".into(),
                                        expires_ms: now_ms + UPGRADE_WINDOW_MS,
                                        server_id: None,
                                        filename: Some(fname.to_string()),
                                        create_time: Some(create_time),
                                        candidate_paths: Vec::new(),
                                    },
                                );
                            }
                        }
                    } else if sub_type == 19
                        && !crate::wechat::rich::extract_forwarded_media_refs(ctx.body_raw)
                            .is_empty()
                    {
                        media_index.ensure_hardlinks(voices.key_cache)?;
                        media_index.ensure_dirs_indexed();
                        let wechat_root = media_index.wechat_dir;
                        for paths in media_index.hardlink_map.values_mut() {
                            paths.retain(|p| path_stays_within_root(wechat_root, p));
                        }
                        media_index
                            .files_by_name
                            .retain(|_, p| path_stays_within_root(wechat_root, p));
                        let xor = media_index.xor_tail();
                        stage_macos_forwarded_media(
                            ctx.body_raw,
                            &media_index.hardlink_map,
                            &media_index.files_by_name,
                            v2_key,
                            xor,
                            &mut out.staged_blobs,
                            attachments,
                        );
                    }
                }
                Ok(())
            },
        )?;

        out.records.push(IngestRecord::Message(normalized.message));
        out.records
            .extend(normalized.articles.into_iter().map(IngestRecord::Article));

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

fn read_content_string(val: rusqlite::types::ValueRef<'_>, is_zstd: bool) -> Result<String> {
    match val {
        rusqlite::types::ValueRef::Null => Ok(String::new()),
        rusqlite::types::ValueRef::Text(b) => Ok(String::from_utf8_lossy(b).into_owned()),
        rusqlite::types::ValueRef::Blob(b) => decode_content_bytes(b, is_zstd),
        _ => Ok(String::new()),
    }
}
