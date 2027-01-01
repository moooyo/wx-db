//! Message timelines, context windows, filtered message queries, attachments, and rich enrichment.
use super::super::*;
use super::{load_message_attachments, read_message_row, SQL_IN_CHUNK_SIZE};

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

    /// Choose between `idx_messages_sender_ts (sender, sent_ts)` and `idx_messages_timeline` when
    /// filtering a single room by `sender`, avoiding both a 500+ MB composite index and full-room
    /// scans for rare members in million-message group chats.
    fn should_use_sender_index(&self, room_id: &str, sender: &str) -> bool {
        const SMALL_ROOM_THRESHOLD: i64 = 2_000;
        const SENDER_PROBE_CAP: i64 = 50_000;
        let room_count: i64 = self
            .conn
            .query_row(
                "SELECT msg_count FROM room_stats WHERE room_id = ?1",
                [room_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if room_count <= SMALL_ROOM_THRESHOLD {
            return false;
        }
        let probe_limit = room_count.min(SENDER_PROBE_CAP);
        let sender_probe: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM (
                     SELECT 1 FROM messages INDEXED BY idx_messages_sender_ts
                     WHERE sender = ?1
                     LIMIT ?2
                 )",
                params![sender, probe_limit],
                |r| r.get(0),
            )
            .unwrap_or(probe_limit);
        sender_probe < probe_limit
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
            (Some(snd), Some((ts, seq, id))) => {
                if self.should_use_sender_index(room_id, snd) {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_sender_ts
                         WHERE sender = ?2
                           AND room_id = ?1
                           AND sent_ts <= ?3
                           AND (sent_ts, sort_seq, id) < (?3, ?4, ?5)
                         ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                         LIMIT ?6",
                        params![room_id, snd, ts, seq, id, limit as i64],
                    )?
                } else {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_timeline
                         WHERE room_id = ?1
                           AND sender = ?2
                           AND (sent_ts, sort_seq, id) < (?3, ?4, ?5)
                         ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                         LIMIT ?6",
                        params![room_id, snd, ts, seq, id, limit as i64],
                    )?
                }
            }
            (Some(snd), None) => {
                if self.should_use_sender_index(room_id, snd) {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_sender_ts
                         WHERE sender = ?2
                           AND room_id = ?1
                         ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                         LIMIT ?3",
                        params![room_id, snd, limit as i64],
                    )?
                } else {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_timeline
                         WHERE room_id = ?1
                           AND sender = ?2
                         ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                         LIMIT ?3",
                        params![room_id, snd, limit as i64],
                    )?
                }
            }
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
            Some(snd) => {
                if self.should_use_sender_index(room_id, snd) {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_sender_ts
                         WHERE sender = ?2
                           AND room_id = ?1
                           AND sent_ts >= ?3
                           AND (sent_ts, sort_seq, id) > (?3, ?4, ?5)
                         ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                         LIMIT ?6",
                        params![room_id, snd, ts, seq, id, limit as i64],
                    )
                } else {
                    self.query_messages_sql(
                        "INDEXED BY idx_messages_timeline
                         WHERE room_id = ?1
                           AND sender = ?2
                           AND (sent_ts, sort_seq, id) > (?3, ?4, ?5)
                         ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                         LIMIT ?6",
                        params![room_id, snd, ts, seq, id, limit as i64],
                    )
                }
            }
            None => self.query_messages_sql(
                "WHERE room_id = ?1
                   AND (sent_ts, sort_seq, id) > (?2, ?3, ?4)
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
            if let Some(tag) = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                binds.push(rusqlite::types::Value::Text(tag.to_string()));
                // Uncorrelated IN subquery lets SQLite drive from `idx_entity_tags_tag` and seek
                // `messages` by PK instead of scanning all messages rows.
                conds.push(format!(
                    "m.id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'message' AND et.tag = ?{})",
                    binds.len()
                ));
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
                fallback: false,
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

        // Disjunctive facets: room, sender, month, day, kind. Skipped when facets are disabled or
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
                let (mc, mut mb) = build_where(Some("month"));
                let w = if mc.is_empty() {
                    "1=1".to_string()
                } else {
                    mc.join(" AND ")
                };
                let tz_secs = i64::from(q.tz_offset_mins.clamp(-840, 840)) * 60;
                mb.push(rusqlite::types::Value::Integer(tz_secs));
                let tz_idx = mb.len();
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT strftime('%Y-%m-%d', m.sent_ts + ?{tz_idx}, 'unixepoch') AS ymd, COUNT(*)
                     FROM messages m
                     WHERE {w}
                     GROUP BY ymd"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(mb.iter()))?;
                while let Some(r) = rows.next()? {
                    if let Ok(Some(ymd)) = r.get::<_, Option<String>>(0) {
                        let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                        if cnt > 0 && ymd.len() >= 7 && ymd.is_ascii() {
                            *facets.month.entry(ymd[..7].to_string()).or_default() += cnt;
                            facets.day.insert(ymd, cnt);
                        }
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
                let kinds = ["body", "ocr", "voice", "forward", "file"];
                let sum_exprs: Vec<String> = kinds
                    .iter()
                    .map(|k| {
                        let pred = kind_sql_predicate(k).expect("known kind predicate");
                        format!("COALESCE(SUM(CASE WHEN ({pred}) THEN 1 ELSE 0 END), 0)")
                    })
                    .collect();
                let sql = format!(
                    "SELECT {} FROM messages m WHERE {base_w}",
                    sum_exprs.join(", ")
                );
                let counts: [i64; 5] = self.conn.query_row(
                    &sql,
                    rusqlite::params_from_iter(kb.iter()),
                    |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]),
                )?;
                for (k, cnt) in kinds.into_iter().zip(counts) {
                    if cnt > 0 {
                        facets.kind.insert(k.to_string(), cnt as usize);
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
                    if let Some(img_att) = row_atts.iter().find(|a| a.role == "image") {
                        hit_attachment = Some(to_hit_att(img_att));
                        if let Some(ocr) = img_att.ocr_text.as_deref().filter(|s| !s.trim().is_empty()) {
                            snippets.push(crate::search::Snippet {
                                kind: "ocr".to_string(),
                                text: ocr.to_string(),
                                spans: Vec::new(),
                                offset_ms: None,
                            });
                        }
                    }
                }
                if snippets.is_empty() {
                    if !text.trim().is_empty() {
                        snippets.push(crate::search::Snippet {
                            kind: "body".to_string(),
                            text,
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                    } else if let Some(att) = row_atts.first() {
                        let fallback = if let Some(fname) =
                            att.filename.as_deref().filter(|s| !s.trim().is_empty())
                        {
                            format!("[文件] {fname}")
                        } else {
                            let has_live = row_atts.iter().any(|a| a.role == "live_video");
                            match att.role.as_str() {
                                "image" if has_live => "[实况照片]".to_string(),
                                "image" => "[图片]".to_string(),
                                "video" | "live_video" => "[视频]".to_string(),
                                "audio" | "voice" => "[语音]".to_string(),
                                "file" => "[文件]".to_string(),
                                _ => "[附件]".to_string(),
                            }
                        };
                        snippets.push(crate::search::Snippet {
                            kind: "body".to_string(),
                            text: fallback,
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                    }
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
                semantic: false,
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
            fallback: false,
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
                xml_by_id.insert(m.id, meta.into_parsed_transfer());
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
            if let Some(md5) = parse_message_meta(m.meta_json.as_deref())
                .and_then(MessageMeta::into_sticker_md5)
            {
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
        let mut out: HashMap<i64, Vec<MessageArticleRef>> = HashMap::new();
        for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT r.message_id, a.id, r.item_index, COALESCE(a.title, ''), a.author,
                        a.publisher_name, a.canonical_url, a.capture_state,
                        (SELECT aa.blob_sha256 FROM article_assets aa
                         WHERE aa.article_id = a.id AND aa.blob_sha256 != ''
                         ORDER BY aa.url ASC
                         LIMIT 1) AS cover_sha256
                 FROM article_refs r
                 JOIN articles a ON a.id = r.article_id
                 WHERE r.message_id IN ({placeholders})
                 ORDER BY r.message_id ASC, r.item_index ASC, a.id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut qrows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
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
                    cover_sha256: r.get(8)?,
                });
            }
        }
        Ok(out)
    }

    pub(super) fn load_link_card_meta_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, wx_protocol::rich::LinkCardMeta>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out = HashMap::new();
        for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut qrows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = qrows.next()? {
                let msg_id: i64 = r.get(0)?;
                let meta_json: Option<String> = r.get(1)?;
                let meta = if let Some(parsed) = parse_message_meta(meta_json.as_deref()) {
                    parsed.into_link_card_meta()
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
                    let lm = parsed.into_link_card_meta();
                    if lm.url.is_some() || lm.source.is_some() {
                        out.insert(m.id, lm);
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
}
