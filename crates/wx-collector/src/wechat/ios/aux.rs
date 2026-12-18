//! Auxiliary iOS backup extractors: contacts, moments/SNS, emoticons, brand timeline pushes,
//! transfers/red-envelopes, and friend requests.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::Result;
use quick_xml::{events::Event, Reader};

use wx_protocol::{
    push::{extract_push_articles, normalize_article_url},
    rich, ArticleInput, ContactInput, EmoticonInput, EmoticonPackageInput, FriendRequestInput,
    IngestRecord, MessageInput, MomentInput, RoomMembersInput, TransferInput,
};

use crate::wechat::{
    normalize::{
        classify_contact_kind, column_exists, md5_hex, proto_fields, read_varint, table_exists,
        ProtoVal,
    },
    sns::{MomentComment, MomentLike, MomentMedia},
};

use super::{
    manifest::{list_ios_chat_tables, open_ios_sqlite, IosBackupIndex, ZstdDictPool},
    messages::{backfill_ios_live_photos, extract_appmsg_type},
    BlobSink, IosImportState,
};

// ---------------------------------------------------------------------------
// Contacts, tags, OpenIM, & group notices (`WCDB_Contact.sqlite`)
// ---------------------------------------------------------------------------

pub(super) fn load_ios_contacts(idx: &IosBackupIndex) -> Result<(Vec<IngestRecord>, HashMap<String, String>)> {
    let mut records = Vec::new();
    let mut md5_to_handle = HashMap::new();
    let Some(cdb) = &idx.contact_db else {
        return Ok((records, md5_to_handle));
    };
    let conn = open_ios_sqlite(cdb)?;

    // 1. Load contact labels (ContactTagTable + ContactTagRelationTable).
    let mut tag_names: HashMap<i64, String> = HashMap::new();
    let mut user_tags: HashMap<String, Vec<String>> = HashMap::new();
    if table_exists(&conn, "ContactTagTable")? && table_exists(&conn, "ContactTagRelationTable")? {
        let mut st = conn.prepare("SELECT uiID, nsName FROM ContactTagTable")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let name: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            if id > 0 && !name.trim().is_empty() {
                tag_names.insert(id, name.trim().to_string());
            }
        }
        let mut st = conn.prepare("SELECT uiID, userName FROM ContactTagRelationTable")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let uname: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            if id > 0 && !uname.is_empty() {
                if let Some(tname) = tag_names.get(&id) {
                    let list = user_tags.entry(uname).or_default();
                    if !list.contains(tname) {
                        list.push(tname.clone());
                    }
                }
            }
        }
    }

    // 2. Load group pinned/top messages (ChatRoomTopMsg) as group announcement fallback.
    let mut room_top_notice: HashMap<String, (String, Option<String>, Option<i64>)> =
        HashMap::new();
    if table_exists(&conn, "ChatRoomTopMsg")? {
        let mut st = conn.prepare(
            "SELECT userName, opUserName, exposureTime, msgSummary
             FROM ChatRoomTopMsg
             WHERE COALESCE(isRevoke, 0) = 0 AND msgSummary IS NOT NULL
             ORDER BY exposureTime DESC",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let editor: Option<String> = r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty());
            let ts: Option<i64> = r.get::<_, Option<i64>>(2)?.filter(|&t| t > 0);
            let summary: String = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            let s = summary.trim();
            if !room.is_empty() && !s.is_empty() {
                room_top_notice
                    .entry(room)
                    .or_insert_with(|| (s.to_string(), editor, ts));
            }
        }
    }

    // 3. Scan both `Friend` and `OpenIMContact` (WeCom contacts).
    for table in ["Friend", "OpenIMContact"] {
        if !table_exists(&conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT userName, dbContactRemark, dbContactChatRoom, dbContactProfile FROM \"{table}\""
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let username: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if username.is_empty() {
                continue;
            }
            md5_to_handle.insert(md5_hex(&username), username.clone());

            let remark_blob: Option<Vec<u8>> = r.get(1).ok().flatten();
            let room_blob: Option<Vec<u8>> = r.get(2).ok().flatten();
            let profile_blob: Option<Vec<u8>> = r.get(3).ok().flatten();

            let (nickname, alias_id, remark) = remark_blob
                .as_deref()
                .map(parse_ios_contact_remark)
                .unwrap_or_default();
            let (signature, region) = profile_blob
                .as_deref()
                .map(parse_ios_contact_profile)
                .unwrap_or_default();

            let is_room = username.ends_with("@chatroom") || username.ends_with("@im.chatroom");
            let kind = classify_contact_kind(&username);

            let mut owner = None;
            let mut room_nicknames = Vec::new();
            if is_room {
                if let Some(rb) = room_blob.as_deref() {
                    let (member_list, parsed_owner, xml_members) = parse_ios_chatroom_blob(rb);
                    owner = parsed_owner;
                    let mut members_out = Vec::new();
                    let mut seen = BTreeSet::new();
                    for (m_handle, m_disp) in xml_members {
                        if !m_disp.is_empty() {
                            room_nicknames.push((m_handle.clone(), m_disp.clone()));
                        }
                        if seen.insert(m_handle.clone()) {
                            members_out.push((m_handle, (!m_disp.is_empty()).then_some(m_disp)));
                        }
                    }
                    for m_handle in member_list {
                        if seen.insert(m_handle.clone()) {
                            members_out.push((m_handle, None));
                        }
                    }
                    if !members_out.is_empty() {
                        records.push(IngestRecord::RoomMembers(RoomMembersInput {
                            room_id: username.clone(),
                            members: members_out,
                        }));
                    }
                }
            }

            let labels_json = user_tags
                .get(&username)
                .filter(|v| !v.is_empty())
                .and_then(|v| serde_json::to_string(v).ok());

            let (announcement, announcement_editor, announcement_ts) = if is_room {
                match room_top_notice.get(&username) {
                    Some((txt, ed, ts)) => (Some(txt.clone()), ed.clone(), *ts),
                    None => (None, None, None),
                }
            } else {
                (None, None, None)
            };

            records.push(IngestRecord::Contact(ContactInput {
                handle: username,
                kind: kind.to_string(),
                alias_id,
                nickname,
                remark,
                avatar_sha256: None,
                announcement,
                announcement_editor,
                announcement_ts,
                owner,
                signature,
                region,
                labels_json,
                extra_json: None,
                room_nicknames,
                raw_json: None,
            }));
        }
    }

    Ok((records, md5_to_handle))
}

