use super::*;

// ============================================================================
// Status (B-7 honest metrics)
// ============================================================================

pub(super) async fn api_status(State(st): State<Arc<WebState>>) -> Response {
    let cached_snapshot = {
        let guard = st.status_cache.read().expect("status_cache read");
        guard
            .as_ref()
            .map(|(ts, stale, v)| (*ts, *stale, v.clone()))
    };

    let summary_res = if let Some((ts, stale, cached)) = cached_snapshot {
        if stale || ts.elapsed() >= STATUS_CACHE_TTL {
            st.spawn_status_refresh();
        }
        Ok(cached)
    } else {
        match st.read_db().await {
            Ok(db) => {
                let st_bg = Arc::clone(&st);
                match tokio::task::spawn_blocking(move || {
                    st_bg.refresh_search();
                    db.status_summary()
                })
                .await
                {
                    Ok(Ok(v)) => {
                        *st.status_cache.write().expect("status_cache write") =
                            Some((Instant::now(), false, v.clone()));
                        Ok(v)
                    }
                    Ok(Err(e)) => Err(e),
                    Err(e) => Err(anyhow::anyhow!("status task failed: {e}")),
                }
            }
            Err(e) => Err(e),
        }
    };

    match summary_res {
        Ok(v) => {
            let search_available = st.search.read().expect("search read lock").is_some();
            let index_state = if !search_available {
                "unavailable"
            } else if v.index_dirty > 0 {
                "dirty"
            } else {
                "ready"
            };
            Json(serde_json::json!({
                "archive_uid": v.archive_uid,
                "account": v.account,
                "messages": v.messages,
                "contacts": v.contacts,
                "blobs_present": v.blobs_present,
                "blobs_missing": v.blobs_missing,
                "blobs_purged": v.blobs_purged,
                "articles_total": v.articles_total,
                "articles_pending": v.articles_pending,
                "moments": v.moments,
                "emoticons": v.emoticons,
                "statements": v.statements,
                "index_dirty": v.index_dirty,
                "last_message_ts": v.last_message_ts,
                "last_ingest_ms": v.last_ingest_ms,
                "last_verify_ms": v.last_verify_ms,
                "last_backup_ms": v.last_backup_ms,
                "corrupt_blobs": v.corrupt_blobs,
                "index": {
                    "state": index_state,
                    "dirty_count": v.index_dirty,
                },
                "enrich": {
                    "ocr_done": v.ocr_done,
                    "ocr_total": v.ocr_total,
                    "voice_done": v.voice_done,
                    "voice_total": v.voice_total,
                    "ffmpeg_available": st.ffmpeg_available,
                    "silk_decoder_available": st.silk_decoder_available,
                },
            }))
            .into_response()
        }
        Err(e) => err_resp(e),
    }
}

// ============================================================================
// Rooms & Directory (B-1, B-2, B-13)
// ============================================================================

