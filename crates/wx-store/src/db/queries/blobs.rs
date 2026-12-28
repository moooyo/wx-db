//! Blob reference lookups, thumbnail upgrade targets, and enrichment coverage metrics.
use super::super::*;
use super::SQL_IN_CHUNK_SIZE;

impl ArchiveDb {
    /// Look up message attachments matching `(thumb_sha256, role)` that still need an upgrade:
    /// - Any non-`original` (non-purged) attachment; OR
    /// - When `candidate_bytes` is supplied for an `image` query (e.g. a newly downloaded `_h.dat`
    ///   HD original), any `quality = 'original'` image attachment whose thumbnail meets
    ///   [`MIN_REUSE_THUMB_BYTES`] and whose stored blob is non-present or smaller than
    ///   `candidate_bytes`.
    pub fn find_thumb_upgrade_targets(
        &self,
        queries: &[ThumbUpgradeQuery],
    ) -> Result<Vec<ThumbUpgradeMatch>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let mut non_orig_stmt = self.conn.prepare(
            "WITH matched(message_id, slot) AS (
                 SELECT message_id, slot FROM message_attachments
                 WHERE thumb_sha256 = ?1 AND role = ?2 AND quality != 'original'
                 UNION
                 SELECT message_id, slot FROM message_attachments
                 WHERE blob_sha256 = ?1 AND role = ?2 AND quality != 'original'
             )
             SELECT m.msg_key, m.source_key, m.room_id, m.msg_type, ma.slot, ma.role,
                    COALESCE(ma.thumb_sha256, ma.blob_sha256),
                    ma.quality, ma.blob_sha256, ob.bytes
             FROM matched
             JOIN message_attachments ma
               ON ma.message_id = matched.message_id AND ma.slot = matched.slot
             JOIN messages m ON m.id = matched.message_id
             LEFT JOIN blobs ob ON ob.sha256 = ma.blob_sha256
             WHERE COALESCE(ob.status, '') != 'purged'
             LIMIT 64",
        )?;
        let mut hd_stmt = self.conn.prepare(
            "WITH matched(message_id, slot) AS (
                 SELECT message_id, slot FROM message_attachments
                 WHERE thumb_sha256 = ?1 AND role = 'image'
                 UNION
                 SELECT message_id, slot FROM message_attachments
                 WHERE blob_sha256 = ?1 AND role = 'image' AND quality != 'original'
             )
             SELECT m.msg_key, m.source_key, m.room_id, m.msg_type, ma.slot, ma.role,
                    COALESCE(ma.thumb_sha256, ma.blob_sha256),
                    ma.quality, ma.blob_sha256, ob.bytes
             FROM matched
             JOIN message_attachments ma
               ON ma.message_id = matched.message_id AND ma.slot = matched.slot
             JOIN messages m ON m.id = matched.message_id
             LEFT JOIN blobs ob ON ob.sha256 = ma.blob_sha256
             LEFT JOIN blobs tb ON tb.sha256 = COALESCE(ma.thumb_sha256, ma.blob_sha256)
             WHERE COALESCE(ob.status, '') != 'purged'
               AND (
                    ma.quality != 'original'
                 OR (
                      COALESCE(tb.bytes, 0) >= ?3
                  AND (COALESCE(ob.status, '') != 'present' OR COALESCE(ob.bytes, 0) < ?2)
                    )
               )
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
            let mut rows = if role == "image" {
                if let Some(cand_bytes) = q.candidate_bytes.filter(|&b| b > 0) {
                    let cand_i64 = i64::try_from(cand_bytes).unwrap_or(i64::MAX);
                    hd_stmt.query(params![sha, cand_i64, MIN_REUSE_THUMB_BYTES])?
                } else {
                    non_orig_stmt.query(params![sha, role])?
                }
            } else {
                non_orig_stmt.query(params![sha, role])?
            };
            while let Some(r) = rows.next()? {
                let msg_key: String = r.get(0)?;
                let slot: String = r.get(4)?;
                if !seen.insert((msg_key.clone(), slot.clone())) {
                    continue;
                }
                let matched_thumb: Option<String> = r.get(6)?;
                let quality: String = r.get(7)?;
                let blob_sha256: Option<String> = r.get(8)?;
                let blob_bytes: Option<u64> = r
                    .get::<_, Option<i64>>(9)?
                    .and_then(|v| u64::try_from(v).ok());
                out.push(ThumbUpgradeMatch {
                    thumb_sha256: matched_thumb.unwrap_or_else(|| sha.clone()),
                    role: r.get(5)?,
                    slot,
                    msg_key,
                    source_key: r.get(1)?,
                    room_id: r.get(2)?,
                    msg_type: r.get(3)?,
                    quality: Some(quality),
                    blob_sha256,
                    blob_bytes,
                });
            }
        }
        Ok(out)
    }

    /// List all occurrences of a content-addressed blob across all 8 reference sites (B-8).
    pub fn blob_refs(&self, sha256: &str) -> Result<Vec<BlobRefItem>> {
        objects::validate_sha256(sha256)?;
        let mut map = self.blob_refs_batch(&[sha256.to_string()])?;
        Ok(map.remove(sha256).unwrap_or_default())
    }

    /// Batch version of `blob_refs` covering all 8 reference sites, chunked to stay well under
    /// SQLite's bind parameter limit.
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

        for chunk in unique.chunks(SQL_IN_CHUNK_SIZE) {
            let ph = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");

            // 1. Batched message attachment references using `idx_att_blob` and `idx_att_thumb`.
            {
                let sql = format!(
                    "WITH matched(sha, message_id) AS (
                         SELECT blob_sha256, message_id FROM message_attachments WHERE blob_sha256 IN ({ph})
                         UNION
                         SELECT thumb_sha256, message_id FROM message_attachments WHERE thumb_sha256 IN ({ph})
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
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let sha: String = r.get(0)?;
                    if let Some(list) = out.get_mut(&sha) {
                        if list.len() >= 200 {
                            continue;
                        }
                        let role = if list.is_empty() { "original" } else { "forward" };
                        let mut sender_name: String = r.get(4)?;
                        if sender_name == self.meta.account {
                            sender_name = "我".into();
                        }
                        list.push(BlobRefItem {
                            kind: "message".into(),
                            id: r.get(1)?,
                            room_id: Some(r.get(2)?),
                            room_title: Some(r.get(3)?),
                            sender_name,
                            ts: r.get(5)?,
                            role: role.into(),
                        });
                    }
                }
            }

            // 2. Indexed lookup over `moment_media` for all requested SHA-256 digests.
            {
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
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let sha: String = r.get(0)?;
                    let cnt = moment_counts.entry(sha.clone()).or_insert(0);
                    if *cnt < 100 {
                        *cnt += 1;
                        if let Some(list) = out.get_mut(&sha) {
                            let mut sender_name: String = r.get(2)?;
                            if sender_name == self.meta.account {
                                sender_name = "我".into();
                            }
                            list.push(BlobRefItem {
                                kind: "moment".into(),
                                id: r.get(1)?,
                                room_id: None,
                                room_title: None,
                                sender_name,
                                ts: r.get(3)?,
                                role: "moment".into(),
                            });
                        }
                    }
                }
            }

            // 3. Indexed lookups over `articles.html_sha256`, `article_assets`, `contacts`,
            //    `emoticons`, and `statements` so reverse blob lookups cover all 8 reference sites.
            {
                let art_sql = format!(
                    "WITH matched(sha, article_id, role) AS (
                         SELECT html_sha256, id, 'article_html' FROM articles WHERE html_sha256 IN ({ph})
                         UNION
                         SELECT blob_sha256, article_id, 'article_asset' FROM article_assets WHERE blob_sha256 IN ({ph})
                     )
                     SELECT matched.sha, a.id,
                            COALESCE(NULLIF(a.title, ''), NULLIF(a.publisher_name, ''), a.publisher_id),
                            COALESCE(NULLIF(a.publisher_name, ''), a.publisher_id),
                            COALESCE(a.published_ts, a.captured_ms / 1000, 0), matched.role
                     FROM matched
                     JOIN articles a ON a.id = matched.article_id"
                );
                let mut stmt = self.conn.prepare(&art_sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let sha: String = r.get(0)?;
                    if let Some(list) = out.get_mut(&sha) {
                        if list.len() < 300 {
                            list.push(BlobRefItem {
                                kind: "article".into(),
                                id: r.get(1)?,
                                room_id: None,
                                room_title: Some(r.get(2)?),
                                sender_name: r.get(3)?,
                                ts: r.get(4)?,
                                role: r.get(5)?,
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
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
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
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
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
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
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

            let art_sql = format!(
                "SELECT sha, COUNT(*) FROM (
                     SELECT html_sha256 AS sha, id AS article_id, 'article_html' AS role FROM articles WHERE html_sha256 IN ({ph})
                     UNION
                     SELECT blob_sha256 AS sha, article_id, 'article_asset' AS role FROM article_assets WHERE blob_sha256 IN ({ph})
                 ) GROUP BY sha"
            );
            let mut stmt = self.conn.prepare(&art_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                *out.entry(sha).or_default() += cnt;
            }

            for extra_sql in [
                format!(
                    "SELECT avatar_sha256, COUNT(*) FROM contacts WHERE avatar_sha256 IN ({ph}) GROUP BY avatar_sha256"
                ),
                format!(
                    "SELECT blob_sha256, COUNT(*) FROM emoticons WHERE blob_sha256 IN ({ph}) GROUP BY blob_sha256"
                ),
                format!(
                    "SELECT blob_sha256, COUNT(*) FROM statements WHERE blob_sha256 IN ({ph}) GROUP BY blob_sha256"
                ),
            ] {
                let mut stmt = self.conn.prepare(&extra_sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let sha: String = r.get(0)?;
                    let cnt = r.get::<_, i64>(1)?.max(0) as usize;
                    *out.entry(sha).or_default() += cnt;
                }
            }
        }
        Ok(out)
    }

    /// Coverage counts for OCR and voice transcription enrichment (honest status metrics for B-7).
    ///
    /// OCR coverage is aligned with `wx-db enrich --kind ocr`: eligible blobs are present chat
    /// image attachments (`message_attachments.role = 'image'`) of at least `DEFAULT_OCR_MIN_BYTES`
    /// (10 KiB), plus any smaller chat image that already has recognized text or an `empty`
    /// attempt. Both non-null texts and completed `empty` outcomes count toward `done`.
    pub fn enrich_coverage(&self) -> Result<(i64, i64, i64, i64)> {
        // Explicit `INDEXED BY` prevents SQLite from falling back to wide-row `SCAN blobs` after
        // `ANALYZE`, and `SUM(transcript_text IS NOT NULL)` reads directly from the expression
        // column in `idx_blobs_present_audio` without touching the `blobs` table.
        let ge10k_total: i64 = self.conn.query_row(
            "SELECT COUNT(*)
             FROM blobs b INDEXED BY idx_blobs_present_ge10k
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
             FROM blobs b INDEXED BY idx_blobs_present_ocr_done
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
               COALESCE(SUM(transcript_text IS NOT NULL), 0)
             FROM blobs INDEXED BY idx_blobs_present_audio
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
}
