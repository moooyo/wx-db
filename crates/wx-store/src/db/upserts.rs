use super::*;

pub(super) fn kind_sql_predicate(kind: &str) -> Option<&'static str> {
    match kind {
        "body" => Some("length(trim(m.text)) > 0"),
        "ocr" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma JOIN blobs b ON b.sha256 = ma.blob_sha256 WHERE ma.message_id = m.id AND b.ocr_text IS NOT NULL AND length(trim(b.ocr_text)) > 0)",
        ),
        "voice" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma JOIN blobs b ON b.sha256 = ma.blob_sha256 WHERE ma.message_id = m.id AND b.transcript_text IS NOT NULL AND length(trim(b.transcript_text)) > 0)",
        ),
        "forward" => Some("m.forwarded_json IS NOT NULL AND length(trim(m.forwarded_json)) > 0"),
        "file" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma WHERE ma.message_id = m.id AND ma.filename IS NOT NULL AND length(trim(ma.filename)) > 0)",
        ),
        _ => None,
    }
}

pub(super) fn parse_sql_msg_cursor(raw: &str) -> Option<(i64, i64, i64)> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 4 || parts[0] != "s" {
        return None;
    }
    Some((
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
        parts[3].parse().ok()?,
    ))
}

// ============================================================================
// Internal SQLite & Monotonic Upsert Helpers
// ============================================================================

/// Map well-known WeChat internal hardcoded box handles to human-readable `(title, kind)`.
pub fn known_system_contact(handle: &str) -> Option<(&'static str, &'static str)> {
    match handle {
        "brandservicebox@hardcode" => Some(("服务号", "service")),
        "brandprivatemsg@hardcode" => Some(("服务号私信", "service")),
        "notifymessage" => Some(("服务通知", "service")),
        "weixin" => Some(("微信团队", "service")),
        "fmessage" => Some(("朋友推荐消息", "service")),
        "moments" => Some(("朋友圈", "service")),
        _ => None,
    }
}

/// Extract transfer amount + memo (or red-envelope greeting) from the linked message's XML or text.
pub(super) fn collect_room_summaries(rows: &mut rusqlite::Rows<'_>) -> Result<Vec<RoomSummary>> {
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let last_ts: i64 = r.get(17)?;
        let last_preview: Option<String> = r.get::<_, Option<String>>(18)?.map(|p| {
            if p.contains("<a ") && p.contains("</a>") {
                wx_protocol::rich::strip_inline_html_tags(&p)
            } else {
                p
            }
        });
        let last_sender_name: Option<String> = r.get(19)?;
        let last_msg_type: Option<i64> = r.get(20)?;
        let last_message = last_sender_name.map(|sender_name| RoomLastMessage {
            sender_name,
            preview: last_preview.clone().unwrap_or_default(),
            msg_type: last_msg_type.unwrap_or(1),
            sent_ts: last_ts,
        });
        out.push(RoomSummary {
            room_id: r.get(0)?,
            title: r.get(1)?,
            kind: r.get(2)?,
            avatar_sha256: r.get(3)?,
            announcement: r.get(4)?,
            announcement_editor: r.get(5)?,
            announcement_ts: r.get(6)?,
            owner: r.get(7)?,
            signature: r.get(8)?,
            region: r.get(9)?,
            labels_json: r.get(10)?,
            pinned_ts: r.get(11)?,
            is_hidden: r.get::<_, i64>(12)? != 0,
            draft: r.get(13)?,
            member_count: r.get(14)?,
            message_count: r.get(15)?,
            first_ts: r.get(16)?,
            last_ts,
            last_preview,
            last_message,
            match_info: None,
        });
    }
    Ok(out)
}

#[derive(Debug, Default)]
pub(super) struct ExtractedTransferFields {
    pub(super) amount: Option<String>,
    pub(super) memo: Option<String>,
    pub(super) payer: Option<String>,
    pub(super) receiver: Option<String>,
    pub(super) xml_status_code: Option<i64>,
}

pub fn is_group_room_id(room_id: &str) -> bool {
    room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom")
}

pub(super) fn infer_room_kind(room_id: &str) -> &'static str {
    if is_group_room_id(room_id) {
        "group"
    } else if room_id.starts_with("gh_") {
        "biz"
    } else if let Some((_, sys_kind)) = known_system_contact(room_id) {
        sys_kind
    } else {
        "person"
    }
}

pub(super) fn non_empty_opt(s: Option<String>) -> Option<String> {
    s.and_then(|v| {
        let t = v.trim();
        if t.is_empty() {
            None
        } else if t.len() == v.len() {
            Some(v)
        } else {
            Some(t.to_string())
        }
    })
}

pub(super) fn extract_raw_json_content(raw_json: &str) -> Option<String> {
    let v = serde_json::from_str::<serde_json::Value>(raw_json).ok()?;
    let content = v.get("content")?.as_str()?;
    content.contains('<').then(|| content.to_string())
}

pub(super) fn refine_transfer_status_code(
    kind: &str,
    db_status_code: Option<i64>,
    xml_status_code: Option<i64>,
) -> Option<i64> {
    if kind != "transfer" {
        return db_status_code;
    }
    // iOS `MM.sqlite` uses a binary status (`1 -> 3`) that labels refunded (`paysubtype=9`)
    // and expired (`paysubtype=10`) transfers as received; let terminal XML subtypes win.
    if matches!(xml_status_code, Some(4 | 5)) {
        return xml_status_code;
    }
    match db_status_code {
        Some(c) if c > 0 => Some(c),
        _ => xml_status_code.or(db_status_code),
    }
}

pub(super) fn extract_transfer_msg_fields(
    kind: &str,
    msg_text: Option<&str>,
    msg_raw_json: Option<&str>,
) -> ExtractedTransferFields {
    let mut out = ExtractedTransferFields::default();

    if let Some(content) = msg_raw_json.and_then(extract_raw_json_content) {
        if kind == "red_envelope" {
            out.memo = wx_protocol::rich::extract_red_envelope_wish(&content);
        } else {
            let parsed = wx_protocol::rich::extract_transfer_details(&content);
            out.amount = parsed.amount;
            out.memo = parsed.memo;
            out.payer = parsed.payer;
            out.receiver = parsed.receiver;
            out.xml_status_code = wx_protocol::rich::transfer_status_code_from_subtype(
                parsed.pay_subtype.as_deref(),
            );
        }
    }

    if let Some(text) = msg_text.map(str::trim).filter(|s| !s.is_empty()) {
        if kind == "red_envelope" {
            if out.memo.is_none() {
                if let Some(rest) = text
                    .strip_prefix("[微信红包]")
                    .or_else(|| text.strip_prefix("[红包]"))
                {
                    let rest = rest.trim();
                    if !rest.is_empty() {
                        out.memo = Some(rest.to_string());
                    }
                }
            }
        } else if let Some(inner_and_rest) = text.strip_prefix('[') {
            if let Some((bracket, after)) = inner_and_rest.split_once(']') {
                if out.amount.is_none() {
                    if let Some((_, fee)) = bracket.split_once(' ') {
                        let fee = fee.trim();
                        if !fee.is_empty()
                            && (fee.starts_with('¥')
                                || fee.starts_with('￥')
                                || fee.starts_with('$')
                                || fee.chars().next().is_some_and(|c| c.is_ascii_digit()))
                        {
                            out.amount = Some(fee.replace('￥', "¥"));
                        }
                    }
                }
                if out.memo.is_none() {
                    let after = after.trim();
                    if !after.is_empty() {
                        out.memo = Some(after.to_string());
                    }
                }
            }
        }
    }

    // Normalize full-width currency symbol to `¥` for consistent display.
    out.amount = out.amount.map(|a| a.replace('￥', "¥"));
    out
}

pub(super) fn acquire_write_lock(paths: &ArchivePaths) -> Result<File> {
    fs::create_dir_all(paths.root())?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(paths.write_lock_path())?;
    file.lock_exclusive()
        .context("failed to acquire write.lock")?;
    Ok(file)
}

pub(super) fn write_corrupt_exclude_file(state: &LocalState, corrupt_exclude: Option<&Path>) -> Result<()> {
    if let Some(excl_path) = corrupt_exclude {
        if let Some(ep) = excl_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(ep)?;
        }
        let mut out = String::new();
        for sha in &state.corrupt_blobs {
            out.push_str(&format!("objects/{}/{}\n", &sha[..2], sha));
        }
        fs::write(excl_path, out)?;
    }
    Ok(())
}

pub(super) fn configure_conn(conn: &Connection, readonly: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    if !readonly {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32000;
             PRAGMA wal_autocheckpoint = 4000;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA mmap_size = 268435456;",
        )?;
    } else {
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 268435456;",
        )?;
    }
    Ok(())
}

pub(super) fn load_meta(conn: &Connection) -> Result<ArchiveMeta> {
    conn.query_row(
        "SELECT archive_uid, account, schema_ver, created_ms FROM meta WHERE singleton = 1",
        [],
        |r| {
            Ok(ArchiveMeta {
                archive_uid: r.get(0)?,
                account: r.get(1)?,
                schema_ver: r.get(2)?,
                created_ms: r.get(3)?,
            })
        },
    )
    .context("missing or corrupt archive.db meta table")
}

pub(super) fn is_blocklisted_tx(conn: &Connection, entity_kind: &str, key: &str) -> Result<bool> {
    let key_hash = objects::sha256_bytes(key.as_bytes());
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM purge_blocklist WHERE entity_kind = ?1 AND key_hash = ?2",
            params![entity_kind, key_hash],
            |r| r.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

pub(super) fn insert_blocklist_tx(tx: &Transaction<'_>, entity_kind: &str, key: &str, now: i64) -> Result<()> {
    let key_hash = objects::sha256_bytes(key.as_bytes());
    tx.execute(
        "INSERT OR IGNORE INTO purge_blocklist (entity_kind, key_hash, purged_ms)
         VALUES (?1, ?2, ?3)",
        params![entity_kind, key_hash, now],
    )?;
    Ok(())
}

pub(super) fn enqueue_dirty_tx(tx: &Transaction<'_>, entity_kind: &str, id: i64, op: &str) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO index_dirty (entity_kind, entity_id, op) VALUES (?1, ?2, ?3)
         ON CONFLICT(entity_kind, entity_id) DO UPDATE SET op = excluded.op
         WHERE index_dirty.op IS NOT excluded.op",
    )?;
    stmt.execute(params![entity_kind, id, op])?;
    Ok(())
}

pub(super) fn upsert_blob_tx(
    tx: &Transaction<'_>,
    sha256: &str,
    bytes: i64,
    mime: Option<&str>,
    media_kind: Option<&str>,
    status: &str,
    now: i64,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(sha256) DO UPDATE SET
           bytes = CASE WHEN excluded.status = 'present' THEN excluded.bytes
                        WHEN blobs.bytes = 0 THEN excluded.bytes
                        ELSE blobs.bytes END,
           mime = COALESCE(blobs.mime, excluded.mime),
           media_kind = COALESCE(blobs.media_kind, excluded.media_kind),
           status = CASE WHEN blobs.status = 'purged' THEN 'purged'
                         WHEN blobs.status = 'present' OR excluded.status = 'present' THEN 'present'
                         ELSE 'missing' END
         WHERE
           blobs.bytes IS NOT (CASE WHEN excluded.status = 'present' THEN excluded.bytes
                                    WHEN blobs.bytes = 0 THEN excluded.bytes
                                    ELSE blobs.bytes END)
           OR blobs.mime IS NOT COALESCE(blobs.mime, excluded.mime)
           OR blobs.media_kind IS NOT COALESCE(blobs.media_kind, excluded.media_kind)
           OR blobs.status IS NOT (CASE WHEN blobs.status = 'purged' THEN 'purged'
                                        WHEN blobs.status = 'present' OR excluded.status = 'present' THEN 'present'
                                        ELSE 'missing' END)",
    )?;
    stmt.execute(params![sha256, bytes, mime, media_kind, status, now])?;
    Ok(())
}

