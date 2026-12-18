use super::*;

impl ArchiveDb {
    /// Re-extract clean readable `text` / `forwarded_json` for already-archived rich XML messages
    /// from `raw_json` in bounded memory chunks.
    pub fn reparse_existing_messages(&mut self) -> Result<usize> {
        self.reparse_existing_messages_scoped(ReparseScope::All)
    }

    /// Streaming, chunked variant of [`Self::reparse_existing_messages`]. When `only_forwards` is
    /// true, only `(49, 19)` merged-forward records are scanned and updated.
    pub fn reparse_existing_messages_filtered(&mut self, only_forwards: bool) -> Result<usize> {
        let scope = if only_forwards {
            ReparseScope::OnlyForwards
        } else {
            ReparseScope::All
        };
        self.reparse_existing_messages_scoped(scope)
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
                let new_meta = extract_message_meta(msg_type, sub_type, &raw_json, &old_text);
                if new_meta != old_meta && new_meta.is_some() {
                    tx.execute(
                        "UPDATE messages SET meta_json = ?1 WHERE id = ?2",
                        params![new_meta, id],
                    )?;
                }
                let body = serde_json::from_str::<serde_json::Value>(&raw_json)
                    .ok()
                    .and_then(|v| {
                        v.get("content")
                            .and_then(|c| c.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| old_text.clone());

                if msg_type == 43 {
                    if room_id.ends_with("@chatroom") && old_sender == room_id {
                        if let Some(from_u) =
                            wx_protocol::rich::extract_xml_attr(&body, "fromusername")
                        {
                            if !from_u.ends_with("@chatroom") && from_u != old_sender {
                                tx.execute(
                                    "UPDATE messages SET sender = ?1, updated_ms = ?2 WHERE id = ?3",
                                    params![from_u, now, id],
                                )?;
                                enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                                updated += 1;
                            }
                        }
                    }
                    continue;
                }

                if msg_type == 49 && sub_type == 6 {
                    continue;
                }

                if msg_type == 49 && sub_type == 19 {
                    let (title, items) = wx_protocol::rich::extract_forwarded_record(&body);
                    let new_text = title.unwrap_or_else(|| old_text.clone());
                    let new_fwd = if !items.is_empty() {
                        Some(serde_json::to_string(&items)?)
                    } else {
                        old_fwd.clone()
                    };
                    if new_text != old_text || new_fwd != old_fwd {
                        tx.execute(
                            "UPDATE messages SET text = ?1, forwarded_json = ?2, updated_ms = ?3 WHERE id = ?4",
                            params![new_text, new_fwd, now, id],
                        )?;
                        enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                        updated += 1;
                    }
                    continue;
                }

                if msg_type == 49 && sub_type == 57 {
                    if let Some((title, refer_srv)) =
                        wx_protocol::rich::extract_quote_fields(&body)
                    {
                        let new_reply = refer_srv
                            .map(|svrid| format!("srv:{room_id}:{svrid}"))
                            .or_else(|| old_reply.clone());
                        if title != old_text || new_reply != old_reply {
                            tx.execute(
                                "UPDATE messages SET text = ?1, reply_to_key = ?2, updated_ms = ?3 WHERE id = ?4",
                                params![title, new_reply, now, id],
                            )?;
                            enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                            updated += 1;
                        }
                    }
                    continue;
                }

                let parsed =
                    wx_protocol::rich::parse_rich_message(msg_type, sub_type, &body, &empty_caps);
                if let Some(mut new_text) = parsed.readable_text {
                    if matches!(msg_type, 10000 | 10002) && new_text.contains("$wxid_") {
                        new_text = wx_protocol::rich::resolve_inline_wxid_placeholders(
                            &new_text,
                            |handle| lookup_contact_display_tx(&tx, handle),
                        );
                    }
                    if new_text != old_text {
                        tx.execute(
                            "UPDATE messages SET text = ?1, updated_ms = ?2 WHERE id = ?3",
                            params![new_text, now, id],
                        )?;
                        enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                        updated += 1;
                    }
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

    pub fn status_summary(&self) -> Result<StatusSummary> {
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
        let (ocr_done, ocr_total, voice_done, voice_total) = self.enrich_coverage()?;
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
}

