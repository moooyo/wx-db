//! Shared WeChat 4.2.1 message, XML, protobuf, and media-path normalization helpers
//! used by both incremental (`extract.rs`) and real-time WAL (`realtime.rs`) collectors.
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use md5::{Digest as _, Md5};
use quick_xml::{events::Event, Reader};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const LARGE_FILE_STABILITY_BYTES: u64 = 1024 * 1024;
const FILE_STABILITY_RECENCY_SECS: u64 = 2;

/// Basic ISO BMFF / MP4 box integrity check: rejects truncated mid-download `.mp4` files where a
/// top-level box extends beyond EOF or no `moov`/`moof` metadata box is present yet.
pub(crate) fn is_complete_mp4(bytes: &[u8]) -> bool {
    if bytes.len() < 24 {
        return false;
    }
    let mut offset = 0usize;
    let mut saw_ftyp = false;
    let mut saw_movie = false;
    let mut boxes = 0usize;
    while offset + 8 <= bytes.len() {
        boxes += 1;
        if boxes > 1024 {
            break;
        }
        let size32 = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as u64;
        let kind = &bytes[offset + 4..offset + 8];
        let (box_len, hdr_len) = if size32 == 0 {
            ((bytes.len() - offset) as u64, 8usize)
        } else if size32 == 1 {
            if offset + 16 > bytes.len() {
                return false;
            }
            let size64 = u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().unwrap());
            (size64, 16usize)
        } else {
            (size32, 8usize)
        };
        if box_len < hdr_len as u64 {
            return false;
        }
        let Some(next) = (offset as u64).checked_add(box_len) else {
            return false;
        };
        if next > bytes.len() as u64 {
            return false;
        }
        if kind == b"ftyp" {
            saw_ftyp = true;
        } else if kind == b"moov" || kind == b"moof" {
            saw_movie = true;
        }
        offset = next as usize;
    }
    saw_ftyp && saw_movie && offset == bytes.len()
}

/// Rejects 0-byte files, temporary download extensions, and large (>1 MiB) files modified within
/// the last 2 seconds so mid-download chat files are deferred instead of being archived truncated.
pub(crate) fn is_file_stable_for_ingest(path: &Path) -> bool {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.ends_with(".downloading")
        || fname.ends_with(".tmp")
        || fname.ends_with(".part")
        || fname.ends_with(".crdownload")
    {
        return false;
    }
    let Ok(md) = fs::metadata(path) else {
        return false;
    };
    if md.len() == 0 {
        return false;
    }
    if md.len() >= LARGE_FILE_STABILITY_BYTES {
        if let Ok(modified) = md.modified() {
            if let Ok(age) = std::time::SystemTime::now().duration_since(modified) {
                if age.as_secs() < FILE_STABILITY_RECENCY_SECS {
                    return false;
                }
            }
        }
    }
    true
}

pub(crate) fn classify_contact_kind(username: &str) -> &'static str {
    if username.ends_with("@chatroom") || username.ends_with("@im.chatroom") {
        "group"
    } else if username.starts_with("gh_") {
        "biz"
    } else if matches!(username, "notifymessage" | "weixin" | "fmessage") {
        "service"
    } else {
        "person"
    }
}

pub(crate) fn is_chatroom(room_id: &str) -> bool {
    room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom")
}

pub(crate) fn split_group_sender(room_id: &str, content: &str, status: i64) -> (String, String) {
    if is_chatroom(room_id) && status != 2 {
        if let Some(idx) = content.find(":\n") {
            let candidate = &content[..idx];
            if !candidate.is_empty() && candidate.len() <= 64 && !candidate.contains(' ') {
                return (candidate.to_string(), content[idx + 2..].to_string());
            }
        }
    }
    (room_id.to_string(), content.to_string())
}

pub(crate) fn decode_content_bytes(b: &[u8], is_zstd: bool) -> Result<String> {
    if is_zstd || b.starts_with(&ZSTD_MAGIC) {
        let dec = zstd::stream::decode_all(b)?;
        Ok(String::from_utf8_lossy(&dec).into_owned())
    } else {
        Ok(String::from_utf8_lossy(b).into_owned())
    }
}

