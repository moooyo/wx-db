use super::*;

pub(super) fn read_message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        msg_key: r.get(1)?,
        room_id: r.get(2)?,
        sender: r.get(3)?,
        server_id: r.get(4)?,
        msg_type: r.get(5)?,
        sub_type: r.get(6)?,
        sent_ts: r.get(7)?,
        sort_seq: r.get(8)?,
        outgoing: r.get::<_, i64>(9)? != 0,
        recalled: r.get::<_, i64>(10)? != 0,
        text: r.get(11)?,
        reply_to_key: r.get(12)?,
        forwarded_json: r.get(13)?,
        note: r.get(14)?,
        tags_json: r.get(15)?,
        meta_json: r.get(16)?,
        attachments: Vec::new(),
    })
}

pub(super) fn load_message_attachments(
    conn: &Connection,
    message_ids: &[i64],
) -> Result<HashMap<i64, Vec<AttachmentRow>>> {
    let mut by_msg: HashMap<i64, Vec<AttachmentRow>> = HashMap::new();
    if message_ids.is_empty() {
        return Ok(by_msg);
    }
    for chunk in message_ids.chunks(500) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT ma.message_id, ma.slot, ma.role, ma.quality, ma.blob_sha256, ma.thumb_sha256,
                    ma.filename, ma.duration_ms, ma.width, ma.height,
                    b.status, b.mime, b.bytes, b.enrich_model, b.ocr_text, b.transcript_text,
                    b.transcript_segments_json
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id IN ({placeholders})
             ORDER BY ma.message_id, ma.slot"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let mid: i64 = r.get(0)?;
            by_msg.entry(mid).or_default().push(AttachmentRow {
                slot: r.get(1)?,
                role: r.get(2)?,
                quality: r.get(3)?,
                blob_sha256: r.get(4)?,
                thumb_sha256: r.get(5)?,
                filename: r.get(6)?,
                duration_ms: r.get(7)?,
                width: r.get(8)?,
                height: r.get(9)?,
                blob_status: r.get(10)?,
                mime: r.get(11)?,
                bytes: r.get(12)?,
                enrich_model: r.get(13)?,
                ocr_text: r.get(14)?,
                transcript_text: r.get(15)?,
                transcript_segments_json: r.get(16)?,
            });
        }
    }
    Ok(by_msg)
}

impl ArchiveDb {
    /// Fetch conversation context around `message_id` (up to `before` earlier and `after` later).
    pub fn message_context(
        &self,
        message_id: i64,
        before: usize,
        after: usize,
    ) -> Result<Vec<MessageRow>> {
        let anchor: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT room_id, sent_ts, sort_seq FROM messages WHERE id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((room_id, sent_ts, sort_seq)) = anchor else {
            bail!("message {message_id} not found");
        };

        let mut prev = self.query_messages_sql(
            "WHERE room_id = ?1
               AND (sent_ts, sort_seq, id) < (?2, ?3, ?4)
             ORDER BY sent_ts DESC, sort_seq DESC, id DESC
             LIMIT ?5",
            params![room_id, sent_ts, sort_seq, message_id, before as i64],
        )?;
        prev.reverse();

        let center = self.query_messages_sql("WHERE id = ?1", [message_id])?;

        let next = self.query_messages_sql(
            "WHERE room_id = ?1
               AND (sent_ts, sort_seq, id) > (?2, ?3, ?4)
             ORDER BY sent_ts ASC, sort_seq ASC, id ASC
             LIMIT ?5",
            params![room_id, sent_ts, sort_seq, message_id, after as i64],
        )?;

        prev.extend(center);
        prev.extend(next);
        Ok(prev)
    }

    pub fn room_messages(
        &self,
        room_id: &str,
        before_ts_id: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        self.room_messages_filtered(room_id, None, before_ts_id, limit)
    }