pub(super) fn update_blob_enrichment_tx(
    tx: &Transaction<'_>,
    sha256: &str,
    ocr_text: Option<&str>,
    transcript_text: Option<&str>,
    transcript_segments_json: Option<&str>,
    enrich_model: Option<&str>,
    enqueue_dirty: bool,
) -> Result<usize> {
    let search_changed = enqueue_dirty
        && (ocr_text.is_some() || transcript_text.is_some())
        && tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM blobs WHERE sha256 = ?1
                 AND (ocr_text IS NOT COALESCE(?2, ocr_text)
                      OR transcript_text IS NOT COALESCE(?3, transcript_text)))",
            )?
            .query_row(params![sha256, ocr_text, transcript_text], |r| {
                r.get::<_, bool>(0)
            })?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE blobs SET
               ocr_text = COALESCE(?2, ocr_text),
               transcript_text = COALESCE(?3, transcript_text),
               transcript_segments_json = COALESCE(?4, transcript_segments_json),
               enrich_model = COALESCE(?5, enrich_model)
             WHERE sha256 = ?1
               AND (
                 ocr_text IS NOT COALESCE(?2, ocr_text)
                 OR transcript_text IS NOT COALESCE(?3, transcript_text)
                 OR transcript_segments_json IS NOT COALESCE(?4, transcript_segments_json)
                 OR enrich_model IS NOT COALESCE(?5, enrich_model)
               )",
        )?;
        stmt.execute(params![
            sha256,
            ocr_text,
            transcript_text,
            transcript_segments_json,
            enrich_model
        ])?;
    }
    if !search_changed {
        return Ok(0);
    }
    // Timing and model metadata are read from SQLite, not indexed by Tantivy.
    Ok(tx.prepare_cached(
        "INSERT INTO index_dirty (entity_kind, entity_id, op)
         SELECT DISTINCT 'message', a.message_id, 'upsert'
         FROM message_attachments a
         WHERE a.blob_sha256 = ?1
         ON CONFLICT(entity_kind, entity_id) DO UPDATE SET op = excluded.op
         WHERE index_dirty.op IS NOT excluded.op",
    )?.execute([sha256])?)
}

/// Count completed `empty` outcomes in `enrich_attempts` for present blobs that still have NULL
/// text columns:
/// - OCR: chat image attachments (`role = 'image'`), plus how many of those are `< 10 KiB` (so
///   `ocr_total` includes them if run with a lower `--min-bytes` and `ocr_done <= ocr_total`).
/// - Voice: present audio blobs, plus how many lack an `audio/%` MIME.
pub(super) fn empty_enrich_coverage_adjustments(conn: &Connection) -> Result<(i64, i64, i64, i64)> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'enrich_attempts')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok((0, 0, 0, 0));
    }
    let (ocr_done, ocr_lt10k): (i64, i64) = conn.query_row(
        "SELECT
           COUNT(*),
           COALESCE(SUM(CASE WHEN b.bytes < 10240 THEN 1 ELSE 0 END), 0)
         FROM enrich_attempts ea
         CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
         WHERE ea.kind = 'ocr'
           AND ea.outcome = 'empty'
           AND b.status = 'present'
           AND b.ocr_text IS NULL
           AND EXISTS (
               SELECT 1 FROM message_attachments ma
               WHERE ma.blob_sha256 = ea.blob_sha256
                 AND ma.role = 'image'
                 AND ma.blob_sha256 IS NOT NULL
           )",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (voice_done, voice_extra_total): (i64, i64) = conn.query_row(
        "SELECT
           COUNT(*),
           COALESCE(SUM(CASE WHEN COALESCE(b.mime, '') NOT LIKE 'audio/%' THEN 1 ELSE 0 END), 0)
         FROM enrich_attempts ea
         CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
         WHERE ea.kind = 'transcript'
           AND ea.outcome = 'empty'
           AND b.status = 'present'
           AND b.transcript_text IS NULL",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((ocr_done, ocr_lt10k, voice_done, voice_extra_total))
}

pub(super) fn upsert_contact_tx(
    tx: &Transaction<'_>,
    c: &ContactInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<()> {
    let avatar = c
        .avatar_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let kind = match c.kind.as_str() {
        "person" | "group" | "biz" | "service" => c.kind.as_str(),
        _ => "person",
    };
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO contacts (
               handle, kind, alias_id, nickname, remark, avatar_sha256,
               announcement, announcement_editor, announcement_ts, owner,
               signature, region, labels_json, extra_json, raw_json, updated_ms
             ) VALUES (
               ?1, ?2, NULLIF(?3, ''), NULLIF(?4, ''), NULLIF(?5, ''), ?6,
               NULLIF(?7, ''), NULLIF(?8, ''), ?9, NULLIF(?10, ''),
               NULLIF(?11, ''), NULLIF(?12, ''), ?13, ?14, ?15, ?16
             )
             ON CONFLICT(handle) DO UPDATE SET
               kind = excluded.kind,
               alias_id = COALESCE(excluded.alias_id, contacts.alias_id),
               nickname = COALESCE(excluded.nickname, contacts.nickname),
               remark = COALESCE(excluded.remark, contacts.remark),
               avatar_sha256 = COALESCE(excluded.avatar_sha256, contacts.avatar_sha256),
               announcement = COALESCE(excluded.announcement, contacts.announcement),
               announcement_editor = COALESCE(excluded.announcement_editor, contacts.announcement_editor),
               announcement_ts = COALESCE(excluded.announcement_ts, contacts.announcement_ts),
               owner = COALESCE(excluded.owner, contacts.owner),
               signature = COALESCE(excluded.signature, contacts.signature),
               region = COALESCE(excluded.region, contacts.region),
               labels_json = COALESCE(excluded.labels_json, contacts.labels_json),
               extra_json = COALESCE(excluded.extra_json, contacts.extra_json),
               raw_json = COALESCE(excluded.raw_json, contacts.raw_json),
               updated_ms = excluded.updated_ms
             WHERE
               contacts.kind IS NOT excluded.kind
               OR contacts.alias_id IS NOT COALESCE(excluded.alias_id, contacts.alias_id)
               OR contacts.nickname IS NOT COALESCE(excluded.nickname, contacts.nickname)
               OR contacts.remark IS NOT COALESCE(excluded.remark, contacts.remark)
               OR contacts.avatar_sha256 IS NOT COALESCE(excluded.avatar_sha256, contacts.avatar_sha256)
               OR contacts.announcement IS NOT COALESCE(excluded.announcement, contacts.announcement)
               OR contacts.announcement_editor IS NOT COALESCE(excluded.announcement_editor, contacts.announcement_editor)
               OR contacts.announcement_ts IS NOT COALESCE(excluded.announcement_ts, contacts.announcement_ts)
               OR contacts.owner IS NOT COALESCE(excluded.owner, contacts.owner)
               OR contacts.signature IS NOT COALESCE(excluded.signature, contacts.signature)
               OR contacts.region IS NOT COALESCE(excluded.region, contacts.region)
               OR contacts.labels_json IS NOT COALESCE(excluded.labels_json, contacts.labels_json)
               OR contacts.extra_json IS NOT COALESCE(excluded.extra_json, contacts.extra_json)
               OR contacts.raw_json IS NOT COALESCE(excluded.raw_json, contacts.raw_json)",
        )?;
        stmt.execute(params![
            c.handle,
            kind,
            c.alias_id.as_deref().unwrap_or(""),
            c.nickname.as_deref().unwrap_or(""),
            c.remark.as_deref().unwrap_or(""),
            avatar,
            c.announcement.as_deref().unwrap_or(""),
            c.announcement_editor.as_deref().unwrap_or(""),
            c.announcement_ts,
            c.owner.as_deref().unwrap_or(""),
            c.signature.as_deref().unwrap_or(""),
            c.region.as_deref().unwrap_or(""),
            c.labels_json,
            c.extra_json,
            c.raw_json,
            now
        ])?;
    }

    for name in [
        c.nickname.as_deref(),
        c.remark.as_deref(),
        c.alias_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !name.trim().is_empty() {
            record_alias_tx(tx, &c.handle, "", name, now)?;
        }
    }
    for (room_id, rname) in &c.room_nicknames {
        if !room_id.is_empty() && !rname.trim().is_empty() {
            record_alias_tx(tx, &c.handle, room_id, rname, now)?;
        }
    }
    Ok(())
}

pub(super) fn record_alias_tx(
    tx: &Transaction<'_>,
    handle: &str,
    room_id: &str,
    name: &str,
    now: i64,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO contact_aliases (handle, room_id, name, first_seen_ms, last_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?4)",
    )?;
    stmt.execute(params![handle, room_id, name, now])?;
    Ok(())
}

pub(super) fn lookup_contact_display_tx(tx: &Transaction<'_>, handle: &str) -> Option<String> {
    tx.prepare_cached(
        "SELECT COALESCE(NULLIF(remark, ''), NULLIF(nickname, '')) FROM contacts WHERE handle = ?1",
    )
    .ok()?
    .query_row([handle], |r| r.get::<_, Option<String>>(0))
    .ok()
    .flatten()
    .filter(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct MessageMeta {
    // Legacy flat fields from pre-O01 rows: read-only compatibility on deserialize,
    // never serialized on new writes because `rich` is the single source of truth.
    #[serde(default, skip_serializing)]
    pub(super) sticker_md5: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) link_url: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) link_source: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) transfer_id: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) pay_subtype: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) transfer_payer: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) transfer_receiver: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) transfer_amount: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) transfer_memo: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) is_group_split: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reply_sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reply_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rich: Option<wx_protocol::RichPayload>,
}

impl MessageMeta {
    fn is_empty(&self) -> bool {
        self.reply_sender.is_none() && self.reply_text.is_none() && self.rich.is_none()
    }

    pub(super) fn into_sticker_md5(self) -> Option<String> {
        match self.rich {
            Some(wx_protocol::RichPayload::Sticker { md5, .. }) => md5.or(self.sticker_md5),
            _ => self.sticker_md5,
        }
    }

    pub(super) fn into_link_card_meta(self) -> wx_protocol::rich::LinkCardMeta {
        match self.rich {
            Some(wx_protocol::RichPayload::LinkCard { url, source, .. }) => {
                wx_protocol::rich::LinkCardMeta {
                    url: url.or(self.link_url),
                    source: source.or(self.link_source),
                }
            }
            Some(wx_protocol::RichPayload::Music { url, .. }) => wx_protocol::rich::LinkCardMeta {
                url: url.or(self.link_url),
                source: self.link_source,
            },
            _ => wx_protocol::rich::LinkCardMeta {
                url: self.link_url,
                source: self.link_source,
            },
        }
    }

    pub(super) fn into_parsed_transfer(self) -> wx_protocol::rich::ParsedTransfer {
        match self.rich {
            Some(wx_protocol::RichPayload::Transfer {
                amount,
                memo,
                pay_subtype,
                transfer_id,
                payer,
                receiver,
            }) => wx_protocol::rich::ParsedTransfer {
                amount: amount.or(self.transfer_amount),
                memo: memo.or(self.transfer_memo),
                pay_subtype: pay_subtype.or(self.pay_subtype),
                transfer_id: transfer_id.or(self.transfer_id),
                payer: payer.or(self.transfer_payer),
                receiver: receiver.or(self.transfer_receiver),
            },
            _ => wx_protocol::rich::ParsedTransfer {
                amount: self.transfer_amount,
                memo: self.transfer_memo,
                pay_subtype: self.pay_subtype,
                transfer_id: self.transfer_id,
                payer: self.transfer_payer,
                receiver: self.transfer_receiver,
            },
        }
    }

