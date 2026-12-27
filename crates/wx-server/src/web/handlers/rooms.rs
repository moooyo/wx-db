//! Status, rooms, directory, contacts, room media/members, tags, emoticons, solitaires, and friend requests.
use super::super::*;

const STATUS_CACHE_TTL: Duration = Duration::from_secs(60);

// ============================================================================
// Status (B-7 honest metrics)
// ============================================================================

pub(in crate::web) async fn api_status(State(st): State<Arc<WebState>>) -> Response {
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
                    st_bg.compute_status_summary(&db)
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
            let self_wxid = st
                .self_wxid_cache
                .read()
                .expect("self_wxid_cache read")
                .as_ref()
                .and_then(|(id, _)| id.clone());
            let enrich_configured = std::env::var("WX_DB_ENRICH_ENDPOINT")
                .ok()
                .is_some_and(|s| !s.trim().is_empty());
            let search_p50_ms = st.search_metrics.p50_ms();
            Json(serde_json::json!({
                "archive_uid": v.archive_uid,
                "account": v.account,
                "self_wxid": self_wxid,
                "messages": v.messages,
                "contacts": v.contacts,
                "blobs_present": v.blobs_present,
                "blobs_missing": v.blobs_missing,
                "blobs_purged": v.blobs_purged,
                "articles_total": v.articles_total,
                "articles_pending": v.articles_pending,
                "moments": v.moments,
                "emoticons": v.emoticons,
                "friend_requests": v.friend_requests,
                "solitaires": v.solitaires,
                "statements": v.statements,
                "index_dirty": v.index_dirty,
                "last_message_ts": v.last_message_ts,
                "last_ingest_ms": v.last_ingest_ms,
                "last_verify_ms": v.last_verify_ms,
                "last_backup_ms": v.last_backup_ms,
                "corrupt_blobs": v.corrupt_blobs,
                "search_p50_ms": search_p50_ms,
                "index": {
                    "state": index_state,
                    "dirty_count": v.index_dirty,
                },
                "enrich": {
                    "configured": enrich_configured,
                    "ocr_done": v.ocr_done,
                    "ocr_total": v.ocr_total,
                    "voice_done": v.voice_done,
                    "voice_total": v.voice_total,
                    "ffmpeg_available": st.ffmpeg_available,
                    "silk_decoder_available": st.silk_decoder_available,
                },
                "vector": st.vector_status(),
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
pub(in crate::web) struct RoomsParams {
    q: Option<String>,
    kind: Option<String>,
    pinned: Option<u8>,
    cursor: Option<usize>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_rooms(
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
pub(in crate::web) struct RoomPinBody {
    pinned: bool,
}

pub(in crate::web) async fn api_room_pin(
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
pub(in crate::web) struct DirectoryParams {
    q: Option<String>,
    kind: Option<String>,
    room: Option<String>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_directory(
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
pub(in crate::web) struct ContactParams {
    q: String,
    room: Option<String>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_contacts(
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

pub(in crate::web) async fn api_tags(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_tags() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
pub(in crate::web) struct RoomMediaParams {
    kind: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
    sender: Option<String>,
    /// Set `count=0` or `count=false` to skip `COUNT(*)` when the client fetches totals in
    /// parallel via `/api/rooms/{room_id}/media/senders`.
    count: Option<String>,
}

pub(in crate::web) async fn api_room_media(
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
pub(in crate::web) struct RoomMediaSendersParams {
    kind: Option<String>,
}

pub(in crate::web) async fn api_room_media_senders(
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

#[derive(Deserialize)]
pub(in crate::web) struct RoomCalendarParams {
    year: Option<i32>,
    tz: Option<i32>,
}

pub(in crate::web) async fn api_room_calendar(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
    AxumQuery(p): AxumQuery<RoomCalendarParams>,
) -> Response {
    run_read(st, move |_st, db| {
        match db.room_calendar(&room_id, p.year, p.tz.unwrap_or(0)) {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(in crate::web) async fn api_room_members(
    State(st): State<Arc<WebState>>,
    AxumPath(room_id): AxumPath<String>,
) -> Response {
    run_read(st, move |st, db| {
        let res = (|| -> Result<Vec<crate::db::RoomMemberRow>> {
            let mut members = db.list_room_members(&room_id)?;
            if members.is_empty()
                && !room_id.ends_with("@chatroom")
                && !room_id.ends_with("@im.chatroom")
            {
                if let Some(peer) = db.contact_profile(&room_id)? {
                    if peer.kind == "person" {
                        let peer_name = peer
                            .remark
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or(peer.nickname.as_deref().filter(|s| !s.trim().is_empty()))
                            .unwrap_or(&peer.handle)
                            .to_string();
                        members.push(crate::db::RoomMemberRow {
                            member_id: peer.handle,
                            display_name: peer_name,
                            room_nickname: None,
                            avatar_sha256: peer.avatar_sha256,
                            is_owner: false,
                        });
                        if let Some(self_id) = st.cached_self_wxid(db) {
                            if self_id != room_id {
                                let cmap = st.cached_contact_display_map(db);
                                let (self_name, self_avatar) = resolve_contact(&cmap, &self_id);
                                members.push(crate::db::RoomMemberRow {
                                    member_id: self_id,
                                    display_name: self_name,
                                    room_nickname: None,
                                    avatar_sha256: self_avatar,
                                    is_owner: false,
                                });
                            }
                        }
                    }
                }
            }
            Ok(members)
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

pub(in crate::web) async fn api_contact_profile(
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

pub(in crate::web) async fn api_emoticon_packages(State(st): State<Arc<WebState>>) -> Response {
    run_read(st, move |_st, db| match db.list_emoticon_packages() {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    })
    .await
}

#[derive(Deserialize)]
pub(in crate::web) struct EmoticonParams {
    package_id: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_emoticons(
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
pub(in crate::web) struct SolitaireParams {
    room: Option<String>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_solitaires(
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
pub(in crate::web) struct FriendRequestParams {
    limit: Option<usize>,
    direction: Option<String>, // in | out
    q: Option<String>,
}

pub(in crate::web) async fn api_friend_requests(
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
