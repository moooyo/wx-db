//! Full-text message search, aggregated counts/overview, and saved searches CRUD.
use super::super::*;

const FACET_TITLES_TOP_N: usize = 64;
const MAX_SEARCH_LIMIT: usize = 200;

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(in crate::web) struct WebSearchHit {
    #[serde(flatten)]
    hit: search::MessageHit,
    sender_name: String,
    sender_avatar: Option<String>,
    room_title: String,
    room_avatar: Option<String>,
}

#[derive(Deserialize)]
pub(in crate::web) struct SearchParams {
    q: Option<String>,
    room: Option<String>,
    sender: Option<String>,
    after: Option<i64>,
    before: Option<i64>,
    kind: Option<String>,
    tag: Option<String>,
    has_image: Option<bool>,
    same_image: Option<bool>,
    exclude: Option<String>,
    limit: Option<usize>,
    relevance: Option<bool>,
    cursor: Option<String>,
    facets: Option<bool>,
    mode: Option<String>,
    tz: Option<i32>,
}

fn finalize_message_facets(
    facets: &mut search::StructuredFacets,
    cmap: &HashMap<String, (String, Option<String>)>,
    include_titles: bool,
) -> HashMap<String, String> {
    // Exclude group chat handles from the sender facet (system messages store room_id as sender).
    facets
        .sender
        .retain(|k, _| !k.ends_with("@chatroom") && !k.ends_with("@im.chatroom"));
    let mut facet_titles: HashMap<String, String> = HashMap::new();
    if include_titles {
        let mut top_rooms: Vec<(&String, usize)> =
            facets.room.iter().map(|(k, &c)| (k, c)).collect();
        top_rooms.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
        for (k, _) in top_rooms.into_iter().take(FACET_TITLES_TOP_N) {
            facet_titles
                .entry(k.clone())
                .or_insert_with(|| resolve_contact(cmap, k).0);
        }
        let mut top_senders: Vec<(&String, usize)> =
            facets.sender.iter().map(|(k, &c)| (k, c)).collect();
        top_senders.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));
        for (k, _) in top_senders.into_iter().take(FACET_TITLES_TOP_N) {
            facet_titles
                .entry(k.clone())
                .or_insert_with(|| resolve_contact(cmap, k).0);
        }
    }
    facet_titles
}

fn count_message_query(
    db: &ArchiveDb,
    reader: Option<&SearchReader>,
    q: &MessageSearchQuery,
) -> usize {
    if let Some(rd) = reader {
        rd.count_messages_with_db(db, q).unwrap_or(0)
    } else if q.text.trim().is_empty() {
        db.filter_messages(q).map(|r| r.total).unwrap_or(0)
    } else {
        0
    }
}

fn count_image_messages(
    db: &ArchiveDb,
    reader: Option<&SearchReader>,
    base_q: &MessageSearchQuery,
) -> usize {
    let explicit_kind = base_q
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit_kind.is_some() && explicit_kind != Some("ocr") {
        return 0;
    }
    let mut img_q = base_q.clone();
    if base_q.text.trim().is_empty() {
        img_q.kind = None;
        img_q.has_image = true;
    } else {
        img_q.kind = Some("ocr".into());
    }
    count_message_query(db, reader, &img_q)
}

fn count_file_messages(
    db: &ArchiveDb,
    reader: Option<&SearchReader>,
    base_q: &MessageSearchQuery,
) -> usize {
    let explicit_kind = base_q
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if explicit_kind.is_some() && explicit_kind != Some("file") {
        return 0;
    }
    let mut file_q = base_q.clone();
    file_q.kind = Some("file".into());
    count_message_query(db, reader, &file_q)
}

fn count_moments_matches(
    db: &ArchiveDb,
    text: &str,
    sender: Option<&str>,
    tag: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
    mode: search::SearchMode,
) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(author) = sender.map(str::trim).filter(|s| !s.is_empty()) {
            binds.push(author.to_string().into());
            conds.push(format!("m.author = ?{}", binds.len()));
        }
        if let Some(a) = after {
            binds.push(a.into());
            conds.push(format!("m.posted_ts >= ?{}", binds.len()));
        }
        if let Some(b) = before {
            binds.push(b.into());
            conds.push(format!("m.posted_ts < ?{}", binds.len()));
        }
        if let Some(tf) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            binds.push(tf.to_string().into());
            conds.push(format!(
                "m.id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.tag = ?{})",
                binds.len()
            ));
        }
        let where_sql = if conds.is_empty() {
            "1=1".to_string()
        } else {
            conds.join(" AND ")
        };
        db.conn()
            .query_row(
                &format!("SELECT COUNT(*) FROM moments m WHERE {where_sql}"),
                rusqlite::params_from_iter(binds.iter()),
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize
    } else {
        search::count_moments_fts(
            db,
            &MomentSearchQuery {
                text: text.to_string(),
                author: sender
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                tag: tag
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                after,
                before,
                cursor: None,
                limit: 0,
                relevance: false,
                mode,
                tz_offset_mins: 0,
            },
        )
        .unwrap_or(0)
    }
}