    pub fn room_messages_filtered(
        &self,
        room_id: &str,
        sender: Option<&str>,
        before_ts_id: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let sender = sender.map(str::trim).filter(|s| !s.is_empty());
        let mut rows = match (sender, before_ts_id) {
            (Some(snd), Some((ts, seq, id))) => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND sender = ?2
                   AND (sent_ts < ?3 OR (sent_ts = ?3 AND (sort_seq < ?4 OR (sort_seq = ?4 AND id < ?5))))
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?6",
                params![room_id, snd, ts, seq, id, limit as i64],
            )?,
            (Some(snd), None) => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND sender = ?2
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?3",
                params![room_id, snd, limit as i64],
            )?,
            (None, Some((ts, seq, id))) => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND (sent_ts, sort_seq, id) < (?2, ?3, ?4)
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?5",
                params![room_id, ts, seq, id, limit as i64],
            )?,
            (None, None) => self.query_messages_sql(
                "WHERE room_id = ?1
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?2",
                params![room_id, limit as i64],
            )?,
        };
        rows.reverse();
        Ok(rows)
    }

    /// Forward keyset pagination for loading newer messages after jumping to an older anchor.
    pub fn room_messages_after(
        &self,
        room_id: &str,
        sender: Option<&str>,
        after_ts_id: (i64, i64, i64),
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let sender = sender.map(str::trim).filter(|s| !s.is_empty());
        let (ts, seq, id) = after_ts_id;
        match sender {
            Some(snd) => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND sender = ?2
                   AND (sent_ts > ?3 OR (sent_ts = ?3 AND (sort_seq > ?4 OR (sort_seq = ?4 AND id > ?5))))
                 ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                 LIMIT ?6",
                params![room_id, snd, ts, seq, id, limit as i64],
            ),
            None => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND (sent_ts > ?2 OR (sent_ts = ?2 AND (sort_seq > ?3 OR (sort_seq = ?3 AND id > ?4))))
                 ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                 LIMIT ?5",
                params![room_id, ts, seq, id, limit as i64],
            ),
        }
    }

    /// Fetch a single message by primary key `messages.id`.
    pub fn get_message_by_id(&self, id: i64) -> Result<Option<MessageRow>> {
        let mut rows = self.query_messages_sql("WHERE id = ?1", [id])?;
        Ok(rows.pop())
    }

    /// Filter-only message query used when the user searches by room/sender/date/kind without a text keyword.
    pub fn filter_messages(
        &self,
        q: &crate::search::MessageSearchQuery,
    ) -> Result<crate::search::MessageSearchResponse> {
        let build_where = |skip: Option<&str>| -> (Vec<String>, Vec<rusqlite::types::Value>) {
            let mut conds: Vec<String> = Vec::new();
            let mut binds: Vec<rusqlite::types::Value> = Vec::new();
            if skip != Some("room") {
                if let Some(room) = q.room.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(rusqlite::types::Value::Text(room.to_string()));
                    conds.push(format!("m.room_id = ?{}", binds.len()));
                }
            }
            if skip != Some("sender") {
                if let Some(sender) = q.sender.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(rusqlite::types::Value::Text(sender.to_string()));
                    conds.push(format!("m.sender = ?{}", binds.len()));
                }
            }
            if skip != Some("month") {
                if let Some(after) = q.after {
                    binds.push(rusqlite::types::Value::Integer(after));
                    conds.push(format!("m.sent_ts >= ?{}", binds.len()));
                }
                if let Some(before) = q.before {
                    binds.push(rusqlite::types::Value::Integer(before));
                    conds.push(format!("m.sent_ts < ?{}", binds.len()));
                }
            }
            if q.has_image || q.same_image {
                conds.push(
                    "EXISTS (SELECT 1 FROM message_attachments ma WHERE ma.message_id = m.id AND ma.role = 'image')"
                        .to_string(),
                );
            }
            if skip != Some("kind") {
                if let Some(kind) = q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(expr) = kind_sql_predicate(kind) {
                        conds.push(expr.to_string());
                    }
                }
            }
            (conds, binds)
        };

        let (conds, binds) = build_where(None);
        if conds.is_empty() {
            return Ok(crate::search::MessageSearchResponse {
                total: 0,
                facets: crate::search::StructuredFacets::default(),
                hits: Vec::new(),
                next_cursor: None,
            });
        }

        let where_sql = conds.join(" AND ");
        let is_cursor_page = q.cursor.as_deref().is_some_and(|c| !c.trim().is_empty());
        let total: usize = if is_cursor_page {
            0
        } else {
            self.conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM messages m WHERE {where_sql}"),
                    rusqlite::params_from_iter(binds.iter()),
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize
        };

        // Disjunctive facets: room, sender, month, kind. Skipped when facets are disabled or
        // paginating via cursor.
        let mut facets = crate::search::StructuredFacets::default();
        if !q.skip_facets && !is_cursor_page {
            {
                let (rc, rb) = build_where(Some("room"));
                if rc.is_empty() {
                    // Use pre-aggregated `room_stats` instead of scanning all `messages` rows.
                    let mut stmt = self
                        .conn
                        .prepare("SELECT room_id, msg_count FROM room_stats WHERE msg_count > 0")?;
                    let mut rows = stmt.query([])?;
                    while let Some(r) = rows.next()? {
                        facets.room.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
                    }
                } else {
                    let w = rc.join(" AND ");
                    let mut stmt = self.conn.prepare(&format!(
                        "SELECT m.room_id, COUNT(*) FROM messages m WHERE {w} GROUP BY m.room_id"
                    ))?;
                    let mut rows = stmt.query(rusqlite::params_from_iter(rb.iter()))?;
                    while let Some(r) = rows.next()? {
                        facets.room.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
                    }
                }
            }
            {
                let (sc, sb) = build_where(Some("sender"));
                let w = if sc.is_empty() {
                    "1=1".to_string()
                } else {
                    sc.join(" AND ")
                };
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT m.sender, COUNT(*) FROM messages m WHERE {w} GROUP BY m.sender"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(sb.iter()))?;
                while let Some(r) = rows.next()? {
                    facets
                        .sender
                        .insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
                }
            }
            {
                let (mc, mb) = build_where(Some("month"));
                let w = if mc.is_empty() {
                    "1=1".to_string()
                } else {
                    mc.join(" AND ")
                };
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT strftime('%Y-%m', m.sent_ts, 'unixepoch') AS ym, COUNT(*) FROM messages m WHERE {w} GROUP BY ym"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(mb.iter()))?;
                while let Some(r) = rows.next()? {
                    if let Ok(Some(ym)) = r.get::<_, Option<String>>(0) {
                        facets.month.insert(ym, r.get::<_, i64>(1)?.max(0) as usize);
                    }
                }
            }
            {
                let (kc, kb) = build_where(Some("kind"));
                let base_w = if kc.is_empty() {
                    "1=1".to_string()
                } else {
                    kc.join(" AND ")
                };
                for k in ["body", "ocr", "voice", "forward", "file"] {
                    if let Some(pred) = kind_sql_predicate(k) {
                        let cnt: i64 = self.conn.query_row(
                            &format!("SELECT COUNT(*) FROM messages m WHERE {base_w} AND {pred}"),
                            rusqlite::params_from_iter(kb.iter()),
                            |r| r.get(0),
                        )?;
                        if cnt > 0 {
                            facets.kind.insert(k.to_string(), cnt as usize);
                        }
                    }
                }
            }
        }

        let limit = if q.limit == 0 { 30 } else { q.limit.min(200) };
        let mut hit_conds = conds;
        let mut hit_binds = binds;
        if let Some(cur) = q.cursor.as_deref().and_then(parse_sql_msg_cursor) {
            let i1 = hit_binds.len() + 1;
            let i2 = i1 + 1;
            let i3 = i1 + 2;
            hit_binds.push(rusqlite::types::Value::Integer(cur.0));
            hit_binds.push(rusqlite::types::Value::Integer(cur.1));
            hit_binds.push(rusqlite::types::Value::Integer(cur.2));
            hit_conds.push(format!(
                "(m.sent_ts < ?{i1} OR (m.sent_ts = ?{i1} AND (m.sort_seq < ?{i2} OR (m.sort_seq = ?{i2} AND m.id < ?{i3}))))"
            ));
        }
        hit_binds.push(rusqlite::types::Value::Integer((limit + 1) as i64));
        let hit_where = hit_conds.join(" AND ");
        let hit_sql = format!(
            "SELECT m.id, m.msg_key, m.room_id, m.sender, m.sent_ts, m.sort_seq, m.recalled, m.text, m.forwarded_json
             FROM messages m
             WHERE {hit_where}
             ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
             LIMIT ?{}",
            hit_binds.len()
        );
        struct RawFilterRow {
            id: i64,
            msg_key: String,
            room_id: String,
            sender: String,
            sent_ts: i64,
            sort_seq: i64,
            recalled: bool,
            text: String,
            forwarded_json: Option<String>,
        }
        let mut raw_rows: Vec<RawFilterRow> = Vec::with_capacity(limit);
        let mut has_more = false;
        {
            let mut stmt = self.conn.prepare(&hit_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(hit_binds.iter()))?;
            while let Some(r) = rows.next()? {
                if raw_rows.len() >= limit {
                    has_more = true;
                    break;
                }
                raw_rows.push(RawFilterRow {
                    id: r.get(0)?,
                    msg_key: r.get(1)?,
                    room_id: r.get(2)?,
                    sender: r.get(3)?,
                    sent_ts: r.get(4)?,
                    sort_seq: r.get(5)?,
                    recalled: r.get::<_, i64>(6)? != 0,
                    text: r.get(7)?,
                    forwarded_json: r.get(8)?,
                });
            }
        }

        let want_kind = q.kind.as_deref().unwrap_or("");
        let need_atts = matches!(want_kind, "ocr" | "voice" | "file")
            || (want_kind != "forward" && q.has_image);
        let mut atts_by_msg = if need_atts && !raw_rows.is_empty() {
            let ids: Vec<i64> = raw_rows.iter().map(|r| r.id).collect();
            self.attachments_for_messages(&ids)?
        } else {
            HashMap::new()
        };

        let mut hits = Vec::with_capacity(raw_rows.len());
        let mut last_cursor_tuple: Option<(i64, i64, i64)> = None;
        let to_hit_att = |a: &AttachmentRow| crate::search::SearchHitAttachment {
            blob_sha256: a.blob_sha256.clone(),
            thumb_sha256: a.thumb_sha256.clone(),
            filename: a.filename.clone(),
            size_bytes: a.bytes,
            mime: a.mime.clone(),
            width: a.width,
            height: a.height,
            blob_ref_count: None,
        };
        for r in raw_rows {
            let id = r.id;
            let sent_ts = r.sent_ts;
            let sort_seq = r.sort_seq;
            let text = r.text;
            let forwarded_json = r.forwarded_json;
            let mut snippets = Vec::new();
            let mut hit_attachment: Option<crate::search::SearchHitAttachment> = None;
            let mut forward_title: Option<String> = None;
            let row_atts = atts_by_msg.remove(&id).unwrap_or_default();
            if want_kind == "ocr" {
                for a in row_atts {
                    if let Some(ocr) = a.ocr_text.as_deref().filter(|s| !s.trim().is_empty()) {
                        hit_attachment = Some(to_hit_att(&a));
                        snippets.push(crate::search::Snippet {
                            kind: "ocr".to_string(),
                            text: ocr.to_string(),
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "voice" {
                for a in row_atts {
                    if let Some(tr) = a.transcript_text.filter(|s| !s.trim().is_empty()) {
                        snippets.push(crate::search::Snippet {
                            kind: "voice".to_string(),
                            text: tr,
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "file" {
                for a in row_atts {
                    if let Some(fname) = a.filename.as_deref().filter(|s| !s.trim().is_empty()) {
                        hit_attachment = Some(to_hit_att(&a));
                        snippets.push(crate::search::Snippet {
                            kind: "file".to_string(),
                            text: fname.to_string(),
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "forward" {
                let fwd_preview = forwarded_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
                    .and_then(|arr| {
                        arr.first().map(|it| {
                            let who = it.get("sender").and_then(|v| v.as_str()).unwrap_or("");
                            let txt = it.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if who.is_empty() {
                                txt.to_string()
                            } else {
                                format!("{who}：{txt}")
                            }
                        })
                    })
                    .unwrap_or_else(|| text.clone());
                forward_title = text
                    .lines()
                    .next()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                snippets.push(crate::search::Snippet {
                    kind: "forward".to_string(),
                    text: fwd_preview,
                    spans: Vec::new(),
                    offset_ms: None,
                });
            } else {
                if q.has_image {
                    if let Some(img_att) = row_atts.into_iter().find(|a| a.role == "image") {
                        hit_attachment = Some(to_hit_att(&img_att));
                        if let Some(ocr) = img_att.ocr_text.filter(|s| !s.trim().is_empty()) {
                            snippets.push(crate::search::Snippet {
                                kind: "ocr".to_string(),
                                text: ocr,
                                spans: Vec::new(),
                                offset_ms: None,
                            });
                        }
                    }
                }
                if snippets.is_empty() && !text.trim().is_empty() {
                    snippets.push(crate::search::Snippet {
                        kind: "body".to_string(),
                        text,
                        spans: Vec::new(),
                        offset_ms: None,
                    });
                }
            }
            last_cursor_tuple = Some((sent_ts, sort_seq, id));
            hits.push(crate::search::MessageHit {
                id,
                msg_key: r.msg_key,
                room_id: r.room_id,
                sender: r.sender,
                sent_ts,
                recalled: r.recalled,
                snippets,
                attachment: hit_attachment,
                forward_title,
            });
        }

        crate::search::populate_hit_blob_ref_counts(self, &mut hits);

        let next_cursor = if has_more {
            last_cursor_tuple.map(|(ts, seq, id)| format!("s:{ts}:{seq}:{id}"))
        } else {
            None
        };

        Ok(crate::search::MessageSearchResponse {
            total,
            facets,
            hits,
            next_cursor,
        })
    }

    fn query_messages_sql<P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
    ) -> Result<Vec<MessageRow>> {
        let sql = format!(
            "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                    outgoing, recalled, text, reply_to_key, forwarded_json, note,
                    (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                     WHERE entity_kind = 'message' AND entity_id = messages.id), meta_json
             FROM messages {sql}"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_message_row(row)?);
        }
        if !out.is_empty() {
            let ids: Vec<i64> = out.iter().map(|m| m.id).collect();
            let mut by_msg = self.attachments_for_messages(&ids)?;
            for m in &mut out {
                if let Some(atts) = by_msg.remove(&m.id) {
                    m.attachments = atts;
                }
            }
        }
        Ok(out)
    }

    /// Batch-fetch attachments for a slice of message IDs in a single query instead of N+1.
    pub fn attachments_for_messages(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<AttachmentRow>>> {
        load_message_attachments(&self.conn, message_ids)
    }

    pub fn attachments_for_message(&self, message_id: i64) -> Result<Vec<AttachmentRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT ma.slot, ma.role, ma.quality, ma.blob_sha256, ma.thumb_sha256,
                    ma.filename, ma.duration_ms, ma.width, ma.height,
                    b.status, b.mime, b.bytes, b.enrich_model, b.ocr_text, b.transcript_text,
                    b.transcript_segments_json
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id = ?1
             ORDER BY ma.slot",
        )?;
        let mut rows = stmt.query([message_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(AttachmentRow {
                slot: r.get(0)?,
                role: r.get(1)?,
                quality: r.get(2)?,
                blob_sha256: r.get(3)?,
                thumb_sha256: r.get(4)?,
                filename: r.get(5)?,
                duration_ms: r.get(6)?,
                width: r.get(7)?,
                height: r.get(8)?,
                blob_status: r.get(9)?,
                mime: r.get(10)?,
                bytes: r.get(11)?,
                enrich_model: r.get(12)?,
                ocr_text: r.get(13)?,
                transcript_text: r.get(14)?,
                transcript_segments_json: r.get(15)?,
            });
        }
        Ok(out)
    }

    /// Best-effort creation/cleanup of read-performance indexes on startup when the archive is
    /// writable. Checks `PRAGMA user_version` read-only first so up-to-date archives take zero
    /// write locks.
    pub fn ensure_web_read_indexes(root: &Path) {
        let Ok(ro) = Self::open_readonly(root) else {
            return;
        };
        let ver: i64 = ro
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap_or(0);
        drop(ro);
        if ver < EXTENSIONS_VERSION {
            let _ = Self::open(root);
        }
    }

    /// Lightweight active-room metadata scan (from `room_stats` + `contacts`, touching zero rows
    /// of `messages`) used as phase 1 of `/api/rooms?q=...` search before hydrating only matched IDs.
    pub fn list_room_search_candidates(
        &self,
        kind: Option<&str>,
        pinned_only: bool,
    ) -> Result<Vec<RoomSearchCandidate>> {
        let kind_filter = kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let pinned_flag: i64 = if pinned_only { 1 } else { 0 };

        let sql = "SELECT rs.room_id,
                          COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rs.room_id) AS title,
                          COALESCE(c.kind,
                            CASE
                              WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                              WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                              WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                              ELSE 'person'
                            END) AS kind,
                          c.pinned_ts,
                          rs.last_ts
                   FROM room_stats rs
                   LEFT JOIN contacts c ON c.handle = rs.room_id
                   WHERE rs.msg_count > 0
                     AND (?1 IS NULL OR COALESCE(c.kind,
                          CASE
                            WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                            WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                            WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                            ELSE 'person'
                          END) = ?1)
                     AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))";
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params![kind_filter, pinned_flag])?;
        let mut out = Vec::new();
        let mut unnamed_indices: Vec<usize> = Vec::new();
        while let Some(r) = rows.next()? {
            let room_id: String = r.get(0)?;
            let mut title: String = r.get(1)?;
            let mut kind: String = r.get(2)?;
            let mut needs_synth = false;
            if title == room_id {
                if let Some((sys_name, sys_kind)) = known_system_contact(&room_id) {
                    title = sys_name.to_string();
                    if kind == "person" {
                        kind = sys_kind.to_string();
                    }
                } else if room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom") {
                    needs_synth = true;
                }
            }
            if needs_synth {
                unnamed_indices.push(out.len());
            }
            out.push(RoomSearchCandidate {
                room_id,
                title,
                kind,
                pinned_ts: r.get(3)?,
                last_ts: r.get(4)?,
            });
        }
        if !unnamed_indices.is_empty() {
            let mut synth_titles = {
                let unnamed_ids: Vec<&str> = unnamed_indices
                    .iter()
                    .map(|&idx| out[idx].room_id.as_str())
                    .collect();
                self.synthesize_group_titles_batch(&unnamed_ids)
            };
            for idx in unnamed_indices {
                if let Some(synth) = synth_titles.remove(&out[idx].room_id) {
                    out[idx].title = synth;
                }
            }
        }
        Ok(out)
    }

    /// Hydrate full [`RoomSummary`] rows (including `last_preview`, `first_ts`, `member_count`)
    /// strictly for the given `room_ids` slice.
    pub fn load_room_summaries_by_ids(
        &self,
        room_ids: &[String],
    ) -> Result<HashMap<String, RoomSummary>> {
        let mut map = HashMap::with_capacity(room_ids.len());
        if room_ids.is_empty() {
            return Ok(map);
        }

        for chunk in room_ids.chunks(400) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH page AS (
                    SELECT rs.room_id, rs.msg_count, rs.last_ts,
                           c.remark, c.nickname,
                           COALESCE(c.kind,
                             CASE
                               WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                               WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                               WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                               ELSE 'person'
                             END) AS kind,
                           c.avatar_sha256,
                           c.announcement, c.announcement_editor, c.announcement_ts,
                           c.owner, c.signature, c.region, c.labels_json,
                           c.pinned_ts, COALESCE(c.is_hidden, 0) AS is_hidden, c.draft,
                           (SELECT lm.id FROM messages lm
                            WHERE lm.room_id = rs.room_id
                            ORDER BY lm.sent_ts DESC, lm.sort_seq DESC, lm.id DESC
                            LIMIT 1) AS last_msg_id
                    FROM room_stats rs
                    LEFT JOIN contacts c ON c.handle = rs.room_id
                    WHERE rs.room_id IN ({placeholders})
                )
                SELECT p.room_id,
                       COALESCE(NULLIF(p.remark,''), NULLIF(p.nickname,''), p.room_id) AS title,
                       p.kind,
                       p.avatar_sha256,
                       p.announcement,
                       p.announcement_editor,
                       p.announcement_ts,
                       p.owner,
                       p.signature,
                       p.region,
                       p.labels_json,
                       p.pinned_ts,
                       p.is_hidden,
                       p.draft,
                       (SELECT COUNT(*) FROM room_members rm WHERE rm.room_id = p.room_id) AS member_count,
                       p.msg_count,
                       (SELECT MIN(fm.sent_ts) FROM messages fm WHERE fm.room_id = p.room_id) AS first_ts,
                       p.last_ts,
                       CASE
                         WHEN lm.id IS NULL THEN NULL
                         WHEN lm.text != '' THEN lm.text
                         ELSE (SELECT CASE ma.role
                                 WHEN 'image' THEN '[图片]'
                                 WHEN 'voice' THEN '[语音]'
                                 WHEN 'video' THEN '[视频]'
                                 WHEN 'file'  THEN COALESCE('[文件] ' || ma.filename, '[文件]')
                                 ELSE ''
                               END
                               FROM message_attachments ma
                               WHERE ma.message_id = lm.id
                               ORDER BY ma.slot LIMIT 1)
                       END AS last_preview,
                       CASE
                         WHEN lm.id IS NULL THEN NULL
                         ELSE COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), lm.sender)
                       END AS last_sender_name,
                       lm.msg_type AS last_msg_type
                FROM page p
                LEFT JOIN messages lm ON lm.id = p.last_msg_id
                LEFT JOIN contacts sc ON sc.handle = lm.sender"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            let mut items = collect_room_summaries(&mut rows)?;
            self.enrich_room_display_titles(&mut items);
            for item in items {
                map.insert(item.room_id.clone(), item);
            }
        }
        Ok(map)
    }

    pub fn list_rooms(&self, limit: usize) -> Result<Vec<RoomSummary>> {
        let (_, page) = self.list_rooms_page(None, false, 0, limit)?;
        Ok(page)
    }

    /// Paginated, SQL-filtered room list returning `(total, items)` with a single
    /// last-message lookup per room in the page.
    pub fn list_rooms_page(
        &self,
        kind: Option<&str>,
        pinned_only: bool,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<RoomSummary>)> {
        let kind_filter = kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let pinned_flag: i64 = if pinned_only { 1 } else { 0 };

        let total: usize = self
            .conn
            .query_row(
                    "SELECT COUNT(*)
                     FROM room_stats rs
                     LEFT JOIN contacts c ON c.handle = rs.room_id
                     WHERE rs.msg_count > 0
                       AND (?1 IS NULL OR COALESCE(c.kind,
                            CASE
                              WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                              WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                              WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                              ELSE 'person'
                            END) = ?1)
                       AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))",
                    params![kind_filter, pinned_flag],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize;

            let sql = "WITH page AS MATERIALIZED (
                SELECT rs.room_id, rs.msg_count, rs.last_ts,
                       c.remark, c.nickname,
                       COALESCE(c.kind,
                         CASE
                           WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                           WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                           WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                           ELSE 'person'
                         END) AS kind,
                       c.avatar_sha256,
                       c.announcement, c.announcement_editor, c.announcement_ts,
                       c.owner, c.signature, c.region, c.labels_json,
                       c.pinned_ts, COALESCE(c.is_hidden, 0) AS is_hidden, c.draft
                FROM room_stats rs
                LEFT JOIN contacts c ON c.handle = rs.room_id
                WHERE rs.msg_count > 0
                  AND (?1 IS NULL OR COALESCE(c.kind,
                       CASE
                         WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                         WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                         WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                         ELSE 'person'
                       END) = ?1)
                  AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))
                ORDER BY (CASE WHEN c.pinned_ts IS NOT NULL AND c.pinned_ts > 0 THEN 1 ELSE 0 END) DESC,
                         rs.last_ts DESC,
                         rs.room_id ASC
                LIMIT ?3 OFFSET ?4
            ),
            hydrated AS (
                SELECT p.*,
                       (SELECT lm.id FROM messages lm
                        WHERE lm.room_id = p.room_id
                        ORDER BY lm.sent_ts DESC, lm.sort_seq DESC, lm.id DESC
                        LIMIT 1) AS last_msg_id
                FROM page p
            )
            SELECT h.room_id,
                   COALESCE(NULLIF(h.remark,''), NULLIF(h.nickname,''), h.room_id) AS title,
                   h.kind,
                   h.avatar_sha256,
                   h.announcement,
                   h.announcement_editor,
                   h.announcement_ts,
                   h.owner,
                   h.signature,
                   h.region,
                   h.labels_json,
                   h.pinned_ts,
                   h.is_hidden,
                   h.draft,
                   (SELECT COUNT(*) FROM room_members rm WHERE rm.room_id = h.room_id) AS member_count,
                   h.msg_count,
                   (SELECT MIN(fm.sent_ts) FROM messages fm WHERE fm.room_id = h.room_id) AS first_ts,
                   h.last_ts,
                   CASE
                     WHEN lm.id IS NULL THEN NULL
                     WHEN lm.text != '' THEN lm.text
                     ELSE (SELECT CASE ma.role
                             WHEN 'image' THEN '[图片]'
                             WHEN 'voice' THEN '[语音]'
                             WHEN 'video' THEN '[视频]'
                             WHEN 'file'  THEN COALESCE('[文件] ' || ma.filename, '[文件]')
                             ELSE ''
                           END
                           FROM message_attachments ma
                           WHERE ma.message_id = lm.id
                           ORDER BY ma.slot LIMIT 1)
                   END AS last_preview,
                   CASE
                     WHEN lm.id IS NULL THEN NULL
                     ELSE COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), lm.sender)
                   END AS last_sender_name,
                   lm.msg_type AS last_msg_type
            FROM hydrated h
            LEFT JOIN messages lm ON lm.id = h.last_msg_id
            LEFT JOIN contacts sc ON sc.handle = lm.sender
            ORDER BY (CASE WHEN h.pinned_ts IS NOT NULL AND h.pinned_ts > 0 THEN 1 ELSE 0 END) DESC,
                     h.last_ts DESC,
                     h.room_id ASC";
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = stmt.query(params![
                kind_filter,
                pinned_flag,
                limit as i64,
                offset as i64
            ])?;
            let mut items = collect_room_summaries(&mut rows)?;
            self.enrich_room_display_titles(&mut items);
            Ok((total, items))
    }

    pub fn set_room_pinned(&mut self, room_id: &str, pinned: bool) -> Result<Option<i64>> {
        let now = now_ms();
        let pinned_ts = pinned.then_some(now / 1000);
        let kind = if room_id.ends_with("@chatroom") {
            "group"
        } else if room_id.starts_with("gh_") {
            "biz"
        } else {
            "person"
        };
        self.conn.execute(
            "INSERT INTO contacts (handle, kind, pinned_ts, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(handle) DO UPDATE SET
               pinned_ts = ?3,
               updated_ms = excluded.updated_ms",
            params![room_id, kind, pinned_ts, now],
        )?;
        Ok(pinned_ts)
    }

    pub fn list_room_members(&self, room_id: &str) -> Result<Vec<RoomMemberRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT rm.member_id,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rm.member_id) AS display_name,
                    rm.display_name AS room_nick,
                    c.avatar_sha256,
                    CASE WHEN g.owner = rm.member_id THEN 1 ELSE 0 END AS is_owner
             FROM room_members rm
             LEFT JOIN contacts c ON c.handle = rm.member_id
             LEFT JOIN contacts g ON g.handle = rm.room_id
             WHERE rm.room_id = ?1
             ORDER BY is_owner DESC, display_name ASC",
        )?;
        let mut rows = stmt.query([room_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(RoomMemberRow {
                member_id: r.get(0)?,
                display_name: r.get(1)?,
                room_nickname: r.get(2)?,
                avatar_sha256: r.get(3)?,
                is_owner: r.get::<_, i64>(4)? != 0,
            });
        }
        Ok(out)
    }

    pub fn contact_profile(&self, handle: &str) -> Result<Option<ContactProfile>> {
        let row = self
            .conn
            .query_row(
                "SELECT handle, kind, alias_id, nickname, remark, avatar_sha256, signature, region, labels_json, extra_json
                 FROM contacts WHERE handle = ?1",
                [handle],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            handle,
            kind,
            alias_id,
            nickname,
            remark,
            avatar_sha256,
            signature,
            region,
            labels_json,
            extra_json,
        )) = row
        else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT rm.room_id, COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rm.room_id)
             FROM room_members rm
             LEFT JOIN contacts c ON c.handle = rm.room_id
             WHERE rm.member_id = ?1
             ORDER BY 2 ASC",
        )?;
        let shared_rooms: Vec<(String, String)> = stmt
            .query_map([&handle], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_dm: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM room_stats WHERE room_id = ?1 AND msg_count > 0)",
                [&handle],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            != 0;
        let dm_room_id = has_dm.then(|| handle.clone());
        // Split `WHERE sender = ?1 OR room_id = ?1` into separate single-seek MIN/MAX index lookups
        // (`idx_messages_timeline` for `room_id`, `idx_messages_sender_ts` for `sender`) to avoid
        // full-table scans on large archives.
        let room_min: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(sent_ts) FROM messages WHERE room_id = ?1",
                [&handle],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let room_max: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(sent_ts) FROM messages WHERE room_id = ?1",
                [&handle],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let (sender_min, sender_max) = if is_group_room_id(&handle) {
            (None, None)
        } else {
            let smin: Option<i64> = self
                .conn
                .query_row(
                    "SELECT MIN(sent_ts) FROM messages WHERE sender = ?1",
                    [&handle],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let smax: Option<i64> = self
                .conn
                .query_row(
                    "SELECT MAX(sent_ts) FROM messages WHERE sender = ?1",
                    [&handle],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            (smin, smax)
        };
        let first_ts = match (room_min, sender_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let last_ts = match (room_max, sender_max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        Ok(Some(ContactProfile {
            handle,
            kind,
            alias_id,
            nickname,
            remark,
            avatar_sha256,
            signature,
            region,
            labels_json,
            extra_json,
            dm_room_id,
            first_ts,
            last_ts,
            shared_rooms,
        }))
    }

    pub fn transfer_status_map(&self) -> Result<HashMap<(String, i64), (String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT room_id, server_id, kind, COALESCE(status_code, 0)
             FROM transfers WHERE room_id IS NOT NULL AND server_id IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            map.insert((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?));
        }
        Ok(map)
    }

    /// Targeted transfer status lookup for a page of messages using `idx_transfers_room_srv`
    /// instead of scanning the entire `transfers` table.
    pub fn transfer_statuses_for_messages(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<(String, i64), (String, i64)>> {
        let mut out = HashMap::new();
        let candidates: Vec<(&str, i64)> = rows
            .iter()
            .filter_map(|m| {
                if m.msg_type == 49 && (m.sub_type == 2000 || m.sub_type == 2001) {
                    m.server_id.map(|sid| (m.room_id.as_str(), sid))
                } else {
                    None
                }
            })
            .collect();
        if candidates.is_empty() {
            return Ok(out);
        }
        let mut stmt = self.conn.prepare(
            "SELECT kind, COALESCE(status_code, 0)
             FROM transfers
             WHERE room_id = ?1 AND server_id = ?2
             LIMIT 1",
        )?;
        for (room_id, sid) in candidates {
            if let Ok((kind, status)) =
                stmt.query_row(params![room_id, sid], |r| Ok((r.get(0)?, r.get(1)?)))
            {
                out.insert((room_id.to_string(), sid), (kind, status));
            }
        }
        Ok(out)
    }

    /// Targeted rich transfer / red-envelope metadata lookup for a page of messages,
    /// combining `transfers` table state with `<wcpayinfo>` XML tags (`payer_username`,
    /// `receiver_username`, `paysubtype`, `transferid`) so group transfers and receipt
    /// confirmation bubbles always carry accurate parties and settlement status.
    ///
    /// Uses pre-loaded `MessageRow::meta_json` (zero extra `message_raw` scans for v4+ rows)
    /// and batched `IN (...)` lookups against `transfers` (eliminating N+1 queries).
    pub fn transfer_info_for_messages(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, MessageTransferInfo>> {
        let mut out = HashMap::new();
        let candidates: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| m.msg_type == 49 && matches!(m.sub_type, 2000 | 2001 | 2003))
            .collect();
        if candidates.is_empty() {
            return Ok(out);
        }

        // 1. Resolve XML transfer metadata from pre-fetched `m.meta_json`; only hit `message_raw`
        //    for legacy rows whose `meta_json` is NULL.
        let mut xml_by_id = HashMap::with_capacity(candidates.len());
        let mut fallback_raw_ids = Vec::new();
        for m in &candidates {
            if m.sub_type != 2000 {
                continue;
            }
            if let Some(meta) = parse_message_meta(m.meta_json.as_deref()) {
                xml_by_id.insert(
                    m.id,
                    wx_protocol::rich::ParsedTransfer {
                        amount: meta.transfer_amount,
                        memo: meta.transfer_memo,
                        pay_subtype: meta.pay_subtype,
                        transfer_id: meta.transfer_id,
                        payer: meta.transfer_payer,
                        receiver: meta.transfer_receiver,
                    },
                );
            } else {
                fallback_raw_ids.push(m.id);
            }
        }
        for chunk in fallback_raw_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let raw = resolve_raw_json(r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.as_deref());
                if let Some(c) = extract_raw_json_content(&raw) {
                    xml_by_id.insert(id, wx_protocol::rich::extract_transfer_details(&c));
                }
            }
        }

        // 2. Batch-fetch `transfers` rows by `(room_id, server_id)` grouped per room.
        type TransferDbRow = (String, Option<String>, Option<String>, Option<i64>);
        let mut sids_by_room: HashMap<&str, Vec<i64>> = HashMap::new();
        for m in &candidates {
            if let Some(sid) = m.server_id {
                sids_by_room.entry(m.room_id.as_str()).or_default().push(sid);
            }
        }
        let mut by_room_srv_map: HashMap<(String, i64), TransferDbRow> = HashMap::new();
        for (room_id, mut sids) in sids_by_room {
            sids.sort_unstable();
            sids.dedup();
            for chunk in sids.chunks(450) {
                let ph = (2..=chunk.len() + 1)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT server_id, kind, payer, receiver, status_code
                     FROM transfers
                     WHERE room_id = ?1 AND server_id IN ({ph})"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut pvals: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
                pvals.push(rusqlite::types::Value::Text(room_id.to_string()));
                for &sid in chunk {
                    pvals.push(rusqlite::types::Value::Integer(sid));
                }
                let mut qrows = stmt.query(rusqlite::params_from_iter(pvals.iter()))?;
                while let Some(r) = qrows.next()? {
                    let sid: i64 = r.get(0)?;
                    by_room_srv_map
                        .entry((room_id.to_string(), sid))
                        .or_insert((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
                }
            }
        }

        // 3. Batch-fetch fallback `transfers` rows by `transfer_id` for unmatched sub_type=2000 rows.
        let mut needed_tids: Vec<String> = Vec::new();
        for m in &candidates {
            if m.sub_type != 2000 {
                continue;
            }
            let has_srv = m
                .server_id
                .is_some_and(|sid| by_room_srv_map.contains_key(&(m.room_id.clone(), sid)));
            if !has_srv {
                if let Some(tid) = xml_by_id
                    .get(&m.id)
                    .and_then(|p| p.transfer_id.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    needed_tids.push(tid.to_string());
                }
            }
        }
        needed_tids.sort();
        needed_tids.dedup();
        let mut by_tid_map: HashMap<String, TransferDbRow> =
            HashMap::with_capacity(needed_tids.len());
        for chunk in needed_tids.chunks(500) {
            let ph = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT transfer_id, kind, payer, receiver, status_code
                 FROM transfers
                 WHERE transfer_id IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut qrows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = qrows.next()? {
                let tid: String = r.get(0)?;
                by_tid_map
                    .entry(tid)
                    .or_insert((r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
            }
        }

        for m in candidates {
            let db_hit: Option<TransferDbRow> = m
                .server_id
                .and_then(|sid| by_room_srv_map.get(&(m.room_id.clone(), sid)).cloned());

            if m.sub_type != 2000 {
                if let Some((kind, payer, receiver, status_code)) = db_hit {
                    out.insert(
                        m.id,
                        MessageTransferInfo {
                            kind,
                            status_code,
                            payer: non_empty_opt(payer),
                            receiver: non_empty_opt(receiver),
                            pay_subtype: None,
                        },
                    );
                }
                continue;
            }

            let xml_parsed = xml_by_id.remove(&m.id);

            let db_hit = db_hit.or_else(|| {
                let tid = xml_parsed.as_ref().and_then(|p| p.transfer_id.as_deref())?;
                by_tid_map.get(tid).cloned()
            });

            let pay_subtype = xml_parsed.as_ref().and_then(|p| p.pay_subtype.clone());
            let is_receipt = matches!(pay_subtype.as_deref(), Some("3" | "4"));
            let xml_status =
                wx_protocol::rich::transfer_status_code_from_subtype(pay_subtype.as_deref());

            let (db_payer, db_receiver, db_status) = match db_hit {
                Some((_, p, r, sc)) => (non_empty_opt(p), non_empty_opt(r), sc),
                None => (None, None, None),
            };

            let sender_person = (!m.sender.trim().is_empty() && !is_group_room_id(&m.sender))
                .then(|| m.sender.clone());
            let payer = db_payer
                .or_else(|| xml_parsed.as_ref().and_then(|p| p.payer.clone()))
                .or_else(|| (!is_receipt).then_some(sender_person.clone()).flatten());
            let receiver = db_receiver
                .or_else(|| xml_parsed.as_ref().and_then(|p| p.receiver.clone()))
                .or_else(|| is_receipt.then_some(sender_person).flatten());

            let status_code = if is_receipt {
                xml_status.or(db_status)
            } else {
                refine_transfer_status_code("transfer", db_status, xml_status)
            };

            out.insert(
                m.id,
                MessageTransferInfo {
                    kind: "transfer".to_string(),
                    status_code,
                    payer,
                    receiver,
                    pay_subtype,
                },
            );
        }
        Ok(out)
    }

    pub fn emoticon_blob_map(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT md5, blob_sha256 FROM emoticons WHERE blob_sha256 IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            map.insert(r.get::<_, String>(0)?.to_ascii_lowercase(), r.get(1)?);
        }
        Ok(map)
    }

    /// Resolve `<emoji md5="...">` -> archived `emoticons.blob_sha256` for a batch of sticker messages
    /// using pre-loaded `MessageRow::meta_json` and primary-key `WHERE md5 IN (...)` lookups.
    pub fn message_sticker_blobs(&self, rows: &[MessageRow]) -> Result<HashMap<i64, String>> {
        let sticker_rows: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| m.msg_type == 47 || (m.msg_type == 49 && m.sub_type == 8))
            .collect();
        if sticker_rows.is_empty() {
            return Ok(HashMap::new());
        }
        let mut msg_md5s: Vec<(i64, String)> = Vec::with_capacity(sticker_rows.len());
        let mut unique_md5s: Vec<String> = Vec::with_capacity(sticker_rows.len());
        let mut seen_md5s: HashSet<String> = HashSet::with_capacity(sticker_rows.len());
        let mut fallback_ids: Vec<i64> = Vec::new();
        for m in &sticker_rows {
            if let Some(md5) = parse_message_meta(m.meta_json.as_deref()).and_then(|pm| pm.sticker_md5) {
                let low = md5.to_ascii_lowercase();
                if seen_md5s.insert(low.clone()) {
                    unique_md5s.push(low.clone());
                }
                msg_md5s.push((m.id, low));
            } else if m.meta_json.is_none() {
                fallback_ids.push(m.id);
            }
        }
        for chunk in fallback_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let raw = resolve_raw_json(r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.as_deref());
                let body = extract_raw_json_content(&raw).unwrap_or(raw);
                if let Some(md5) = wx_protocol::rich::extract_xml_attr(&body, "md5") {
                    let low = md5.to_ascii_lowercase();
                    if seen_md5s.insert(low.clone()) {
                        unique_md5s.push(low.clone());
                    }
                    msg_md5s.push((id, low));
                }
            }
        }
        if msg_md5s.is_empty() {
            return Ok(HashMap::new());
        }

        let mut md5_to_sha: HashMap<String, String> = HashMap::with_capacity(unique_md5s.len());
        for chunk in unique_md5s.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT md5, blob_sha256 FROM emoticons
                 WHERE md5 IN ({placeholders}) AND blob_sha256 IS NOT NULL"
            );
            let mut em_stmt = self.conn.prepare(&sql)?;
            let mut qrows = em_stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = qrows.next()? {
                md5_to_sha.insert(r.get::<_, String>(0)?, r.get::<_, String>(1)?);
            }
        }

        let mut out = HashMap::with_capacity(msg_md5s.len());
        for (id, low) in msg_md5s {
            if let Some(sha) = md5_to_sha.get(&low) {
                out.insert(id, sha.clone());
            }
        }
        Ok(out)
    }

    pub fn message_article_refs(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, Vec<MessageArticleRef>>> {
        let ids: Vec<i64> = rows
            .iter()
            .filter(|m| m.msg_type == 49)
            .map(|m| m.id)
            .collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT r.message_id, a.id, r.item_index, COALESCE(a.title, ''), a.author,
                    a.publisher_name, a.canonical_url, a.capture_state
             FROM article_refs r
             JOIN articles a ON a.id = r.article_id
             WHERE r.message_id IN ({placeholders})
             ORDER BY r.message_id ASC, r.item_index ASC, a.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut qrows = stmt.query(rusqlite::params_from_iter(ids.iter()))?;
        let mut out: HashMap<i64, Vec<MessageArticleRef>> = HashMap::new();
        while let Some(r) = qrows.next()? {
            let msg_id: i64 = r.get(0)?;
            out.entry(msg_id).or_default().push(MessageArticleRef {
                article_id: r.get(1)?,
                item_index: r.get(2)?,
                title: r.get(3)?,
                author: r.get(4)?,
                publisher_name: r.get(5)?,
                canonical_url: r.get(6)?,
                capture_state: r.get(7)?,
            });
        }
        Ok(out)
    }

    fn load_link_card_meta_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, wx_protocol::rich::LinkCardMeta>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
             FROM messages m
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE m.id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut qrows = stmt.query(rusqlite::params_from_iter(ids.iter()))?;
        let mut out = HashMap::new();
        while let Some(r) = qrows.next()? {
            let msg_id: i64 = r.get(0)?;
            let meta_json: Option<String> = r.get(1)?;
            let meta = if let Some(parsed) = parse_message_meta(meta_json.as_deref()) {
                wx_protocol::rich::LinkCardMeta {
                    url: parsed.link_url,
                    source: parsed.link_source,
                }
            } else {
                let raw_json =
                    resolve_raw_json(r.get(2)?, r.get::<_, Option<Vec<u8>>>(3)?.as_deref());
                let body = extract_raw_json_content(&raw_json).unwrap_or(raw_json);
                wx_protocol::rich::extract_link_card_meta(&body)
            };
            if meta.url.is_some() || meta.source.is_some() {
                out.insert(msg_id, meta);
            }
        }
        Ok(out)
    }

    /// Batch-extract external link URLs and source app names from pre-loaded `MessageRow::meta_json`
    /// (falling back to `message_raw` only for legacy rows) for non-article `msg_type = 49` link/music cards.
    pub fn message_link_meta(
        &self,
        rows: &[MessageRow],
        amap: &HashMap<i64, Vec<MessageArticleRef>>,
    ) -> Result<HashMap<i64, wx_protocol::rich::LinkCardMeta>> {
        let mut out = HashMap::new();
        let mut fallback_ids = Vec::new();
        for m in rows {
            if m.msg_type == 49
                && wx_protocol::rich::is_link_card_sub_type(m.sub_type)
                && !amap.contains_key(&m.id)
            {
                if let Some(parsed) = parse_message_meta(m.meta_json.as_deref()) {
                    if parsed.link_url.is_some() || parsed.link_source.is_some() {
                        out.insert(
                            m.id,
                            wx_protocol::rich::LinkCardMeta {
                                url: parsed.link_url,
                                source: parsed.link_source,
                            },
                        );
                    }
                } else if m.meta_json.is_none() {
                    fallback_ids.push(m.id);
                }
            }
        }
        if !fallback_ids.is_empty() {
            out.extend(self.load_link_card_meta_by_ids(&fallback_ids)?);
        }
        Ok(out)
    }

    pub fn message_reply_previews(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, ReplyPreview>> {
        let reply_rows: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| (m.msg_type == 49 && m.sub_type == 57) || m.reply_to_key.is_some())
            .collect();
        if reply_rows.is_empty() {
            return Ok(HashMap::new());
        }

        // 1. Batch-lookup all referenced messages by `msg_key IN (...)` in one query.
        let mut ref_keys: Vec<&str> = Vec::new();
        {
            let mut seen: HashSet<&str> = HashSet::new();
            for m in &reply_rows {
                if let Some(rk) = m.reply_to_key.as_deref() {
                    if seen.insert(rk) {
                        ref_keys.push(rk);
                    }
                }
            }
        }
        let mut linked_by_key: HashMap<String, (i64, String, String)> =
            HashMap::with_capacity(ref_keys.len());
        for chunk in ref_keys.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.msg_key,
                        m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.sender),
                        m.text
                 FROM messages m
                 LEFT JOIN contacts c ON c.handle = m.sender
                 WHERE m.msg_key IN ({placeholders})"
            );
            let mut key_stmt = self.conn.prepare(&sql)?;
            let mut qrows = key_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let key: String = r.get(0)?;
                linked_by_key.insert(key, (r.get(1)?, r.get(2)?, r.get(3)?));
            }
        }

        // 2. Resolve fallback previews from pre-fetched `m.meta_json`, only hitting `message_raw`
        //    for legacy rows whose `meta_json` is NULL.
        let mut xml_previews: HashMap<i64, (String, String)> = HashMap::new();
        let mut need_raw_ids: Vec<i64> = Vec::new();
        for m in &reply_rows {
            let needs_fallback = match m
                .reply_to_key
                .as_deref()
                .and_then(|rk| linked_by_key.get(rk))
            {
                Some((_, ref_sender, ref_text)) => ref_sender.is_empty() || ref_text.is_empty(),
                None => true,
            };
            if !needs_fallback {
                continue;
            }
            if let Some(parsed) = parse_message_meta(m.meta_json.as_deref()) {
                if parsed.reply_sender.is_some() || parsed.reply_text.is_some() {
                    xml_previews.insert(
                        m.id,
                        (
                            parsed.reply_sender.unwrap_or_default(),
                            parsed.reply_text.unwrap_or_default(),
                        ),
                    );
                }
            } else if m.meta_json.is_none() {
                need_raw_ids.push(m.id);
            }
        }

        for chunk in need_raw_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let raw = resolve_raw_json(r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.as_deref());
                let body = extract_raw_json_content(&raw).unwrap_or(raw);
                if let Some(preview) = wx_protocol::rich::extract_reply_preview(&body) {
                    xml_previews.insert(id, preview);
                }
            }
        }

        let mut out = HashMap::with_capacity(reply_rows.len());
        for m in reply_rows {
            let linked = m
                .reply_to_key
                .as_deref()
                .and_then(|rk| linked_by_key.get(rk));
            let xml_preview = xml_previews.remove(&m.id);
            if let Some((ref_id, ref_sender, ref_text)) = linked {
                let (xml_name, xml_text) = xml_preview.unwrap_or_default();
                let sender_name = if !ref_sender.is_empty() {
                    ref_sender.clone()
                } else {
                    xml_name
                };
                let text = if !ref_text.is_empty() {
                    ref_text.chars().take(160).collect()
                } else {
                    xml_text
                };
                out.insert(
                    m.id,
                    ReplyPreview {
                        msg_id: Some(*ref_id),
                        sender_name,
                        text,
                    },
                );
            } else if let Some((sender_name, text)) = xml_preview {
                out.insert(
                    m.id,
                    ReplyPreview {
                        msg_id: None,
                        sender_name,
                        text,
                    },
                );
            }
        }
        Ok(out)
    }

    pub fn list_emoticon_packages(&self) -> Result<Vec<EmoticonPackageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.package_id, p.name, p.author, p.introduction, p.copyright, p.icon_url, p.install_ts,
                    (SELECT COUNT(*) FROM emoticons e WHERE e.package_id = p.package_id) AS item_count
             FROM emoticon_packages p
             ORDER BY COALESCE(p.install_ts, 0) DESC, p.name ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(EmoticonPackageRow {
                package_id: r.get(0)?,
                name: r.get(1)?,
                author: r.get(2)?,
                introduction: r.get(3)?,
                copyright: r.get(4)?,
                icon_url: r.get(5)?,
                install_ts: r.get(6)?,
                item_count: r.get(7)?,
            });
        }
        Ok(out)
    }

    pub fn list_emoticons(
        &self,
        package_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EmoticonRow>> {
        self.list_emoticons_page(package_id, 0, limit)
    }

    /// Indexed paginated emoticon query (blobs first, then unarchived) avoiding full-table sorts.
    pub fn list_emoticons_page(
        &self,
        package_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EmoticonRow>> {
        let mut out = Vec::new();
        if let Some(pid) = package_id {
            let mut stmt = self.conn.prepare(
                "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
                 FROM emoticons WHERE package_id = ?1 ORDER BY updated_ms DESC LIMIT ?2 OFFSET ?3",
            )?;
            let mut rows = stmt.query(params![pid, limit as i64, offset as i64])?;
            while let Some(r) = rows.next()? {
                out.push(EmoticonRow {
                    md5: r.get(0)?,
                    package_id: r.get(1)?,
                    caption: r.get(2)?,
                    emoticon_type: r.get(3)?,
                    blob_sha256: r.get(4)?,
                    cdn_url: r.get(5)?,
                    thumb_url: r.get(6)?,
                });
            }
            return Ok(out);
        }

        // First slice from the indexed `WHERE blob_sha256 IS NOT NULL` set.
        let mut stmt = self.conn.prepare(
            "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
             FROM emoticons
             WHERE blob_sha256 IS NOT NULL
             ORDER BY updated_ms DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let mut rows = stmt.query(params![limit as i64, offset as i64])?;
        while let Some(r) = rows.next()? {
            out.push(EmoticonRow {
                md5: r.get(0)?,
                package_id: r.get(1)?,
                caption: r.get(2)?,
                emoticon_type: r.get(3)?,
                blob_sha256: r.get(4)?,
                cdn_url: r.get(5)?,
                thumb_url: r.get(6)?,
            });
        }
        if out.len() < limit {
            let with_blob_count: usize = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM emoticons WHERE blob_sha256 IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize;
            let rem_limit = limit - out.len();
            let rem_offset = offset.saturating_sub(with_blob_count);
            let mut stmt2 = self.conn.prepare(
                "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
                 FROM emoticons
                 WHERE blob_sha256 IS NULL
                 ORDER BY updated_ms DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let mut rows2 = stmt2.query(params![rem_limit as i64, rem_offset as i64])?;
            while let Some(r) = rows2.next()? {
                out.push(EmoticonRow {
                    md5: r.get(0)?,
                    package_id: r.get(1)?,
                    caption: r.get(2)?,
                    emoticon_type: r.get(3)?,
                    blob_sha256: r.get(4)?,
                    cdn_url: r.get(5)?,
                    thumb_url: r.get(6)?,
                });
            }
        }
        Ok(out)
    }

    pub fn list_solitaires(&self, limit: usize) -> Result<Vec<SolitaireRow>> {
        self.list_solitaires_filtered(None, limit)
    }

    pub fn list_solitaires_filtered(
        &self,
        room_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SolitaireRow>> {
        let room_filter = room_id.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT s.sid, s.room_id,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), s.room_id) AS room_title,
                    s.title, s.header, s.footer, s.content, s.active_ts
             FROM solitaires s
             LEFT JOIN contacts c ON c.handle = s.room_id
             WHERE (?1 IS NULL OR s.room_id = ?1)
             ORDER BY COALESCE(s.active_ts, 0) DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![room_filter, limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(SolitaireRow {
                sid: r.get(0)?,
                room_id: r.get(1)?,
                room_title: r.get(2)?,
                title: r.get(3)?,
                header: r.get(4)?,
                footer: r.get(5)?,
                content: r.get(6)?,
                active_ts: r.get(7)?,
            });
        }
        Ok(out)
    }

    pub fn list_friend_requests(&self, limit: usize) -> Result<Vec<FriendRequestRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.username,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(f.remark,''), f.username) AS display_name,
                    c.avatar_sha256, f.req_type, f.ts, f.content, f.is_sender, f.scene, f.remark, f.labels_json
             FROM friend_requests f
             LEFT JOIN contacts c ON c.handle = f.username
             ORDER BY f.ts DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query([limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(FriendRequestRow {
                id: r.get(0)?,
                username: r.get(1)?,
                display_name: r.get(2)?,
                avatar_sha256: r.get(3)?,
                req_type: r.get(4)?,
                ts: r.get(5)?,
                content: r.get(6)?,
                is_sender: r.get::<_, i64>(7)? != 0,
                scene: r.get(8)?,
                remark: r.get(9)?,
                labels_json: r.get(10)?,
            });
        }
        Ok(out)
    }

    pub fn list_moment_notifications(&self, limit: usize) -> Result<Vec<MomentNotificationRow>> {
        Ok(self.list_moment_notifications_paged(None, limit)?.items)
    }

    pub fn list_moment_notifications_paged(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<MomentNotificationPage> {
        let total: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM moment_notifications", [], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as usize;
        if limit == 0 {
            return Ok(MomentNotificationPage {
                total,
                items: Vec::new(),
                next_cursor: None,
            });
        }
        let lim = limit.min(200);
        let parsed = cursor.and_then(|c| {
            let mut it = c.split(':');
            let ts = it.next()?.parse::<i64>().ok()?;
            let id = it.next()?.parse::<i64>().ok()?;
            Some((ts, id))
        });
        let mut rows_vec = Vec::new();
        let mut has_more = false;
        let (sql, binds): (&str, Vec<rusqlite::types::Value>) = match parsed {
            Some((ts, id)) => (
                "SELECT id, local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content
                 FROM moment_notifications
                 WHERE ts < ?1 OR (ts = ?1 AND id < ?2)
                 ORDER BY ts DESC, id DESC LIMIT ?3",
                vec![ts.into(), id.into(), ((lim + 1) as i64).into()],
            ),
            None => (
                "SELECT id, local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content
                 FROM moment_notifications
                 ORDER BY ts DESC, id DESC LIMIT ?1",
                vec![((lim + 1) as i64).into()],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        while let Some(r) = rows.next()? {
            if rows_vec.len() >= lim {
                has_more = true;
                break;
            }
            rows_vec.push(MomentNotificationRow {
                id: r.get(0)?,
                local_id: r.get(1)?,
                feed_id: r.get(2)?,
                notif_type: r.get(3)?,
                ts: r.get(4)?,
                from_user: r.get(5)?,
                from_nick: r.get(6)?,
                to_user: r.get(7)?,
                to_nick: r.get(8)?,
                content: r.get(9)?,
            });
        }
        let next_cursor = if has_more {
            rows_vec.last().map(|r| format!("{}:{}", r.ts, r.id))
        } else {
            None
        };
        Ok(MomentNotificationPage {
            total,
            items: rows_vec,
            next_cursor,
        })
    }

    /// O(1) lookup of a conversation's latest message timestamp from `room_stats` for cache freshness.
    pub fn room_last_ts(&self, room_id: &str) -> Result<i64> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_ts FROM room_stats WHERE room_id = ?1",
                [room_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Paginated media/files/links belonging to a conversation for the chat InfoPane (B-6).
    ///
    /// Optional `sender` filter:
    /// - `None` / `""` / `"all"` -> all senders
    /// - `"self"` / `"me"` -> outgoing messages sent by the archive owner (`m.outgoing != 0`)
    /// - `"other"` -> incoming messages (`m.outgoing = 0`)
    /// - any other handle -> exact match on `m.sender`
    ///
    /// Performance notes:
    /// - Paginated requests (`cursor.is_some()`) never re-run `COUNT(*)` (`total` is `None`).
    /// - When page 1 fits entirely within `limit` (`!has_more`), `total` is returned as
    ///   `Some(items.len())` with zero extra SQL queries.
    /// - Pass `include_total = false` to always skip `COUNT(*)` when the caller fetches totals
    ///   and sender counts in parallel via `list_room_media_senders`.
    pub fn list_room_media(
        &self,
        room_id: &str,
        kind: &str,
        cursor: Option<&str>,
        limit: usize,
        sender: Option<&str>,
        include_total: bool,
    ) -> Result<RoomMediaPage> {
        #[derive(Clone, Copy)]
        enum SenderFilter<'a> {
            All,
            SelfOnly,
            OtherOnly,
            Handle(&'a str),
        }

        let sender_filter = match sender.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("all") => SenderFilter::All,
            Some("self") | Some("me") => SenderFilter::SelfOnly,
            Some("other") => SenderFilter::OtherOnly,
            Some(h) => SenderFilter::Handle(h),
        };

        let lim = if limit == 0 { 60 } else { limit.min(200) };

        if kind == "link" || kind == "article" {
            let parsed_cur = cursor.and_then(|c| {
                let mut it = c.split(':');
                let ts = it.next()?.parse::<i64>().ok()?;
                let seq = it.next()?.parse::<i64>().ok()?;
                let id = it.next()?.parse::<i64>().ok()?;
                Some((ts, seq, id))
            });

            let mut binds: Vec<rusqlite::types::Value> = vec![room_id.to_string().into()];
            let sender_bind_idx = match sender_filter {
                SenderFilter::Handle(h) => {
                    binds.push(h.to_string().into());
                    Some(binds.len())
                }
                _ => None,
            };
            let cur_bind_start = if let Some((ts, seq, id)) = parsed_cur {
                let start = binds.len() + 1;
                binds.push(ts.into());
                binds.push(seq.into());
                binds.push(id.into());
                Some(start)
            } else {
                None
            };
            let lim_bind = binds.len() + 1;
            binds.push(((lim + 1) as i64).into());

            let sender_sql = match sender_filter {
                SenderFilter::All => String::new(),
                SenderFilter::SelfOnly => " AND m.outgoing != 0".to_string(),
                SenderFilter::OtherOnly => " AND m.outgoing = 0".to_string(),
                SenderFilter::Handle(_) => format!(" AND m.sender = ?{}", sender_bind_idx.unwrap()),
            };
            let cur_sql = match cur_bind_start {
                Some(p) => format!(
                    " AND (m.sent_ts, m.sort_seq, m.id) < (?{p}, ?{p1}, ?{p2})",
                    p = p,
                    p1 = p + 1,
                    p2 = p + 2,
                ),
                None => String::new(),
            };

            // Try the newest eight messages per requested link in rooms with enough references.
            // If that prefix fills the page and its lookahead, no older row can enter the page.
            // Otherwise take the top distinct messages from each branch before merging them.
            // LIMIT 0 skips the unused scans rather than filtering their rows after reading.
            let sql = format!(
                "WITH recent AS MATERIALIZED (
                     SELECT m.id, m.sent_ts, m.sort_seq, m.msg_type, m.sub_type, m.sender, m.outgoing
                     FROM messages m INDEXED BY idx_messages_timeline
                     WHERE m.room_id = ?1 {cur_sql}
                     ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
                     LIMIT CASE WHEN EXISTS (
                         SELECT 1 FROM article_refs WHERE room_id = ?1 LIMIT 1 OFFSET (?{lim_bind} - 1)
                     ) THEN (?{lim_bind} * 8) ELSE 0 END
                 ), probe AS MATERIALIZED (
                     SELECT m.id, m.sent_ts, m.sort_seq FROM recent m
                     WHERE ((m.msg_type = 49 AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135))
                            OR EXISTS (SELECT 1 FROM article_refs ar WHERE ar.room_id = ?1 AND ar.message_id = m.id))
                       {sender_sql}
                     ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC LIMIT ?{lim_bind}
                 ), filled AS MATERIALIZED (
                     SELECT COUNT(*) = ?{lim_bind} AS yes FROM probe
                 ), fallback AS (
                     SELECT * FROM (
                         SELECT m.id, m.sent_ts, m.sort_seq FROM messages m INDEXED BY idx_messages_room_link
                         WHERE m.room_id = ?1
                           AND m.msg_type = 49 AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
                           {sender_sql} {cur_sql}
                         ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
                         LIMIT CASE WHEN (SELECT yes FROM filled) THEN 0 ELSE ?{lim_bind} END
                     )
                     UNION
                     SELECT * FROM (
                         SELECT DISTINCT m.id, m.sent_ts, m.sort_seq
                         FROM article_refs ar
                         JOIN messages m ON m.id = ar.message_id
                         WHERE ar.room_id = ?1 AND m.room_id = ?1 {sender_sql} {cur_sql}
                         ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
                         LIMIT CASE WHEN (SELECT yes FROM filled) THEN 0 ELSE ?{lim_bind} END
                     )
                 ), cand AS MATERIALIZED (
                     SELECT * FROM probe WHERE (SELECT yes FROM filled)
                     UNION ALL
                     SELECT * FROM fallback
                     ORDER BY sent_ts DESC, sort_seq DESC, id DESC LIMIT ?{lim_bind}
                 )
                 SELECT cand.id, cand.sent_ts, cand.sort_seq, m.sender, m.outgoing,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), m.sender),
                        m.text
                 FROM cand
                 JOIN messages m ON m.id = cand.id
                 LEFT JOIN contacts c ON c.handle = m.sender
                 LEFT JOIN room_members rm ON rm.room_id = ?1 AND rm.member_id = m.sender
                 ORDER BY cand.sent_ts DESC, cand.sort_seq DESC, cand.id DESC"
            );

            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
            let mut items = Vec::new();
            let mut last_cursor: Option<String> = None;
            let mut has_more = false;
            while let Some(r) = rows.next()? {
                if items.len() >= lim {
                    has_more = true;
                    break;
                }
                let msg_id: i64 = r.get(0)?;
                let sent_ts: i64 = r.get(1)?;
                let sort_seq: i64 = r.get(2)?;
                let sender_handle: String = r.get(3)?;
                let outgoing = r.get::<_, i64>(4)? != 0;
                let msg_text: String = r.get(6)?;
                last_cursor = Some(format!("{sent_ts}:{sort_seq}:{msg_id}"));
                items.push(RoomMediaItem {
                    message_id: msg_id,
                    sent_ts,
                    sender: sender_handle,
                    outgoing,
                    sender_name: r.get(5)?,
                    blob_sha256: None,
                    thumb_sha256: None,
                    filename: None,
                    size_bytes: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                    link_title: {
                        let t = msg_text.trim();
                        (!t.is_empty()).then(|| t.to_string())
                    },
                    link_url: None,
                    link_source: None,
                    article_id: None,
                    capture_state: None,
                    quality: None,
                    mime: None,
                    blob_status: None,
                });
            }

            // Batch-hydrate article metadata for only the returned page using `idx_article_refs_msg`.
            if !items.is_empty() {
                let placeholders: Vec<String> =
                    (1..=items.len()).map(|i| format!("?{i}")).collect();
                let art_sql = format!(
                    "SELECT r.message_id, a.id, a.title, a.canonical_url, a.capture_state
                     FROM article_refs r
                     JOIN articles a ON a.id = r.article_id
                     WHERE r.message_id IN ({}) AND r.room_id = ?{}
                     ORDER BY r.message_id ASC, r.item_index ASC",
                    placeholders.join(","),
                    items.len() + 1,
                );
                let id_params: Vec<rusqlite::types::Value> = items
                    .iter()
                    .map(|it| it.message_id.into())
                    .chain(std::iter::once(room_id.to_owned().into()))
                    .collect();
                let mut ast = self.conn.prepare(&art_sql)?;
                let mut arows = ast.query(rusqlite::params_from_iter(id_params.iter()))?;
                type ArticleSummaryRow = (i64, Option<String>, Option<String>, Option<String>);
                let mut art_by_msg: BTreeMap<i64, ArticleSummaryRow> = BTreeMap::new();
                while let Some(r) = arows.next()? {
                    let mid: i64 = r.get(0)?;
                    art_by_msg.entry(mid).or_insert((
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ));
                }
                for it in &mut items {
                    if let Some((aid, title, url, state)) = art_by_msg.remove(&it.message_id) {
                        it.article_id = Some(aid);
                        if title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                            it.link_title = title;
                        }
                        it.link_url = url;
                        it.capture_state = state;
                    }
                }
                let external_ids: Vec<i64> = items
                    .iter()
                    .filter(|it| it.article_id.is_none() && it.link_url.is_none())
                    .map(|it| it.message_id)
                    .collect();
                if !external_ids.is_empty() {
                    if let Ok(mut lmap) = self.load_link_card_meta_by_ids(&external_ids) {
                        for it in &mut items {
                            if let Some(meta) = lmap.remove(&it.message_id) {
                                it.link_url = meta.url;
                                it.link_source = meta.source;
                            }
                        }
                    }
                }
            }

            let total = if cursor.is_some() {
                None
            } else if !has_more {
                Some(items.len())
            } else if include_total {
                let senders_page = self.list_room_media_senders(room_id, kind)?;
                Some(senders_page.filtered_total(sender))
            } else {
                None
            };
            let next_cursor = if has_more { last_cursor } else { None };
            return Ok(RoomMediaPage {
                total,
                items,
                next_cursor,
            });
        }

        let role = match kind {
            "image" | "video" | "file" => kind,
            other => bail!("unsupported media kind {other:?}; expected image, video, file, or link"),
        };

        let parsed_cur = cursor.and_then(|c| {
            let mut it = c.splitn(4, ':');
            let ts = it.next()?.parse::<i64>().ok()?;
            let seq = it.next()?.parse::<i64>().ok()?;
            let id = it.next()?.parse::<i64>().ok()?;
            let slot = it.next()?;
            Some((ts, seq, id, slot))
        });

        let mut sql = String::from(
            "SELECT rm.message_id, rm.sent_ts, rm.sort_seq, rm.slot, rm.sender, rm.outgoing,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), rm.sender),
                    ma.blob_sha256, ma.thumb_sha256, ma.filename, b.bytes,
                    ma.duration_ms, ma.width, ma.height,
                    ma.quality, b.mime, b.status
             FROM room_media rm
             JOIN message_attachments ma ON ma.message_id = rm.message_id AND ma.slot = rm.slot
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             LEFT JOIN contacts c ON c.handle = rm.sender
             LEFT JOIN room_members gm ON gm.room_id = rm.room_id AND gm.member_id = rm.sender
             WHERE rm.room_id = ?1 AND rm.role = ?2",
        );
        let mut binds: Vec<rusqlite::types::Value> =
            vec![room_id.to_string().into(), role.to_string().into()];
        match sender_filter {
            SenderFilter::All => {}
            SenderFilter::SelfOnly => sql.push_str(" AND rm.outgoing = 1"),
            SenderFilter::OtherOnly => sql.push_str(" AND rm.outgoing = 0"),
            SenderFilter::Handle(h) => {
                binds.push(h.to_string().into());
                sql.push_str(&format!(" AND rm.outgoing IN (0, 1) AND rm.sender = ?{}", binds.len()));
            }
        }
        if let Some((ts, seq, id, slot)) = parsed_cur {
            let p_ts = binds.len() + 1;
            let p_seq = binds.len() + 2;
            let p_id = binds.len() + 3;
            let p_slot = binds.len() + 4;
            binds.push(ts.into());
            binds.push(seq.into());
            binds.push(id.into());
            binds.push(slot.to_string().into());
            sql.push_str(&format!(
                " AND (rm.sent_ts < ?{p_ts} OR (rm.sent_ts = ?{p_ts} AND (rm.sort_seq < ?{p_seq} OR (rm.sort_seq = ?{p_seq} AND (rm.message_id < ?{p_id} OR (rm.message_id = ?{p_id} AND rm.slot < ?{p_slot}))))))"
            ));
        }
        let p_lim = binds.len() + 1;
        binds.push(((lim + 1) as i64).into());
        sql.push_str(&format!(
            " ORDER BY rm.sent_ts DESC, rm.sort_seq DESC, rm.message_id DESC, rm.slot DESC LIMIT ?{p_lim}"
        ));

        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut items = Vec::new();
        let mut last_cursor: Option<String> = None;
        let mut has_more = false;
        while let Some(r) = rows.next()? {
            if items.len() >= lim {
                has_more = true;
                break;
            }
            let msg_id: i64 = r.get(0)?;
            let sent_ts: i64 = r.get(1)?;
            let sort_seq: i64 = r.get(2)?;
            let slot: String = r.get(3)?;
            last_cursor = Some(format!("{sent_ts}:{sort_seq}:{msg_id}:{slot}"));
            items.push(RoomMediaItem {
                message_id: msg_id,
                sent_ts,
                sender: r.get(4)?,
                outgoing: r.get::<_, i64>(5)? != 0,
                sender_name: r.get(6)?,
                blob_sha256: r.get(7)?,
                thumb_sha256: r.get(8)?,
                filename: r.get(9)?,
                size_bytes: r.get(10)?,
                duration_ms: r.get(11)?,
                width: r.get(12)?,
                height: r.get(13)?,
                link_title: None,
                link_url: None,
                link_source: None,
                article_id: None,
                capture_state: None,
                quality: r.get(14)?,
                mime: r.get(15)?,
                blob_status: r.get(16)?,
            });
        }
        let total = if cursor.is_some() {
            None
        } else if !has_more {
            Some(items.len())
        } else if include_total {
            let senders_page = self.list_room_media_senders(room_id, kind)?;
            Some(senders_page.filtered_total(sender))
        } else {
            None
        };
        let next_cursor = if has_more { last_cursor } else { None };
        Ok(RoomMediaPage {
            total,
            items,
            next_cursor,
        })
    }

    /// Aggregate distinct senders contributing items of `kind` in `room_id`.
    /// Groups in a subquery BEFORE joining `contacts` and `room_members` so large rooms
    /// only perform ~N_senders metadata joins instead of ~N_items joins.
    pub fn list_room_media_senders(
        &self,
        room_id: &str,
        kind: &str,
    ) -> Result<RoomMediaSendersPage> {
        type RawMediaSender = (String, bool, String, Option<String>, Option<String>, usize);
        let mut raw: Vec<RawMediaSender> = Vec::new();
        if kind == "link" || kind == "article" {
            let mut stmt = self.conn.prepare(
                "WITH link_msgs(id, sender, outgoing) AS (
                     SELECT m.id, m.sender, m.outgoing
                     FROM messages m
                     WHERE m.room_id = ?1
                       AND m.msg_type = 49
                       AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
                     UNION
                     SELECT m.id, m.sender, m.outgoing
                     FROM article_refs ar
                     JOIN messages m ON m.id = ar.message_id
                     WHERE ar.room_id = ?1 AND m.room_id = ?1
                 ),
                 agg(sender, is_self, cnt) AS (
                     SELECT sender, CASE WHEN outgoing != 0 THEN 1 ELSE 0 END, COUNT(*)
                     FROM link_msgs
                     GROUP BY CASE WHEN outgoing != 0 THEN 1 ELSE 0 END, sender
                 )
                 SELECT agg.sender,
                        agg.is_self,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), agg.sender),
                        NULLIF(rm.display_name,''),
                        c.avatar_sha256,
                        agg.cnt
                 FROM agg
                 LEFT JOIN contacts c ON c.handle = agg.sender
                 LEFT JOIN room_members rm ON rm.room_id = ?1 AND rm.member_id = agg.sender",
            )?;
            let mut rows = stmt.query([room_id])?;
            while let Some(r) = rows.next()? {
                raw.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?.max(0) as usize,
                ));
            }
        } else {
            let role = match kind {
                "image" | "video" | "file" => kind,
                other => {
                    bail!("unsupported media kind {other:?}; expected image, video, file, or link")
                }
            };
            let mut stmt = self.conn.prepare(
                "WITH agg(sender, is_self, cnt) AS (
                     SELECT rm.sender, rm.outgoing, COUNT(*)
                     FROM room_media rm
                     WHERE rm.room_id = ?1 AND rm.role = ?2
                     GROUP BY rm.outgoing, rm.sender
                 )
                 SELECT agg.sender,
                        agg.is_self,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), agg.sender),
                        NULLIF(gm.display_name,''),
                        c.avatar_sha256,
                        agg.cnt
                 FROM agg
                 LEFT JOIN contacts c ON c.handle = agg.sender
                 LEFT JOIN room_members gm ON gm.room_id = ?1 AND gm.member_id = agg.sender",
            )?;
            let mut rows = stmt.query(params![room_id, role])?;
            while let Some(r) = rows.next()? {
                raw.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?.max(0) as usize,
                ));
            }
        }

        let total: usize = raw.iter().map(|(_, _, _, _, _, c)| *c).sum();
        let mut self_entry: Option<RoomMediaSender> = None;
        let mut senders = Vec::new();
        for (handle, is_self, display_name, room_nickname, avatar_sha256, count) in raw {
            if is_self {
                if let Some(existing) = self_entry.as_mut() {
                    existing.count += count;
                    if existing.handle.is_empty() && !handle.is_empty() {
                        existing.handle = handle;
                    }
                    if existing.room_nickname.is_none() && room_nickname.is_some() {
                        existing.room_nickname = room_nickname;
                    }
                    if existing.avatar_sha256.is_none() && avatar_sha256.is_some() {
                        existing.avatar_sha256 = avatar_sha256;
                    }
                } else {
                    self_entry = Some(RoomMediaSender {
                        handle,
                        display_name,
                        room_nickname,
                        avatar_sha256,
                        is_self: true,
                        count,
                    });
                }
            } else {
                senders.push(RoomMediaSender {
                    handle,
                    display_name,
                    room_nickname,
                    avatar_sha256,
                    is_self: false,
                    count,
                });
            }
        }
        if let Some(se) = self_entry {
            senders.push(se);
        }
        senders.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.is_self.cmp(&a.is_self))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        Ok(RoomMediaSendersPage { total, senders })
    }

    /// Look up non-`original` message attachments matching `(thumb_sha256, role)` so the real-time
    /// collector can upgrade historical videos or images on demand without uploading duplicates or
    /// writing anything when the server already holds `quality = 'original'`.
    pub fn find_thumb_upgrade_targets(
        &self,
        queries: &[ThumbUpgradeQuery],
    ) -> Result<Vec<ThumbUpgradeMatch>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "WITH matched(message_id, slot) AS (
                 SELECT message_id, slot FROM message_attachments
                 WHERE thumb_sha256 = ?1 AND role = ?2 AND quality != 'original'
                 UNION
                 SELECT message_id, slot FROM message_attachments
                 WHERE blob_sha256 = ?1 AND role = ?2 AND quality != 'original'
             )
             SELECT m.msg_key, m.source_key, m.room_id, m.msg_type, ma.slot, ma.role,
                    COALESCE(ma.thumb_sha256, ma.blob_sha256)
             FROM matched
             JOIN message_attachments ma
               ON ma.message_id = matched.message_id AND ma.slot = matched.slot
             JOIN messages m ON m.id = matched.message_id
             LIMIT 64",
        )?;
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut out = Vec::new();
        for q in queries {
            let role = q.role.trim();
            if role != "video" && role != "image" {
                bail!("unsupported upgrade role: {role:?}");
            }
            let sha = q.thumb_sha256.trim().to_ascii_lowercase();
            objects::validate_sha256(&sha)?;
            let mut rows = stmt.query(params![sha, role])?;
            while let Some(r) = rows.next()? {
                let msg_key: String = r.get(0)?;
                let slot: String = r.get(4)?;
                if !seen.insert((msg_key.clone(), slot.clone())) {
                    continue;
                }
                let matched_thumb: Option<String> = r.get(6)?;
                out.push(ThumbUpgradeMatch {
                    thumb_sha256: matched_thumb.unwrap_or_else(|| sha.clone()),
                    role: r.get(5)?,
                    slot,
                    msg_key,
                    source_key: r.get(1)?,
                    room_id: r.get(2)?,
                    msg_type: r.get(3)?,
                });
            }
        }
        Ok(out)
    }

    /// List all message and moment occurrences of a content-addressed blob (B-8).
    pub fn blob_refs(&self, sha256: &str) -> Result<Vec<BlobRefItem>> {
        objects::validate_sha256(sha256)?;
        let mut out = Vec::new();
        {
            // Split `blob_sha256` and `thumb_sha256` into a UNION so SQLite uses both
            // `idx_att_blob` and `idx_att_thumb` instead of full-scanning `message_attachments`.
            let mut stmt = self.conn.prepare(
                "WITH matched(message_id) AS (
                     SELECT message_id FROM message_attachments WHERE blob_sha256 = ?1
                     UNION
                     SELECT message_id FROM message_attachments WHERE thumb_sha256 = ?1
                 )
                 SELECT m.id, m.room_id,
                        COALESCE(NULLIF(rc.remark,''), NULLIF(rc.nickname,''), m.room_id) AS room_title,
                        COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), m.sender) AS sender_name,
                        m.sent_ts
                 FROM matched
                 JOIN messages m ON m.id = matched.message_id
                 LEFT JOIN contacts rc ON rc.handle = m.room_id
                 LEFT JOIN contacts sc ON sc.handle = m.sender
                 ORDER BY m.sent_ts ASC, m.id ASC
                 LIMIT 200",
            )?;
            let mut rows = stmt.query([sha256])?;
            let mut idx = 0usize;
            while let Some(r) = rows.next()? {
                out.push(BlobRefItem {
                    kind: "message".into(),
                    id: r.get(0)?,
                    room_id: Some(r.get(1)?),
                    room_title: Some(r.get(2)?),
                    sender_name: r.get(3)?,
                    ts: r.get(4)?,
                    role: if idx == 0 { "original" } else { "forward" }.into(),
                });
                idx += 1;
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS sender_name,
                        m.posted_ts
                 FROM moment_media mm
                 JOIN moments m ON m.id = mm.moment_id
                 LEFT JOIN contacts c ON c.handle = m.author
                 WHERE mm.blob_sha256 = ?1
                 ORDER BY m.posted_ts ASC
                 LIMIT 100",
            )?;
            let mut rows = stmt.query([sha256])?;
            while let Some(r) = rows.next()? {
                out.push(BlobRefItem {
                    kind: "moment".into(),
                    id: r.get(0)?,
                    room_id: None,
                    room_title: None,
                    sender_name: r.get(1)?,
                    ts: r.get(2)?,
                    role: "moment".into(),
                });
            }
        }
        out.sort_by_key(|it| it.ts);
        Ok(out)
    }

    /// Batch version of `blob_refs` for up to 64 SHA-256 digests in 2 SQL queries.
    pub fn blob_refs_batch(&self, shas: &[String]) -> Result<HashMap<String, Vec<BlobRefItem>>> {
        let mut unique: Vec<String> = Vec::with_capacity(shas.len());
        let mut out: HashMap<String, Vec<BlobRefItem>> = HashMap::with_capacity(shas.len());
        for raw in shas {
            let sha = raw.trim().to_ascii_lowercase();
            objects::validate_sha256(&sha)?;
            if !out.contains_key(&sha) {
                out.insert(sha.clone(), Vec::new());
                unique.push(sha);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }

        // 1. Batched message attachment references using `idx_att_blob` and `idx_att_thumb`.
        {
            let n = unique.len();
            let ph1 = (1..=n).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
            let sql = format!(
                "WITH matched(sha, message_id) AS (
                     SELECT blob_sha256, message_id FROM message_attachments WHERE blob_sha256 IN ({ph1})
                     UNION
                     SELECT thumb_sha256, message_id FROM message_attachments WHERE thumb_sha256 IN ({ph1})
                 )
                 SELECT matched.sha, m.id, m.room_id,
                        COALESCE(NULLIF(rc.remark,''), NULLIF(rc.nickname,''), m.room_id) AS room_title,
                        COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), m.sender) AS sender_name,
                        m.sent_ts
                 FROM matched
                 JOIN messages m ON m.id = matched.message_id
                 LEFT JOIN contacts rc ON rc.handle = m.room_id
                 LEFT JOIN contacts sc ON sc.handle = m.sender
                 ORDER BY matched.sha ASC, m.sent_ts ASC, m.id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() >= 200 {
                        continue;
                    }
                    let role = if list.is_empty() { "original" } else { "forward" };
                    list.push(BlobRefItem {
                        kind: "message".into(),
                        id: r.get(1)?,
                        room_id: Some(r.get(2)?),
                        room_title: Some(r.get(3)?),
                        sender_name: r.get(4)?,
                        ts: r.get(5)?,
                        role: role.into(),
                    });
                }
            }
        }

        // 2. Indexed lookup over `moment_media` for all requested SHA-256 digests.
        {
            let ph = (1..=unique.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT DISTINCT mm.blob_sha256,
                        m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS sender_name,
                        m.posted_ts
                 FROM moment_media mm
                 JOIN moments m ON m.id = mm.moment_id
                 LEFT JOIN contacts c ON c.handle = m.author
                 WHERE mm.blob_sha256 IN ({ph})
                 ORDER BY mm.blob_sha256 ASC, m.posted_ts ASC"
            );
            let mut moment_counts: HashMap<String, usize> = HashMap::new();
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                let cnt = moment_counts.entry(sha.clone()).or_insert(0);
                if *cnt < 100 {
                    *cnt += 1;
                    if let Some(list) = out.get_mut(&sha) {
                        list.push(BlobRefItem {
                            kind: "moment".into(),
                            id: r.get(1)?,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(2)?,
                            ts: r.get(3)?,
                            role: "moment".into(),
                        });
                    }
                }
            }
        }

        // 3. Indexed lookups over `articles.html_sha256`, `article_assets`, `contacts`, `emoticons`,
        //    and `statements` so reverse blob lookups cover all 8 reference sites.
        {
            let ph = (1..=unique.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let art_sql = format!(
                "WITH matched(sha, article_id, role) AS (
                     SELECT html_sha256, id, 'article_html' FROM articles WHERE html_sha256 IN ({ph})
                     UNION
                     SELECT blob_sha256, article_id, 'article_asset' FROM article_assets WHERE blob_sha256 IN ({ph})
                 )
                 SELECT matched.sha, a.id, COALESCE(a.publisher_name, a.publisher_id),
                        COALESCE(a.published_ts, a.captured_ms / 1000, 0), matched.role
                 FROM matched
                 JOIN articles a ON a.id = matched.article_id"
            );
            let mut stmt = self.conn.prepare(&art_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() < 300 {
                        list.push(BlobRefItem {
                            kind: "article".into(),
                            id: r.get(1)?,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(2)?,
                            ts: r.get(3)?,
                            role: r.get(4)?,
                        });
                    }
                }
            }

            let contact_sql = format!(
                "SELECT avatar_sha256, COALESCE(NULLIF(remark,''), NULLIF(nickname,''), handle),
                        updated_ms / 1000
                 FROM contacts
                 WHERE avatar_sha256 IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&contact_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() < 300 {
                        list.push(BlobRefItem {
                            kind: "contact".into(),
                            id: 0,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(1)?,
                            ts: r.get(2)?,
                            role: "avatar".into(),
                        });
                    }
                }
            }

            let em_sql = format!(
                "SELECT blob_sha256, COALESCE(caption, md5)
                 FROM emoticons
                 WHERE blob_sha256 IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&em_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() < 300 {
                        list.push(BlobRefItem {
                            kind: "emoticon".into(),
                            id: 0,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(1)?,
                            ts: 0,
                            role: "sticker".into(),
                        });
                    }
                }
            }

            let st_sql = format!(
                "SELECT blob_sha256, id, COALESCE(filename, source), imported_ms / 1000
                 FROM statements
                 WHERE blob_sha256 IN ({ph})"
            );
            let mut stmt = self.conn.prepare(&st_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() < 300 {
                        list.push(BlobRefItem {
                            kind: "statement".into(),
                            id: r.get(1)?,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(2)?,
                            ts: r.get(3)?,
                            role: "statement".into(),
                        });
                    }
                }
            }
        }

        for list in out.values_mut() {
            list.sort_by_key(|it| it.ts);
        }
        Ok(out)
    }

    /// Fast batched reference count per SHA-256 across messages & moments for search result cards,
    /// eliminating follow-up `/api/blobs/refs-batch` client waterfalls.
    pub fn blob_ref_counts_batch(&self, shas: &[String]) -> Result<HashMap<String, usize>> {
        let mut out: HashMap<String, usize> = HashMap::new();
        let mut unique: Vec<&str> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for sha in shas {
            let trimmed = sha.trim();
            if objects::validate_sha256(trimmed).is_ok() && seen.insert(trimmed) {
                unique.push(trimmed);
                out.insert(trimmed.to_string(), 0);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }
        for chunk in unique.chunks(400) {
            let ph = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let msg_sql = format!(
                "SELECT sha, COUNT(*) FROM (
                     SELECT blob_sha256 AS sha, message_id FROM message_attachments WHERE blob_sha256 IN ({ph})
                     UNION
                     SELECT thumb_sha256 AS sha, message_id FROM message_attachments WHERE thumb_sha256 IN ({ph})
                 ) GROUP BY sha"
            );
            let mut stmt = self.conn.prepare(&msg_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                *out.entry(sha).or_default() += cnt;
            }

            let mom_sql = format!(
                "SELECT blob_sha256, COUNT(DISTINCT moment_id)
                 FROM moment_media
                 WHERE blob_sha256 IN ({ph})
                 GROUP BY blob_sha256"
            );
            let mut stmt = self.conn.prepare(&mom_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                *out.entry(sha).or_default() += cnt;
            }
        }
        Ok(out)
    }

    /// Read an article's `url -> blob_sha256` asset map strictly from the normalized `article_assets` table.
    pub fn article_assets_map(&self, article_id: i64) -> Result<BTreeMap<String, String>> {
        let mut stmt = self.conn.prepare(
            "SELECT url, blob_sha256 FROM article_assets WHERE article_id = ?1",
        )?;
        let mut rows = stmt.query([article_id])?;
        let mut map = BTreeMap::new();
        while let Some(r) = rows.next()? {
            map.insert(r.get(0)?, r.get(1)?);
        }
        Ok(map)
    }

    /// Aggregate all user-assigned tags across messages, articles, and moments via `entity_tags`.
    pub fn list_tags(&self) -> Result<Vec<TagCountRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT tag, COUNT(*) AS cnt
             FROM entity_tags
             GROUP BY tag
             ORDER BY cnt DESC, tag ASC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(TagCountRow {
                    tag: r.get(0)?,
                    count: r.get::<_, i64>(1)?.max(0) as usize,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Count articles grouped by `capture_state` (B-12).
    pub fn article_state_counts(&self) -> Result<BTreeMap<String, usize>> {
        let mut out = BTreeMap::new();
        let mut stmt = self
            .conn
            .prepare("SELECT capture_state, COUNT(*) FROM articles GROUP BY capture_state")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
        }
        Ok(out)
    }

    /// Reset a non-deleted article back to `pending` so the scheduled/CLI fetcher retries it (B-12).
    pub fn queue_article_refetch(&mut self, article_id: i64) -> Result<bool> {
        let state: Option<String> = self
            .conn
            .query_row(
                "SELECT capture_state FROM articles WHERE id = ?1",
                [article_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(st) = state else {
            bail!("article {article_id} not found");
        };
        if st == "deleted" {
            bail!("deleted articles cannot be refetched");
        }
        let now = now_ms();
        self.conn.execute(
            "UPDATE articles SET capture_state = 'pending', updated_ms = ?2 WHERE id = ?1",
            params![article_id, now],
        )?;
        Ok(true)
    }

    /// Saved searches CRUD (B-14).
    pub fn list_saved_searches(&self) -> Result<Vec<SavedSearchRow>> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, name, q, filters_json, last_seen_ts, created_ms, updated_ms
             FROM saved_searches ORDER BY updated_ms DESC, id DESC",
        ) else {
            return Ok(Vec::new());
        };
        let rows = stmt
            .query_map([], |r| {
                Ok(SavedSearchRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    q: r.get(2)?,
                    filters_json: r.get(3)?,
                    last_seen_ts: r.get(4)?,
                    created_ms: r.get(5)?,
                    updated_ms: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_saved_search(
        &mut self,
        name: &str,
        q: &str,
        filters_json: &str,
    ) -> Result<SavedSearchRow> {
        let clean_name = name.trim();
        ensure!(!clean_name.is_empty(), "saved search name must not be empty");
        let now = now_ms();
        let last_seen_ts = now / 1000;
        self.conn.execute(
            "INSERT INTO saved_searches (name, q, filters_json, last_seen_ts, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![clean_name, q.trim(), filters_json, last_seen_ts, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(SavedSearchRow {
            id,
            name: clean_name.to_string(),
            q: q.trim().to_string(),
            filters_json: filters_json.to_string(),
            last_seen_ts,
            created_ms: now,
            updated_ms: now,
        })
    }

    pub fn update_saved_search(
        &mut self,
        id: i64,
        name: Option<&str>,
        last_seen_ts: Option<i64>,
    ) -> Result<SavedSearchRow> {
        let cur = self
            .conn
            .query_row(
                "SELECT id, name, q, filters_json, last_seen_ts, created_ms, updated_ms
                 FROM saved_searches WHERE id = ?1",
                [id],
                |r| {
                    Ok(SavedSearchRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        q: r.get(2)?,
                        filters_json: r.get(3)?,
                        last_seen_ts: r.get(4)?,
                        created_ms: r.get(5)?,
                        updated_ms: r.get(6)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| anyhow!("saved search {id} not found"))?;
        let new_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cur.name)
            .to_string();
        let new_seen = last_seen_ts.unwrap_or(cur.last_seen_ts);
        let now = now_ms();
        self.conn.execute(
            "UPDATE saved_searches SET name = ?2, last_seen_ts = ?3, updated_ms = ?4 WHERE id = ?1",
            params![id, new_name, new_seen, now],
        )?;
        Ok(SavedSearchRow {
            id: cur.id,
            name: new_name,
            q: cur.q,
            filters_json: cur.filters_json,
            last_seen_ts: new_seen,
            created_ms: cur.created_ms,
            updated_ms: now,
        })
    }

    pub fn delete_saved_search(&mut self, id: i64) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM saved_searches WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    /// Lightweight fingerprint of `statements` table to cache `ledger_report()` in memory.
    pub fn statements_fingerprint(&self) -> Result<(i64, i64, i64)> {
        self.conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(imported_ms), 0), COALESCE(MAX(id), 0) FROM statements",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(Into::into)
    }

    /// Coverage counts for OCR and voice transcription enrichment (honest status metrics for B-7).
    ///
    /// OCR coverage is aligned with `wx-db enrich --kind ocr`: eligible blobs are present chat
    /// image attachments (`message_attachments.role = 'image'`) of at least `DEFAULT_OCR_MIN_BYTES`
    /// (10 KiB), plus any smaller chat image that already has recognized text or an `empty`
    /// attempt. Both non-null texts and completed `empty` outcomes count toward `done`.
    pub fn enrich_coverage(&self) -> Result<(i64, i64, i64, i64)> {
        let ge10k_total: i64 = self.conn.query_row(
            "SELECT COUNT(*)
             FROM blobs b
             WHERE b.status = 'present'
               AND b.bytes >= 10240
               AND EXISTS (
                   SELECT 1 FROM message_attachments ma
                   WHERE ma.blob_sha256 = b.sha256
                     AND ma.role = 'image'
                     AND ma.blob_sha256 IS NOT NULL
               )",
            [],
            |r| r.get(0),
        )?;
        let (ocr_text_done, ocr_text_lt10k): (i64, i64) = self.conn.query_row(
            "SELECT
               COUNT(*),
               COALESCE(SUM(CASE WHEN b.bytes < 10240 THEN 1 ELSE 0 END), 0)
             FROM blobs b
             WHERE b.status = 'present'
               AND b.ocr_text IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM message_attachments ma
                   WHERE ma.blob_sha256 = b.sha256
                     AND ma.role = 'image'
                     AND ma.blob_sha256 IS NOT NULL
               )",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (voice_total_base, voice_text_done): (i64, i64) = self.conn.query_row(
            "SELECT
               COUNT(*),
               COALESCE(SUM(CASE WHEN transcript_text IS NOT NULL THEN 1 ELSE 0 END), 0)
             FROM blobs
             WHERE status = 'present'
               AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (ocr_empty_done, ocr_empty_lt10k, voice_empty_done, voice_empty_extra_total) =
            empty_enrich_coverage_adjustments(&self.conn)?;
        let ocr_done = ocr_text_done + ocr_empty_done;
        let ocr_total = ge10k_total + ocr_text_lt10k + ocr_empty_lt10k;
        let voice_done = voice_text_done + voice_empty_done;
        let voice_total = voice_total_base + voice_empty_extra_total;
        Ok((ocr_done, ocr_total, voice_done, voice_total))
    }

    /// Record a freshly downloaded emoticon original blob in `blobs` + `emoticons.blob_sha256`.
    pub fn set_emoticon_blob(
        &mut self,
        md5: &str,
        sha256: &str,
        bytes: u64,
        mime: &str,
    ) -> Result<()> {
        self.set_emoticon_blobs_batch(&[(
            md5.to_string(),
            sha256.to_string(),
            bytes,
            mime.to_string(),
        )])
    }

    /// Record a batch of freshly downloaded emoticon original blobs in a single SQLite transaction.
    pub fn set_emoticon_blobs_batch(&mut self, items: &[(String, String, u64, String)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let tx = self.conn.transaction()?;
        for (md5, sha256, bytes, mime) in items {
            upsert_blob_tx(
                &tx,
                sha256,
                *bytes as i64,
                Some(mime.as_str()),
                Some("image"),
                "present",
                now,
            )?;
            tx.execute(
                "UPDATE emoticons SET blob_sha256 = ?2, updated_ms = ?3
                 WHERE md5 = ?1 AND blob_sha256 IS NOT ?2",
                params![md5.to_ascii_lowercase(), sha256, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn contact_display_map(&self) -> Result<HashMap<String, (String, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT handle, COALESCE(NULLIF(remark,''), NULLIF(nickname,''), handle), avatar_sha256
             FROM contacts",
        )?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            let handle: String = r.get(0)?;
            let mut name: String = r.get(1)?;
            let avatar: Option<String> = r.get(2)?;
            if name == handle {
                if let Some((sys_name, _)) = known_system_contact(&handle) {
                    name = sys_name.to_string();
                }
            }
            map.insert(handle, (name, avatar));
        }
        // Register well-known WeChat hardcoded system boxes even when absent from `contacts`.
        for (handle, sys_name) in [
            ("brandservicebox@hardcode", "服务号"),
            ("brandprivatemsg@hardcode", "服务号私信"),
            ("notifymessage", "服务通知"),
            ("weixin", "微信团队"),
            ("fmessage", "朋友推荐消息"),
            ("moments", "朋友圈"),
        ] {
            map.entry(handle.to_string())
                .or_insert_with(|| (sys_name.to_string(), None));
        }
        // Synthesize readable display names for unnamed `@chatroom` groups from their member names
        // in a single batched query instead of N+1 per-room lookups.
        let unnamed_rooms: Vec<String> = map
            .iter()
            .filter(|(h, (name, _))| {
                (h.ends_with("@chatroom") || h.ends_with("@im.chatroom")) && name == *h
            })
            .map(|(h, _)| h.clone())
            .collect();
        if !unnamed_rooms.is_empty() {
            let room_refs: Vec<&str> = unnamed_rooms.iter().map(String::as_str).collect();
            let synth_titles = self.synthesize_group_titles_batch(&room_refs);
            for (room_id, synth) in synth_titles {
                if let Some(entry) = map.get_mut(&room_id) {
                    entry.0 = synth;
                }
            }
        }
        Ok(map)
    }

    fn synthesize_group_titles_batch(&self, room_ids: &[&str]) -> HashMap<String, String> {
        let mut titles = HashMap::with_capacity(room_ids.len());
        if room_ids.is_empty() {
            return titles;
        }
        for chunk in room_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "WITH ranked AS (
                     SELECT room_id, member_id, display_name,
                            ROW_NUMBER() OVER (PARTITION BY room_id ORDER BY member_id ASC) AS rn
                     FROM room_members
                     WHERE room_id IN ({placeholders})
                 )
                 SELECT r.room_id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(r.display_name,''), r.member_id)
                 FROM ranked r
                 LEFT JOIN contacts c ON c.handle = r.member_id
                 WHERE r.rn <= 5
                 ORDER BY r.room_id ASC, r.rn ASC"
            );
            let Ok(mut stmt) = self.conn.prepare(&sql) else {
                return titles;
            };
            let Ok(mut qrows) = stmt.query(rusqlite::params_from_iter(chunk.iter().copied())) else {
                return titles;
            };
            let mut names_by_room: HashMap<String, Vec<String>> = HashMap::with_capacity(chunk.len());
            while let Ok(Some(r)) = qrows.next() {
                if let (Ok(rid), Ok(name)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                    if !name.trim().is_empty() && !name.ends_with("@chatroom") {
                        names_by_room.entry(rid).or_default().push(name);
                    }
                }
            }
            for &room_id in chunk {
                let title = match names_by_room.remove(room_id) {
                    Some(names) if !names.is_empty() => {
                        let has_more = names.len() > 4;
                        let shown = &names[..names.len().min(4)];
                        let joined = shown.join("、");
                        if has_more {
                            format!("{joined} 等")
                        } else {
                            joined
                        }
                    }
                    _ => "未命名群聊".to_string(),
                };
                titles.insert(room_id.to_string(), title);
            }
        }
        titles
    }

    fn enrich_room_display_titles(&self, rooms: &mut [RoomSummary]) {
        let mut unnamed_indices: Vec<usize> = Vec::new();
        for (idx, r) in rooms.iter_mut().enumerate() {
            if r.title == r.room_id {
                if let Some((sys_name, sys_kind)) = known_system_contact(&r.room_id) {
                    r.title = sys_name.to_string();
                    if r.kind == "person" {
                        r.kind = sys_kind.to_string();
                    }
                } else if r.room_id.ends_with("@chatroom") || r.room_id.ends_with("@im.chatroom") {
                    unnamed_indices.push(idx);
                }
            }
        }
        if !unnamed_indices.is_empty() {
            let mut synth_titles = {
                let unnamed_ids: Vec<&str> = unnamed_indices
                    .iter()
                    .map(|&idx| rooms[idx].room_id.as_str())
                    .collect();
                self.synthesize_group_titles_batch(&unnamed_ids)
            };
            for idx in unnamed_indices {
                if let Some(synth) = synth_titles.remove(&rooms[idx].room_id) {
                    rooms[idx].title = synth;
                }
            }
        }
    }

    pub fn list_moments(&self, before_ts: Option<i64>, limit: usize) -> Result<Vec<MomentRow>> {
        let sql = if before_ts.is_some() {
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS author_name,
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note,
                    (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                     WHERE entity_kind = 'moment' AND entity_id = m.id)
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             WHERE m.posted_ts < ?1
             ORDER BY m.posted_ts DESC, m.id DESC
             LIMIT ?2"
        } else {
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS author_name,
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note,
                    (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                     WHERE entity_kind = 'moment' AND entity_id = m.id)
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             ORDER BY m.posted_ts DESC, m.id DESC
             LIMIT ?1"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = if let Some(ts) = before_ts {
            stmt.query(params![ts, limit as i64])?
        } else {
            stmt.query(params![limit as i64])?
        };
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(MomentRow {
                id: r.get(0)?,
                tid: r.get(1)?,
                author: r.get(2)?,
                author_name: r.get(3)?,
                author_avatar: r.get(4)?,
                posted_ts: r.get(5)?,
                text: r.get(6)?,
                location: r.get(7)?,
                link_title: r.get(8)?,
                link_url: r.get(9)?,
                media_json: r.get(10)?,
                likes_json: r.get(11)?,
                comments_json: r.get(12)?,
                note: r.get(13)?,
                tags_json: r.get(14)?,
            });
        }
        Ok(out)
    }

    pub fn transfers_fingerprint(&self) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(updated_ms), 0) FROM transfers",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn list_transfers(&self, limit: usize) -> Result<Vec<TransferRow>> {
        self.list_transfers_filtered(None, None, None, limit)
    }

    /// Indexed transfer listing pushing `kind` and `[after, before)` predicates into SQL.
    pub fn list_transfers_filtered(
        &self,
        kind: Option<&str>,
        after: Option<i64>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<TransferRow>> {
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(k) = kind {
            binds.push(k.to_string().into());
            conds.push(format!("t.kind = ?{}", binds.len()));
        }
        if let Some(a) = after {
            binds.push(a.into());
            conds.push(format!("t.begin_ts >= ?{}", binds.len()));
        }
        if let Some(b) = before {
            binds.push(b.into());
            conds.push(format!("t.begin_ts < ?{}", binds.len()));
        }
        binds.push((limit as i64).into());
        let where_sql = if conds.is_empty() {
            "1=1".to_string()
        } else {
            conds.join(" AND ")
        };
        let sql = format!(
            "SELECT t.transfer_id, t.kind, t.room_id, t.payer, t.receiver, t.server_id,
                    t.status_code, t.begin_ts, t.modified_ts,
                    m.id, m.outgoing, m.text, m.meta_json, m.raw_json, mr.raw_zstd, m.sender
             FROM transfers t
             LEFT JOIN messages m
               ON t.room_id IS NOT NULL
              AND t.server_id IS NOT NULL
              AND m.msg_key = 'srv:' || t.room_id || ':' || t.server_id
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE {where_sql}
             ORDER BY t.begin_ts DESC
             LIMIT ?{}",
            binds.len()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let kind: String = r.get(1)?;
            let db_payer = non_empty_opt(r.get(3)?);
            let db_receiver = non_empty_opt(r.get(4)?);
            let db_status_code: Option<i64> = r.get(6)?;
            let message_id: Option<i64> = r.get(9)?;
            let outgoing: Option<bool> = r.get::<_, Option<i64>>(10)?.map(|v| v != 0);
            let msg_text: Option<String> = r.get(11)?;
            let msg_meta_json: Option<String> = r.get(12)?;
            let msg_legacy_raw: Option<String> = r.get(13)?;
            let msg_raw_zstd: Option<Vec<u8>> = r.get(14)?;
            let msg_sender = non_empty_opt(r.get(15)?)
                .filter(|s| !is_group_room_id(s));

            let (extracted, is_group_split) = if let Some(meta) =
                parse_message_meta(msg_meta_json.as_deref())
            {
                let xml_status_code = wx_protocol::rich::transfer_status_code_from_subtype(
                    meta.pay_subtype.as_deref(),
                );
                let mut ex = ExtractedTransferFields {
                    amount: meta.transfer_amount,
                    memo: meta.transfer_memo,
                    payer: meta.transfer_payer,
                    receiver: meta.transfer_receiver,
                    xml_status_code,
                };
                if ex.amount.is_none() || ex.memo.is_none() {
                    let fb = extract_transfer_msg_fields(&kind, msg_text.as_deref(), None);
                    if ex.amount.is_none() {
                        ex.amount = fb.amount;
                    }
                    if ex.memo.is_none() {
                        ex.memo = fb.memo;
                    }
                }
                (
                    ex,
                    kind == "red_envelope" && meta.is_group_split.unwrap_or(false),
                )
            } else {
                let msg_raw_json = msg_legacy_raw
                    .map(|legacy| resolve_raw_json(legacy, msg_raw_zstd.as_deref()));
                let ex = extract_transfer_msg_fields(
                    &kind,
                    msg_text.as_deref(),
                    msg_raw_json.as_deref(),
                );
                let gs = kind == "red_envelope"
                    && msg_raw_json
                        .as_deref()
                        .is_some_and(wx_protocol::rich::is_group_split_xml);
                (ex, gs)
            };
            let payer = db_payer.or(extracted.payer).or(msg_sender);
            let receiver = db_receiver.or(extracted.receiver);
            let status_code =
                refine_transfer_status_code(&kind, db_status_code, extracted.xml_status_code);
            out.push(TransferRow {
                transfer_id: r.get(0)?,
                kind,
                room_id: non_empty_opt(r.get(2)?),
                payer,
                receiver,
                server_id: r.get(5)?,
                status_code,
                begin_ts: r.get(7)?,
                modified_ts: r.get(8)?,
                message_id,
                outgoing,
                amount: extracted.amount,
                memo: extracted.memo,
                is_group_split,
            });
        }
        Ok(out)
    }

    pub fn list_statements(&self) -> Result<Vec<StatementRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, blob_sha256, source, period_start, period_end, filename, imported_ms, note
             FROM statements
             ORDER BY imported_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(StatementRow {
                    id: r.get(0)?,
                    blob_sha256: r.get(1)?,
                    source: r.get(2)?,
                    period_start: r.get(3)?,
                    period_end: r.get(4)?,
                    filename: r.get(5)?,
                    imported_ms: r.get(6)?,
                    note: r.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

}