    pub(super) fn into_transfer_list_fields(self, kind: &str) -> (ExtractedTransferFields, bool) {
        match self.rich {
            Some(wx_protocol::RichPayload::Transfer {
                amount,
                memo,
                pay_subtype,
                payer,
                receiver,
                ..
            }) => {
                let pay_subtype = pay_subtype.or(self.pay_subtype);
                let xml_status_code =
                    wx_protocol::rich::transfer_status_code_from_subtype(pay_subtype.as_deref());
                (
                    ExtractedTransferFields {
                        amount: amount.or(self.transfer_amount),
                        memo: memo.or(self.transfer_memo),
                        payer: payer.or(self.transfer_payer),
                        receiver: receiver.or(self.transfer_receiver),
                        xml_status_code,
                    },
                    false,
                )
            }
            Some(wx_protocol::RichPayload::RedPacket {
                wish,
                is_group_split,
            }) => (
                ExtractedTransferFields {
                    amount: self.transfer_amount,
                    memo: wish.or(self.transfer_memo),
                    payer: self.transfer_payer,
                    receiver: self.transfer_receiver,
                    xml_status_code: None,
                },
                kind == "red_envelope"
                    && (is_group_split || self.is_group_split.unwrap_or(false)),
            ),
            _ => {
                let xml_status_code = wx_protocol::rich::transfer_status_code_from_subtype(
                    self.pay_subtype.as_deref(),
                );
                (
                    ExtractedTransferFields {
                        amount: self.transfer_amount,
                        memo: self.transfer_memo,
                        payer: self.transfer_payer,
                        receiver: self.transfer_receiver,
                        xml_status_code,
                    },
                    kind == "red_envelope" && self.is_group_split.unwrap_or(false),
                )
            }
        }
    }
}

pub(super) fn parse_message_meta(meta_json: Option<&str>) -> Option<MessageMeta> {
    let raw = meta_json?.trim();
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

/// Extract pre-computed structured [`wx_protocol::RichPayload`] from `messages.meta_json` if present.
pub fn parse_message_meta_rich(meta_json: Option<&str>) -> Option<wx_protocol::RichPayload> {
    parse_message_meta(meta_json).and_then(|m| m.rich)
}

/// Extract compact read-path metadata (including structured [`wx_protocol::RichPayload`]) from
/// `raw_json` once at ingest/reparse time so hot chat page loads do not need to decompress cold
/// `message_raw` or re-parse XML.
pub(super) fn extract_message_meta(
    msg_type: i64,
    sub_type: i64,
    raw_json: &str,
    display_text: &str,
) -> Option<String> {
    let is_quote = msg_type == 49 && sub_type == 57;
    let is_rich = matches!(msg_type, 42 | 47 | 48 | 50 | 66 | 67 | 10000 | 10002)
        || (msg_type == 49
            && (wx_protocol::rich::is_link_card_sub_type(sub_type)
                || matches!(
                    sub_type,
                    8 | 17 | 33 | 36 | 51 | 62 | 63 | 87 | 124 | 2000 | 2001 | 2003
                )));
    if !(is_quote || is_rich) {
        return None;
    }
    let body = if raw_json.len() > 2 {
        extract_raw_json_content(raw_json).unwrap_or_else(|| raw_json.to_string())
    } else {
        String::new()
    };
    if body.is_empty() {
        return None;
    }
    let mut meta = MessageMeta::default();
    if is_quote {
        if let Some((sender, text)) = wx_protocol::rich::extract_reply_preview(&body) {
            if !sender.is_empty() {
                meta.reply_sender = Some(sender);
            }
            if !text.is_empty() {
                meta.reply_text = Some(text);
            }
        }
    } else {
        meta.rich =
            wx_protocol::rich::extract_rich_payload(msg_type, sub_type, &body, display_text);
    }
    if meta.is_empty() {
        None
    } else {
        serde_json::to_string(&meta).ok()
    }
}

pub(super) fn compress_raw_json(raw: &str) -> Result<Vec<u8>> {
    zstd::bulk::compress(raw.as_bytes(), 3).context("zstd compress message_raw failed")
}

pub(super) fn resolve_raw_json(legacy_raw: String, raw_zstd: Option<&[u8]>) -> String {
    if let Some(blob) = raw_zstd {
        if let Ok(decompressed) = zstd::bulk::decompress(blob, 16 * 1024 * 1024) {
            if let Ok(s) = String::from_utf8(decompressed) {
                return s;
            }
        }
    }
    legacy_raw
}

pub(super) fn load_single_message_raw_tx(
    tx: &Transaction<'_>,
    msg_id: i64,
    legacy_raw: &str,
) -> Result<String> {
    let zstd_blob: Option<Vec<u8>> = {
        let mut stmt =
            tx.prepare_cached("SELECT raw_zstd FROM message_raw WHERE message_id = ?1")?;
        stmt.query_row([msg_id], |r| r.get(0)).optional()?
    };
    Ok(resolve_raw_json(
        legacy_raw.to_string(),
        zstd_blob.as_deref(),
    ))
}

pub(super) struct ExistingMessageRow {
    pub(super) id: i64,
    pub(super) msg_key: String,
    pub(super) source_key: Option<String>,
    pub(super) server_id: Option<i64>,
    pub(super) sender: String,
    pub(super) outgoing: i64,
    pub(super) msg_type: i64,
    pub(super) sub_type: i64,
    pub(super) sent_ts: i64,
    pub(super) sort_seq: i64,
    pub(super) recalled: i64,
    pub(super) text: String,
    pub(super) reply_to_key: Option<String>,
    pub(super) forwarded_json: Option<String>,
    pub(super) meta_json: Option<String>,
    pub(super) raw_json: String,
}

pub(super) fn fetch_existing_message_tx(
    tx: &Transaction<'_>,
    sql: &str,
    key: &str,
) -> Result<Option<ExistingMessageRow>> {
    let mut stmt = tx.prepare_cached(sql)?;
    stmt.query_row([key], |r| {
        Ok(ExistingMessageRow {
            id: r.get(0)?,
            msg_key: r.get(1)?,
            source_key: r.get(2)?,
            server_id: r.get(3)?,
            sender: r.get(4)?,
            outgoing: r.get(5)?,
            msg_type: r.get(6)?,
            sub_type: r.get(7)?,
            sent_ts: r.get(8)?,
            sort_seq: r.get(9)?,
            recalled: r.get(10)?,
            text: r.get(11)?,
            reply_to_key: r.get(12)?,
            forwarded_json: r.get(13)?,
            meta_json: r.get(14)?,
            raw_json: r.get(15)?,
        })
    })
    .optional()
    .map_err(Into::into)
}

pub(super) fn source_key_owned_by_other_tx(
    tx: &Transaction<'_>,
    source_key: &str,
    exclude_id: Option<i64>,
) -> Result<bool> {
    let mut stmt = tx.prepare_cached("SELECT id FROM messages WHERE source_key = ?1")?;
    let owner: Option<i64> = stmt.query_row([source_key], |r| r.get(0)).optional()?;
    Ok(owner.is_some_and(|oid| Some(oid) != exclude_id))
}

pub(super) fn upsert_message_tx(
    tx: &Transaction<'_>,
    m: &MessageInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<Option<i64>> {
    const MSG_SELECT_BY_KEY: &str = "SELECT id, msg_key, source_key, server_id, sender, outgoing, \
        msg_type, sub_type, sent_ts, sort_seq, recalled, text, reply_to_key, forwarded_json, meta_json, raw_json \
        FROM messages WHERE msg_key = ?1";
    const MSG_SELECT_BY_SRC: &str = "SELECT id, msg_key, source_key, server_id, sender, outgoing, \
        msg_type, sub_type, sent_ts, sort_seq, recalled, text, reply_to_key, forwarded_json, meta_json, raw_json \
        FROM messages WHERE source_key = ?1";

    // 1. Resolve existing message by msg_key, or fallback to source_key for late server_id backfill
    //    / server_id-cleared recall. Never merge two DISTINCT `srv:` messages that collided on
    //    `source_key` across shards or pre-fix records!
    let mut insert_source_key: Option<&str> = m.source_key.as_deref();
    let existing = match fetch_existing_message_tx(tx, MSG_SELECT_BY_KEY, &m.msg_key)? {
        Some(row) => Some(row),
        None => match m.source_key.as_deref() {
            Some(sk) => match fetch_existing_message_tx(tx, MSG_SELECT_BY_SRC, sk)? {
                Some(row)
                    if row.msg_key.starts_with("srv:")
                        && m.msg_key.starts_with("srv:")
                        && row.msg_key != m.msg_key =>
                {
                    // Distinct server message already owns this source_key: refuse to overwrite it,
                    // and insert the incoming message with NULL source_key to avoid UNIQUE poison-pill.
                    insert_source_key = None;
                    None
                }
                other => other,
            },
            None => None,
        },
    };

    let resolved_text: std::borrow::Cow<'_, str> =
        if matches!(m.msg_type, 10000 | 10002) && m.text.contains("$wxid_") {
            std::borrow::Cow::Owned(wx_protocol::rich::resolve_inline_wxid_placeholders(
                &m.text,
                |handle| lookup_contact_display_tx(tx, handle),
            ))
        } else {
            std::borrow::Cow::Borrowed(m.text.as_str())
        };

    let recall_target = m
        .recall_target_server_id
        .or_else(|| extract_recall_newmsgid(m.msg_type, &m.raw_json, &resolved_text));

    let inserted = existing.is_none();
    let (msg_id, search_dirty) = if let Some(old) = existing {
        let incoming_is_recall = m.recalled
            || (!matches!(old.msg_type, 10000 | 10002) && matches!(m.msg_type, 10000 | 10002))
            || recall_target.is_some_and(|target| {
                m.server_id == Some(target) || old.msg_key == format!("srv:{}:{target}", m.room_id)
            });
        let merged_msg_key = if old.msg_key.starts_with("srv:") && !m.msg_key.starts_with("srv:") {
            old.msg_key.clone()
        } else {
            m.msg_key.clone()
        };
        let merged_source_key = match m.source_key.as_deref() {
            Some(sk) if old.source_key.as_deref() == Some(sk) => Some(sk.to_string()),
            Some(sk) if !source_key_owned_by_other_tx(tx, sk, Some(old.id))? => {
                Some(sk.to_string())
            }
            _ => old.source_key.clone(),
        };
        let merged_server_id = m.server_id.or(old.server_id);
        let update_sender = (!incoming_is_recall || old.sender.is_empty()) && !m.sender.is_empty();
        let merged_sender = if update_sender {
            m.sender.as_str()
        } else {
            old.sender.as_str()
        };
        let merged_outgoing = if update_sender {
            m.outgoing as i64
        } else {
            old.outgoing
        };
        let merged_recalled = (old.recalled != 0 || incoming_is_recall) as i64;
        // Never overwrite archived message content (including empty text on media rows)
        // with an in-place recall notice or empty string.
        let merged_text = if incoming_is_recall {
            if matches!(old.msg_type, 10000 | 10002)
                && old.text.is_empty()
                && !resolved_text.is_empty()
            {
                resolved_text.as_ref()
            } else {
                old.text.as_str()
            }
        } else if !resolved_text.is_empty() {
            resolved_text.as_ref()
        } else {
            old.text.as_str()
        };
        let merged_reply_to = m.reply_to_key.as_deref().or(old.reply_to_key.as_deref());
        let merged_fwd = if incoming_is_recall {
            old.forwarded_json.as_deref()
        } else {
            m.forwarded_json.as_deref().or(old.forwarded_json.as_deref())
        };
        let preserve_raw = incoming_is_recall || m.raw_json.len() <= 2;

        // If a MediaUpgrade placeholder arrived before the main message (`sent_ts == 0`), backfill
        // the true timestamp, sort_seq, msg_type, and sub_type once the real message arrives.
        let backfill_shell = old.sent_ts == 0 && m.sent_ts > 0;
        let merged_sent_ts = if backfill_shell { m.sent_ts } else { old.sent_ts };
        let merged_sort_seq = if old.sort_seq == 0 && m.sort_seq > 0 {
            m.sort_seq
        } else {
            old.sort_seq
        };
        let merged_msg_type = if backfill_shell { m.msg_type } else { old.msg_type };
        let merged_sub_type = if backfill_shell { m.sub_type } else { old.sub_type };

        // Only read/update cold `message_raw` when an actual non-trivial raw payload arrived
        // (never rewrite cold XML on server_id backfill, recall toggles, or identical re-ingest).
        let (raw_changed, merged_meta) = if preserve_raw {
            (false, old.meta_json.clone())
        } else {
            let existing_raw = load_single_message_raw_tx(tx, old.id, &old.raw_json)?;
            if m.raw_json == existing_raw {
                (false, old.meta_json.clone())
            } else {
                let next_meta = extract_message_meta(
                    merged_msg_type,
                    merged_sub_type,
                    &m.raw_json,
                    merged_text,
                )
                .or_else(|| old.meta_json.clone());
                (true, next_meta)
            }
        };

        let sender_changed = merged_sender != old.sender;
        let text_changed = merged_text != old.text;
        let forwarded_changed = merged_fwd != old.forwarded_json.as_deref();
        let sent_ts_changed = merged_sent_ts != old.sent_ts;
        let sort_seq_changed = merged_sort_seq != old.sort_seq;
        let search_changed =
            sender_changed || text_changed || forwarded_changed || sent_ts_changed || sort_seq_changed;

        if raw_changed {
            let compressed = compress_raw_json(&m.raw_json)?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_raw (message_id, raw_zstd) VALUES (?1, ?2)
                 ON CONFLICT(message_id) DO UPDATE SET raw_zstd = excluded.raw_zstd",
            )?;
            stmt.execute(params![old.id, compressed])?;
        }

        let fields: [ColumnChange<'_>; 15] = [
            ("msg_key", merged_msg_key != old.msg_key, &merged_msg_key),
            (
                "source_key",
                merged_source_key != old.source_key,
                &merged_source_key,
            ),
            (
                "server_id",
                merged_server_id != old.server_id,
                &merged_server_id,
            ),
            ("sender", sender_changed, &merged_sender),
            ("outgoing", merged_outgoing != old.outgoing, &merged_outgoing),
            ("msg_type", merged_msg_type != old.msg_type, &merged_msg_type),
            ("sub_type", merged_sub_type != old.sub_type, &merged_sub_type),
            ("sent_ts", sent_ts_changed, &merged_sent_ts),
            ("sort_seq", sort_seq_changed, &merged_sort_seq),
            ("recalled", merged_recalled != old.recalled, &merged_recalled),
            ("text", text_changed, &merged_text),
            (
                "reply_to_key",
                merged_reply_to != old.reply_to_key.as_deref(),
                &merged_reply_to,
            ),
            ("forwarded_json", forwarded_changed, &merged_fwd),
            ("meta_json", merged_meta != old.meta_json, &merged_meta),
            ("raw_json", raw_changed && !old.raw_json.is_empty(), &""),
        ];
        update_changed_columns(
            tx,
            "messages",
            &fields,
            "id = ?",
            &[&old.id],
            Some(now),
        )?;
        (old.id, search_changed)
    } else {
        let meta_json = extract_message_meta(m.msg_type, m.sub_type, &m.raw_json, &resolved_text);
        let msg_id = {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO messages (
                   msg_key, source_key, room_id, sender, server_id, msg_type, sub_type,
                   sent_ts, sort_seq, outgoing, recalled, text, reply_to_key, forwarded_json,
                   meta_json, raw_json, updated_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, '', ?16)",
            )?;
            stmt.execute(params![
                m.msg_key,
                insert_source_key,
                m.room_id,
                m.sender,
                m.server_id,
                m.msg_type,
                m.sub_type,
                m.sent_ts,
                m.sort_seq,
                m.outgoing as i64,
                m.recalled as i64,
                resolved_text.as_ref(),
                m.reply_to_key,
                m.forwarded_json,
                meta_json,
                now
            ])?;
            tx.last_insert_rowid()
        };
        if m.raw_json.len() > 2 {
            let compressed = compress_raw_json(&m.raw_json)?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_raw (message_id, raw_zstd) VALUES (?1, ?2)",
            )?;
            stmt.execute(params![msg_id, compressed])?;
        }
        (msg_id, false)
    };

    let mut attachment_search_changed = false;
    for att in &m.attachments {
        attachment_search_changed |= upsert_attachment_tx(tx, msg_id, att, blocked_blobs)?;
    }
    if !inserted && (search_dirty || attachment_search_changed) {
        enqueue_dirty_tx(tx, "message", msg_id, "upsert")?;
    }

    // Handle independent recall notice (msg_type = 10002 with <revokemsg><newmsgid>).
    if let Some(target_srv) = recall_target {
        let _ = mark_recalled_by_server_id_tx(tx, &m.room_id, target_srv, now)?;
    }

    Ok(inserted.then_some(msg_id))
}