#[derive(Deserialize)]
pub(super) struct RoomsParams {
    pub(super) q: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) pinned: Option<u8>,
    pub(super) cursor: Option<usize>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_rooms(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<RoomsParams>,
) -> Response {
    run_read(st, move |st, db| {
        let query = p.q.as_deref().map(str::trim).unwrap_or("");
        let offset = p.cursor.unwrap_or(0);
        let limit = p.limit.unwrap_or(200).clamp(1, 1000);
        let pinned_only = p.pinned == Some(1);

        if query.is_empty() {
            let (total, page) = match db.list_rooms_page(p.kind.as_deref(), pinned_only, offset, limit) {
                Ok(v) => v,
                Err(e) => return err_resp(e),
            };
            let next_cursor = if offset + page.len() < total {
                Some((offset + page.len()).to_string())
            } else {
                None
            };
            return Json(serde_json::json!({
                "total": total,
                "items": page,
                "next_cursor": next_cursor,
            }))
            .into_response();
        }

        let cidx = st.get_contacts(db, None);
        let candidates = match db.list_room_search_candidates(p.kind.as_deref(), pinned_only) {
            Ok(v) => v,
            Err(e) => return err_resp(e),
        };

        let matched = cidx.match_rooms(query);
        let q_lower = query.to_lowercase();
        let mut ranked: Vec<(u8, crate::db::RoomSearchCandidate, RoomMatchInfo)> = Vec::new();
        for c in candidates {
            if let Some((grp, field, text)) = matched.get(&c.room_id) {
                ranked.push((
                    *grp,
                    c,
                    RoomMatchInfo {
                        field: field.clone(),
                        text: text.clone(),
                    },
                ));
            } else if c.title.to_lowercase().contains(&q_lower)
                || c.room_id.to_lowercase().contains(&q_lower)
            {
                let info = RoomMatchInfo {
                    field: "title".into(),
                    text: c.title.clone(),
                };
                ranked.push((0, c, info));
            }
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| {
                    let pa = a.1.pinned_ts.unwrap_or(0) > 0;
                    let pb = b.1.pinned_ts.unwrap_or(0) > 0;
                    pb.cmp(&pa)
                })
                .then_with(|| b.1.last_ts.cmp(&a.1.last_ts))
                .then_with(|| a.1.room_id.cmp(&b.1.room_id))
        });

        let total = ranked.len();
        let page_entries: Vec<_> = ranked.into_iter().skip(offset).take(limit).collect();
        let page_ids: Vec<String> = page_entries.iter().map(|(_, c, _)| c.room_id.clone()).collect();
        let mut hydrated = match db.load_room_summaries_by_ids(&page_ids) {
            Ok(v) => v,
            Err(e) => return err_resp(e),
        };
        let mut page = Vec::with_capacity(page_entries.len());
        for (_, cand, info) in page_entries {
            if let Some(mut summary) = hydrated.remove(&cand.room_id) {
                summary.match_info = Some(info);
                page.push(summary);
            }
        }
        let next_cursor = if offset + page.len() < total {
            Some((offset + page.len()).to_string())
        } else {
            None
        };

        Json(serde_json::json!({
            "total": total,
            "items": page,
            "next_cursor": next_cursor,
        }))
        .into_response()
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct RoomPinBody {
    pub(super) pinned: bool,
}

pub(super) async fn api_room_pin(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    Json(body): Json<RoomPinBody>,
) -> Response {
    let rid = room_id.clone();
    let pinned = body.pinned;
    let res = st
        .write_actor
        .run(move |db| db.set_room_pinned(&rid, pinned))
        .await;
    match res {
        Ok(pinned_ts) => Json(serde_json::json!({
            "ok": true,
            "room_id": room_id,
            "pinned_ts": pinned_ts,
        }))
        .into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(super) struct DirectoryParams {
    pub(super) q: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) room: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_directory(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<DirectoryParams>,
) -> Response {
    run_read(st, move |st, db| {
        let cidx = st.get_contacts(db, None);
        let res = cidx.search_directory(
            p.q.as_deref().unwrap_or(""),
            p.kind.as_deref().filter(|s| !s.trim().is_empty()),
            p.room.as_deref().filter(|s| !s.trim().is_empty()),
            p.limit.unwrap_or(20).clamp(1, 200),
        );
        Json(res).into_response()
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct ContactParams {
    pub(super) q: String,
    pub(super) room: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_contacts(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ContactParams>,
) -> Response {
    run_read(st, move |st, db| {
        let cidx = st.get_contacts(db, None);
        Json(cidx.search(&p.q, p.room.as_deref(), p.limit.unwrap_or(20).clamp(1, 200)))
            .into_response()
    })
    .await
}

// ============================================================================
// Search, Counts, Saved Searches, Tags (B-3, B-4, B-14, B-15)
// ============================================================================

#[derive(Deserialize)]
pub(super) struct SearchParams {
    pub(super) q: Option<String>,
    pub(super) room: Option<String>,
    pub(super) sender: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
    pub(super) kind: Option<String>,
    pub(super) has_image: Option<bool>,
    pub(super) same_image: Option<bool>,
    pub(super) exclude: Option<String>,
    pub(super) limit: Option<usize>,
    pub(super) relevance: Option<bool>,
    pub(super) cursor: Option<String>,
    pub(super) facets: Option<bool>,
}

pub(super) async fn api_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let skip_facets = p.facets == Some(false);
        let contact_ms = WebState::contacts_latest_ms(db);
        let q = MessageSearchQuery {
            text: text.clone(),
            room: p.room,
            sender: p.sender,
            after: p.after,
            before: p.before,
            kind: p.kind,
            has_image: p.has_image.unwrap_or(false),
            same_image: p.same_image.unwrap_or(false),
            exclude: p.exclude,
            limit: p.limit.unwrap_or(30),
            relevance: p.relevance.unwrap_or(false),
            cursor: p.cursor,
            skip_facets,
        };

        st.refresh_search();
        let ord_maps = if skip_facets {
            None
        } else {
            Some(st.cached_ord_maps_at(db, contact_ms))
        };
        let guard = st.search.read().expect("search read lock");
        let result = if let Some(reader) = guard.as_ref() {
            // Route both text and filter-only queries through Tantivy's columnar fast fields so
            // multi-10M-row archives never fall back to full-table SQL `GROUP BY` facet scans.
            let mut on_full = |full: &search::OrdMaps| {
                st.store_complete_ord_maps(contact_ms, full);
            };
            let started = Instant::now();
            let result =
                reader.search_messages_with_maps(db, &q, ord_maps.as_deref(), Some(&mut on_full));
            if result.is_ok() && !text.trim().is_empty() {
                st.search_metrics.record(!skip_facets, started.elapsed());
            }
            result
        } else if text.trim().is_empty() {
            db.filter_messages(&q)
        } else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "search index unavailable; run rebuild",
            )
                .into_response();
        };

        match result {
            Ok(mut v) => {
                let cmap = st.cached_contact_display_map_at(db, contact_ms);
                // Exclude group chat handles from the sender facet (system messages store room_id as sender).
                v.facets
                    .sender
                    .retain(|k, _| !k.ends_with("@chatroom") && !k.ends_with("@im.chatroom"));
                let hits = hydrate_search_hits(v.hits, &cmap);
                let mut facet_titles: HashMap<String, String> = HashMap::new();
                if !skip_facets {
                    let mut top_rooms: Vec<(&String, usize)> =
                        v.facets.room.iter().map(|(k, &c)| (k, c)).collect();
                    top_rooms.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
                    for (k, _) in top_rooms.into_iter().take(FACET_TITLES_TOP_N) {
                        facet_titles
                            .entry(k.clone())
                            .or_insert_with(|| resolve_contact(&cmap, k).0);
                    }
                    let mut top_senders: Vec<(&String, usize)> =
                        v.facets.sender.iter().map(|(k, &c)| (k, c)).collect();
                    top_senders.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
                    for (k, _) in top_senders.into_iter().take(FACET_TITLES_TOP_N) {
                        facet_titles
                            .entry(k.clone())
                            .or_insert_with(|| resolve_contact(&cmap, k).0);
                    }
                }
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "facets": v.facets,
                    "facet_titles": facet_titles,
                    "next_cursor": v.next_cursor,
                }))
                .into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(super) async fn api_search_counts(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let trimmed = text.trim();
        let contact_ms = WebState::contacts_latest_ms(db);

        let base_q = MessageSearchQuery {
            text: text.clone(),
            room: p.room.clone(),
            sender: p.sender.clone(),
            after: p.after,
            before: p.before,
            kind: p.kind.clone(),
            has_image: p.has_image.unwrap_or(false),
            same_image: p.same_image.unwrap_or(false),
            exclude: p.exclude.clone(),
            limit: 1,
            relevance: false,
            cursor: None,
            skip_facets: true,
        };

        // 1. Messages, Images, Files counts (prefer Tantivy for both text and filter-only queries)
        st.refresh_search();
        let (messages, images, files) = {
            let guard = st.search.read().expect("search read lock");
            if let Some(reader) = guard.as_ref() {
                let msgs = reader.count_messages(&base_q).unwrap_or(0);
                let mut img_q = base_q.clone();
                if trimmed.is_empty() {
                    img_q.kind = None;
                    img_q.has_image = true;
                } else {
                    img_q.kind = Some("ocr".into());
                }
                let imgs = reader.count_messages(&img_q).unwrap_or(0);
                let mut file_q = base_q.clone();
                file_q.kind = Some("file".into());
                let fls = reader.count_messages(&file_q).unwrap_or(0);
                (msgs, imgs, fls)
            } else if trimmed.is_empty() {
                let msgs = db.filter_messages(&base_q).map(|r| r.total).unwrap_or(0);
                let mut img_q = base_q.clone();
                img_q.kind = None;
                img_q.has_image = true;
                let imgs = db.filter_messages(&img_q).map(|r| r.total).unwrap_or(0);
                let mut file_q = base_q.clone();
                file_q.kind = Some("file".into());
                let fls = db.filter_messages(&file_q).map(|r| r.total).unwrap_or(0);
                (msgs, imgs, fls)
            } else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            }
        };

        // 2. Contacts count
        let contacts = {
            let cidx = st.get_contacts(db, Some(contact_ms));
            let dir = cidx.search_directory(trimmed, None, p.room.as_deref(), 200);
            dir.people.len() + dir.rooms.len()
        };

        // 3. Moments & Articles counts
        let (moments, articles) = if trimmed.is_empty() {
            let mom = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM moments
                     WHERE (?1 IS NULL OR author = ?1)
                       AND (?2 IS NULL OR posted_ts >= ?2)
                       AND (?3 IS NULL OR posted_ts < ?3)",
                    rusqlite::params![p.sender.as_deref(), p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let art = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM articles
                     WHERE (?1 IS NULL OR COALESCE(published_ts, updated_ms / 1000) >= ?1)
                       AND (?2 IS NULL OR COALESCE(published_ts, updated_ms / 1000) < ?2)",
                    rusqlite::params![p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            (mom, art)
        } else {
            let mom = search::count_moments_fts(
                db,
                &MomentSearchQuery {
                    text: text.clone(),
                    author: p.sender.clone(),
                    after: p.after,
                    before: p.before,
                    cursor: None,
                    limit: 0,
                },
            )
            .unwrap_or(0);
            let art = search::count_articles_fts(
                db,
                &ArticleSearchQuery {
                    text: text.clone(),
                    publisher: None,
                    state: None,
                    after: p.after,
                    before: p.before,
                    cursor: None,
                    limit: 0,
                    relevance: false,
                },
            )
            .unwrap_or(0);
            (mom, art)
        };

        // 4. Ledger count (transfers + cached ledger settlements matching q/time)
        let cached_tr = st.cached_transfers_at(db, contact_ms).ok();
        #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
        let mut ledger_cnt = cached_tr
            .as_deref()
            .map(|entries| count_matching_transfers(entries, trimmed, p.after, p.before))
            .unwrap_or(0);
        #[cfg(feature = "ledger")]
        if let Ok(rep) = st.cached_ledger_report(db) {
            let q_low = trimmed.to_lowercase();
            let entry_matches = rep
                .confirmed_settlements
                .iter()
                .filter(|s| {
                    if let Some(a) = p.after {
                        if s.occurred_at.is_none_or(|ts| ts < a) {
                            return false;
                        }
                    }
                    if let Some(b) = p.before {
                        if s.occurred_at.is_none_or(|ts| ts >= b) {
                            return false;
                        }
                    }
                    if q_low.is_empty() {
                        return true;
                    }
                    let amt = wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale);
                    s.counterparty
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q_low)
                        || s.category
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                        || amt.contains(&q_low)
                })
                .count();
            ledger_cnt += entry_matches;
        }

        Json(serde_json::json!({
            "messages": messages,
            "contacts": contacts,
            "images": images,
            "files": files,
            "moments": moments,
            "articles": articles,
            "ledger": ledger_cnt,
        }))
        .into_response()
    })
    .await
}

fn hydrate_search_hits(
    hits: Vec<search::MessageHit>,
    cmap: &HashMap<String, (String, Option<String>)>,
) -> Vec<WebSearchHit> {
    hits.into_iter()
        .map(|h| {
            let (sender_name, sender_avatar) = resolve_contact(cmap, &h.sender);
            let (room_title, room_avatar) = resolve_contact(cmap, &h.room_id);
            WebSearchHit {
                hit: h,
                sender_name,
                sender_avatar,
                room_title,
                room_avatar,
            }
        })
        .collect()
}

/// Aggregated "All / 综合" overview search endpoint: executes counts + top previews across
/// messages, contacts, images, files, moments, articles, transfers, and ledger entries in a
/// single HTTP round-trip and single `ReadPool` lease.
pub(super) async fn api_search_overview(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let trimmed = text.trim();
        let contact_ms = WebState::contacts_latest_ms(db);
        let cmap = st.cached_contact_display_map_at(db, contact_ms);

        let base_q = MessageSearchQuery {
            text: text.clone(),
            room: p.room.clone(),
            sender: p.sender.clone(),
            after: p.after,
            before: p.before,
            kind: p.kind.clone(),
            has_image: p.has_image.unwrap_or(false),
            same_image: p.same_image.unwrap_or(false),
            exclude: p.exclude.clone(),
            limit: 5,
            relevance: p.relevance.unwrap_or(false),
            cursor: None,
            skip_facets: true,
        };

        let mut img_q = base_q.clone();
        img_q.limit = 4;
        if trimmed.is_empty() {
            img_q.kind = None;
            img_q.has_image = true;
        } else {
            img_q.kind = Some("ocr".into());
        }

        let mut file_q = base_q.clone();
        file_q.limit = 4;
        file_q.kind = Some("file".into());

        // 1. Messages, Images, Files previews + exact totals (prefer Tantivy even for empty-text filters)
        st.refresh_search();
        let (msg_res, img_res, file_res) = {
            let guard = st.search.read().expect("search read lock");
            if let Some(reader) = guard.as_ref() {
                let m = reader
                    .search_messages_with_maps(db, &base_q, None, None)
                    .unwrap_or_else(|_| search::MessageSearchResponse {
                        total: 0,
                        facets: Default::default(),
                        hits: vec![],
                        next_cursor: None,
                    });
                let i = reader
                    .search_messages_with_maps(db, &img_q, None, None)
                    .unwrap_or_else(|_| search::MessageSearchResponse {
                        total: 0,
                        facets: Default::default(),
                        hits: vec![],
                        next_cursor: None,
                    });
                let f = reader
                    .search_messages_with_maps(db, &file_q, None, None)
                    .unwrap_or_else(|_| search::MessageSearchResponse {
                        total: 0,
                        facets: Default::default(),
                        hits: vec![],
                        next_cursor: None,
                    });
                (m, i, f)
            } else if trimmed.is_empty() {
                let m = db.filter_messages(&base_q).unwrap_or_else(|_| search::MessageSearchResponse {
                    total: 0,
                    facets: Default::default(),
                    hits: vec![],
                    next_cursor: None,
                });
                let i = db.filter_messages(&img_q).unwrap_or_else(|_| search::MessageSearchResponse {
                    total: 0,
                    facets: Default::default(),
                    hits: vec![],
                    next_cursor: None,
                });
                let f = db.filter_messages(&file_q).unwrap_or_else(|_| search::MessageSearchResponse {
                    total: 0,
                    facets: Default::default(),
                    hits: vec![],
                    next_cursor: None,
                });
                (m, i, f)
            } else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            }
        };

        // 2. Contacts / Directory
        let (contacts_cnt, dir_preview) = {
            let cidx = st.get_contacts(db, Some(contact_ms));
            let full = cidx.search_directory(trimmed, None, p.room.as_deref(), 200);
            let cnt = full.people.len() + full.rooms.len();
            let people: Vec<_> = full.people.into_iter().take(30).collect();
            let rooms: Vec<_> = full.rooms.into_iter().take(30).collect();
            (cnt, serde_json::json!({ "people": people, "rooms": rooms }))
        };

        // 3. Moments preview (limit 4) + total
        let (mom_total, mom_hits, mom_cursor) = if trimmed.is_empty() {
            let total: usize = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM moments
                     WHERE (?1 IS NULL OR author = ?1)
                       AND (?2 IS NULL OR posted_ts >= ?2)
                       AND (?3 IS NULL OR posted_ts < ?3)",
                    rusqlite::params![p.sender.as_deref(), p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let mut hits = Vec::new();
            if let Ok(mut stmt) = db.conn().prepare(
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
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT 4",
            ) {
                if let Ok(mut rows) =
                    stmt.query(rusqlite::params![p.sender.as_deref(), p.after, p.before])
                {
                    while let Ok(Some(r)) = rows.next() {
                        if let (Ok(id), Ok(tid), Ok(author), Ok(author_name), Ok(posted_ts)) = (
                            r.get(0),
                            r.get(1),
                            r.get(2),
                            r.get(3),
                            r.get(5),
                        ) {
                            let m = MomentRow {
                                id,
                                tid,
                                author,
                                author_name,
                                author_avatar: r.get(4).ok().flatten(),
                                posted_ts,
                                text: r.get(6).unwrap_or_default(),
                                location: r.get(7).ok().flatten(),
                                link_title: r.get(8).ok().flatten(),
                                link_url: r.get(9).ok().flatten(),
                                media_json: r.get(10).ok().flatten(),
                                likes_json: r.get(11).ok().flatten(),
                                comments_json: r.get(12).ok().flatten(),
                                note: r.get(13).ok().flatten(),
                                tags_json: r.get(14).ok().flatten(),
                            };
                            hits.push(enrich_moment(m, &cmap));
                        }
                    }
                }
            }
            (total, hits, None::<String>)
        } else {
            match search::search_moments_query(
                db,
                &MomentSearchQuery {
                    text: text.clone(),
                    author: p.sender.clone(),
                    after: p.after,
                    before: p.before,
                    cursor: None,
                    limit: 4,
                },
            ) {
                Ok(v) => (
                    v.total,
                    v.hits.into_iter().map(|m| enrich_moment(m, &cmap)).collect(),
                    v.next_cursor,
                ),
                Err(_) => (0, Vec::new(), None),
            }
        };

        // 4. Articles preview (limit 4) + total
        let (art_total, art_hits, art_cursor) = if trimmed.is_empty() {
            let total: usize = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM articles
                     WHERE (?1 IS NULL OR COALESCE(published_ts, updated_ms / 1000) >= ?1)
                       AND (?2 IS NULL OR COALESCE(published_ts, updated_ms / 1000) < ?2)",
                    rusqlite::params![p.after, p.before],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let mut hits = Vec::new();
            if let Ok(mut stmt) = db.conn().prepare(
                "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts, capture_state
                 FROM articles
                 WHERE (?1 IS NULL OR COALESCE(published_ts, updated_ms / 1000) >= ?1)
                   AND (?2 IS NULL OR COALESCE(published_ts, updated_ms / 1000) < ?2)
                 ORDER BY updated_ms DESC, id DESC
                 LIMIT 4",
            ) {
                if let Ok(mut rows) = stmt.query(rusqlite::params![p.after, p.before]) {
                    while let Ok(Some(r)) = rows.next() {
                        if let (Ok(id), Ok(canonical_key), Ok(publisher_id), Ok(capture_state)) =
                            (r.get(0), r.get(1), r.get::<_, String>(2), r.get(6))
                        {
                            let raw_pub_name: Option<String> = r.get(3).ok().flatten();
                            let publisher_name = raw_pub_name
                                .filter(|s| !s.trim().is_empty() && s != &publisher_id)
                                .or_else(|| {
                                    let resolved = resolve_contact(&cmap, &publisher_id).0;
                                    (resolved != publisher_id).then_some(resolved)
                                });
                            hits.push(search::ArticleHit {
                                id,
                                canonical_key,
                                publisher_id,
                                publisher_name,
                                title: r.get(4).ok().flatten(),
                                published_ts: r.get(5).ok().flatten(),
                                capture_state,
                                snippets: vec![],
                            });
                        }
                    }
                }
            }
            (total, hits, None::<String>)
        } else {
            match search::search_articles(
                db,
                &ArticleSearchQuery {
                    text: text.clone(),
                    publisher: None,
                    state: None,
                    after: p.after,
                    before: p.before,
                    cursor: None,
                    limit: 4,
                    relevance: p.relevance.unwrap_or(false),
                },
            ) {
                Ok(v) => (v.total, v.hits, v.next_cursor),
                Err(_) => (0, Vec::new(), None),
            }
        };

        // 5. Transfers (limit 20) + Ledger settlements (limit 20) + total
        let q_low = trimmed.to_lowercase();
        let mut transfer_items: Vec<WebTransferRow> = Vec::new();
        let mut transfer_total = 0usize;
        if let Ok(entries) = st.cached_transfers_at(db, contact_ms) {
            for e in entries.iter() {
                if e.direction == "other" {
                    continue;
                }
                let ts = e.row.begin_ts.unwrap_or(0);
                if p.after.is_some_and(|a| ts < a) || p.before.is_some_and(|b| ts >= b) {
                    continue;
                }
                if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
                    continue;
                }
                transfer_total += 1;
                if transfer_items.len() < 20 {
                    transfer_items.push(e.to_web_row());
                }
            }
        }

        #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
        let mut ledger_entries: Vec<serde_json::Value> = Vec::new();
        #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
        let mut ledger_entries_total = 0usize;
        #[cfg(feature = "ledger")]
        if let Ok(rep) = st.cached_ledger_report(db) {
            for s in &rep.confirmed_settlements {
                if p.after.is_some_and(|a| s.occurred_at.is_none_or(|ts| ts < a))
                    || p.before.is_some_and(|b| s.occurred_at.is_none_or(|ts| ts >= b))
                {
                    continue;
                }
                let amt = wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale);
                if !q_low.is_empty()
                    && !s
                        .counterparty
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q_low)
                    && !s
                        .category
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q_low)
                    && !amt.contains(&q_low)
                {
                    continue;
                }
                ledger_entries_total += 1;
                if ledger_entries.len() < 20 {
                    let source = s
                        .status_history
                        .first()
                        .map(|h| {
                            if h.authoritative_source {
                                "statement"
                            } else {
                                "wechat"
                            }
                        })
                        .unwrap_or("statement");
                    ledger_entries.push(serde_json::json!({
                        "id": s.id,
                        "occurred_at": s.occurred_at,
                        "tx_kind": s.tx_kind,
                        "direction": s.direction,
                        "status": s.status,
                        "amount": s.amount,
                        "amount_formatted": amt,
                        "counterparty": s.counterparty,
                        "category": s.category,
                        "tags": s.tags,
                        "source": source,
                        "raw_status": s.status_history.last().and_then(|h| h.raw_status.as_deref()),
                    }));
                }
            }
        }

        let counts = serde_json::json!({
            "messages": msg_res.total,
            "contacts": contacts_cnt,
            "images": img_res.total,
            "files": file_res.total,
            "moments": mom_total,
            "articles": art_total,
            "ledger": transfer_total + ledger_entries_total,
        });

        Json(serde_json::json!({
            "counts": counts,
            "messages": {
                "total": msg_res.total,
                "hits": hydrate_search_hits(msg_res.hits, &cmap),
                "facets": msg_res.facets,
                "facet_titles": serde_json::json!({}),
                "next_cursor": msg_res.next_cursor,
            },
            "directory": dir_preview,
            "images": {
                "total": img_res.total,
                "hits": hydrate_search_hits(img_res.hits, &cmap),
                "facets": img_res.facets,
                "facet_titles": serde_json::json!({}),
                "next_cursor": img_res.next_cursor,
            },
            "files": {
                "total": file_res.total,
                "hits": hydrate_search_hits(file_res.hits, &cmap),
                "facets": file_res.facets,
                "facet_titles": serde_json::json!({}),
                "next_cursor": file_res.next_cursor,
            },
            "moments": {
                "total": mom_total,
                "hits": mom_hits,
                "next_cursor": mom_cursor,
            },
            "articles": {
                "total": art_total,
                "hits": art_hits,
                "next_cursor": art_cursor,
            },
            "ledger": {
                "transfers": transfer_items,
                "entries": ledger_entries,
            },
        }))
        .into_response()
    })
    .await
}

