//! Readable extraction for rich WeChat message XML payloads (stickers, video channels,
//! mini-programs, transfers, red envelopes, locations, contact cards, VoIP, and system notices).
use std::collections::HashMap;

use quick_xml::{events::Event, Reader};

#[derive(Debug, Clone, Default)]
pub struct RichMessageInfo {
    pub readable_text: Option<String>,
    pub sticker_md5: Option<String>,
    pub sticker_cdn_url: Option<String>,
    pub transfer_id: Option<String>,
}

/// Parse readable display text and optional metadata from a WeChat message payload.
pub fn parse_rich_message(
    msg_type: i64,
    sub_type: i64,
    body_raw: &str,
    emoticon_captions: &HashMap<String, String>,
) -> RichMessageInfo {
    match (msg_type, sub_type) {
        // Stickers / emoticons
        (47, _) | (49, 8) => parse_sticker(body_raw, emoticon_captions),
        // Location
        (48, _) => parse_location(body_raw),
        // Contact card (personal + WeCom / OpenIM)
        (42, _) => parse_contact_card(body_raw, false),
        (66, _) => parse_contact_card(body_raw, true),
        // VoIP voice/video call
        (50, _) => RichMessageInfo {
            readable_text: Some("[语音/视频通话]".into()),
            ..Default::default()
        },
        // System / pat / recall notices
        (10000, _) | (10002, _) => RichMessageInfo {
            readable_text: Some(strip_xml_tags(body_raw)),
            ..Default::default()
        },
        // Composite appmsg (type 49)
        (49, 51) | (49, 63) => parse_finder_feed(body_raw, sub_type == 63),
        (49, 33) | (49, 36) => parse_mini_program(body_raw),
        (49, 2000) => parse_transfer(body_raw),
        (49, 2001) | (49, 2003) => parse_red_envelope(body_raw),
        (49, 17) => RichMessageInfo {
            readable_text: Some(
                extract_tag_text(body_raw, "title")
                    .map(|t| format!("[位置共享] {t}"))
                    .unwrap_or_else(|| "[位置共享]".into()),
            ),
            ..Default::default()
        },
        (49, 47) => RichMessageInfo {
            readable_text: extract_tag_text(body_raw, "content")
                .map(|c| strip_xml_tags(&c))
                .or_else(|| extract_tag_text(body_raw, "title")),
            ..Default::default()
        },
        (49, 62) => RichMessageInfo {
            readable_text: Some(
                extract_tag_text(body_raw, "title")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| strip_xml_tags(body_raw)),
            ),
            ..Default::default()
        },
        (49, 87) => parse_group_announcement_card(body_raw),
        (49, 124) => parse_wechat_gift(body_raw),
        (49, 3)
        | (49, 4)
        | (49, 5)
        | (49, 24)
        | (49, 44)
        | (49, 53)
        | (49, 68)
        | (49, 92)
        | (49, 135) => parse_link_card(body_raw, sub_type),
        (49, 1) => RichMessageInfo {
            readable_text: extract_tag_text(body_raw, "title"),
            ..Default::default()
        },
        (49, _) => parse_generic_appmsg_fallback(body_raw),
        _ => RichMessageInfo::default(),
    }
}

fn parse_sticker(xml: &str, captions: &HashMap<String, String>) -> RichMessageInfo {
    let md5 = extract_attr(xml, "md5").map(|s| s.to_ascii_lowercase());
    let cdn = extract_attr(xml, "cdnurl").or_else(|| extract_attr(xml, "thumburl"));
    let cap = md5
        .as_deref()
        .and_then(|m| captions.get(m))
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty());
    let label = match cap {
        Some(c) => format!("[表情: {c}]"),
        None => "[表情]".to_string(),
    };
    RichMessageInfo {
        readable_text: Some(label),
        sticker_md5: md5,
        sticker_cdn_url: cdn,
        transfer_id: None,
    }
}

