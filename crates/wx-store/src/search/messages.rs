//! Chat message search execution, disjunctive faceting, ordinal maps, and hit hydration.
use std::collections::{BTreeMap, HashMap};

use anyhow::{bail, ensure, Result};
use rusqlite::OptionalExtension;

use super::{
    can_try_smart_fallback, extract_forwarded_texts, stable_ord, MessageHit,
    MessageIdSearchResponse, MessageSearchQuery, MessageSearchResponse, OrdMaps,
    SearchHitAttachment, SearchMode, SearchReader, Snippet, StructuredFacets, SQL_IN_CHUNK_SIZE,
};
use crate::{
    db::ArchiveDb,
    lexical::{
        self, LexicalReadOnly, Query, FACET_DAY, FACET_KIND, FACET_MONTH, FACET_NONE, FACET_ROOM,
        FACET_SENDER,
    },
};

const SAME_IMAGE_CANDIDATE_CAP: usize = 2_048;
const TAGGED_SEARCH_CANDIDATE_CAP: usize = 10_000;
/// Hard upper bound on per-request search page size to prevent OOM and full-table scans.
pub const MAX_SEARCH_LIMIT: usize = 200;

/// One-shot read-only message search (used by CLI).
pub fn search_messages(db: &ArchiveDb, q: &MessageSearchQuery) -> Result<MessageSearchResponse> {
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;
    reader.search_messages(db, q)
}

fn execute_tagged_message_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &MessageSearchQuery,
    tag: &str,
) -> Result<MessageSearchResponse> {
    let limit = if q.limit == 0 {
        30
    } else {
        q.limit.min(MAX_SEARCH_LIMIT)
    };
    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.strip_prefix("t:").or(Some(c)))
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);

    let mut tagged_ids = std::collections::HashSet::new();
    {
        let mut stmt = db
            .conn()
            .prepare("SELECT entity_id FROM entity_tags WHERE entity_kind = 'message' AND tag = ?1")?;
        let mut rows = stmt.query([tag])?;
        while let Some(r) = rows.next()? {
            tagged_ids.insert(r.get::<_, i64>(0)?);
        }
    }
    if tagged_ids.is_empty() {
        return Ok(MessageSearchResponse {
            total: 0,
            facets: StructuredFacets::default(),
            hits: Vec::new(),
            next_cursor: None,
            fallback: false,
        });
    }

    let mut lex_q = Query {
        text: q.text.clone(),
        room: q.room.as_deref().map(stable_ord),
        sender: q.sender.as_deref().map(stable_ord),
        after: q.after,
        before: q.before,
        kind: q.kind.clone(),
        has_image: q.has_image || q.same_image,
        exclude: q.exclude.clone(),
        limit: TAGGED_SEARCH_CANDIDATE_CAP,
        relevance: q.relevance,
        mode: q.mode,
        fallback: false,
        tz_offset_mins: q.tz_offset_mins,
    };
    let mut used_fallback = false;
    let res = {
        let primary = reader.search_with_facets(&lex_q, FACET_NONE)?;
        let primary_any = primary
            .hits
            .iter()
            .any(|h| tagged_ids.contains(&(h.key as i64)));
        if !primary_any && can_try_smart_fallback(lex_q.mode, &q.text) {
            lex_q.fallback = true;
            let fb = reader.search_with_facets(&lex_q, FACET_NONE)?;
            if fb.hits.iter().any(|h| tagged_ids.contains(&(h.key as i64))) {
                used_fallback = true;
                fb
            } else {
                lex_q.fallback = false;
                primary
            }
        } else {
            primary
        }
    };

    let matched_ids: Vec<i64> = res
        .hits
        .iter()
        .map(|h| h.key as i64)
        .filter(|id| tagged_ids.contains(id))
        .collect();
    let total = matched_ids.len();

    let mut facets = StructuredFacets::default();
    if !q.skip_facets && offset == 0 {
        let has_time_filter = q.after.is_some() || q.before.is_some();
        if !matched_ids.is_empty() {
            for chunk in matched_ids.chunks(SQL_IN_CHUNK_SIZE) {
                let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT room_id, sender, sent_ts FROM messages WHERE id IN ({placeholders})"
                );
                let mut stmt = db.conn().prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let rid: String = r.get(0)?;
                    let snd: String = r.get(1)?;
                    let ts: i64 = r.get(2)?;
                    *facets.room.entry(rid).or_default() += 1;
                    *facets.sender.entry(snd).or_default() += 1;
                    if !has_time_filter {
                        if let Some(m) =
                            lexical::unix_secs_to_month_string_with_tz(ts, q.tz_offset_mins)
                        {
                            *facets.month.entry(m).or_default() += 1;
                        }
                        if let Some(d) =
                            lexical::unix_secs_to_day_string_with_tz(ts, q.tz_offset_mins)
                        {
                            *facets.day.entry(d).or_default() += 1;
                        }
                    }
                }
            }
        }
        if has_time_filter {
            let mut no_time_lex_q = lex_q.clone();
            no_time_lex_q.after = None;
            no_time_lex_q.before = None;
            no_time_lex_q.relevance = false;
            let no_time_res = reader.search_with_facets_allow_all(&no_time_lex_q, FACET_NONE)?;
            let date_ids: Vec<i64> = no_time_res
                .hits
                .iter()
                .map(|h| h.key as i64)
                .filter(|id| tagged_ids.contains(id))
                .collect();
            for chunk in date_ids.chunks(SQL_IN_CHUNK_SIZE) {
                let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!("SELECT sent_ts FROM messages WHERE id IN ({placeholders})");
                let mut stmt = db.conn().prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                while let Some(r) = rows.next()? {
                    let ts: i64 = r.get(0)?;
                    if let Some(m) =
                        lexical::unix_secs_to_month_string_with_tz(ts, q.tz_offset_mins)
                    {
                        *facets.month.entry(m).or_default() += 1;
                    }
                    if let Some(d) =
                        lexical::unix_secs_to_day_string_with_tz(ts, q.tz_offset_mins)
                    {
                        *facets.day.entry(d).or_default() += 1;
                    }
                }
            }
        }
    }

    if offset >= total {
        return Ok(MessageSearchResponse {
            total,
            facets,
            hits: Vec::new(),
            next_cursor: None,
            fallback: used_fallback,
        });
    }
    let end = offset.saturating_add(limit).min(total);
    let page_ids = &matched_ids[offset..end];
    let mut hits = hydrate_message_hits_by_ids(
        db,
        page_ids,
        &q.text,
        q.kind.as_deref(),
        q.has_image,
        q.mode,
    )?;
    populate_hit_blob_ref_counts(db, &mut hits);
    let next_cursor = (end < total && !hits.is_empty()).then(|| format!("t:{end}"));
    Ok(MessageSearchResponse {
        total,
        facets,
        hits,
        next_cursor,
        fallback: used_fallback,
    })
}