// ---------------------------------------------------------------------------
// Extras: Moments (`wc005_008.db`), Emoticons (`Emoticon.sqlite`)
// ---------------------------------------------------------------------------

pub(super) fn load_ios_extras(idx: &IosBackupIndex) -> Result<(Vec<IngestRecord>, usize, usize)> {
    let mut records = Vec::new();
    let moments_cnt = load_ios_moments(idx, &mut records)?;
    let emoticons_cnt = load_ios_emoticons(idx, &mut records)?;
    Ok((records, moments_cnt, emoticons_cnt))
}

fn load_ios_moments(idx: &IosBackupIndex, out: &mut Vec<IngestRecord>) -> Result<usize> {
    let Some(mdb) = &idx.moments_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(mdb)?;
    let mut st = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND (name LIKE 'MyWC%' OR name LIKE 'timeline%') ORDER BY name",
    )?;
    let tables: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut seen_tids: BTreeSet<String> = BTreeSet::new();
    let mut count = 0usize;
    for t in tables {
        if !column_exists(&conn, &t, "Buffer")? {
            continue;
        }
        let mut q = conn.prepare(&format!(
            "SELECT Buffer FROM \"{t}\" WHERE Buffer IS NOT NULL"
        ))?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let Some(buf) = r.get::<_, Option<Vec<u8>>>(0).ok().flatten() else {
                continue;
            };
            let Some(moment) = parse_ios_moment_proto(&buf) else {
                continue;
            };
            if !seen_tids.insert(moment.tid.clone()) {
                continue;
            }
            if let Some(url) = &moment.link_url {
                if let Some((canonical_key, _canon, fetch_url)) = normalize_article_url(url) {
                    if canonical_key.starts_with("mp:") {
                        out.push(IngestRecord::Article(ArticleInput {
                            canonical_key,
                            publisher_id: "moments".into(),
                            publisher_name: None,
                            title: moment.link_title.clone(),
                            author: None,
                            published_ts: Some(moment.posted_ts),
                            canonical_url: fetch_url,
                            capture_state: "pending".into(),
                            html_sha256: None,
                            body_text: String::new(),
                            assets: BTreeMap::new(),
                            force: false,
                            ref_msg_key: None,
                            ref_item_index: 0,
                        }));
                    }
                }
            }
            out.push(IngestRecord::Moment(moment));
            count += 1;
        }
    }
    Ok(count)
}

