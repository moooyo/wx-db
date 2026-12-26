//! Read-only incremental text chunkers for `views/vector/`:
//! - Chat messages: per-room sealed conversation windows (silence >= 15 min or length/count cap),
//!   filtering out low-signal filler (`"好"`, `"哈哈"`, `"收到"`, sticker placeholders) while
//!   folding body text, owner notes, forwarded passages, OCR text, and voice transcripts.
//! - Official-account articles: bounded paragraph chunks for `capture_state = 'complete'` rows.
//! - Moments: post body + link title + comments + owner note.

use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use rusqlite::params;

use crate::{
    db::{now_ms, ArchiveDb},
    search::stable_ord,
};

use super::{
    ChunkMeta, EntityKind, RoomCursor, VectorManifest, KIND_BIT_BODY, KIND_BIT_FILE,
    KIND_BIT_FORWARD, KIND_BIT_OCR, KIND_BIT_VOICE,
};

/// Minimum silence interval (seconds) after the last message in a room before its trailing
/// conversation window is sealed and eligible for one-time embedding.
pub const SEAL_GAP_SECS: i64 = 900;

/// Soft character cap per sealed chat conversation window (~300-450 tokens).
pub const MAX_WINDOW_CHARS: usize = 450;

/// Hard maximum message count grouped into a single chat window.
pub const MAX_WINDOW_MSGS: usize = 16;

/// Minimum non-whitespace meaningful characters required to emit a semantic chunk.
pub const MIN_CHUNK_CHARS: usize = 6;

/// Maximum UTF-8 characters stored in a single article chunk.
const ARTICLE_CHUNK_CHARS: usize = 800;

/// Maximum number of chunks emitted per single article to prevent giant posts from dominating.
const MAX_CHUNKS_PER_ARTICLE: usize = 6;

/// One ready-to-embed text passage paired with its fixed pre-filter metadata.
#[derive(Debug, Clone)]
pub struct PendingChunk {
    pub text: String,
    pub meta: ChunkMeta,
}

/// Scope selector for incremental/backfill embedding runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EmbedScope {
    #[default]
    All,
    Messages,
    Articles,
    Moments,
}

impl EmbedScope {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("messages") => EmbedScope::Messages,
            Some(s) if s.eq_ignore_ascii_case("articles") => EmbedScope::Articles,
            Some(s) if s.eq_ignore_ascii_case("moments") => EmbedScope::Moments,
            _ => EmbedScope::All,
        }
    }
}

/// Bounds for one lock-free extraction slice from SQLite.
#[derive(Debug, Clone, Copy)]
pub struct PendingPlan {
    pub scope: EmbedScope,
    pub max_chunks: usize,
    pub now_secs: i64,
}

impl Default for PendingPlan {
    fn default() -> Self {
        Self {
            scope: EmbedScope::All,
            max_chunks: 256,
            now_secs: now_ms() / 1000,
        }
    }
}

/// Extracted batch of pending chunks plus updated cursors to persist once embedded.
#[derive(Debug, Clone, Default)]
pub struct PendingChunkBatch {
    pub chunks: Vec<PendingChunk>,
    pub room_cursor_updates: BTreeMap<String, RoomCursor>,
    pub article_cursor: Option<(i64, i64)>,
    pub moment_cursor: Option<i64>,
    /// True if more sealed work likely remains beyond `max_chunks`.
    pub has_more: bool,
}

impl PendingChunkBatch {
    pub fn apply_cursors(&self, manifest: &mut VectorManifest) {
        for (room, cur) in &self.room_cursor_updates {
            manifest.room_cursors.insert(room.clone(), *cur);
        }
        if let Some((ms, id)) = self.article_cursor {
            manifest.article_cursor_ms = ms;
            manifest.article_cursor_id = id;
        }
        if let Some(mid) = self.moment_cursor {
            manifest.moment_cursor_id = mid;
        }
    }

    pub fn has_cursor_progress(&self) -> bool {
        !self.room_cursor_updates.is_empty()
            || self.article_cursor.is_some()
            || self.moment_cursor.is_some()
    }
}