/// Execute lexical message search returning only hit IDs + facets (no SQLite message hydration).
/// Callers needing `--same-image` verification or tag filtering should use `execute_message_search`.
pub(super) fn execute_message_search_ids(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &MessageSearchQuery,
    cached_maps: Option<&OrdMaps>,
    on_full_fallback: Option<&mut dyn FnMut(&OrdMaps)>,
) -> Result<MessageIdSearchResponse> {
    let limit = if q.limit == 0 {
        30
    } else {
        q.limit.min(MAX_SEARCH_LIMIT)
    };
    let has_filter = q.room.is_some()
        || q.sender.is_some()
        || q.after.is_some()
        || q.before.is_some()
        || q.kind.is_some()
        || q.has_image
        || q.same_image;
    if q.text.trim().is_empty() && !has_filter {
        return Ok(MessageIdSearchResponse {
            total: 0,
            facets: StructuredFacets::default(),
            ids: Vec::new(),
            next_cursor: None,
            fallback: false,
        });
    }

    let mut lex_q = Query {
        text: q.text.clone(),
        room: q.room.as_deref().map(stable_ord),
        sender: q.sender.as_deref().map(stable_ord),
        after: q.after,
        before: q.before,
        kind: q.kind.clone(),
        has_image: q.has_image,
        exclude: q.exclude.clone(),
        limit,
        relevance: if q.text.trim().is_empty() {
            false
        } else {
            q.relevance
        },
        mode: q.mode,
        fallback: false,
        tz_offset_mins: q.tz_offset_mins,
    };

    let main_facet_mask = if q.skip_facets {
        FACET_NONE
    } else {
        let mut mask = FACET_NONE;
        if lex_q.room.is_none() {
            mask |= FACET_ROOM;
        }
        if lex_q.sender.is_none() {
            mask |= FACET_SENDER;
        }
        if lex_q.after.is_none() && lex_q.before.is_none() {
            mask |= FACET_MONTH | FACET_DAY;
        }
        if lex_q.kind.is_none() {
            mask |= FACET_KIND;
        }
        mask
    };

    let mut used_fallback = false;
    let primary =
        reader.search_cursor_with_facets(&lex_q, q.cursor.as_deref(), main_facet_mask)?;
    let res = if primary.total == 0 && can_try_smart_fallback(lex_q.mode, &q.text) {
        lex_q.fallback = true;
        let fb =
            reader.search_cursor_with_facets(&lex_q, q.cursor.as_deref(), main_facet_mask)?;
        if fb.total > 0 {
            used_fallback = true;
            fb
        } else {
            lex_q.fallback = false;
            primary
        }
    } else {
        primary
    };

    let facets = if q.skip_facets {
        StructuredFacets::default()
    } else {
        let is_unfiltered = |fq: &Query| {
            fq.text.trim().is_empty()
                && fq.room.is_none()
                && fq.sender.is_none()
                && fq.after.is_none()
                && fq.before.is_none()
                && fq.kind.is_none()
                && !fq.has_image
                && fq.exclude.as_deref().is_none_or(|s| s.trim().is_empty())
        };
        let mut precomputed_room_facets: Option<BTreeMap<String, usize>> = None;
        let room_raw = if lex_q.room.is_some() {
            let mut fq = lex_q.clone();
            fq.room = None;
            fq.limit = 0;
            fq.relevance = false;
            if is_unfiltered(&fq) {
                let mut rooms = BTreeMap::new();
                if let Ok(mut stmt) = db
                    .conn()
                    .prepare("SELECT room_id, msg_count FROM room_stats WHERE msg_count > 0")
                {
                    if let Ok(mut rows) = stmt.query([]) {
                        while let Ok(Some(r)) = rows.next() {
                            if let (Ok(rid), Ok(cnt)) = (r.get::<_, String>(0), r.get::<_, i64>(1)) {
                                rooms.insert(rid, cnt.max(0) as usize);
                            }
                        }
                    }
                }
                precomputed_room_facets = Some(rooms);
                BTreeMap::new()
            } else {
                reader.search_with_facets_allow_all(&fq, FACET_ROOM)?.facets
            }
        } else {
            res.facets
        };
        let sender_raw = if lex_q.sender.is_some() {
            let mut fq = lex_q.clone();
            fq.sender = None;
            fq.limit = 0;
            fq.relevance = false;
            reader
                .search_with_facets_allow_all(&fq, FACET_SENDER)?
                .sender_facets
        } else {
            res.sender_facets
        };
        let (month_facets, day_facets) = if lex_q.after.is_some() || lex_q.before.is_some() {
            let mut fq = lex_q.clone();
            fq.after = None;
            fq.before = None;
            fq.limit = 0;
            fq.relevance = false;
            let tr = reader.search_with_facets_allow_all(&fq, FACET_MONTH | FACET_DAY)?;
            (tr.month_facets, tr.day_facets)
        } else {
            (res.month_facets, res.day_facets)
        };

        let (single_kind_counts, multi_kind_mask) = if lex_q.kind.is_some() {
            let mut fq = lex_q.clone();
            fq.kind = None;
            fq.limit = 0;
            fq.relevance = false;
            let kr = reader.search_with_facets_allow_all(&fq, FACET_KIND)?;
            (kr.single_kind_counts, kr.multi_kind_mask)
        } else {
            (res.single_kind_counts, res.multi_kind_mask)
        };
        let mut kind_facets = BTreeMap::new();
        const KIND_SLOTS: [(&str, usize); 5] = [
            ("body", 0),
            ("ocr", 1),
            ("forward", 2),
            ("voice", 3),
            ("file", 4),
        ];
        for (k, slot) in KIND_SLOTS {
            let cnt = if (multi_kind_mask & (1u8 << slot)) == 0 {
                single_kind_counts[slot] as usize
            } else {
                let mut fq = lex_q.clone();
                fq.kind = Some(k.to_string());
                fq.limit = 0;
                fq.relevance = false;
                reader.count(&fq).unwrap_or(0)
            };
            if cnt > 0 {
                kind_facets.insert(k.to_string(), cnt);
            }
        }

        let owned_maps;
        let maps = match cached_maps {
            Some(m) => m,
            None => {
                owned_maps = load_ord_maps_fast(db)?;
                &owned_maps
            }
        };
        let missing_any = room_raw.keys().any(|k| !maps.room_map.contains_key(k))
            || sender_raw.keys().any(|k| !maps.sender_map.contains_key(k));
        let fallback_maps;
        let resolved_maps = if missing_any && !maps.is_complete {
            fallback_maps = load_ord_maps_full(db)?;
            if let Some(cb) = on_full_fallback {
                cb(&fallback_maps);
            }
            &fallback_maps
        } else {
            maps
        };

        let room_facets = if let Some(pre) = precomputed_room_facets {
            pre
        } else {
            let mut rf = BTreeMap::new();
            for (ord, count) in room_raw {
                let room_name = resolved_maps
                    .room_map
                    .get(&ord)
                    .cloned()
                    .unwrap_or_else(|| format!("ord:{ord}"));
                rf.insert(room_name, count);
            }
            rf
        };
        let mut sender_facets = BTreeMap::new();
        for (ord, count) in sender_raw {
            let sender_name = resolved_maps
                .sender_map
                .get(&ord)
                .cloned()
                .unwrap_or_else(|| format!("ord:{ord}"));
            sender_facets.insert(sender_name, count);
        }

        StructuredFacets {
            room: room_facets,
            sender: sender_facets,
            kind: kind_facets,
            month: month_facets,
            day: day_facets,
        }
    };

    let ids: Vec<i64> = res.hits.iter().map(|h| h.key as i64).collect();
    Ok(MessageIdSearchResponse {
        total: res.total,
        facets,
        ids,
        next_cursor: res.next_cursor,
        fallback: used_fallback,
    })
}