fn parse_location(xml: &str) -> RichMessageInfo {
    let poi = extract_attr(xml, "poiname").unwrap_or_default();
    let label = extract_attr(xml, "label").unwrap_or_default();
    let text = match (poi.trim().is_empty(), label.trim().is_empty()) {
        (false, false) if poi != label => format!("[位置] {poi} ({label})"),
        (false, _) => format!("[位置] {poi}"),
        (true, false) => format!("[位置] {label}"),
        (true, true) => "[位置]".to_string(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_contact_card(xml: &str, is_wecom: bool) -> RichMessageInfo {
    let nick = extract_xml_attr(xml, "nickname").unwrap_or_default();
    let prefix = if is_wecom {
        "[企业微信名片]"
    } else {
        "[名片]"
    };
    let text = if nick.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix} {nick}")
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_group_announcement_card(xml: &str) -> RichMessageInfo {
    let inner = extract_tag_text(xml, "announcement").unwrap_or_default();
    let desc = if !inner.is_empty() {
        extract_tag_text(&inner, "datadesc")
            .or_else(|| extract_tag_text(&inner, "desc"))
            .unwrap_or_default()
    } else {
        extract_tag_text(xml, "des")
            .or_else(|| extract_tag_text(xml, "title"))
            .unwrap_or_default()
    };
    let text = if desc.is_empty() {
        "[群公告]".to_string()
    } else {
        format!("[群公告] {desc}")
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_wechat_gift(xml: &str) -> RichMessageInfo {
    let wish = extract_tag_text(xml, "wishmessage").unwrap_or_default();
    let title = extract_tag_text(xml, "title").unwrap_or_default();
    let text = if !wish.is_empty() {
        format!("[微信礼物] {wish}")
    } else if !title.is_empty() && title != "微信礼物" {
        format!("[微信礼物] {title}")
    } else {
        "[微信礼物]".to_string()
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_generic_appmsg_fallback(xml: &str) -> RichMessageInfo {
    let trimmed = xml.trim_start();
    if !(trimmed.starts_with("<?xml") || trimmed.starts_with("<msg")) {
        return RichMessageInfo::default();
    }
    let title = extract_tag_text(xml, "title").unwrap_or_default();
    let des = extract_tag_text(xml, "des").unwrap_or_default();
    let content = extract_tag_text(xml, "content")
        .map(|c| strip_xml_tags(&c))
        .unwrap_or_default();
    let text = match (title.is_empty(), des.is_empty()) {
        (false, false) if des != title => format!("[卡片] {title} — {des}"),
        (false, _) => format!("[卡片] {title}"),
        (true, false) => format!("[卡片] {des}"),
        (true, true) if !content.is_empty() => content,
        _ => "[卡片]".to_string(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_finder_feed(xml: &str, is_live: bool) -> RichMessageInfo {
    let nick = extract_tag_text(xml, "nickname").unwrap_or_default();
    let desc = extract_tag_text(xml, "desc")
        .or_else(|| extract_tag_text(xml, "title"))
        .unwrap_or_default();
    let prefix = if is_live {
        "[视频号直播]"
    } else {
        "[视频号]"
    };
    let text = match (nick.is_empty(), desc.is_empty()) {
        (false, false) => format!("{prefix} {nick}: {desc}"),
        (false, true) => format!("{prefix} {nick}"),
        (true, false) => format!("{prefix} {desc}"),
        (true, true) => prefix.to_string(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_mini_program(xml: &str) -> RichMessageInfo {
    let app = extract_tag_text(xml, "sourcedisplayname").unwrap_or_default();
    let title = extract_tag_text(xml, "title").unwrap_or_default();
    let text = match (app.is_empty(), title.is_empty()) {
        (false, false) => format!("[小程序 · {app}] {title}"),
        (false, true) => format!("[小程序 · {app}]"),
        (true, false) => format!("[小程序] {title}"),
        (true, true) => "[小程序]".to_string(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedTransfer {
    pub amount: Option<String>,
    pub memo: Option<String>,
    pub pay_subtype: Option<String>,
    pub transfer_id: Option<String>,
}

/// Extract structured transfer fields (`feedesc`, `pay_memo`, `paysubtype`, `transferid`) from WeChat XML.
pub fn extract_transfer_details(xml: &str) -> ParsedTransfer {
    ParsedTransfer {
        amount: extract_tag_text(xml, "feedesc"),
        memo: extract_tag_text(xml, "pay_memo"),
        pay_subtype: extract_tag_text(xml, "paysubtype"),
        transfer_id: extract_tag_text(xml, "transferid"),
    }
}

/// Extract red-envelope greeting / wish text from WeChat XML.
pub fn extract_red_envelope_wish(xml: &str) -> Option<String> {
    extract_tag_text(xml, "sendertitle")
        .or_else(|| extract_tag_text(xml, "receivertitle"))
        .or_else(|| extract_tag_text(xml, "title"))
}

fn parse_transfer(xml: &str) -> RichMessageInfo {
    let parsed = extract_transfer_details(xml);
    let fee = parsed.amount.unwrap_or_default();
    let memo = parsed.memo.unwrap_or_default();
    let sub = parsed.pay_subtype.unwrap_or_default();
    let tid = parsed.transfer_id;
    let status = match sub.as_str() {
        "1" => "发起转账",
        "3" => "已收款",
        "4" => "已退还",
        _ => "转账",
    };
    let mut text = if fee.is_empty() {
        format!("[{status}]")
    } else {
        format!("[{status} {fee}]")
    };
    if !memo.is_empty() {
        text.push(' ');
        text.push_str(&memo);
    }
    RichMessageInfo {
        readable_text: Some(text),
        transfer_id: tid,
        ..Default::default()
    }
}

fn parse_red_envelope(xml: &str) -> RichMessageInfo {
    let title = extract_red_envelope_wish(xml).unwrap_or_default();
    let text = if title.is_empty() {
        "[微信红包]".to_string()
    } else {
        format!("[微信红包] {title}")
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

fn parse_link_card(xml: &str, sub_type: i64) -> RichMessageInfo {
    let title = extract_tag_text(xml, "title").unwrap_or_default();
    let des = extract_tag_text(xml, "des").unwrap_or_default();
    let label = match sub_type {
        3 | 92 => "[音乐]",
        4 => "[视频链接]",
        5 | 68 => "[链接]",
        24 => "[笔记]",
        _ => "[卡片]",
    };
    let text = match (title.is_empty(), des.is_empty()) {
        (false, false) if des != title => format!("{label} {title} — {des}"),
        (false, _) => format!("{label} {title}"),
        (true, false) => format!("{label} {des}"),
        (true, true) => return RichMessageInfo::default(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

/// Strip XML/HTML tags (such as `<_wc_custom_link_ ...>` in pat/system notices) into plain text.
pub fn strip_xml_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.trim().to_string();
    }
    let mut reader = Reader::from_str(input);
    let mut out = String::new();
    let mut buf = Vec::new();
    let mut skip_depth = 0usize;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "session" | "newmsgid" | "msgid" | "revoketime" | "is_self" | "fromusername"
                ) {
                    skip_depth += 1;
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "session" | "newmsgid" | "msgid" | "revoketime" | "is_self" | "fromusername"
                ) && skip_depth > 0
                {
                    skip_depth -= 1;
                }
            }
            Ok(Event::Text(e)) if skip_depth == 0 => {
                if let Ok(t) = e.unescape() {
                    out.push_str(&t);
                }
            }
            Ok(Event::CData(e)) if skip_depth == 0 => {
                out.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        input.trim().to_string()
    } else {
        collapsed
    }
}

fn extract_tag_text(xml: &str, wanted: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut cur = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                cur = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
            }
            Ok(Event::End(_)) => cur.clear(),
            Ok(Event::Text(e)) if cur == wanted => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            Ok(Event::CData(e)) if cur == wanted => {
                let s = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

/// Extract an XML attribute value, tolerating optional whitespace around `=`
/// (e.g. `<videomsg fromusername = "alice" md5 = "..." />`).
pub fn extract_xml_attr(xml: &str, attr: &str) -> Option<String> {
    let bytes = xml.as_bytes();
    let needle = attr.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = xml[search_from..].find(attr) {
        let pos = search_from + rel;
        // Require attribute boundary before `attr` (whitespace or `<`).
        let boundary_ok = pos == 0 || matches!(bytes[pos - 1], b' ' | b'\t' | b'\n' | b'\r' | b'<');
        let mut i = pos + needle.len();
        if boundary_ok {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i] as char;
                    let rest = &xml[i + 1..];
                    if let Some(end) = rest.find(quote) {
                        let val = rest[..end].trim();
                        if !val.is_empty() {
                            return Some(val.replace("&amp;", "&"));
                        }
                    }
                }
            }
        }
        search_from = pos + needle.len();
    }
    None
}

fn extract_attr(xml: &str, attr: &str) -> Option<String> {
    extract_xml_attr(xml, attr)
}

/// Extract reply title and referenced `<refermsg><svrid>` from a `(49, 57)` quote message,
/// supporting both plain text and `<![CDATA[...]]>` payloads.
pub fn extract_quote_fields(xml: &str) -> Option<(String, Option<i64>)> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut title = None;
    let mut svrid = None;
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
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if stack.ends_with(&["appmsg".into(), "title".into()]) && title.is_none() {
                            title = Some(s.to_string());
                        } else if stack.ends_with(&["refermsg".into(), "svrid".into()])
                            && svrid.is_none()
                        {
                            svrid = s.parse::<i64>().ok();
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    if stack.ends_with(&["appmsg".into(), "title".into()]) && title.is_none() {
                        title = Some(s.to_string());
                    } else if stack.ends_with(&["refermsg".into(), "svrid".into()])
                        && svrid.is_none()
                    {
                        svrid = s.parse::<i64>().ok();
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    title.map(|t| (t, svrid))
}

/// Extract `(display_name, preview_text)` of the quoted `<refermsg>` inside a `(49, 57)` message.
pub fn extract_reply_preview(xml: &str) -> Option<(String, String)> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut disp = String::new();
    let mut content = String::new();
    let mut rtype: i64 = 1;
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
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if stack.ends_with(&["refermsg".into(), "displayname".into()])
                            && disp.is_empty()
                        {
                            disp = s.to_string();
                        } else if stack.ends_with(&["refermsg".into(), "content".into()])
                            && content.is_empty()
                        {
                            content = s.to_string();
                        } else if stack.ends_with(&["refermsg".into(), "type".into()]) {
                            if let Ok(n) = s.parse::<i64>() {
                                rtype = n;
                            }
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    if stack.ends_with(&["refermsg".into(), "displayname".into()])
                        && disp.is_empty()
                    {
                        disp = s.to_string();
                    } else if stack.ends_with(&["refermsg".into(), "content".into()])
                        && content.is_empty()
                    {
                        content = s.to_string();
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if disp.is_empty() && content.is_empty() {
        return None;
    }
    let clean = if content.trim_start().starts_with('<') {
        match rtype {
            3 => "[图片]".to_string(),
            34 => "[语音]".to_string(),
            43 => "[视频]".to_string(),
            47 => "[表情]".to_string(),
            49 => {
                let sub = extract_tag_text(&content, "type")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                parse_rich_message(49, sub, &content, &HashMap::new())
                    .readable_text
                    .or_else(|| extract_tag_text(&content, "title"))
                    .unwrap_or_else(|| "[卡片]".to_string())
            }
            _ => strip_xml_tags(&content),
        }
    } else {
        content
    };
    let preview: String = clean.chars().take(160).collect();
    Some((disp, preview))
}

/// Extract outer title and structured forwarded chat items from a `(49, 19)` merged-forward XML,
/// unpacking the nested `<recorditem><![CDATA[<recordinfo>...</recordinfo>]]></recorditem>` payload.
pub fn extract_forwarded_record(xml: &str) -> (Option<String>, Vec<serde_json::Value>) {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut outer_title = None;
    let mut recorditem_xml = String::new();
    let mut direct_items = Vec::new();
    let mut cur_name = String::new();
    let mut cur_time = String::new();
    let mut cur_desc = String::new();
    let mut in_dataitem = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    in_dataitem = true;
                    cur_name.clear();
                    cur_time.clear();
                    cur_desc.clear();
                }
                stack.push(tag);
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" && in_dataitem {
                    in_dataitem = false;
                    if !cur_desc.is_empty() || !cur_name.is_empty() {
                        direct_items.push(serde_json::json!({
                            "sender": cur_name,
                            "time": cur_time,
                            "text": cur_desc,
                        }));
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if stack.last().map(String::as_str) == Some("recorditem") {
                            recorditem_xml.push_str(s);
                        } else if !in_dataitem
                            && stack.ends_with(&["appmsg".into(), "title".into()])
                            && outer_title.is_none()
                        {
                            outer_title = Some(s.to_string());
                        } else if in_dataitem {
                            match stack.last().map(String::as_str) {
                                Some("sourcename") => cur_name = s.to_string(),
                                Some("sourcetime") => cur_time = s.to_string(),
                                Some("datadesc") => cur_desc = s.to_string(),
                                _ => {}
                            }
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    if stack.last().map(String::as_str) == Some("recorditem") {
                        recorditem_xml.push_str(s);
                    } else if !in_dataitem
                        && stack.ends_with(&["appmsg".into(), "title".into()])
                        && outer_title.is_none()
                    {
                        outer_title = Some(s.to_string());
                    } else if in_dataitem {
                        match stack.last().map(String::as_str) {
                            Some("sourcename") => cur_name = s.to_string(),
                            Some("sourcetime") => cur_time = s.to_string(),
                            Some("datadesc") => cur_desc = s.to_string(),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let items = if !recorditem_xml.is_empty() {
        parse_recordinfo_items(&recorditem_xml)
    } else {
        direct_items
    };
    (outer_title, items)
}

fn parse_recordinfo_items(inner_xml: &str) -> Vec<serde_json::Value> {
    let mut reader = Reader::from_str(inner_xml);
    let mut stack = Vec::new();
    let mut items = Vec::new();
    let mut cur_name = String::new();
    let mut cur_time = String::new();
    let mut cur_desc = String::new();
    let mut cur_title = String::new();
    let mut cur_type = String::new();
    let mut in_dataitem = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    in_dataitem = true;
                    cur_name.clear();
                    cur_time.clear();
                    cur_desc.clear();
                    cur_title.clear();
                    cur_type.clear();
                    for a in e.attributes().flatten() {
                        if a.key.as_ref().eq_ignore_ascii_case(b"datatype") {
                            cur_type = String::from_utf8_lossy(&a.value).into_owned();
                        }
                    }
                }
                stack.push(tag);
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" && in_dataitem {
                    in_dataitem = false;
                    let text = if !cur_desc.is_empty() {
                        cur_desc.clone()
                    } else if !cur_title.is_empty() {
                        cur_title.clone()
                    } else {
                        match cur_type.as_str() {
                            "2" => "[图片]".to_string(),
                            "3" => "[语音]".to_string(),
                            "4" => "[视频]".to_string(),
                            "5" => "[链接]".to_string(),
                            "8" => "[文件]".to_string(),
                            "17" => "[聊天记录]".to_string(),
                            _ => String::new(),
                        }
                    };
                    if !text.is_empty() || !cur_name.is_empty() {
                        items.push(serde_json::json!({
                            "sender": cur_name,
                            "time": cur_time,
                            "text": text,
                        }));
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) if in_dataitem => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        match stack.last().map(String::as_str) {
                            Some("sourcename") => cur_name = s.to_string(),
                            Some("sourcetime") => cur_time = s.to_string(),
                            Some("datadesc") => cur_desc = s.to_string(),
                            Some("datatitle") => cur_title = s.to_string(),
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::CData(e)) if in_dataitem => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    match stack.last().map(String::as_str) {
                        Some("sourcename") => cur_name = s.to_string(),
                        Some("sourcetime") => cur_time = s.to_string(),
                        Some("datadesc") => cur_desc = s.to_string(),
                        Some("datatitle") => cur_title = s.to_string(),
                        _ => {}
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_transfer_finder_miniprogram_location_and_sticker() {
        let mut caps = HashMap::new();
        caps.insert("aabb".repeat(8), "点赞".into());

        let tr = parse_rich_message(
            49,
            2000,
            "<msg><appmsg><wcpayinfo><paysubtype>1</paysubtype><feedesc>￥88.00</feedesc><pay_memo>午饭</pay_memo><transferid>T123</transferid></wcpayinfo></appmsg></msg>",
            &caps,
        );
        assert_eq!(tr.readable_text.as_deref(), Some("[发起转账 ￥88.00] 午饭"));
        assert_eq!(tr.transfer_id.as_deref(), Some("T123"));

        let mp = parse_rich_message(
            49,
            33,
            "<msg><appmsg><title>航班动态</title><sourcedisplayname>航旅纵横</sourcedisplayname></appmsg></msg>",
            &caps,
        );
        assert_eq!(
            mp.readable_text.as_deref(),
            Some("[小程序 · 航旅纵横] 航班动态")
        );

        let loc = parse_rich_message(
            48,
            0,
            r#"<msg><location poiname="人民广场" label="上海市黄浦区" /></msg>"#,
            &caps,
        );
        assert_eq!(
            loc.readable_text.as_deref(),
            Some("[位置] 人民广场 (上海市黄浦区)")
        );

        let st = parse_rich_message(
            47,
            0,
            &format!(
                r#"<msg><emoji md5="{}" cdnurl="https://example.com/e.gif" /></msg>"#,
                "aabb".repeat(8)
            ),
            &caps,
        );
        assert_eq!(st.readable_text.as_deref(), Some("[表情: 点赞]"));

        // Recall notice must strip <revoketime>0</revoketime>
        let rev = parse_rich_message(
            10000,
            0,
            r#"<sysmsg type="revokemsg"><revokemsg><content>"张三" 撤回了一条消息</content><revoketime>0</revoketime></revokemsg></sysmsg>"#,
            &caps,
        );
        assert_eq!(
            rev.readable_text.as_deref(),
            Some("\"张三\" 撤回了一条消息")
        );

        // WeCom contact card (type 66) and whitespace around `=` in attributes
        let wc = parse_rich_message(66, 0, r#"<msg nickname = "小孙" />"#, &caps);
        assert_eq!(wc.readable_text.as_deref(), Some("[企业微信名片] 小孙"));
        assert_eq!(
            extract_xml_attr(
                r#"<videomsg fromusername = "alice" md5 = "0123" />"#,
                "fromusername"
            )
            .as_deref(),
            Some("alice")
        );

        // Merged forward nested <recorditem><![CDATA[<recordinfo>...]]></recorditem>
        let fwd_xml = r#"<msg><appmsg><title>聊天记录</title><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype="1"><sourcename>刘飞</sourcename><sourcetime>2026-11-30 15:03:24</sourcetime><datadesc>正文内容</datadesc></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
        let (ftitle, fitems) = extract_forwarded_record(fwd_xml);
        assert_eq!(ftitle.as_deref(), Some("聊天记录"));
        assert_eq!(fitems.len(), 1);
        assert_eq!(fitems[0]["sender"], "刘飞");
        assert_eq!(fitems[0]["text"], "正文内容");

        // CDATA quote (49, 57) + reply preview
        let qxml = r#"<msg><appmsg><title><![CDATA[@Celia 回复正文]]></title><refermsg><type>1</type><svrid>987654</svrid><displayname>Celia</displayname><content>原消息</content></refermsg></appmsg></msg>"#;
        assert_eq!(
            extract_quote_fields(qxml),
            Some(("@Celia 回复正文".to_string(), Some(987654)))
        );
        assert_eq!(
            extract_reply_preview(qxml),
            Some(("Celia".to_string(), "原消息".to_string()))
        );

        // Group announcement (49, 87) and WeChat gift (49, 124)
        let ann = parse_rich_message(
            49,
            87,
            r#"<msg><appmsg><type>87</type><announcement><![CDATA[<group_notice_item><datalist><dataitem datatype="1"><datadesc>活动通知</datadesc></dataitem></datalist></group_notice_item>]]></announcement></appmsg></msg>"#,
            &caps,
        );
        assert_eq!(ann.readable_text.as_deref(), Some("[群公告] 活动通知"));

        let gift = parse_rich_message(
            49,
            124,
            r#"<msg><appmsg><title>微信礼物</title><type>124</type><ecsgift><wishmessage><![CDATA[一起来抽奖]]></wishmessage></ecsgift></appmsg></msg>"#,
            &caps,
        );
        assert_eq!(gift.readable_text.as_deref(), Some("[微信礼物] 一起来抽奖"));
    }
}
