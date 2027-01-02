//! Transactional SQLite FTS5 search helpers for official-account articles and Moments.
use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use rusqlite::params;

use super::messages::MAX_SEARCH_LIMIT;
use super::{
    can_try_smart_fallback, ArticleHit, ArticleSearchQuery, ArticleSearchResponse,
    MomentSearchQuery, MomentSearchResponse, SearchMode, Snippet, SQL_IN_CHUNK_SIZE,
};
use crate::{db::ArchiveDb, lexical};

/// One-shot read-only article search via transactional SQLite FTS5 (`articles_fts`).
pub fn search_articles(db: &ArchiveDb, q: &ArticleSearchQuery) -> Result<ArticleSearchResponse> {
    execute_article_search_fts(db, q)
}

/// One-shot read-only moments search via transactional SQLite FTS5 (`moments_fts`).
pub fn search_moments_query(db: &ArchiveDb, q: &MomentSearchQuery) -> Result<MomentSearchResponse> {
    execute_moment_search_fts(db, q)
}

fn query_article_count_expr(
    db: &ArchiveDb,
    match_expr: &str,
    pub_filter: Option<&str>,
    tag_filter: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
) -> Result<usize> {
    let cnt: i64 = db.conn().query_row(
        "SELECT COUNT(*)
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
           AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)
           AND (?5 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'article' AND et.entity_id = a.id AND et.tag = ?5))",
        params![match_expr, pub_filter, after, before, tag_filter],
        |r| r.get(0),
    )?;
    Ok(cnt.max(0) as usize)
}

/// Count-only SQLite FTS5 query for articles matching `q`.
pub fn count_articles_fts(db: &ArchiveDb, q: &ArticleSearchQuery) -> Result<usize> {
    let Some(match_expr) = lexical::fts5_compile_match_expr_with_mode(
        &q.text,
        None,
        &["body_pair"],
        &["body_unit"],
        q.mode,
        false,
    )?
    else {
        return Ok(0);
    };
    let pub_filter = q
        .publisher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag_filter = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cnt = query_article_count_expr(db, &match_expr, pub_filter, tag_filter, q.after, q.before)?;
    if cnt == 0 && can_try_smart_fallback(q.mode, &q.text) {
        if let Some(fb_expr) = lexical::fts5_compile_match_expr_with_mode(
            &q.text,
            None,
            &["body_pair"],
            &["body_unit"],
            q.mode,
            true,
        )? {
            return query_article_count_expr(
                db, &fb_expr, pub_filter, tag_filter, q.after, q.before,
            );
        }
    }
    Ok(cnt)
}

fn query_moment_count_expr(
    db: &ArchiveDb,
    match_expr: &str,
    author_filter: Option<&str>,
    tag_filter: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
) -> Result<usize> {
    let cnt: i64 = db.conn().query_row(
        "SELECT COUNT(*)
         FROM moments_fts f
         JOIN moments m ON m.id = f.rowid
         WHERE moments_fts MATCH ?1
           AND (?2 IS NULL OR m.author = ?2)
           AND (?3 IS NULL OR m.posted_ts >= ?3)
           AND (?4 IS NULL OR m.posted_ts < ?4)
           AND (?5 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?5))",
        params![match_expr, author_filter, after, before, tag_filter],
        |r| r.get(0),
    )?;
    Ok(cnt.max(0) as usize)
}

/// Count-only SQLite FTS5 query for moments matching `q`.
pub fn count_moments_fts(db: &ArchiveDb, q: &MomentSearchQuery) -> Result<usize> {
    let Some(match_expr) = lexical::fts5_compile_match_expr_with_mode(
        &q.text,
        None,
        &["body_pair", "comment_pair"],
        &["body_unit", "comment_unit"],
        q.mode,
        false,
    )?
    else {
        return Ok(0);
    };
    let author_filter = q
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag_filter = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let cnt =
        query_moment_count_expr(db, &match_expr, author_filter, tag_filter, q.after, q.before)?;
    if cnt == 0 && can_try_smart_fallback(q.mode, &q.text) {
        if let Some(fb_expr) = lexical::fts5_compile_match_expr_with_mode(
            &q.text,
            None,
            &["body_pair", "comment_pair"],
            &["body_unit", "comment_unit"],
            q.mode,
            true,
        )? {
            return query_moment_count_expr(
                db,
                &fb_expr,
                author_filter,
                tag_filter,
                q.after,
                q.before,
            );
        }
    }
    Ok(cnt)
}