pub(super) fn execute_message_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &MessageSearchQuery,
    cached_maps: Option<&OrdMaps>,
    on_full_fallback: Option<&mut dyn FnMut(&OrdMaps)>,
) -> Result<MessageSearchResponse> {
    let limit = if q.limit == 0 {
        30
    } else {
        q.limit.min(MAX_SEARCH_LIMIT)
    };
    if q.same_image {
        ensure!(
            !q.relevance,
            "--same-image requires chronological order (cannot combine with --relevance)"
        );
        ensure!(
            q.kind.is_none() || q.kind.as_deref() == Some("ocr"),
            "--same-image applies only to OCR queries"
        );
    }

    if let Some(tag) = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if q.text.trim().is_empty() {
            let mut clamped_q = q.clone();
            clamped_q.limit = limit;
            return db.filter_messages(&clamped_q);
        }
        return execute_tagged_message_search(db, reader, q, tag);
    }

    if q.same_image {
        let lex_q = Query {
            text: q.text.clone(),
            room: q.room.as_deref().map(stable_ord),
            sender: q.sender.as_deref().map(stable_ord),
            after: q.after,
            before: q.before,
            kind: Some("ocr".to_string()),
            has_image: true,
            exclude: q.exclude.clone(),
            limit: SAME_IMAGE_CANDIDATE_CAP + 1,
            relevance: false,
            mode: SearchMode::Exact,
            fallback: false,
            tz_offset_mins: q.tz_offset_mins,
        };
        let res = reader.search_with_facets(&lex_q, FACET_NONE)?;
        if res.total > SAME_IMAGE_CANDIDATE_CAP {
            bail!(
                "--same-image matched {} candidates (cap {}); narrow time range, room, or sender",
                res.total,
                SAME_IMAGE_CANDIDATE_CAP
            );
        }
        let mut verified_hits = Vec::new();
        let mut facets = StructuredFacets::default();
        let mut total_verified = 0usize;
        for hit in &res.hits {
            let id = hit.key as i64;
            if let Some((msg_hit, room_id)) = verify_and_hydrate_same_image(db, id, &q.text)? {
                total_verified += 1;
                if !q.skip_facets {
                    *facets.room.entry(room_id).or_default() += 1;
                    *facets.sender.entry(msg_hit.sender.clone()).or_default() += 1;
                    *facets.kind.entry("ocr".to_string()).or_default() += 1;
                    if let Some(m) =
                        lexical::unix_secs_to_month_string_with_tz(msg_hit.sent_ts, q.tz_offset_mins)
                    {
                        *facets.month.entry(m).or_default() += 1;
                    }
                    if let Some(d) =
                        lexical::unix_secs_to_day_string_with_tz(msg_hit.sent_ts, q.tz_offset_mins)
                    {
                        *facets.day.entry(d).or_default() += 1;
                    }
                }
                if verified_hits.len() < limit {
                    verified_hits.push(msg_hit);
                }
            }
        }
        populate_hit_blob_ref_counts(db, &mut verified_hits);
        return Ok(MessageSearchResponse {
            total: total_verified,
            facets,
            hits: verified_hits,
            next_cursor: None,
            fallback: false,
        });
    }

    let id_res = execute_message_search_ids(db, reader, q, cached_maps, on_full_fallback)?;
    let hits = hydrate_message_hits_batch(
        db,
        &id_res.ids,
        &q.text,
        q.kind.as_deref(),
        q.has_image,
        q.mode,
    )?;

    Ok(MessageSearchResponse {
        total: id_res.total,
        facets: id_res.facets,
        hits,
        next_cursor: id_res.next_cursor,
        fallback: id_res.fallback,
    })
}