pub(super) fn mark_recalled_by_server_id_tx(
    tx: &Transaction<'_>,
    room_id: &str,
    server_id: i64,
    now: i64,
) -> Result<bool> {
    let msg_key = format!("srv:{room_id}:{server_id}");
    let target: Option<i64> = {
        let mut stmt = tx.prepare_cached("SELECT id FROM messages WHERE msg_key = ?1")?;
        stmt.query_row(params![msg_key], |r| r.get(0)).optional()?
    };
    let Some(id) = target else {
        return Ok(false);
    };
    let changed = {
        let mut stmt = tx.prepare_cached(
            "UPDATE messages SET recalled = 1, updated_ms = ?1 WHERE id = ?2 AND recalled = 0",
        )?;
        stmt.execute(params![now, id])?
    };
    // `recalled` is not indexed in Tantivy (build_message_document), so toggling it must not
    // enqueue a redundant index_dirty rewrite.
    Ok(changed > 0)
}

pub(super) fn extract_recall_newmsgid(msg_type: i64, raw_json: &str, text: &str) -> Option<i64> {
    if msg_type != 10002 && msg_type != 10000 {
        return None;
    }
    for haystack in [raw_json, text] {
        if let Some(start) = haystack.find("<newmsgid>") {
            let rest = &haystack[start + "<newmsgid>".len()..];
            if let Some(end) = rest.find("</newmsgid>") {
                let inner = rest[..end].trim();
                let inner = inner
                    .strip_prefix("<![CDATA[")
                    .and_then(|s| s.strip_suffix("]]>"))
                    .unwrap_or(inner)
                    .trim();
                if let Ok(v) = inner.parse::<i64>() {
                    if v > 0 {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

pub(super) fn quality_rank(q: &str) -> u8 {
    match q {
        "original" => 2,
        "thumb" => 1,
        _ => 0,
    }
}

type ColumnChange<'a> = (&'static str, bool, &'a dyn rusqlite::ToSql);

/// Keep unchanged indexed columns out of SET, so SQLite does not rewrite their indexes.
fn update_changed_columns(
    tx: &Transaction<'_>,
    table: &'static str,
    fields: &[ColumnChange<'_>],
    key: &'static str,
    key_binds: &[&dyn rusqlite::ToSql],
    updated_ms: Option<i64>,
) -> Result<()> {
    let mut changed = fields.iter().filter(|(_, changed, _)| *changed);
    let Some((column, _, value)) = changed.next() else {
        return Ok(());
    };
    let mut sql = format!("UPDATE {table} SET {column} = ?");
    let mut binds = Vec::with_capacity(fields.len() + key_binds.len() + 1);
    binds.push(*value);
    for (column, _, value) in changed {
        sql.push_str(", ");
        sql.push_str(column);
        sql.push_str(" = ?");
        binds.push(*value);
    }
    if let Some(now) = &updated_ms {
        sql.push_str(", updated_ms = ?");
        binds.push(now);
    }
    sql.push_str(" WHERE ");
    sql.push_str(key);
    binds.extend_from_slice(key_binds);
    tx.prepare_cached(&sql)?.execute(binds.as_slice())?;
    Ok(())
}

struct BlobReuseMeta {
    status: String,
    bytes: i64,
    has_ocr: bool,
}

fn load_blob_reuse_meta_tx(tx: &Transaction<'_>, sha: &str) -> Result<Option<BlobReuseMeta>> {
    let mut stmt = tx.prepare_cached(
        "SELECT status, COALESCE(bytes, 0),
                CASE WHEN ocr_text IS NOT NULL AND length(trim(ocr_text)) > 0 THEN 1 ELSE 0 END
         FROM blobs WHERE sha256 = ?1",
    )?;
    stmt.query_row([sha], |r| {
        Ok(BlobReuseMeta {
            status: r.get(0)?,
            bytes: r.get(1)?,
            has_ocr: r.get::<_, i64>(2)? != 0,
        })
    })
    .optional()
    .map_err(Into::into)
}

struct ReusableImageOriginal {
    sha256: String,
    width: Option<i64>,
    height: Option<i64>,
}

/// Find the largest `present` `original` image blob already archived for the given `thumb_sha256`
/// (excluding tiny `< MIN_REUSE_THUMB_BYTES` placeholder thumbnails and blocklisted blobs).
fn find_reusable_original_for_thumb_tx(
    tx: &Transaction<'_>,
    thumb_sha: &str,
    blocked_blobs: &BTreeSet<String>,
) -> Result<Option<ReusableImageOriginal>> {
    let mut stmt = tx.prepare_cached(
        "SELECT ma.blob_sha256, ma.width, ma.height
         FROM message_attachments ma
         JOIN blobs ob ON ob.sha256 = ma.blob_sha256
         JOIN blobs tb ON tb.sha256 = ma.thumb_sha256
         WHERE ma.thumb_sha256 = ?1
           AND ma.role = 'image'
           AND ma.quality = 'original'
           AND ma.blob_sha256 IS NOT NULL
           AND ma.blob_sha256 != ?1
           AND ob.status = 'present'
           AND COALESCE(tb.bytes, 0) >= ?2
         ORDER BY COALESCE(ob.bytes, 0) DESC, ma.blob_sha256 ASC
         LIMIT 8",
    )?;
    let mut rows = stmt.query(params![thumb_sha, MIN_REUSE_THUMB_BYTES])?;
    while let Some(r) = rows.next()? {
        let sha: String = r.get(0)?;
        if !blocked_blobs.contains(&sha) {
            return Ok(Some(ReusableImageOriginal {
                sha256: sha,
                width: r.get(1)?,
                height: r.get(2)?,
            }));
        }
    }
    Ok(None)
}

/// Propagate a newly archived `present` `original` image blob to sibling messages that share the
/// exact same `thumb_sha256` and currently hold only a thumbnail, a non-present blob, or a smaller
/// mid-res original (never touching user-purged blobs or tiny `< MIN_REUSE_THUMB_BYTES` thumbs).
fn propagate_image_original_to_siblings_tx(
    tx: &Transaction<'_>,
    origin_msg_id: i64,
    origin_slot: &str,
    thumb_sha: &str,
    orig_sha: &str,
    width: Option<i64>,
    height: Option<i64>,
) -> Result<()> {
    let Some(orig_meta) = load_blob_reuse_meta_tx(tx, orig_sha)? else {
        return Ok(());
    };
    if orig_meta.status != "present" {
        return Ok(());
    }
    let Some(thumb_meta) = load_blob_reuse_meta_tx(tx, thumb_sha)? else {
        return Ok(());
    };
    if thumb_meta.bytes < MIN_REUSE_THUMB_BYTES {
        return Ok(());
    }

    let siblings: Vec<(i64, String, bool)> = {
        let mut stmt = tx.prepare_cached(
            "WITH cand(message_id, slot) AS (
                 SELECT message_id, slot FROM message_attachments
                 WHERE thumb_sha256 = ?1 AND role = 'image'
                 UNION
                 SELECT message_id, slot FROM message_attachments
                 WHERE blob_sha256 = ?1 AND role = 'image' AND quality != 'original'
             )
             SELECT ma.message_id, ma.slot,
                    CASE WHEN ob.ocr_text IS NOT NULL AND length(trim(ob.ocr_text)) > 0 THEN 1 ELSE 0 END
             FROM cand
             JOIN message_attachments ma
               ON ma.message_id = cand.message_id AND ma.slot = cand.slot
             LEFT JOIN blobs ob ON ob.sha256 = ma.blob_sha256
             WHERE NOT (ma.message_id = ?2 AND ma.slot = ?3)
               AND COALESCE(ob.status, '') != 'purged'
               AND (
                    ma.quality != 'original'
                 OR COALESCE(ob.status, '') != 'present'
                 OR (ma.blob_sha256 IS NOT ?4 AND COALESCE(ob.bytes, 0) < ?5)
               )",
        )?;
        let rows = stmt.query_map(
            params![
                thumb_sha,
                origin_msg_id,
                origin_slot,
                orig_sha,
                orig_meta.bytes
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0)),
        )?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };

    if siblings.is_empty() {
        return Ok(());
    }

    let mut upd = tx.prepare_cached(
        "UPDATE message_attachments
         SET quality = 'original',
             blob_sha256 = ?1,
             thumb_sha256 = ?2,
             width = COALESCE(?3, width),
             height = COALESCE(?4, height)
         WHERE message_id = ?5 AND slot = ?6",
    )?;
    let mut dirtied_msgs: HashSet<i64> = HashSet::new();
    for (sib_msg_id, sib_slot, sib_old_has_ocr) in siblings {
        upd.execute(params![
            orig_sha, thumb_sha, width, height, sib_msg_id, sib_slot
        ])?;
        if (orig_meta.has_ocr || sib_old_has_ocr) && dirtied_msgs.insert(sib_msg_id) {
            enqueue_dirty_tx(tx, "message", sib_msg_id, "upsert")?;
        }
    }
    Ok(())
}

/// Returns whether the attachment changed the message's search inputs.
fn upsert_attachment_tx(
    tx: &Transaction<'_>,
    message_id: i64,
    att: &AttachmentInput,
    blocked_blobs: &BTreeSet<String>,
) -> Result<bool> {
    let raw_blob_sha = att
        .blob_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let raw_thumb_sha = att
        .thumb_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let raw_q = match att.quality.as_str() {
        "original" | "thumb" | "none" => att.quality.as_str(),
        _ => "none",
    };

    // Direction 1: if an incoming image only has a thumbnail, reuse the largest `present`
    // original already archived under the same `thumb_sha256` in another message/room.
    let mut reused_orig: Option<String> = None;
    let mut effective_q = raw_q;
    let mut effective_thumb = raw_thumb_sha;
    let mut effective_w = att.width;
    let mut effective_h = att.height;
    if att.role == "image" && raw_q == "thumb" {
        if let Some(tsha) = raw_thumb_sha.or(raw_blob_sha) {
            if let Some(reused) =
                find_reusable_original_for_thumb_tx(tx, tsha, blocked_blobs)?
            {
                reused_orig = Some(reused.sha256);
                effective_q = "original";
                effective_thumb = Some(tsha);
                effective_w = effective_w.or(reused.width);
                effective_h = effective_h.or(reused.height);
            }
        }
    }
    let effective_blob: Option<&str> = reused_orig.as_deref().or(raw_blob_sha);

    type ExistingAtt = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let existing: Option<ExistingAtt> = {
        let mut stmt = tx.prepare_cached(
            "SELECT quality, blob_sha256, thumb_sha256, filename, duration_ms, width, height
             FROM message_attachments WHERE message_id = ?1 AND slot = ?2",
        )?;
        stmt.query_row(params![message_id, att.slot], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .optional()?
    };

    let (final_q, final_blob, final_thumb, final_w, final_h, should_propagate, search_changed) =
        if let Some((old_q, old_blob, old_thumb, old_fname, old_dur, old_w, old_h)) = existing {
            let old_meta = match old_blob.as_deref() {
                Some(sha) => load_blob_reuse_meta_tx(tx, sha)?,
                None => None,
            };
            let old_is_purged = old_meta.as_ref().is_some_and(|m| m.status == "purged");
            let new_rank = quality_rank(effective_q);
            let old_rank = quality_rank(&old_q);

            let replace_blob = if old_is_purged || effective_blob.is_none() {
                false
            } else if new_rank > old_rank {
                true
            } else if new_rank == old_rank {
                match (old_blob.as_deref(), effective_blob) {
                    (None, Some(_)) => true,
                    (Some(ob), Some(nb)) if ob == nb => false,
                    (Some(_), Some(nb)) if effective_q == "original" => {
                        // Guard against downgrading an HD original with a smaller mid-res `.dat`
                        // or missing blob, while allowing a larger `_h.dat` HD original to upgrade.
                        let new_meta = load_blob_reuse_meta_tx(tx, nb)?;
                        match (old_meta.as_ref(), new_meta.as_ref()) {
                            (Some(om), Some(nm)) => {
                                if om.status == "present" && nm.status != "present" {
                                    false
                                } else if om.status != "present" && nm.status == "present" {
                                    true
                                } else {
                                    nm.bytes > om.bytes
                                }
                            }
                            _ => false,
                        }
                    }
                    (Some(_), Some(_)) => true,
                    _ => false,
                }
            } else {
                false
            };

            let final_q = if !old_is_purged && new_rank > old_rank {
                effective_q
            } else {
                old_q.as_str()
            };
            let final_blob = if replace_blob {
                effective_blob
            } else {
                old_blob.as_deref()
            };
            let final_thumb = effective_thumb.or(old_thumb.as_deref());
            let final_fname = old_fname.as_deref().or(att.filename.as_deref());
            let final_dur = old_dur.or(att.duration_ms);
            let blob_changed = final_blob != old_blob.as_deref();
            let thumb_changed = final_thumb != old_thumb.as_deref();
            let filename_changed = final_fname != old_fname.as_deref();
            let final_w = if blob_changed {
                effective_w.or(old_w)
            } else {
                old_w.or(effective_w)
            };
            let final_h = if blob_changed {
                effective_h.or(old_h)
            } else {
                old_h.or(effective_h)
            };

            let fields: [ColumnChange<'_>; 7] = [
                ("quality", final_q != old_q, &final_q),
                ("blob_sha256", blob_changed, &final_blob),
                ("thumb_sha256", thumb_changed, &final_thumb),
                ("filename", filename_changed, &final_fname),
                ("duration_ms", final_dur != old_dur, &final_dur),
                ("width", final_w != old_w, &final_w),
                ("height", final_h != old_h, &final_h),
            ];
            update_changed_columns(
                tx,
                "message_attachments",
                &fields,
                "message_id = ? AND slot = ?",
                &[&message_id, &att.slot],
                None,
            )?;
            (
                final_q.to_string(),
                final_blob.map(str::to_string),
                final_thumb.map(str::to_string),
                final_w,
                final_h,
                blob_changed || thumb_changed,
                blob_changed || filename_changed,
            )
        } else {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_attachments (
                   message_id, slot, role, quality, blob_sha256, thumb_sha256,
                   filename, duration_ms, width, height
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            stmt.execute(params![
                message_id,
                att.slot,
                att.role,
                effective_q,
                effective_blob,
                effective_thumb,
                att.filename,
                att.duration_ms,
                effective_w,
                effective_h
            ])?;
            (
                effective_q.to_string(),
                effective_blob.map(str::to_string),
                effective_thumb.map(str::to_string),
                effective_w,
                effective_h,
                true,
                true,
            )
        };

    // Direction 2: whenever an `original` image blob lands (or upgrades to a larger HD original),
    // automatically upgrade sibling messages sharing the same `thumb_sha256`.
    if should_propagate && att.role == "image" && final_q == "original" {
        if let (Some(orig_sha), Some(tsha)) = (final_blob.as_deref(), final_thumb.as_deref()) {
            if orig_sha != tsha {
                propagate_image_original_to_siblings_tx(
                    tx,
                    message_id,
                    &att.slot,
                    tsha,
                    orig_sha,
                    final_w,
                    final_h,
                )?;
            }
        }
    }

    Ok(search_changed)
}

pub(super) fn article_state_rank(s: &str) -> u8 {
    match s {
        "complete" => 4,
        "partial" => 3,
        "blocked" | "deleted" => 2,
        "failed" => 1,
        _ => 0,
    }
}

pub(super) fn upsert_article_tx(
    tx: &Transaction<'_>,
    a: &ArticleInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<(i64, Option<(String, i64)>)> {
    let html_sha = a
        .html_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let filtered_assets: BTreeMap<String, String> = a
        .assets
        .iter()
        .filter(|(_, v)| !blocked_blobs.contains(v.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    type ExistingArticle = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
        Option<String>,
        String,
        Option<i64>,
    );
    let existing: Option<ExistingArticle> = tx
        .query_row(
            "SELECT id, publisher_name, title, author, published_ts, capture_state,
                    html_sha256, body_text, captured_ms
             FROM articles WHERE canonical_key = ?1",
            [&a.canonical_key],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            },
        )
        .optional()?;

    let (article_id, article_changed) = if let Some((
        id,
        old_pub,
        old_title,
        old_author,
        old_pub_ts,
        old_state,
        old_html_sha,
        old_body,
        old_captured_ms,
    )) = existing
    {
        let allow_overwrite = a.force
            || (old_state != "complete"
                && article_state_rank(&a.capture_state) >= article_state_rank(&old_state));

        if allow_overwrite {
            let assets_changed = insert_article_assets_tx(tx, id, &filtered_assets)?;
            let new_pub = a.publisher_name.as_deref().or(old_pub.as_deref());
            let new_title = a.title.as_deref().or(old_title.as_deref());
            let new_author = a.author.as_deref().or(old_author.as_deref());
            let new_pub_ts = a.published_ts.or(old_pub_ts);
            let new_html = html_sha.or(old_html_sha.as_deref());
            let new_body = if !a.body_text.is_empty() {
                a.body_text.as_str()
            } else {
                old_body.as_str()
            };
            let pub_changed = new_pub != old_pub.as_deref();
            let title_changed = new_title != old_title.as_deref();
            let author_changed = new_author != old_author.as_deref();
            let pub_ts_changed = new_pub_ts != old_pub_ts;
            let body_changed = new_body != old_body;
            let state_changed = a.capture_state != old_state;
            let html_changed = new_html != old_html_sha.as_deref();

            let searchable_changed =
                pub_changed || title_changed || author_changed || pub_ts_changed || body_changed;
            let row_changed = searchable_changed || state_changed || html_changed;
            if row_changed || assets_changed {
                let captured_ms = if a.capture_state == "complete" || a.capture_state == "partial" {
                    Some(now)
                } else {
                    old_captured_ms
                };
                let captured_changed = captured_ms != old_captured_ms;
                let fields: [ColumnChange<'_>; 8] = [
                    ("publisher_name", pub_changed, &new_pub),
                    ("title", title_changed, &new_title),
                    ("author", author_changed, &new_author),
                    ("published_ts", pub_ts_changed, &new_pub_ts),
                    ("capture_state", state_changed, &a.capture_state),
                    ("html_sha256", html_changed, &new_html),
                    ("body_text", body_changed, &new_body),
                    ("captured_ms", captured_changed, &captured_ms),
                ];
                if row_changed || captured_changed {
                    update_changed_columns(tx, "articles", &fields, "id = ?", &[&id], Some(now))?;
                } else {
                    // Only `article_assets` rows were added; bump `updated_ms` without rewriting
                    // unchanged columns or overflow `body_text` pages.
                    tx.prepare_cached("UPDATE articles SET updated_ms = ?1 WHERE id = ?2")?
                        .execute(params![now, id])?;
                }
            }
            (id, searchable_changed)
        } else {
            // Keep complete body/HTML protected; still backfill missing metadata if helpful.
            let new_pub = old_pub.as_deref().or(a.publisher_name.as_deref());
            let new_title = old_title.as_deref().or(a.title.as_deref());
            let new_author = old_author.as_deref().or(a.author.as_deref());
            let new_pub_ts = old_pub_ts.or(a.published_ts);
            let pub_changed = new_pub != old_pub.as_deref();
            let title_changed = new_title != old_title.as_deref();
            let author_changed = new_author != old_author.as_deref();
            let pub_ts_changed = new_pub_ts != old_pub_ts;
            let changed = pub_changed || title_changed || author_changed || pub_ts_changed;
            if changed {
                let fields: [ColumnChange<'_>; 4] = [
                    ("publisher_name", pub_changed, &new_pub),
                    ("title", title_changed, &new_title),
                    ("author", author_changed, &new_author),
                    ("published_ts", pub_ts_changed, &new_pub_ts),
                ];
                update_changed_columns(tx, "articles", &fields, "id = ?", &[&id], None)?;
            }
            (id, changed)
        }
    } else {
        let captured_ms = if a.capture_state == "complete" || a.capture_state == "partial" {
            Some(now)
        } else {
            None
        };
        tx.execute(
            "INSERT INTO articles (
               canonical_key, publisher_id, publisher_name, title, author, published_ts,
               canonical_url, capture_state, html_sha256, body_text, captured_ms, updated_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                a.canonical_key,
                a.publisher_id,
                a.publisher_name,
                a.title,
                a.author,
                a.published_ts,
                a.canonical_url,
                a.capture_state,
                html_sha,
                a.body_text,
                captured_ms,
                now
            ],
        )?;
        let new_id = tx.last_insert_rowid();
        if !filtered_assets.is_empty() {
            insert_article_assets_tx(tx, new_id, &filtered_assets)?;
        }
        (new_id, true)
    };

    let mut unresolved_ref = None;
    if let Some(ref_key) = &a.ref_msg_key {
        let msg_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, room_id FROM messages WHERE msg_key = ?1",
                [ref_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((mid, m_room_id)) = msg_row {
            tx.execute(
                "INSERT OR IGNORE INTO article_refs (article_id, message_id, item_index, room_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![article_id, mid, a.ref_item_index, m_room_id],
            )?;
        } else {
            unresolved_ref = Some((ref_key.clone(), a.ref_item_index));
        }
    }

    if article_changed {
        sync_article_fts_tx(tx, article_id)?;
    }
    Ok((article_id, unresolved_ref))
}

pub(super) fn upsert_statement_tx(tx: &Transaction<'_>, s: &StatementInput, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO statements (blob_sha256, source, period_start, period_end, filename, imported_ms, note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(blob_sha256) DO UPDATE SET
           period_start = COALESCE(excluded.period_start, statements.period_start),
           period_end = COALESCE(excluded.period_end, statements.period_end),
           filename = COALESCE(excluded.filename, statements.filename),
           note = COALESCE(excluded.note, statements.note)
         WHERE
           statements.period_start IS NOT COALESCE(excluded.period_start, statements.period_start)
           OR statements.period_end IS NOT COALESCE(excluded.period_end, statements.period_end)
           OR statements.filename IS NOT COALESCE(excluded.filename, statements.filename)
           OR statements.note IS NOT COALESCE(excluded.note, statements.note)",
        params![
            s.blob_sha256,
            s.source,
            s.period_start,
            s.period_end,
            s.filename,
            now,
            s.note
        ],
    )?;
    Ok(())
}


/// Monotonically merge `moments.media_json` arrays so rescanning `sns.db` after WeChat evicts
/// local `cache/*/Sns/` never wipes out previously archived `blob_sha256` references.
pub(super) fn merge_moment_media_json(old_json: Option<&str>, new_json: Option<&str>) -> Option<String> {
    let Some(new_str) = new_json else {
        return old_json.map(str::to_string);
    };
    let Some(old_str) = old_json else {
        return Some(new_str.to_string());
    };
    if old_str == new_str {
        return Some(old_str.to_string());
    }
    let (Ok(old_arr), Ok(mut new_arr)) = (
        serde_json::from_str::<Vec<serde_json::Value>>(old_str),
        serde_json::from_str::<Vec<serde_json::Value>>(new_str),
    ) else {
        return Some(new_str.to_string());
    };
    if old_arr.is_empty() {
        return Some(new_str.to_string());
    }

    let mut by_md5: HashMap<String, &serde_json::Value> = HashMap::new();
    let mut by_url: HashMap<String, &serde_json::Value> = HashMap::new();
    for item in &old_arr {
        if let Some(md5) = item
            .get("md5")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            by_md5.entry(md5.to_string()).or_insert(item);
        }
        if let Some(url) = item
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            by_url.entry(url.to_string()).or_insert(item);
        }
    }

    let new_len = new_arr.len();
    for (idx, item) in new_arr.iter_mut().enumerate() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let matched_old = obj
            .get("md5")
            .and_then(|v| v.as_str())
            .and_then(|m| by_md5.get(m).copied())
            .or_else(|| {
                obj.get("url")
                    .and_then(|v| v.as_str())
                    .and_then(|u| by_url.get(u).copied())
            })
            .or_else(|| {
                if old_arr.len() == new_len {
                    old_arr.get(idx)
                } else {
                    None
                }
            });
        let Some(old_obj) = matched_old.and_then(|v| v.as_object()) else {
            continue;
        };
        for field in ["blob_sha256", "md5", "url", "thumb_url"] {
            let missing_in_new = obj
                .get(field)
                .and_then(|v| v.as_str())
                .map(|s| s.is_empty())
                .unwrap_or(true);
            if missing_in_new {
                if let Some(old_val) = old_obj.get(field).filter(|v| {
                    v.as_str().map(|s| !s.is_empty()).unwrap_or(false)
                }) {
                    obj.insert(field.to_string(), old_val.clone());
                }
            }
        }
    }

    serde_json::to_string(&new_arr)
        .ok()
        .or_else(|| Some(new_str.to_string()))
}

fn filter_moment_media_json(
    tx: &Transaction<'_>,
    media_json: Option<&str>,
    blocked_blobs: &BTreeSet<String>,
) -> Result<Option<String>> {
    let Some(raw) = media_json else {
        return Ok(None);
    };
    let Ok(mut arr) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Ok(Some(raw.to_string()));
    };
    let mut is_purged = tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE sha256 = ?1 AND status = 'purged')",
    )?;
    let mut changed = false;
    for item in &mut arr {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let blocked = obj
            .get("blob_sha256")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|sha| {
                if blocked_blobs.contains(sha) {
                    Ok(true)
                } else {
                    is_purged.query_row([sha], |r| r.get::<_, bool>(0))
                }
            })
            .transpose()?
            .unwrap_or(false);
        if blocked {
            obj.remove("blob_sha256");
            changed = true;
        }
    }
    if !changed {
        return Ok(Some(raw.to_string()));
    }
    Ok(Some(
        serde_json::to_string(&arr).unwrap_or_else(|_| raw.to_string()),
    ))
}

