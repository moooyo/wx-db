//! Auxiliary WeChat database extractors (contacts, avatars, sessions, emoticons, transfers,
//! friend requests, moment notifications, solitaires, and hardlinks).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use anyhow::Result;
use rusqlite::Connection;

use wx_protocol::{
    sha256_bytes, ContactInput, EmoticonInput, EmoticonPackageInput, FriendRequestInput,
    IngestRecord, MomentNotificationInput, RoomMembersInput, SessionMetaInput, SolitaireInput,
    TransferInput,
};

use crate::wechat::normalize::{
    classify_contact_kind, column_exists, is_safe_single_path_component, md5_hex,
    path_stays_within_root, proto_fields, table_exists, ProtoVal,
};

pub(super) fn extract_contacts(
    conn: &Connection,
    avatars_by_user: &HashMap<String, String>,
    md5_to_room: &mut HashMap<String, String>,
    label_names: &mut HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "contact")? {
        return Ok(());
    }

    // Load friend label dictionary (`contact_label`).
    if table_exists(conn, "contact_label")? {
        if let Ok(mut stmt) = conn.prepare("SELECT label_id_, label_name_ FROM contact_label") {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let lid: String = match r.get_ref(0) {
                        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        _ => continue,
                    };
                    if let Ok(name) = r.get::<_, String>(1) {
                        let clean = name.trim();
                        if !clean.is_empty() {
                            label_names.insert(lid, clean.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut room_member_nicks: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut room_nick_lookup: HashMap<(String, String), String> = HashMap::new();
    let mut room_owners: HashMap<String, String> = HashMap::new();
    if table_exists(conn, "chat_room")? {
        let has_owner = column_exists(conn, "chat_room", "owner")?;
        let sql = if has_owner {
            "SELECT username, owner, ext_buffer FROM chat_room"
        } else {
            "SELECT username, NULL, ext_buffer FROM chat_room"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get(0)?;
            md5_to_room.insert(md5_hex(&room), room.clone());
            if let Ok(Some(owner)) = r.get::<_, Option<String>>(1) {
                if !owner.is_empty() {
                    room_owners.insert(room.clone(), owner);
                }
            }
            if let Ok(Some(buf)) = r.get::<_, Option<Vec<u8>>>(2) {
                for (member, disp) in parse_room_data_proto(&buf) {
                    if !disp.is_empty() {
                        room_nick_lookup.insert((room.clone(), member.clone()), disp.clone());
                        room_member_nicks
                            .entry(member)
                            .or_default()
                            .push((room.clone(), disp));
                    }
                }
            }
        }
    }

    // Load full group memberships (`chatroom_member` joined via `name2id` / `chat_room` / `contact`).
    if table_exists(conn, "chatroom_member")? && table_exists(conn, "name2id")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT nr.username, nm.username
             FROM chatroom_member cm
             JOIN name2id nr ON nr.rowid = cm.room_id
             JOIN name2id nm ON nm.rowid = cm.member_id",
        ) {
            let mut by_room: HashMap<String, Vec<(String, Option<String>)>> = HashMap::new();
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(room), Ok(member)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let disp = room_nick_lookup
                            .get(&(room.clone(), member.clone()))
                            .cloned();
                        by_room.entry(room).or_default().push((member, disp));
                    }
                }
            }
            for (room_id, members) in by_room {
                if !members.is_empty() {
                    records.push(IngestRecord::RoomMembers(RoomMembersInput {
                        room_id,
                        members,
                    }));
                }
            }
        }
    }

    // Load group announcements + editor + publish timestamp from chat_room_info_detail.
    let mut announcements: HashMap<String, (String, Option<String>, Option<i64>)> = HashMap::new();
    if table_exists(conn, "chat_room_info_detail")? {
        let has_editor = column_exists(conn, "chat_room_info_detail", "announcement_editor_")?;
        let has_ts = column_exists(conn, "chat_room_info_detail", "announcement_publish_time_")?;
        let sql = format!(
            "SELECT username_, announcement_, {}, {} FROM chat_room_info_detail WHERE announcement_ IS NOT NULL",
            if has_editor { "announcement_editor_" } else { "NULL" },
            if has_ts { "announcement_publish_time_" } else { "NULL" }
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(u), Ok(ann)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let clean = ann.trim();
                        if !clean.is_empty() {
                            let editor = r
                                .get::<_, Option<String>>(2)
                                .ok()
                                .flatten()
                                .filter(|s| !s.is_empty());
                            let ts = r.get::<_, Option<i64>>(3).ok().flatten().filter(|&t| t > 0);
                            announcements.insert(u, (clean.to_string(), editor, ts));
                        }
                    }
                }
            }
        }
    }

    // Load official-account extra metadata from biz_info.
    let mut biz_extra: HashMap<String, serde_json::Value> = HashMap::new();
    if table_exists(conn, "biz_info")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT username, home_url, brand_info, external_info FROM biz_info WHERE username IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(u) = r.get::<_, String>(0) {
                        let home = r
                            .get::<_, Option<String>>(1)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        let brand = r
                            .get::<_, Option<String>>(2)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        let ext = r
                            .get::<_, Option<String>>(3)
                            .ok()
                            .flatten()
                            .filter(|s| !s.is_empty());
                        if home.is_some() || brand.is_some() || ext.is_some() {
                            biz_extra.insert(
                                u,
                                serde_json::json!({
                                    "home_url": home,
                                    "brand_info": brand,
                                    "external_info": ext,
                                }),
                            );
                        }
                    }
                }
            }
        }
    }

    let has_extra = column_exists(conn, "contact", "extra_buffer")?;
    let sql = if has_extra {
        "SELECT username, alias, remark, nick_name, extra_buffer FROM contact WHERE username IS NOT NULL"
    } else {
        "SELECT username, alias, remark, nick_name, NULL FROM contact WHERE username IS NOT NULL"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let username: String = r.get(0)?;
        if username.is_empty() {
            continue;
        }
        md5_to_room.insert(md5_hex(&username), username.clone());
        let kind = classify_contact_kind(&username);
        let room_nicknames = room_member_nicks.remove(&username).unwrap_or_default();
        let avatar_sha256 = avatars_by_user.get(&username).cloned();
        let (announcement, announcement_editor, announcement_ts) =
            match announcements.remove(&username) {
                Some((a, e, t)) => (Some(a), e, t),
                None => (None, None, None),
            };
        let owner = room_owners.remove(&username);
        let parsed_extra = r
            .get::<_, Option<Vec<u8>>>(4)
            .ok()
            .flatten()
            .map(|buf| parse_contact_extra_proto(&buf, label_names));

        let signature = parsed_extra.as_ref().and_then(|e| e.signature.clone());
        let region = parsed_extra.as_ref().and_then(|e| e.region.clone());
        let labels_json = parsed_extra.as_ref().and_then(|e| {
            (!e.labels.is_empty())
                .then(|| serde_json::to_string(&e.labels).ok())
                .flatten()
        });
        let extra_json = {
            let mut obj = serde_json::Map::new();
            if let Some(ex) = parsed_extra {
                if let Some(desc) = ex.remark_desc {
                    obj.insert("remark_desc".into(), serde_json::Value::String(desc));
                }
                if let Some(ph) = ex.phone {
                    obj.insert("phone".into(), serde_json::Value::String(ph));
                }
                if let Some(bg) = ex.sns_bg_url {
                    obj.insert("sns_bg_url".into(), serde_json::Value::String(bg));
                }
            }
            if let Some(biz) = biz_extra.remove(&username) {
                obj.insert("biz_info".into(), biz);
            }
            (!obj.is_empty())
                .then(|| serde_json::to_string(&serde_json::Value::Object(obj)).ok())
                .flatten()
        };

        records.push(IngestRecord::Contact(ContactInput {
            handle: username,
            kind: kind.into(),
            alias_id: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
            remark: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
            nickname: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
            avatar_sha256,
            announcement,
            announcement_editor,
            announcement_ts,
            owner,
            signature,
            region,
            labels_json,
            extra_json,
            room_nicknames,
            raw_json: None,
        }));
    }
    Ok(())
}