fn query_article_state_counts(
    db: &ArchiveDb,
    match_expr: &str,
    pub_filter: Option<&str>,
    tag_filter: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
) -> Result<(BTreeMap<String, usize>, usize)> {
    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unfiltered_total = 0usize;
    let mut st = db.conn().prepare(
        "SELECT a.capture_state, COUNT(*)
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
           AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)
           AND (?5 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'article' AND et.entity_id = a.id AND et.tag = ?5))
         GROUP BY a.capture_state",
    )?;
    let mut rows = st.query(params![match_expr, pub_filter, after, before, tag_filter])?;
    while let Some(r) = rows.next()? {
        let cs: String = r.get(0)?;
        let c = r.get::<_, i64>(1)?.max(0) as usize;
        unfiltered_total += c;
        state_counts.insert(cs, c);
    }
    Ok((state_counts, unfiltered_total))
}

fn query_article_month_facets(
    db: &ArchiveDb,
    match_expr: &str,
    pub_filter: Option<&str>,
    tag_filter: Option<&str>,
    state_filter: Option<&str>,
    tz_offset_mins: i32,
) -> Result<BTreeMap<String, usize>> {
    let tz_secs = i64::from(tz_offset_mins.clamp(-840, 840)) * 60;
    let mut binds: Vec<rusqlite::types::Value> = vec![
        match_expr.to_string().into(),
        pub_filter.map(str::to_string).into(),
        tag_filter.map(str::to_string).into(),
        tz_secs.into(),
    ];
    let state_clause = match state_filter {
        None => "",
        Some("todo") => " AND a.capture_state IN ('pending', 'partial', 'blocked', 'failed')",
        Some(s) => {
            binds.push(s.to_string().into());
            " AND a.capture_state = ?5"
        }
    };
    let sql = format!(
        "SELECT strftime('%Y-%m', COALESCE(a.published_ts, a.updated_ms / 1000) + ?4, 'unixepoch') AS ym, COUNT(*)
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'article' AND et.entity_id = a.id AND et.tag = ?3))
           {state_clause}
         GROUP BY ym"
    );
    let mut st = db.conn().prepare(&sql)?;
    let mut rows = st.query(rusqlite::params_from_iter(binds.iter()))?;
    let mut out = BTreeMap::new();
    while let Some(r) = rows.next()? {
        if let Some(ym) = r.get::<_, Option<String>>(0)? {
            out.insert(ym, r.get::<_, i64>(1)?.max(0) as usize);
        }
    }
    Ok(out)
}

fn query_moment_month_facets(
    db: &ArchiveDb,
    match_expr: &str,
    author_filter: Option<&str>,
    tag_filter: Option<&str>,
    tz_offset_mins: i32,
) -> Result<BTreeMap<String, usize>> {
    let tz_secs = i64::from(tz_offset_mins.clamp(-840, 840)) * 60;
    let mut st = db.conn().prepare(
        "SELECT strftime('%Y-%m', m.posted_ts + ?4, 'unixepoch') AS ym, COUNT(*)
         FROM moments_fts f
         JOIN moments m ON m.id = f.rowid
         WHERE moments_fts MATCH ?1
           AND (?2 IS NULL OR m.author = ?2)
           AND (?3 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?3))
         GROUP BY ym",
    )?;
    let mut rows = st.query(params![match_expr, author_filter, tag_filter, tz_secs])?;
    let mut out = BTreeMap::new();
    while let Some(r) = rows.next()? {
        if let Some(ym) = r.get::<_, Option<String>>(0)? {
            out.insert(ym, r.get::<_, i64>(1)?.max(0) as usize);
        }
    }
    Ok(out)
}

