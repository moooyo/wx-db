use super::*;

impl ArchiveDb {
    /// Re-extract clean readable `text` / `forwarded_json` for already-archived rich XML messages
    /// from `raw_json` in bounded memory chunks.
    pub fn reparse_existing_messages(&mut self) -> Result<usize> {
        self.reparse_existing_messages_scoped(ReparseScope::All)
    }

    /// Streaming, chunked re-parse restricted to `scope` (`All`, `OnlyForwards`, or `OnlySystem`).
    pub fn reparse_existing_messages_scoped(&mut self, scope: ReparseScope) -> Result<usize> {
        const CHUNK: i64 = 2_000;
        struct ReparseRow {
            id: i64,
            room_id: String,
            sender: String,
            msg_type: i64,
            sub_type: i64,
            text: String,
            reply_to_key: Option<String>,
            forwarded_json: Option<String>,
            meta_json: Option<String>,
            raw_json: String,
        }
        let empty_caps = HashMap::new();
        let select_sql = match scope {
            ReparseScope::OnlyForwards => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type = 49 AND m.sub_type = 19
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::OnlySystem => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type IN (10000, 10002)
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::OnlyMalformed => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1
                   AND m.msg_type IN (3, 42, 43, 47, 48, 49, 50, 62, 66, 67, 10000, 10002)
                   AND (m.text LIKE '%<%' OR m.text LIKE '%$wxid_%' OR (m.msg_type = 49 AND m.sub_type = 2001))
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::All => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type IN (3, 42, 43, 47, 48, 49, 50, 62, 66, 67, 10000, 10002)
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
        };

        let mut after_id: i64 = 0;
        let mut updated = 0usize;

        loop {
            let candidates: Vec<ReparseRow> = {
                let mut stmt = self.conn.prepare(select_sql)?;
                let rows = stmt
                    .query_map(params![after_id, CHUNK], |r| {
                        let legacy_raw: String = r.get(9)?;
                        let zstd_blob: Option<Vec<u8>> = r.get(10)?;
                        Ok(ReparseRow {
                            id: r.get(0)?,
                            room_id: r.get(1)?,
                            sender: r.get(2)?,
                            msg_type: r.get(3)?,
                            sub_type: r.get(4)?,
                            text: r.get(5)?,
                            reply_to_key: r.get(6)?,
                            forwarded_json: r.get(7)?,
                            meta_json: r.get(8)?,
                            raw_json: resolve_raw_json(legacy_raw, zstd_blob.as_deref()),
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            if candidates.is_empty() {
                break;
            }
            after_id = candidates.last().expect("non-empty chunk").id;

            let now = now_ms();
            let tx = self.conn.transaction()?;
            for ReparseRow {
                id,
                room_id,
                sender: old_sender,
                msg_type,
                sub_type,
                text: old_text,
                reply_to_key: old_reply,
                forwarded_json: old_fwd,
                meta_json: old_meta,
                raw_json,
            } in candidates
            {
                let body = serde_json::from_str::<serde_json::Value>(&raw_json)
                    .ok()
                    .and_then(|v| {
                        v.get("content")
                            .and_then(|c| c.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| old_text.clone());

                let mut new_sender = old_sender.clone();
                let mut new_text = old_text.clone();
                let mut new_reply = old_reply.clone();
                let mut new_fwd = old_fwd.clone();

                if msg_type == 43 {
                    if is_group_room_id(&room_id) && old_sender == room_id {
                        if let Some(from_u) =
                            wx_protocol::rich::extract_xml_attr(&body, "fromusername")
                        {
                            if !is_group_room_id(&from_u) && from_u != old_sender {
                                new_sender = from_u;
                            }
                        }
                    }
                } else if msg_type == 49 && sub_type == 6 {
                    // File attachment XML: text is preserved as-is.
                } else if msg_type == 49 && sub_type == 19 {
                    let (title, items) = wx_protocol::rich::extract_forwarded_record(&body);
                    if let Some(title) = title {
                        new_text = title;
                    }
                    if !items.is_empty() {
                        new_fwd = Some(serde_json::to_string(&items)?);
                    }
                } else if msg_type == 49 && sub_type == 57 {
                    if let Some((title, refer_srv)) =
                        wx_protocol::rich::extract_quote_fields(&body)
                    {
                        new_text = title;
                        if let Some(svrid) = refer_srv {
                            new_reply = Some(format!("srv:{room_id}:{svrid}"));
                        }
                    }
                } else {
                    let parsed = wx_protocol::rich::parse_rich_message(
                        msg_type,
                        sub_type,
                        &body,
                        &empty_caps,
                    );
                    if let Some(mut readable) = parsed.readable_text {
                        if matches!(msg_type, 10000 | 10002) && readable.contains("$wxid_") {
                            readable = wx_protocol::rich::resolve_inline_wxid_placeholders(
                                &readable,
                                |handle| lookup_contact_display_tx(&tx, handle),
                            );
                        }
                        new_text = readable;
                    }
                }

                let new_meta = extract_message_meta(msg_type, sub_type, &raw_json, &new_text);
                let meta_changed = new_meta != old_meta && new_meta.is_some();
                let merged_meta = if meta_changed { &new_meta } else { &old_meta };
                let content_changed = new_sender != old_sender
                    || new_text != old_text
                    || new_reply != old_reply
                    || new_fwd != old_fwd;

                if content_changed {
                    tx.execute(
                        "UPDATE messages
                         SET sender = ?1, text = ?2, reply_to_key = ?3, forwarded_json = ?4,
                             meta_json = ?5, updated_ms = ?6
                         WHERE id = ?7",
                        params![
                            new_sender,
                            new_text,
                            new_reply,
                            new_fwd,
                            merged_meta,
                            now,
                            id
                        ],
                    )?;
                    enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                    updated += 1;
                } else if meta_changed {
                    tx.execute(
                        "UPDATE messages SET meta_json = ?1 WHERE id = ?2",
                        params![new_meta, id],
                    )?;
                }
            }
            tx.commit()?;
        }
        Ok(updated)
    }

    /// Inspect video attachments on disk and fix JPEG/PNG cover thumbnails that were mislabeled
    /// as `video/mp4` or erroneously promoted to `quality = 'original'`.
    pub fn repair_video_attachment_mimes(&mut self) -> Result<usize> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT b.sha256, COALESCE(b.mime, '')
                 FROM message_attachments ma
                 JOIN blobs b ON b.sha256 = ma.blob_sha256
                 WHERE ma.role = 'video' AND b.status = 'present'",
            )?;
            let out = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };

        // Perform all disk file opens and magic-header reads outside the SQLite write transaction.
        let mut updates: Vec<(String, String, &'static str)> = Vec::new();
        for (sha, old_mime) in rows {
            let Ok(path) = objects::object_path(&self.paths, &sha) else {
                continue;
            };
            let Ok(mut f) = std::fs::File::open(&path) else {
                continue;
            };
            let mut hdr = [0u8; 16];
            let Ok(n) = std::io::Read::read(&mut f, &mut hdr) else {
                continue;
            };
            let magic = &hdr[..n];
            let detected_img = wx_protocol::sniff::sniff_image_mime(magic)
                .filter(|m| matches!(*m, "image/jpeg" | "image/png" | "image/gif" | "image/webp"));
            if let Some(img_mime) = detected_img {
                updates.push((sha, old_mime, img_mime));
            }
        }

        if updates.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.transaction()?;
        let mut repaired = 0usize;
        {
            let mut mime_stmt = tx.prepare("UPDATE blobs SET mime = ?1 WHERE sha256 = ?2")?;
            let mut att_stmt = tx.prepare(
                "UPDATE message_attachments
                 SET quality = 'thumb', thumb_sha256 = COALESCE(thumb_sha256, blob_sha256)
                 WHERE role = 'video' AND quality = 'original' AND blob_sha256 = ?1",
            )?;
            for (sha, old_mime, img_mime) in updates {
                if old_mime != img_mime {
                    mime_stmt.execute(params![img_mime, sha])?;
                    repaired += 1;
                }
                let downgraded = att_stmt.execute([&sha])?;
                repaired += downgraded;
            }
        }
        tx.commit()?;
        Ok(repaired)
    }

    /// Backfill `chksm=` signatures onto existing `articles.canonical_url` rows from archived
    /// push/share XML in `messages.raw_json` so WeChat does not redirect long URLs to captcha.
    pub fn repair_article_urls(&mut self) -> Result<usize> {
        let candidates: Vec<(i64, String, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT a.id, a.canonical_key, a.canonical_url, m.raw_json, mr.raw_zstd
                 FROM articles a
                 JOIN article_refs r ON r.article_id = a.id
                 JOIN messages m ON m.id = r.message_id
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE a.canonical_url LIKE '%/s?%'
                   AND a.canonical_url NOT LIKE '%chksm=%'",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let raw_json =
                    resolve_raw_json(r.get(3)?, r.get::<_, Option<Vec<u8>>>(4)?.as_deref());
                if raw_json.contains("chksm=") {
                    out.push((r.get(0)?, r.get(1)?, r.get(2)?, raw_json));
                }
            }
            out
        };

        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut repaired = 0usize;
        let mut seen = BTreeSet::new();
        for (art_id, ckey, _old_url, raw_json) in candidates {
            if seen.contains(&art_id) {
                continue;
            }
            let body = serde_json::from_str::<serde_json::Value>(&raw_json)
                .ok()
                .and_then(|v| {
                    v.get("content")
                        .and_then(|c| c.as_str())
                        .map(str::to_string)
                })
                .unwrap_or(raw_json);
            for item in wx_protocol::push::extract_push_articles(&body) {
                if item.canonical_key == ckey && item.fetch_url.contains("chksm=") {
                    tx.execute(
                        "UPDATE articles SET
                           canonical_url = ?2,
                           capture_state = CASE WHEN capture_state IN ('failed', 'blocked') THEN 'pending' ELSE capture_state END,
                           updated_ms = ?3
                         WHERE id = ?1",
                        params![art_id, item.fetch_url, now],
                    )?;
                    tx.execute(
                        "DELETE FROM article_fetch_state WHERE article_id = ?1",
                        [art_id],
                    )?;
                    seen.insert(art_id);
                    repaired += 1;
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(repaired)
    }

    /// Upgrade existing `thumb` (and smaller mid-res `original`) image attachments in place by
    /// reusing the largest `present` `original` image blob already archived under the exact same
    /// `thumb_sha256` in another message or chat room.
    ///
    /// Skips tiny `< MIN_REUSE_THUMB_BYTES` thumbnails, user-purged attachments, and blocklisted
    /// blobs, and enqueues `index_dirty` for any message whose effective OCR text changed.
    pub fn repair_reusable_image_originals(&mut self) -> Result<ImageReuseReport> {
        let blocked_blob_hashes: HashSet<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT key_hash FROM purge_blocklist WHERE entity_kind = 'blob'")?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<HashSet<_>, _>>()?;
            rows
        };

        struct UpgradeRow {
            message_id: i64,
            slot: String,
            was_original: bool,
            thumb_sha: String,
            best_blob_sha: String,
            best_w: Option<i64>,
            best_h: Option<i64>,
            dirty_ocr: bool,
        }

        let candidates: Vec<UpgradeRow> = {
            let mut stmt = self.conn.prepare(
                "WITH best_orig AS (
                     SELECT thumb_sha256, blob_sha256, width, height, bytes, has_ocr
                     FROM (
                         SELECT ma.thumb_sha256,
                                ma.blob_sha256,
                                ma.width,
                                ma.height,
                                COALESCE(ob.bytes, 0) AS bytes,
                                CASE WHEN ob.ocr_text IS NOT NULL AND length(trim(ob.ocr_text)) > 0
                                     THEN 1 ELSE 0 END AS has_ocr,
                                ROW_NUMBER() OVER (
                                    PARTITION BY ma.thumb_sha256
                                    ORDER BY COALESCE(ob.bytes, 0) DESC, ma.blob_sha256 ASC
                                ) AS rn
                         FROM message_attachments ma
                         JOIN blobs ob ON ob.sha256 = ma.blob_sha256
                         JOIN blobs tb ON tb.sha256 = ma.thumb_sha256
                         WHERE ma.role = 'image'
                           AND ma.quality = 'original'
                           AND ma.thumb_sha256 IS NOT NULL
                           AND ma.blob_sha256 IS NOT NULL
                           AND ma.blob_sha256 != ma.thumb_sha256
                           AND ob.status = 'present'
                           AND COALESCE(tb.bytes, 0) >= ?1
                     )
                     WHERE rn = 1
                 ),
                 targets(message_id, slot, thumb_sha256) AS (
                     SELECT ma.message_id, ma.slot, bo.thumb_sha256
                     FROM message_attachments ma
                     JOIN best_orig bo ON ma.thumb_sha256 = bo.thumb_sha256
                     WHERE ma.role = 'image'
                     UNION ALL
                     SELECT ma.message_id, ma.slot, bo.thumb_sha256
                     FROM message_attachments ma
                     JOIN best_orig bo ON ma.blob_sha256 = bo.thumb_sha256
                     WHERE ma.role = 'image'
                       AND ma.quality != 'original'
                       AND ma.thumb_sha256 IS NULL
                 )
                 SELECT t.message_id,
                        t.slot,
                        ma.quality,
                        bo.thumb_sha256,
                        bo.blob_sha256,
                        bo.width,
                        bo.height,
                        bo.has_ocr,
                        CASE WHEN cur.ocr_text IS NOT NULL AND length(trim(cur.ocr_text)) > 0
                             THEN 1 ELSE 0 END AS old_has_ocr
                 FROM targets t
                 JOIN message_attachments ma
                   ON ma.message_id = t.message_id AND ma.slot = t.slot
                 JOIN best_orig bo ON bo.thumb_sha256 = t.thumb_sha256
                 LEFT JOIN blobs cur ON cur.sha256 = ma.blob_sha256
                 WHERE COALESCE(cur.status, '') != 'purged'
                   AND (
                        ma.quality != 'original'
                     OR COALESCE(cur.status, '') != 'present'
                     OR (ma.blob_sha256 IS NOT bo.blob_sha256 AND COALESCE(cur.bytes, 0) < bo.bytes)
                   )",
            )?;
            let mut rows = stmt.query([MIN_REUSE_THUMB_BYTES])?;
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                let best_blob_sha: String = r.get(4)?;
                if !blocked_blob_hashes.is_empty()
                    && blocked_blob_hashes
                        .contains(&objects::sha256_bytes(best_blob_sha.as_bytes()))
                {
                    continue;
                }
                let quality: String = r.get(2)?;
                let new_has_ocr = r.get::<_, i64>(7)? != 0;
                let old_has_ocr = r.get::<_, i64>(8)? != 0;
                out.push(UpgradeRow {
                    message_id: r.get(0)?,
                    slot: r.get(1)?,
                    was_original: quality == "original",
                    thumb_sha: r.get(3)?,
                    best_blob_sha,
                    best_w: r.get(5)?,
                    best_h: r.get(6)?,
                    dirty_ocr: new_has_ocr || old_has_ocr,
                });
            }
            out
        };

        if candidates.is_empty() {
            return Ok(ImageReuseReport::default());
        }

        let tx = self.conn.transaction()?;
        let mut rep = ImageReuseReport::default();
        let mut dirtied_msgs: HashSet<i64> = HashSet::new();
        {
            let mut upd = tx.prepare(
                "UPDATE message_attachments
                 SET quality = 'original',
                     blob_sha256 = ?1,
                     thumb_sha256 = ?2,
                     width = COALESCE(?3, width),
                     height = COALESCE(?4, height)
                 WHERE message_id = ?5 AND slot = ?6",
            )?;
            for row in candidates {
                let changed = upd.execute(params![
                    row.best_blob_sha,
                    row.thumb_sha,
                    row.best_w,
                    row.best_h,
                    row.message_id,
                    row.slot,
                ])?;
                if changed > 0 {
                    if row.was_original {
                        rep.hd_upgraded += 1;
                    } else {
                        rep.thumbs_upgraded += 1;
                    }
                    if row.dirty_ocr && dirtied_msgs.insert(row.message_id) {
                        enqueue_dirty_tx(&tx, "message", row.message_id, "upsert")?;
                        rep.messages_dirtied += 1;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(rep)
    }

    /// Read-only scan returning unreferenced non-`purged` blobs across all 8 schema reference sites
    /// that are older than `min_age_secs` (checking both `blobs.first_seen_ms` and on-disk file
    /// `mtime`), along with the count of unreferenced blobs skipped due to the age grace window.
    pub fn find_orphan_blob_candidates(
        &self,
        min_age_secs: u64,
        limit: usize,
    ) -> Result<(Vec<(String, u64)>, usize)> {
        let now = now_ms();
        let min_age_ms = i64::try_from(min_age_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
        let cutoff_ms = now.saturating_sub(min_age_ms);
        let min_age_dur = Duration::from_secs(min_age_secs);

        let rows: Vec<(String, i64, i64)> = {
            let mut stmt = self.conn.prepare(
                "WITH all_refs(sha) AS (
                     SELECT blob_sha256 FROM message_attachments WHERE blob_sha256 IS NOT NULL
                     UNION
                     SELECT thumb_sha256 FROM message_attachments WHERE thumb_sha256 IS NOT NULL
                     UNION
                     SELECT avatar_sha256 FROM contacts WHERE avatar_sha256 IS NOT NULL
                     UNION
                     SELECT blob_sha256 FROM emoticons WHERE blob_sha256 IS NOT NULL
                     UNION
                     SELECT html_sha256 FROM articles WHERE html_sha256 IS NOT NULL
                     UNION
                     SELECT blob_sha256 FROM article_assets WHERE blob_sha256 IS NOT NULL
                     UNION
                     SELECT blob_sha256 FROM moment_media WHERE blob_sha256 IS NOT NULL
                     UNION
                     SELECT blob_sha256 FROM statements WHERE blob_sha256 IS NOT NULL
                 )
                 SELECT b.sha256, COALESCE(b.bytes, 0), b.first_seen_ms
                 FROM blobs b
                 LEFT JOIN all_refs r ON r.sha = b.sha256
                 WHERE b.status != 'purged'
                   AND r.sha IS NULL
                 ORDER BY b.first_seen_ms ASC, b.sha256 ASC",
            )?;
            let mapped = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };

        let mut eligible = Vec::new();
        let mut skipped_recent = 0usize;
        let sys_now = std::time::SystemTime::now();

        for (sha, db_bytes, first_seen_ms) in rows {
            if objects::validate_sha256(&sha).is_err() {
                continue;
            }
            if min_age_secs > 0 && first_seen_ms > cutoff_ms {
                skipped_recent += 1;
                continue;
            }
            let mut disk_bytes = u64::try_from(db_bytes.max(0)).unwrap_or(0);
            if let Ok(path) = objects::object_path(&self.paths, &sha) {
                if let Ok(md) = fs::metadata(&path) {
                    if min_age_secs > 0 {
                        let is_recent_file = md
                            .modified()
                            .ok()
                            .and_then(|mt| sys_now.duration_since(mt).ok())
                            .is_some_and(|age| age < min_age_dur);
                        if is_recent_file {
                            skipped_recent += 1;
                            continue;
                        }
                    }
                    disk_bytes = md.len();
                }
            }
            if limit == 0 || eligible.len() < limit {
                eligible.push((sha, disk_bytes));
            }
        }

        Ok((eligible, skipped_recent))
    }

    /// Re-verify under the exclusive SQLite write transaction that each candidate is still
    /// non-`purged`, older than `min_age_secs`, and unreferenced across all 8 schema reference
    /// sites, then delete its `blobs`/`enrich_attempts` rows and remove its physical file and
    /// cached derivatives from disk.
    pub fn delete_orphan_blob_candidates(
        &mut self,
        candidates: &[(String, u64)],
        min_age_secs: u64,
    ) -> Result<(usize, usize, u64)> {
        if candidates.is_empty() {
            return Ok((0, 0, 0));
        }
        let now = now_ms();
        let min_age_ms = i64::try_from(min_age_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
        let cutoff_ms = now.saturating_sub(min_age_ms);

        let tx = self.conn.transaction()?;
        let mut deleted_shas = Vec::new();
        {
            let mut meta_stmt =
                tx.prepare("SELECT status, first_seen_ms FROM blobs WHERE sha256 = ?1")?;
            let mut del_enrich =
                tx.prepare("DELETE FROM enrich_attempts WHERE blob_sha256 = ?1")?;
            let mut del_blob = tx.prepare("DELETE FROM blobs WHERE sha256 = ?1")?;

            for (sha, _) in candidates {
                if objects::validate_sha256(sha).is_err() {
                    continue;
                }
                let Some((status, first_seen_ms)): Option<(String, i64)> = meta_stmt
                    .query_row([sha], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?
                else {
                    continue;
                };
                if status == "purged" {
                    continue;
                }
                if min_age_secs > 0 && first_seen_ms > cutoff_ms {
                    continue;
                }
                if blob_ref_count_tx(&tx, sha)? != 0 {
                    continue;
                }
                del_enrich.execute([sha])?;
                let changed = del_blob.execute([sha])?;
                if changed > 0 {
                    deleted_shas.push(sha.clone());
                }
            }
        }
        tx.commit()?;

        if deleted_shas.is_empty() {
            return Ok((0, 0, 0));
        }

        let mut removed_files = 0usize;
        let mut bytes_reclaimed = 0u64;
        let mut state = self.load_local_state()?;
        let mut state_dirty = false;
        for sha in &deleted_shas {
            let file_size = objects::object_path(&self.paths, sha)
                .ok()
                .and_then(|p| fs::metadata(p).ok())
                .map(|m| m.len());
            objects::remove_object_and_derivatives(&self.paths, sha)?;
            if let Some(len) = file_size {
                removed_files += 1;
                bytes_reclaimed = bytes_reclaimed.saturating_add(len);
            }
            if state.corrupt_blobs.remove(sha) {
                state_dirty = true;
            }
        }
        if state_dirty {
            self.save_local_state(&state)?;
        }

        Ok((deleted_shas.len(), removed_files, bytes_reclaimed))
    }

    /// Find and remove unreferenced non-`purged` blobs (e.g., superseded mid-res images, rotated
    /// avatars, or obsolete article HTML) older than `opts.min_age_secs`.
    pub fn prune_orphan_blobs(
        &mut self,
        opts: PruneOrphanBlobsOptions,
    ) -> Result<PruneOrphanBlobsReport> {
        let (candidates, skipped_recent) =
            self.find_orphan_blob_candidates(opts.min_age_secs, opts.limit)?;
        let candidate_bytes: u64 = candidates.iter().map(|(_, b)| *b).sum();
        if opts.dry_run || candidates.is_empty() {
            return Ok(PruneOrphanBlobsReport {
                candidates: candidates.len(),
                candidate_bytes,
                removed_blobs: 0,
                removed_files: 0,
                bytes_reclaimed: 0,
                skipped_recent,
                dry_run: opts.dry_run,
            });
        }
        let (removed_blobs, removed_files, bytes_reclaimed) =
            self.delete_orphan_blob_candidates(&candidates, opts.min_age_secs)?;
        Ok(PruneOrphanBlobsReport {
            candidates: candidates.len(),
            candidate_bytes,
            removed_blobs,
            removed_files,
            bytes_reclaimed,
            skipped_recent,
            dry_run: false,
        })
    }

    pub fn status_summary(&self) -> Result<StatusSummary> {
        self.status_summary_with_enrich(None)
    }

    /// Build `StatusSummary` while optionally reusing a separately cached `(ocr_done, ocr_total,
    /// voice_done, voice_total)` tuple so frequent status refreshes avoid re-scanning large blob
    /// coverage indexes on every pure-text sync write.
    pub fn status_summary_with_enrich(
        &self,
        cached_enrich: Option<(i64, i64, i64, i64)>,
    ) -> Result<StatusSummary> {
        let (messages, last_message_ts): (i64, Option<i64>) = self.conn.query_row(
            "SELECT COALESCE(SUM(msg_count), 0), MAX(last_ts) FROM room_stats WHERE msg_count > 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let contacts: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM contacts", [], |r| r.get(0))?;
        let total_blobs: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM blobs", [], |r| r.get(0))?;
        let mut blobs_missing = 0i64;
        let mut blobs_purged = 0i64;
        {
            // Pure covering scan over the small partial index `idx_blobs_non_present`
            // (`WHERE status != 'present'`), avoiding a full table scan over `blobs`.
            let mut st = self.conn.prepare(
                "SELECT status, COUNT(*) FROM blobs WHERE status != 'present' GROUP BY status",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let status: String = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                match status.as_str() {
                    "missing" => blobs_missing = cnt,
                    "purged" => blobs_purged = cnt,
                    _ => {}
                }
            }
        }
        let blobs_present = (total_blobs - blobs_missing - blobs_purged).max(0);
        let (ocr_done, ocr_total, voice_done, voice_total) = match cached_enrich {
            Some(cov) => cov,
            None => self.enrich_coverage()?,
        };
        let articles_total: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM articles", [], |r| r.get(0))?;
        let articles_pending: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM articles WHERE capture_state IN ('pending', 'partial', 'failed', 'blocked')",
            [],
            |r| r.get(0),
        )?;
        let statements: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM statements", [], |r| r.get(0))?;
        let index_dirty = crate::search::pending_message_count(self)?;
        let moments: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM moments", [], |r| r.get(0))
            .unwrap_or(0);
        let emoticons: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM emoticons", [], |r| r.get(0))
            .unwrap_or(0);
        let friend_requests: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM friend_requests", [], |r| r.get(0))
            .unwrap_or(0);
        let solitaires: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM solitaires", [], |r| r.get(0))
            .unwrap_or(0);
        let local = self.load_local_state()?;

        // Derive last_ingest_ms from O(1) rightmost index/PK probes (plus any legacy
        // local_state.json value) so ingest_batch never rewrites local_state.json on disk.
        let mut derived_ingest_ms = local.last_ingest_ms;
        for sql in [
            "SELECT updated_ms FROM messages ORDER BY id DESC LIMIT 1",
            "SELECT updated_ms FROM contacts ORDER BY updated_ms DESC LIMIT 1",
            "SELECT updated_ms FROM articles ORDER BY updated_ms DESC LIMIT 1",
            "SELECT updated_ms FROM moments ORDER BY id DESC LIMIT 1",
        ] {
            if let Ok(Some(ts)) = self.conn.query_row(sql, [], |r| r.get::<_, i64>(0)).optional() {
                derived_ingest_ms = Some(derived_ingest_ms.map_or(ts, |prev| prev.max(ts)));
            }
        }

        Ok(StatusSummary {
            archive_uid: self.meta.archive_uid.clone(),
            account: self.meta.account.clone(),
            messages,
            contacts,
            blobs_present,
            blobs_missing,
            blobs_purged,
            articles_total,
            articles_pending,
            moments,
            emoticons,
            friend_requests,
            solitaires,
            statements,
            index_dirty,
            last_message_ts,
            last_ingest_ms: derived_ingest_ms,
            last_verify_ms: local.last_verify_ms,
            last_backup_ms: local.last_backup_ms,
            corrupt_blobs: local.corrupt_blobs.len(),
            ocr_done,
            ocr_total,
            voice_done,
            voice_total,
        })
    }

    #[cfg(feature = "ledger")]
    pub fn ledger_report(&self) -> Result<wx_ledger::Report> {
        let mut stmt = self
            .conn
            .prepare("SELECT blob_sha256 FROM statements ORDER BY id")?;
        let mut rows = stmt.query([])?;
        let mut observations = Vec::new();
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let path = objects::object_path(&self.paths, &sha)?;
            let bytes = fs::read(&path)
                .with_context(|| format!("missing statement blob {}", path.display()))?;
            ensure!(
                objects::sha256_bytes(&bytes) == sha,
                "corrupt statement blob {sha}"
            );
            observations.extend(wx_ledger::parse_statement(&bytes, &sha)?);
        }
        wx_ledger::reconcile(&observations)
    }

    /// Atomically swap compacted article HTML or image blobs (already fsynced into `objects/`
    /// via `ConfirmedObjects`) in SQLite, then physically delete old blobs only when zero
    /// references remain across all 8 indexed reference sites.
    pub fn replace_article_blobs_with_synced_objects(
        &mut self,
        replacements: &[ArticleBlobReplacement],
        _synced: objects::ConfirmedObjects,
    ) -> Result<ArticleBlobReplaceOutcome> {
        if replacements.is_empty() {
            return Ok(ArticleBlobReplaceOutcome::default());
        }
        let now = now_ms();
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let mut candidate_old = BTreeSet::new();
        let mut replaced_html = BTreeSet::new();
        let mut replaced = 0usize;

        for rep in replacements {
            if rep.old_sha == rep.new_sha {
                continue;
            }
            objects::validate_sha256(&rep.old_sha)?;
            objects::validate_sha256(&rep.new_sha)?;

            let old_enrich: Option<[Option<String>; 4]> = tx
                .query_row(
                    "SELECT ocr_text, transcript_text, transcript_segments_json, enrich_model
                     FROM blobs WHERE sha256 = ?1",
                    [&rep.old_sha],
                    |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?]),
                )
                .optional()?;
            let [ocr, tr, tr_seg, model] = old_enrich.unwrap_or([None, None, None, None]);

            tx.execute(
                "INSERT INTO blobs (
                    sha256, bytes, mime, media_kind, status,
                    ocr_text, transcript_text, transcript_segments_json, enrich_model, first_seen_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'present', ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(sha256) DO UPDATE SET
                   bytes = excluded.bytes,
                   mime = COALESCE(excluded.mime, blobs.mime),
                   media_kind = COALESCE(excluded.media_kind, blobs.media_kind),
                   status = 'present',
                   ocr_text = COALESCE(blobs.ocr_text, excluded.ocr_text),
                   transcript_text = COALESCE(blobs.transcript_text, excluded.transcript_text),
                   transcript_segments_json = COALESCE(
                       blobs.transcript_segments_json, excluded.transcript_segments_json
                   ),
                   enrich_model = COALESCE(blobs.enrich_model, excluded.enrich_model)",
                params![
                    rep.new_sha,
                    rep.new_bytes as i64,
                    rep.new_mime,
                    rep.new_media_kind,
                    ocr,
                    tr,
                    tr_seg,
                    model,
                    now
                ],
            )?;

            let changed_rows = match rep.kind {
                ArticleBlobKind::Html => {
                    let n = tx.execute(
                        "UPDATE articles SET html_sha256 = ?1, updated_ms = ?2
                         WHERE html_sha256 = ?3",
                        params![rep.new_sha, now, rep.old_sha],
                    )?;
                    if n > 0 {
                        replaced_html.insert(rep.old_sha.clone());
                    }
                    n
                }
                ArticleBlobKind::Asset => {
                    tx.execute(
                        "UPDATE articles SET updated_ms = ?1
                         WHERE id IN (SELECT article_id FROM article_assets WHERE blob_sha256 = ?2)",
                        params![now, rep.old_sha],
                    )?;
                    tx.execute(
                        "UPDATE article_assets SET blob_sha256 = ?1 WHERE blob_sha256 = ?2",
                        params![rep.new_sha, rep.old_sha],
                    )?
                }
            };
            if changed_rows > 0 {
                replaced += 1;
                candidate_old.insert(rep.old_sha.clone());
            }
        }

        let mut removed_shas = Vec::new();
        for old_sha in candidate_old {
            if blob_ref_count_tx(&tx, &old_sha)? == 0 {
                tx.execute("DELETE FROM blobs WHERE sha256 = ?1", [&old_sha])?;
                removed_shas.push(old_sha);
            }
        }

        tx.commit()?;

        for sha in &removed_shas {
            let _ = objects::remove_object_and_derivatives(&self.paths, sha);
        }
        for html_sha in &replaced_html {
            let deriv = self
                .paths
                .derivatives_dir()
                .join(&html_sha[..2])
                .join(format!("{html_sha}.article-doc.v1.zst"));
            let _ = fs::remove_file(deriv);
        }

        Ok(ArticleBlobReplaceOutcome {
            replaced,
            blobs_removed: removed_shas.len(),
        })
    }
}