fn parse_ios_moment_proto(buf: &[u8]) -> Option<MomentInput> {
    let mut tid = String::new();
    let mut author = String::new();
    let mut posted_ts: i64 = 0;
    let mut text = String::new();
    let mut location = None;
    let mut link_title = None;
    let mut link_url = None;
    let mut media_items: Vec<MomentMedia> = Vec::new();
    let mut likes: Vec<MomentLike> = Vec::new();
    let mut comments: Vec<MomentComment> = Vec::new();

    for (tag, val) in proto_fields(buf) {
        match (tag, val) {
            (2, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    tid = s.trim().to_string();
                }
            }
            (5, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    author = s.trim().to_string();
                }
            }
            (7, ProtoVal::Varint(v)) => {
                posted_ts = v as i64;
            }
            (23, ProtoVal::Bytes(b)) => {
                if let Ok(s) = std::str::from_utf8(b) {
                    text = s.to_string();
                }
            }
            (13, ProtoVal::Bytes(b)) => {
                for item in iter_len_prefixed_items(b) {
                    let mut u = String::new();
                    let mut nick = String::new();
                    for (ct, cv) in proto_fields(item) {
                        if let ProtoVal::Bytes(cb) = cv {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                match ct {
                                    3 => u = s.to_string(),
                                    4 => nick = s.to_string(),
                                    _ => {}
                                }
                            }
                        }
                    }
                    if !u.is_empty() {
                        likes.push(MomentLike {
                            username: u,
                            nickname: nick,
                        });
                    }
                }
            }
            (15, ProtoVal::Bytes(b)) => {
                for item in iter_len_prefixed_items(b) {
                    let mut u = String::new();
                    let mut nick = String::new();
                    let mut content = String::new();
                    let mut ts = 0i64;
                    let mut ref_id = None;
                    for (ct, cv) in proto_fields(item) {
                        match (ct, cv) {
                            (3, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    u = s.to_string();
                                }
                            }
                            (4, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    nick = s.to_string();
                                }
                            }
                            (5, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    content = s.to_string();
                                }
                            }
                            (8, ProtoVal::Varint(v)) => ts = v as i64,
                            (12, ProtoVal::Bytes(cb)) => {
                                if let Ok(s) = std::str::from_utf8(cb) {
                                    if !s.trim().is_empty() {
                                        ref_id = Some(s.trim().to_string());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !u.is_empty() && !content.is_empty() {
                        comments.push(MomentComment {
                            username: u,
                            nickname: nick,
                            content,
                            ts,
                            ref_id,
                        });
                    }
                }
            }
            (18, ProtoVal::Bytes(b)) => {
                for (ct, cv) in proto_fields(b) {
                    match (ct, cv) {
                        (1, ProtoVal::Bytes(cb)) => {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                if !s.trim().is_empty() {
                                    link_title = Some(s.trim().to_string());
                                }
                            }
                        }
                        (8, ProtoVal::Bytes(cb)) => {
                            if let Ok(s) = std::str::from_utf8(cb) {
                                if s.starts_with("http://") || s.starts_with("https://") {
                                    link_url = Some(s.trim().to_string());
                                }
                            }
                        }
                        (11, ProtoVal::Bytes(cb)) => {
                            for mitem in iter_len_prefixed_items(cb) {
                                let mut mtype = 1u64;
                                let mut url = None;
                                let mut md5 = None;
                                let mut thumb_url = None;
                                for (mt, mv) in proto_fields(mitem) {
                                    match (mt, mv) {
                                        (3, ProtoVal::Varint(v)) => mtype = v,
                                        (13, ProtoVal::Bytes(ub)) => {
                                            for (ut, uv) in proto_fields(ub) {
                                                if let ProtoVal::Bytes(s) = uv {
                                                    if let Ok(st) = std::str::from_utf8(s) {
                                                        match ut {
                                                            1 if !st.is_empty() => {
                                                                url = Some(st.to_string())
                                                            }
                                                            3 if !st.is_empty() => {
                                                                md5 = Some(st.to_string())
                                                            }
                                                            _ => {}
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        (12, ProtoVal::Bytes(tb)) => {
                                            if let Some(first) =
                                                iter_len_prefixed_items(tb).into_iter().next()
                                            {
                                                for (ut, uv) in proto_fields(first) {
                                                    if ut == 1 {
                                                        if let ProtoVal::Bytes(s) = uv {
                                                            if let Ok(st) = std::str::from_utf8(s) {
                                                                if !st.is_empty() {
                                                                    thumb_url =
                                                                        Some(st.to_string());
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                if url.is_some() || thumb_url.is_some() {
                                    let kind = if matches!(mtype, 4 | 6) {
                                        "video"
                                    } else {
                                        "image"
                                    };
                                    media_items.push(MomentMedia {
                                        kind: kind.to_string(),
                                        blob_sha256: None,
                                        url,
                                        thumb_url,
                                        md5,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            (39, ProtoVal::Bytes(b)) => {
                let mut city = None;
                let mut poi = None;
                for (lt, lv) in proto_fields(b) {
                    if let ProtoVal::Bytes(lb) = lv {
                        if let Ok(s) = std::str::from_utf8(lb) {
                            let s = s.trim();
                            if !s.is_empty() {
                                match lt {
                                    1 => city = Some(s.to_string()),
                                    4 => poi = Some(s.to_string()),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                let parts: Vec<&str> = [city.as_deref(), poi.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect();
                if !parts.is_empty() {
                    location = Some(parts.join(" · "));
                }
            }
            _ => {}
        }
    }

    if tid.is_empty() || author.is_empty() {
        return None;
    }

    Some(MomentInput {
        tid,
        author,
        posted_ts,
        text,
        location,
        link_title,
        link_url,
        media_json: (!media_items.is_empty())
            .then(|| serde_json::to_string(&media_items).unwrap_or_default()),
        likes_json: (!likes.is_empty()).then(|| serde_json::to_string(&likes).unwrap_or_default()),
        comments_json: (!comments.is_empty())
            .then(|| serde_json::to_string(&comments).unwrap_or_default()),
        raw_xml: String::new(),
    })
}

fn iter_len_prefixed_items(mut buf: &[u8]) -> Vec<&[u8]> {
    let mut items = Vec::new();
    while !buf.is_empty() {
        let Some((len, rest)) = read_varint(buf) else {
            break;
        };
        let len = len as usize;
        if len == 0 || rest.len() < len {
            break;
        }
        items.push(&rest[..len]);
        buf = &rest[len..];
    }
    items
}

fn load_ios_emoticons(idx: &IosBackupIndex, out: &mut Vec<IngestRecord>) -> Result<usize> {
    let Some(edb) = &idx.emoticon_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(edb)?;
    let mut count = 0usize;

    if table_exists(&conn, "EmoticonPackage05")? {
        let mut st = conn.prepare(
            "SELECT EmoticonPackageId, EmoticonPackageName, EmoticonPackageIconUrl, EmoticonPackagePannelUrl, EmoticonPackageInstallTime
             FROM EmoticonPackage05",
        )?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let pid: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if pid.is_empty() {
                continue;
            }
            out.push(IngestRecord::EmoticonPackage(EmoticonPackageInput {
                package_id: pid,
                name: r.get::<_, Option<String>>(1)?.filter(|s| !s.is_empty()),
                author: None,
                introduction: None,
                copyright: None,
                icon_url: r.get::<_, Option<String>>(2)?.filter(|s| !s.is_empty()),
                panel_url: r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty()),
                install_ts: r.get::<_, Option<i64>>(4)?.filter(|&t| t > 0),
            }));
        }
    }

    if table_exists(&conn, "Emoticon1")? {
        let mut st =
            conn.prepare("SELECT MD5, Type, ConStrRes1, ConStrRes2, Message FROM Emoticon1")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let md5: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if md5.len() != 32 || !md5.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let etype: Option<i64> = r.get(1).ok().flatten();
            let meta_json: Option<String> = r.get(2).ok().flatten();
            let pkg_id: Option<String> = r.get::<_, Option<String>>(3)?.filter(|s| !s.is_empty());
            let caption: Option<String> = r.get::<_, Option<String>>(4)?.filter(|s| !s.is_empty());

            let mut cdn_url = None;
            let mut thumb_url = None;
            let mut encrypt_url = None;
            let mut aes_key = None;
            if let Some(j) = meta_json.as_deref() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(j) {
                    cdn_url = v
                        .get("cdnUrl")
                        .or_else(|| v.get("cdn_url"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    thumb_url = v
                        .get("thumbUrl")
                        .or_else(|| v.get("thumb_url"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    encrypt_url = v
                        .get("encryptUrl")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    aes_key = v
                        .get("aesKey")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }

            out.push(IngestRecord::Emoticon(EmoticonInput {
                md5: md5.to_ascii_lowercase(),
                package_id: pkg_id,
                caption,
                emoticon_type: etype,
                blob_sha256: None,
                cdn_url,
                thumb_url,
                encrypt_url,
                aes_key,
            }));
            count += 1;
        }
    }

    Ok(count)
}

fn parse_ios_contact_remark(buf: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let mut nickname = None;
    let mut alias_id = None;
    let mut remark = None;
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            1 => nickname = Some(s.to_string()),
            2 => alias_id = Some(s.to_string()),
            3 => remark = Some(s.to_string()),
            _ => {}
        }
    }
    (nickname, alias_id, remark)
}

fn parse_ios_contact_profile(buf: &[u8]) -> (Option<String>, Option<String>) {
    let mut country = None;
    let mut province = None;
    let mut city = None;
    let mut signature = None;
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            2 => country = Some(s.to_string()),
            3 => province = Some(s.to_string()),
            4 => city = Some(s.to_string()),
            5 => signature = Some(s.to_string()),
            _ => {}
        }
    }
    let parts: Vec<&str> = [country.as_deref(), province.as_deref(), city.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    let region = (!parts.is_empty()).then(|| parts.join(" "));
    (signature, region)
}

fn parse_ios_chatroom_blob(buf: &[u8]) -> (Vec<String>, Option<String>, Vec<(String, String)>) {
    let mut member_list = Vec::new();
    let mut owner = None;
    let mut xml_members = Vec::new();
    for (tag, val) in proto_fields(buf) {
        let ProtoVal::Bytes(b) = val else { continue };
        let Ok(s) = std::str::from_utf8(b) else {
            continue;
        };
        let s = s.trim();
        if s.is_empty() {
            continue;
        }
        match tag {
            1 => {
                member_list = s
                    .split(';')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            2 => owner = Some(s.to_string()),
            6 if s.contains("<RoomData") || s.contains("<Member") => {
                xml_members = parse_room_data_xml(s);
            }
            _ => {}
        }
    }
    (member_list, owner, xml_members)
}

fn parse_room_data_xml(xml: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut cur_user: Option<String> = None;
    let mut cur_disp = String::new();
    let mut in_disp = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.name();
                if name.as_ref().eq_ignore_ascii_case(b"Member") {
                    cur_user = None;
                    cur_disp.clear();
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref().eq_ignore_ascii_case(b"UserName") {
                            if let Ok(v) = attr.unescape_value() {
                                cur_user = Some(v.into_owned());
                            }
                        }
                    }
                } else if name.as_ref().eq_ignore_ascii_case(b"DisplayName") {
                    in_disp = true;
                }
            }
            Ok(Event::Text(t)) if in_disp => {
                if let Ok(v) = t.unescape() {
                    cur_disp.push_str(&v);
                }
            }
            Ok(Event::End(e)) => {
                let name = e.name();
                if name.as_ref().eq_ignore_ascii_case(b"DisplayName") {
                    in_disp = false;
                } else if name.as_ref().eq_ignore_ascii_case(b"Member") {
                    if let Some(u) = cur_user.take() {
                        out.push((u, cur_disp.trim().to_string()));
                    }
                    cur_disp.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

// ---------------------------------------------------------------------------
// Supplemental: BrandTimeline, MM.sqlite transfers/red-envelopes, Hello_*
// friend requests, and Live Photo companion video backfill
// ---------------------------------------------------------------------------

pub(super) struct IosSupplementalOutput {
    pub(super) records: Vec<IngestRecord>,
    pub(super) brand_timeline: usize,
    pub(super) transfers: usize,
    pub(super) friend_requests: usize,
    pub(super) live_videos: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn load_ios_supplemental(
    idx: &IosBackupIndex,
    self_wxid: &str,
    state: &IosImportState,
    force: bool,
    md5_to_handle: &HashMap<String, String>,
    dict_pool: &ZstdDictPool,
    sink: &mut dyn BlobSink,
) -> Result<IosSupplementalOutput> {
    let mut records = Vec::new();
    let brand_timeline = load_ios_brand_timeline(idx, &state.source_batch, &mut records)?;
    let transfers = load_ios_transfers_from_mm(idx, self_wxid, &mut records)?;
    let friend_requests = load_ios_friend_requests(idx, &mut records)?;
    let live_videos = if force {
        0
    } else {
        backfill_ios_live_photos(
            idx,
            self_wxid,
            state,
            md5_to_handle,
            dict_pool,
            sink,
            &mut records,
        )?
    };
    Ok(IosSupplementalOutput {
        records,
        brand_timeline,
        transfers,
        friend_requests,
        live_videos,
    })
}

fn load_ios_brand_timeline(
    idx: &IosBackupIndex,
    source_batch: &str,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(btdb) = &idx.brand_timeline_db else {
        return Ok(0);
    };
    let conn = open_ios_sqlite(btdb)?;
    let empty_captions = HashMap::new();
    let mut count = 0usize;

    for (table, tag) in [
        ("BrandTimeline", "brand_tl"),
        ("BrandTimelineNotification", "brand_tl_notif"),
    ] {
        if !table_exists(&conn, table)? {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT userName, createTime, msgLocalId, msgServerId, type, message
             FROM \"{table}\"
             WHERE userName IS NOT NULL AND message IS NOT NULL
             ORDER BY createTime ASC, msgLocalId ASC"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room_id: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            if room_id.is_empty() {
                continue;
            }
            let create_time: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(0);
            let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let server_id: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let msg_type: i64 = r.get::<_, Option<i64>>(4)?.unwrap_or(49);
            let body_raw: String = match r.get_ref(5)? {
                rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                _ => continue,
            };
            if body_raw.is_empty() {
                continue;
            }

            let sub_type = if msg_type == 49 {
                extract_appmsg_type(&body_raw).unwrap_or(0)
            } else {
                0
            };
            let source_key = format!("{source_batch}:{tag}:{room_id}:{local_id}");
            let msg_key = if server_id > 0 {
                format!("srv:{room_id}:{server_id}")
            } else {
                format!("loc:{source_key}")
            };
            let sort_seq = create_time
                .saturating_mul(1000)
                .saturating_add(local_id.rem_euclid(1000));

            let parsed = rich::parse_rich_message(msg_type, sub_type, &body_raw, &empty_captions);
            let clean_text = parsed.readable_text.unwrap_or_else(|| body_raw.clone());

            let raw_json = serde_json::json!({
                "source": "ios_brand_timeline",
                "table": table,
                "local_id": local_id,
                "server_id": server_id,
                "msg_type": msg_type,
                "sub_type": sub_type,
                "content": body_raw,
            })
            .to_string();

            // Emit Message BEFORE referencing Articles so `article_refs` resolves even across
            // outbox batch boundaries (matching `extract_ios_chat_table`).
            out.push(IngestRecord::Message(MessageInput {
                msg_key: msg_key.clone(),
                source_key: Some(source_key),
                room_id: room_id.clone(),
                sender: room_id.clone(),
                server_id: (server_id > 0).then_some(server_id),
                msg_type,
                sub_type,
                sent_ts: create_time,
                sort_seq,
                outgoing: false,
                recalled: false,
                text: clean_text,
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json,
                attachments: Vec::new(),
            }));

            if msg_type == 49 {
                for item in extract_push_articles(&body_raw) {
                    out.push(IngestRecord::Article(ArticleInput {
                        canonical_key: item.canonical_key,
                        publisher_id: room_id.clone(),
                        publisher_name: None,
                        title: item.title,
                        author: item.author,
                        published_ts: item.pub_time.or(Some(create_time)),
                        canonical_url: item.fetch_url,
                        capture_state: "pending".into(),
                        html_sha256: None,
                        body_text: String::new(),
                        assets: BTreeMap::new(),
                        force: false,
                        ref_msg_key: Some(msg_key.clone()),
                        ref_item_index: item.item_index,
                    }));
                }
            }
            count += 1;
        }
    }
    Ok(count)
}

fn load_ios_transfers_from_mm(
    idx: &IosBackupIndex,
    self_wxid: &str,
    out: &mut Vec<IngestRecord>,
) -> Result<usize> {
    let Some(mmdb) = &idx.mm_db else {
        return Ok(0);
    };
    let mm_conn = open_ios_sqlite(mmdb)?;

    let mut st = mm_conn.prepare(
        "SELECT name FROM sqlite_master
         WHERE type='table' AND (name = 'MessageBizExtTable' OR name LIKE 'MessageNewBizExtTable_%')
         ORDER BY name",
    )?;
    let tables: Vec<String> = st
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if tables.is_empty() {
        return Ok(0);
    }

    struct RawBizExt {
        table: String,
        biz_id: String,
        chat: String,
        room_md5: String,
        local_id: i64,
        inner_type: i64,
        ios_status: Option<i64>,
    }

    let mut raw_rows: Vec<RawBizExt> = Vec::new();
    let mut needed_rooms: HashMap<String, BTreeSet<i64>> = HashMap::new();

    for tbl in tables {
        let has_status = column_exists(&mm_conn, &tbl, "status")?;
        let st_col = if has_status { "status" } else { "NULL" };
        let mut q = mm_conn.prepare(&format!(
            "SELECT bizId, chatUsername, msgLocalId, msgInnerType, {st_col}
             FROM \"{tbl}\"
             WHERE bizId IS NOT NULL AND chatUsername IS NOT NULL"
        ))?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let biz_id: String = r.get::<_, Option<String>>(0)?.unwrap_or_default();
            let chat: String = r.get::<_, Option<String>>(1)?.unwrap_or_default();
            let local_id: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(0);
            let inner_type: i64 = r.get::<_, Option<i64>>(3)?.unwrap_or(0);
            let ios_status: Option<i64> = r.get(4).ok().flatten();
            if biz_id.is_empty() || chat.is_empty() || !matches!(inner_type, 2000 | 2001) {
                continue;
            }
            let room_md5 = md5_hex(&chat);
            if local_id > 0 {
                needed_rooms
                    .entry(room_md5.clone())
                    .or_default()
                    .insert(local_id);
            }
            raw_rows.push(RawBizExt {
                table: tbl.clone(),
                biz_id,
                chat,
                room_md5,
                local_id,
                inner_type,
                ios_status,
            });
        }
    }

    if raw_rows.is_empty() {
        return Ok(0);
    }

    // Resolve `(MesSvrID, CreateTime, Des, Message)` by primary-key lookup on `DB/message_*.sqlite`.
    struct IosTransferMsgMeta {
        svr: i64,
        ts: i64,
        des: i64,
        message: Option<String>,
    }
    let mut msg_lookup: HashMap<(String, i64), IosTransferMsgMeta> = HashMap::new();
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb)?;
        let chat_tables = list_ios_chat_tables(&conn)?;
        for tname in chat_tables {
            let rmd5 = tname
                .strip_prefix("Chat_")
                .unwrap_or(&tname)
                .to_ascii_lowercase();
            let Some(lids) = needed_rooms.get(&rmd5) else {
                continue;
            };
            let has_message = column_exists(&conn, &tname, "Message")?;
            let msg_col = if has_message { "Message" } else { "NULL" };
            let mut q = conn.prepare(&format!(
                "SELECT MesSvrID, CreateTime, Des, {msg_col} FROM \"{tname}\" WHERE MesLocalID = ?1"
            ))?;
            for &lid in lids {
                if let Ok(meta) = q.query_row([lid], |r| {
                    Ok(IosTransferMsgMeta {
                        svr: r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        ts: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        des: r.get::<_, Option<i64>>(2)?.unwrap_or(1),
                        message: r.get::<_, Option<String>>(3).ok().flatten(),
                    })
                }) {
                    msg_lookup.insert((rmd5.clone(), lid), meta);
                }
            }
        }
    }

    let mut count = 0usize;
    for row in raw_rows {
        let meta = msg_lookup.get(&(row.room_md5, row.local_id));
        let server_id = meta.and_then(|m| (m.svr > 0).then_some(m.svr));
        let begin_ts = meta.and_then(|m| (m.ts > 0).then_some(m.ts));
        let is_group = row.chat.ends_with("@chatroom") || row.chat.ends_with("@im.chatroom");
        let parsed_xml = if row.inner_type == 2000 {
            meta.and_then(|m| m.message.as_deref())
                .map(crate::wechat::rich::extract_transfer_details)
        } else {
            None
        };
        let xml_sender_prefix = if is_group {
            meta.and_then(|m| m.message.as_deref()).and_then(|msg| {
                let (prefix, rest) = msg.split_once(":\n")?;
                let p = prefix.trim();
                (!p.is_empty() && !p.contains('<') && rest.contains('<')).then(|| p.to_string())
            })
        } else {
            None
        };
        let (fallback_payer, fallback_receiver) = match meta.map(|m| m.des) {
            Some(0) => (
                (!self_wxid.is_empty()).then(|| self_wxid.to_string()),
                (!is_group).then(|| row.chat.clone()),
            ),
            Some(_) => (
                if is_group {
                    xml_sender_prefix
                } else {
                    Some(row.chat.clone())
                },
                (!is_group && !self_wxid.is_empty()).then(|| self_wxid.to_string()),
            ),
            None => (None, None),
        };
        let payer = parsed_xml
            .as_ref()
            .and_then(|p| p.payer.clone())
            .or(fallback_payer);
        let receiver = parsed_xml
            .as_ref()
            .and_then(|p| p.receiver.clone())
            .or(fallback_receiver);

        let (transfer_id, kind, status_code) = if row.inner_type == 2000 {
            // Verified against macOS WeChat `transfer` status_code: iOS status=1 maps to 3 (received),
            // status=0 maps to 1 (pending). Prefer terminal XML `<paysubtype>` (e.g. 4/9 refunded,
            // 5/10 expired) over binary `ios_status=1` so refunded/expired transfers are not labeled received.
            let xml_status = parsed_xml
                .as_ref()
                .and_then(|p| crate::wechat::rich::transfer_status_code_from_subtype(p.pay_subtype.as_deref()));
            let mapped = match xml_status {
                Some(4 | 5) => xml_status,
                _ => match row.ios_status {
                    Some(1) => Some(3),
                    Some(0) => Some(1),
                    _ => xml_status,
                },
            };
            (row.biz_id, "transfer".to_string(), mapped)
        } else {
            // For red_envelope, iOS only records presence or binary 0/1; emit None so richer
            // macOS status_code (1..4) is never overwritten via COALESCE.
            (format!("hb:{}", row.biz_id), "red_envelope".to_string(), None)
        };

        let raw_json = serde_json::json!({
            "source": "ios_backup",
            "table": row.table,
            "local_id": row.local_id,
            "ios_status": row.ios_status,
        })
        .to_string();

        out.push(IngestRecord::Transfer(TransferInput {
            transfer_id,
            kind,
            room_id: Some(row.chat),
            payer,
            receiver,
            server_id,
            status_code,
            begin_ts,
            modified_ts: None,
            raw_json: Some(raw_json),
        }));
        count += 1;
    }

    Ok(count)
}

fn load_ios_friend_requests(idx: &IosBackupIndex, out: &mut Vec<IngestRecord>) -> Result<usize> {
    let mut count = 0usize;
    for mdb in &idx.message_dbs {
        if mdb.is_biz || mdb.name == "DB/MM.sqlite" {
            continue;
        }
        let conn = open_ios_sqlite(mdb)?;
        let mut st = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'Hello_%' ORDER BY name",
        )?;
        let tables: Vec<String> = st
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for tbl in tables {
            let has_opcode = column_exists(&conn, &tbl, "OpCode")?;
            let op_col = if has_opcode { "OpCode" } else { "NULL" };
            let mut q = conn.prepare(&format!(
                "SELECT CreateTime, Des, Type, {op_col}, UsrName, Message
                 FROM \"{tbl}\"
                 ORDER BY CreateTime ASC, MesLocalID ASC"
            ))?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let ts: i64 = r.get::<_, Option<i64>>(0)?.unwrap_or(0);
                let des: i64 = r.get::<_, Option<i64>>(1)?.unwrap_or(1);
                let msg_type: i64 = r.get::<_, Option<i64>>(2)?.unwrap_or(37);
                let opcode: Option<i64> = r.get(3).ok().flatten();
                let usr_col: String = r.get::<_, Option<String>>(4)?.unwrap_or_default();
                let xml: String = match r.get_ref(5)? {
                    rusqlite::types::ValueRef::Text(b) => String::from_utf8_lossy(b).into_owned(),
                    rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => String::new(),
                };

                let xml_from = extract_loose_xml_attr(&xml, "fromusername");
                let username = match xml_from.as_deref() {
                    Some(u) if !u.is_empty() && !u.ends_with("@stranger") => u.to_string(),
                    _ if !usr_col.is_empty() => usr_col,
                    Some(u) if !u.is_empty() => u.to_string(),
                    _ => continue,
                };
                let content = extract_loose_xml_attr(&xml, "content").filter(|s| !s.is_empty());
                let remark = extract_loose_xml_attr(&xml, "fromnickname").filter(|s| !s.is_empty());
                let scene =
                    extract_loose_xml_attr(&xml, "scene").and_then(|s| s.parse::<i64>().ok());
                let req_type = opcode
                    .filter(|&v| v > 0)
                    .or_else(|| {
                        extract_loose_xml_attr(&xml, "opcode").and_then(|s| s.parse::<i64>().ok())
                    })
                    .or(Some(msg_type));

                out.push(IngestRecord::FriendRequest(FriendRequestInput {
                    username,
                    req_type,
                    ts,
                    content,
                    is_sender: des == 0,
                    scene,
                    remark,
                    labels_json: None,
                }));
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Forgiving XML attribute extractor that tolerates unquoted sibling attributes
/// such as `hadmmcontactdelete=1` in iOS WeChat `Hello_*` payloads.
fn extract_loose_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let mut offset = 0usize;
    while let Some(pos) = xml[offset..].find(&needle) {
        let abs = offset + pos;
        let boundary_ok = abs == 0
            || matches!(
                xml.as_bytes()[abs - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'<'
            );
        let val_start = abs + needle.len();
        if boundary_ok {
            if let Some(end_rel) = xml[val_start..].find('"') {
                let raw = &xml[val_start..val_start + end_rel];
                let unescaped = raw
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&");
                return Some(unescaped);
            }
            return None;
        }
        offset = val_start;
    }
    None
}
