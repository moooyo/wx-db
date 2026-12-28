//! Hybrid lexical + semantic vector (RRF) search execution for messages, articles, and moments.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use rusqlite::{params, OptionalExtension};

use super::super::*;
use crate::{
    embed::rrf_fuse,
    vector::{
        kind_name_to_bit, EntityKind, VectorFilter, VectorHit, VectorMultiQuery, DEFAULT_MIN_COSINE,
    },
};

const HYBRID_LEX_WEIGHT: f32 = 1.05;
const HYBRID_VEC_WEIGHT: f32 = 1.0;

/// Precomputed vector candidates across all four overview domains from a single `search_multi` pass.
pub(super) struct OverviewVectorHits {
    pub messages: Vec<VectorHit>,
    pub images: Vec<VectorHit>,
    pub moments: Vec<VectorHit>,
    pub articles: Vec<VectorHit>,
}

fn message_vector_filter(q: &MessageSearchQuery) -> VectorFilter {
    VectorFilter {
        entity_kind: Some(EntityKind::MessageWindow),
        room_ord: q.room.as_deref().map(search::stable_ord),
        sender_ord: q.sender.as_deref().map(search::stable_ord),
        after: q.after,
        before: q.before,
        kind_bit: q.kind.as_deref().and_then(kind_name_to_bit),
        has_image: q.has_image,
    }
}

fn article_vector_filter(q: &ArticleSearchQuery) -> VectorFilter {
    VectorFilter {
        entity_kind: Some(EntityKind::Article),
        room_ord: q
            .publisher
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(search::stable_ord),
        sender_ord: None,
        after: q.after,
        before: q.before,
        kind_bit: None,
        has_image: false,
    }
}

fn moment_vector_filter(q: &MomentSearchQuery) -> VectorFilter {
    VectorFilter {
        entity_kind: Some(EntityKind::Moment),
        room_ord: None,
        sender_ord: q
            .author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(search::stable_ord),
        after: q.after,
        before: q.before,
        kind_bit: None,
        has_image: false,
    }
}

/// Prefetch semantic candidates for messages, images (OCR), moments, and articles in ONE sequential
/// scan over `views/vector/` instead of four independent scans.
pub(super) fn prefetch_overview_vectors(
    st: &WebState,
    qv: &[f32],
    base_q: &MessageSearchQuery,
    img_q: Option<&MessageSearchQuery>,
    mom_q: Option<&MomentSearchQuery>,
    art_q: Option<&ArticleSearchQuery>,
) -> Option<OverviewVectorHits> {
    let msg_f = message_vector_filter(base_q);
    let img_f = img_q.map(message_vector_filter).unwrap_or_default();
    let mom_f = mom_q.map(moment_vector_filter).unwrap_or_default();
    let art_f = art_q.map(article_vector_filter).unwrap_or_default();
    // Overview displays at most 4–6 previews per domain; 32 candidates (coarse_k=640) gives >100×
    // oversampling while slashing random `vectors.i8` preads across all four domains.
    const OVERVIEW_CANDIDATE_K: usize = 32;
    let queries = [
        VectorMultiQuery {
            filter: &msg_f,
            limit: OVERVIEW_CANDIDATE_K,
            min_score: DEFAULT_MIN_COSINE,
        },
        VectorMultiQuery {
            filter: &img_f,
            limit: if img_q.is_some() { OVERVIEW_CANDIDATE_K } else { 0 },
            min_score: DEFAULT_MIN_COSINE,
        },
        VectorMultiQuery {
            filter: &mom_f,
            limit: if mom_q.is_some() { OVERVIEW_CANDIDATE_K } else { 0 },
            min_score: DEFAULT_MIN_COSINE,
        },
        VectorMultiQuery {
            filter: &art_f,
            limit: if art_q.is_some() { OVERVIEW_CANDIDATE_K } else { 0 },
            min_score: DEFAULT_MIN_COSINE,
        },
    ];
    let guard = st.vectors.read().expect("vectors read lock");
    let vr = guard.as_ref()?;
    let mut batches = vr.search_multi(qv, &queries).ok()?;
    let articles = batches.pop().unwrap_or_default();
    let moments = batches.pop().unwrap_or_default();
    let images = batches.pop().unwrap_or_default();
    let messages = batches.pop().unwrap_or_default();
    Some(OverviewVectorHits {
        messages,
        images,
        moments,
        articles,
    })
}

