//! Conversation listings, room summaries, search candidates, room media, members, and contacts.
use super::super::*;
use super::ROOM_KIND_SQL;

impl ArchiveDb {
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

        let sql = format!(
            "SELECT rs.room_id,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rs.room_id) AS title,
                    {ROOM_KIND_SQL} AS kind,
                    c.pinned_ts,
                    rs.last_ts
             FROM room_stats rs
             LEFT JOIN contacts c ON c.handle = rs.room_id
             WHERE rs.msg_count > 0
               AND (?1 IS NULL OR {ROOM_KIND_SQL} = ?1)
               AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))"
        );
        let mut stmt = self.conn.prepare(&sql)?;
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
                } else if is_group_room_id(&room_id) {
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
                           {ROOM_KIND_SQL} AS kind,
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

        let count_sql = format!(
            "SELECT COUNT(*)
             FROM room_stats rs
             LEFT JOIN contacts c ON c.handle = rs.room_id
             WHERE rs.msg_count > 0
               AND (?1 IS NULL OR {ROOM_KIND_SQL} = ?1)
               AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))"
        );
        let total: usize = self
            .conn
            .query_row(&count_sql, params![kind_filter, pinned_flag], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as usize;

        let sql = format!(
            "WITH page AS MATERIALIZED (
                SELECT rs.room_id, rs.msg_count, rs.last_ts,
                       c.remark, c.nickname,
                       {ROOM_KIND_SQL} AS kind,
                       c.avatar_sha256,
                       c.announcement, c.announcement_editor, c.announcement_ts,
                       c.owner, c.signature, c.region, c.labels_json,
                       c.pinned_ts, COALESCE(c.is_hidden, 0) AS is_hidden, c.draft
                FROM room_stats rs
                LEFT JOIN contacts c ON c.handle = rs.room_id
                WHERE rs.msg_count > 0
                  AND (?1 IS NULL OR {ROOM_KIND_SQL} = ?1)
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
                     WHEN lm.outgoing != 0 THEN COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), '我')
                     ELSE COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), lm.sender)
                   END AS last_sender_name,
                   lm.msg_type AS last_msg_type
            FROM hydrated h
            LEFT JOIN messages lm ON lm.id = h.last_msg_id
            LEFT JOIN contacts sc ON sc.handle = lm.sender
            ORDER BY (CASE WHEN h.pinned_ts IS NOT NULL AND h.pinned_ts > 0 THEN 1 ELSE 0 END) DESC,
                     h.last_ts DESC,
                     h.room_id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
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
        let kind = infer_room_kind(room_id);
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
            let member_id: String = r.get(0)?;
            let mut display_name: String = r.get(1)?;
            let room_nickname: Option<String> = r.get(2)?;
            if display_name == member_id && member_id == self.meta.account {
                display_name = room_nickname
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("我")
                    .to_string();
            }
            out.push(RoomMemberRow {
                member_id,
                display_name,
                room_nickname,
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
                        CASE
                          WHEN m.outgoing != 0 THEN COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), '我')
                          ELSE COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), m.sender)
                        END,
                        m.text,
                        c.avatar_sha256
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
                    sender_avatar: r.get(7)?,
                    blob_sha256: None,
                    thumb_sha256: None,
                    live_video_sha256: None,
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
                    "SELECT r.message_id, a.id, a.title, a.canonical_url, a.capture_state,
                            (SELECT aa.blob_sha256 FROM article_assets aa
                             WHERE aa.article_id = a.id AND aa.blob_sha256 != ''
                             ORDER BY aa.url ASC
                             LIMIT 1) AS cover_sha256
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
                type ArticleSummaryRow = (i64, Option<String>, Option<String>, Option<String>, Option<String>);
                let mut art_by_msg: BTreeMap<i64, ArticleSummaryRow> = BTreeMap::new();
                while let Some(r) = arows.next()? {
                    let mid: i64 = r.get(0)?;
                    art_by_msg.entry(mid).or_insert((
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ));
                }
                for it in &mut items {
                    if let Some((aid, title, url, state, cover)) = art_by_msg.remove(&it.message_id) {
                        it.article_id = Some(aid);
                        if title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                            it.link_title = title;
                        }
                        it.link_url = url;
                        it.capture_state = state;
                        if cover.is_some() {
                            it.thumb_sha256 = cover;
                        }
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

        let live_video_col = if role == "image" {
            "(SELECT lv.blob_sha256 FROM message_attachments lv
              WHERE lv.message_id = rm.message_id AND lv.role = 'live_video' AND lv.blob_sha256 != ''
              ORDER BY lv.slot LIMIT 1)"
        } else {
            "NULL"
        };
        let mut sql = format!(
            "SELECT rm.message_id, rm.sent_ts, rm.sort_seq, rm.slot, rm.sender, rm.outgoing,
                    CASE
                      WHEN rm.outgoing != 0 THEN COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), '我')
                      ELSE COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), rm.sender)
                    END,
                    ma.blob_sha256, ma.thumb_sha256, ma.filename, b.bytes,
                    ma.duration_ms, ma.width, ma.height,
                    ma.quality, b.mime, b.status,
                    c.avatar_sha256, {live_video_col}
             FROM room_media rm
             JOIN message_attachments ma ON ma.message_id = rm.message_id AND ma.slot = rm.slot
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             LEFT JOIN contacts c ON c.handle = rm.sender
             LEFT JOIN room_members gm ON gm.room_id = rm.room_id AND gm.member_id = rm.sender
             WHERE rm.room_id = ?1 AND rm.role = ?2"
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
                sender_avatar: r.get(17)?,
                blob_sha256: r.get(7)?,
                thumb_sha256: r.get(8)?,
                live_video_sha256: r.get(18)?,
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
                     FROM messages m INDEXED BY idx_messages_room_link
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

    /// Per-month and per-day message counts for a room, grouped in the caller's local timezone
    /// offset (`tz_offset_mins`, e.g. `480` for UTC+8).
    pub fn room_calendar(
        &self,
        room_id: &str,
        year: Option<i32>,
        tz_offset_mins: i32,
    ) -> Result<RoomCalendarResponse> {
        let tz_secs = (tz_offset_mins.clamp(-840, 840) as i64) * 60;
        let mut month_counts: BTreeMap<(i32, u32), usize> = BTreeMap::new();
        let mut day_counts: BTreeMap<(i32, u32, u32), usize> = BTreeMap::new();
        let mut years_set: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
        let mut latest_year: Option<i32> = None;

        let mut flush_day = |day_num: i64, count: usize| {
            let (cy, cm, cd) = civil_from_unix_secs(day_num.saturating_mul(86_400));
            years_set.insert(cy);
            *month_counts.entry((cy, cm)).or_insert(0) += count;
            match year {
                Some(target) => {
                    if cy == target {
                        *day_counts.entry((cy, cm, cd)).or_insert(0) += count;
                    }
                }
                None => {
                    if latest_year != Some(cy) {
                        day_counts.clear();
                        latest_year = Some(cy);
                    }
                    *day_counts.entry((cy, cm, cd)).or_insert(0) += count;
                }
            }
        };

        // Single covering-index pass over `idx_messages_timeline` (already ordered by `sent_ts`):
        // bucket consecutive same-day runs in integer arithmetic without per-row SQLite `strftime`
        // calls or temp B-trees, computing both monthly and target-year daily counts in one scan.
        {
            let mut stmt = self.conn.prepare_cached(
                "SELECT sent_ts
                 FROM messages INDEXED BY idx_messages_timeline
                 WHERE room_id = ?1
                 ORDER BY sent_ts ASC",
            )?;
            let mut rows = stmt.query([room_id])?;
            let mut cur_day: Option<i64> = None;
            let mut run_count: usize = 0;
            while let Some(r) = rows.next()? {
                let sent_ts: i64 = r.get(0)?;
                let day_num = sent_ts.saturating_add(tz_secs).div_euclid(86_400);
                if cur_day == Some(day_num) {
                    run_count += 1;
                } else {
                    if let Some(prev) = cur_day {
                        flush_day(prev, run_count);
                    }
                    cur_day = Some(day_num);
                    run_count = 1;
                }
            }
            if let Some(prev) = cur_day {
                flush_day(prev, run_count);
            }
        }

        let years: Vec<i32> = years_set.into_iter().collect();
        let months: BTreeMap<String, usize> = month_counts
            .into_iter()
            .map(|((y, m), cnt)| (format!("{y:04}-{m:02}"), cnt))
            .collect();
        let days: BTreeMap<String, usize> = day_counts
            .into_iter()
            .map(|((y, m, d), cnt)| (format!("{y:04}-{m:02}-{d:02}"), cnt))
            .collect();
        Ok(RoomCalendarResponse {
            years,
            months,
            days,
        })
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
                    if !name.trim().is_empty() && !is_group_room_id(&name) {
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
                } else if is_group_room_id(&r.room_id) {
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
}
