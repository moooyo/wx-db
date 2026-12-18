//! Rich WeChat card extractors: stickers, locations, contact cards, transfers, red packets,
//! finder feeds, mini-programs, link cards, quotes, and reply previews.
use std::collections::HashMap;

use quick_xml::{events::Event, Reader};

use super::{
    extract_tag_text, extract_xml_attr, parse_rich_message, parse_system_message,
    strip_group_xml_prefix, strip_inline_html_tags, strip_xml_tags, RichMessageInfo,
};

pub(super) fn parse_sticker(xml: &str, captions: &HashMap<String, String>) -> RichMessageInfo {
    let md5 = extract_xml_attr(xml, "md5").map(|s| s.to_ascii_lowercase());
    let cdn = extract_xml_attr(xml, "cdnurl").or_else(|| extract_xml_attr(xml, "thumburl"));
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

pub(super) fn parse_location(xml: &str) -> RichMessageInfo {
    let poi = extract_xml_attr(xml, "poiname").unwrap_or_default();
    let label = extract_xml_attr(xml, "label").unwrap_or_default();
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

pub(super) fn parse_contact_card(xml: &str, is_wecom: bool) -> RichMessageInfo {
    let nick = extract_xml_attr(xml, "nickname").unwrap_or_default();
    let corp = if is_wecom {
        extract_xml_attr(xml, "openimdesc").unwrap_or_default()
    } else {
        String::new()
    };
    let prefix = if is_wecom {
        "[企业微信名片]"
    } else {
        "[名片]"
    };
    let text = match (nick.is_empty(), corp.is_empty()) {
        (false, false) => format!("{prefix} {nick} · {corp}"),
        (false, true) => format!("{prefix} {nick}"),
        (true, false) => format!("{prefix} {corp}"),
        (true, true) => prefix.to_string(),
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

pub(super) fn parse_group_announcement_card(xml: &str) -> RichMessageInfo {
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

pub(super) fn parse_wechat_gift(xml: &str) -> RichMessageInfo {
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

pub(super) fn parse_generic_appmsg_fallback(xml: &str) -> RichMessageInfo {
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

pub(super) fn parse_finder_feed(xml: &str, is_live: bool) -> RichMessageInfo {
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

pub(super) fn parse_mini_program(xml: &str) -> RichMessageInfo {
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
    pub payer: Option<String>,
    pub receiver: Option<String>,
}

/// Map WeChat transfer `<paysubtype>` values to normalized `transfers.status_code`:
/// `1` = pending, `3`/`8` = received, `4`/`9` = refunded, `5`/`10` = expired.
pub fn transfer_status_code_from_subtype(sub: Option<&str>) -> Option<i64> {
    match sub.map(str::trim)? {
        "1" => Some(1),
        "3" | "8" => Some(3),
        "4" | "9" => Some(4),
        "5" | "10" => Some(5),
        _ => None,
    }
}

/// Extract structured transfer fields (`feedesc`, `pay_memo`, `paysubtype`, `transferid`,
/// `payer_username`, `receiver_username`) from WeChat XML in a single pass.
pub fn extract_transfer_details(xml: &str) -> ParsedTransfer {
    let mut parsed = ParsedTransfer::default();
    let Some(start) = xml.find('<') else {
        return parsed;
    };
    let mut reader = Reader::from_str(&xml[start..]);
    let mut cur = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                cur = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
            }
            Ok(Event::End(_)) => cur.clear(),
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    let s = t.trim();
                    if !s.is_empty() {
                        assign_transfer_tag(&mut parsed, &cur, s);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                let s = raw.trim();
                if !s.is_empty() {
                    assign_transfer_tag(&mut parsed, &cur, s);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    parsed
}

fn assign_transfer_tag(parsed: &mut ParsedTransfer, tag: &str, val: &str) {
    match tag {
        "feedesc" if parsed.amount.is_none() => parsed.amount = Some(val.to_string()),
        "pay_memo" if parsed.memo.is_none() => parsed.memo = Some(val.to_string()),
        "paysubtype" if parsed.pay_subtype.is_none() => parsed.pay_subtype = Some(val.to_string()),
        "transferid" if parsed.transfer_id.is_none() => parsed.transfer_id = Some(val.to_string()),
        "payer_username" if parsed.payer.is_none() => parsed.payer = Some(val.to_string()),
        "receiver_username" if parsed.receiver.is_none() => parsed.receiver = Some(val.to_string()),
        _ => {}
    }
}

/// Extract red-envelope greeting / wish text from WeChat XML.
pub fn extract_red_envelope_wish(xml: &str) -> Option<String> {
    extract_tag_text(xml, "sendertitle")
        .or_else(|| extract_tag_text(xml, "receivertitle"))
        .or_else(|| extract_tag_text(xml, "title"))
}

pub(super) fn parse_transfer(xml: &str) -> RichMessageInfo {
    let parsed = extract_transfer_details(xml);
    let fee = parsed.amount.unwrap_or_default();
    let memo = parsed.memo.unwrap_or_default();
    let sub = parsed.pay_subtype.unwrap_or_default();
    let tid = parsed.transfer_id;
    let status = match sub.as_str() {
        "1" => "发起转账",
        "3" | "8" => "已收款",
        "4" | "9" => "已退还",
        "5" | "10" => "已过期",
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

/// Return true if a `(49, 2001)` WeChat pay XML payload is actually a group split bill (`群收款`).
pub fn is_group_split_xml(xml: &str) -> bool {
    xml.contains("newaa_3x")
        || xml.contains("b9a794071ca79264fb48909c24f2c6cc")
        || xml.contains("wxpay://c2cbizmessagehandler/hongbao/receivehongbao") && xml.contains("群收款")
}

pub(super) fn parse_red_envelope(xml: &str) -> RichMessageInfo {
    let title = extract_red_envelope_wish(xml).unwrap_or_default();
    let label = if is_group_split_xml(xml) {
        "[群收款]"
    } else {
        "[微信红包]"
    };
    let text = if title.is_empty() {
        label.to_string()
    } else {
        format!("{label} {title}")
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

/// Composite `msg_type = 49` sub-types rendered as link / music / article cards.
pub const LINK_CARD_SUB_TYPES: &[i64] = &[3, 4, 5, 24, 44, 53, 68, 92, 135];

pub fn is_link_card_sub_type(sub_type: i64) -> bool {
    LINK_CARD_SUB_TYPES.contains(&sub_type)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkCardMeta {
    pub url: Option<String>,
    pub source: Option<String>,
}

/// Validate a link card URL as an openable `http(s)` URL, rejecting WeChat upgrade / error stubs
/// and relative mini-program paths.
pub fn is_usable_external_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("support.weixin.qq.com/update")
        || lower.contains("common_page__upgrade")
        || lower.contains("mp.weixin.qq.com/mp/waerrpage")
        || lower.contains("support.weixin.qq.com/cgi-bin/mmsupportacctnodeweb-bin/pages/notsupport")
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn sanitize_link_source(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.contains('<') || s.chars().count() > 64 {
        return None;
    }
    Some(s.to_string())
}

/// Extract the external target URL and source app/publisher display name from a WeChat
/// `<msg><appmsg>...</appmsg></msg>` link-card XML payload.
pub fn extract_link_card_meta(xml: &str) -> LinkCardMeta {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;

    let mut stack: Vec<String> = Vec::new();
    let mut cur_buf = String::new();
    let mut capturing = false;

    let mut appmsg_url: Option<String> = None;
    let mut appmsg_lowurl: Option<String> = None;
    let mut fallback_url: Option<String> = None;
    let mut appname: Option<String> = None;
    let mut sourcedisplayname: Option<String> = None;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                let parent = stack.last().map(String::as_str);
                capturing = matches!(
                    (parent, tag.as_str()),
                    (_, "url")
                        | (Some("appmsg"), "lowurl" | "sourcedisplayname" | "appname")
                        | (Some("appinfo"), "appname")
                );
                cur_buf.clear();
                stack.push(tag);
            }
            Ok(Event::End(_)) => {
                let leaf = stack.pop();
                let parent = stack.last().map(String::as_str);
                if capturing {
                    let val = cur_buf.trim();
                    if !val.is_empty() {
                        match (parent, leaf.as_deref()) {
                            (Some("appmsg"), Some("url")) if appmsg_url.is_none() => {
                                appmsg_url = is_usable_external_url(val);
                            }
                            (Some("appmsg"), Some("lowurl")) if appmsg_lowurl.is_none() => {
                                appmsg_lowurl = is_usable_external_url(val);
                            }
                            (_, Some("url")) if fallback_url.is_none() => {
                                fallback_url = is_usable_external_url(val);
                            }
                            (Some("appinfo" | "appmsg"), Some("appname")) if appname.is_none() => {
                                appname = sanitize_link_source(val);
                            }
                            (Some("appmsg"), Some("sourcedisplayname"))
                                if sourcedisplayname.is_none() =>
                            {
                                sourcedisplayname = sanitize_link_source(val);
                            }
                            _ => {}
                        }
                    }
                    cur_buf.clear();
                    capturing = false;
                }
            }
            Ok(Event::Text(e)) if capturing => {
                if let Ok(t) = e.unescape() {
                    cur_buf.push_str(&t);
                }
            }
            Ok(Event::CData(e)) if capturing => {
                cur_buf.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    LinkCardMeta {
        url: appmsg_url.or(appmsg_lowurl).or(fallback_url),
        source: appname.or(sourcedisplayname),
    }
}

pub(super) fn parse_link_card(xml: &str, sub_type: i64) -> RichMessageInfo {
    let title = extract_tag_text(xml, "title")
        .map(|s| strip_inline_html_tags(&s))
        .unwrap_or_default();
    let des = extract_tag_text(xml, "des")
        .map(|s| strip_inline_html_tags(&s))
        .unwrap_or_default();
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
        (true, true) => {
            if let Some(url) = extract_tag_text(xml, "url")
                .and_then(|u| is_usable_external_url(&u))
            {
                format!("{label} {url}")
            } else {
                label.to_string()
            }
        }
    };
    RichMessageInfo {
        readable_text: Some(text),
        ..Default::default()
    }
}

/// Extract reply title and referenced `<refermsg><svrid>` from a `(49, 57)` quote message,
/// supporting both plain text and `<![CDATA[...]]>` payloads.
pub fn extract_quote_fields(xml: &str) -> Option<(String, Option<i64>)> {
    let mut reader = Reader::from_str(xml);
    let mut stack = Vec::new();
    let mut title: Option<String> = None;
    let mut svrid = None;
    let mut saw_refermsg = false;
    let mut saw_title_tag = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "refermsg" {
                    saw_refermsg = true;
                }
                stack.push(tag);
                if stack.ends_with(&["appmsg".into(), "title".into()]) {
                    saw_title_tag = true;
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if tag == "title" && stack.last().map(String::as_str) == Some("appmsg") {
                    saw_title_tag = true;
                }
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    if stack.ends_with(&["appmsg".into(), "title".into()]) {
                        title.get_or_insert_with(String::new).push_str(&t);
                    } else if stack.ends_with(&["refermsg".into(), "svrid".into()])
                        && svrid.is_none()
                    {
                        svrid = t.trim().parse::<i64>().ok();
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                if stack.ends_with(&["appmsg".into(), "title".into()]) {
                    title.get_or_insert_with(String::new).push_str(&raw);
                } else if stack.ends_with(&["refermsg".into(), "svrid".into()]) && svrid.is_none() {
                    svrid = raw.trim().parse::<i64>().ok();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if let Some(raw_title) = title {
        let cleaned = strip_inline_html_tags(raw_title.trim());
        return Some((cleaned, svrid));
    }
    if saw_refermsg || saw_title_tag {
        return Some((String::new(), svrid));
    }
    None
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
                    if stack.ends_with(&["refermsg".into(), "displayname".into()]) {
                        disp.push_str(&t);
                    } else if stack.ends_with(&["refermsg".into(), "content".into()]) {
                        content.push_str(&t);
                    } else if stack.ends_with(&["refermsg".into(), "type".into()]) {
                        if let Ok(n) = t.trim().parse::<i64>() {
                            rtype = n;
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = String::from_utf8_lossy(e.as_ref());
                if stack.ends_with(&["refermsg".into(), "displayname".into()]) {
                    disp.push_str(&raw);
                } else if stack.ends_with(&["refermsg".into(), "content".into()]) {
                    content.push_str(&raw);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let disp = disp.trim().to_string();
    let content = content.trim().to_string();
    if disp.is_empty() && content.is_empty() {
        return None;
    }
    let body = strip_group_xml_prefix(&content);
    let clean = if body.starts_with('<') || matches!(rtype, 3 | 34 | 43 | 47 | 62) {
        match rtype {
            3 => "[图片]".to_string(),
            34 => "[语音]".to_string(),
            43 | 62 => "[视频]".to_string(),
            47 => "[表情]".to_string(),
            48 => parse_location(body)
                .readable_text
                .unwrap_or_else(|| "[位置]".to_string()),
            42 => parse_contact_card(body, false)
                .readable_text
                .unwrap_or_else(|| "[名片]".to_string()),
            66 | 67 => parse_contact_card(body, true)
                .readable_text
                .unwrap_or_else(|| "[企业微信名片]".to_string()),
            49 => {
                let sub = extract_tag_text(body, "type")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
                parse_rich_message(49, sub, body, &HashMap::new())
                    .readable_text
                    .or_else(|| extract_tag_text(body, "title"))
                    .unwrap_or_else(|| "[卡片]".to_string())
            }
            10000 | 10002 => parse_system_message(body),
            _ => strip_xml_tags(body),
        }
    } else {
        strip_inline_html_tags(body)
    };
    let preview: String = clean.chars().take(160).collect();
    Some((disp, preview))
}