fn parse_hybrid_offset(cursor: Option<&str>) -> Option<usize> {
    cursor
        .map(str::trim)
        .and_then(|c| c.strip_prefix("h:"))
        .and_then(|n| n.parse::<usize>().ok())
}

/// Runs Tantivy lexical search + `views/vector/` semantic search and fuses via RRF when `query_vec`
/// is available; otherwise delegates directly to `reader.search_messages_with_maps`.
pub(super) fn search_messages_hybrid(
    st: &WebState,
    db: &ArchiveDb,
    reader: &SearchReader,
    q: &MessageSearchQuery,
    query_vec: Option<&[f32]>,
    ord_maps: Option<&search::OrdMaps>,
    on_full_fallback: Option<&mut dyn FnMut(&search::OrdMaps)>,
) -> Result<search::MessageSearchResponse> {
    search_messages_hybrid_with_vec_hits(st, db, reader, q, query_vec, None, ord_maps, on_full_fallback)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn search_messages_hybrid_with_vec_hits(
    st: &WebState,
    db: &ArchiveDb,
    reader: &SearchReader,
    q: &MessageSearchQuery,
    query_vec: Option<&[f32]>,
    precomputed_vec_hits: Option<Vec<VectorHit>>,
    ord_maps: Option<&search::OrdMaps>,
    on_full_fallback: Option<&mut dyn FnMut(&search::OrdMaps)>,
) -> Result<search::MessageSearchResponse> {
    let Some(qv) = query_vec else {
        return reader.search_messages_with_maps(db, q, ord_maps, on_full_fallback);
    };
    if q.tag.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        return reader.search_messages_with_maps(db, q, ord_maps, on_full_fallback);
    }

    // If the caller supplied a non-hybrid lexical continuation cursor, stay on the lexical path.
    let hybrid_offset = match q.cursor.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => 0usize,
        Some(c) => match parse_hybrid_offset(Some(c)) {
            Some(off) => off,
            None => return reader.search_messages_with_maps(db, q, ord_maps, on_full_fallback),
        },
    };

    let limit = if q.limit == 0 { 30 } else { q.limit };
    let candidate_k = (hybrid_offset + limit).saturating_mul(2).clamp(80, 400);

    let vec_hits = match precomputed_vec_hits {
        Some(hits) => hits,
        None => {
            let filter = message_vector_filter(q);
            let guard = st.vectors.read().expect("vectors read lock");
            match guard.as_ref() {
                Some(vr) => vr
                    .search(qv, &filter, candidate_k, DEFAULT_MIN_COSINE)
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        }
    };

    if vec_hits.is_empty() {
        return reader.search_messages_with_maps(db, q, ord_maps, on_full_fallback);
    }

    // Resolve concrete message IDs from sealed conversation windows, enforcing exact `sender`
    // membership on multi-sender windows and honoring `-exclude`. Also preserve each resolved
    // window's `[start_ts, end_ts]` bounds so short multi-turn semantic hits can render a concise
    // conversation-window excerpt without any extra index data.
    let mut vec_ids = Vec::with_capacity(vec_hits.len());
    let mut vec_windows: HashMap<i64, (i64, i64)> = HashMap::with_capacity(vec_hits.len());
    for vh in &vec_hits {
        let resolved_id = if let Some(ref sender) = q.sender {
            if vh.sender_ord == 0 {
                // Multi-sender group window: pick highest-signal message by `sender` in `[start_ts, end_ts]`.
                db.conn()
                    .query_row(
                        "SELECT id FROM messages
                         WHERE room_id = COALESCE(?1, (SELECT room_id FROM messages WHERE id = ?2))
                           AND sender = ?3
                           AND sent_ts >= ?4 AND sent_ts <= ?5
                         ORDER BY length(text) DESC, id DESC
                         LIMIT 1",
                        params![q.room.as_deref(), vh.primary_id, sender, vh.end_id, vh.ts],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
            } else {
                Some(vh.primary_id)
            }
        } else {
            Some(vh.primary_id)
        };
        if let Some(mid) = resolved_id {
            vec_ids.push(mid);
            vec_windows.entry(mid).or_insert((vh.end_id, vh.ts));
        }
    }

    if let Some(ex) = q.exclude.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        vec_ids.retain(|&mid| !message_matches_exclude(db, mid, ex));
    }

    if vec_ids.is_empty() {
        return reader.search_messages_with_maps(db, q, ord_maps, on_full_fallback);
    }

    let mut lex_q = q.clone();
    lex_q.cursor = None;
    lex_q.limit = candidate_k;
    // Fetch only lexical IDs + facets before RRF so we don't hydrate 80+ SQLite rows twice.
    let lex_res = reader.search_message_ids_with_maps(db, &lex_q, ord_maps, on_full_fallback)?;
    let lex_ids = lex_res.ids;

    let fused = rrf_fuse(&lex_ids, &vec_ids, HYBRID_LEX_WEIGHT, HYBRID_VEC_WEIGHT);
    let extra_sem = fused.iter().filter(|f| f.semantic_only).count();
    let total = lex_res.total.saturating_add(extra_sem);

    if hybrid_offset >= fused.len() {
        return Ok(search::MessageSearchResponse {
            total,
            facets: lex_res.facets,
            hits: Vec::new(),
            next_cursor: None,
            fallback: false,
        });
    }

    let end = (hybrid_offset + limit).min(fused.len());
    let page_slice = &fused[hybrid_offset..end];
    let page_ids: Vec<i64> = page_slice.iter().map(|f| f.id).collect();
    let sem_flags: HashMap<i64, bool> = page_slice
        .iter()
        .map(|f| (f.id, f.semantic_only))
        .collect();

    let mut hits = search::hydrate_message_hits_by_ids(
        db,
        &page_ids,
        &q.text,
        q.kind.as_deref(),
        q.has_image,
        q.mode,
    )?;
    for h in &mut hits {
        h.semantic = sem_flags.get(&h.id).copied().unwrap_or(false);
        if h.semantic {
            if let Some(&(start_ts, end_ts)) = vec_windows.get(&h.id) {
                enrich_short_semantic_window_snippet(db, h, start_ts, end_ts);
            }
        }
    }

    let next_cursor = (end < fused.len() && !hits.is_empty()).then(|| format!("h:{end}"));
    Ok(search::MessageSearchResponse {
        total,
        facets: lex_res.facets,
        hits,
        next_cursor,
        // Keep lexical fallback flag only if no semantic hits enriched the page.
        fallback: lex_res.fallback && extra_sem == 0,
    })
}

