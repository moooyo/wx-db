//! Room messages, message lookup/context, blob reference queries, and message hydration.
use super::super::*;

const MAX_BLOB_REFS_BATCH: usize = 64;

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(in crate::web) struct WebMessageTransferInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    payer_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receiver_name: Option<String>,
    payer_is_self: bool,
    receiver_is_self: bool,
    direction: &'static str,
    status_text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pay_subtype: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(in crate::web) struct WebMessageRow {
    #[serde(flatten)]
    msg: MessageRow,
    sender_name: String,
    sender_avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer_info: Option<WebMessageTransferInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sticker_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_preview: Option<crate::db::ReplyPreview>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    articles: Vec<crate::db::MessageArticleRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rich: Option<wx_protocol::RichPayload>,
}

#[derive(Deserialize)]
pub(in crate::web) struct ContextParams {
    before: Option<usize>,
    after: Option<usize>,
}

fn hydrate_web_messages(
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

#[allow(clippy::too_many_arguments)]
fn enrich_messages(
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

pub(in crate::web) async fn api_message_get(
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

pub(in crate::web) async fn api_message_context(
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
pub(in crate::web) struct RoomMsgParams {
    sender: Option<String>,
    before_ts: Option<i64>,
    before_seq: Option<i64>,
    before_id: Option<i64>,
    after_ts: Option<i64>,
    after_seq: Option<i64>,
    after_id: Option<i64>,
    around: Option<i64>,
    limit: Option<usize>,
}

pub(in crate::web) async fn api_room_messages(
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

pub(in crate::web) async fn api_blob_refs(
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
pub(in crate::web) struct BlobRefsBatchBody {
    shas: Vec<String>,
}

pub(in crate::web) async fn api_blob_refs_batch(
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
