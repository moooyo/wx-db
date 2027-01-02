//! `Chat_*` message extraction, forwarded record media, Live Photo backfill, and media staging
//! for unencrypted iOS Finder backups.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
};

use anyhow::Result;
use quick_xml::{events::Event, Reader};
use rusqlite::Connection;

use wx_protocol::{AttachmentInput, IngestRecord, MessageInput};

use crate::wechat::{
    media::decode_dat,
    normalize::{
        is_chatroom, normalize_wechat_message, resolve_existing_file_within_root,
        NormalizeMessageInput, SenderHint, MAX_MEDIA_INMEM_BYTES,
    },
};

use super::{
    manifest::{
        list_ios_chat_tables, open_ios_sqlite, IosBackupIndex, IosImagePaths, IosRecordMedia,
        IosVideoPaths, ZstdDictPool, ZSTD_FRAME_MAGIC,
    },
    BlobSink, IosImportState,
};

// ---------------------------------------------------------------------------
// Message & media extraction (`message_*.sqlite` & `BrandMsg.db` -> `Chat_<md5>`)
// ---------------------------------------------------------------------------

pub(super) type FlushCallback<'a> = dyn FnMut(&mut Vec<IngestRecord>, &mut dyn BlobSink) -> Result<()> + 'a;

#[derive(Default)]
pub(super) struct TableExtractStats {
    pub(super) messages: usize,
    pub(super) zstd_ok: usize,
    pub(super) zstd_fail: usize,
    pub(super) live_videos: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn extract_ios_chat_table(
    conn: &Connection,
    table: &str,
    room_id: &str,
    room_md5: &str,
    db_is_biz: bool,
    self_wxid: &str,
    source_batch: &str,
    since_ts: Option<i64>,
    idx: &IosBackupIndex,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
    out: &mut Vec<IngestRecord>,
    batch_record_limit: usize,
    batch_byte_limit: u64,
    on_flush: &mut FlushCallback<'_>,
) -> Result<TableExtractStats> {
    let sql = if let Some(since) = since_ts {
        format!(
            "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type
             FROM \"{table}\"
             WHERE CreateTime >= {since}
             ORDER BY CreateTime ASC, MesLocalID ASC"
        )
    } else {
        format!(
            "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type
             FROM \"{table}\"
             ORDER BY CreateTime ASC, MesLocalID ASC"
        )
    };

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let empty_captions = HashMap::new();
    let is_biz = db_is_biz || room_id.starts_with("gh_") || room_id == "notifymessage";
    let mut stats = TableExtractStats::default();

    while let Some(r) = rows.next()? {
        let create_time: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
        let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
        let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
        let server_id: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
        let msg_type: i64 = r.get::<_, Option<i64>>(5)?.unwrap_or(0);

        let content_raw = match r.get_ref(3)? {
            rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
            rusqlite::types::ValueRef::Blob(b) => {
                if b.starts_with(&ZSTD_FRAME_MAGIC) {
                    match dict_pool.decompress(b) {
                        Ok(dec) => {
                            stats.zstd_ok += 1;
                            String::from_utf8_lossy(&dec).into_owned()
                        }
                        Err(_) => {
                            stats.zstd_fail += 1;
                            String::new()
                        }
                    }
                } else {
                    String::from_utf8_lossy(b).into_owned()
                }
            }
            _ => String::new(),
        };

        let sub_type = if msg_type == 49 {
            extract_appmsg_type(&content_raw).unwrap_or(0)
        } else {
            0
        };
        let source_key = format!("{source_batch}:{room_id}:{local_id}");
        let sort_seq = create_time
            .saturating_mul(1000)
            .saturating_add(local_id.rem_euclid(1000));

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
                content_raw: &content_raw,
                sender_hint: SenderHint::Ios { outgoing: des == 0 },
                emoticon_captions: &empty_captions,
                raw_source_tag: Some("ios_backup"),
            },
            |ctx, attachments| {
                if msg_type == 34 {
                    if let Some(aud_path) = idx
                        .voices
                        .get(&(room_md5.to_string(), local_id))
                        .and_then(|p| resolve_existing_file_within_root(&idx.backup_root, p))
                    {
                        if let Ok((sha, len)) = sink.stage_file_streaming(&aud_path) {
                            if len > 0 {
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
                            }
                        }
                    }
                } else if msg_type == 3 {
                    if let Some(img) = idx.images.get(&(room_md5.to_string(), local_id)) {
                        if let Some(att) = stage_ios_image(&idx.backup_root, img, sink) {
                            attachments.push(att);
                        }
                        if let Some(lv) = stage_ios_live_video(&idx.backup_root, img, sink) {
                            attachments.push(lv);
                            stats.live_videos += 1;
                        }
                    }
                } else if msg_type == 43 {
                    if let Some(vid) = idx.videos.get(&(room_md5.to_string(), local_id)) {
                        if let Some(att) = stage_ios_video(&idx.backup_root, vid, sink) {
                            attachments.push(att);
                        }
                    }
                } else if msg_type == 49 {
                    if sub_type == 6 {
                        if let Some(cands) = idx.files.get(&(room_md5.to_string(), local_id)) {
                            let chosen = ctx
                                .file_title
                                .and_then(|t| cands.iter().find(|(name, _)| name == t))
                                .or_else(|| cands.first());
                            if let Some((fname, fpath)) = chosen {
                                if let Some(safe_fpath) =
                                    resolve_existing_file_within_root(&idx.backup_root, fpath)
                                {
                                    if let Ok((sha, len)) = sink.stage_file_streaming(&safe_fpath) {
                                        attachments.push(AttachmentInput {
                                            slot: "main".into(),
                                            role: "file".into(),
                                            quality: "original".into(),
                                            blob_sha256: Some(sha),
                                            thumb_sha256: None,
                                            bytes: Some(len),
                                            mime: None,
                                            filename: Some(
                                                ctx.file_title
                                                    .map(str::to_string)
                                                    .unwrap_or_else(|| fname.clone()),
                                            ),
                                            duration_ms: None,
                                            width: None,
                                            height: None,
                                        });
                                    }
                                }
                            }
                        }
                    } else if sub_type == 19 {
                        // Stage nested forwarded media from `OpenData/<room_md5>/<local_id>/*.record_*`.
                        if let Some(rmedia) =
                            idx.record_media.get(&(room_md5.to_string(), local_id))
                        {
                            stage_ios_record_media(&idx.backup_root, rmedia, sink, attachments);
                        }
                    }
                }
                Ok(())
            },
        )?;