fn enrich_short_semantic_window_snippet(
    db: &ArchiveDb,
    hit: &mut search::MessageHit,
    start_ts: i64,
    end_ts: i64,
) {
    let Some(first) = hit.snippets.first_mut() else {
        return;
    };
    if first.kind != "body" || !first.spans.is_empty() || first.text.trim().chars().count() >= 36 {
        return;
    }
    if start_ts > end_ts {
        return;
    }
    let Ok(mut stmt) = db.conn().prepare_cached(
        "SELECT text FROM messages
         WHERE room_id = ?1 AND sent_ts >= ?2 AND sent_ts <= ?3
         ORDER BY sent_ts ASC, sort_seq ASC, id ASC
         LIMIT 8",
    ) else {
        return;
    };
    let Ok(rows) = stmt.query_map(params![&hit.room_id, start_ts, end_ts], |r| {
        r.get::<_, String>(0)
    }) else {
        return;
    };
    let mut lines: Vec<String> = Vec::new();
    for raw in rows.flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || matches!(
                trimmed,
                "[图片]" | "[语音]" | "[视频]" | "[动画表情]" | "[表情]" | "[文件]" | "[实况照片]"
            )
        {
            continue;
        }
        let single_line = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        if lines.last().is_some_and(|prev| prev == &single_line) {
            continue;
        }
        lines.push(single_line);
        if lines.len() >= 5 {
            break;
        }
    }
    if lines.len() < 2 {
        return;
    }
    let joined = lines.join(" · ");
    let mut chars = joined.chars();
    let excerpt: String = chars.by_ref().take(180).collect();
    first.text = if chars.next().is_some() {
        format!("{excerpt}…")
    } else {
        excerpt
    };
}