/// Fast ordinal lookup built purely from small metadata tables (`contacts`, `room_stats`,
/// `room_members`) without scanning the multi-million-row `messages` table.
pub fn load_ord_maps_fast(db: &ArchiveDb) -> Result<OrdMaps> {
    let mut room_map = HashMap::new();
    let mut sender_map = HashMap::new();
    if let Ok(mut stmt) = db.conn().prepare("SELECT handle FROM contacts") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(handle) = r.get::<_, String>(0) {
                    let ord = stable_ord(&handle);
                    room_map.entry(ord).or_insert_with(|| handle.clone());
                    sender_map.entry(ord).or_insert(handle);
                }
            }
        }
    }
    if let Ok(mut stmt) = db.conn().prepare("SELECT room_id FROM room_stats") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(room) = r.get::<_, String>(0) {
                    let ord = stable_ord(&room);
                    room_map.entry(ord).or_insert_with(|| room.clone());
                    sender_map.entry(ord).or_insert(room);
                }
            }
        }
    }
    if let Ok(mut stmt) = db.conn().prepare("SELECT DISTINCT member_id FROM room_members") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(member) = r.get::<_, String>(0) {
                    sender_map.entry(stable_ord(&member)).or_insert(member);
                }
            }
        }
    }
    Ok(OrdMaps {
        room_map,
        sender_map,
        is_complete: false,
    })
}