#[derive(Default)]
struct ContactExtraInfo {
    signature: Option<String>,
    region: Option<String>,
    remark_desc: Option<String>,
    sns_bg_url: Option<String>,
    phone: Option<String>,
    labels: Vec<String>,
}

fn parse_contact_extra_proto(
    buf: &[u8],
    label_names: &HashMap<String, String>,
) -> ContactExtraInfo {
    let mut info = ContactExtraInfo::default();
    let mut country = String::new();
    let mut province = String::new();
    let mut city = String::new();

    for (fnum, val) in proto_fields(buf) {
        let ProtoVal::Bytes(slice) = val else {
            continue;
        };
        let Ok(s) = std::str::from_utf8(slice) else {
            continue;
        };
        let clean = s.trim();
        if clean.is_empty() {
            continue;
        }
        match fnum {
            4 => info.signature = Some(clean.to_string()),
            5 => country = clean.to_string(),
            6 => province = clean.to_string(),
            7 => city = clean.to_string(),
            9 if clean.starts_with("http") => info.sns_bg_url = Some(clean.to_string()),
            14 => info.remark_desc = Some(clean.to_string()),
            30 => {
                for raw_id in clean.split(',').map(str::trim).filter(|x| !x.is_empty()) {
                    let name = label_names
                        .get(raw_id)
                        .cloned()
                        .unwrap_or_else(|| raw_id.to_string());
                    if !info.labels.contains(&name) {
                        info.labels.push(name);
                    }
                }
            }
            33 | 43 if info.phone.is_none() => {
                let printable: String = clean
                    .chars()
                    .filter(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | ' '))
                    .collect();
                let p = printable.trim();
                if p.len() >= 7 {
                    info.phone = Some(p.to_string());
                }
            }
            _ => {}
        }
    }

    let parts: Vec<&str> = [country.as_str(), province.as_str(), city.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if !parts.is_empty() {
        info.region = Some(parts.join(" "));
    }
    info
}