pub(super) fn upsert_moment_tx(
    tx: &Transaction<'_>,
    m: &MomentInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<i64> {
    let incoming_media = filter_moment_media_json(tx, m.media_json.as_deref(), blocked_blobs)?;
    type ExistingMoment = (
        i64,
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );
    let existing: Option<ExistingMoment> = {
        let mut stmt = tx.prepare_cached(
            "SELECT id, author, posted_ts, text, location, link_title, link_url,
                    media_json, likes_json, comments_json, raw_xml
             FROM moments WHERE tid = ?1",
        )?;
        stmt.query_row([&m.tid], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        })
        .optional()?
    };
    let (id, changed) = if let Some((
        id,
        old_author,
        old_ts,
        old_text,
        old_loc,
        old_link_title,
        old_link_url,
        old_media,
        old_likes,
        old_comments,
        old_raw_xml,
    )) = existing
    {
        let new_author = if !m.author.is_empty() {
            m.author.as_str()
        } else {
            old_author.as_str()
        };
        let new_ts = if m.posted_ts > 0 { m.posted_ts } else { old_ts };
        let new_text = if !m.text.is_empty() {
            m.text.as_str()
        } else {
            old_text.as_str()
        };
        let new_loc = m.location.as_deref().or(old_loc.as_deref());
        let new_link_title = m.link_title.as_deref().or(old_link_title.as_deref());
        let new_link_url = m.link_url.as_deref().or(old_link_url.as_deref());
        let merged_media =
            merge_moment_media_json(old_media.as_deref(), incoming_media.as_deref());
        let new_media = filter_moment_media_json(tx, merged_media.as_deref(), blocked_blobs)?;
        let new_likes = m.likes_json.as_deref().or(old_likes.as_deref());
        let new_comments = m.comments_json.as_deref().or(old_comments.as_deref());
        let new_raw_xml = if !m.raw_xml.is_empty() {
            m.raw_xml.as_str()
        } else {
            old_raw_xml.as_str()
        };

        let author_changed = new_author != old_author;
        let ts_changed = new_ts != old_ts;
        let text_changed = new_text != old_text;
        let loc_changed = new_loc != old_loc.as_deref();
        let link_title_changed = new_link_title != old_link_title.as_deref();
        let link_url_changed = new_link_url != old_link_url.as_deref();
        let media_changed = new_media != old_media;
        let likes_changed = new_likes != old_likes.as_deref();
        let comments_changed = new_comments != old_comments.as_deref();
        let raw_xml_changed = new_raw_xml != old_raw_xml;

        let searchable_changed =
            text_changed || loc_changed || link_title_changed || comments_changed;
        let fields: [ColumnChange<'_>; 10] = [
            ("author", author_changed, &new_author),
            ("posted_ts", ts_changed, &new_ts),
            ("text", text_changed, &new_text),
            ("location", loc_changed, &new_loc),
            ("link_title", link_title_changed, &new_link_title),
            ("link_url", link_url_changed, &new_link_url),
            ("media_json", media_changed, &new_media),
            ("likes_json", likes_changed, &new_likes),
            ("comments_json", comments_changed, &new_comments),
            ("raw_xml", raw_xml_changed, &new_raw_xml),
        ];
        update_changed_columns(tx, "moments", &fields, "id = ?", &[&id], Some(now))?;
        if media_changed {
            sync_moment_media_tx(tx, id, new_media.as_deref())?;
        }
        (id, searchable_changed)
    } else {
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO moments (
                   tid, author, posted_ts, text, location, link_title, link_url,
                   media_json, likes_json, comments_json, raw_xml, updated_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            stmt.execute(params![
                m.tid,
                m.author,
                m.posted_ts,
                m.text,
                m.location,
                m.link_title,
                m.link_url,
                incoming_media,
                m.likes_json,
                m.comments_json,
                m.raw_xml,
                now
            ])?;
        }
        let new_id = tx.last_insert_rowid();
        if incoming_media.is_some() {
            sync_moment_media_tx(tx, new_id, incoming_media.as_deref())?;
        }
        (new_id, true)
    };
    if changed {
        sync_moment_fts_tx(tx, id)?;
    }
    Ok(id)
}

