//! HTTP API handlers and shared contact/transfer formatting helpers for `wx-db web`.
use std::collections::HashMap;

mod articles;
mod hybrid;
mod messages;
mod moments;
mod mutations;
mod rooms;
mod search;

pub(super) use articles::{
    api_article_import_mhtml, api_article_read, api_article_refetch, api_article_search,
};
pub(super) use messages::{
    api_blob_refs, api_blob_refs_batch, api_message_context, api_message_get, api_room_messages,
};
#[cfg(all(test, feature = "ts"))]
pub(super) use messages::{WebMessageRow, WebMessageTransferInfo};
pub(super) use moments::{
    api_moment_notifications, api_moments, api_moments_search, api_moments_stats,
};
pub(super) use mutations::{api_annotate, api_blob, api_purge_blob, api_purge_record};
pub(super) use rooms::{
    api_contact_profile, api_contacts, api_directory, api_emoticon_packages, api_emoticons,
    api_friend_requests, api_room_calendar, api_room_media, api_room_media_senders,
    api_room_members, api_room_pin, api_rooms, api_solitaires, api_status, api_tags,
};
pub(super) use search::{
    api_saved_searches_create, api_saved_searches_delete, api_saved_searches_list,
    api_saved_searches_update, api_search, api_search_counts, api_search_overview,
};
#[cfg(all(test, feature = "ts"))]
pub(super) use search::WebSearchHit;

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
