//! Moments feed, moments search, notifications, and contact hydration.
use super::super::*;

#[derive(Serialize)]
pub(super) struct WebMomentRow {
    #[serde(flatten)]
    moment: MomentRow,
    like_names: Vec<String>,
    comments_resolved: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) semantic: bool,
}

#[derive(Deserialize)]
pub(in crate::web) struct MomentNotifParams {
    cursor: Option<String>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_moment_notifications(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentNotifParams>,
) -> Response {
    run_read(st, move |_st, db| {
        match db.list_moment_notifications_paged(p.cursor.as_deref(), p.limit.unwrap_or(50)) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(super) fn enrich_moment(
    moment: MomentRow,
    cmap: &HashMap<String, (String, Option<String>)>,
) -> WebMomentRow {
    let raw_likes: Vec<serde_json::Value> = moment
        .likes_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let like_names = raw_likes
        .iter()
        .filter_map(|v| {
            if let Some(u) = v.as_str() {
                return Some(resolve_contact(cmap, u).0);
            }
            let user = v.get("username").and_then(|x| x.as_str()).unwrap_or("");
            let nick = v.get("nickname").and_then(|x| x.as_str()).unwrap_or("");
            if !user.is_empty() {
                let resolved = resolve_contact(cmap, user).0;
                if resolved != user {
                    return Some(resolved);
                }
            }
            if !nick.is_empty() {
                Some(nick.to_string())
            } else if !user.is_empty() {
                Some(user.to_string())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let raw_comments: Vec<serde_json::Value> = moment
        .comments_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let comments_resolved = raw_comments
        .into_iter()
        .map(|c| {
            let user = c
                .get("username")
                .or_else(|| c.get("user"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let fallback_nick = c.get("nickname").and_then(|v| v.as_str()).unwrap_or("");
            let (mut name, avatar) = resolve_contact(cmap, user);
            if name == user && !fallback_nick.is_empty() {
                name = fallback_nick.to_string();
            }
            let reply_to = c
                .get("reply_to")
                .or_else(|| c.get("ref_username"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let reply_to_name = if reply_to.is_empty() {
                None
            } else {
                Some(resolve_contact(cmap, reply_to).0)
            };
            serde_json::json!({
                "user": user,
                "name": name,
                "avatar": avatar,
                "content": c.get("content").and_then(|v| v.as_str()).unwrap_or(""),
                "reply_to_name": reply_to_name,
                "ts": c.get("ts").and_then(|v| v.as_i64()).unwrap_or(0),
            })
        })
        .collect();
    WebMomentRow {
        moment,
        like_names,
        comments_resolved,
        semantic: false,
    }
}

fn resolve_moment_author(
    st: &WebState,
    db: &ArchiveDb,
    raw: Option<&str>,
) -> Option<String> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if trimmed == "self" || trimmed == "me" {
        return Some(
            st.cached_self_wxid(db)
                .unwrap_or_else(|| db.meta().account.clone()),
        );
    }
    Some(trimmed.to_string())
}

#[derive(Deserialize)]
pub(in crate::web) struct MomentParams {
    author: Option<String>,
    before_ts: Option<i64>,
    before_id: Option<i64>,
    after_ts: Option<i64>,
    after_id: Option<i64>,
    around: Option<i64>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_moments(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentParams>,
) -> Response {
    run_read(st, move |st, db| {
        let lim = p.limit.unwrap_or(40).clamp(1, 200);
        let author = resolve_moment_author(st, db, p.author.as_deref());
        let res = (|| -> Result<Vec<WebMomentRow>> {
            let rows = if let Some(around_id) = p.around {
                let half = (lim / 2).max(1);
                db.moment_context_filtered(author.as_deref(), around_id, half, half)?
            } else if let (Some(ts), Some(id)) = (p.after_ts, p.after_id) {
                db.list_moments_after_filtered(author.as_deref(), (ts, id), lim)?
            } else {
                db.list_moments_before_filtered(author.as_deref(), p.before_ts, p.before_id, lim)?
            };
            let cmap = st.cached_contact_display_map(db);
            Ok(rows
                .into_iter()
                .map(|m| enrich_moment(m, &cmap))
                .collect::<Vec<_>>())
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(in crate::web) struct MomentStatsParams {
    author: Option<String>,
    tz: Option<i32>,
}

pub(in crate::web) async fn api_moments_stats(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentStatsParams>,
) -> Response {
    run_read(st, move |st, db| {
        let self_wxid = st.cached_self_wxid(db);
        let author = resolve_moment_author(st, db, p.author.as_deref());
        match db.moments_stats(author.as_deref(), self_wxid.as_deref(), p.tz.unwrap_or(0)) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(in crate::web) struct MomentSearchParams {
    q: Option<String>,
    author: Option<String>,
    tag: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    cursor: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
    mode: Option<String>,
}

pub(in crate::web) async fn api_moments_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentSearchParams>,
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
        let author = resolve_moment_author(st, db, p.author.as_deref());
        let tag_filter = p.tag.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        if text.trim().is_empty() {
            // Filter-only moments browse when q is empty.
            let lim = p.limit.unwrap_or(30).clamp(1, 200) as i64;
            let res = (|| -> Result<serde_json::Value> {
                let total: usize = db
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM moments m
                         WHERE (?1 IS NULL OR m.author = ?1)
                           AND (?2 IS NULL OR m.posted_ts >= ?2)
                           AND (?3 IS NULL OR m.posted_ts < ?3)
                           AND (?4 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?4))",
                        rusqlite::params![author.as_deref(), p.after, p.before, tag_filter.as_deref()],
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as usize;
                let mut month_facets: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
                if p.cursor.is_none() {
                    let mut mstmt = db.conn().prepare(
                        "SELECT strftime('%Y-%m', m.posted_ts, 'unixepoch') AS ym, COUNT(*)
                         FROM moments m
                         WHERE (?1 IS NULL OR m.author = ?1)
                           AND (?2 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?2))
                         GROUP BY ym",
                    )?;
                    let mut mrows = mstmt.query(rusqlite::params![author.as_deref(), tag_filter.as_deref()])?;
                    while let Some(r) = mrows.next()? {
                        if let Some(ym) = r.get::<_, Option<String>>(0)? {
                            month_facets.insert(ym, r.get::<_, i64>(1)?.max(0) as usize);
                        }
                    }
                }
                let (cur_ts, cur_id) = match p.cursor.as_deref() {
                    Some(c) => {
                        if let Some((ts_s, id_s)) = c.split_once(':') {
                            match (ts_s.parse::<i64>().ok(), id_s.parse::<i64>().ok()) {
                                (Some(ts), Some(id)) => (Some(ts), Some(id)),
                                _ => (None, None),
                            }
                        } else {
                            (c.parse::<i64>().ok(), None)
                        }
                    }
                    None => (None, None),
                };
                let (mut raw_hits, has_more) = {
                    let mut stmt = db.conn().prepare(
                        "SELECT m.id, m.tid, m.author,
                                COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                                c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                                m.media_json, m.likes_json, m.comments_json, m.note,
                                (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                                 WHERE entity_kind = 'moment' AND entity_id = m.id)
                         FROM moments m
                         LEFT JOIN contacts c ON c.handle = m.author
                         WHERE (?1 IS NULL OR m.author = ?1)
                           AND (?2 IS NULL OR m.posted_ts >= ?2)
                           AND (?3 IS NULL OR m.posted_ts < ?3)
                           AND (?4 IS NULL OR m.posted_ts < ?4 OR (?5 IS NOT NULL AND m.posted_ts = ?4 AND m.id < ?5))
                           AND (?7 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?7))
                         ORDER BY m.posted_ts DESC, m.id DESC
                         LIMIT ?6",
                    )?;
                    let mut rows = stmt.query(rusqlite::params![
                        author.as_deref(),
                        p.after,
                        p.before,
                        cur_ts,
                        cur_id,
                        lim + 1,
                        tag_filter.as_deref()
                    ])?;
                    let mut raw_hits = Vec::new();
                    let mut has_more = false;
                    while let Some(r) = rows.next()? {
                        if raw_hits.len() >= lim as usize {
                            has_more = true;
                            break;
                        }
                        raw_hits.push(MomentRow {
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
                    (raw_hits, has_more)
                };
                db.hydrate_moment_articles(&mut raw_hits)?;
                let cmap = st.cached_contact_display_map(db);
                let hits: Vec<WebMomentRow> = raw_hits
                    .into_iter()
                    .map(|m| enrich_moment(m, &cmap))
                    .collect();
                let next_cursor = if has_more {
                    hits.last()
                        .map(|h| format!("{}:{}", h.moment.posted_ts, h.moment.id))
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "total": total,
                    "hits": hits,
                    "month_facets": month_facets,
                    "next_cursor": next_cursor,
                }))
            })();
            return match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            };
        }

        let mq = MomentSearchQuery {
            text,
            author,
            tag: tag_filter,
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: p.limit.unwrap_or(30).clamp(1, 200),
            relevance,
            mode,
            tz_offset_mins: 0,
        };
        match super::hybrid::search_moments_hybrid(
            st,
            db,
            &mq,
            query_vec.as_deref().map(Vec::as_slice),
        ) {
            Ok((v, sem_ids)) => {
                let cmap = st.cached_contact_display_map(db);
                let hits: Vec<WebMomentRow> = v
                    .hits
                    .into_iter()
                    .map(|m| {
                        let is_sem = sem_ids.contains(&m.id);
                        let mut row = enrich_moment(m, &cmap);
                        row.semantic = is_sem;
                        row
                    })
                    .collect();
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "month_facets": v.month_facets,
                    "next_cursor": v.next_cursor,
                    "mode": mode.as_str(),
                    "fallback": v.fallback,
                }))
                .into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}