/// Complete ordinal lookup including a fallback scan over `messages` for any handles absent
/// from `contacts` / `room_stats` / `room_members`.
pub fn load_ord_maps_full(db: &ArchiveDb) -> Result<OrdMaps> {
    let mut maps = load_ord_maps_fast(db)?;
    {
        // Loose index scan over `idx_messages_timeline(room_id, ...)` so distinct room lookup
        // runs in O(distinct_rooms * log N) milliseconds even on 10M+ message tables.
        let mut stmt = db.conn().prepare(
            "WITH RECURSIVE rooms(room_id) AS (
                 SELECT MIN(room_id) FROM messages
                 UNION ALL
                 SELECT (SELECT MIN(room_id) FROM messages WHERE room_id > rooms.room_id)
                 FROM rooms
                 WHERE rooms.room_id IS NOT NULL
             )
             SELECT room_id FROM rooms WHERE room_id IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get(0)?;
            maps.room_map.entry(stable_ord(&room)).or_insert(room);
        }
    }
    {
        // Loose index scan over `idx_messages_sender_ts(sender, sent_ts)` so distinct sender
        // lookup runs in O(distinct_senders * log N) instead of scanning every message row.
        let mut stmt = db.conn().prepare(
            "WITH RECURSIVE senders(sender) AS (
                 SELECT MIN(sender) FROM messages
                 UNION ALL
                 SELECT (SELECT MIN(sender) FROM messages WHERE sender > senders.sender)
                 FROM senders
                 WHERE senders.sender IS NOT NULL
             )
             SELECT sender FROM senders WHERE sender IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let sender: String = r.get(0)?;
            maps.sender_map.entry(stable_ord(&sender)).or_insert(sender);
        }
    }
    maps.is_complete = true;
    Ok(maps)
}

struct MsgHydrateRow {
    msg_key: String,
    room_id: String,
    sender: String,
    sent_ts: i64,
    recalled: i64,
    text: String,
    fwd_json: Option<String>,
    note: Option<String>,
}

/// Batch-hydrates message hits for an ordered slice of message IDs (used by both Tantivy search
/// and hybrid RRF semantic fusion).
pub fn hydrate_message_hits_by_ids(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
    kind_filter: Option<&str>,
    has_image: bool,
    mode: SearchMode,
) -> Result<Vec<MessageHit>> {
    hydrate_message_hits_batch(db, ids, query_text, kind_filter, has_image, mode)
}