/// Returns `true` if `text` is pure filler/placeholder/punctuation too noisy to embed.
pub fn is_noise_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Strip common bracketed WeChat placeholders like `[动画表情]`, `[图片]`, `[语音]`.
    let mut cleaned = String::with_capacity(trimmed.len());
    let mut in_bracket = false;
    for ch in trimmed.chars() {
        if ch == '[' {
            in_bracket = true;
            continue;
        }
        if ch == ']' && in_bracket {
            in_bracket = false;
            continue;
        }
        if !in_bracket && !ch.is_whitespace() {
            cleaned.push(ch);
        }
    }
    let meaningful_chars: Vec<char> = cleaned
        .chars()
        .filter(|c| c.is_alphanumeric() || crate::lexical::is_han(*c))
        .collect();
    if meaningful_chars.len() < MIN_CHUNK_CHARS {
        return true;
    }
    // Filter repetitive laughter / single-char spam (`哈哈哈哈哈哈`, `666666`, `嗯嗯嗯嗯嗯嗯`).
    let unique: HashSet<char> = meaningful_chars.iter().copied().collect();
    unique.len() <= 2 && meaningful_chars.len() <= 24
}

/// Collects up to `plan.max_chunks` sealed semantic chunks from `db` strictly beyond the watermarks
/// recorded in `manifest`, without performing any writes to `archive.db`.
pub fn collect_pending_chunks(
    db: &ArchiveDb,
    manifest: &VectorManifest,
    plan: PendingPlan,
) -> Result<PendingChunkBatch> {
    let mut batch = PendingChunkBatch::default();
    let limit = plan.max_chunks.max(1);

    if matches!(plan.scope, EmbedScope::All | EmbedScope::Articles) && batch.chunks.len() < limit {
        collect_articles(db, manifest, limit - batch.chunks.len(), &mut batch)?;
    }
    if matches!(plan.scope, EmbedScope::All | EmbedScope::Moments) && batch.chunks.len() < limit {
        collect_moments(db, manifest, limit - batch.chunks.len(), &mut batch)?;
    }
    if matches!(plan.scope, EmbedScope::All | EmbedScope::Messages) && batch.chunks.len() < limit {
        collect_chat_windows(
            db,
            manifest,
            limit - batch.chunks.len(),
            plan.now_secs,
            &mut batch,
        )?;
    }

    Ok(batch)
}