pub(super) fn upsert_transfer_tx(tx: &Transaction<'_>, t: &TransferInput, now: i64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO transfers (
           transfer_id, kind, room_id, payer, receiver, server_id,
           status_code, begin_ts, modified_ts, raw_json, updated_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(transfer_id) DO UPDATE SET
           room_id = COALESCE(excluded.room_id, transfers.room_id),
           payer = COALESCE(excluded.payer, transfers.payer),
           receiver = COALESCE(excluded.receiver, transfers.receiver),
           server_id = COALESCE(excluded.server_id, transfers.server_id),
           status_code = COALESCE(excluded.status_code, transfers.status_code),
           begin_ts = COALESCE(excluded.begin_ts, transfers.begin_ts),
           modified_ts = CASE
             WHEN transfers.modified_ts IS NULL THEN excluded.modified_ts
             WHEN excluded.modified_ts IS NULL THEN transfers.modified_ts
             ELSE MAX(transfers.modified_ts, excluded.modified_ts)
           END,
           raw_json = COALESCE(excluded.raw_json, transfers.raw_json),
           updated_ms = excluded.updated_ms
         WHERE
           transfers.room_id IS NOT COALESCE(excluded.room_id, transfers.room_id)
           OR transfers.payer IS NOT COALESCE(excluded.payer, transfers.payer)
           OR transfers.receiver IS NOT COALESCE(excluded.receiver, transfers.receiver)
           OR transfers.server_id IS NOT COALESCE(excluded.server_id, transfers.server_id)
           OR transfers.status_code IS NOT COALESCE(excluded.status_code, transfers.status_code)
           OR transfers.begin_ts IS NOT COALESCE(excluded.begin_ts, transfers.begin_ts)
           OR transfers.modified_ts IS NOT (CASE
             WHEN transfers.modified_ts IS NULL THEN excluded.modified_ts
             WHEN excluded.modified_ts IS NULL THEN transfers.modified_ts
             ELSE MAX(transfers.modified_ts, excluded.modified_ts)
           END)
           OR transfers.raw_json IS NOT COALESCE(excluded.raw_json, transfers.raw_json)",
    )?;
    stmt.execute(params![
        t.transfer_id,
        t.kind,
        t.room_id,
        t.payer,
        t.receiver,
        t.server_id,
        t.status_code,
        t.begin_ts,
        t.modified_ts,
        t.raw_json,
        now
    ])?;
    Ok(())
}