fn count_articles_matches(
    db: &ArchiveDb,
    text: &str,
    tag: Option<&str>,
    after: Option<i64>,
    before: Option<i64>,
    mode: search::SearchMode,
) -> usize {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(a) = after {
            binds.push(a.into());
            conds.push(format!(
                "COALESCE(a.published_ts, a.updated_ms / 1000) >= ?{}",
                binds.len()
            ));
        }
        if let Some(b) = before {
            binds.push(b.into());
            conds.push(format!(
                "COALESCE(a.published_ts, a.updated_ms / 1000) < ?{}",
                binds.len()
            ));
        }
        if let Some(tf) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            binds.push(tf.to_string().into());
            conds.push(format!(
                "a.id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'article' AND et.tag = ?{})",
                binds.len()
            ));
        }
        let where_sql = if conds.is_empty() {
            "1=1".to_string()
        } else {
            conds.join(" AND ")
        };
        db.conn()
            .query_row(
                &format!("SELECT COUNT(*) FROM articles a WHERE {where_sql}"),
                rusqlite::params_from_iter(binds.iter()),
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize
    } else {
        search::count_articles_fts(
            db,
            &ArticleSearchQuery {
                text: text.to_string(),
                publisher: None,
                state: None,
                tag: tag
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                after,
                before,
                cursor: None,
                limit: 0,
                relevance: false,
                mode,
                tz_offset_mins: 0,
            },
        )
        .unwrap_or(0)
    }
}