pub(crate) fn extract_recall_newmsgid(xml: &str) -> Option<i64> {
    if !xml.contains("revokemsg") && !xml.contains("newmsgid") {
        return None;
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut in_tag = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = true;
            }
            Ok(Event::Text(t)) if in_tag => {
                if let Ok(v) = t.unescape() {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::CData(c)) if in_tag => {
                if let Ok(v) = std::str::from_utf8(c.as_ref()) {
                    if let Ok(id) = v.trim().parse::<i64>() {
                        if id > 0 {
                            return Some(id);
                        }
                    }
                }
            }
            Ok(Event::End(e)) if e.name().as_ref().eq_ignore_ascii_case(b"newmsgid") => {
                in_tag = false;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

pub(crate) fn media_quality_rank(q: &str) -> u8 {
    match q {
        "original" => 2,
        "thumb" => 1,
        _ => 0,
    }
}

pub(crate) fn best_available_quality_for_role(paths: &[PathBuf], role: &str) -> u8 {
    let mut best = 0u8;
    for p in paths {
        if !p.is_file() {
            continue;
        }
        let fname_lower = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let is_thumb = fname_lower.ends_with("_t.dat")
            || fname_lower.ends_with("_b.dat")
            || fname_lower.ends_with("_thumb.jpg")
            || (role == "video"
                && (fname_lower.ends_with(".jpg")
                    || fname_lower.ends_with(".jpeg")
                    || fname_lower.ends_with(".png")
                    || fname_lower.ends_with(".dat")));
        if is_thumb {
            best = best.max(1);
        } else {
            return 2;
        }
    }
    best
}

/// Build exact O(1) candidate media paths for an image or video without scanning `msg/`.
pub(crate) fn targeted_media_candidates(
    wechat_dir: &Path,
    room_md5: &str,
    create_time: i64,
    now_secs: i64,
    role: &str,
    md5: &str,
    extra_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let key = md5.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |p: PathBuf| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };

    for p in extra_paths {
        push(p.clone());
    }

    let months = crate::wechat::realtime::candidate_months(create_time, now_secs);
    if role == "image" {
        for ym in &months {
            let img_dir = wechat_dir
                .join("msg/attach")
                .join(room_md5)
                .join(ym)
                .join("Img");
            push(img_dir.join(format!("{key}_h.dat")));
            push(img_dir.join(format!("{key}.dat")));
            push(img_dir.join(format!("{key}_t.dat")));
            push(img_dir.join(format!("{key}_b.dat")));
        }
    } else {
        for ym in &months {
            let vid_dir = wechat_dir.join("msg/video").join(ym);
            push(vid_dir.join(format!("{key}.mp4")));
            push(vid_dir.join(format!("{key}_raw.mp4")));
            push(vid_dir.join(format!("{key}_thumb.jpg")));
            push(vid_dir.join(format!("{key}.jpg")));
        }
    }
    out
}

/// Extract 32-char lowercase media MD5 from `packed_info_data` protobuf (`image`: 3->4, `video`: 4->8)
/// or embedded `\x12\x22\x0a\x20` + 32-hex ASCII marker.
pub(crate) fn extract_media_md5_from_packed(buf: &[u8], msg_type: i64) -> Option<String> {
    let (outer_tag, inner_tag) = if msg_type == 3 { (3, 4) } else { (4, 8) };
    for (f, w) in proto_fields(buf) {
        if f == outer_tag {
            if let ProtoVal::Bytes(sub) = w {
                for (sf, sw) in proto_fields(sub) {
                    if sf == inner_tag {
                        if let ProtoVal::Bytes(b) = sw {
                            if b.len() == 32 && b.iter().all(|c| c.is_ascii_hexdigit()) {
                                return Some(String::from_utf8_lossy(b).to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
    }
    const MARKER: &[u8; 4] = b"\x12\x22\x0a\x20";
    if let Some(pos) = buf.windows(4).position(|w| w == MARKER) {
        let start = pos + 4;
        if buf.len() >= start + 32 {
            let cand = &buf[start..start + 32];
            if cand.iter().all(|c| c.is_ascii_hexdigit()) {
                return Some(String::from_utf8_lossy(cand).to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract `md5="..."` or `newmd5="..."` 32-hex attribute from WeChat image/video XML.
pub(crate) fn extract_xml_attr_md5(xml: &str) -> Option<String> {
    for attr in ["md5", "newmd5", "rawmd5"] {
        if let Some(val) = crate::wechat::rich::extract_xml_attr(xml, attr) {
            if val.len() == 32 && val.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(val.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Extract `<appmsg><title>...</title>` for file attachments (`sub_type = 6`).
pub(crate) fn extract_appmsg_title(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                stack.push(String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase());
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if stack.ends_with(&["appmsg".into(), "title".into()]) {
                    if let Ok(t) = e.unescape() {
                        let s = t.trim();
                        if !s.is_empty() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

pub(crate) enum ProtoVal<'a> {
    Varint,
    Bytes(&'a [u8]),
    Fixed,
}

pub(crate) fn proto_fields(mut buf: &[u8]) -> Vec<(u32, ProtoVal<'_>)> {
    let mut out = Vec::new();
    while !buf.is_empty() {
        let Some((tag, rest)) = read_varint(buf) else {
            break;
        };
        buf = rest;
        let field = (tag >> 3) as u32;
        let wire_type = tag & 7;
        match wire_type {
            0 => {
                let Some((_, r)) = read_varint(buf) else {
                    break;
                };
                buf = r;
                out.push((field, ProtoVal::Varint));
            }
            1 => {
                if buf.len() < 8 {
                    break;
                }
                buf = &buf[8..];
                out.push((field, ProtoVal::Fixed));
            }
            2 => {
                let Some((len, r)) = read_varint(buf) else {
                    break;
                };
                let len = len as usize;
                if r.len() < len {
                    break;
                }
                out.push((field, ProtoVal::Bytes(&r[..len])));
                buf = &r[len..];
            }
            5 => {
                if buf.len() < 4 {
                    break;
                }
                buf = &buf[4..];
                out.push((field, ProtoVal::Fixed));
            }
            _ => break,
        }
    }
    out
}

pub(crate) fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut val = 0u64;
    let mut shift = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if shift >= 64 {
            return None;
        }
        val |= u64::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some((val, &buf[i + 1..]));
        }
        shift += 7;
    }
    None
}

pub(crate) fn resolve_room_id(table_name: &str, map: &HashMap<String, String>) -> String {
    let md5 = table_name
        .strip_prefix("Msg_")
        .unwrap_or(table_name)
        .to_ascii_lowercase();
    map.get(&md5)
        .cloned()
        .unwrap_or_else(|| format!("unknown:{md5}"))
}

pub fn md5_hex(s: &str) -> String {
    hex::encode(Md5::digest(s.as_bytes()))
}