fn collect_articles(
    db: &ArchiveDb,
    manifest: &VectorManifest,
    budget: usize,
    batch: &mut PendingChunkBatch,
) -> Result<()> {
    let fetch_rows = budget.clamp(8, 128) as i64;
    let mut stmt = db.conn().prepare(
        "SELECT id, publisher_id, COALESCE(title, ''), body_text, COALESCE(note, ''),
                COALESCE(published_ts, updated_ms / 1000), updated_ms
         FROM articles
         WHERE capture_state = 'complete'
           AND (updated_ms > ?1 OR (updated_ms = ?1 AND id > ?2))
         ORDER BY updated_ms ASC, id ASC
         LIMIT ?3",
    )?;
    let rows: Vec<(i64, String, String, String, String, i64, i64)> = stmt
        .query_map(
            params![
                manifest.article_cursor_ms,
                manifest.article_cursor_id,
                fetch_rows
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if rows.len() == fetch_rows as usize {
        batch.has_more = true;
    }

    let mut emitted = 0usize;
    for (id, publisher_id, title, body, note, pub_ts, updated_ms) in rows {
        let pieces = chunk_article_text(&title, &body, &note);
        if emitted > 0 && emitted + pieces.len() > budget {
            batch.has_more = true;
            break;
        }
        let pub_ord = stable_ord(&publisher_id);
        for (idx, piece) in pieces.into_iter().enumerate() {
            batch.chunks.push(PendingChunk {
                text: piece,
                meta: ChunkMeta {
                    entity_kind: EntityKind::Article,
                    kind_mask: KIND_BIT_BODY,
                    has_image: false,
                    aux: idx as u32,
                    primary_id: id,
                    end_id: id,
                    room_ord: pub_ord,
                    sender_ord: pub_ord,
                    ts: pub_ts,
                },
            });
            emitted += 1;
        }
        batch.article_cursor = Some((updated_ms, id));
        if emitted >= budget {
            break;
        }
    }
    Ok(())
}

fn chunk_article_text(title: &str, body: &str, note: &str) -> Vec<String> {
    let title_t = title.trim();
    let note_t = note.trim();
    let body_t = body.trim();

    let mut header = String::new();
    if !title_t.is_empty() {
        header.push_str(title_t);
    }
    if !note_t.is_empty() {
        if !header.is_empty() {
            header.push('\n');
        }
        header.push_str(note_t);
    }

    if body_t.is_empty() {
        return if !is_noise_text(&header) {
            vec![header]
        } else {
            Vec::new()
        };
    }

    let mut out = Vec::new();
    let mut current = String::new();
    let mut cur_chars = 0usize;

    let flush = |cur: &mut String, cur_len: &mut usize, out: &mut Vec<String>| {
        let trimmed = cur.trim();
        if !trimmed.is_empty() {
            let text = if out.is_empty() && !header.is_empty() {
                format!("{header}\n{trimmed}")
            } else if !title_t.is_empty() {
                format!("{title_t}\n{trimmed}")
            } else {
                trimmed.to_string()
            };
            if !is_noise_text(&text) {
                out.push(text);
            }
        }
        cur.clear();
        *cur_len = 0;
    };

    for para in body_t.split('\n').map(str::trim).filter(|s| !s.is_empty()) {
        if out.len() >= MAX_CHUNKS_PER_ARTICLE {
            break;
        }
        let plen = para.chars().count();
        if cur_chars > 0 && cur_chars + plen > ARTICLE_CHUNK_CHARS {
            flush(&mut current, &mut cur_chars, &mut out);
            if out.len() >= MAX_CHUNKS_PER_ARTICLE {
                break;
            }
        }
        if plen > ARTICLE_CHUNK_CHARS {
            let mut slice_start = 0usize;
            let chars: Vec<(usize, char)> = para.char_indices().collect();
            while slice_start < chars.len() && out.len() < MAX_CHUNKS_PER_ARTICLE {
                let slice_end = (slice_start + ARTICLE_CHUNK_CHARS).min(chars.len());
                let byte_s = chars[slice_start].0;
                let byte_e = if slice_end < chars.len() {
                    chars[slice_end].0
                } else {
                    para.len()
                };
                current.push_str(&para[byte_s..byte_e]);
                cur_chars = slice_end - slice_start;
                flush(&mut current, &mut cur_chars, &mut out);
                slice_start = slice_end;
            }
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(para);
            cur_chars += plen;
        }
    }
    if cur_chars > 0 && out.len() < MAX_CHUNKS_PER_ARTICLE {
        flush(&mut current, &mut cur_chars, &mut out);
    }
    if out.is_empty() && !is_noise_text(&header) {
        out.push(header);
    }
    out
}

struct MomentRow {
    id: i64,
    author: String,
    posted_ts: i64,
    text: String,
    location: String,
    link_title: String,
    comments_json: String,
    note: String,
    media_json: String,
}

fn collect_moments(
    db: &ArchiveDb,
    manifest: &VectorManifest,
    budget: usize,
    batch: &mut PendingChunkBatch,
) -> Result<()> {
    let fetch_rows = budget.clamp(16, 256) as i64;
    let mut stmt = db.conn().prepare(
        "SELECT id, author, posted_ts, text, COALESCE(location, ''),
                COALESCE(link_title, ''), COALESCE(comments_json, ''), COALESCE(note, ''),
                COALESCE(media_json, '')
         FROM moments
         WHERE id > ?1
         ORDER BY id ASC
         LIMIT ?2",
    )?;
    let rows: Vec<MomentRow> = stmt
        .query_map(params![manifest.moment_cursor_id, fetch_rows], |r| {
            Ok(MomentRow {
                id: r.get(0)?,
                author: r.get(1)?,
                posted_ts: r.get(2)?,
                text: r.get(3)?,
                location: r.get(4)?,
                link_title: r.get(5)?,
                comments_json: r.get(6)?,
                note: r.get(7)?,
                media_json: r.get(8)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    if rows.len() == fetch_rows as usize {
        batch.has_more = true;
    }

    let mut emitted = 0usize;
    for MomentRow {
        id,
        author,
        posted_ts,
        text,
        location,
        link_title,
        comments_json,
        note,
        media_json,
    } in rows
    {
        let mut parts = Vec::new();
        if !text.trim().is_empty() {
            parts.push(text.trim().to_string());
        }
        if !link_title.trim().is_empty() {
            parts.push(link_title.trim().to_string());
        }
        if !location.trim().is_empty() {
            parts.push(location.trim().to_string());
        }
        if !note.trim().is_empty() {
            parts.push(note.trim().to_string());
        }
        if !comments_json.trim().is_empty() {
            if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&comments_json) {
                for item in arr.iter().take(8) {
                    if let Some(c) = item.get("content").and_then(|v| v.as_str()) {
                        if !c.trim().is_empty() {
                            parts.push(c.trim().to_string());
                        }
                    }
                }
            }
        }
        let combined = truncate_chars(&parts.join("\n"), 600);
        if !is_noise_text(&combined) {
            let has_image = media_json.contains("\"image\"") || media_json.contains("blob_sha256");
            batch.chunks.push(PendingChunk {
                text: combined,
                meta: ChunkMeta {
                    entity_kind: EntityKind::Moment,
                    kind_mask: KIND_BIT_BODY,
                    has_image,
                    aux: 0,
                    primary_id: id,
                    end_id: id,
                    room_ord: 0,
                    sender_ord: stable_ord(&author),
                    ts: posted_ts,
                },
            });
            emitted += 1;
        }
        batch.moment_cursor = Some(id);
        if emitted >= budget {
            batch.has_more = true;
            break;
        }
    }
    Ok(())
}

struct MsgRow {
    id: i64,
    sender: String,
    sent_ts: i64,
    sort_seq: i64,
    text: String,
    forwarded_json: Option<String>,
    note: Option<String>,
}

struct OpenWindow {
    start_ts: i64,
    end_ts: i64,
    end_sort_seq: i64,
    end_id: i64,
    anchor_id: i64,
    anchor_chars: usize,
    msg_count: u32,
    kind_mask: u8,
    has_image: bool,
    single_sender: Option<String>,
    multi_sender: bool,
    lines: Vec<String>,
    char_count: usize,
}

impl OpenWindow {
    fn into_pending(self, room_ord: u64) -> (Option<PendingChunk>, RoomCursor) {
        let cursor = RoomCursor {
            last_ts: self.end_ts,
            last_sort_seq: self.end_sort_seq,
            last_id: self.end_id,
        };
        let combined = truncate_chars(&self.lines.join("\n"), 650);
        if is_noise_text(&combined) {
            return (None, cursor);
        }
        let sender_ord = if !self.multi_sender {
            self.single_sender
                .as_deref()
                .map(stable_ord)
                .unwrap_or(0)
        } else {
            0
        };
        let chunk = PendingChunk {
            text: combined,
            meta: ChunkMeta {
                entity_kind: EntityKind::MessageWindow,
                kind_mask: self.kind_mask,
                has_image: self.has_image,
                aux: self.msg_count,
                primary_id: self.anchor_id,
                // Store `start_ts` in `end_id` so `(room_ord, start_ts..=ts)` uniquely bounds
                // the window in that room even when backfilled message IDs are non-monotonic.
                end_id: self.start_ts,
                room_ord,
                sender_ord,
                ts: self.end_ts,
            },
        };
        (Some(chunk), cursor)
    }
}

fn collect_chat_windows(
    db: &ArchiveDb,
    manifest: &VectorManifest,
    budget: usize,
    now_secs: i64,
    batch: &mut PendingChunkBatch,
) -> Result<()> {
    // Fast O(rooms) lookup from trigger-maintained `room_stats` — skips untouched rooms immediately.
    // Prioritize personal / normal rooms (< 100k messages) before mega-chatrooms so recent direct
    // and regular group conversations become semantically searchable first during initial backfill.
    let mut room_stmt = db.conn().prepare(
        "SELECT room_id, COALESCE(last_ts, 0)
         FROM room_stats
         WHERE msg_count > 0
         ORDER BY CASE WHEN msg_count >= 100000 THEN 1 ELSE 0 END ASC,
                  COALESCE(last_ts, 0) DESC,
                  room_id ASC",
    )?;
    let rooms: Vec<(String, i64)> = room_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut emitted = 0usize;
    let mut rooms_scanned = 0usize;
    const MAX_ROOMS_PER_SLICE: usize = 64;
    const MSGS_PER_ROOM_SLICE: i64 = 1_000;

    for (room_id, room_last_ts) in rooms {
        if emitted >= budget {
            batch.has_more = true;
            break;
        }
        let prev = manifest.room_cursors.get(&room_id).copied();
        if let Some(cur) = prev {
            if room_last_ts < cur.last_ts {
                continue;
            }
            // Historical room already caught up through `last_ts` and well past seal gap.
            if room_last_ts == cur.last_ts && now_secs - room_last_ts >= SEAL_GAP_SECS + 60 {
                continue;
            }
        }
        // Skip brand-new room whose only activity is still inside the unsealed trailing window.
        if prev.is_none() && room_last_ts > 0 && now_secs - room_last_ts < SEAL_GAP_SECS {
            // Still may have older sealed history if room has many messages; inspect normally.
        }

        if rooms_scanned >= MAX_ROOMS_PER_SLICE {
            batch.has_more = true;
            break;
        }
        rooms_scanned += 1;

        let cur = prev.unwrap_or(RoomCursor {
            last_ts: i64::MIN,
            last_sort_seq: i64::MIN,
            last_id: i64::MIN,
        });

        let mut stmt = db.conn().prepare_cached(
            "SELECT id, sender, sent_ts, sort_seq, text, forwarded_json, note
             FROM messages
             WHERE room_id = ?1
               AND (
                    sent_ts > ?2
                    OR (sent_ts = ?2 AND sort_seq > ?3)
                    OR (sent_ts = ?2 AND sort_seq = ?3 AND id > ?4)
               )
             ORDER BY sent_ts ASC, sort_seq ASC, id ASC
             LIMIT ?5",
        )?;
        let rows: Vec<MsgRow> = stmt
            .query_map(
                params![room_id, cur.last_ts, cur.last_sort_seq, cur.last_id, MSGS_PER_ROOM_SLICE],
                |r| {
                    Ok(MsgRow {
                        id: r.get(0)?,
                        sender: r.get(1)?,
                        sent_ts: r.get(2)?,
                        sort_seq: r.get(3)?,
                        text: r.get(4)?,
                        forwarded_json: r.get(5)?,
                        note: r.get(6)?,
                    })
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        if rows.is_empty() {
            continue;
        }
        let fetched_full_page = rows.len() == MSGS_PER_ROOM_SLICE as usize;
        if fetched_full_page {
            batch.has_more = true;
        }

        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let mut atts_by_msg = db.attachments_for_messages(&ids)?;
        let room_ord = stable_ord(&room_id);

        let mut open: Option<OpenWindow> = None;
        let mut latest_sealed_cursor: Option<RoomCursor> = None;

        for row in rows {
            let row_atts = atts_by_msg.remove(&row.id).unwrap_or_default();
            let (msg_text, msg_kind_mask, msg_has_image) =
                extract_message_semantic_text(&row, &row_atts);
            let msg_chars = msg_text.chars().count();

            let should_seal_prev = if let Some(ref w) = open {
                row.sent_ts.saturating_sub(w.end_ts) > SEAL_GAP_SECS
                    || w.msg_count as usize >= MAX_WINDOW_MSGS
                    || (w.char_count > 0 && w.char_count + msg_chars > MAX_WINDOW_CHARS)
            } else {
                false
            };

            if should_seal_prev {
                let finished = open.take().unwrap();
                let (maybe_chunk, next_cur) = finished.into_pending(room_ord);
                latest_sealed_cursor = Some(next_cur);
                if let Some(chunk) = maybe_chunk {
                    batch.chunks.push(chunk);
                    emitted += 1;
                    if emitted >= budget {
                        batch.has_more = true;
                        break;
                    }
                }
            }

            if let Some(ref mut w) = open {
                w.end_ts = row.sent_ts;
                w.end_sort_seq = row.sort_seq;
                w.end_id = row.id;
                w.msg_count += 1;
                w.kind_mask |= msg_kind_mask;
                w.has_image |= msg_has_image;
                if !w.multi_sender {
                    match w.single_sender.as_deref() {
                        Some(s) if s == row.sender => {}
                        Some(_) => w.multi_sender = true,
                        None => w.single_sender = Some(row.sender.clone()),
                    }
                }
                if msg_chars > w.anchor_chars {
                    w.anchor_id = row.id;
                    w.anchor_chars = msg_chars;
                }
                if !msg_text.is_empty() {
                    w.lines.push(msg_text);
                    w.char_count += msg_chars;
                }
            } else {
                let mut lines = Vec::new();
                if !msg_text.is_empty() {
                    lines.push(msg_text);
                }
                open = Some(OpenWindow {
                    start_ts: row.sent_ts,
                    end_ts: row.sent_ts,
                    end_sort_seq: row.sort_seq,
                    end_id: row.id,
                    anchor_id: row.id,
                    anchor_chars: msg_chars,
                    msg_count: 1,
                    kind_mask: msg_kind_mask,
                    has_image: msg_has_image,
                    single_sender: Some(row.sender),
                    multi_sender: false,
                    lines,
                    char_count: msg_chars,
                });
            }
        }

        // Seal trailing window ONLY when:
        // - we reached the actual tail of the room (`!fetched_full_page`) AND it has been silent
        //   for at least `SEAL_GAP_SECS`, OR
        // - it already hit the hard window size/count cap.
        if emitted < budget {
            if let Some(w) = open {
                let hit_cap = w.msg_count as usize >= MAX_WINDOW_MSGS
                    || w.char_count >= MAX_WINDOW_CHARS;
                let silent_enough =
                    !fetched_full_page && now_secs.saturating_sub(w.end_ts) >= SEAL_GAP_SECS;
                if hit_cap || silent_enough {
                    let (maybe_chunk, next_cur) = w.into_pending(room_ord);
                    latest_sealed_cursor = Some(next_cur);
                    if let Some(chunk) = maybe_chunk {
                        batch.chunks.push(chunk);
                        emitted += 1;
                    }
                }
            }
        }

        if let Some(sealed_cur) = latest_sealed_cursor {
            batch.room_cursor_updates.insert(room_id, sealed_cur);
        }
    }

    Ok(())
}

fn extract_message_semantic_text(
    row: &MsgRow,
    atts: &[crate::db::AttachmentRow],
) -> (String, u8, bool) {
    let mut parts = Vec::new();
    let mut kind_mask = 0u8;
    let mut has_image = false;

    let body = row.text.trim();
    if !body.is_empty() {
        parts.push(truncate_chars(body, 280));
        kind_mask |= KIND_BIT_BODY;
    }
    if let Some(note) = row.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(truncate_chars(note, 160));
        kind_mask |= KIND_BIT_BODY;
    }
    if let Some(fj) = row.forwarded_json.as_deref().filter(|s| !s.trim().is_empty()) {
        let mut fwd_pieces = Vec::new();
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(fj) {
            collect_fwd_strings(&val, &mut fwd_pieces, 6);
        }
        if !fwd_pieces.is_empty() {
            parts.push(truncate_chars(&fwd_pieces.join(" "), 240));
            kind_mask |= KIND_BIT_FORWARD;
        }
    }
    for att in atts {
        if att.role == "image" {
            has_image = true;
        }
        if let Some(ocr) = att
            .ocr_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(truncate_chars(ocr, 240));
            kind_mask |= KIND_BIT_OCR;
        }
        if let Some(tr) = att
            .transcript_text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(truncate_chars(tr, 280));
            kind_mask |= KIND_BIT_VOICE;
        }
        if let Some(fname) = att
            .filename
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(truncate_chars(fname, 120));
            kind_mask |= KIND_BIT_FILE;
        }
    }

    (parts.join(" "), kind_mask, has_image)
}

fn collect_fwd_strings(val: &serde_json::Value, out: &mut Vec<String>, cap: usize) {
    if out.len() >= cap {
        return;
    }
    match val {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_fwd_strings(item, out, cap);
                if out.len() >= cap {
                    break;
                }
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["title", "text", "desc", "summary"] {
                if let Some(serde_json::Value::String(s)) = map.get(key) {
                    let t = s.trim();
                    if !t.is_empty() && out.len() < cap {
                        out.push(t.to_string());
                    }
                }
            }
            for key in ["items", "children", "forwarded"] {
                if let Some(sub) = map.get(key) {
                    collect_fwd_strings(sub, out, cap);
                }
            }
        }
        _ => {}
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.char_indices();
    match iter.nth(max_chars) {
        Some((byte_idx, _)) => s[..byte_idx].to_string(),
        None => s.to_string(),
    }
}