fn count_ledger_matches(
    st: &WebState,
    db: &ArchiveDb,
    contact_ms: i64,
    trimmed_q: &str,
    after: Option<i64>,
    before: Option<i64>,
) -> usize {
    let cached_tr = st.cached_transfers_at(db, contact_ms).ok();
    #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
    let mut cnt = cached_tr
        .as_deref()
        .map(|entries| count_matching_transfers(entries, trimmed_q, after, before))
        .unwrap_or(0);
    #[cfg(feature = "ledger")]
    if let Ok(rep) = st.cached_ledger_report(db) {
        let q_low = trimmed_q.to_lowercase();
        let entry_matches = rep
            .confirmed_settlements
            .iter()
            .filter(|s| {
                if let Some(a) = after {
                    if s.occurred_at.is_none_or(|ts| ts < a) {
                        return false;
                    }
                }
                if let Some(b) = before {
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
        cnt += entry_matches;
    }
    cnt
}

pub(super) fn resolve_search_mode_and_relevance(
    mode_param: Option<&str>,
    relevance_param: Option<bool>,
    text: &str,
    same_image: bool,
) -> (search::SearchMode, bool) {
    if same_image {
        return (search::SearchMode::Exact, false);
    }
    let mode = search::SearchMode::parse_api(mode_param);
    let relevance = match relevance_param {
        Some(explicit) => explicit,
        None => {
            mode == search::SearchMode::Smart
                && !text.trim().is_empty()
                && crate::lexical::query_has_unquoted_clauses(text)
        }
    };
    (mode, relevance)
}

pub(in crate::web) async fn api_search(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    let text = p.q.unwrap_or_default();
    let same_image = p.same_image.unwrap_or(false);
    let (mode, relevance) =
        resolve_search_mode_and_relevance(p.mode.as_deref(), p.relevance, &text, same_image);
    // Compute query embedding BEFORE leasing a SQLite ReadPool connection.
    let query_vec = st
        .embed_query_if_ready(&text, mode, relevance, same_image)
        .await;

    run_read(st, move |st, db| {
        let skip_facets = p.facets == Some(false);
        let contact_ms = WebState::contacts_latest_ms(db);
        let q = MessageSearchQuery {
            text: text.clone(),
            room: p.room,
            sender: p.sender,
            after: p.after,
            before: p.before,
            kind: p.kind,
            tag: p.tag,
            has_image: p.has_image.unwrap_or(false),
            same_image,
            exclude: p.exclude,
            limit: match p.limit {
                None | Some(0) => 30,
                Some(n) => n.min(MAX_SEARCH_LIMIT),
            },
            relevance,
            cursor: p.cursor,
            skip_facets,
            mode,
            tz_offset_mins: p.tz.unwrap_or(0),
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
            let result = super::hybrid::search_messages_hybrid(
                st,
                db,
                reader,
                &q,
                query_vec.as_deref().map(Vec::as_slice),
                ord_maps.as_deref(),
                Some(&mut on_full),
            );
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
                let facet_titles = finalize_message_facets(&mut v.facets, &cmap, !skip_facets);
                let hits = hydrate_search_hits(v.hits, &cmap);
                Json(serde_json::json!({
                    "total": v.total,
                    "hits": hits,
                    "facets": v.facets,
                    "facet_titles": facet_titles,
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

pub(in crate::web) async fn api_search_counts(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    run_read(st, move |st, db| {
        let text = p.q.unwrap_or_default();
        let trimmed = text.trim();
        let same_image = p.same_image.unwrap_or(false);
        let (mode, _) = resolve_search_mode_and_relevance(
            p.mode.as_deref(),
            Some(false),
            &text,
            same_image,
        );
        let contact_ms = WebState::contacts_latest_ms(db);

        let tag_filter = p
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let base_q = MessageSearchQuery {
            text: text.clone(),
            room: p.room.clone(),
            sender: p.sender.clone(),
            after: p.after,
            before: p.before,
            kind: p.kind.clone(),
            tag: tag_filter.clone(),
            has_image: p.has_image.unwrap_or(false),
            same_image,
            exclude: p.exclude.clone(),
            limit: 1,
            relevance: false,
            cursor: None,
            skip_facets: true,
            mode,
            tz_offset_mins: p.tz.unwrap_or(0),
        };

        // 1. Messages, Images, Files counts (prefer Tantivy for both text and filter-only queries)
        st.refresh_search();
        let (messages, images, files) = {
            let guard = st.search.read().expect("search read lock");
            let reader = guard.as_ref();
            if reader.is_none() && !trimmed.is_empty() {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            }
            (
                count_message_query(db, reader, &base_q),
                count_image_messages(db, reader, &base_q),
                count_file_messages(db, reader, &base_q),
            )
        };

        let chat_only = p.room.as_deref().is_some_and(|s| !s.trim().is_empty())
            || p.kind.as_deref().is_some_and(|s| !s.trim().is_empty())
            || p.has_image.unwrap_or(false)
            || same_image;
        let has_sender = p.sender.as_deref().is_some_and(|s| !s.trim().is_empty());

        // 2. Contacts count (chat-only filters, sender, and tags do not apply to contacts)
        let contacts = if chat_only || has_sender || tag_filter.is_some() {
            0
        } else {
            let cidx = st.get_contacts(db, Some(contact_ms));
            let dir = cidx.search_directory(trimmed, None, p.room.as_deref(), 200);
            dir.people.len() + dir.rooms.len()
        };

        // 3. Moments & Articles counts
        let (moments, articles) = if chat_only {
            (0, 0)
        } else {
            let mom = count_moments_matches(
                db,
                &text,
                p.sender.as_deref(),
                tag_filter.as_deref(),
                p.after,
                p.before,
                mode,
            );
            let art = if has_sender {
                0
            } else {
                count_articles_matches(db, &text, tag_filter.as_deref(), p.after, p.before, mode)
            };
            (mom, art)
        };

        // 4. Ledger count (chat-only filters, sender, and tags do not apply to ledger entries/transfers)
        let ledger_cnt = if chat_only || has_sender || tag_filter.is_some() {
            0
        } else {
            count_ledger_matches(st, db, contact_ms, trimmed, p.after, p.before)
        };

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
pub(in crate::web) async fn api_search_overview(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<SearchParams>,
) -> Response {
    let text = p.q.unwrap_or_default();
    let same_image = p.same_image.unwrap_or(false);
    let (mode, relevance) =
        resolve_search_mode_and_relevance(p.mode.as_deref(), p.relevance, &text, same_image);
    // Single cached query embedding reused across Messages, Images (OCR), Articles, and Moments.
    let query_vec = st
        .embed_query_if_ready(&text, mode, relevance, same_image)
        .await;

    run_read(st, move |st, db| {
        let trimmed = text.trim();
        let qv_slice = query_vec.as_deref().map(Vec::as_slice);
        let contact_ms = WebState::contacts_latest_ms(db);
        let cmap = st.cached_contact_display_map_at(db, contact_ms);

        let tag_filter = p
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let chat_only = p.room.as_deref().is_some_and(|s| !s.trim().is_empty())
            || p.kind.as_deref().is_some_and(|s| !s.trim().is_empty())
            || p.has_image.unwrap_or(false)
            || same_image;
        let has_sender = p.sender.as_deref().is_some_and(|s| !s.trim().is_empty());

        let tz_offset_mins = p.tz.unwrap_or(0);
        let tz_secs = i64::from(tz_offset_mins.clamp(-840, 840)) * 60;
        let want_facets = p.facets == Some(true);

        let base_q = MessageSearchQuery {
            text: text.clone(),
            room: p.room.clone(),
            sender: p.sender.clone(),
            after: p.after,
            before: p.before,
            kind: p.kind.clone(),
            tag: tag_filter.clone(),
            has_image: p.has_image.unwrap_or(false),
            same_image,
            exclude: p.exclude.clone(),
            limit: 6,
            relevance,
            cursor: None,
            skip_facets: !want_facets,
            mode,
            tz_offset_mins,
        };

        let explicit_kind = p
            .kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let allow_img = explicit_kind.is_none() || explicit_kind == Some("ocr");
        let allow_file = explicit_kind.is_none() || explicit_kind == Some("file");

        let mut img_q = base_q.clone();
        img_q.limit = 4;
        img_q.skip_facets = true;
        if trimmed.is_empty() {
            img_q.kind = None;
            img_q.has_image = true;
        } else {
            img_q.kind = Some("ocr".into());
        }

        let mut file_q = base_q.clone();
        file_q.limit = 4;
        file_q.skip_facets = true;
        file_q.kind = Some("file".into());

        let mom_search_q = MomentSearchQuery {
            text: text.clone(),
            author: p.sender.clone(),
            tag: tag_filter.clone(),
            after: p.after,
            before: p.before,
            cursor: None,
            limit: 4,
            relevance,
            mode,
            tz_offset_mins,
        };
        let art_search_q = ArticleSearchQuery {
            text: text.clone(),
            publisher: None,
            state: None,
            tag: tag_filter.clone(),
            after: p.after,
            before: p.before,
            cursor: None,
            limit: 4,
            relevance,
            mode,
            tz_offset_mins,
        };

        // Single-pass vector prefetch across all active overview domains (messages, OCR images,
        // moments, articles) instead of scanning the vector store four independent times.
        let overview_vecs = if tag_filter.is_none() && !trimmed.is_empty() {
            qv_slice.and_then(|qv| {
                super::hybrid::prefetch_overview_vectors(
                    st,
                    qv,
                    &base_q,
                    allow_img.then_some(&img_q),
                    (!chat_only).then_some(&mom_search_q),
                    (!chat_only && !has_sender).then_some(&art_search_q),
                )
            })
        } else {
            None
        };
        let (msg_vec_hits, img_vec_hits, mom_vec_hits, art_vec_hits) = match overview_vecs {
            Some(ov) => (
                Some(ov.messages),
                Some(ov.images),
                Some(ov.moments),
                Some(ov.articles),
            ),
            None => (None, None, None, None),
        };

        // 1. Messages, Images, Files previews + exact totals (prefer Tantivy even for empty-text filters)
        st.refresh_search();
        let ord_maps = if want_facets {
            Some(st.cached_ord_maps_at(db, contact_ms))
        } else {
            None
        };
        let (mut msg_res, img_res, file_res) = {
            let empty_res = || search::MessageSearchResponse {
                total: 0,
                facets: Default::default(),
                hits: vec![],
                next_cursor: None,
                fallback: false,
            };
            let guard = st.search.read().expect("search read lock");
            if let Some(reader) = guard.as_ref() {
                let mut on_full = |full: &search::OrdMaps| {
                    st.store_complete_ord_maps(contact_ms, full);
                };
                let on_full_cb: Option<&mut dyn FnMut(&search::OrdMaps)> = if want_facets {
                    Some(&mut on_full as &mut dyn FnMut(&search::OrdMaps))
                } else {
                    None
                };
                let m = super::hybrid::search_messages_hybrid_with_vec_hits(
                    st,
                    db,
                    reader,
                    &base_q,
                    qv_slice,
                    msg_vec_hits,
                    ord_maps.as_deref(),
                    on_full_cb,
                )
                .unwrap_or_else(|_| empty_res());
                let i = if allow_img {
                    super::hybrid::search_messages_hybrid_with_vec_hits(
                        st, db, reader, &img_q, qv_slice, img_vec_hits, None, None,
                    )
                    .unwrap_or_else(|_| empty_res())
                } else {
                    empty_res()
                };
                let f = if allow_file {
                    reader
                        .search_messages_with_maps(db, &file_q, None, None)
                        .unwrap_or_else(|_| empty_res())
                } else {
                    empty_res()
                };
                (m, i, f)
            } else if trimmed.is_empty() {
                let m = db.filter_messages(&base_q).unwrap_or_else(|_| empty_res());
                let i = if allow_img {
                    db.filter_messages(&img_q).unwrap_or_else(|_| empty_res())
                } else {
                    empty_res()
                };
                let f = if allow_file {
                    db.filter_messages(&file_q).unwrap_or_else(|_| empty_res())
                } else {
                    empty_res()
                };
                (m, i, f)
            } else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "search index unavailable; run rebuild",
                )
                    .into_response();
            }
        };
        let msg_facet_titles = finalize_message_facets(&mut msg_res.facets, &cmap, want_facets);

        // 2. Contacts / Directory
        let (contacts_cnt, dir_preview) = if chat_only || has_sender || tag_filter.is_some() {
            (0, serde_json::json!({ "people": [], "rooms": [] }))
        } else {
            let cidx = st.get_contacts(db, Some(contact_ms));
            let full = cidx.search_directory(trimmed, None, p.room.as_deref(), 200);
            let cnt = full.people.len() + full.rooms.len();
            let people: Vec<_> = full.people.into_iter().take(30).collect();
            let rooms: Vec<_> = full.rooms.into_iter().take(30).collect();
            (cnt, serde_json::json!({ "people": people, "rooms": rooms }))
        };

        // 3. Moments preview (limit 4) + total + month_facets
        let (mom_total, mom_hits, mom_months, mom_cursor, mom_fallback) = if chat_only {
            (0, Vec::new(), Default::default(), None::<String>, false)
        } else if trimmed.is_empty() {
            let total: usize = db
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM moments m
                     WHERE (?1 IS NULL OR m.author = ?1)
                       AND (?2 IS NULL OR m.posted_ts >= ?2)
                       AND (?3 IS NULL OR m.posted_ts < ?3)
                       AND (?4 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?4))",
                    rusqlite::params![p.sender.as_deref(), p.after, p.before, tag_filter.as_deref()],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let mut mfacets: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
            if let Ok(mut ms) = db.conn().prepare(
                "SELECT strftime('%Y-%m', m.posted_ts + ?3, 'unixepoch') AS ym, COUNT(*)
                 FROM moments m
                 WHERE (?1 IS NULL OR m.author = ?1)
                   AND (?2 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?2))
                 GROUP BY ym",
            ) {
                if let Ok(mut mr) = ms.query(rusqlite::params![p.sender.as_deref(), tag_filter.as_deref(), tz_secs]) {
                    while let Ok(Some(r)) = mr.next() {
                        if let (Ok(Some(ym)), Ok(c)) = (r.get::<_, Option<String>>(0), r.get::<_, i64>(1)) {
                            mfacets.insert(ym, c.max(0) as usize);
                        }
                    }
                }
            }
            let mut raw_hits = Vec::new();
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
                   AND (?4 IS NULL OR EXISTS (SELECT 1 FROM entity_tags et WHERE et.entity_kind = 'moment' AND et.entity_id = m.id AND et.tag = ?4))
                 ORDER BY m.posted_ts DESC, m.id DESC
                 LIMIT 4",
            ) {
                if let Ok(mut rows) = stmt.query(rusqlite::params![
                    p.sender.as_deref(),
                    p.after,
                    p.before,
                    tag_filter.as_deref()
                ]) {
                    while let Ok(Some(r)) = rows.next() {
                        if let (Ok(id), Ok(tid), Ok(author), Ok(author_name), Ok(posted_ts)) = (
                            r.get(0),
                            r.get(1),
                            r.get(2),
                            r.get(3),
                            r.get(5),
                        ) {
                            raw_hits.push(MomentRow {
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
                                article_id: None,
                                cover_sha256: None,
                            });
                        }
                    }
                }
            }
            let _ = db.hydrate_moment_articles(&mut raw_hits);
            let hits = raw_hits
                .into_iter()
                .map(|m| super::moments::enrich_moment(m, &cmap))
                .collect();
            (total, hits, mfacets, None::<String>, false)
        } else {
            match super::hybrid::search_moments_hybrid_with_vec_hits(
                st,
                db,
                &mom_search_q,
                qv_slice,
                mom_vec_hits,
            ) {
                Ok((v, sem_ids)) => (
                    v.total,
                    v.hits
                        .into_iter()
                        .map(|m| {
                            let is_sem = sem_ids.contains(&m.id);
                            let mut row = super::moments::enrich_moment(m, &cmap);
                            row.semantic = is_sem;
                            row
                        })
                        .collect(),
                    v.month_facets,
                    v.next_cursor,
                    v.fallback,
                ),
                Err(_) => (0, Vec::new(), Default::default(), None, false),
            }
        };

        // 4. Articles preview (limit 4) + total + month_facets
        let (art_total, art_hits, art_months, art_cursor, art_fallback) = if chat_only || has_sender {
            (0, Vec::new(), Default::default(), None::<String>, false)
        } else if trimmed.is_empty() {
            let mut art_conds: Vec<String> = Vec::new();
            let mut art_binds: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(after) = p.after {
                art_binds.push(after.into());
                art_conds.push(format!(
                    "COALESCE(published_ts, updated_ms / 1000) >= ?{}",
                    art_binds.len()
                ));
            }
            if let Some(before) = p.before {
                art_binds.push(before.into());
                art_conds.push(format!(
                    "COALESCE(published_ts, updated_ms / 1000) < ?{}",
                    art_binds.len()
                ));
            }
            if let Some(ref tf) = tag_filter {
                art_binds.push(tf.clone().into());
                art_conds.push(format!(
                    "id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'article' AND et.tag = ?{})",
                    art_binds.len()
                ));
            }
            let art_where = if art_conds.is_empty() {
                "1=1".to_string()
            } else {
                art_conds.join(" AND ")
            };
            let total: usize = db
                .conn()
                .query_row(
                    &format!("SELECT COUNT(*) FROM articles WHERE {art_where}"),
                    rusqlite::params_from_iter(art_binds.iter()),
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
                .max(0) as usize;
            let mut afacets: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
            let (facet_where, facet_binds): (String, Vec<rusqlite::types::Value>) =
                if let Some(ref tf) = tag_filter {
                    (
                        "id IN (SELECT et.entity_id FROM entity_tags et WHERE et.entity_kind = 'article' AND et.tag = ?1)".to_string(),
                        vec![tf.clone().into()],
                    )
                } else {
                    ("1=1".to_string(), Vec::new())
                };
            if let Ok(mut ms) = db.conn().prepare(&format!(
                "SELECT COALESCE(published_ts, updated_ms / 1000) FROM articles WHERE {facet_where}"
            )) {
                if let Ok(mut mr) = ms.query(rusqlite::params_from_iter(facet_binds.iter())) {
                    let mut ym_counts: std::collections::BTreeMap<(i32, u32), usize> =
                        std::collections::BTreeMap::new();
                    while let Ok(Some(r)) = mr.next() {
                        if let Ok(Some(ts)) = r.get::<_, Option<i64>>(0) {
                            let (y, m, _) = crate::db::civil_from_unix_secs(ts.saturating_add(tz_secs));
                            *ym_counts.entry((y, m)).or_insert(0) += 1;
                        }
                    }
                    for ((y, m), cnt) in ym_counts {
                        afacets.insert(format!("{y:04}-{m:02}"), cnt);
                    }
                }
            }
            let mut hits = Vec::new();
            if let Ok(mut stmt) = db.conn().prepare(&format!(
                "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts,
                        capture_state,
                        (SELECT blob_sha256 FROM article_assets WHERE article_id = articles.id ORDER BY url ASC LIMIT 1),
                        (SELECT last_error FROM article_fetch_state WHERE article_id = articles.id)
                 FROM articles
                 WHERE {art_where}
                 ORDER BY COALESCE(published_ts, updated_ms / 1000) DESC, id DESC
                 LIMIT 4"
            )) {
                if let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(art_binds.iter())) {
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
                                cover_sha256: r.get(7).ok().flatten(),
                                failure_reason: r.get(8).ok().flatten(),
                                snippets: vec![],
                                semantic: false,
                            });
                        }
                    }
                }
            }
            (total, hits, afacets, None::<String>, false)
        } else {
            match super::hybrid::search_articles_hybrid_with_vec_hits(
                st,
                db,
                &art_search_q,
                qv_slice,
                art_vec_hits,
            ) {
                Ok(v) => (v.total, v.hits, v.month_facets, v.next_cursor, v.fallback),
                Err(_) => (0, Vec::new(), Default::default(), None, false),
            }
        };

        // 5. Transfers (limit 20) + Ledger settlements (limit 20) + total + month_facets
        let q_low = trimmed.to_lowercase();
        let mut transfer_items: Vec<WebTransferRow> = Vec::new();
        let mut transfer_total = 0usize;
        let mut ledger_months: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        if !chat_only && !has_sender && tag_filter.is_none() {
            if let Ok(entries) = st.cached_transfers_at(db, contact_ms) {
                for e in entries.iter() {
                    if e.direction == "other" {
                        continue;
                    }
                    if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
                        continue;
                    }
                    let ts = e.row.begin_ts.unwrap_or(0);
                    if let Some(m) =
                        crate::lexical::unix_secs_to_month_string_with_tz(ts, tz_offset_mins)
                    {
                        *ledger_months.entry(m).or_default() += 1;
                    }
                    if p.after.is_some_and(|a| ts < a) || p.before.is_some_and(|b| ts >= b) {
                        continue;
                    }
                    transfer_total += 1;
                    if transfer_items.len() < 20 {
                        transfer_items.push(e.to_web_row());
                    }
                }
            }
        }

        #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
        let mut ledger_entries: Vec<serde_json::Value> = Vec::new();
        #[cfg_attr(not(feature = "ledger"), allow(unused_mut))]
        let mut ledger_entries_total = 0usize;
        #[cfg(feature = "ledger")]
        if !chat_only && !has_sender && tag_filter.is_none() {
            if let Ok(rep) = st.cached_ledger_report(db) {
                for s in &rep.confirmed_settlements {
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
                    if let Some(ts) = s.occurred_at {
                        if let Some(m) =
                            wx_ledger::unix_secs_to_month_with_offset(ts, s.source_tz_offset)
                        {
                            *ledger_months.entry(m).or_default() += 1;
                        }
                    }
                    if p.after.is_some_and(|a| s.occurred_at.is_none_or(|ts| ts < a))
                        || p.before.is_some_and(|b| s.occurred_at.is_none_or(|ts| ts >= b))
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
            "mode": mode.as_str(),
            "counts": counts,
            "messages": {
                "total": msg_res.total,
                "hits": hydrate_search_hits(msg_res.hits, &cmap),
                "facets": msg_res.facets,
                "facet_titles": msg_facet_titles,
                "next_cursor": msg_res.next_cursor,
                "fallback": msg_res.fallback,
            },
            "directory": dir_preview,
            "images": {
                "total": img_res.total,
                "hits": hydrate_search_hits(img_res.hits, &cmap),
                "facets": img_res.facets,
                "facet_titles": serde_json::json!({}),
                "next_cursor": img_res.next_cursor,
                "fallback": img_res.fallback,
            },
            "files": {
                "total": file_res.total,
                "hits": hydrate_search_hits(file_res.hits, &cmap),
                "facets": file_res.facets,
                "facet_titles": serde_json::json!({}),
                "next_cursor": file_res.next_cursor,
                "fallback": file_res.fallback,
            },
            "moments": {
                "total": mom_total,
                "hits": mom_hits,
                "month_facets": mom_months,
                "next_cursor": mom_cursor,
                "fallback": mom_fallback,
            },
            "articles": {
                "total": art_total,
                "hits": art_hits,
                "month_facets": art_months,
                "next_cursor": art_cursor,
                "fallback": art_fallback,
            },
            "ledger": {
                "transfers": transfer_items,
                "entries": ledger_entries,
                "month_facets": ledger_months,
            },
        }))
        .into_response()
    })
    .await
}

fn count_matching_transfers(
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

const VALID_SAVED_SCOPES: [&str; 8] = [
    "all", "messages", "contacts", "images", "files", "moments", "articles", "ledger",
];

fn normalize_and_validate_saved_scope(
    raw: Option<String>,
) -> std::result::Result<Option<String>, &'static str> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if VALID_SAVED_SCOPES.contains(&trimmed) {
        Ok(Some(trimmed.to_string()))
    } else {
        Err("invalid saved search scope")
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub(in crate::web) struct SavedSearchFilters {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    after: Option<i64>,
    #[serde(default)]
    before: Option<i64>,
    #[serde(default)]
    has_image: Option<bool>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

fn count_saved_search_new_matches(
    st: &WebState,
    db: &ArchiveDb,
    reader: Option<&SearchReader>,
    contact_ms: i64,
    q_text: &str,
    filters: &SavedSearchFilters,
    after_ts: i64,
) -> usize {
    if filters.before.is_some_and(|b| after_ts >= b) {
        return 0;
    }
    let trimmed = q_text.trim();
    let room = filters
        .room
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sender = filters
        .sender
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let kind = filters
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let tag = filters
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let has_image = filters.has_image.unwrap_or(false);
    let chat_only = room.is_some() || kind.is_some() || has_image;
    let has_sender = sender.is_some();
    let exclude_str = if filters.exclude.is_empty() {
        None
    } else {
        Some(filters.exclude.join(" "))
    };
    let after_bound = Some(after_ts);
    let mode = search::SearchMode::Smart;
    let mq = MessageSearchQuery {
        text: q_text.to_string(),
        room: room.map(str::to_string),
        sender: sender.map(str::to_string),
        after: after_bound,
        before: filters.before,
        kind: kind.map(str::to_string),
        tag: tag.map(str::to_string),
        has_image,
        same_image: false,
        exclude: exclude_str,
        limit: 1,
        relevance: false,
        cursor: None,
        skip_facets: true,
        mode,
        tz_offset_mins: 0,
    };

    let scope = filters
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    match scope {
        "messages" => count_message_query(db, reader, &mq),
        "images" => count_image_messages(db, reader, &mq),
        "files" => count_file_messages(db, reader, &mq),
        "moments" => {
            if chat_only {
                0
            } else {
                count_moments_matches(db, q_text, sender, tag, after_bound, filters.before, mode)
            }
        }
        "articles" => {
            if chat_only || has_sender {
                0
            } else {
                count_articles_matches(db, q_text, tag, after_bound, filters.before, mode)
            }
        }
        "ledger" => {
            if chat_only || has_sender || tag.is_some() {
                0
            } else {
                count_ledger_matches(st, db, contact_ms, trimmed, after_bound, filters.before)
            }
        }
        "contacts" => 0,
        _ => {
            let mut total = count_message_query(db, reader, &mq);
            if !chat_only {
                total = total.saturating_add(count_moments_matches(
                    db,
                    q_text,
                    sender,
                    tag,
                    after_bound,
                    filters.before,
                    mode,
                ));
                if !has_sender {
                    total = total.saturating_add(count_articles_matches(
                        db,
                        q_text,
                        tag,
                        after_bound,
                        filters.before,
                        mode,
                    ));
                    if tag.is_none() {
                        total = total.saturating_add(count_ledger_matches(
                            st,
                            db,
                            contact_ms,
                            trimmed,
                            after_bound,
                            filters.before,
                        ));
                    }
                }
            }
            total
        }
    }
}

pub(in crate::web) async fn api_saved_searches_list(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |st, db| {
        let rows = match db.list_saved_searches() {
            Ok(r) => r,
            Err(e) => return err_resp(e),
        };
        let contact_ms = WebState::contacts_latest_ms(db);
        st.refresh_search();
        let guard = st.search.read().expect("search read lock");
        let reader = guard.as_ref();

        let out: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|row| {
                let filters: SavedSearchFilters =
                    serde_json::from_str(&row.filters_json).unwrap_or_default();
                let next_ts = row.last_seen_ts.saturating_add(1);
                let after_ts = filters.after.map(|a| a.max(next_ts)).unwrap_or(next_ts);
                let new_count = count_saved_search_new_matches(
                    st, db, reader, contact_ms, &row.q, &filters, after_ts,
                );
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
pub(in crate::web) struct SavedSearchCreateBody {
    name: String,
    #[serde(default)]
    q: String,
    #[serde(default)]
    filters: SavedSearchFilters,
}

pub(in crate::web) async fn api_saved_searches_create(
    State(st): State<Arc<WebState>>,
    Json(mut body): Json<SavedSearchCreateBody>,
) -> Response {
    match normalize_and_validate_saved_scope(body.filters.scope.take()) {
        Ok(scope) => body.filters.scope = scope,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    }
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
pub(in crate::web) struct SavedSearchUpdateBody {
    name: Option<String>,
    last_seen_ts: Option<i64>,
}

pub(in crate::web) async fn api_saved_searches_update(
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

pub(in crate::web) async fn api_saved_searches_delete(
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