pub(super) fn execute_article_search_fts(
    db: &ArchiveDb,
    q: &ArticleSearchQuery,
) -> Result<ArticleSearchResponse> {
    let limit = if q.limit == 0 {
        20
    } else {
        q.limit.min(MAX_SEARCH_LIMIT)
    };
    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let pub_filter = q
        .publisher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let state_filter = q
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");
    let tag_filter = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let Some(mut match_expr) = lexical::fts5_compile_match_expr_with_mode(
        &q.text,
        None,
        &["body_pair"],
        &["body_unit"],
        q.mode,
        false,
    )?
    else {
        return Ok(ArticleSearchResponse {
            total: 0,
            hits: Vec::new(),
            next_cursor: None,
            state_counts: BTreeMap::new(),
            month_facets: BTreeMap::new(),
            fallback: false,
        });
    };

    // 1. Exact state counts across ALL matching articles (no 2,000-row cap!).
    let (mut state_counts, mut unfiltered_total) = query_article_state_counts(
        db,
        &match_expr,
        pub_filter,
        tag_filter,
        q.after,
        q.before,
    )?;
    let mut used_fallback = false;
    if unfiltered_total == 0 && can_try_smart_fallback(q.mode, &q.text) {
        if let Some(fb_expr) = lexical::fts5_compile_match_expr_with_mode(
            &q.text,
            None,
            &["body_pair"],
            &["body_unit"],
            q.mode,
            true,
        )? {
            let (fb_counts, fb_total) = query_article_state_counts(
                db, &fb_expr, pub_filter, tag_filter, q.after, q.before,
            )?;
            if fb_total > 0 {
                match_expr = fb_expr;
                state_counts = fb_counts;
                unfiltered_total = fb_total;
                used_fallback = true;
            }
        }
    }

    let month_facets = if offset == 0 {
        query_article_month_facets(
            db,
            &match_expr,
            pub_filter,
            tag_filter,
            state_filter,
            q.tz_offset_mins,
        )
        .unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    let total = match state_filter {
        None => unfiltered_total,
        Some("todo") => ["pending", "partial", "blocked", "failed"]
            .iter()
            .filter_map(|k| state_counts.get(*k))
            .sum(),
        Some(st_name) => state_counts.get(st_name).copied().unwrap_or(0),
    };
    if total == 0 || offset >= total {
        return Ok(ArticleSearchResponse {
            total,
            hits: Vec::new(),
            next_cursor: None,
            state_counts,
            month_facets,
            fallback: used_fallback,
        });
    }

    let state_clause = match state_filter {
        None => "",
        Some("todo") => " AND a.capture_state IN ('pending', 'partial', 'blocked', 'failed')",
        Some(_) => " AND a.capture_state = ?5",
    };
    let order_clause = if q.relevance {
        "ORDER BY bm25(articles_fts) ASC, COALESCE(a.published_ts, a.updated_ms / 1000) DESC, a.id DESC"
    } else {
        "ORDER BY COALESCE(a.published_ts, a.updated_ms / 1000) DESC, a.id DESC"
    };

    let sql = format!(
        "SELECT a.id
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
           AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)
           AND (?8 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'article' AND et.entity_id = a.id AND et.tag = ?8))
           {state_clause}
         {order_clause}
         LIMIT ?6 OFFSET ?7"
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let hit_ids: Vec<i64> = stmt
        .query_map(
            params![
                match_expr,
                pub_filter,
                q.after,
                q.before,
                state_filter,
                limit as i64,
                offset as i64,
                tag_filter
            ],
            |r| r.get(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let hits = hydrate_article_hits_batch(db, &hit_ids, &q.text, q.mode)?;
    let next_offset = offset.saturating_add(hits.len());
    let next_cursor = (next_offset < total && !hits.is_empty()).then(|| next_offset.to_string());

    Ok(ArticleSearchResponse {
        total,
        hits,
        next_cursor,
        state_counts,
        month_facets,
        fallback: used_fallback,
    })
}

struct ArtHydrateRow {
    canonical_key: String,
    publisher_id: String,
    publisher_name: Option<String>,
    title: Option<String>,
    published_ts: Option<i64>,
    capture_state: String,
    cover_sha256: Option<String>,
    failure_reason: Option<String>,
    body: String,
}

/// Batch-hydrates article hits for an ordered slice of article IDs (used by FTS5 and RRF fusion).
pub fn hydrate_article_hits_by_ids(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
    mode: SearchMode,
) -> Result<Vec<ArticleHit>> {
    hydrate_article_hits_batch(db, ids, query_text, mode)
}

fn hydrate_article_hits_batch(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
    mode: SearchMode,
) -> Result<Vec<ArticleHit>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows_by_id: HashMap<i64, ArtHydrateRow> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts,
                    capture_state,
                    (SELECT blob_sha256 FROM article_assets WHERE article_id = articles.id ORDER BY url ASC LIMIT 1),
                    (SELECT last_error FROM article_fetch_state WHERE article_id = articles.id),
                    body_text
             FROM articles WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            rows_by_id.insert(
                id,
                ArtHydrateRow {
                    canonical_key: r.get(1)?,
                    publisher_id: r.get(2)?,
                    publisher_name: r.get(3)?,
                    title: r.get(4)?,
                    published_ts: r.get(5)?,
                    capture_state: r.get(6)?,
                    cover_sha256: r.get(7)?,
                    failure_reason: r.get(8)?,
                    body: r.get(9)?,
                },
            );
        }
    }

    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let Some(ArtHydrateRow {
            canonical_key,
            publisher_id,
            publisher_name,
            title,
            published_ts,
            capture_state,
            cover_sha256,
            failure_reason,
            body,
        }) = rows_by_id.remove(&id)
        else {
            continue;
        };

        let mut snippets = Vec::new();
        if let Some(t) = &title {
            let spans = lexical::spans_for_mode(t, query_text, mode).unwrap_or_default();
            if !spans.is_empty() {
                snippets.push(Snippet {
                    kind: "title".into(),
                    text: t.clone(),
                    spans,
                    offset_ms: None,
                });
            }
        }
        if !body.is_empty() {
            let spans = lexical::spans_for_mode(&body, query_text, mode).unwrap_or_default();
            if !spans.is_empty() {
                // Return bounded excerpt around first match.
                let (s0, e0) = spans[0];
                let start = floor_char_boundary(&body, s0.saturating_sub(80));
                let end = ceil_char_boundary(&body, (e0 + 160).min(body.len()));
                let slice = body[start..end].to_string();
                let adj_spans: Vec<(usize, usize)> = spans
                    .into_iter()
                    .filter(|&(a, b)| a >= start && b <= end)
                    .map(|(a, b)| (a - start, b - start))
                    .collect();
                snippets.push(Snippet {
                    kind: "body".into(),
                    text: slice,
                    spans: adj_spans,
                    offset_ms: None,
                });
            }
        }
        if snippets.is_empty() && !body.trim().is_empty() {
            let trimmed = body.trim();
            let end = ceil_char_boundary(trimmed, trimmed.len().min(240));
            snippets.push(Snippet {
                kind: "body".into(),
                text: trimmed[..end].to_string(),
                spans: vec![],
                offset_ms: None,
            });
        }
        out.push(ArticleHit {
            id,
            canonical_key,
            publisher_id,
            publisher_name,
            title,
            published_ts,
            capture_state,
            cover_sha256,
            failure_reason,
            snippets,
            semantic: false,
        });
    }
    Ok(out)
}