pub(super) fn count_matching_transfers(
    entries: &[CachedTransferEntry],
    q: &str,
    after: Option<i64>,
    before: Option<i64>,
) -> usize {
    let q_low = q.to_lowercase();
    let mut cnt = 0usize;
    for e in entries {
        if e.direction == "other" {
            continue;
        }
        let ts = e.row.begin_ts.unwrap_or(0);
        if let Some(a) = after {
            if ts < a {
                continue;
            }
        }
        if let Some(b) = before {
            if ts >= b {
                continue;
            }
        }
        if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
            continue;
        }
        cnt += 1;
    }
    cnt
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(super) struct SavedSearchFilters {
    #[serde(default)]
    pub(super) kind: Option<String>,
    #[serde(default)]
    pub(super) room: Option<String>,
    #[serde(default)]
    pub(super) sender: Option<String>,
    #[serde(default)]
    pub(super) after: Option<i64>,
    #[serde(default)]
    pub(super) before: Option<i64>,
    #[serde(default)]
    pub(super) has_image: Option<bool>,
    #[serde(default)]
    pub(super) exclude: Vec<String>,
}

pub(super) async fn api_saved_searches_list(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |st, db| {
        let rows = match db.list_saved_searches() {
            Ok(r) => r,
            Err(e) => return err_resp(e),
        };
        st.refresh_search();
        let guard = st.search.read().expect("search read lock");
        let reader = guard.as_ref();

        let out: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|row| {
                let filters: SavedSearchFilters =
                    serde_json::from_str(&row.filters_json).unwrap_or_default();
                let after_bound = Some(
                    filters
                        .after
                        .map(|a| a.max(row.last_seen_ts + 1))
                        .unwrap_or(row.last_seen_ts + 1),
                );
                let exclude_str = if filters.exclude.is_empty() {
                    None
                } else {
                    Some(filters.exclude.join(" "))
                };
                let mq = MessageSearchQuery {
                    text: row.q.clone(),
                    room: filters.room.clone(),
                    sender: filters.sender.clone(),
                    after: after_bound,
                    before: filters.before,
                    kind: filters.kind.clone(),
                    has_image: filters.has_image.unwrap_or(false),
                    same_image: false,
                    exclude: exclude_str,
                    limit: 1,
                    relevance: false,
                    cursor: None,
                    skip_facets: true,
                };
                let new_count = if let Some(rd) = reader {
                    rd.count_messages(&mq).unwrap_or(0)
                } else if row.q.trim().is_empty() {
                    db.filter_messages(&mq).map(|r| r.total).unwrap_or(0)
                } else {
                    0
                };
                serde_json::json!({
                    "id": row.id,
                    "name": row.name,
                    "q": row.q,
                    "filters": filters,
                    "last_seen_ts": row.last_seen_ts,
                    "new_count": new_count,
                })
            })
            .collect();
        Json(out).into_response()
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct SavedSearchCreateBody {
    pub(super) name: String,
    #[serde(default)]
    pub(super) q: String,
    #[serde(default)]
    pub(super) filters: SavedSearchFilters,
}

pub(super) async fn api_saved_searches_create(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SavedSearchCreateBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            let fjson = serde_json::to_string(&body.filters)?;
            let row = db.create_saved_search(&body.name, &body.q, &fjson)?;
            Ok(serde_json::json!({
                "id": row.id,
                "name": row.name,
                "q": row.q,
                "filters": body.filters,
                "last_seen_ts": row.last_seen_ts,
                "new_count": 0,
            }))
        })
        .await;
    match res {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(super) struct SavedSearchUpdateBody {
    pub(super) name: Option<String>,
    pub(super) last_seen_ts: Option<i64>,
}

pub(super) async fn api_saved_searches_update(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
    Json(body): Json<SavedSearchUpdateBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            let row = db.update_saved_search(id, body.name.as_deref(), body.last_seen_ts)?;
            let filters: SavedSearchFilters =
                serde_json::from_str(&row.filters_json).unwrap_or_default();
            Ok(serde_json::json!({
                "id": row.id,
                "name": row.name,
                "q": row.q,
                "filters": filters,
                "last_seen_ts": row.last_seen_ts,
                "new_count": 0,
            }))
        })
        .await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => not_found_resp(e),
    }
}

