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
/// recursively unpacking nested `<recorditem><![CDATA[<recordinfo>...</recordinfo>]]></recorditem>`
/// as well as directly nested `<recordxml><recordinfo><datalist><dataitem>` trees.
pub fn extract_forwarded_record(xml: &str) -> (Option<String>, Vec<serde_json::Value>) {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut outer_title = None;
    let mut recorditem_xml = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                stack.push(tag);
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        if stack.last().map(String::as_str) == Some("recorditem") {
                            recorditem_xml.push_str(s);
                        } else if stack.ends_with(&["appmsg".into(), "title".into()])
                            && outer_title.is_none()
                        {
                            outer_title = Some(s.to_string());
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
                    } else if stack.ends_with(&["appmsg".into(), "title".into()])
                        && outer_title.is_none()
                    {
                        outer_title = Some(s.to_string());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let items = if !recorditem_xml.is_empty() {
        parse_recordinfo_items_depth(&recorditem_xml, 0)
    } else {
        parse_recordinfo_items_depth(xml, 0)
    };
    (outer_title, items)
}

const MAX_FORWARD_NESTING_DEPTH: usize = 12;

#[derive(Default)]
struct ForwardItemFrame {
    datatype: String,
    dataid: String,
    sender: String,
    time: String,
    title: String,
    desc: String,
    url: String,
    ext: String,
    nested_recorditem_xml: String,
    nested_title: String,
    children: Vec<serde_json::Value>,
    in_recordinfo: bool,
}

impl ForwardItemFrame {
    fn into_json(mut self, depth: usize) -> Option<serde_json::Value> {
        if !self.nested_recorditem_xml.is_empty() && depth < MAX_FORWARD_NESTING_DEPTH {
            let mut from_cdata =
                parse_recordinfo_items_depth(&self.nested_recorditem_xml, depth + 1);
            self.children.append(&mut from_cdata);
        }

        let is_nested = self.datatype == "17" || !self.children.is_empty();
        let is_link = self.datatype == "5" || !self.url.is_empty();

        let primary_title = if !self.title.is_empty() {
            self.title.clone()
        } else if !self.nested_title.is_empty() {
            self.nested_title.clone()
        } else {
            String::new()
        };

        let text = if is_link {
            if !primary_title.is_empty() {
                primary_title.clone()
            } else if !self.desc.is_empty() {
                self.desc.clone()
            } else {
                "[链接]".to_string()
            }
        } else if is_nested {
            if !self.desc.is_empty() {
                self.desc.clone()
            } else if !primary_title.is_empty() {
                primary_title.clone()
            } else {
                "[聊天记录]".to_string()
            }
        } else if !self.desc.is_empty() {
            self.desc.clone()
        } else if !primary_title.is_empty() {
            primary_title.clone()
        } else {
            match self.datatype.as_str() {
                "2" => "[图片]".to_string(),
                "3" => "[语音]".to_string(),
                "4" => "[视频]".to_string(),
                "5" => "[链接]".to_string(),
                "8" => "[文件]".to_string(),
                "17" => "[聊天记录]".to_string(),
                "19" => "[小程序]".to_string(),
                "22" | "23" => "[视频号]".to_string(),
                _ => String::new(),
            }
        };

        if text.is_empty() && self.sender.is_empty() && self.children.is_empty() {
            return None;
        }

        let mut obj = serde_json::Map::new();
        obj.insert("sender".into(), serde_json::Value::String(self.sender));
        obj.insert("time".into(), serde_json::Value::String(self.time));
        obj.insert("text".into(), serde_json::Value::String(text));
        if !self.datatype.is_empty() {
            obj.insert("datatype".into(), serde_json::Value::String(self.datatype));
        }
        if !self.dataid.is_empty() {
            obj.insert("dataid".into(), serde_json::Value::String(self.dataid));
        }
        if !primary_title.is_empty() {
            obj.insert("title".into(), serde_json::Value::String(primary_title));
        }
        if is_link && !self.desc.is_empty() && self.desc != self.title {
            obj.insert("desc".into(), serde_json::Value::String(self.desc));
        }
        if !self.url.is_empty() {
            obj.insert("url".into(), serde_json::Value::String(self.url));
        }
        if !self.ext.is_empty() {
            obj.insert("ext".into(), serde_json::Value::String(self.ext));
        }
        if !self.children.is_empty() {
            obj.insert("items".into(), serde_json::Value::Array(self.children));
        }
        Some(serde_json::Value::Object(obj))
    }
}

fn parse_recordinfo_items_depth(inner_xml: &str, depth: usize) -> Vec<serde_json::Value> {
    if depth > MAX_FORWARD_NESTING_DEPTH || inner_xml.trim().is_empty() {
        return Vec::new();
    }
    let mut reader = Reader::from_str(inner_xml);
    let mut stack: Vec<String> = Vec::new();
    let mut frames: Vec<ForwardItemFrame> = Vec::new();
    let mut items: Vec<serde_json::Value> = Vec::new();
    let mut buf = Vec::new();

    let feed_text = |stack: &[String], frames: &mut [ForwardItemFrame], s: &str| {
        let Some(frame) = frames.last_mut() else {
            return;
        };
        let Some(cur_tag) = stack.last().map(String::as_str) else {
            return;
        };
        match cur_tag {
            "recorditem" => frame.nested_recorditem_xml.push_str(s),
            "sourcename" if frame.sender.is_empty() => frame.sender = s.to_string(),
            "sourcetime" if frame.time.is_empty() => frame.time = s.to_string(),
            "datatitle" if frame.title.is_empty() => frame.title = s.to_string(),
            "datadesc" if frame.desc.is_empty() => frame.desc = s.to_string(),
            "title" if frame.in_recordinfo && frame.nested_title.is_empty() => {
                frame.nested_title = s.to_string();
            }
            "link" if frame.url.is_empty() => frame.url = s.to_string(),
            "datafmt" if frame.ext.is_empty() => frame.ext = s.to_string(),
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    let mut frame = ForwardItemFrame::default();
                    for a in e.attributes().flatten() {
                        if a.key.as_ref().eq_ignore_ascii_case(b"datatype") {
                            frame.datatype = String::from_utf8_lossy(&a.value).into_owned();
                        } else if a.key.as_ref().eq_ignore_ascii_case(b"dataid") {
                            frame.dataid = String::from_utf8_lossy(&a.value).into_owned();
                        }
                    }
                    frames.push(frame);
                } else if tag == "recordinfo" {
                    if let Some(frame) = frames.last_mut() {
                        frame.in_recordinfo = true;
                    }
                }
                stack.push(tag);
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    if let Some(frame) = frames.pop() {
                        if let Some(val) = frame.into_json(depth + frames.len()) {
                            if let Some(parent) = frames.last_mut() {
                                parent.children.push(val);
                            } else {
                                items.push(val);
                            }
                        }
                    }
                } else if tag == "recordinfo" {
                    if let Some(frame) = frames.last_mut() {
                        frame.in_recordinfo = false;
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        feed_text(&stack, &mut frames, s);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    feed_text(&stack, &mut frames, s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    items
}

/// Media or file reference extracted recursively from a `(49, 19)` merged-forward XML
/// (including nested `<recordxml>` and CDATA `<recorditem>` layers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardedMediaRef {
    pub dataid: String,
    pub datatype: String,
    pub fullmd5: Option<String>,
    pub thumb_md5: Option<String>,
    pub filename: Option<String>,
}

/// Recursively collect all image (`2`), voice (`3`), video (`4`), and file (`8`) media
/// references from a `(49, 19)` merged-forward XML payload.
pub fn extract_forwarded_media_refs(xml: &str) -> Vec<ForwardedMediaRef> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut recorditem_xml = String::new();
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
                if stack.last().map(String::as_str) == Some("recorditem") {
                    if let Ok(t) = e.unescape() {
                        recorditem_xml.push_str(t.trim());
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if stack.last().map(String::as_str) == Some("recorditem") {
                    recorditem_xml.push_str(String::from_utf8_lossy(e.as_ref()).trim());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let mut out = Vec::new();
    if !recorditem_xml.is_empty() {
        collect_forwarded_media_depth(&recorditem_xml, 0, &mut out);
    } else {
        collect_forwarded_media_depth(xml, 0, &mut out);
    }
    out
}

#[derive(Default)]
struct MediaRefFrame {
    datatype: String,
    dataid: String,
    fullmd5: String,
    thumb_md5: String,
    filename: String,
    nested_recorditem_xml: String,
}

fn collect_forwarded_media_depth(inner_xml: &str, depth: usize, out: &mut Vec<ForwardedMediaRef>) {
    if depth > MAX_FORWARD_NESTING_DEPTH || inner_xml.trim().is_empty() {
        return;
    }
    let mut reader = Reader::from_str(inner_xml);
    let mut stack: Vec<String> = Vec::new();
    let mut frames: Vec<MediaRefFrame> = Vec::new();
    let mut buf = Vec::new();

    let feed = |stack: &[String], frames: &mut [MediaRefFrame], s: &str| {
        let Some(frame) = frames.last_mut() else {
            return;
        };
        let Some(tag) = stack.last().map(String::as_str) else {
            return;
        };
        match tag {
            "recorditem" => frame.nested_recorditem_xml.push_str(s),
            "fullmd5" | "md5" if frame.fullmd5.is_empty() => frame.fullmd5 = s.to_ascii_lowercase(),
            "thumbfullmd5" | "thumbmd5" if frame.thumb_md5.is_empty() => {
                frame.thumb_md5 = s.to_ascii_lowercase();
            }
            "datatitle" if frame.filename.is_empty() => frame.filename = s.to_string(),
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    let mut frame = MediaRefFrame::default();
                    for a in e.attributes().flatten() {
                        if a.key.as_ref().eq_ignore_ascii_case(b"datatype") {
                            frame.datatype = String::from_utf8_lossy(&a.value).into_owned();
                        } else if a.key.as_ref().eq_ignore_ascii_case(b"dataid") {
                            frame.dataid = String::from_utf8_lossy(&a.value).into_owned();
                        }
                    }
                    frames.push(frame);
                }
                stack.push(tag);
            }
            Ok(Event::End(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "dataitem" {
                    if let Some(frame) = frames.pop() {
                        if matches!(frame.datatype.as_str(), "2" | "3" | "4" | "8")
                            && (!frame.dataid.is_empty()
                                || !frame.fullmd5.is_empty()
                                || !frame.thumb_md5.is_empty()
                                || !frame.filename.is_empty())
                        {
                            out.push(ForwardedMediaRef {
                                dataid: frame.dataid,
                                datatype: frame.datatype,
                                fullmd5: (!frame.fullmd5.is_empty()).then_some(frame.fullmd5),
                                thumb_md5: (!frame.thumb_md5.is_empty()).then_some(frame.thumb_md5),
                                filename: (!frame.filename.is_empty()).then_some(frame.filename),
                            });
                        }
                        if !frame.nested_recorditem_xml.is_empty() {
                            collect_forwarded_media_depth(
                                &frame.nested_recorditem_xml,
                                depth + 1,
                                out,
                            );
                        }
                    }
                }
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        feed(&stack, &mut frames, s);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    feed(&stack, &mut frames, s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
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

    #[test]
    fn parses_forwarded_links_media_ids_and_nested_records() {
        // 1. Links + image dataid + direct <recordxml> 2-level nested forward
        let xml = r#"<msg><appmsg><title>群聊的聊天记录</title><recorditem><![CDATA[
            <recordinfo><datalist>
                <dataitem datatype="5" dataid="id_link1">
                    <sourcename>江城子</sourcename>
                    <sourcetime>2026-12-10 07:17:00</sourcetime>
                    <datatitle>快捷支付单笔满一千享2倍积分</datatitle>
                    <datadesc>活动期间报名即享双倍积分</datadesc>
                    <weburlitem><link>https://example.com/promo-2x</link></weburlitem>
                </dataitem>
                <dataitem datatype="2" dataid="id_img1">
                    <sourcename>林知夏</sourcename>
                    <sourcetime>2026-12-10 07:18:00</sourcetime>
                </dataitem>
                <dataitem datatype="17" dataid="id_nested1">
                    <sourcename>陈一舟</sourcename>
                    <sourcetime>2026-12-10 07:19:00</sourcetime>
                    <datatitle>早期讨论记录</datatitle>
                    <datadesc>王可: 先按方案B推进</datadesc>
                    <recordxml><recordinfo><title>早期讨论记录</title><datalist>
                        <dataitem datatype="1" dataid="id_inner1">
                            <sourcename>王可</sourcename>
                            <sourcetime>2026-12-09 20:10:00</sourcetime>
                            <datadesc>先按方案B推进</datadesc>
                        </dataitem>
                        <dataitem datatype="17" dataid="id_nested2">
                            <sourcename>周屿</sourcename>
                            <sourcetime>2026-12-09 20:11:00</sourcetime>
                            <datatitle>第三层备忘</datatitle>
                            <recordxml><recordinfo><datalist>
                                <dataitem datatype="1" dataid="id_deep">
                                    <sourcename>周屿</sourcename>
                                    <sourcetime>2026-12-08 18:00:00</sourcetime>
                                    <datadesc>最深层关键词_NESTED_OK</datadesc>
                                </dataitem>
                            </datalist></recordinfo></recordxml>
                        </dataitem>
                    </datalist></recordinfo></recordxml>
                </dataitem>
            </datalist></recordinfo>
        ]]></recorditem></appmsg></msg>"#;

        let (title, items) = extract_forwarded_record(xml);
        assert_eq!(title.as_deref(), Some("群聊的聊天记录"));
        assert_eq!(items.len(), 3);

        assert_eq!(items[0]["datatype"], "5");
        assert_eq!(items[0]["sender"], "江城子");
        assert_eq!(items[0]["text"], "快捷支付单笔满一千享2倍积分");
        assert_eq!(items[0]["desc"], "活动期间报名即享双倍积分");
        assert_eq!(items[0]["url"], "https://example.com/promo-2x");

        assert_eq!(items[1]["datatype"], "2");
        assert_eq!(items[1]["dataid"], "id_img1");
        assert_eq!(items[1]["text"], "[图片]");

        assert_eq!(items[2]["datatype"], "17");
        assert_eq!(items[2]["title"], "早期讨论记录");
        let lvl2 = items[2]["items"].as_array().unwrap();
        assert_eq!(lvl2.len(), 2);
        assert_eq!(lvl2[0]["text"], "先按方案B推进");
        let lvl3 = lvl2[1]["items"].as_array().unwrap();
        assert_eq!(lvl3.len(), 1);
        assert_eq!(lvl3[0]["text"], "最深层关键词_NESTED_OK");

        // 2. CDATA-escaped <recorditem> inside <dataitem datatype="17">
        let cdata_nested = r#"<msg><appmsg><title>外层记录</title><recorditem><![CDATA[<recordinfo><datalist><dataitem datatype="17"><sourcename>Alice</sourcename><datatitle>内层记录</datatitle><recorditem>&lt;recordinfo&gt;&lt;datalist&gt;&lt;dataitem datatype="1"&gt;&lt;sourcename&gt;Bob&lt;/sourcename&gt;&lt;datadesc&gt;转义嵌套正文&lt;/datadesc&gt;&lt;/dataitem&gt;&lt;/datalist&gt;&lt;/recordinfo&gt;</recorditem></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>"#;
        let (_, citems) = extract_forwarded_record(cdata_nested);
        assert_eq!(citems.len(), 1);
        assert_eq!(citems[0]["items"][0]["sender"], "Bob");
        assert_eq!(citems[0]["items"][0]["text"], "转义嵌套正文");
    }
}
