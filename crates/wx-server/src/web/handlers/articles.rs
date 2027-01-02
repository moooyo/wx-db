//! Article search, offline article rendering, refetch queueing, and MHTML import.
use super::super::*;

const MAX_SEARCH_LIMIT: usize = 200;

#[derive(Deserialize)]
pub(in crate::web) struct ArticleSearchParams {
    q: Option<String>,
    publisher: Option<String>,
    state: Option<String>,
    tag: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    cursor: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
    count: Option<bool>,
    mode: Option<String>,
}

pub(in crate::web) async fn api_article_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ArticleSearchParams>,
) -> Response {
    let text = p.q.unwrap_or_default();
    let (mode, relevance) = if text.trim().is_empty() {
        (search::SearchMode::Exact, false)
    } else {
        super::search::resolve_search_mode_and_relevance(
            p.mode.as_deref(),
            p.relevance,
            &text,
            false,
        )
    };
    let query_vec = if text.trim().is_empty() || p.tag.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        None
    } else {
        st.embed_query_if_ready(&text, mode, relevance, false).await
    };

    run_read(st, move |st, db| {
        let tag_filter = p.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if text.trim().is_empty() {
            let lim = p.limit.unwrap_or(MAX_SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT) as i64;
            let state_filter = p
                .state
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all");
            let res = (|| -> Result<search::ArticleSearchResponse> {
                let mut conds: Vec<String> = Vec::new();
                let mut binds: Vec<rusqlite::types::Value> = Vec::new();
                let mut facet_conds: Vec<String> = Vec::new();
                let mut facet_binds: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(pub_id) = p.publisher.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(pub_id.to_string().into());
                    conds.push(format!("publisher_id = ?{}", binds.len()));
                    facet_binds.push(pub_id.to_string().into());
                    facet_conds.push(format!("publisher_id = ?{}", facet_binds.len()));
                }
                if let Some(st_f) = state_filter {
                    if st_f == "todo" {
                        let expr = "capture_state IN ('pending', 'partial', 'blocked', 'failed')".to_string();
                        conds.push(expr.clone());
                        facet_conds.push(expr);
                    } else {
                        binds.push(st_f.to_string().into());
                        conds.push(format!("capture_state = ?{}", binds.len()));
                        facet_binds.push(st_f.to_string().into());
                        facet_conds.push(format!("capture_state = ?{}", facet_binds.len()));
                    }
                }
                if let Some(ref tf) = tag_filter {
                    binds.push(tf.clone().into());
                    conds.push(format!(
                        "id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'article' AND et.tag = ?{})",
                        binds.len()
                    ));
                    facet_binds.push(tf.clone().into());
                    facet_conds.push(format!(
                        "id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'article' AND et.tag = ?{})",
                        facet_binds.len()
                    ));
                }
                if let Some(after) = p.after {
                    binds.push(after.into());
                    conds.push(format!(
                        "COALESCE(published_ts, updated_ms / 1000) >= ?{}",
                        binds.len()
                    ));
                }
                if let Some(before) = p.before {
                    binds.push(before.into());
                    conds.push(format!(
                        "COALESCE(published_ts, updated_ms / 1000) < ?{}",
                        binds.len()
                    ));
                }
                let (total, state_counts, month_facets) = if p.count == Some(false) {
                    (0, Default::default(), Default::default())
                } else {
                    let where_count = if conds.is_empty() {
                        "1=1".to_string()
                    } else {
                        conds.join(" AND ")
                    };
                    let total = db
                        .conn()
                        .query_row(
                            &format!("SELECT COUNT(*) FROM articles WHERE {where_count}"),
                            rusqlite::params_from_iter(binds.iter()),
                            |r| r.get::<_, i64>(0),
                        )?
                        .max(0) as usize;
                    let mut mfacets = std::collections::BTreeMap::new();
                    if p.cursor.is_none() {
                        let fw = if facet_conds.is_empty() {
                            "1=1".to_string()
                        } else {
                            facet_conds.join(" AND ")
                        };
                        // Cover `idx_articles_sort_ts` / `idx_articles_state_sort_ts` / `idx_articles_pub_sort_ts`
                        // without opening wide `articles` rows or building a SQLite temp B-tree.
                        let mut mstmt = db.conn().prepare(&format!(
                            "SELECT COALESCE(published_ts, updated_ms / 1000) FROM articles WHERE {fw}"
                        ))?;
                        let mut mrows = mstmt.query(rusqlite::params_from_iter(facet_binds.iter()))?;
                        let mut ym_counts: std::collections::BTreeMap<(i32, u32), usize> =
                            std::collections::BTreeMap::new();
                        while let Some(r) = mrows.next()? {
                            if let Some(ts) = r.get::<_, Option<i64>>(0)? {
                                let (y, m, _) = crate::db::civil_from_unix_secs(ts);
                                *ym_counts.entry((y, m)).or_insert(0) += 1;
                            }
                        }
                        for ((y, m), cnt) in ym_counts {
                            mfacets.insert(format!("{y:04}-{m:02}"), cnt);
                        }
                    }
                    (total, db.article_state_counts()?, mfacets)
                };

                if let Some((cur_sort, cur_id)) = p.cursor.as_deref().and_then(|c| {
                    let mut it = c.split(':');
                    Some((it.next()?.parse::<i64>().ok()?, it.next()?.parse::<i64>().ok()?))
                }) {
                    let i1 = binds.len() + 1;
                    let i2 = i1 + 1;
                    binds.push(cur_sort.into());
                    binds.push(cur_id.into());
                    conds.push(format!(
                        "COALESCE(published_ts, updated_ms / 1000) <= ?{i1} AND (COALESCE(published_ts, updated_ms / 1000) < ?{i1} OR id < ?{i2})"
                    ));
                }
                binds.push((lim + 1).into());
                let where_sql = if conds.is_empty() {
                    "1=1".to_string()
                } else {
                    conds.join(" AND ")
                };
                let sql = format!(
                    "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts,
                            capture_state, COALESCE(published_ts, updated_ms / 1000) AS sort_ts, canonical_url,
                            (SELECT blob_sha256 FROM article_assets WHERE article_id = articles.id ORDER BY url ASC LIMIT 1),
                            (SELECT last_error FROM article_fetch_state WHERE article_id = articles.id)
                     FROM articles WHERE {where_sql} ORDER BY COALESCE(published_ts, updated_ms / 1000) DESC, id DESC LIMIT ?{}",
                    binds.len()
                );
                let mut stmt = db.conn().prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
                let mut hits = Vec::new();
                let mut has_more = false;
                let mut last_pair: Option<(i64, i64)> = None;
                let cmap = st.cached_contact_display_map(db);
                while let Some(r) = rows.next()? {
                    if hits.len() >= lim as usize {
                        has_more = true;
                        break;
                    }
                    let id: i64 = r.get(0)?;
                    let publisher_id: String = r.get(2)?;
                    let raw_pub_name: Option<String> = r.get(3)?;
                    let publisher_name = raw_pub_name
                        .filter(|s| !s.trim().is_empty() && s != &publisher_id)
                        .or_else(|| {
                            let resolved = resolve_contact(&cmap, &publisher_id).0;
                            (resolved != publisher_id).then_some(resolved)
                        });
                    let capture_state: String = r.get(6)?;
                    let upd: i64 = r.get(7)?;
                    let canonical_url: String = r.get(8)?;
                    let cover_sha256: Option<String> = r.get(9)?;
                    let failure_reason = article_render::effective_failure_reason(
                        &capture_state,
                        &canonical_url,
                        r.get(10)?,
                    );
                    last_pair = Some((upd, id));
                    hits.push(search::ArticleHit {
                        id,
                        canonical_key: r.get(1)?,
                        publisher_id,
                        publisher_name,
                        title: r.get(4)?,
                        published_ts: r.get(5)?,
                        capture_state,
                        cover_sha256,
                        failure_reason,
                        snippets: vec![],
                        semantic: false,
                    });
                }
                let next_cursor = if has_more {
                    last_pair.map(|(u, i)| format!("{u}:{i}"))
                } else {
                    None
                };
                Ok(search::ArticleSearchResponse {
                    total,
                    hits,
                    next_cursor,
                    state_counts,
                    month_facets,
                    fallback: false,
                })
            })();
            return match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            };
        }

        let q = ArticleSearchQuery {
            text,
            publisher: p.publisher,
            state: p.state,
            tag: tag_filter,
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: match p.limit {
                None | Some(0) => 20,
                Some(n) => n.min(MAX_SEARCH_LIMIT),
            },
            relevance,
            mode,
            tz_offset_mins: 0,
        };
        match super::hybrid::search_articles_hybrid(
            st,
            db,
            &q,
            query_vec.as_deref().map(Vec::as_slice),
        ) {
            Ok(mut v) => {
                let cmap = st.cached_contact_display_map(db);
                for h in &mut v.hits {
                    let missing = h
                        .publisher_name
                        .as_deref()
                        .is_none_or(|s| s.trim().is_empty() || s == h.publisher_id);
                    if missing {
                        let resolved = resolve_contact(&cmap, &h.publisher_id).0;
                        if resolved != h.publisher_id {
                            h.publisher_name = Some(resolved);
                        }
                    }
                }
                Json(v).into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(in crate::web) async fn api_article_read(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<article_render::RenderedArticle> {
            let mut doc = article_render::render_offline_with_html_cache(
                db,
                id,
                |key| st.article_html_cache.get(key),
                |key, html, missing| st.article_html_cache.put(key, html, missing),
            )?;
            let missing = doc
                .publisher_name
                .as_deref()
                .is_none_or(|s| s.trim().is_empty() || s == doc.publisher_id);
            if missing {
                let cmap = st.cached_contact_display_map(db);
                let resolved = resolve_contact(&cmap, &doc.publisher_id).0;
                if resolved != doc.publisher_id {
                    doc.publisher_name = Some(resolved);
                }
            }
            Ok(doc)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

pub(in crate::web) async fn api_article_refetch(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| db.queue_article_refetch(id))
        .await;
    match res {
        Ok(queued) => {
            st.after_write(false).await;
            st.maintenance.enqueue_manual_article(id);
            Json(serde_json::json!({ "queued": queued })).into_response()
        }
        Err(e) => err_resp(e),
    }
}

pub(in crate::web) async fn api_article_import_mhtml(
    State(st): State<Arc<WebState>>,
    body: Bytes,
) -> Response {
    let paths = st.paths.clone();
    let prepared = match tokio::task::spawn_blocking(move || {
        article_import::prepare_import_bytes(&paths, &body, true, None, None, true)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return err_resp(e),
        Err(e) => return err_resp(anyhow::anyhow!("MHTML import task panicked: {e}")),
    };

    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let v = article_import::commit_prepared_import(db, prepared)?;
            st_w.mark_search_flushed();
            Ok(v)
        })
        .await;
    match res {
        Ok(v) => {
            st.after_write(true).await;
            Json(v).into_response()
        }
        Err(e) => err_resp(e),
    }
}