pub(super) async fn api_saved_searches_delete(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| db.delete_saved_search(id))
        .await;
    match res {
        Ok(true) => Json(serde_json::json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "saved search not found").into_response(),
        Err(e) => err_resp(e),
    }
}

pub(super) async fn api_tags(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_tags() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

// ============================================================================
// Articles (B-12)
// ============================================================================

#[derive(Deserialize)]
pub(super) struct ArticleSearchParams {
    pub(super) q: Option<String>,
    pub(super) publisher: Option<String>,
    pub(super) state: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
    pub(super) cursor: Option<String>,
    pub(super) limit: Option<usize>,
    pub(super) relevance: Option<bool>,
    pub(super) count: Option<bool>,
}

pub(super) async fn api_article_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<ArticleSearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        if text.trim().is_empty() {
            let lim = p.limit.unwrap_or(200).clamp(1, 500) as i64;
            let state_filter = p
                .state
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all");
            let res = (|| -> Result<search::ArticleSearchResponse> {
                let mut conds: Vec<String> = Vec::new();
                let mut binds: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(pub_id) = p.publisher.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(pub_id.to_string().into());
                    conds.push(format!("publisher_id = ?{}", binds.len()));
                }
                if let Some(st_f) = state_filter {
                    if st_f == "todo" {
                        conds.push(
                            "capture_state IN ('pending', 'partial', 'blocked', 'failed')".to_string(),
                        );
                    } else {
                        binds.push(st_f.to_string().into());
                        conds.push(format!("capture_state = ?{}", binds.len()));
                    }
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
                let (total, state_counts) = if p.count == Some(false) {
                    (0, Default::default())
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
                    (total, db.article_state_counts()?)
                };

                if let Some((cur_upd, cur_id)) = p.cursor.as_deref().and_then(|c| {
                    let mut it = c.split(':');
                    Some((it.next()?.parse::<i64>().ok()?, it.next()?.parse::<i64>().ok()?))
                }) {
                    let i1 = binds.len() + 1;
                    let i2 = i1 + 1;
                    binds.push(cur_upd.into());
                    binds.push(cur_id.into());
                    conds.push(format!(
                        "(updated_ms < ?{i1} OR (updated_ms = ?{i1} AND id < ?{i2}))"
                    ));
                }
                binds.push((lim + 1).into());
                let where_sql = if conds.is_empty() {
                    "1=1".to_string()
                } else {
                    conds.join(" AND ")
                };
                let sql = format!(
                    "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts, capture_state, updated_ms
                     FROM articles WHERE {where_sql} ORDER BY updated_ms DESC, id DESC LIMIT ?{}",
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
                    let upd: i64 = r.get(7)?;
                    last_pair = Some((upd, id));
                    hits.push(search::ArticleHit {
                        id,
                        canonical_key: r.get(1)?,
                        publisher_id,
                        publisher_name,
                        title: r.get(4)?,
                        published_ts: r.get(5)?,
                        capture_state: r.get(6)?,
                        snippets: vec![],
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
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: p.limit.unwrap_or(20),
            relevance: p.relevance.unwrap_or(false),
        };
        match search::search_articles(db, &q) {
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

pub(super) async fn api_article_read(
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

pub(super) async fn api_article_refetch(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| db.queue_article_refetch(id))
        .await;
    match res {
        Ok(queued) => Json(serde_json::json!({ "queued": queued })).into_response(),
        Err(e) => err_resp(e),
    }
}

pub(super) async fn api_article_import_mhtml(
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

// ============================================================================
// Messages, Context, Room Media, Blob Refs (B-5, B-6, B-8, B-17)
// ============================================================================

#[derive(Deserialize)]
pub(super) struct ContextParams {
    pub(super) before: Option<usize>,
    pub(super) after: Option<usize>,
}

pub(super) fn hydrate_web_messages(
    st: &WebState,
    db: &ArchiveDb,
    rows: Vec<MessageRow>,
) -> Vec<WebMessageRow> {
    let cmap = st.cached_contact_display_map(db);
    let self_wxid = st.cached_self_wxid(db);
    let tmap = db.transfer_info_for_messages(&rows).unwrap_or_default();
    let smap = db.message_sticker_blobs(&rows).unwrap_or_default();
    let rmap = db.message_reply_previews(&rows).unwrap_or_default();
    let amap = db.message_article_refs(&rows).unwrap_or_default();
    let lmap = db.message_link_meta(&rows, &amap).unwrap_or_default();
    enrich_messages(
        rows,
        &cmap,
        self_wxid.as_deref(),
        &tmap,
        &smap,
        &rmap,
        &amap,
        &lmap,
    )
}

pub(super) async fn api_message_get(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<WebMessageRow> {
            let Some(row) = db.get_message_by_id(id)? else {
                anyhow::bail!("message {id} not found");
            };
            Ok(hydrate_web_messages(st, db, vec![row])
                .into_iter()
                .next()
                .expect("one message"))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

pub(super) async fn api_message_context(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<i64>,
    AxumQuery(p): AxumQuery<ContextParams>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<WebMessageRow>> {
            let rows = db.message_context(
                id,
                p.before.unwrap_or(20).min(200),
                p.after.unwrap_or(20).min(200),
            )?;
            Ok(hydrate_web_messages(st, db, rows))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => not_found_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct RoomMsgParams {
    pub(super) sender: Option<String>,
    pub(super) before_ts: Option<i64>,
    pub(super) before_seq: Option<i64>,
    pub(super) before_id: Option<i64>,
    pub(super) after_ts: Option<i64>,
    pub(super) after_seq: Option<i64>,
    pub(super) after_id: Option<i64>,
    pub(super) around: Option<i64>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_room_messages(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMsgParams>,
) -> Response {
    run_read(st, move |st, db| {
        let lim = p.limit.unwrap_or(50).clamp(1, 200);
        let before_cursor = match (p.before_ts, p.before_seq, p.before_id) {
            (Some(ts), Some(seq), Some(id)) => Some((ts, seq, id)),
            _ => None,
        };
        let after_cursor = match (p.after_ts, p.after_seq, p.after_id) {
            (Some(ts), Some(seq), Some(id)) => Some((ts, seq, id)),
            _ => None,
        };
        let res = (|| -> Result<Vec<WebMessageRow>> {
            let rows = if let Some(around_id) = p.around {
                let half = (lim / 2).max(1);
                let ctx = db.message_context(around_id, half, half)?;
                ctx.into_iter()
                    .filter(|m| {
                        m.room_id == room_id
                            && p.sender
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .is_none_or(|s| m.sender == s)
                    })
                    .collect()
            } else if let Some(ac) = after_cursor {
                db.room_messages_after(&room_id, p.sender.as_deref(), ac, lim)?
            } else {
                db.room_messages_filtered(&room_id, p.sender.as_deref(), before_cursor, lim)?
            };
            Ok(hydrate_web_messages(st, db, rows))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct RoomMediaParams {
    pub(super) kind: Option<String>,
    pub(super) cursor: Option<String>,
    pub(super) limit: Option<usize>,
    pub(super) sender: Option<String>,
    /// Set `count=0` or `count=false` to skip `COUNT(*)` when the client fetches totals in
    /// parallel via `/api/rooms/{room_id}/media/senders`.
    pub(super) count: Option<String>,
}

pub(super) async fn api_room_media(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMediaParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind = p.kind.as_deref().unwrap_or("image");
        let want_total = !matches!(
            p.count.as_deref().map(str::trim),
            Some("0") | Some("false") | Some("False")
        );
        let res = (|| -> Result<crate::db::RoomMediaPage> {
            let mut page = db.list_room_media(
                &room_id,
                kind,
                p.cursor.as_deref(),
                p.limit.unwrap_or(60),
                p.sender.as_deref(),
                false,
            )?;
            if want_total && p.cursor.is_none() && page.total.is_none() {
                let senders_page = st.cached_room_media_senders(db, &room_id, kind)?;
                page.total = Some(senders_page.filtered_total(p.sender.as_deref()));
            }
            Ok(page)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct RoomMediaSendersParams {
    pub(super) kind: Option<String>,
}

pub(super) async fn api_room_media_senders(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomMediaSendersParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind = p.kind.as_deref().unwrap_or("image");
        match st.cached_room_media_senders(db, &room_id, kind) {
            Ok(v) => Json((*v).clone()).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(super) async fn api_blob_refs(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.blob_refs(&sha256) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct BlobRefsBatchBody {
    pub(super) shas: Vec<String>,
}

pub(super) async fn api_blob_refs_batch(
    State(st): State<Arc<WebState>>,
    Json(body): Json<BlobRefsBatchBody>,
) -> Response {
    if body.shas.len() > MAX_BLOB_REFS_BATCH {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many shas in batch request (max {MAX_BLOB_REFS_BATCH})"),
        )
            .into_response();
    }
    run_read(st, move |_st, db| match db.blob_refs_batch(&body.shas) {
        Ok(refs) => Json(serde_json::json!({ "refs": refs })).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct WebMessageTransferInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) payer_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) receiver_name: Option<String>,
    pub(super) payer_is_self: bool,
    pub(super) receiver_is_self: bool,
    pub(super) direction: &'static str,
    pub(super) status_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) pay_subtype: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct WebMessageRow {
    #[serde(flatten)]
    pub(super) msg: MessageRow,
    pub(super) sender_name: String,
    pub(super) sender_avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transfer_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) transfer_info: Option<WebMessageTransferInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) sticker_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reply_preview: Option<crate::db::ReplyPreview>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) articles: Vec<crate::db::MessageArticleRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) link_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) rich: Option<wx_protocol::RichPayload>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct WebSearchHit {
    #[serde(flatten)]
    pub(super) hit: search::MessageHit,
    pub(super) sender_name: String,
    pub(super) sender_avatar: Option<String>,
    pub(super) room_title: String,
    pub(super) room_avatar: Option<String>,
}

#[derive(Serialize)]
pub(super) struct WebMomentRow {
    #[serde(flatten)]
    pub(super) moment: MomentRow,
    pub(super) like_names: Vec<String>,
    pub(super) comments_resolved: Vec<serde_json::Value>,
}

pub(super) fn resolve_contact(
    cmap: &HashMap<String, (String, Option<String>)>,
    handle: &str,
) -> (String, Option<String>) {
    if let Some((name, av)) = cmap.get(handle) {
        (name.clone(), av.clone())
    } else {
        (handle.to_string(), None)
    }
}

pub(super) fn format_transfer_status(kind: &str, code: Option<i64>) -> String {
    let code = code.unwrap_or(0);
    if kind == "red_envelope" {
        match code {
            1 => "待领取",
            2 => "已领取",
            3 => "已领完",
            4 => "已过期",
            _ => "红包",
        }
        .to_string()
    } else {
        match code {
            1 => "待收款",
            3 => "已收款",
            4 => "已退还",
            5 => "已过期",
            _ => "已记录",
        }
        .to_string()
    }
}

pub(super) fn classify_transfer_direction(
    kind: &str,
    room_id: Option<&str>,
    payer: Option<&str>,
    receiver: Option<&str>,
    outgoing: Option<bool>,
    self_wxid: Option<&str>,
) -> (&'static str, bool, bool) {
    let payer_is_self = self_wxid.is_some() && payer == self_wxid;
    let receiver_is_self = self_wxid.is_some() && receiver == self_wxid;
    if payer_is_self {
        return ("out", true, receiver_is_self);
    }
    if receiver_is_self {
        return ("in", false, true);
    }
    if kind == "transfer" {
        if outgoing == Some(true) {
            return ("out", true, false);
        }
        let is_group = room_id.is_some_and(crate::db::is_group_room_id);
        if is_group {
            return ("other", false, false);
        }
        if payer.is_some() && receiver.is_some() && self_wxid.is_some() {
            return ("other", false, false);
        }
    }
    if outgoing.unwrap_or(false) {
        ("out", true, false)
    } else {
        ("in", false, true)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enrich_messages(
    rows: Vec<MessageRow>,
    cmap: &HashMap<String, (String, Option<String>)>,
    self_wxid: Option<&str>,
    tmap: &HashMap<i64, crate::db::MessageTransferInfo>,
    smap: &HashMap<i64, String>,
    rmap: &HashMap<i64, crate::db::ReplyPreview>,
    amap: &HashMap<i64, Vec<crate::db::MessageArticleRef>>,
    lmap: &HashMap<i64, wx_protocol::rich::LinkCardMeta>,
) -> Vec<WebMessageRow> {
    rows.into_iter()
        .map(|mut msg| {
            if matches!(msg.msg_type, 10000 | 10002) && msg.text.contains("$wxid_") {
                msg.text = wx_protocol::rich::resolve_inline_wxid_placeholders(
                    &msg.text,
                    |handle| cmap.get(handle).map(|(name, _)| name.clone()),
                );
            } else if msg.msg_type == 1 && msg.text.contains("<a ") && msg.text.contains("</a>") {
                msg.text = wx_protocol::rich::strip_inline_html_tags(&msg.text);
            }
            let (sender_name, sender_avatar) = resolve_contact(cmap, &msg.sender);
            let (transfer_status, transfer_info) = match tmap.get(&msg.id) {
                Some(info) => {
                    let status_text = format_transfer_status(&info.kind, info.status_code);
                    if info.kind == "transfer" {
                        let is_group = crate::db::is_group_room_id(&msg.room_id);
                        let effective_payer = info.payer.as_deref();
                        let effective_receiver = info.receiver.as_deref().or(if is_group {
                            None
                        } else if msg.outgoing {
                            Some(msg.room_id.as_str())
                        } else {
                            self_wxid
                        });
                        let (direction, payer_is_self, receiver_is_self) =
                            classify_transfer_direction(
                                &info.kind,
                                Some(&msg.room_id),
                                effective_payer,
                                effective_receiver,
                                Some(msg.outgoing),
                                self_wxid,
                            );
                        let payer_name = effective_payer.map(|u| resolve_contact(cmap, u).0);
                        let receiver_name = effective_receiver.map(|u| resolve_contact(cmap, u).0);
                        (
                            Some(status_text.clone()),
                            Some(WebMessageTransferInfo {
                                payer_name,
                                receiver_name,
                                payer_is_self,
                                receiver_is_self,
                                direction,
                                status_text,
                                pay_subtype: info.pay_subtype.clone(),
                            }),
                        )
                    } else {
                        (Some(status_text), None)
                    }
                }
                None => (None, None),
            };
            let sticker_sha256 = smap.get(&msg.id).cloned();
            let reply_preview = rmap.get(&msg.id).cloned();
            let articles = amap.get(&msg.id).cloned().unwrap_or_default();
            let link_meta = lmap.get(&msg.id);
            let link_url = link_meta.and_then(|m| m.url.clone());
            let link_source = link_meta.and_then(|m| m.source.clone());
            let mut rich = crate::db::parse_message_meta_rich(msg.meta_json.as_deref())
                .or_else(|| {
                    wx_protocol::rich::derive_rich_payload_from_text(
                        msg.msg_type,
                        msg.sub_type,
                        &msg.text,
                        link_url.as_deref(),
                        link_source.as_deref(),
                    )
                });
            // Keep link_url/link_source & service-notice sender classification in sync.
            if let Some(wx_protocol::RichPayload::LinkCard {
                ref mut url,
                ref mut source,
                ref mut is_service_notice,
                ..
            }) = rich
            {
                if url.is_none() {
                    *url = link_url.clone();
                }
                if source.is_none() {
                    *source = link_source.clone();
                }
                if !*is_service_notice && wx_protocol::rich::is_service_notice_sender(&msg.sender) {
                    *is_service_notice = true;
                }
            }
            WebMessageRow {
                msg,
                sender_name,
                sender_avatar,
                transfer_status,
                transfer_info,
                sticker_sha256,
                reply_preview,
                articles,
                link_url,
                link_source,
                rich,
            }
        })
        .collect()
}

pub(super) async fn api_room_members(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.list_room_members(&room_id) {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

pub(super) async fn api_contact_profile(
    State(st): State<Arc<WebState>>,
    AxumPath(handle): AxumPath<String>,
) -> Response {
    run_read(st, move |_st, db| match db.contact_profile(&handle) {
        Ok(Some(v)) => Json(v).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "contact not found").into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

pub(super) async fn api_emoticon_packages(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_emoticon_packages() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct EmoticonParams {
    pub(super) package_id: Option<String>,
    pub(super) offset: Option<usize>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_emoticons(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<EmoticonParams>,
) -> Response {
    run_read(st, move |_st, db| {
        match db.list_emoticons_page(
            p.package_id.as_deref(),
            p.offset.unwrap_or(0),
            p.limit.unwrap_or(200).clamp(1, 500),
        ) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct SolitaireParams {
    pub(super) room: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_solitaires(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SolitaireParams>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<crate::db::SolitaireRow>> {
            let mut list = db.list_solitaires_filtered(
                p.room.as_deref(),
                p.limit.unwrap_or(100).clamp(1, 500),
            )?;
            let cmap = st.cached_contact_display_map(db);
            for s in &mut list {
                if let Some(ref rid) = s.room_id {
                    let missing = s
                        .room_title
                        .as_deref()
                        .is_none_or(|t| t.trim().is_empty() || t == rid);
                    if missing {
                        s.room_title = Some(resolve_contact(&cmap, rid).0);
                    }
                }
                if s.content.contains("<solitaire") {
                    s.content = wx_protocol::rich::parse_solitaire_content(&s.content, |u| {
                        cmap.get(u).map(|(name, _)| name.clone())
                    });
                }
            }
            Ok(list)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct FriendRequestParams {
    pub(super) limit: Option<usize>,
    pub(super) direction: Option<String>, // in | out
    pub(super) q: Option<String>,
}

pub(super) async fn api_friend_requests(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<FriendRequestParams>,
) -> Response {
    run_read(st, move |_st, db| {
        let lim = p.limit.unwrap_or(500).clamp(1, 2_000);
        let dir = p
            .direction
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "in" | "out"));
        let q_low = p
            .q
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let res = (|| -> Result<Vec<crate::db::FriendRequestRow>> {
            let mut rows = db.list_friend_requests(lim)?;
            if let Some(d) = dir {
                rows.retain(|r| if d == "out" { r.is_sender } else { !r.is_sender });
            }
            if !q_low.is_empty() {
                rows.retain(|r| {
                    r.display_name.to_lowercase().contains(&q_low)
                        || r.username.to_lowercase().contains(&q_low)
                        || r.content
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                        || r.remark
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q_low)
                });
            }
            Ok(rows)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Moments & Notifications (B-11)
// ============================================================================

#[derive(Deserialize)]
pub(super) struct MomentNotifParams {
    pub(super) cursor: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_moment_notifications(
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
    }
}

#[derive(Deserialize)]
pub(super) struct MomentParams {
    pub(super) before_ts: Option<i64>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_moments(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentParams>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<WebMomentRow>> {
            let rows = db.list_moments(p.before_ts, p.limit.unwrap_or(40).clamp(1, 200))?;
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
pub(super) struct MomentSearchParams {
    pub(super) q: Option<String>,
    pub(super) author: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
    pub(super) cursor: Option<String>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_moments_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<MomentSearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        if text.trim().is_empty() {
            // Filter-only moments browse when q is empty.
            let lim = p.limit.unwrap_or(30).clamp(1, 200) as i64;
            let res = (|| -> Result<serde_json::Value> {
                let total: usize = db
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM moments
                         WHERE (?1 IS NULL OR author = ?1)
                           AND (?2 IS NULL OR posted_ts >= ?2)
                           AND (?3 IS NULL OR posted_ts < ?3)",
                        rusqlite::params![p.author.as_deref(), p.after, p.before],
                        |r| r.get::<_, i64>(0),
                    )?
                    .max(0) as usize;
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
                     ORDER BY m.posted_ts DESC, m.id DESC
                     LIMIT ?6",
                )?;
                let mut rows = stmt.query(rusqlite::params![
                    p.author.as_deref(),
                    p.after,
                    p.before,
                    cur_ts,
                    cur_id,
                    lim + 1
                ])?;
                let cmap = st.cached_contact_display_map(db);
                let mut hits = Vec::new();
                let mut has_more = false;
                while let Some(r) = rows.next()? {
                    if hits.len() >= lim as usize {
                        has_more = true;
                        break;
                    }
                    let m = MomentRow {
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
                    };
                    hits.push(enrich_moment(m, &cmap));
                }
                let next_cursor = if has_more {
                    hits.last()
                        .map(|h| format!("{}:{}", h.moment.posted_ts, h.moment.id))
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "total": total,
                    "hits": hits,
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
            author: p.author,
            after: p.after,
            before: p.before,
            cursor: p.cursor,
            limit: p.limit.unwrap_or(30).clamp(1, 200),
        };
        match search::search_moments_query(db, &mq) {
            Ok(v) => {
                let cmap = st.cached_contact_display_map(db);
                let hits: Vec<WebMomentRow> = v
                    .hits
                    .into_iter()
                    .map(|m| enrich_moment(m, &cmap))
                    .collect();
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "next_cursor": v.next_cursor,
                }))
                .into_response()
            }
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Transfers & Red Packets (B-10)

// ============================================================================

#[derive(Deserialize)]
pub(super) struct BlobParams {
    pub(super) raw: Option<u8>,
    pub(super) thumb: Option<u32>,
}

pub(super) async fn api_blob(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
    AxumQuery(p): AxumQuery<BlobParams>,
    headers: HeaderMap,
) -> Response {
    st.derivatives
        .serve_blob(
            &st.paths,
            &sha256,
            p.raw.unwrap_or(0) != 0,
            p.thumb,
            &headers,
        )
        .await
}

pub(super) fn deserialize_double_option<'de, T, D>(de: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

#[derive(Deserialize)]
pub(super) struct AnnotateBody {
    pub(super) kind: String,
    pub(super) id: i64,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub(super) note: Option<Option<String>>,
    pub(super) tags: Option<Vec<String>>,
}

pub(super) async fn api_annotate(State(st): State<Arc<WebState>>, Json(body): Json<AnnotateBody>) -> Response {
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let note_arg = body.note.as_ref().map(|opt| opt.as_deref());
            db.set_annotation(&body.kind, body.id, note_arg, body.tags.as_deref())?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(())
        })
        .await;
    st.after_write(true).await;
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(super) struct PurgeBlobBody {
    pub(super) sha256: String,
    pub(super) reason: Option<String>,
    pub(super) block_rescan: Option<bool>,
}

pub(super) async fn api_purge_blob(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeBlobBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            db.purge_blob(
                &body.sha256,
                body.reason.as_deref().unwrap_or("owner purge"),
                body.block_rescan.unwrap_or(true),
            )
        })
        .await;
    st.after_write(false).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(super) struct PurgeRecordBody {
    pub(super) kind: String,
    pub(super) id: i64,
    pub(super) block_rescan: Option<bool>,
}

pub(super) async fn api_purge_record(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeRecordBody>,
) -> Response {
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let rep = db.purge_record(
                &body.kind,
                body.id,
                body.block_rescan.unwrap_or(true),
                false,
            )?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(rep)
        })
        .await;
    st.after_write(true).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