        if let Some(target) = normalized.message.recall_target_server_id {
            out.push(IngestRecord::Recall {
                room_id: room_id.to_string(),
                target_server_id: target,
            });
        }
        out.push(IngestRecord::Message(normalized.message));
        // Emit articles AFTER the referencing message so `article_refs` resolves even across
        // outbox batch boundaries (matching macOS `extract.rs` and `realtime.rs`).
        out.extend(normalized.articles.into_iter().map(IngestRecord::Article));
        stats.messages += 1;

        if out.len() >= batch_record_limit || sink.batch_bytes() >= batch_byte_limit {
            on_flush(out, sink)?;
            sink.reset_batch();
        }
    }

    Ok(stats)
}

fn read_ios_backup_file_bounded(backup_root: &Path, path: &Path) -> Option<Vec<u8>> {
    let safe = resolve_existing_file_within_root(backup_root, path)?;
    let meta = fs::symlink_metadata(&safe).ok()?;
    if meta.len() > MAX_MEDIA_INMEM_BYTES as u64 {
        return None;
    }
    fs::read(&safe).ok()
}

fn stage_ios_record_media(
    backup_root: &Path,
    rmedia: &[IosRecordMedia],
    sink: &mut dyn BlobSink,
    attachments: &mut Vec<AttachmentInput>,
) {
    // Group by stem so `.record_dat` (original) and `.record_thumb` pair into one attachment slot.
    let mut by_stem: BTreeMap<&str, (Option<&Path>, Option<&Path>)> = BTreeMap::new();
    for item in rmedia {
        let e = by_stem.entry(item.stem.as_str()).or_default();
        if item.is_thumb {
            if e.1.is_none() {
                e.1 = Some(&item.path);
            }
        } else if e.0.is_none() {
            e.0 = Some(&item.path);
        }
    }

    for (i, (stem, (dat_path, thumb_path))) in by_stem.into_iter().enumerate() {
        let slot = format!("fwd_{i}");
        let thumb_info = thumb_path.and_then(|tp| {
            let raw = read_ios_backup_file_bounded(backup_root, tp)?;
            let (decoded, mime) = decode_dat(&raw, None, None).ok()?;
            let (sha, len) = sink.stage_bytes(&decoded).ok()?;
            Some((sha, len, mime))
        });
        let thumb_sha = thumb_info.as_ref().map(|(s, _, _)| s.clone());

        if let Some(dp) = dat_path {
            if let Some(raw) = read_ios_backup_file_bounded(backup_root, dp) {
                if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                    if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                        attachments.push(AttachmentInput {
                            slot,
                            role: "image".into(),
                            quality: "original".into(),
                            blob_sha256: Some(sha),
                            thumb_sha256: thumb_sha,
                            bytes: Some(len),
                            mime: Some(mime.to_string()),
                            filename: Some(stem.to_string()),
                            duration_ms: None,
                            width: None,
                            height: None,
                        });
                        continue;
                    }
                }
            }
            if let Some(safe_dp) = resolve_existing_file_within_root(backup_root, dp) {
                if let Ok((sha, len)) = sink.stage_file_streaming(&safe_dp) {
                    if len > 0 {
                        attachments.push(AttachmentInput {
                            slot,
                            role: "file".into(),
                            quality: "original".into(),
                            blob_sha256: Some(sha),
                            thumb_sha256: thumb_sha,
                            bytes: Some(len),
                            mime: None,
                            filename: Some(stem.to_string()),
                            duration_ms: None,
                            width: None,
                            height: None,
                        });
                        continue;
                    }
                }
            }
        }

        if let Some((t_sha, t_len, t_mime)) = thumb_info {
            attachments.push(AttachmentInput {
                slot,
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(t_sha.clone()),
                thumb_sha256: Some(t_sha),
                bytes: Some(t_len),
                mime: Some(t_mime.to_string()),
                filename: Some(stem.to_string()),
                duration_ms: None,
                width: None,
                height: None,
            });
        }
    }
}