pub(super) fn upsert_room_members_tx(tx: &Transaction<'_>, rm: &RoomMembersInput, now: i64) -> Result<()> {
    if rm.members.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO room_members (room_id, member_id, display_name, updated_ms)
         VALUES (?1, ?2, NULLIF(?3, ''), ?4)
         ON CONFLICT(room_id, member_id) DO UPDATE SET
           display_name = COALESCE(excluded.display_name, room_members.display_name),
           updated_ms = excluded.updated_ms
         WHERE room_members.display_name IS NOT COALESCE(excluded.display_name, room_members.display_name)",
    )?;
    for (member_id, disp) in &rm.members {
        if member_id.is_empty() {
            continue;
        }
        stmt.execute(params![
            rm.room_id,
            member_id,
            disp.as_deref().unwrap_or(""),
            now
        ])?;
    }
    Ok(())
}

/// Upsert session metadata (`is_hidden`, `draft`) from WeChat `session.db`.
/// `contacts.pinned_ts` is intentionally untouched here because conversation pinning is
/// managed exclusively from the Web UI via `set_room_pinned`.
pub(super) fn upsert_session_meta_tx(tx: &Transaction<'_>, sm: &SessionMetaInput, now: i64) -> Result<()> {
    let kind = infer_room_kind(&sm.room_id);
    tx.execute(
        "INSERT INTO contacts (handle, kind, is_hidden, draft, updated_ms)
         VALUES (?1, ?2, ?3, NULLIF(?4, ''), ?5)
         ON CONFLICT(handle) DO UPDATE SET
           is_hidden = ?3,
           draft = NULLIF(?4, ''),
           updated_ms = excluded.updated_ms
         WHERE
           contacts.is_hidden IS NOT ?3
           OR contacts.draft IS NOT NULLIF(?4, '')",
        params![
            sm.room_id,
            kind,
            sm.is_hidden as i64,
            sm.draft.as_deref().unwrap_or(""),
            now
        ],
    )?;
    Ok(())
}

pub(super) fn upsert_friend_request_tx(tx: &Transaction<'_>, fr: &FriendRequestInput, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO friend_requests (username, req_type, ts, content, is_sender, scene, remark, labels_json, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(username, ts) DO UPDATE SET
           content = COALESCE(excluded.content, friend_requests.content),
           remark = COALESCE(excluded.remark, friend_requests.remark),
           labels_json = COALESCE(excluded.labels_json, friend_requests.labels_json),
           updated_ms = excluded.updated_ms
         WHERE
           friend_requests.content IS NOT COALESCE(excluded.content, friend_requests.content)
           OR friend_requests.remark IS NOT COALESCE(excluded.remark, friend_requests.remark)
           OR friend_requests.labels_json IS NOT COALESCE(excluded.labels_json, friend_requests.labels_json)",
        params![
            fr.username,
            fr.req_type,
            fr.ts,
            fr.content,
            fr.is_sender as i64,
            fr.scene,
            fr.remark,
            fr.labels_json,
            now
        ],
    )?;
    Ok(())
}

pub(super) fn upsert_moment_notification_tx(
    tx: &Transaction<'_>,
    mn: &MomentNotificationInput,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO moment_notifications (local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(local_id) DO UPDATE SET
           content = COALESCE(excluded.content, moment_notifications.content),
           updated_ms = excluded.updated_ms
         WHERE moment_notifications.content IS NOT COALESCE(excluded.content, moment_notifications.content)",
        params![
            mn.local_id,
            mn.feed_id,
            mn.notif_type,
            mn.ts,
            mn.from_user,
            mn.from_nick,
            mn.to_user,
            mn.to_nick,
            mn.content,
            now
        ],
    )?;
    Ok(())
}

pub(super) fn upsert_solitaire_tx(tx: &Transaction<'_>, s: &SolitaireInput, now: i64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO solitaires (sid, room_id, title, header, footer, content, active_ts, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(sid) DO UPDATE SET
           room_id = COALESCE(excluded.room_id, solitaires.room_id),
           title = COALESCE(excluded.title, solitaires.title),
           header = COALESCE(excluded.header, solitaires.header),
           footer = COALESCE(excluded.footer, solitaires.footer),
           content = CASE WHEN length(excluded.content) >= length(solitaires.content) THEN excluded.content ELSE solitaires.content END,
           active_ts = CASE
             WHEN solitaires.active_ts IS NULL THEN excluded.active_ts
             WHEN excluded.active_ts IS NULL THEN solitaires.active_ts
             ELSE MAX(solitaires.active_ts, excluded.active_ts)
           END,
           updated_ms = excluded.updated_ms
         WHERE
           solitaires.room_id IS NOT COALESCE(excluded.room_id, solitaires.room_id)
           OR solitaires.title IS NOT COALESCE(excluded.title, solitaires.title)
           OR solitaires.header IS NOT COALESCE(excluded.header, solitaires.header)
           OR solitaires.footer IS NOT COALESCE(excluded.footer, solitaires.footer)
           OR solitaires.content IS NOT (CASE WHEN length(excluded.content) >= length(solitaires.content) THEN excluded.content ELSE solitaires.content END)
           OR solitaires.active_ts IS NOT (CASE
             WHEN solitaires.active_ts IS NULL THEN excluded.active_ts
             WHEN excluded.active_ts IS NULL THEN solitaires.active_ts
             ELSE MAX(solitaires.active_ts, excluded.active_ts)
           END)",
    )?;
    stmt.execute(params![
        s.sid,
        s.room_id,
        s.title,
        s.header,
        s.footer,
        s.content,
        s.active_ts,
        now
    ])?;
    Ok(())
}

pub(super) fn upsert_emoticon_package_tx(
    tx: &Transaction<'_>,
    ep: &EmoticonPackageInput,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO emoticon_packages (package_id, name, author, introduction, copyright, icon_url, panel_url, install_ts, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(package_id) DO UPDATE SET
           name = COALESCE(excluded.name, emoticon_packages.name),
           author = COALESCE(excluded.author, emoticon_packages.author),
           introduction = COALESCE(excluded.introduction, emoticon_packages.introduction),
           copyright = COALESCE(excluded.copyright, emoticon_packages.copyright),
           icon_url = COALESCE(excluded.icon_url, emoticon_packages.icon_url),
           panel_url = COALESCE(excluded.panel_url, emoticon_packages.panel_url),
           install_ts = COALESCE(excluded.install_ts, emoticon_packages.install_ts),
           updated_ms = excluded.updated_ms
         WHERE
           emoticon_packages.name IS NOT COALESCE(excluded.name, emoticon_packages.name)
           OR emoticon_packages.author IS NOT COALESCE(excluded.author, emoticon_packages.author)
           OR emoticon_packages.introduction IS NOT COALESCE(excluded.introduction, emoticon_packages.introduction)
           OR emoticon_packages.copyright IS NOT COALESCE(excluded.copyright, emoticon_packages.copyright)
           OR emoticon_packages.icon_url IS NOT COALESCE(excluded.icon_url, emoticon_packages.icon_url)
           OR emoticon_packages.panel_url IS NOT COALESCE(excluded.panel_url, emoticon_packages.panel_url)
           OR emoticon_packages.install_ts IS NOT COALESCE(excluded.install_ts, emoticon_packages.install_ts)",
        params![
            ep.package_id,
            ep.name,
            ep.author,
            ep.introduction,
            ep.copyright,
            ep.icon_url,
            ep.panel_url,
            ep.install_ts,
            now
        ],
    )?;
    Ok(())
}