fn message_matches_exclude(db: &ArchiveDb, id: i64, exclude: &str) -> bool {
    let text: Option<String> = db
        .conn()
        .query_row("SELECT text FROM messages WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .ok()
        .flatten();
    if let Some(t) = text {
        if crate::lexical::spans_for_mode(&t, exclude, search::SearchMode::Exact)
            .map(|sp| !sp.is_empty())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Runs FTS5 article search + `views/vector/` semantic article search and fuses via RRF.
pub(super) fn search_articles_hybrid(
    st: &WebState,
    db: &ArchiveDb,
    q: &ArticleSearchQuery,
    query_vec: Option<&[f32]>,
) -> Result<search::ArticleSearchResponse> {
    search_articles_hybrid_with_vec_hits(st, db, q, query_vec, None)
}

pub(super) fn search_articles_hybrid_with_vec_hits(
    st: &WebState,
    db: &ArchiveDb,
    q: &ArticleSearchQuery,
    query_vec: Option<&[f32]>,
    precomputed_vec_hits: Option<Vec<VectorHit>>,
) -> Result<search::ArticleSearchResponse> {
    let Some(qv) = query_vec else {
        return search::search_articles(db, q);
    };
    if q.tag.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        return search::search_articles(db, q);
    }

    // Only `complete` articles are embedded; skip vector recall when filtering exclusively for
    // non-complete capture states (`pending`, `partial`, `blocked`, `failed`, `deleted`, `todo`).
    let state_filter = q
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    if let Some(sf) = state_filter {
        if sf != "complete" {
            return search::search_articles(db, q);
        }
    }

    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.strip_prefix("h:").unwrap_or(c).parse::<usize>().ok())
        .unwrap_or(0);
    let limit = if q.limit == 0 { 20 } else { q.limit };
    let candidate_k = (offset + limit).saturating_mul(3).clamp(60, 300);

    let vec_hits = match precomputed_vec_hits {
        Some(hits) => hits,
        None => {
            let filter = article_vector_filter(q);
            let guard = st.vectors.read().expect("vectors read lock");
            match guard.as_ref() {
                Some(vr) => vr
                    .search(qv, &filter, candidate_k, DEFAULT_MIN_COSINE)
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        }
    };
    if vec_hits.is_empty() {
        return search::search_articles(db, q);
    }

    let vec_ids: Vec<i64> = vec_hits.iter().map(|h| h.primary_id).collect();
    let mut lex_q = q.clone();
    lex_q.cursor = None;
    lex_q.limit = candidate_k;
    let lex_res = search::search_articles(db, &lex_q)?;
    let lex_ids: Vec<i64> = lex_res.hits.iter().map(|h| h.id).collect();

    let fused = rrf_fuse(&lex_ids, &vec_ids, HYBRID_LEX_WEIGHT, HYBRID_VEC_WEIGHT);
    let extra_sem = fused.iter().filter(|f| f.semantic_only).count();
    let total = lex_res.total.saturating_add(extra_sem);

    if offset >= fused.len() {
        return Ok(search::ArticleSearchResponse {
            total,
            hits: Vec::new(),
            next_cursor: None,
            state_counts: lex_res.state_counts,
            month_facets: lex_res.month_facets,
            fallback: false,
        });
    }

    let end = (offset + limit).min(fused.len());
    let page_slice = &fused[offset..end];
    let page_ids: Vec<i64> = page_slice.iter().map(|f| f.id).collect();
    let sem_flags: HashMap<i64, bool> = page_slice
        .iter()
        .map(|f| (f.id, f.semantic_only))
        .collect();

    let mut hits = search::hydrate_article_hits_by_ids(db, &page_ids, &q.text, q.mode)?;
    for h in &mut hits {
        h.semantic = sem_flags.get(&h.id).copied().unwrap_or(false);
    }

    let next_cursor = (end < fused.len() && !hits.is_empty()).then(|| format!("h:{end}"));
    Ok(search::ArticleSearchResponse {
        total,
        hits,
        next_cursor,
        state_counts: lex_res.state_counts,
        month_facets: lex_res.month_facets,
        fallback: lex_res.fallback && extra_sem == 0,
    })
}

/// Runs FTS5 Moments search + `views/vector/` semantic Moments search and fuses via RRF.
pub(super) fn search_moments_hybrid(
    st: &WebState,
    db: &ArchiveDb,
    q: &MomentSearchQuery,
    query_vec: Option<&[f32]>,
) -> Result<(search::MomentSearchResponse, HashSet<i64>)> {
    search_moments_hybrid_with_vec_hits(st, db, q, query_vec, None)
}

pub(super) fn search_moments_hybrid_with_vec_hits(
    st: &WebState,
    db: &ArchiveDb,
    q: &MomentSearchQuery,
    query_vec: Option<&[f32]>,
    precomputed_vec_hits: Option<Vec<VectorHit>>,
) -> Result<(search::MomentSearchResponse, HashSet<i64>)> {
    let Some(qv) = query_vec else {
        return Ok((search::search_moments_query(db, q)?, HashSet::new()));
    };
    if q.tag.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        return Ok((search::search_moments_query(db, q)?, HashSet::new()));
    }

    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.strip_prefix("h:").unwrap_or(c).parse::<usize>().ok())
        .unwrap_or(0);
    let limit = if q.limit == 0 { 30 } else { q.limit };
    let candidate_k = (offset + limit).saturating_mul(2).clamp(60, 300);

    let vec_hits = match precomputed_vec_hits {
        Some(hits) => hits,
        None => {
            let filter = moment_vector_filter(q);
            let guard = st.vectors.read().expect("vectors read lock");
            match guard.as_ref() {
                Some(vr) => vr
                    .search(qv, &filter, candidate_k, DEFAULT_MIN_COSINE)
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        }
    };
    if vec_hits.is_empty() {
        return Ok((search::search_moments_query(db, q)?, HashSet::new()));
    }

    let vec_ids: Vec<i64> = vec_hits.iter().map(|h| h.primary_id).collect();
    let mut lex_q = q.clone();
    lex_q.cursor = None;
    lex_q.limit = candidate_k;
    let lex_res = search::search_moments_query(db, &lex_q)?;
    let lex_ids: Vec<i64> = lex_res.hits.iter().map(|h| h.id).collect();

    let fused = rrf_fuse(&lex_ids, &vec_ids, HYBRID_LEX_WEIGHT, HYBRID_VEC_WEIGHT);
    let extra_sem = fused.iter().filter(|f| f.semantic_only).count();
    let total = lex_res.total.saturating_add(extra_sem);

    if offset >= fused.len() {
        return Ok((
            search::MomentSearchResponse {
                total,
                hits: Vec::new(),
                next_cursor: None,
                month_facets: lex_res.month_facets,
                fallback: false,
            },
            HashSet::new(),
        ));
    }

    let end = (offset + limit).min(fused.len());
    let page_slice = &fused[offset..end];
    let page_ids: Vec<i64> = page_slice.iter().map(|f| f.id).collect();
    let sem_ids: HashSet<i64> = page_slice
        .iter()
        .filter(|f| f.semantic_only)
        .map(|f| f.id)
        .collect();

    let hits = search::hydrate_moments_by_ids(db, &page_ids)?;
    let next_cursor = (end < fused.len() && !hits.is_empty()).then(|| format!("h:{end}"));
    Ok((
        search::MomentSearchResponse {
            total,
            hits,
            next_cursor,
            month_facets: lex_res.month_facets,
            fallback: lex_res.fallback && extra_sem == 0,
        },
        sem_ids,
    ))
}