fn stage_ios_live_video(
    backup_root: &Path,
    img: &IosImagePaths,
    sink: &mut dyn BlobSink,
) -> Option<AttachmentInput> {
    let vp = img.live_video.as_ref()?;
    let safe_vp = resolve_existing_file_within_root(backup_root, vp)?;
    let (sha, len) = sink.stage_file_streaming(&safe_vp).ok()?;
    if len == 0 {
        return None;
    }
    Some(AttachmentInput {
        slot: "main_live_video".into(),
        role: "live_video".into(),
        quality: "original".into(),
        blob_sha256: Some(sha),
        thumb_sha256: None,
        bytes: Some(len),
        mime: Some("video/mp4".into()),
        filename: safe_vp
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
        duration_ms: None,
        width: None,
        height: None,
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn backfill_ios_live_photos(
    idx: &IosBackupIndex,
    self_wxid: &str,
    state: &IosImportState,
    md5_to_handle: &HashMap<String, String>,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    // Only backfill Live Photos for tables already completed in an earlier sync; uncompleted tables
    // will emit `main_live_video` directly during `extract_ios_chat_table`.
    let mut by_room: HashMap<String, Vec<i64>> = HashMap::new();
    for ((rmd5, lid), img) in &idx.images {
        if img.live_video.is_some() {
            by_room.entry(rmd5.clone()).or_default().push(*lid);
        }
    }
    if by_room.is_empty() {
        return Ok(0);
    }

    let mut count = 0usize;
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb)?;
        for tname in list_ios_chat_tables(&conn)? {
            let table_key = format!("{}:{tname}", mdb.name);
            if !state.completed_tables.contains(&table_key) {
                continue;
            }
            let room_md5 = tname
                .strip_prefix("Chat_")
                .unwrap_or(&tname)
                .to_ascii_lowercase();
            let Some(lids) = by_room.get(&room_md5) else {
                continue;
            };
            let room_id = md5_to_handle
                .get(&room_md5)
                .cloned()
                .unwrap_or_else(|| format!("unknown:{room_md5}"));
            let is_group = is_chatroom(&room_id);
            let mut q = conn.prepare(&format!(
                "SELECT CreateTime, Des, MesLocalID, Message, MesSvrID, Type
                 FROM \"{tname}\" WHERE MesLocalID = ?1"
            ))?;

            for &lid in lids {
                let Ok(row_opt) = q.query_row([lid], |r| {
                    let create_time: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
                    let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
                    let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
                    let server_id: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(0);
                    let msg_type: i64 = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
                    let content_raw = match r.get_ref(3)? {
                        rusqlite::types::ValueRef::Text(b) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        rusqlite::types::ValueRef::Blob(b) => {
                            if b.starts_with(&ZSTD_FRAME_MAGIC) {
                                dict_pool
                                    .decompress(b)
                                    .map(|dec| String::from_utf8_lossy(&dec).into_owned())
                                    .unwrap_or_default()
                            } else {
                                String::from_utf8_lossy(b).into_owned()
                            }
                        }
                        _ => String::new(),
                    };
                    Ok((create_time, des, local_id, content_raw, server_id, msg_type))
                }) else {
                    continue;
                };
                let (create_time, des, local_id, content_raw, server_id, msg_type) = row_opt;
                if msg_type != 3 {
                    continue;
                }
                let Some(img) = idx.images.get(&(room_md5.clone(), local_id)) else {
                    continue;
                };
                let Some(lv_att) = stage_ios_live_video(&idx.backup_root, img, sink) else {
                    continue;
                };
                let mut attachments = Vec::new();
                if let Some(img_att) = stage_ios_image(&idx.backup_root, img, sink) {
                    attachments.push(img_att);
                }
                attachments.push(lv_att);

                let outgoing = des == 0;
                let (sender, body_raw) = if outgoing {
                    (self_wxid.to_string(), content_raw)
                } else if is_group {
                    if let Some((s, rest)) = content_raw.split_once(":\n") {
                        if !s.is_empty() && !s.contains('<') && s.len() < 128 {
                            (s.to_string(), rest.to_string())
                        } else {
                            (room_id.clone(), content_raw)
                        }
                    } else {
                        (room_id.clone(), content_raw)
                    }
                } else {
                    (room_id.clone(), content_raw)
                };

                let source_key = format!("{}:{room_id}:{local_id}", state.source_batch);
                let msg_key = if server_id > 0 {
                    format!("srv:{room_id}:{server_id}")
                } else {
                    format!("loc:{source_key}")
                };
                let sort_seq = create_time
                    .saturating_mul(1000)
                    .saturating_add(local_id.rem_euclid(1000));
                let raw_json = serde_json::json!({
                    "source": "ios_backup",
                    "local_id": local_id,
                    "server_id": server_id,
                    "msg_type": msg_type,
                    "sub_type": 0,
                    "content": body_raw,
                })
                .to_string();

                out.push(IngestRecord::Message(MessageInput {
                    msg_key,
                    source_key: Some(source_key),
                    room_id: room_id.clone(),
                    sender,
                    server_id: (server_id > 0).then_some(server_id),
                    msg_type,
                    sub_type: 0,
                    sent_ts: create_time,
                    sort_seq,
                    outgoing,
                    recalled: false,
                    text: String::new(),
                    reply_to_key: None,
                    forwarded_json: None,
                    recall_target_server_id: None,
                    raw_json,
                    attachments,
                }));
                count += 1;
            }
        }
    }
    Ok(count)
}

fn stage_ios_image(
    backup_root: &Path,
    img: &IosImagePaths,
    sink: &mut dyn BlobSink,
) -> Option<AttachmentInput> {
    let orig_path = img
        .hd
        .as_ref()
        .or(img.regular.as_ref())
        .or(img.mid.as_ref());

    let thumb_sha = img.thumb.as_ref().and_then(|tp| {
        let raw = read_ios_backup_file_bounded(backup_root, tp)?;
        let (decoded, _mime) = decode_dat(&raw, None, None).ok()?;
        sink.stage_bytes(&decoded).ok().map(|(s, _)| s)
    });

    if let Some(op) = orig_path {
        if let Some(raw) = read_ios_backup_file_bounded(backup_root, op) {
            if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                    return Some(AttachmentInput {
                        slot: "main".into(),
                        role: "image".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha),
                        thumb_sha256: thumb_sha,
                        bytes: Some(len),
                        mime: Some(mime.to_string()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                }
            }
        }
    }

    if let Some(tp) = &img.thumb {
        if let Some(raw) = read_ios_backup_file_bounded(backup_root, tp) {
            if let Ok((decoded, mime)) = decode_dat(&raw, None, None) {
                if let Ok((sha, len)) = sink.stage_bytes(&decoded) {
                    return Some(AttachmentInput {
                        slot: "main".into(),
                        role: "image".into(),
                        quality: "thumb".into(),
                        blob_sha256: Some(sha.clone()),
                        thumb_sha256: Some(sha),
                        bytes: Some(len),
                        mime: Some(mime.to_string()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                }
            }
        }
    }
    None
}

fn stage_ios_video(
    backup_root: &Path,
    vid: &IosVideoPaths,
    sink: &mut dyn BlobSink,
) -> Option<AttachmentInput> {
    let thumb_info = vid.thumb.as_ref().and_then(|tp| {
        let raw = read_ios_backup_file_bounded(backup_root, tp)?;
        let (decoded, mime) = decode_dat(&raw, None, None).ok()?;
        let (sha, len) = sink.stage_bytes(&decoded).ok()?;
        Some((sha, len, mime))
    });
    let thumb_sha = thumb_info.as_ref().map(|(s, _, _)| s.clone());

    if let Some(mp4) = &vid.mp4 {
        if let Some(safe_mp4) = resolve_existing_file_within_root(backup_root, mp4) {
            if let Ok((sha, len)) = sink.stage_file_streaming(&safe_mp4) {
                if len > 0 {
                    return Some(AttachmentInput {
                        slot: "main".into(),
                        role: "video".into(),
                        quality: "original".into(),
                        blob_sha256: Some(sha),
                        thumb_sha256: thumb_sha,
                        bytes: Some(len),
                        mime: Some("video/mp4".into()),
                        filename: None,
                        duration_ms: None,
                        width: None,
                        height: None,
                    });
                }
            }
        }
    }

    if let Some((t_sha, t_len, t_mime)) = thumb_info {
        return Some(AttachmentInput {
            slot: "main".into(),
            role: "video".into(),
            quality: "thumb".into(),
            blob_sha256: Some(t_sha.clone()),
            thumb_sha256: Some(t_sha),
            bytes: Some(t_len),
            mime: Some(t_mime.to_string()),
            filename: None,
            duration_ms: None,
            width: None,
            height: None,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Minimal XML & protobuf helpers
// ---------------------------------------------------------------------------

pub(super) fn extract_appmsg_type(xml: &str) -> Option<i64> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut depth = 0usize;
    let mut appmsg_depth: Option<usize> = None;
    let mut in_type = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                depth += 1;
                if e.name().as_ref().eq_ignore_ascii_case(b"appmsg") && appmsg_depth.is_none() {
                    appmsg_depth = Some(depth);
                } else if appmsg_depth == Some(depth - 1)
                    && e.name().as_ref().eq_ignore_ascii_case(b"type")
                {
                    in_type = true;
                }
            }
            Ok(Event::Text(t)) if in_type => {
                if let Ok(v) = t.unescape() {
                    if let Ok(n) = v.trim().parse::<i64>() {
                        return Some(n);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.name().as_ref().eq_ignore_ascii_case(b"type") {
                    in_type = false;
                }
                if appmsg_depth == Some(depth) {
                    break;
                }
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}