pub(super) fn upsert_emoticon_tx(
    tx: &Transaction<'_>,
    em: &EmoticonInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<()> {
    let sha = em
        .blob_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    tx.execute(
        "INSERT INTO emoticons (md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url, encrypt_url, aes_key, updated_ms)
         VALUES (?1, NULLIF(?2, ''), NULLIF(?3, ''), ?4, ?5, NULLIF(?6, ''), NULLIF(?7, ''), NULLIF(?8, ''), NULLIF(?9, ''), ?10)
         ON CONFLICT(md5) DO UPDATE SET
           package_id = COALESCE(excluded.package_id, emoticons.package_id),
           caption = COALESCE(excluded.caption, emoticons.caption),
           emoticon_type = COALESCE(excluded.emoticon_type, emoticons.emoticon_type),
           blob_sha256 = COALESCE(emoticons.blob_sha256, excluded.blob_sha256),
           cdn_url = COALESCE(excluded.cdn_url, emoticons.cdn_url),
           thumb_url = COALESCE(excluded.thumb_url, emoticons.thumb_url),
           encrypt_url = COALESCE(excluded.encrypt_url, emoticons.encrypt_url),
           aes_key = COALESCE(excluded.aes_key, emoticons.aes_key),
           updated_ms = excluded.updated_ms
         WHERE
           emoticons.package_id IS NOT COALESCE(excluded.package_id, emoticons.package_id)
           OR emoticons.caption IS NOT COALESCE(excluded.caption, emoticons.caption)
           OR emoticons.emoticon_type IS NOT COALESCE(excluded.emoticon_type, emoticons.emoticon_type)
           OR emoticons.blob_sha256 IS NOT COALESCE(emoticons.blob_sha256, excluded.blob_sha256)
           OR emoticons.cdn_url IS NOT COALESCE(excluded.cdn_url, emoticons.cdn_url)
           OR emoticons.thumb_url IS NOT COALESCE(excluded.thumb_url, emoticons.thumb_url)
           OR emoticons.encrypt_url IS NOT COALESCE(excluded.encrypt_url, emoticons.encrypt_url)
           OR emoticons.aes_key IS NOT COALESCE(excluded.aes_key, emoticons.aes_key)",
        params![
            em.md5.to_ascii_lowercase(),
            em.package_id.as_deref().unwrap_or(""),
            em.caption.as_deref().unwrap_or(""),
            em.emoticon_type,
            sha,
            em.cdn_url.as_deref().unwrap_or(""),
            em.thumb_url.as_deref().unwrap_or(""),
            em.encrypt_url.as_deref().unwrap_or(""),
            em.aes_key.as_deref().unwrap_or(""),
            now
        ],
    )?;
    Ok(())
}

fn encode_passages_for_fts5(passages: &[&str]) -> (String, String) {
    let mut pairs = Vec::new();
    let mut units = Vec::new();
    for p in passages {
        let trimmed = p.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (pp, uu) = crate::lexical::fts5_encode_passage(trimmed);
        if !pp.is_empty() {
            if !pairs.is_empty() {
                pairs.push("b".to_string());
            }
            pairs.push(pp);
        }
        if !uu.is_empty() {
            units.push(uu);
        }
    }
    (pairs.join(" "), units.join(" "))
}

pub(super) fn sync_article_fts_tx(tx: &Transaction<'_>, article_id: i64) -> Result<()> {
    type ArticleFtsRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
    );
    tx.execute("DELETE FROM articles_fts WHERE rowid = ?1", [article_id])?;
    let row: Option<ArticleFtsRow> = tx
        .query_row(
            "SELECT title, author, publisher_name, body_text, note,
                    (SELECT group_concat(tag, ' ' ORDER BY tag) FROM entity_tags
                     WHERE entity_kind = 'article' AND entity_id = articles.id)
             FROM articles WHERE id = ?1",
            [article_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((title, author, pub_name, body, note, tags_joined)) = row else {
        return Ok(());
    };
    let mut parts: Vec<&str> = Vec::with_capacity(6);
    if let Some(s) = title.as_deref() {
        parts.push(s);
    }
    if let Some(s) = author.as_deref() {
        parts.push(s);
    }
    if let Some(s) = pub_name.as_deref() {
        parts.push(s);
    }
    if let Some(s) = tags_joined.as_deref() {
        parts.push(s);
    }
    parts.push(&body);
    if let Some(s) = note.as_deref() {
        parts.push(s);
    }
    let (body_pair, body_unit) = encode_passages_for_fts5(&parts);
    tx.execute(
        "INSERT INTO articles_fts (rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
        params![article_id, body_pair, body_unit],
    )?;
    Ok(())
}

pub(super) fn sync_moment_fts_tx(tx: &Transaction<'_>, moment_id: i64) -> Result<()> {
    type MomentFtsRow = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    tx.execute("DELETE FROM moments_fts WHERE rowid = ?1", [moment_id])?;
    let row: Option<MomentFtsRow> = tx
        .query_row(
            "SELECT text, location, link_title, note,
                    (SELECT group_concat(tag, ' ' ORDER BY tag) FROM entity_tags
                     WHERE entity_kind = 'moment' AND entity_id = moments.id), comments_json
             FROM moments WHERE id = ?1",
            [moment_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((text, location, link_title, note, tags_joined, comments_json)) = row else {
        return Ok(());
    };
    let mut body_parts: Vec<&str> = Vec::with_capacity(5);
    body_parts.push(&text);
    if let Some(s) = location.as_deref() {
        body_parts.push(s);
    }
    if let Some(s) = link_title.as_deref() {
        body_parts.push(s);
    }
    if let Some(s) = note.as_deref() {
        body_parts.push(s);
    }
    if let Some(tags) = tags_joined.as_deref() {
        body_parts.push(tags);
    }
    let (body_pair, body_unit) = encode_passages_for_fts5(&body_parts);

    let mut comment_strings: Vec<String> = Vec::new();
    if let Some(cj) = comments_json.as_deref() {
        if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(cj) {
            for it in items {
                if let Some(c) = it
                    .get("content")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    comment_strings.push(c.to_string());
                }
            }
        }
    }
    let comment_refs: Vec<&str> = comment_strings.iter().map(String::as_str).collect();
    let (comment_pair, comment_unit) = encode_passages_for_fts5(&comment_refs);

    tx.execute(
        "INSERT INTO moments_fts (rowid, body_pair, body_unit, comment_pair, comment_unit)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![moment_id, body_pair, body_unit, comment_pair, comment_unit],
    )?;
    Ok(())
}

pub(super) fn rebuild_sqlite_fts_tx(tx: &Transaction<'_>) -> Result<(u64, u64)> {
    tx.execute("DELETE FROM articles_fts", [])?;
    let art_ids: Vec<i64> = {
        let mut st = tx.prepare("SELECT id FROM articles ORDER BY id")?;
        let out = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    for id in &art_ids {
        sync_article_fts_tx(tx, *id)?;
    }

    tx.execute("DELETE FROM moments_fts", [])?;
    let mom_ids: Vec<i64> = {
        let mut st = tx.prepare("SELECT id FROM moments ORDER BY id")?;
        let out = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    for id in &mom_ids {
        sync_moment_fts_tx(tx, *id)?;
    }
    Ok((art_ids.len() as u64, mom_ids.len() as u64))
}

pub(super) fn load_article_assets_tx(
    tx: &Transaction<'_>,
    article_id: i64,
) -> Result<BTreeMap<String, String>> {
    let mut stmt = tx.prepare_cached(
        "SELECT url, blob_sha256 FROM article_assets WHERE article_id = ?1",
    )?;
    let mut rows = stmt.query([article_id])?;
    let mut map = BTreeMap::new();
    while let Some(r) = rows.next()? {
        map.insert(r.get(0)?, r.get(1)?);
    }
    Ok(map)
}

pub(super) fn sync_entity_tags_tx(
    tx: &Transaction<'_>,
    entity_kind: &str,
    entity_id: i64,
    tags: &[String],
) -> Result<bool> {
    let wanted: BTreeSet<_> = tags
        .iter()
        .map(|tag| tag.trim())
        .filter(|tag| !tag.is_empty())
        .collect();
    let existing: BTreeSet<String> = {
        let mut stmt = tx.prepare_cached(
            "SELECT tag FROM entity_tags WHERE entity_kind = ?1 AND entity_id = ?2",
        )?;
        let rows = stmt.query_map(params![entity_kind, entity_id], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let changed = !existing.iter().map(String::as_str).eq(wanted.iter().copied());
    for tag in existing.iter().filter(|tag| !wanted.contains(tag.as_str())) {
        tx.prepare_cached(
            "DELETE FROM entity_tags WHERE entity_kind = ?1 AND entity_id = ?2 AND tag = ?3",
        )?
        .execute(params![entity_kind, entity_id, tag])?;
    }
    for tag in wanted.into_iter().filter(|tag| !existing.contains(*tag)) {
        tx.prepare_cached(
            "INSERT INTO entity_tags (entity_kind, entity_id, tag) VALUES (?1, ?2, ?3)",
        )?
        .execute(params![entity_kind, entity_id, tag])?;
    }
    Ok(changed)
}

pub(super) fn insert_article_assets_tx(
    tx: &Transaction<'_>,
    article_id: i64,
    assets: &BTreeMap<String, String>,
) -> Result<bool> {
    if assets.is_empty() {
        return Ok(false);
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO article_assets (article_id, url, blob_sha256)
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM blobs WHERE sha256 = ?3)
         ON CONFLICT(article_id, url) DO NOTHING",
    )?;
    let mut changed = false;
    for (url, sha) in assets {
        changed |= stmt.execute(params![article_id, url, sha])? != 0;
    }
    Ok(changed)
}

pub(super) fn sync_moment_media_tx(
    tx: &Transaction<'_>,
    moment_id: i64,
    media_json: Option<&str>,
) -> Result<()> {
    let items = media_json
        .and_then(|raw| serde_json::from_str::<Vec<serde_json::Value>>(raw).ok())
        .unwrap_or_default();
    let mut exists = tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE sha256 = ?1 AND status != 'purged')",
    )?;
    let mut wanted = BTreeMap::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some(sha) = item
            .get("blob_sha256")
            .and_then(|v| v.as_str())
            .filter(|s| s.len() == 64)
        {
            if exists.query_row([sha], |r| r.get::<_, bool>(0))? {
                wanted.insert(idx as i64, sha);
            }
        }
    }
    let existing: BTreeMap<i64, String> = {
        let mut stmt = tx
            .prepare_cached("SELECT idx, blob_sha256 FROM moment_media WHERE moment_id = ?1")?;
        let rows = stmt.query_map([moment_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut delete =
        tx.prepare_cached("DELETE FROM moment_media WHERE moment_id = ?1 AND idx = ?2")?;
    for idx in existing.keys().filter(|idx| !wanted.contains_key(idx)) {
        delete.execute(params![moment_id, idx])?;
    }
    let mut upsert = tx.prepare_cached(
        "INSERT INTO moment_media (moment_id, idx, blob_sha256) VALUES (?1, ?2, ?3)
         ON CONFLICT(moment_id, idx) DO UPDATE SET blob_sha256 = excluded.blob_sha256",
    )?;
    for (idx, sha) in wanted {
        if existing.get(&idx).map(String::as_str) != Some(sha) {
            upsert.execute(params![moment_id, idx, sha])?;
        }
    }
    Ok(())
}

/// Count references to `sha256` across ALL 8 indexed reference sites in `archive.db`.
pub(super) fn blob_ref_count_tx(tx: &Transaction<'_>, sha256: &str) -> Result<i64> {
    let count: i64 = tx.query_row(
        "SELECT
           (SELECT COUNT(*) FROM message_attachments WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM message_attachments WHERE thumb_sha256 = ?1) +
           (SELECT COUNT(*) FROM contacts WHERE avatar_sha256 = ?1) +
           (SELECT COUNT(*) FROM emoticons WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM articles WHERE html_sha256 = ?1) +
           (SELECT COUNT(*) FROM article_assets WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM moment_media WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM statements WHERE blob_sha256 = ?1)",
        [sha256],
        |r| r.get(0),
    )?;
    Ok(count)
}