/// Batch-hydrates Moment rows in the exact order of `ids` (used by hybrid RRF semantic fusion).
pub fn hydrate_moments_by_ids(
    db: &ArchiveDb,
    ids: &[i64],
) -> Result<Vec<crate::db::MomentRow>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id: HashMap<i64, crate::db::MomentRow> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note,
                    (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                     WHERE entity_kind = 'moment' AND entity_id = m.id)
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             WHERE m.id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let row = crate::db::MomentRow {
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
            };
            by_id.insert(row.id, row);
        }
    }
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if let Some(row) = by_id.remove(&id) {
            out.push(row);
        }
    }
    db.hydrate_moment_articles(&mut out)?;
    Ok(out)
}

pub(super) fn execute_moment_search_fts(
    db: &ArchiveDb,
    q: &MomentSearchQuery,
) -> Result<MomentSearchResponse> {
    let limit = if q.limit == 0 {
        30
    } else {
        q.limit.min(MAX_SEARCH_LIMIT)
    };
    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let author_filter = q
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag_filter = q.tag.as_deref().map(str::trim).filter(|s| !s.is_empty());

    let Some(mut match_expr) = lexical::fts5_compile_match_expr_with_mode(
        &q.text,
        None,
        &["body_pair", "comment_pair"],
        &["body_unit", "comment_unit"],
        q.mode,
        false,
    )?
    else {
        return Ok(MomentSearchResponse {
            total: 0,
            hits: Vec::new(),
            next_cursor: None,
            month_facets: BTreeMap::new(),
            fallback: false,
        });
    };

    let mut total =
        query_moment_count_expr(db, &match_expr, author_filter, tag_filter, q.after, q.before)?;
    let mut used_fallback = false;
    if total == 0 && can_try_smart_fallback(q.mode, &q.text) {
        if let Some(fb_expr) = lexical::fts5_compile_match_expr_with_mode(
            &q.text,
            None,
            &["body_pair", "comment_pair"],
            &["body_unit", "comment_unit"],
            q.mode,
            true,
        )? {
            let fb_total = query_moment_count_expr(
                db,
                &fb_expr,
                author_filter,
                tag_filter,
                q.after,
                q.before,
            )?;
            if fb_total > 0 {
                match_expr = fb_expr;
                total = fb_total;
                used_fallback = true;
            }
        }
    }

    let month_facets = if offset == 0 {
        query_moment_month_facets(
            db,
            &match_expr,
            author_filter,
            tag_filter,
            q.tz_offset_mins,
        )
        .unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    if total == 0 || offset >= total {
        return Ok(MomentSearchResponse {
            total,
            hits: Vec::new(),
            next_cursor: None,
            month_facets,
            fallback: used_fallback,
        });
    }

    let order_clause = if q.relevance {
        "ORDER BY bm25(moments_fts) ASC, m.posted_ts DESC, m.id DESC"
    } else {
        "ORDER BY m.posted_ts DESC, m.id DESC"
    };
    let sql = format!(
        "SELECT m.id, m.tid, m.author,
                COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                m.media_json, m.likes_json, m.comments_json, m.note,
                (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                 WHERE entity_kind = 'moment' AND entity_id = m.id)
         FROM moments_fts f
         JOIN moments m ON m.id = f.rowid
         LEFT JOIN contacts c ON c.handle = m.author
         WHERE moments_fts MATCH ?1
           AND (?2 IS NULL OR m.author = ?2)
           AND (?3 IS NULL OR m.posted_ts >= ?3)
           AND (?4 IS NULL OR m.posted_ts < ?4)
           AND (?7 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?7))
         {order_clause}
         LIMIT ?5 OFFSET ?6"
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let mut hits: Vec<crate::db::MomentRow> = stmt
        .query_map(
            params![
                match_expr,
                author_filter,
                q.after,
                q.before,
                limit as i64,
                offset as i64,
                tag_filter
            ],
            |r| {
                Ok(crate::db::MomentRow {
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
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    db.hydrate_moment_articles(&mut hits)?;
    let next_offset = offset.saturating_add(hits.len());
    let next_cursor = (next_offset < total && !hits.is_empty()).then(|| next_offset.to_string());

    Ok(MomentSearchResponse {
        total,
        hits,
        next_cursor,
        month_facets,
        fallback: used_fallback,
    })
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_search_clamps_extreme_limit_preventing_negative_sqlite_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = ArchiveDb::init(dir.path(), "owner")?;

        // Insert 205 articles and 205 moments so an unclamped `usize::MAX` (casting to -1 in SQLite)
        // would return all 205 rows instead of capping at `MAX_SEARCH_LIMIT` (200).
        let tx = db.conn().unchecked_transaction()?;
        for i in 1..=205i64 {
            tx.execute(
                "INSERT INTO articles (canonical_key, canonical_url, publisher_id, title, body_text, published_ts, capture_state, updated_ms)
                 VALUES (?1, ?2, 'pub1', ?3, ?4, ?5, 'complete', ?6)",
                params![
                    format!("art-{i}"),
                    format!("https://mp.weixin.qq.com/s/art-{i}"),
                    format!("Article {i}"),
                    format!("ftsclampprobe article body {i}"),
                    1_700_000_000 + i,
                    (1_700_000_000 + i) * 1000
                ],
            )?;
            let art_id = tx.last_insert_rowid();
            let body = format!("Article {i}\nftsclampprobe article body {i}");
            let (pair, unit) = crate::lexical::fts5_encode_passage(&body);
            tx.execute(
                "INSERT INTO articles_fts(rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
                params![art_id, pair, unit],
            )?;

            tx.execute(
                "INSERT INTO moments (tid, author, posted_ts, text, raw_xml, updated_ms)
                 VALUES (?1, 'alice', ?2, ?3, '<TimelineObject/>', ?4)",
                params![
                    format!("mom-{i}"),
                    1_700_000_000 + i,
                    format!("ftsclampprobe moment body {i}"),
                    (1_700_000_000 + i) * 1000
                ],
            )?;
            let mom_id = tx.last_insert_rowid();
            let mtext = format!("ftsclampprobe moment body {i}");
            let (mpair, munit) = crate::lexical::fts5_encode_passage(&mtext);
            tx.execute(
                "INSERT INTO moments_fts(rowid, body_pair, body_unit, comment_pair, comment_unit) VALUES (?1, ?2, ?3, '', '')",
                params![mom_id, mpair, munit],
            )?;
        }
        tx.commit()?;

        let art_res = execute_article_search_fts(
            &db,
            &ArticleSearchQuery {
                text: "ftsclampprobe".into(),
                limit: usize::MAX,
                ..Default::default()
            },
        )?;
        assert_eq!(art_res.total, 205);
        assert_eq!(art_res.hits.len(), MAX_SEARCH_LIMIT);

        let mom_res = execute_moment_search_fts(
            &db,
            &MomentSearchQuery {
                text: "ftsclampprobe".into(),
                limit: usize::MAX,
                ..Default::default()
            },
        )?;
        assert_eq!(mom_res.total, 205);
        assert_eq!(mom_res.hits.len(), MAX_SEARCH_LIMIT);
        Ok(())
    }
}