pub(super) fn extract_head_images(
    conn: &Connection,
    avatars: &mut HashMap<String, String>,
    staged_blobs: &mut HashMap<String, Vec<u8>>,
) -> Result<()> {
    if !table_exists(conn, "head_image")? {
        return Ok(());
    }
    let mut stmt = conn
        .prepare("SELECT username, image_buffer FROM head_image WHERE image_buffer IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        if let (Ok(user), Ok(bytes)) = (r.get::<_, String>(0), r.get::<_, Vec<u8>>(1)) {
            if !user.is_empty() && bytes.len() >= 16 {
                let sha = sha256_bytes(&bytes);
                staged_blobs.entry(sha.clone()).or_insert(bytes);
                avatars.insert(user, sha);
            }
        }
    }
    Ok(())
}

pub(super) fn load_emoticon_captions(conn: &Connection, captions: &mut HashMap<String, String>) -> Result<()> {
    for (tbl, md5_col, cap_col) in [
        ("kNonStoreEmoticonTable", "md5", "caption"),
        ("kStoreEmoticonCaptionsTable", "md5_", "caption_"),
    ] {
        if !table_exists(conn, tbl)? {
            continue;
        }
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT {md5_col}, {cap_col} FROM \"{tbl}\" WHERE {cap_col} IS NOT NULL"
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(m), Ok(c)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                        let clean = c.trim();
                        if !clean.is_empty() {
                            captions
                                .entry(m.to_ascii_lowercase())
                                .or_insert_with(|| clean.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn extract_transfers(conn: &Connection, records: &mut Vec<IngestRecord>) -> Result<()> {
    if table_exists(conn, "transferTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT transfer_id, session_name, pay_payer, pay_receiver, message_server_id,
                    pay_sub_type, begin_transfer_time, last_modified_time
             FROM transferTable WHERE transfer_id IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(tid) = r.get::<_, String>(0) {
                        if tid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::Transfer(TransferInput {
                            transfer_id: tid,
                            kind: "transfer".into(),
                            room_id: r
                                .get::<_, Option<String>>(1)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            payer: r
                                .get::<_, Option<String>>(2)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            receiver: r
                                .get::<_, Option<String>>(3)
                                .ok()
                                .flatten()
                                .filter(|s| !s.trim().is_empty()),
                            server_id: r.get(4).ok().flatten(),
                            status_code: r.get(5).ok().flatten(),
                            begin_ts: r.get(6).ok().flatten(),
                            modified_ts: r.get(7).ok().flatten(),
                            raw_json: None,
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "redEnvelopeTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT send_id, session_name, sender_user_name, message_server_id, hb_status
             FROM redEnvelopeTable WHERE send_id IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(sid) = r.get::<_, String>(0) {
                        if sid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::Transfer(TransferInput {
                            transfer_id: format!("hb:{sid}"),
                            kind: "red_envelope".into(),
                            room_id: r.get(1).ok().flatten(),
                            payer: r.get(2).ok().flatten(),
                            receiver: None,
                            server_id: r.get(3).ok().flatten(),
                            status_code: r.get(4).ok().flatten(),
                            begin_ts: None,
                            modified_ts: None,
                            raw_json: None,
                        }));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn extract_emoticons(
    conn: &Connection,
    captions: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if table_exists(conn, "kStoreEmoticonPackageTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT package_id_, package_name_, author_, introduction_, copyright_, store_icon_url_, panel_url_, install_time_
             FROM kStoreEmoticonPackageTable WHERE package_id_ IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(pid) = r.get::<_, String>(0) {
                        if pid.is_empty() {
                            continue;
                        }
                        records.push(IngestRecord::EmoticonPackage(EmoticonPackageInput {
                            package_id: pid,
                            name: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            author: r.get(2).ok().flatten().filter(|s: &String| !s.is_empty()),
                            introduction: r
                                .get(3)
                                .ok()
                                .flatten()
                                .filter(|s: &String| !s.is_empty()),
                            copyright: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                            icon_url: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                            panel_url: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                            install_ts: r.get(7).ok().flatten().filter(|&t| t > 0),
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "kStoreEmoticonFilesTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5_, package_id_, type_ FROM kStoreEmoticonFilesTable WHERE md5_ IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(md5) = r.get::<_, String>(0) {
                        let key = md5.to_ascii_lowercase();
                        if key.len() != 32 {
                            continue;
                        }
                        records.push(IngestRecord::Emoticon(EmoticonInput {
                            caption: captions.get(&key).cloned(),
                            md5: key,
                            package_id: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            emoticon_type: r.get(2).ok().flatten(),
                            blob_sha256: None,
                            cdn_url: None,
                            thumb_url: None,
                            encrypt_url: None,
                            aes_key: None,
                        }));
                    }
                }
            }
        }
    }
    if table_exists(conn, "kNonStoreEmoticonTable")? {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT md5, product_id, caption, type, cdn_url, thumb_url, encrypt_url, aes_key
             FROM kNonStoreEmoticonTable WHERE md5 IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(md5) = r.get::<_, String>(0) {
                        let key = md5.to_ascii_lowercase();
                        if key.len() != 32 {
                            continue;
                        }
                        let cap = r
                            .get::<_, Option<String>>(2)
                            .ok()
                            .flatten()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| captions.get(&key).cloned());
                        records.push(IngestRecord::Emoticon(EmoticonInput {
                            md5: key,
                            package_id: r.get(1).ok().flatten().filter(|s: &String| !s.is_empty()),
                            caption: cap,
                            emoticon_type: r.get(3).ok().flatten(),
                            blob_sha256: None,
                            cdn_url: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                            thumb_url: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                            encrypt_url: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                            aes_key: r.get(7).ok().flatten().filter(|s: &String| !s.is_empty()),
                        }));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn extract_friend_requests(
    conn: &Connection,
    label_names: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "FMessageTable")? {
        return Ok(());
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT user_name_, type_, timestamp_, content_, is_sender_, scene_, remark_, label_ids_
         FROM FMessageTable WHERE user_name_ IS NOT NULL",
    ) {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                let Ok(username) = r.get::<_, String>(0) else {
                    continue;
                };
                if username.is_empty() {
                    continue;
                }
                let ts: i64 = r.get::<_, Option<i64>>(2).ok().flatten().unwrap_or(0);
                let raw_labels: Option<String> = r.get(7).ok().flatten();
                let labels_json = raw_labels.and_then(|s| {
                    let mapped: Vec<String> = s
                        .split(',')
                        .map(str::trim)
                        .filter(|x| !x.is_empty())
                        .map(|id| {
                            label_names
                                .get(id)
                                .cloned()
                                .unwrap_or_else(|| id.to_string())
                        })
                        .collect();
                    (!mapped.is_empty())
                        .then(|| serde_json::to_string(&mapped).ok())
                        .flatten()
                });
                records.push(IngestRecord::FriendRequest(FriendRequestInput {
                    username,
                    req_type: r.get(1).ok().flatten(),
                    ts,
                    content: r.get(3).ok().flatten().filter(|s: &String| !s.is_empty()),
                    is_sender: r.get::<_, Option<i64>>(4).ok().flatten().unwrap_or(0) != 0,
                    scene: r.get(5).ok().flatten(),
                    remark: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                    labels_json,
                }));
            }
        }
    }
    Ok(())
}

pub(super) fn extract_moment_notifications(
    conn: &Connection,
    last_notif_local_id: &mut Option<i64>,
    since_ts: Option<i64>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    // Match SnsMessage_* (e.g. SnsMessage_tmp3) dynamically.
    let mut tbls = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'SnsMessage%'")
    {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(name) = r.get::<_, String>(0) {
                    tbls.push(name);
                }
            }
        }
    }
    let min_local_id = if since_ts.is_none() {
        *last_notif_local_id
    } else {
        None
    };
    let mut max_seen = *last_notif_local_id;
    for tbl in tbls {
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT local_id, feed_id, type, create_time, from_username, from_nickname, to_username, to_nickname, content FROM \"{tbl}\""
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(local_id) = r.get::<_, i64>(0) else {
                        continue;
                    };
                    if max_seen.is_none_or(|m| local_id > m) {
                        max_seen = Some(local_id);
                    }
                    if let Some(prev) = min_local_id {
                        if local_id <= prev {
                            continue;
                        }
                    }
                    let ts = r.get::<_, Option<i64>>(3).ok().flatten().unwrap_or(0);
                    if let Some(since) = since_ts {
                        if ts > 0 && ts < since {
                            continue;
                        }
                    }
                    let feed_id = match r.get_ref(1) {
                        Ok(rusqlite::types::ValueRef::Integer(n)) => Some(n.to_string()),
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            Some(String::from_utf8_lossy(b).into_owned())
                        }
                        _ => None,
                    };
                    records.push(IngestRecord::MomentNotification(MomentNotificationInput {
                        local_id,
                        feed_id,
                        notif_type: r.get(2).ok().flatten(),
                        ts,
                        from_user: r.get(4).ok().flatten().filter(|s: &String| !s.is_empty()),
                        from_nick: r.get(5).ok().flatten().filter(|s: &String| !s.is_empty()),
                        to_user: r.get(6).ok().flatten().filter(|s: &String| !s.is_empty()),
                        to_nick: r.get(7).ok().flatten().filter(|s: &String| !s.is_empty()),
                        content: r.get(8).ok().flatten().filter(|s: &String| !s.is_empty()),
                    }));
                }
            }
        }
    }
    if since_ts.is_none() {
        *last_notif_local_id = max_seen;
    }
    Ok(())
}

pub(super) fn extract_solitaires(
    conn: &Connection,
    md5_to_room: &HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    let mut tbls = Vec::new();
    if let Ok(mut stmt) = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Solitaire_%'")
    {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(name) = r.get::<_, String>(0) {
                    tbls.push(name);
                }
            }
        }
    }
    for tbl in tbls {
        let hash = tbl.strip_prefix("Solitaire_").unwrap_or("");
        let room_id = md5_to_room.get(&hash.to_ascii_lowercase()).cloned();
        if let Ok(mut stmt) = conn.prepare(&format!(
            "SELECT sid, header, footer, content, solitaire_string, active_time FROM \"{tbl}\""
        )) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let sid = match r.get_ref(0) {
                        Ok(rusqlite::types::ValueRef::Text(b)) => {
                            String::from_utf8_lossy(b).into_owned()
                        }
                        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
                        _ => continue,
                    };
                    if sid.is_empty() {
                        continue;
                    }
                    let header: Option<String> = r.get(1).ok().flatten();
                    let footer: Option<String> = r.get(2).ok().flatten();
                    let content_raw: String = r
                        .get::<_, Option<String>>(3)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let sol_str: String = r
                        .get::<_, Option<String>>(4)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    let content = if !sol_str.trim().is_empty() {
                        sol_str
                    } else {
                        content_raw
                    };
                    let title = header
                        .as_deref()
                        .and_then(|h| h.lines().next())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    records.push(IngestRecord::Solitaire(SolitaireInput {
                        sid,
                        room_id: room_id.clone(),
                        title,
                        header: header.filter(|s| !s.trim().is_empty()),
                        footer: footer.filter(|s| !s.trim().is_empty()),
                        content,
                        active_ts: r.get(5).ok().flatten(),
                    }));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn extract_sessions(
    conn: &Connection,
    md5_to_room: &mut HashMap<String, String>,
    records: &mut Vec<IngestRecord>,
) -> Result<()> {
    if !table_exists(conn, "SessionTable")? {
        return Ok(());
    }
    let has_hidden = column_exists(conn, "SessionTable", "is_hidden")?;
    let has_draft = column_exists(conn, "SessionTable", "draft")?;
    let sql = format!(
        "SELECT username, {}, {} FROM SessionTable WHERE username IS NOT NULL",
        if has_hidden { "is_hidden" } else { "0" },
        if has_draft { "draft" } else { "NULL" },
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let u: String = r.get(0)?;
        if u.is_empty() {
            continue;
        }
        md5_to_room.insert(md5_hex(&u), u.clone());
        let is_hidden = r.get::<_, Option<i64>>(1).ok().flatten().unwrap_or(0) != 0;
        let draft = r
            .get::<_, Option<String>>(2)
            .ok()
            .flatten()
            .filter(|s| !s.trim().is_empty());
        if is_hidden || draft.is_some() {
            records.push(IngestRecord::SessionMeta(SessionMetaInput {
                room_id: u,
                is_hidden,
                draft,
            }));
        }
    }
    Ok(())
}

pub(crate) fn push_hardlink_candidate_paths(
    wechat_dir: &Path,
    table: &str,
    dir1: Option<&str>,
    dir2: Option<&str>,
    file_name: &str,
    out: &mut Vec<PathBuf>,
) {
    if !is_safe_single_path_component(file_name) {
        return;
    }
    let mut rel = wechat_dir.join("msg");
    let is_image = table.starts_with("image_");
    if is_image {
        rel = rel.join("attach");
    } else if table.starts_with("video_") {
        rel = rel.join("video");
    } else {
        rel = rel.join("file");
    }
    if let Some(s) = dir1.filter(|s| !s.is_empty()) {
        if !is_safe_single_path_component(s) {
            return;
        }
        rel = rel.join(s);
    }
    if let Some(s) = dir2.filter(|s| !s.is_empty()) {
        if !is_safe_single_path_component(s) {
            return;
        }
        rel = rel.join(s);
    }
    if is_image {
        let img_cand = rel.join("Img").join(file_name);
        if path_stays_within_root(wechat_dir, &img_cand) {
            out.push(img_cand);
        }
    }
    let direct_cand = rel.join(file_name);
    if path_stays_within_root(wechat_dir, &direct_cand) {
        out.push(direct_cand);
    }
}

pub(super) fn load_hardlinks(
    conn: &Connection,
    wechat_dir: &Path,
    map: &mut HashMap<String, Vec<PathBuf>>,
) -> Result<()> {
    let mut dirs: HashMap<i64, String> = HashMap::new();
    if table_exists(conn, "dir2id")? {
        let mut stmt = conn.prepare("SELECT rowid, username FROM dir2id")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if let (Ok(id), Ok(name)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                dirs.insert(id, name);
            }
        }
    }
    for tbl in [
        "image_hardlink_info_v4",
        "image_hardlink_info_v3",
        "video_hardlink_info_v4",
        "video_hardlink_info_v3",
        "file_hardlink_info_v4",
        "file_hardlink_info_v3",
    ] {
        if !table_exists(conn, tbl)? {
            continue;
        }
        let sql = format!("SELECT md5, file_name, dir1, dir2 FROM \"{tbl}\" WHERE md5 IS NOT NULL");
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(r)) = rows.next() {
                    let Ok(md5) = r.get::<_, String>(0) else {
                        continue;
                    };
                    let Ok(fname) = r.get::<_, String>(1) else {
                        continue;
                    };
                    let d1 = r
                        .get::<_, i64>(2)
                        .ok()
                        .and_then(|id| dirs.get(&id))
                        .map(String::as_str);
                    let d2 = r
                        .get::<_, i64>(3)
                        .ok()
                        .and_then(|id| dirs.get(&id))
                        .map(String::as_str);
                    let key = md5.to_ascii_lowercase();
                    push_hardlink_candidate_paths(
                        wechat_dir,
                        tbl,
                        d1,
                        d2,
                        &fname,
                        map.entry(key).or_default(),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Minimal protobuf parser for `RoomDataProto` (`repeated tag 1 { tag 1: user_name, tag 2: display_name }`).
fn parse_room_data_proto(buf: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (field, wire) in proto_fields(buf) {
        if field == 1 {
            if let ProtoVal::Bytes(sub) = wire {
                let mut user = String::new();
                let mut disp = String::new();
                for (sf, sw) in proto_fields(sub) {
                    if let ProtoVal::Bytes(b) = sw {
                        if sf == 1 {
                            user = String::from_utf8_lossy(b).into_owned();
                        } else if sf == 2 {
                            disp = String::from_utf8_lossy(b).into_owned();
                        }
                    }
                }
                if !user.is_empty() {
                    out.push((user, disp));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn push_hardlink_candidate_paths_rejects_traversal_absolute_nul_and_symlinks() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let wechat_dir = tmp.path().join("wechat");
        let safe_img_dir = wechat_dir.join("msg/attach/room_a/2026-12/Img");
        fs::create_dir_all(&safe_img_dir)?;
        fs::write(safe_img_dir.join("ok.dat"), b"img")?;

        let secret = tmp.path().join("secret.key");
        fs::write(&secret, b"super-secret")?;
        assert!(!path_stays_within_root(&wechat_dir, &secret));

        // Valid relative components succeed.
        let mut valid = Vec::new();
        push_hardlink_candidate_paths(
            &wechat_dir,
            "image_hardlink_info_v4",
            Some("room_a"),
            Some("2026-12"),
            "ok.dat",
            &mut valid,
        );
        assert_eq!(valid.len(), 2);
        assert_eq!(valid[0], safe_img_dir.join("ok.dat"));

        // All malicious traversal / absolute / separator / NUL inputs produce zero candidates.
        for (d1, d2, fname) in [
            (Some(".."), Some("2026-12"), "secret.key"),
            (Some("../../etc"), None, "passwd"),
            (Some("/Users/victim/.ssh"), None, "id_rsa"),
            (Some("room_a"), Some(".."), "secret.key"),
            (Some("room_a"), Some("a/b"), "ok.dat"),
            (Some("room_a"), Some("a\\b"), "ok.dat"),
            (Some("room_a"), Some("2026-12"), "../secret.key"),
            (Some("room_a"), Some("2026-12"), "/etc/passwd"),
            (Some("room_a"), Some("2026-12"), "bad\0file.dat"),
            (Some("room_a"), Some("2026-12"), ""),
            (Some("room_a"), Some("2026-12"), ".."),
        ] {
            let mut out = Vec::new();
            push_hardlink_candidate_paths(
                &wechat_dir,
                "image_hardlink_info_v4",
                d1,
                d2,
                fname,
                &mut out,
            );
            assert!(
                out.is_empty(),
                "expected malicious hardlink ({d1:?}, {d2:?}, {fname:?}) to be rejected, got {out:?}"
            );
        }

        // Symlinked directory or file inside msg/attach escaping wechat_dir is rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let sym_file = safe_img_dir.join("escape.dat");
            symlink(&secret, &sym_file)?;
            let mut out_file = Vec::new();
            push_hardlink_candidate_paths(
                &wechat_dir,
                "image_hardlink_info_v4",
                Some("room_a"),
                Some("2026-12"),
                "escape.dat",
                &mut out_file,
            );
            assert!(
                !out_file.contains(&sym_file),
                "symlinked file inside Img/ must not be returned"
            );

            let sym_dir = wechat_dir.join("msg/attach/evil_link");
            symlink(tmp.path(), &sym_dir)?;
            let mut out_dir = Vec::new();
            push_hardlink_candidate_paths(
                &wechat_dir,
                "image_hardlink_info_v4",
                Some("evil_link"),
                None,
                "secret.key",
                &mut out_dir,
            );
            assert!(
                out_dir.is_empty(),
                "symlinked dir1 escaping wechat_dir must yield no candidates"
            );
        }

        Ok(())
    }
}
