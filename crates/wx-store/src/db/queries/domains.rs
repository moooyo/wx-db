//! Domain queries for articles, Moments, emoticons, solitaires, friend requests, saved searches,
//! tags, statements, and transfers.
use super::super::*;
use super::SQL_IN_CHUNK_SIZE;

struct SolitaireMsgCandidate {
    id: i64,
    sent_ts: i64,
    sort_seq: i64,
    recalled: bool,
    text: String,
}

fn strip_solitaire_marker(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        if let Some(rest) = s.strip_prefix("#接龙") {
            s = rest.trim();
        } else if let Some(rest) = s.strip_prefix("#Group Note") {
            s = rest.trim();
        } else {
            break;
        }
    }
    s
}

fn strip_solitaire_entry_prefix(line: &str) -> &str {
    let s = strip_solitaire_marker(line);
    let bytes = s.as_bytes();
    let mut digits_end = 0;
    while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
        digits_end += 1;
    }
    if digits_end > 0 {
        let rest = &s[digits_end..];
        for sep in [".", "、", "．", ")", "）"] {
            if let Some(after_sep) = rest.strip_prefix(sep) {
                return after_sep.trim();
            }
        }
    }
    s
}

fn extract_solitaire_subject_needle(s: &SolitaireRow) -> Option<String> {
    for src in [s.header.as_deref(), s.title.as_deref()]
        .into_iter()
        .flatten()
    {
        for line in src.lines() {
            let cleaned = strip_solitaire_marker(line);
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn extract_solitaire_entry_needles(s: &SolitaireRow) -> Vec<String> {
    let text: std::borrow::Cow<'_, str> = if s.content.contains("<solitaire") {
        let parsed = wx_protocol::rich::parse_solitaire_content(&s.content, |_| None);
        if parsed == s.content {
            return Vec::new();
        }
        std::borrow::Cow::Owned(parsed)
    } else {
        std::borrow::Cow::Borrowed(s.content.as_str())
    };

    let mut all = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        let cleaned = strip_solitaire_entry_prefix(line);
        if cleaned.chars().count() < 2 || cleaned.starts_with("wxid_") {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            all.push(cleaned.to_string());
        }
    }
    if all.len() <= 6 {
        return all;
    }
    let mut kept = Vec::with_capacity(6);
    kept.extend(all[..4].iter().cloned());
    kept.extend(all[all.len() - 2..].iter().cloned());
    kept
}

fn select_best_solitaire_candidate(
    candidates: &[SolitaireMsgCandidate],
    subject_needle: Option<&str>,
    entry_needles: &[String],
    active_ts: Option<i64>,
    allow_tight_time_only: bool,
) -> Option<i64> {
    candidates
        .iter()
        .filter_map(|cand| {
            let subject_match = subject_needle.is_some_and(|n| cand.text.contains(n));
            let entry_matches = entry_needles
                .iter()
                .filter(|n| cand.text.contains(n.as_str()))
                .count();
            let time_dist = active_ts
                .map(|ts| cand.sent_ts.abs_diff(ts))
                .unwrap_or(u64::MAX);
            let qualified =
                subject_match || entry_matches > 0 || (allow_tight_time_only && time_dist <= 5);
            if !qualified {
                return None;
            }
            Some((
                (
                    !cand.recalled,
                    subject_match,
                    entry_matches,
                    std::cmp::Reverse(time_dist),
                    cand.sent_ts,
                    cand.sort_seq,
                    cand.id,
                ),
                cand.id,
            ))
        })
        .max_by_key(|(key, _)| *key)
        .map(|(_, id)| id)
}

impl ArchiveDb {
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
        let mut out = {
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
                    message_id: None,
                });
            }
            out
        };
        for row in &mut out {
            row.message_id = self.resolve_solitaire_message_id(row)?;
        }
        Ok(out)
    }

    fn resolve_solitaire_message_id(&self, s: &SolitaireRow) -> Result<Option<i64>> {
        let Some(rid) = s
            .room_id
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        else {
            return Ok(None);
        };
        let active_ts = s
            .active_ts
            .filter(|&t| t > 0)
            .map(|t| if t > 10_000_000_000 { t / 1000 } else { t });
        let subject_needle = extract_solitaire_subject_needle(s);
        let entry_needles = extract_solitaire_entry_needles(s);

        fn read_solitaire_candidate(
            r: &rusqlite::Row<'_>,
        ) -> rusqlite::Result<SolitaireMsgCandidate> {
            Ok(SolitaireMsgCandidate {
                id: r.get(0)?,
                sent_ts: r.get(1)?,
                sort_seq: r.get(2)?,
                recalled: r.get::<_, i64>(3)? != 0,
                text: r.get(4)?,
            })
        }

        // Pass 1: tight indexed time window around `active_ts` via `idx_messages_timeline`.
        if let Some(ts) = active_ts {
            let mut stmt = self.conn.prepare_cached(
                "SELECT id, sent_ts, sort_seq, recalled, text
                 FROM messages
                 WHERE room_id = ?1
                   AND sent_ts BETWEEN ?2 AND ?3
                   AND (msg_type = 1 OR (msg_type = 49 AND sub_type IN (1, 53)))
                   AND (instr(text, '#接龙') > 0 OR instr(text, '#Group Note') > 0)
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT 32",
            )?;
            let cands = stmt
                .query_map(
                    params![rid, ts.saturating_sub(3600), ts.saturating_add(3600)],
                    read_solitaire_candidate,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if let Some(mid) = select_best_solitaire_candidate(
                &cands,
                subject_needle.as_deref(),
                &entry_needles,
                active_ts,
                true,
            ) {
                return Ok(Some(mid));
            }
        }

        if subject_needle.is_none() && entry_needles.is_empty() {
            return Ok(None);
        }

        // Pass 2: bounded backward scan (capped at 500 indexed rows) using two dedicated
        // statements so SQLite always seeks `idx_messages_timeline`.
        let cands = if let Some(ts) = active_ts {
            let mut stmt = self.conn.prepare_cached(
                "WITH recent AS MATERIALIZED (
                     SELECT id, sent_ts, sort_seq, recalled, msg_type, sub_type, text
                     FROM messages
                     WHERE room_id = ?1 AND sent_ts <= ?2
                     ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                     LIMIT 500
                 )
                 SELECT id, sent_ts, sort_seq, recalled, text
                 FROM recent
                 WHERE (msg_type = 1 OR (msg_type = 49 AND sub_type IN (1, 53)))
                   AND (instr(text, '#接龙') > 0 OR instr(text, '#Group Note') > 0)",
            )?;
            let rows = stmt
                .query_map(
                    params![rid, ts.saturating_add(86_400)],
                    read_solitaire_candidate,
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            let mut stmt = self.conn.prepare_cached(
                "WITH recent AS MATERIALIZED (
                     SELECT id, sent_ts, sort_seq, recalled, msg_type, sub_type, text
                     FROM messages
                     WHERE room_id = ?1
                     ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                     LIMIT 500
                 )
                 SELECT id, sent_ts, sort_seq, recalled, text
                 FROM recent
                 WHERE (msg_type = 1 OR (msg_type = 49 AND sub_type IN (1, 53)))
                   AND (instr(text, '#接龙') > 0 OR instr(text, '#Group Note') > 0)",
            )?;
            let rows = stmt
                .query_map(params![rid], read_solitaire_candidate)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };

        Ok(select_best_solitaire_candidate(
            &cands,
            subject_needle.as_deref(),
            &entry_needles,
            active_ts,
            false,
        ))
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
                "SELECT mn.id, mn.local_id, mn.feed_id, mn.notif_type, mn.ts, mn.from_user,
                        COALESCE(NULLIF(fc.remark,''), NULLIF(fc.nickname,''), NULLIF(mn.from_nick,''), mn.from_user),
                        mn.to_user, mn.to_nick, mn.content,
                        fc.avatar_sha256, m.id, m.text, m.media_json
                 FROM moment_notifications mn
                 LEFT JOIN contacts fc ON fc.handle = mn.from_user
                 LEFT JOIN moments m ON m.tid = mn.feed_id
                 WHERE mn.ts < ?1 OR (mn.ts = ?1 AND mn.id < ?2)
                 ORDER BY mn.ts DESC, mn.id DESC LIMIT ?3",
                vec![ts.into(), id.into(), ((lim + 1) as i64).into()],
            ),
            None => (
                "SELECT mn.id, mn.local_id, mn.feed_id, mn.notif_type, mn.ts, mn.from_user,
                        COALESCE(NULLIF(fc.remark,''), NULLIF(fc.nickname,''), NULLIF(mn.from_nick,''), mn.from_user),
                        mn.to_user, mn.to_nick, mn.content,
                        fc.avatar_sha256, m.id, m.text, m.media_json
                 FROM moment_notifications mn
                 LEFT JOIN contacts fc ON fc.handle = mn.from_user
                 LEFT JOIN moments m ON m.tid = mn.feed_id
                 ORDER BY mn.ts DESC, mn.id DESC LIMIT ?1",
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
            let media_json: Option<String> = r.get(13)?;
            let moment_thumb_sha256 = media_json.as_deref().and_then(|s| {
                let arr: Vec<serde_json::Value> = serde_json::from_str(s).ok()?;
                let first = arr.first()?;
                first
                    .get("thumb_sha256")
                    .or_else(|| first.get("blob_sha256"))
                    .and_then(|v| v.as_str())
                    .filter(|h| !h.is_empty())
                    .map(str::to_string)
            });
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
                from_avatar: r.get(10)?,
                moment_id: r.get(11)?,
                moment_text: r.get(12)?,
                moment_thumb_sha256,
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

    /// Reset a non-deleted article back to `pending` and clear any prior retry/backoff state
    /// so the scheduled/CLI fetcher retries it cleanly (B-12).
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
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE articles SET capture_state = 'pending', updated_ms = ?2 WHERE id = ?1",
            params![article_id, now],
        )?;
        tx.execute(
            "DELETE FROM article_fetch_state WHERE article_id = ?1",
            [article_id],
        )?;
        tx.commit()?;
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

    /// Batch-hydrate `article_id` and `cover_sha256` for Moment rows whose `link_url` matches an
    /// archived article in `articles` via normalized `canonical_key` (primary unique-index lookup)
    /// or `canonical_url` fallback (indexed via `idx_articles_canonical_url`).
    pub fn hydrate_moment_articles(&self, rows: &mut [MomentRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }

        struct Candidate {
            row_idx: usize,
            raw_url: String,
            canonical_key: String,
            canonical_url: String,
            fetch_url: String,
        }

        let mut candidates = Vec::new();
        for (row_idx, row) in rows.iter().enumerate() {
            let Some(raw) = row
                .link_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some((canonical_key, canonical_url, fetch_url)) =
                wx_protocol::push::normalize_article_url(raw)
            else {
                continue;
            };
            candidates.push(Candidate {
                row_idx,
                raw_url: raw.to_string(),
                canonical_key,
                canonical_url,
                fetch_url,
            });
        }
        if candidates.is_empty() {
            return Ok(());
        }

        let mut keys: Vec<&str> = candidates
            .iter()
            .map(|c| c.canonical_key.as_str())
            .collect();
        keys.sort_unstable();
        keys.dedup();

        let mut by_key: HashMap<String, (i64, Option<String>)> = HashMap::with_capacity(keys.len());
        for chunk in keys.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT a.canonical_key, a.id,
                        (SELECT aa.blob_sha256
                         FROM article_assets aa
                         JOIN blobs b ON b.sha256 = aa.blob_sha256
                         WHERE aa.article_id = a.id
                           AND aa.blob_sha256 != ''
                           AND b.status = 'present'
                         ORDER BY aa.url ASC
                         LIMIT 1) AS cover_sha256
                 FROM articles a
                 WHERE a.canonical_key IN ({placeholders})"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut qrows = stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                by_key.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
            }
        }

        let mut unmatched = Vec::new();
        for c in &candidates {
            if let Some((art_id, cover)) = by_key.get(&c.canonical_key) {
                rows[c.row_idx].article_id = Some(*art_id);
                rows[c.row_idx].cover_sha256 = cover.clone();
            } else {
                unmatched.push(c);
            }
        }
        if unmatched.is_empty() {
            return Ok(());
        }

        let mut urls: Vec<&str> = Vec::with_capacity(unmatched.len() * 3);
        for c in &unmatched {
            urls.push(c.canonical_url.as_str());
            if c.fetch_url != c.canonical_url {
                urls.push(c.fetch_url.as_str());
            }
            if c.raw_url != c.canonical_url && c.raw_url != c.fetch_url {
                urls.push(c.raw_url.as_str());
            }
        }
        urls.sort_unstable();
        urls.dedup();

        let mut by_url: HashMap<String, (i64, Option<String>)> = HashMap::with_capacity(urls.len());
        for chunk in urls.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT a.canonical_url, a.id,
                        (SELECT aa.blob_sha256
                         FROM article_assets aa
                         JOIN blobs b ON b.sha256 = aa.blob_sha256
                         WHERE aa.article_id = a.id
                           AND aa.blob_sha256 != ''
                           AND b.status = 'present'
                         ORDER BY aa.url ASC
                         LIMIT 1) AS cover_sha256
                 FROM articles a
                 WHERE a.canonical_url IN ({placeholders})
                 ORDER BY a.id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut qrows = stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                by_url.entry(r.get(0)?).or_insert((r.get(1)?, r.get(2)?));
            }
        }

        for c in unmatched {
            let matched = by_url
                .get(&c.canonical_url)
                .or_else(|| by_url.get(&c.fetch_url))
                .or_else(|| by_url.get(&c.raw_url));
            if let Some((art_id, cover)) = matched {
                rows[c.row_idx].article_id = Some(*art_id);
                rows[c.row_idx].cover_sha256 = cover.clone();
            }
        }

        Ok(())
    }

    fn query_moments_sql<P: rusqlite::Params>(
        &self,
        clause: &str,
        params: P,
    ) -> Result<Vec<MomentRow>> {
        let sql = format!(
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS author_name,
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note,
                    (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                     WHERE entity_kind = 'moment' AND entity_id = m.id)
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             {clause}"
        );
        let mut out = {
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(params)?;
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
                    article_id: None,
                    cover_sha256: None,
                });
            }
            out
        };
        self.hydrate_moment_articles(&mut out)?;
        Ok(out)
    }

    pub fn list_moments(&self, before_ts: Option<i64>, limit: usize) -> Result<Vec<MomentRow>> {
        self.list_moments_before_filtered(None, before_ts, None, limit)
    }

    /// List moments in newest-first `(posted_ts DESC, id DESC)` order before an optional keyset cursor.
    pub fn list_moments_before(
        &self,
        before_ts: Option<i64>,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MomentRow>> {
        self.list_moments_before_filtered(None, before_ts, before_id, limit)
    }

    /// List moments optionally restricted to `author`, newest-first before an optional keyset cursor.
    pub fn list_moments_before_filtered(
        &self,
        author: Option<&str>,
        before_ts: Option<i64>,
        before_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MomentRow>> {
        let author = author.map(str::trim).filter(|s| !s.is_empty());
        match (author, before_ts, before_id) {
            (Some(a), Some(ts), Some(id)) => self.query_moments_sql(
                "WHERE m.author = ?1 AND (m.posted_ts, m.id) < (?2, ?3)
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?4",
                params![a, ts, id, limit as i64],
            ),
            (Some(a), Some(ts), None) => self.query_moments_sql(
                "WHERE m.author = ?1 AND m.posted_ts < ?2
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?3",
                params![a, ts, limit as i64],
            ),
            (Some(a), None, _) => self.query_moments_sql(
                "WHERE m.author = ?1
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?2",
                params![a, limit as i64],
            ),
            (None, Some(ts), Some(id)) => self.query_moments_sql(
                "WHERE (m.posted_ts, m.id) < (?1, ?2)
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?3",
                params![ts, id, limit as i64],
            ),
            (None, Some(ts), None) => self.query_moments_sql(
                "WHERE m.posted_ts < ?1
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?2",
                params![ts, limit as i64],
            ),
            (None, None, _) => self.query_moments_sql(
                "ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT ?1",
                params![limit as i64],
            ),
        }
    }

    /// Forward keyset pagination for loading newer moments above an `around` anchor, returned newest-first.
    pub fn list_moments_after(
        &self,
        after_ts_id: (i64, i64),
        limit: usize,
    ) -> Result<Vec<MomentRow>> {
        self.list_moments_after_filtered(None, after_ts_id, limit)
    }

    pub fn list_moments_after_filtered(
        &self,
        author: Option<&str>,
        after_ts_id: (i64, i64),
        limit: usize,
    ) -> Result<Vec<MomentRow>> {
        let author = author.map(str::trim).filter(|s| !s.is_empty());
        let (ts, id) = after_ts_id;
        let mut rows = match author {
            Some(a) => self.query_moments_sql(
                "WHERE m.author = ?1 AND (m.posted_ts, m.id) > (?2, ?3)
                 ORDER BY m.posted_ts ASC, m.id ASC
                 LIMIT ?4",
                params![a, ts, id, limit as i64],
            )?,
            None => self.query_moments_sql(
                "WHERE (m.posted_ts, m.id) > (?1, ?2)
                 ORDER BY m.posted_ts ASC, m.id ASC
                 LIMIT ?3",
                params![ts, id, limit as i64],
            )?,
        };
        rows.reverse();
        Ok(rows)
    }

    /// Fetch moments context around `moment_id` (up to `newer` newer and `older` older), returned newest-first.
    pub fn moment_context(
        &self,
        moment_id: i64,
        newer: usize,
        older: usize,
    ) -> Result<Vec<MomentRow>> {
        self.moment_context_filtered(None, moment_id, newer, older)
    }

    pub fn moment_context_filtered(
        &self,
        author: Option<&str>,
        moment_id: i64,
        newer: usize,
        older: usize,
    ) -> Result<Vec<MomentRow>> {
        let anchor: Option<i64> = self
            .conn
            .query_row(
                "SELECT posted_ts FROM moments WHERE id = ?1",
                [moment_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(posted_ts) = anchor else {
            bail!("moment {moment_id} not found");
        };

        let mut newer_rows =
            self.list_moments_after_filtered(author, (posted_ts, moment_id), newer)?;
        let center = self.query_moments_sql("WHERE m.id = ?1", [moment_id])?;
        let older_rows =
            self.list_moments_before_filtered(author, Some(posted_ts), Some(moment_id), older)?;

        newer_rows.extend(center);
        newer_rows.extend(older_rows);
        Ok(newer_rows)
    }

    /// Monthly counts (honoring optional `author` filter) and per-author post counts for Moments.
    pub fn moments_stats(
        &self,
        author: Option<&str>,
        self_wxid: Option<&str>,
        tz_offset_mins: i32,
    ) -> Result<MomentStatsResponse> {
        let tz_secs = (tz_offset_mins.clamp(-840, 840) as i64) * 60;
        let author_filter = author.map(str::trim).filter(|s| !s.is_empty());
        let mut months: BTreeMap<String, usize> = BTreeMap::new();
        let mut years_set: std::collections::BTreeSet<i32> = std::collections::BTreeSet::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT strftime('%Y-%m', posted_ts + ?2, 'unixepoch') AS ym, COUNT(*)
                 FROM moments
                 WHERE (?1 IS NULL OR author = ?1)
                 GROUP BY ym
                 ORDER BY ym ASC",
            )?;
            let mut rows = stmt.query(params![author_filter, tz_secs])?;
            while let Some(r) = rows.next()? {
                if let Some(ym) = r.get::<_, Option<String>>(0)? {
                    let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                    if let Some(y) = ym.get(..4).and_then(|s| s.parse::<i32>().ok()) {
                        years_set.insert(y);
                    }
                    months.insert(ym, cnt);
                }
            }
        }
        let mut authors = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT m.author,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS display_name,
                        c.avatar_sha256,
                        COUNT(*) AS cnt
                 FROM moments m
                 LEFT JOIN contacts c ON c.handle = m.author
                 GROUP BY m.author
                 ORDER BY cnt DESC, display_name ASC",
            )?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let handle: String = r.get(0)?;
                let is_self = self_wxid.is_some_and(|s| s == handle);
                authors.push(MomentAuthorStat {
                    handle,
                    display_name: r.get(1)?,
                    avatar_sha256: r.get(2)?,
                    count: r.get::<_, i64>(3)?.max(0) as usize,
                    is_self,
                });
            }
        }
        Ok(MomentStatsResponse {
            years: years_set.into_iter().collect(),
            months,
            authors,
        })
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
                    m.id, m.outgoing, m.text, m.meta_json, m.sender
             FROM transfers t
             LEFT JOIN messages m
               ON t.room_id IS NOT NULL
              AND t.server_id IS NOT NULL
              AND m.msg_key = 'srv:' || t.room_id || ':' || t.server_id
             WHERE {where_sql}
             ORDER BY t.begin_ts DESC
             LIMIT ?{}",
            binds.len()
        );
        struct TransferRawFallback {
            out_idx: usize,
            message_id: i64,
            db_payer: Option<String>,
            db_receiver: Option<String>,
            db_status_code: Option<i64>,
            msg_text: Option<String>,
            msg_sender: Option<String>,
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut out = Vec::new();
        let mut fallbacks: Vec<TransferRawFallback> = Vec::new();
        while let Some(r) = rows.next()? {
            let kind: String = r.get(1)?;
            let db_payer = non_empty_opt(r.get(3)?);
            let db_receiver = non_empty_opt(r.get(4)?);
            let db_status_code: Option<i64> = r.get(6)?;
            let message_id: Option<i64> = r.get(9)?;
            let outgoing: Option<bool> = r.get::<_, Option<i64>>(10)?.map(|v| v != 0);
            let msg_text: Option<String> = r.get(11)?;
            let msg_meta_json: Option<String> = r.get(12)?;
            let msg_sender = non_empty_opt(r.get(13)?).filter(|s| !is_group_room_id(s));

            let (extracted, is_group_split) = if let Some(meta) =
                parse_message_meta(msg_meta_json.as_deref())
            {
                let (mut ex, gs) = meta.into_transfer_list_fields(&kind);
                if ex.amount.is_none() || ex.memo.is_none() {
                    let fb = extract_transfer_msg_fields(&kind, msg_text.as_deref(), None);
                    if ex.amount.is_none() {
                        ex.amount = fb.amount;
                    }
                    if ex.memo.is_none() {
                        ex.memo = fb.memo;
                    }
                }
                (ex, gs)
            } else if let Some(mid) = message_id {
                let out_idx = out.len();
                fallbacks.push(TransferRawFallback {
                    out_idx,
                    message_id: mid,
                    db_payer: db_payer.clone(),
                    db_receiver: db_receiver.clone(),
                    db_status_code,
                    msg_text,
                    msg_sender: msg_sender.clone(),
                });
                (ExtractedTransferFields::default(), false)
            } else {
                (
                    extract_transfer_msg_fields(&kind, msg_text.as_deref(), None),
                    false,
                )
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

        if !fallbacks.is_empty() {
            let mut fallback_ids: Vec<i64> = fallbacks.iter().map(|f| f.message_id).collect();
            fallback_ids.sort_unstable();
            fallback_ids.dedup();
            let mut raw_by_id: HashMap<i64, String> = HashMap::with_capacity(fallback_ids.len());
            for chunk in fallback_ids.chunks(450) {
                let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let raw_sql = format!(
                    "SELECT m.id, m.raw_json, mr.raw_zstd
                     FROM messages m
                     LEFT JOIN message_raw mr ON mr.message_id = m.id
                     WHERE m.id IN ({placeholders})"
                );
                let mut raw_stmt = self.conn.prepare(&raw_sql)?;
                let mut qrows =
                    raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
                while let Some(r) = qrows.next()? {
                    let id: i64 = r.get(0)?;
                    let raw =
                        resolve_raw_json(r.get(1)?, r.get::<_, Option<Vec<u8>>>(2)?.as_deref());
                    raw_by_id.insert(id, raw);
                }
            }
            for fb in fallbacks {
                let row = &mut out[fb.out_idx];
                let msg_raw_json = raw_by_id.get(&fb.message_id).map(String::as_str);
                let extracted =
                    extract_transfer_msg_fields(&row.kind, fb.msg_text.as_deref(), msg_raw_json);
                let is_group_split = row.kind == "red_envelope"
                    && msg_raw_json.is_some_and(wx_protocol::rich::is_group_split_xml);
                row.payer = fb.db_payer.or(extracted.payer).or(fb.msg_sender);
                row.receiver = fb.db_receiver.or(extracted.receiver);
                row.status_code = refine_transfer_status_code(
                    &row.kind,
                    fb.db_status_code,
                    extracted.xml_status_code,
                );
                row.amount = extracted.amount;
                row.memo = extracted.memo;
                row.is_group_split = is_group_split;
            }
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