fn hydrate_message_hits_batch(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
    kind_filter: Option<&str>,
    has_image: bool,
    mode: SearchMode,
) -> Result<Vec<MessageHit>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows_by_id: HashMap<i64, MsgHydrateRow> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, msg_key, room_id, sender, sent_ts, recalled, text, forwarded_json, note
             FROM messages WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            rows_by_id.insert(
                id,
                MsgHydrateRow {
                    msg_key: r.get(1)?,
                    room_id: r.get(2)?,
                    sender: r.get(3)?,
                    sent_ts: r.get(4)?,
                    recalled: r.get(5)?,
                    text: r.get(6)?,
                    fwd_json: r.get(7)?,
                    note: r.get(8)?,
                },
            );
        }
    }
    let mut atts_by_msg = db.attachments_for_messages(ids)?;
    let allow = |k: &str| kind_filter.is_none() || kind_filter == Some(k);
    let mut hits = Vec::with_capacity(ids.len());

    for &id in ids {
        let Some(MsgHydrateRow {
            msg_key,
            room_id,
            sender,
            sent_ts,
            recalled,
            text,
            fwd_json,
            note,
        }) = rows_by_id.remove(&id)
        else {
            continue;
        };

        let mut snippets = Vec::new();
        let mut hit_attachment: Option<SearchHitAttachment> = None;
        let mut forward_title: Option<String> = None;

        if allow("body") {
            if !text.is_empty() {
                let spans = lexical::spans_for_mode(&text, query_text, mode).unwrap_or_default();
                if !spans.is_empty() || query_text.trim().is_empty() {
                    snippets.push(Snippet {
                        kind: "body".into(),
                        text: text.clone(),
                        spans,
                        offset_ms: None,
                    });
                }
            }
            if let Some(n) = note.filter(|s| !s.is_empty()) {
                let spans = lexical::spans_for_mode(&n, query_text, mode).unwrap_or_default();
                if !spans.is_empty() {
                    snippets.push(Snippet {
                        kind: "note".into(),
                        text: n,
                        spans,
                        offset_ms: None,
                    });
                }
            }
        }
        if allow("forward") {
            if let Some(fj) = &fwd_json {
                for piece in extract_forwarded_texts(fj) {
                    let spans =
                        lexical::spans_for_mode(&piece, query_text, mode).unwrap_or_default();
                    if !spans.is_empty() {
                        if forward_title.is_none() {
                            forward_title = extract_forward_title(fj, &text);
                        }
                        snippets.push(Snippet {
                            kind: "forward".into(),
                            text: piece,
                            spans,
                            offset_ms: None,
                        });
                    }
                }
            }
        }
        let empty_query = query_text.trim().is_empty();
        let row_atts = atts_by_msg.remove(&id).unwrap_or_default();
        let to_hit_att = |a: &crate::db::AttachmentRow| SearchHitAttachment {
            blob_sha256: a.blob_sha256.clone(),
            thumb_sha256: a.thumb_sha256.clone(),
            filename: a.filename.clone(),
            size_bytes: a.bytes,
            mime: a.mime.clone(),
            width: a.width,
            height: a.height,
            blob_ref_count: None,
        };

        if empty_query {
            if kind_filter == Some("forward") {
                if let Some(fj) = &fwd_json {
                    forward_title = extract_forward_title(fj, &text);
                    if let Some(first) = extract_forwarded_texts(fj).into_iter().next() {
                        snippets.push(Snippet {
                            kind: "forward".into(),
                            text: first,
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            } else if kind_filter == Some("ocr") {
                if let Some(att) = row_atts
                    .iter()
                    .find(|a| a.ocr_text.as_deref().is_some_and(|s| !s.trim().is_empty()))
                {
                    hit_attachment = Some(to_hit_att(att));
                    if let Some(ocr) = att.ocr_text.as_deref() {
                        snippets.push(Snippet {
                            kind: "ocr".into(),
                            text: ocr.to_string(),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            } else if kind_filter == Some("voice") {
                if let Some(att) = row_atts
                    .iter()
                    .find(|a| a.transcript_text.as_deref().is_some_and(|s| !s.trim().is_empty()))
                {
                    if let Some(tr) = att.transcript_text.as_deref() {
                        snippets.push(Snippet {
                            kind: "voice".into(),
                            text: tr.to_string(),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            } else if kind_filter == Some("file") {
                if let Some(att) = row_atts
                    .iter()
                    .find(|a| a.filename.as_deref().is_some_and(|s| !s.trim().is_empty()))
                {
                    hit_attachment = Some(to_hit_att(att));
                    if let Some(fname) = att.filename.as_deref() {
                        snippets.push(Snippet {
                            kind: "file".into(),
                            text: fname.to_string(),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            } else if has_image {
                if let Some(img_att) = row_atts.iter().find(|a| a.role == "image") {
                    hit_attachment = Some(to_hit_att(img_att));
                    if let Some(ocr) = img_att.ocr_text.as_deref().filter(|s| !s.trim().is_empty()) {
                        snippets.push(Snippet {
                            kind: "ocr".into(),
                            text: ocr.to_string(),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            } else if let Some(att) = row_atts.iter().find(|a| a.role == "image") {
                hit_attachment = Some(to_hit_att(att));
            }
        } else {
            for att in &row_atts {
                if allow("ocr") {
                    if let Some(ocr) = att.ocr_text.as_deref().filter(|s| !s.is_empty()) {
                        let spans =
                            lexical::spans_for_mode(ocr, query_text, mode).unwrap_or_default();
                        if !spans.is_empty() {
                            if hit_attachment.is_none() {
                                hit_attachment = Some(to_hit_att(att));
                            }
                            snippets.push(Snippet {
                                kind: "ocr".into(),
                                text: ocr.to_string(),
                                spans,
                                offset_ms: None,
                            });
                        }
                    }
                }
                if allow("voice") {
                    if let Some(tr) = att.transcript_text.as_deref().filter(|s| !s.is_empty()) {
                        let spans =
                            lexical::spans_for_mode(tr, query_text, mode).unwrap_or_default();
                        if !spans.is_empty() {
                            let offset_ms = find_voice_segment_offset(
                                att.transcript_segments_json.as_deref(),
                                query_text,
                                mode,
                            );
                            snippets.push(Snippet {
                                kind: "voice".into(),
                                text: tr.to_string(),
                                spans,
                                offset_ms,
                            });
                        }
                    }
                }
                if allow("file") {
                    if let Some(fname) = att.filename.as_deref().filter(|s| !s.is_empty()) {
                        let spans =
                            lexical::spans_for_mode(fname, query_text, mode).unwrap_or_default();
                        if !spans.is_empty() {
                            if hit_attachment.is_none() {
                                hit_attachment = Some(to_hit_att(att));
                            }
                            snippets.push(Snippet {
                                kind: "file".into(),
                                text: fname.to_string(),
                                spans,
                                offset_ms: None,
                            });
                        }
                    }
                }
            }
        }
        if snippets.is_empty() {
            let trimmed_body = text.trim();
            let body_is_placeholder = trimmed_body.is_empty()
                || matches!(
                    trimmed_body,
                    "[图片]" | "[语音]" | "[视频]" | "[动画表情]" | "[表情]" | "[文件]" | "[实况照片]"
                );
            let body_chars = trimmed_body.chars().count();

            // 1. Merged forward messages carry only a generic title (`群聊的聊天记录`) in `text`;
            //    surface the actual forwarded dialogue excerpt + `forward_title` on semantic hits.
            if allow("forward") {
                if let Some(fj) = &fwd_json {
                    let pieces: Vec<String> = extract_forwarded_texts(fj)
                        .into_iter()
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect();
                    if !pieces.is_empty() {
                        forward_title = extract_forward_title(fj, &text);
                        snippets.push(Snippet {
                            kind: "forward".into(),
                            text: truncate_snippet_chars(&pieces.join(" · "), 240),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            }

            // 2. When `body` is empty, a media placeholder, or a tiny caption on an OCR/voice
            //    attachment, prefer the richer OCR/voice text so semantic hits show why they matched.
            if snippets.is_empty() && allow("ocr") {
                if let Some(att) = row_atts
                    .iter()
                    .find(|a| a.ocr_text.as_deref().is_some_and(|s| !s.trim().is_empty()))
                {
                    let ocr = att.ocr_text.as_deref().unwrap_or("").trim();
                    if body_is_placeholder || (body_chars < 16 && ocr.chars().count() > body_chars)
                    {
                        if hit_attachment.is_none() {
                            hit_attachment = Some(to_hit_att(att));
                        }
                        snippets.push(Snippet {
                            kind: "ocr".into(),
                            text: truncate_snippet_chars(ocr, 240),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            }
            if snippets.is_empty() && allow("voice") {
                if let Some(att) = row_atts.iter().find(|a| {
                    a.transcript_text
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty())
                }) {
                    let tr = att.transcript_text.as_deref().unwrap_or("").trim();
                    if body_is_placeholder || (body_chars < 16 && tr.chars().count() > body_chars) {
                        snippets.push(Snippet {
                            kind: "voice".into(),
                            text: truncate_snippet_chars(tr, 240),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                }
            }

            if snippets.is_empty() {
                if !trimmed_body.is_empty() && allow("body") {
                    snippets.push(Snippet {
                        kind: "body".into(),
                        text,
                        spans: vec![],
                        offset_ms: None,
                    });
                } else if let Some(att) = row_atts.iter().find(|a| {
                    allow("ocr") && a.ocr_text.as_deref().is_some_and(|s| !s.trim().is_empty())
                }) {
                    if hit_attachment.is_none() {
                        hit_attachment = Some(to_hit_att(att));
                    }
                    if let Some(ocr) = att.ocr_text.as_deref() {
                        snippets.push(Snippet {
                            kind: "ocr".into(),
                            text: truncate_snippet_chars(ocr.trim(), 240),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                } else if let Some(att) = row_atts.iter().find(|a| {
                    allow("voice")
                        && a.transcript_text
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty())
                }) {
                    if let Some(tr) = att.transcript_text.as_deref() {
                        snippets.push(Snippet {
                            kind: "voice".into(),
                            text: truncate_snippet_chars(tr.trim(), 240),
                            spans: vec![],
                            offset_ms: None,
                        });
                    }
                } else if !trimmed_body.is_empty() {
                    snippets.push(Snippet {
                        kind: "body".into(),
                        text,
                        spans: vec![],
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
                    snippets.push(Snippet {
                        kind: "body".into(),
                        text: fallback,
                        spans: vec![],
                        offset_ms: None,
                    });
                }
            }
        }

        hits.push(MessageHit {
            id,
            msg_key,
            room_id,
            sender,
            sent_ts,
            recalled: recalled != 0,
            snippets,
            attachment: hit_attachment,
            forward_title,
            semantic: false,
        });
    }

    populate_hit_blob_ref_counts(db, &mut hits);
    Ok(hits)
}

fn truncate_snippet_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

pub(crate) fn populate_hit_blob_ref_counts(db: &ArchiveDb, hits: &mut [MessageHit]) {
    let shas: Vec<String> = hits
        .iter()
        .filter_map(|h| h.attachment.as_ref()?.blob_sha256.clone())
        .collect();
    if shas.is_empty() {
        return;
    }
    if let Ok(counts) = db.blob_ref_counts_batch(&shas) {
        for h in hits {
            if let Some(att) = h.attachment.as_mut() {
                if let Some(sha) = att.blob_sha256.as_deref() {
                    if let Some(&cnt) = counts.get(sha) {
                        att.blob_ref_count = Some(cnt);
                    }
                }
            }
        }
    }
}

fn find_voice_segment_offset(
    segments_json: Option<&str>,
    query_text: &str,
    mode: SearchMode,
) -> Option<i64> {
    let raw = segments_json?;
    let segs: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    for seg in segs {
        let seg_text = seg.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if !seg_text.is_empty()
            && lexical::spans_for_mode(seg_text, query_text, mode)
                .map(|sp| !sp.is_empty())
                .unwrap_or(false)
        {
            if let Some(ms) = seg.get("start_ms").and_then(|v| v.as_i64()) {
                return Some(ms);
            }
        }
    }
    None
}

fn extract_forward_title(fwd_json: &str, fallback_text: &str) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(fwd_json) {
        if let Some(title) = val
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(title.to_string());
        }
    }
    let first_line = fallback_text.lines().next().map(str::trim).unwrap_or("");
    if !first_line.is_empty() {
        Some(first_line.to_string())
    } else {
        None
    }
}

fn verify_and_hydrate_same_image(
    db: &ArchiveDb,
    id: i64,
    query_text: &str,
) -> Result<Option<(MessageHit, String)>> {
    let atts = db.attachments_for_message(id)?;
    let mut matching_snippets = Vec::new();
    let mut hit_attachment: Option<SearchHitAttachment> = None;
    for att in atts {
        if let Some(ocr) = att.ocr_text.as_deref().filter(|s| !s.is_empty()) {
            let spans = lexical::passage_spans(ocr, query_text, true)?;
            if !spans.is_empty() {
                if hit_attachment.is_none() {
                    hit_attachment = Some(SearchHitAttachment {
                        blob_sha256: att.blob_sha256.clone(),
                        thumb_sha256: att.thumb_sha256.clone(),
                        filename: att.filename.clone(),
                        size_bytes: att.bytes,
                        mime: att.mime.clone(),
                        width: att.width,
                        height: att.height,
                        blob_ref_count: None,
                    });
                }
                matching_snippets.push(Snippet {
                    kind: "ocr".into(),
                    text: ocr.to_string(),
                    spans,
                    offset_ms: None,
                });
            }
        }
    }
    if matching_snippets.is_empty() {
        return Ok(None);
    }
    let row: Option<(String, String, String, i64, i64)> = db
        .conn()
        .query_row(
            "SELECT msg_key, room_id, sender, sent_ts, recalled FROM messages WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((msg_key, room_id, sender, sent_ts, recalled)) = row else {
        return Ok(None);
    };
    let hit = MessageHit {
        id,
        msg_key,
        room_id: room_id.clone(),
        sender,
        sent_ts,
        recalled: recalled != 0,
        snippets: matching_snippets,
        attachment: hit_attachment,
        forward_title: None,
        semantic: false,
    };
    Ok(Some((hit, room_id)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{IngestRecord, MessageInput};

    #[test]
    fn message_search_and_tagged_search_clamp_extreme_limit_without_panic() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        let records: Vec<_> = (1..=3i64)
            .map(|id| {
                IngestRecord::Message(MessageInput {
                    msg_key: format!("srv:room:{id}"),
                    source_key: None,
                    room_id: "room".into(),
                    sender: "alice".into(),
                    server_id: Some(id),
                    msg_type: 1,
                    sub_type: 0,
                    sent_ts: 1_700_000_000 + id,
                    sort_seq: id,
                    outgoing: false,
                    recalled: false,
                    text: format!("wx-data-004 probe {id}"),
                    reply_to_key: None,
                    forwarded_json: None,
                    recall_target_server_id: None,
                    raw_json: "{}".into(),
                    attachments: vec![],
                })
            })
            .collect();
        db.ingest_batch(&records)?;
        crate::search::sync_dirty(&db)?;

        // Tag all 3 messages.
        let ids: Vec<i64> = {
            let mut stmt = db.conn().prepare("SELECT id FROM messages ORDER BY id")?;
            let rows = stmt
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for id in ids {
            db.conn().execute(
                "INSERT INTO entity_tags (entity_kind, entity_id, tag) VALUES ('message', ?1, 'important')",
                [id],
            )?;
        }

        // 1. Standard Tantivy search with `limit = usize::MAX` must not OOM or panic.
        let res = search_messages(
            &db,
            &MessageSearchQuery {
                text: "probe".into(),
                limit: usize::MAX,
                skip_facets: true,
                ..Default::default()
            },
        )?;
        assert_eq!(res.total, 3);
        assert_eq!(res.hits.len(), 3);

        // 2. Tagged search with `offset = 1` and `limit = usize::MAX` must not wrap/panic on slice bounds.
        let tagged = search_messages(
            &db,
            &MessageSearchQuery {
                text: "probe".into(),
                tag: Some("important".into()),
                cursor: Some("t:1".into()),
                limit: usize::MAX,
                skip_facets: true,
                ..Default::default()
            },
        )?;
        assert_eq!(tagged.total, 3);
        assert_eq!(tagged.hits.len(), 2);
        Ok(())
    }
}
