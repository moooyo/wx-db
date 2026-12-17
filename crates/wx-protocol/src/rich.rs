//! Readable extraction for rich WeChat message XML payloads (stickers, video channels,
//! mini-programs, transfers, red envelopes, locations, contact cards, VoIP, and system notices).
use std::collections::HashMap;

use quick_xml::{events::Event, Reader};
use serde::{Deserialize, Serialize};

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
        // Image rows whose body accidentally retained raw <msg><img ...> XML as text
        (3, _) if body_raw.trim_start().starts_with('<') => RichMessageInfo {
            readable_text: Some(String::new()),
            ..Default::default()
        },
        // Stickers / emoticons
        (47, _) | (49, 8) => parse_sticker(body_raw, emoticon_captions),
        // Location
        (48, _) => parse_location(body_raw),
        // Contact card (personal + WeCom / OpenIM / WeCom kefu)
        (42, _) => parse_contact_card(body_raw, false),
        (66, _) | (67, _) => parse_contact_card(body_raw, true),
        // Legacy micro-video / sight
        (62, _) => RichMessageInfo {
            readable_text: Some("[视频]".into()),
            ..Default::default()
        },
        // VoIP voice/video call
        (50, _) => RichMessageInfo {
            readable_text: Some("[语音/视频通话]".into()),
            ..Default::default()
        },
        // System / pat / recall notices
        (10000, _) | (10002, _) => RichMessageInfo {
            readable_text: Some(parse_system_message(body_raw)),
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

fn parse_transfer(xml: &str) -> RichMessageInfo {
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

fn parse_red_envelope(xml: &str) -> RichMessageInfo {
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

/// Strip inline HTML anchor/custom-link tags (e.g. `<a href="...">text</a>`) while preserving
/// visible text and line breaks.
pub fn strip_inline_html_tags(input: &str) -> String {
    if !input.contains('<') {
        return input.to_string();
    }
    let lower = input.to_ascii_lowercase();
    if !(lower.contains("<a ")
        || lower.contains("<a>")
        || lower.contains("</a>")
        || lower.contains("<_wc_")
        || lower.contains("<br")
        || lower.contains("<span"))
    {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &input[i..];
            let rest_low = rest.to_ascii_lowercase();
            let is_known_tag = rest_low.starts_with("<a ")
                || rest_low.starts_with("<a>")
                || rest_low.starts_with("</a>")
                || rest_low.starts_with("<_wc_")
                || rest_low.starts_with("</_wc_")
                || rest_low.starts_with("<br")
                || rest_low.starts_with("<span")
                || rest_low.starts_with("</span");
            if is_known_tag {
                if let Some(close) = rest.find('>') {
                    if rest_low.starts_with("<br") {
                        out.push('\n');
                    }
                    i += close + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_string()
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

fn parse_link_card(xml: &str, sub_type: i64) -> RichMessageInfo {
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

/// Collapse runs of ASCII/Unicode whitespace into single spaces and trim ends.
fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Read an XML attribute value from a `quick_xml` start/empty tag event.
fn event_attr(e: &quick_xml::events::BytesStart<'_>, wanted: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref().eq_ignore_ascii_case(wanted.as_bytes()) {
            if let Ok(v) = attr.unescape_value() {
                return Some(v.into_owned());
            }
        }
    }
    None
}

/// Find the `<sysmsg ...>` slice (case-insensitive) inside a system message body.
fn find_sysmsg_slice(input: &str) -> Option<&str> {
    if let Some(pos) = input.find("<sysmsg") {
        return Some(&input[pos..]);
    }
    let lower = input.to_ascii_lowercase();
    let pos = lower.find("<sysmsg")?;
    input.get(pos..)
}

struct SysMsgLinkAcc {
    name: String,
    hidden: bool,
    members: Vec<String>,
    has_memberlist: bool,
    separator: Option<String>,
    plain: Option<String>,
    title: Option<String>,
    content: Option<String>,
}

/// Parse `<sysmsg type="sysmsgtemplate">` into `(plain, template, link_map)`.
fn parse_sysmsgtemplate_parts(xml: &str) -> Option<(String, String, HashMap<String, String>)> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    let mut in_ct = false;
    let mut ct_depth = 0usize;
    let mut plain = String::new();
    let mut template = String::new();

    let mut links: HashMap<String, String> = HashMap::new();
    let mut cur_link: Option<SysMsgLinkAcc> = None;
    let mut link_depth = 0usize;
    let mut cur_member_nick = String::new();
    let mut cur_member_user = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                stack.push(tag.clone());
                let depth = stack.len();

                if !in_ct && tag == "content_template" {
                    in_ct = true;
                    ct_depth = depth;
                } else if in_ct && cur_link.is_none() && tag == "link" && depth == ct_depth + 2 {
                    let name = event_attr(&e, "name").unwrap_or_default();
                    let hidden = event_attr(&e, "hidden")
                        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                    if !name.is_empty() {
                        cur_link = Some(SysMsgLinkAcc {
                            name,
                            hidden,
                            members: Vec::new(),
                            has_memberlist: false,
                            separator: None,
                            plain: None,
                            title: None,
                            content: None,
                        });
                        link_depth = depth;
                    }
                } else if let Some(ref mut lk) = cur_link {
                    let rel = depth.saturating_sub(link_depth);
                    match (rel, tag.as_str()) {
                        (1, "memberlist") => lk.has_memberlist = true,
                        (1, "separator") => lk.separator = Some(String::new()),
                        (1, "plain") => lk.plain = Some(String::new()),
                        (1, "title") => lk.title = Some(String::new()),
                        (1, "content") => lk.content = Some(String::new()),
                        (2, "member") => {
                            cur_member_nick.clear();
                            cur_member_user.clear();
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if in_ct && cur_link.is_none() && tag == "link" && stack.len() == ct_depth + 1 {
                    if let Some(name) = event_attr(&e, "name").filter(|s| !s.is_empty()) {
                        links.insert(name, String::new());
                    }
                }
            }
            Ok(Event::End(_)) => {
                let depth = stack.len();
                let popped = stack.pop().unwrap_or_default();
                if let Some(ref mut lk) = cur_link {
                    let rel = depth.saturating_sub(link_depth);
                    if rel == 2 && popped == "member" {
                        let nn = cur_member_nick.trim();
                        let un = cur_member_user.trim();
                        if !nn.is_empty() {
                            lk.members.push(nn.to_string());
                        } else if !un.is_empty() {
                            lk.members.push(un.to_string());
                        }
                        cur_member_nick.clear();
                        cur_member_user.clear();
                    } else if depth == link_depth {
                        let finished = cur_link.take().expect("cur_link is Some");
                        let val = if finished.hidden {
                            String::new()
                        } else if finished.has_memberlist && !finished.members.is_empty() {
                            let sep = finished.separator.as_deref().unwrap_or("、");
                            finished.members.join(sep)
                        } else if let Some(p) = finished.plain {
                            p.trim().to_string()
                        } else if let Some(t) = finished.title {
                            t.trim().to_string()
                        } else if let Some(c) = finished.content {
                            c.trim().to_string()
                        } else {
                            String::new()
                        };
                        links.insert(finished.name, val);
                    }
                } else if in_ct && depth == ct_depth {
                    break;
                }
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    push_sysmsgtemplate_text(
                        &t,
                        in_ct,
                        ct_depth,
                        &stack,
                        cur_link.as_mut().map(|lk| (link_depth, lk)),
                        &mut plain,
                        &mut template,
                        &mut cur_member_nick,
                        &mut cur_member_user,
                    );
                }
            }
            Ok(Event::CData(e)) => {
                let t = String::from_utf8_lossy(e.as_ref());
                push_sysmsgtemplate_text(
                    &t,
                    in_ct,
                    ct_depth,
                    &stack,
                    cur_link.as_mut().map(|lk| (link_depth, lk)),
                    &mut plain,
                    &mut template,
                    &mut cur_member_nick,
                    &mut cur_member_user,
                );
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    if !in_ct {
        return None;
    }
    Some((plain.trim().to_string(), template.trim().to_string(), links))
}

#[allow(clippy::too_many_arguments)]
fn push_sysmsgtemplate_text(
    text: &str,
    in_ct: bool,
    ct_depth: usize,
    stack: &[String],
    cur_link: Option<(usize, &mut SysMsgLinkAcc)>,
    plain: &mut String,
    template: &mut String,
    cur_member_nick: &mut String,
    cur_member_user: &mut String,
) {
    if !in_ct {
        return;
    }
    let depth = stack.len();
    let Some(cur_tag) = stack.last().map(String::as_str) else {
        return;
    };
    if let Some((link_depth, lk)) = cur_link {
        let rel = depth.saturating_sub(link_depth);
        match (rel, cur_tag) {
            (1, "separator") => {
                if let Some(s) = lk.separator.as_mut() {
                    s.push_str(text);
                }
            }
            (1, "plain") => {
                if let Some(s) = lk.plain.as_mut() {
                    s.push_str(text);
                }
            }
            (1, "title") => {
                if let Some(s) = lk.title.as_mut() {
                    s.push_str(text);
                }
            }
            (1, "content") => {
                if let Some(s) = lk.content.as_mut() {
                    s.push_str(text);
                }
            }
            (3, "nickname")
                if stack
                    .get(depth.saturating_sub(2))
                    .is_some_and(|p| p == "member") =>
            {
                cur_member_nick.push_str(text);
            }
            (3, "username")
                if stack
                    .get(depth.saturating_sub(2))
                    .is_some_and(|p| p == "member") =>
            {
                cur_member_user.push_str(text);
            }
            _ => {}
        }
    } else if depth == ct_depth + 1 {
        match cur_tag {
            "plain" => plain.push_str(text),
            "template" => template.push_str(text),
            _ => {}
        }
    }
}

fn has_template_placeholder(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b'$' {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn parse_sysmsgtemplate(xml: &str) -> Option<String> {
    let (plain, template, links) = parse_sysmsgtemplate_parts(xml)?;
    if !plain.is_empty() && !has_template_placeholder(&plain) {
        let out = collapse_ws(&plain);
        if !out.is_empty() {
            return Some(out);
        }
    }
    if template.is_empty() {
        return None;
    }
    let mut rendered = template;
    for (name, val) in &links {
        let token = format!("${name}$");
        if rendered.contains(&token) {
            rendered = rendered.replace(&token, val);
        }
    }
    rendered = rendered.replace("\\n", " ");
    let out = collapse_ws(&rendered);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// If `input` is a WeChat `<sysmsg type="sysmsgtemplate">` group-rename notice, return the new group name.
pub fn extract_group_rename_name(input: &str) -> Option<String> {
    let xml = find_sysmsg_slice(input)?;
    let (_, template, links) = parse_sysmsgtemplate_parts(xml)?;
    let is_rename = template.contains("修改群名为")
        || template
            .to_ascii_lowercase()
            .contains("changed the group name to");
    if !is_rename {
        return None;
    }
    links
        .get("remark")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_revokemsgcontent(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut direct_text = String::new();
    let mut string_content = String::new();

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
                    if stack.len() >= 2
                        && stack[stack.len() - 2] == "revokemsgcontent"
                        && stack[stack.len() - 1] == "text"
                    {
                        direct_text.push_str(&t);
                    } else if stack.last().is_some_and(|s| s == "stringcontent") {
                        string_content.push_str(&t);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let t = String::from_utf8_lossy(e.as_ref());
                if stack.len() >= 2
                    && stack[stack.len() - 2] == "revokemsgcontent"
                    && stack[stack.len() - 1] == "text"
                {
                    direct_text.push_str(&t);
                } else if stack.last().is_some_and(|s| s == "stringcontent") {
                    string_content.push_str(&t);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let primary = collapse_ws(&direct_text);
    if !primary.is_empty() {
        return Some(primary);
    }
    let fallback = collapse_ws(&string_content);
    if !fallback.is_empty() {
        return Some(fallback);
    }
    None
}

fn parse_editrevokecontent(xml: &str) -> Option<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut direct_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                stack.push(String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase());
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(e)) => {
                if stack.len() >= 2
                    && stack[stack.len() - 2] == "editrevokecontent"
                    && stack[stack.len() - 1] == "text"
                {
                    if let Ok(t) = e.unescape() {
                        direct_text.push_str(&t);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if stack.len() >= 2
                    && stack[stack.len() - 2] == "editrevokecontent"
                    && stack[stack.len() - 1] == "text"
                {
                    direct_text.push_str(&String::from_utf8_lossy(e.as_ref()));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    let out = collapse_ws(&direct_text);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn parse_revokemsg(xml: &str) -> Option<String> {
    let text = extract_tag_text(xml, "replacemsg").or_else(|| extract_tag_text(xml, "content"))?;
    let out = collapse_ws(&text);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn parse_mmchatroomtopmsg(xml: &str) -> Option<String> {
    let nick = extract_tag_text(xml, "nickname").unwrap_or_default();
    let user = extract_tag_text(xml, "username").unwrap_or_default();
    let op = extract_tag_text(xml, "op").unwrap_or_default();
    let who = if !nick.is_empty() { nick } else { user };
    let action = if op == "2" {
        "移除了置顶消息"
    } else {
        "置顶了一条消息"
    };
    if who.is_empty() {
        Some(action.to_string())
    } else {
        Some(format!("\"{who}\" {action}"))
    }
}

/// Parse WeChat system messages (`msg_type` 10000 / 10002), handling structured `<sysmsg>`
/// payloads (`sysmsgtemplate`, `revokemsgcontent`, `editrevokecontent`, `revokemsg`,
/// `mmchatroomtopmsg`) and falling back to [`strip_xml_tags`] for custom-link/plain notices.
pub fn parse_system_message(input: &str) -> String {
    if let Some(xml) = find_sysmsg_slice(input) {
        let mut reader = Reader::from_str(xml);
        let mut buf = Vec::new();
        let mut sysmsg_type = String::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) if e.name().as_ref().eq_ignore_ascii_case(b"sysmsg") => {
                    sysmsg_type = event_attr(&e, "type")
                        .unwrap_or_default()
                        .to_ascii_lowercase();
                    break;
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        let parsed = match sysmsg_type.as_str() {
            "sysmsgtemplate" => parse_sysmsgtemplate(xml),
            "revokemsgcontent" => parse_revokemsgcontent(xml),
            "editrevokecontent" => parse_editrevokecontent(xml),
            "revokemsg" => parse_revokemsg(xml),
            "mmchatroomtopmsg" => parse_mmchatroomtopmsg(xml),
            _ => None,
        };
        if let Some(text) = parsed {
            return text;
        }
    }
    strip_xml_tags(input)
}

/// Replace inline `$wxid_...$` placeholders (e.g. Hongbao receipt notices) using `lookup`.
pub fn resolve_inline_wxid_placeholders<F>(text: &str, mut lookup: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    if !text.contains("$wxid_") {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && text[i..].starts_with("$wxid_") {
            let start = i + 1;
            let mut j = start + "wxid_".len();
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > start + "wxid_".len() && j < bytes.len() && bytes[j] == b'$' {
                let handle = &text[start..j];
                if let Some(name) = lookup(handle).filter(|s| !s.trim().is_empty()) {
                    out.push_str(name.trim());
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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
                            return Some(
                                val.replace("&quot;", "\"")
                                    .replace("&apos;", "'")
                                    .replace("&lt;", "<")
                                    .replace("&gt;", ">")
                                    .replace("&amp;", "&"),
                            );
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

/// Parse WeChat `<solitaire>` XML payload into human-readable numbered lines.
pub fn parse_solitaire_content<F>(input: &str, mut lookup: F) -> String
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(pos) = input.find("<solitaire") else {
        return input.to_string();
    };
    let xml = &input[pos..];
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    let mut in_content = false;
    let mut in_item = false;
    let mut item_text = String::new();
    let mut item_user = String::new();
    let mut item_sep = String::new();
    let mut lines: Vec<String> = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                stack.push(tag.clone());
                if tag == "content" && stack.len() == 2 {
                    in_content = true;
                } else if in_content && tag == "i" && stack.len() == 3 {
                    in_item = true;
                    item_text.clear();
                    item_user.clear();
                    item_sep.clear();
                }
            }
            Ok(Event::End(_)) => {
                let depth = stack.len();
                let popped = stack.pop().unwrap_or_default();
                if in_item && popped == "i" && depth == 3 {
                    in_item = false;
                    let idx = lines.len() + 1;
                    let sep = if item_sep.trim().is_empty() {
                        "."
                    } else {
                        item_sep.trim()
                    };
                    let body = item_text.trim();
                    let label = if !body.is_empty() {
                        body.to_string()
                    } else {
                        let u = item_user.trim();
                        if !u.is_empty() {
                            lookup(u).unwrap_or_else(|| u.to_string())
                        } else {
                            String::new()
                        }
                    };
                    if !label.is_empty() {
                        lines.push(format!("{idx}{sep} {label}"));
                    }
                } else if in_content && popped == "content" && depth == 2 {
                    in_content = false;
                }
            }
            Ok(Event::Text(e)) if in_item && stack.len() == 4 => {
                if let Ok(t) = e.unescape() {
                    match stack.last().map(String::as_str) {
                        Some("c") => item_text.push_str(&t),
                        Some("u") => item_user.push_str(&t),
                        Some("s") => item_sep.push_str(&t),
                        _ => {}
                    }
                }
            }
            Ok(Event::CData(e)) if in_item && stack.len() == 4 => {
                let t = String::from_utf8_lossy(e.as_ref());
                match stack.last().map(String::as_str) {
                    Some("c") => item_text.push_str(&t),
                    Some("u") => item_user.push_str(&t),
                    Some("s") => item_sep.push_str(&t),
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    if lines.is_empty() {
        input.to_string()
    } else {
        lines.join("\n")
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

/// Strip a leading WeChat group-chat `sender_handle:\n` prefix when followed by XML.
fn strip_group_xml_prefix(s: &str) -> &str {
    let trimmed = s.trim_start();
    if trimmed.starts_with('<') {
        return trimmed;
    }
    if let Some((prefix, rest)) = trimmed.split_once('\n') {
        let p = prefix.trim();
        let r = rest.trim_start();
        if p.ends_with(':')
            && p.len() <= 80
            && !p.contains(' ')
            && r.starts_with('<')
        {
            return r;
        }
    }
    trimmed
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
    let title = outer_title.or_else(|| {
        let trimmed = xml.trim_start();
        if trimmed.starts_with('<') || !items.is_empty() {
            Some("[聊天记录]".to_string())
        } else {
            None
        }
    });
    (title, items)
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

// ============================================================================
// Structured RichPayload (frontend-ready tagged enum)
// ============================================================================

/// Structured, frontend-ready payload for rich WeChat message cards so the UI
/// never needs regex heuristics over formatted display text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RichPayload {
    Transfer {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memo: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pay_subtype: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transfer_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receiver: Option<String>,
    },
    RedPacket {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wish: Option<String>,
        #[serde(default)]
        is_group_split: bool,
    },
    Location {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        poi: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lat: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lng: Option<String>,
    },
    ContactCard {
        nickname: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alias: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
    },
    VoipCall {
        /// `"video"` or `"voice"`.
        media_type: String,
        text: String,
    },
    Channels {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default)]
        is_live: bool,
    },
    MiniProgram {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Music {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artist: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Announcement {
        text: String,
    },
    Gift {
        title: String,
    },
    LinkCard {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desc: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default)]
        is_service_notice: bool,
    },
    Sticker {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        md5: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },
    System {
        text: String,
    },
}

/// Return true if a WeChat sender handle is a known service-notice account
/// (`notifymessage`, WeChat Pay `gh_3dfda90e39d6`, or `*@hardcode`).
pub fn is_service_notice_sender(sender: &str) -> bool {
    let s = sender.trim();
    s == "notifymessage" || s == "gh_3dfda90e39d6" || s.ends_with("@hardcode")
}

fn is_service_notice_text(text: &str) -> bool {
    text.contains("交易提醒") || text.contains("支付") || text.contains("通知")
}

fn is_service_notice_source(source: &str) -> bool {
    let s = source.trim();
    is_service_notice_sender(s) || s == "服务通知" || s == "微信支付"
}

fn is_service_notice_xml(xml: &str) -> bool {
    if xml.contains("gh_3dfda90e39d6")
        || xml.contains("notifymessage")
        || xml.contains("<template_detail")
        || xml.contains("<template_header")
    {
        return true;
    }
    for tag in ["fromusername", "sourceusername", "username"] {
        if let Some(val) = extract_tag_text(xml, tag) {
            if is_service_notice_sender(&val) {
                return true;
            }
        }
    }
    false
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn strip_prefix_trimmed<'a>(text: &'a str, prefixes: &[&str]) -> &'a str {
    let trimmed = text.trim();
    for p in prefixes {
        if let Some(rest) = trimmed.strip_prefix(p) {
            return rest.trim();
        }
    }
    trimmed
}

fn strip_link_card_prefix(text: &str) -> &str {
    strip_prefix_trimmed(text, &["[链接]", "[视频链接]", "[音乐]", "[笔记]", "[卡片]"])
}

fn extract_currency_amount(s: &str) -> Option<String> {
    for (idx, ch) in s.char_indices() {
        if matches!(ch, '¥' | '￥' | '$') {
            let after = &s[idx + ch.len_utf8()..];
            let mut end = 0usize;
            let mut has_digit = false;
            for (rel, c) in after.char_indices() {
                if c.is_ascii_digit() {
                    has_digit = true;
                    end = rel + c.len_utf8();
                } else if matches!(c, '.' | ',') {
                    end = rel + c.len_utf8();
                } else {
                    break;
                }
            }
            if has_digit {
                let raw_num = after[..end].trim_end_matches(['.', ',']);
                let sym = if ch == '￥' { '¥' } else { ch };
                return Some(format!("{sym}{raw_num}"));
            }
        }
    }
    None
}

fn extract_sticker_caption_from_text(display_text: &str) -> Option<String> {
    let trimmed = display_text.trim();
    if trimmed.is_empty() || trimmed == "[表情]" {
        return None;
    }
    for prefix in ["[表情:", "[表情："] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let inner = rest.strip_suffix(']').unwrap_or(rest).trim();
            return (!inner.is_empty()).then(|| inner.to_string());
        }
    }
    Some(trimmed.to_string())
}

#[derive(Default)]
struct LocationAttrs {
    poi: Option<String>,
    label: Option<String>,
    lat: Option<String>,
    lng: Option<String>,
}

fn extract_location_attrs(xml: &str) -> LocationAttrs {
    let mut out = LocationAttrs::default();
    let Some(start) = xml.find('<') else {
        return out;
    };
    let mut reader = Reader::from_str(&xml[start..]);
    reader.config_mut().check_end_names = false;
    let mut buf = Vec::new();
    let mut found_loc_tag = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e))
                if e.name().as_ref().eq_ignore_ascii_case(b"location") =>
            {
                found_loc_tag = true;
                out.poi = event_attr(&e, "poiname").and_then(|s| non_empty(&s));
                out.label = event_attr(&e, "label").and_then(|s| non_empty(&s));
                out.lat = event_attr(&e, "x")
                    .or_else(|| event_attr(&e, "lat"))
                    .or_else(|| event_attr(&e, "latitude"))
                    .and_then(|s| non_empty(&s));
                out.lng = event_attr(&e, "y")
                    .or_else(|| event_attr(&e, "lng"))
                    .or_else(|| event_attr(&e, "longitude"))
                    .and_then(|s| non_empty(&s));
                break;
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if !found_loc_tag {
        out.poi = extract_xml_attr(xml, "poiname").and_then(|s| non_empty(&s));
        out.label = extract_xml_attr(xml, "label").and_then(|s| non_empty(&s));
        out.lat = extract_xml_attr(xml, "x")
            .or_else(|| extract_xml_attr(xml, "lat"))
            .and_then(|s| non_empty(&s));
        out.lng = extract_xml_attr(xml, "y")
            .or_else(|| extract_xml_attr(xml, "lng"))
            .and_then(|s| non_empty(&s));
    }
    out
}

/// Split formatted `"{poi} ({label})"` from `parse_location` without breaking
/// parentheses inside `poi` (such as `"星巴克(国贸店)"`).
fn split_location_display(clean: &str) -> (Option<String>, Option<String>) {
    let clean = clean.trim();
    if clean.is_empty() {
        return (None, None);
    }
    if clean.ends_with(')') {
        let mut depth = 0usize;
        let mut open_idx = None;
        for (idx, ch) in clean.char_indices().rev() {
            match ch {
                ')' => depth += 1,
                '(' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        open_idx = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(open) = open_idx {
            // `parse_location` formats `{poi} ({label})` with a space before `(`.
            // A POI like `"星巴克(国贸店)"` has no whitespace before `(` and must stay intact.
            if open > 0 && clean[..open].ends_with(char::is_whitespace) {
                let poi = clean[..open].trim();
                let label = clean[open + 1..clean.len() - 1].trim();
                if !poi.is_empty() && !label.is_empty() {
                    return (Some(poi.to_string()), Some(label.to_string()));
                }
            }
        }
    }
    (Some(clean.to_string()), None)
}

#[derive(Default)]
struct VoipXmlFields {
    bubble_msg: Option<String>,
    room_type: Option<String>,
    invite_type: Option<String>,
    duration: Option<i64>,
}

fn extract_voip_fields(xml: &str) -> VoipXmlFields {
    let mut out = VoipXmlFields::default();
    let Some(start) = xml.find('<') else {
        return out;
    };
    let mut reader = Reader::from_str(&xml[start..]);
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<String> = Vec::new();
    let mut buf = Vec::new();
    let mut cur_text = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                stack.push(String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase());
                cur_text.clear();
            }
            Ok(Event::End(_)) => {
                let leaf = stack.pop();
                let parent = stack.last().map(String::as_str);
                let val = cur_text.trim();
                if !val.is_empty() {
                    match (parent, leaf.as_deref()) {
                        (Some("voipbubblemsg" | "voipmsg"), Some("msg"))
                            if out.bubble_msg.is_none() =>
                        {
                            out.bubble_msg = Some(val.to_string());
                        }
                        (_, Some("room_type")) if out.room_type.is_none() => {
                            out.room_type = Some(val.to_string());
                        }
                        (_, Some("invitetype")) if out.invite_type.is_none() => {
                            out.invite_type = Some(val.to_string());
                        }
                        (_, Some("duration")) if out.duration.is_none() => {
                            out.duration = val.parse::<i64>().ok();
                        }
                        _ => {}
                    }
                }
                cur_text.clear();
            }
            Ok(Event::Text(e)) => {
                if let Ok(t) = e.unescape() {
                    cur_text.push_str(&t);
                }
            }
            Ok(Event::CData(e)) => {
                cur_text.push_str(&String::from_utf8_lossy(e.as_ref()));
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn format_voip_duration(secs: i64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("通话时长 {mins:02}:{rem:02}")
}

/// Split formatted music display text into `(title, artist)` without splitting
/// unspaced hyphens inside titles such as `"A-B - Artist"` or `"Anti-Hero"`.
fn split_music_display(clean: &str) -> (String, Option<String>) {
    let clean = clean.trim();
    if clean.is_empty() {
        return ("音乐".to_string(), None);
    }
    for sep in [" — ", " – ", " - "] {
        if let Some((left, right)) = clean.split_once(sep) {
            let title = left.trim();
            let artist = right.trim();
            if !title.is_empty() {
                return (
                    title.to_string(),
                    (!artist.is_empty()).then(|| artist.to_string()),
                );
            }
        }
    }
    for sep in ['—', '–'] {
        if let Some((left, right)) = clean.split_once(sep) {
            let title = left.trim();
            let artist = right.trim();
            if !title.is_empty() {
                return (
                    title.to_string(),
                    (!artist.is_empty()).then(|| artist.to_string()),
                );
            }
        }
    }
    (clean.to_string(), None)
}

/// Extract a structured [`RichPayload`] directly from raw WeChat XML (`xml_body`) at ingest or
/// reparse time, avoiding regex guessing over formatted Chinese display strings.
pub fn extract_rich_payload(
    msg_type: i64,
    sub_type: i64,
    xml_body: &str,
    display_text: &str,
) -> Option<RichPayload> {
    let xml = strip_group_xml_prefix(xml_body);
    match (msg_type, sub_type) {
        // 1. Sticker / Emoticon
        (47, _) | (49, 8) => {
            let md5 = extract_xml_attr(xml, "md5").map(|s| s.to_ascii_lowercase());
            let caption = extract_sticker_caption_from_text(display_text).or_else(|| {
                (msg_type == 49)
                    .then(|| extract_tag_text(xml, "title"))
                    .flatten()
                    .filter(|s| s != "[表情]")
            });
            Some(RichPayload::Sticker { md5, caption })
        }

        // 2. Transfer
        (49, 2000) => {
            let p = extract_transfer_details(xml);
            let has_xml_fields = p.amount.is_some()
                || p.memo.is_some()
                || p.pay_subtype.is_some()
                || p.transfer_id.is_some()
                || p.payer.is_some()
                || p.receiver.is_some();
            if !has_xml_fields {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            Some(RichPayload::Transfer {
                amount: p.amount.map(|a| a.replace('￥', "¥")),
                memo: p.memo,
                pay_subtype: p.pay_subtype,
                transfer_id: p.transfer_id,
                payer: p.payer,
                receiver: p.receiver,
            })
        }

        // 3. Red Packet / Group Split Bill
        (49, 2001) | (49, 2003) => {
            let is_group_split =
                is_group_split_xml(xml) || display_text.trim_start().starts_with("[群收款]");
            let wish = extract_red_envelope_wish(xml).or_else(|| {
                let stripped = strip_prefix_trimmed(display_text, &["[群收款]", "[微信红包]", "[红包]"]);
                non_empty(stripped)
            });
            Some(RichPayload::RedPacket {
                wish,
                is_group_split,
            })
        }

        // 4. Location & Live Location Share
        (48, _) => {
            let loc = extract_location_attrs(xml);
            if loc.poi.is_none() && loc.label.is_none() && loc.lat.is_none() && loc.lng.is_none() {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            Some(RichPayload::Location {
                poi: loc.poi,
                label: loc.label,
                lat: loc.lat,
                lng: loc.lng,
            })
        }
        (49, 17) => {
            let poi = extract_tag_text(xml, "title").or_else(|| {
                let stripped = strip_prefix_trimmed(display_text, &["[位置共享]", "[位置]"]);
                non_empty(stripped)
            });
            let label = extract_tag_text(xml, "des");
            let loc = extract_location_attrs(xml);
            Some(RichPayload::Location {
                poi: poi.or(loc.poi),
                label: label.or(loc.label),
                lat: loc.lat,
                lng: loc.lng,
            })
        }

        // 5. Contact Card (personal + WeCom / OpenIM / Kefu)
        (42, _) | (66, _) | (67, _) => {
            let is_wecom = matches!(msg_type, 66 | 67);
            let nick = extract_xml_attr(xml, "nickname").and_then(|s| non_empty(&s));
            let alias = extract_xml_attr(xml, "alias")
                .and_then(|s| non_empty(&s))
                .or_else(|| {
                    is_wecom
                        .then(|| extract_xml_attr(xml, "openimdesc"))
                        .flatten()
                        .and_then(|s| non_empty(&s))
                });
            let username = extract_xml_attr(xml, "username").and_then(|s| non_empty(&s));
            if nick.is_none() && alias.is_none() && username.is_none() {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            let nickname = nick
                .or_else(|| {
                    let stripped = strip_prefix_trimmed(
                        display_text,
                        &["[企业微信名片]", "[微信客服名片]", "[名片]"],
                    );
                    non_empty(stripped)
                })
                .or_else(|| alias.clone())
                .unwrap_or_else(|| "联系人".to_string());
            Some(RichPayload::ContactCard {
                nickname,
                alias,
                username,
            })
        }

        // 6. VoIP Voice / Video Call
        (50, _) => {
            let fields = extract_voip_fields(xml);
            let xml_lower = xml.to_ascii_lowercase();
            let stripped_display = strip_prefix_trimmed(display_text, &["[语音/视频通话]"]);
            let media_type = match fields
                .room_type
                .as_deref()
                .or(fields.invite_type.as_deref())
            {
                Some("0") => "video",
                Some("1") => "voice",
                _ if xml_lower.contains("voip_content_video") => "video",
                _ if xml_lower.contains("voip_content_voice") => "voice",
                _ if (stripped_display.contains("视频") && !stripped_display.contains("语音/视频"))
                    || (xml.contains("视频") && !xml.contains("语音/视频")) =>
                {
                    "video"
                }
                _ => "voice",
            };
            let text = fields
                .bubble_msg
                .or_else(|| fields.duration.filter(|&d| d > 0).map(format_voip_duration))
                .or_else(|| non_empty(stripped_display))
                .unwrap_or_else(|| {
                    if xml_lower.contains("voip_content_video") {
                        "视频通话".to_string()
                    } else if xml_lower.contains("voip_content_voice") {
                        "语音通话".to_string()
                    } else {
                        "语音/视频通话".to_string()
                    }
                });
            Some(RichPayload::VoipCall {
                media_type: media_type.to_string(),
                text,
            })
        }

        // 7. Channels Video / Live
        (49, 51) | (49, 63) => {
            let is_live = sub_type == 63;
            let author = extract_tag_text(xml, "nickname");
            let title = extract_tag_text(xml, "desc").or_else(|| extract_tag_text(xml, "title"));
            if author.is_none() && title.is_none() {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            Some(RichPayload::Channels {
                author,
                title,
                is_live,
            })
        }

        // 8. Mini-Program
        (49, 33) | (49, 36) => {
            let app_name = extract_tag_text(xml, "sourcedisplayname")
                .or_else(|| extract_tag_text(xml, "appname"));
            let title = extract_tag_text(xml, "title");
            if app_name.is_none() && title.is_none() {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            Some(RichPayload::MiniProgram { app_name, title })
        }

        // 9. Music Card
        (49, 3) => {
            let meta = extract_link_card_meta(xml);
            let url = meta.url.or_else(|| {
                extract_tag_text(xml, "dataurl").and_then(|u| is_usable_external_url(&u))
            });
            let raw_title = extract_tag_text(xml, "title")
                .map(|s| strip_inline_html_tags(&s))
                .and_then(|s| non_empty(&s));
            let raw_artist = extract_tag_text(xml, "des")
                .map(|s| strip_inline_html_tags(&s))
                .and_then(|s| non_empty(&s));
            if raw_title.is_none() && raw_artist.is_none() && url.is_none() {
                return derive_rich_payload_from_text(msg_type, sub_type, display_text, None, None);
            }
            let (title, artist) = match (raw_title, raw_artist) {
                (Some(t), Some(a)) if a != t => (t, Some(a)),
                (Some(t), _) => (t, None),
                (None, Some(a)) => (a, None),
                (None, None) => {
                    let clean = strip_prefix_trimmed(display_text, &["[音乐]"]);
                    if !clean.is_empty() {
                        split_music_display(clean)
                    } else {
                        (url.clone().unwrap_or_else(|| "音乐".to_string()), None)
                    }
                }
            };
            Some(RichPayload::Music { title, artist, url })
        }

        // 10. Group Announcement Card
        (49, 87) => {
            let inner = extract_tag_text(xml, "announcement").unwrap_or_default();
            let desc = if !inner.is_empty() {
                extract_tag_text(&inner, "datadesc").or_else(|| extract_tag_text(&inner, "desc"))
            } else {
                extract_tag_text(xml, "des").or_else(|| extract_tag_text(xml, "title"))
            };
            let text = desc.unwrap_or_else(|| {
                strip_prefix_trimmed(display_text, &["[群公告]"]).to_string()
            });
            Some(RichPayload::Announcement { text })
        }

        // 11. WeChat Gift
        (49, 124) => {
            let wish = extract_tag_text(xml, "wishmessage").and_then(|s| non_empty(&s));
            let xml_title = extract_tag_text(xml, "title").and_then(|s| non_empty(&s));
            let title = wish
                .or_else(|| xml_title.filter(|t| t != "微信礼物"))
                .or_else(|| non_empty(strip_prefix_trimmed(display_text, &["[微信礼物]"])))
                .unwrap_or_else(|| "微信礼物".to_string());
            Some(RichPayload::Gift { title })
        }

        // 12. Link / Video-Link / Note / Service-Notice Cards
        (49, sub) if is_link_card_sub_type(sub) => {
            let meta = extract_link_card_meta(xml);
            let raw_title = extract_tag_text(xml, "title")
                .map(|s| strip_inline_html_tags(&s))
                .and_then(|s| non_empty(&s));
            let raw_desc = extract_tag_text(xml, "des")
                .map(|s| strip_inline_html_tags(&s))
                .and_then(|s| non_empty(&s));
            if raw_title.is_none() && raw_desc.is_none() && meta.url.is_none() && meta.source.is_none()
            {
                return derive_rich_payload_from_text(
                    msg_type,
                    sub_type,
                    display_text,
                    None,
                    None,
                );
            }
            let (title, desc) = match (raw_title, raw_desc) {
                (Some(t), Some(d)) if d != t => (t, Some(d)),
                (Some(t), _) => (t, None),
                (None, Some(d)) => (d, None),
                (None, None) => {
                    let fallback = strip_link_card_prefix(display_text);
                    if !fallback.is_empty() {
                        if let Some((l, r)) = fallback.split_once(" — ") {
                            (l.trim().to_string(), non_empty(r))
                        } else {
                            (fallback.to_string(), None)
                        }
                    } else {
                        (meta.url.clone().unwrap_or_else(|| "链接".to_string()), None)
                    }
                }
            };
            let is_service_notice = is_service_notice_xml(xml)
                || meta.source.as_deref().is_some_and(is_service_notice_source)
                || is_service_notice_text(&title)
                || desc.as_deref().is_some_and(is_service_notice_text);
            Some(RichPayload::LinkCard {
                title,
                desc,
                url: meta.url,
                source: meta.source,
                is_service_notice,
            })
        }

        // 13. System / Recall / Pat Notices
        (10000, _) | (10002, _) => {
            let trimmed_disp = display_text.trim();
            let text = if !xml.trim().is_empty() {
                let parsed = parse_system_message(xml);
                if parsed.contains("$wxid_")
                    && !trimmed_disp.is_empty()
                    && !trimmed_disp.contains("$wxid_")
                    && !trimmed_disp.starts_with('<')
                {
                    trimmed_disp.to_string()
                } else if !parsed.is_empty() {
                    parsed
                } else {
                    trimmed_disp.to_string()
                }
            } else {
                trimmed_disp.to_string()
            };
            Some(RichPayload::System { text })
        }

        _ => None,
    }
}

/// Server-side fallback deriving a [`RichPayload`] from formatted `display_text` and optional
/// `link_url`/`link_source` metadata for legacy rows that do not yet have `rich` stored in
/// `meta_json`.
pub fn derive_rich_payload_from_text(
    msg_type: i64,
    sub_type: i64,
    display_text: &str,
    link_url: Option<&str>,
    link_source: Option<&str>,
) -> Option<RichPayload> {
    let trimmed = display_text.trim();
    match (msg_type, sub_type) {
        // 1. Sticker / Emoticon
        (47, _) | (49, 8) => Some(RichPayload::Sticker {
            md5: None,
            caption: extract_sticker_caption_from_text(trimmed),
        }),

        // 2. Transfer
        (49, 2000) => {
            let (amount, memo, pay_subtype) = if let Some(rest) = trimmed.strip_prefix('[') {
                if let Some((inner, tail)) = rest.split_once(']') {
                    let sub = if inner.starts_with("发起转账") || inner.starts_with("待收款") {
                        Some("1".to_string())
                    } else if inner.starts_with("已收款") {
                        Some("3".to_string())
                    } else if inner.starts_with("已退还") {
                        Some("4".to_string())
                    } else if inner.starts_with("已过期") {
                        Some("5".to_string())
                    } else {
                        None
                    };
                    let amt = extract_currency_amount(inner);
                    (amt, non_empty(tail), sub)
                } else {
                    (extract_currency_amount(trimmed), None, None)
                }
            } else {
                (extract_currency_amount(trimmed), None, None)
            };
            Some(RichPayload::Transfer {
                amount,
                memo,
                pay_subtype,
                transfer_id: None,
                payer: None,
                receiver: None,
            })
        }

        // 3. Red Packet / Group Split Bill
        (49, 2001) | (49, 2003) => {
            let is_group_split = trimmed.starts_with("[群收款]");
            let stripped = if is_group_split {
                strip_prefix_trimmed(trimmed, &["[群收款]"])
            } else {
                strip_prefix_trimmed(trimmed, &["[微信红包]", "[红包]"])
            };
            Some(RichPayload::RedPacket {
                wish: non_empty(stripped),
                is_group_split,
            })
        }

        // 4. Location & Live Location Share
        (48, _) | (49, 17) => {
            let clean = strip_prefix_trimmed(trimmed, &["[位置共享]", "[位置]"]);
            let (poi, label) = split_location_display(clean);
            Some(RichPayload::Location {
                poi,
                label,
                lat: None,
                lng: None,
            })
        }

        // 5. Contact Card
        (42, _) | (66, _) | (67, _) => {
            let is_wecom = matches!(msg_type, 66 | 67);
            let clean =
                strip_prefix_trimmed(trimmed, &["[企业微信名片]", "[微信客服名片]", "[名片]"]);
            let (nickname, alias) = if is_wecom {
                if let Some((n, corp)) = clean.split_once(" · ") {
                    (
                        non_empty(n).unwrap_or_else(|| "联系人".to_string()),
                        non_empty(corp),
                    )
                } else {
                    (non_empty(clean).unwrap_or_else(|| "联系人".to_string()), None)
                }
            } else {
                (non_empty(clean).unwrap_or_else(|| "联系人".to_string()), None)
            };
            Some(RichPayload::ContactCard {
                nickname,
                alias,
                username: None,
            })
        }

        // 6. VoIP Voice / Video Call
        (50, _) => {
            let clean = strip_prefix_trimmed(trimmed, &["[语音/视频通话]"]);
            let text = non_empty(clean).unwrap_or_else(|| "语音/视频通话".to_string());
            let media_type = if text.contains("视频") && !text.contains("语音/视频") {
                "video"
            } else {
                "voice"
            };
            Some(RichPayload::VoipCall {
                media_type: media_type.to_string(),
                text,
            })
        }

        // 7. Channels Video / Live
        (49, 51) | (49, 63) => {
            let is_live = sub_type == 63 || trimmed.starts_with("[视频号直播]");
            let clean = strip_prefix_trimmed(trimmed, &["[视频号直播]", "[视频号]"]);
            let (author, title) = if let Some((a, t)) = clean.split_once(": ") {
                (non_empty(a), non_empty(t))
            } else {
                (None, non_empty(clean))
            };
            Some(RichPayload::Channels {
                author,
                title,
                is_live,
            })
        }

        // 8. Mini-Program
        (49, 33) | (49, 36) => {
            let (app_name, title) = if let Some(rest) = trimmed.strip_prefix("[小程序") {
                if let Some((header, tail)) = rest.split_once(']') {
                    let app = header
                        .trim()
                        .strip_prefix('·')
                        .and_then(non_empty);
                    (app, non_empty(tail))
                } else {
                    (None, non_empty(trimmed))
                }
            } else {
                (None, non_empty(trimmed))
            };
            Some(RichPayload::MiniProgram { app_name, title })
        }

        // 9. Music Card
        (49, 3) => {
            let clean = strip_prefix_trimmed(trimmed, &["[音乐]"]);
            let (title, artist) = split_music_display(clean);
            let url = link_url.and_then(non_empty);
            Some(RichPayload::Music { title, artist, url })
        }

        // 10. Group Announcement Card
        (49, 87) => {
            let text = strip_prefix_trimmed(trimmed, &["[群公告]"]).to_string();
            Some(RichPayload::Announcement { text })
        }

        // 11. WeChat Gift
        (49, 124) => {
            let title = non_empty(strip_prefix_trimmed(trimmed, &["[微信礼物]"]))
                .unwrap_or_else(|| "微信礼物".to_string());
            Some(RichPayload::Gift { title })
        }

        // 12. Link / Video-Link / Note / Service-Notice Cards
        (49, sub) if is_link_card_sub_type(sub) => {
            let raw_card = strip_link_card_prefix(trimmed);
            let url = link_url.and_then(non_empty);
            let source = link_source.and_then(non_empty);
            let (title, desc) = if let Some((l, r)) = raw_card.split_once(" — ") {
                (
                    non_empty(l)
                        .or_else(|| url.clone())
                        .unwrap_or_else(|| "链接".to_string()),
                    non_empty(r),
                )
            } else {
                (
                    non_empty(raw_card)
                        .or_else(|| url.clone())
                        .unwrap_or_else(|| "链接".to_string()),
                    None,
                )
            };
            let is_service_notice = source.as_deref().is_some_and(is_service_notice_source)
                || is_service_notice_text(raw_card);
            Some(RichPayload::LinkCard {
                title,
                desc,
                url,
                source,
                is_service_notice,
            })
        }

        // 13. System / Recall / Pat Notices
        (10000, _) | (10002, _) => {
            let text = if trimmed.contains('<') {
                parse_system_message(trimmed)
            } else {
                trimmed.to_string()
            };
            Some(RichPayload::System { text })
        }

        _ => None,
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
            "<msg><appmsg><wcpayinfo><paysubtype>1</paysubtype><feedesc>￥88.00</feedesc><pay_memo>午饭</pay_memo><transferid>T123</transferid><payer_username><![CDATA[wxid_a]]></payer_username><receiver_username><![CDATA[wxid_b]]></receiver_username></wcpayinfo></appmsg></msg>",
            &caps,
        );
        assert_eq!(tr.readable_text.as_deref(), Some("[发起转账 ￥88.00] 午饭"));
        assert_eq!(tr.transfer_id.as_deref(), Some("T123"));
        let details = extract_transfer_details(
            "wxid_a:\n<msg><appmsg><wcpayinfo><paysubtype>9</paysubtype><feedesc><![CDATA[¥1.00]]></feedesc><transferid>T9</transferid><payer_username><![CDATA[wxid_a]]></payer_username><receiver_username><![CDATA[wxid_b]]></receiver_username></wcpayinfo></appmsg></msg>",
        );
        assert_eq!(details.payer.as_deref(), Some("wxid_a"));
        assert_eq!(details.receiver.as_deref(), Some("wxid_b"));
        assert_eq!(
            transfer_status_code_from_subtype(details.pay_subtype.as_deref()),
            Some(4)
        );
        assert_eq!(transfer_status_code_from_subtype(Some("10")), Some(5));
        assert_eq!(transfer_status_code_from_subtype(Some("8")), Some(3));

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

    #[test]
    fn parses_all_structured_sysmsg_variants_and_group_renames() {
        let caps = HashMap::new();

        // 1. sysmsgtemplate group rename (Chinese)
        let rename_zh = r#"<sysmsg type="sysmsgtemplate">
            <sysmsgtemplate>
                <content_template type="tmpl_type_profile">
                    <plain><![CDATA[]]></plain>
                    <template><![CDATA["$username$"修改群名为“$remark$”]]></template>
                    <link_list>
                        <link name="username" type="link_profile">
                            <memberlist>
                                <member>
                                    <username><![CDATA[wxid_alice01]]></username>
                                    <nickname><![CDATA[Alice]]></nickname>
                                </member>
                            </memberlist>
                        </link>
                        <link name="remark" type="link_plain">
                            <plain><![CDATA[已结算]]></plain>
                        </link>
                    </link_list>
                </content_template>
            </sysmsgtemplate>
        </sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, rename_zh, &caps).readable_text.as_deref(),
            Some("\"Alice\"修改群名为“已结算”")
        );
        assert_eq!(extract_group_rename_name(rename_zh).as_deref(), Some("已结算"));

        // 2. sysmsgtemplate group rename (English)
        let rename_en = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$" changed the group name to "$remark$"]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_bob]]></username><nickname><![CDATA[Bob]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[Project Alpha]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, rename_en, &caps).readable_text.as_deref(),
            Some("\"Bob\" changed the group name to \"Project Alpha\"")
        );
        assert_eq!(
            extract_group_rename_name(rename_en).as_deref(),
            Some("Project Alpha")
        );

        // 3. sysmsgtemplate invite with multiple members and separator preserving trailing space
        let invite = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA[$username$ invited $names$ to the group chat]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[u1]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="names" type="link_profile"><memberlist><member><username><![CDATA[u2]]></username><nickname><![CDATA[Bob]]></nickname></member><member><username><![CDATA[u3]]></username><nickname><![CDATA[Carol]]></nickname></member></memberlist><separator><![CDATA[, ]]></separator></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, invite, &caps).readable_text.as_deref(),
            Some("Alice invited Bob, Carol to the group chat")
        );
        assert_eq!(extract_group_rename_name(invite), None);

        // 4. sysmsgtemplate with hidden="1" revoke link suppressed cleanly
        let with_revoke = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profilewithrevoke"><plain><![CDATA[]]></plain><template><![CDATA[你邀请"$names$"加入了群聊  $revoke$]]></template><link_list><link name="names" type="link_profile"><memberlist><member><username><![CDATA[wxid_u1]]></username><nickname><![CDATA[小明]]></nickname></member></memberlist><separator><![CDATA[、]]></separator></link><link name="revoke" type="link_revoke" hidden="1"><title><![CDATA[撤销]]></title><usernamelist><username><![CDATA[wxid_u1]]></username></usernamelist></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, with_revoke, &caps).readable_text.as_deref(),
            Some("你邀请\"小明\"加入了群聊")
        );

        // 5. sysmsgtemplate with populated <plain> fallback (e.g. gift draw / ecs jump info)
        let gift_draw = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_ecs_receive_gift"><plain><![CDATA[你参与了好友发起的礼物抽奖，但未抽中]]></plain><pc_plain><![CDATA[你参与了好友发起的礼物抽奖，但未抽中]]></pc_plain><template><![CDATA[你参与了好友发起的$gift$抽奖，但未抽中]]></template><link_list><link name="gift" type="link_ecs_gift"><ecsgift><orderid><![CDATA[4225703860581964800]]></orderid></ecsgift></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, gift_draw, &caps).readable_text.as_deref(),
            Some("你参与了好友发起的礼物抽奖，但未抽中")
        );

        // 6. sysmsgtemplate with nested <window_template><title> must use direct child <title>
        let succeed = r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="new_tmpl_type_succeed_contact"><plain><![CDATA[]]></plain><template><![CDATA[$heirname$ will take over from $originname$.\n$switch$]]></template><link_list><link name="heirname" type="link_plain"><plain><![CDATA[Agent B]]></plain></link><link name="originname" type="link_plain"><plain><![CDATA[Agent A]]></plain></link><link name="switch" type="new_link_succeed_contact"><title><![CDATA[Don't Add Now]]></title><window_template type="new_tmpl_type_succeed_contact_window"><title><![CDATA[Modal warning title]]></title></window_template></link></link_list></content_template></sysmsgtemplate></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, succeed, &caps).readable_text.as_deref(),
            Some("Agent B will take over from Agent A. Don't Add Now")
        );

        // 7. revokemsgcontent (unescaping &quot; and dropping isRead/scene/reEdit metadata)
        let rmc = r#"<sysmsg type="revokemsgcontent"><revokemsgcontent><link><isRead>1</isRead><scene>revokemsgcontent</scene><reEditStringContent>secret text</reEditStringContent><stringContent>&quot;Alice&quot; 撤回了一条消息</stringContent><reEditServerTime>1791953385</reEditServerTime><canReEdit>1</canReEdit></link><text>&quot;Alice&quot; 撤回了一条消息</text></revokemsgcontent></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, rmc, &caps).readable_text.as_deref(),
            Some("\"Alice\" 撤回了一条消息")
        );

        // 8. editrevokecontent (direct child <text> only, ignoring <link><text> and metadata)
        let erc = r#"<sysmsg type="editrevokecontent"><editrevokecontent><text><![CDATA[你撤回了一条消息]]></text><link><scene>editrevokecontent</scene><text><![CDATA[重新编辑]]></text><revokecontent><![CDATA[original body]]></revokecontent><referid><![CDATA[0]]></referid><createTime><![CDATA[1760451332]]></createTime></link></editrevokecontent></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10002, 0, erc, &caps).readable_text.as_deref(),
            Some("你撤回了一条消息")
        );

        // 9. mmchatroomtopmsg pin (op=1) and unpin (op=2)
        let pin = r#"<sysmsg type="mmchatroomtopmsg"><mmchatroomtopmsg><chatroomname><![CDATA[100@chatroom]]></chatroomname><op><![CDATA[1]]></op><newmsgid><![CDATA[12345]]></newmsgid><username><![CDATA[wxid_u1]]></username><nickname><![CDATA[Alice]]></nickname></mmchatroomtopmsg><chatroominfoversion><![CDATA[10]]></chatroominfoversion></sysmsg>"#;
        assert_eq!(
            parse_rich_message(10000, 0, pin, &caps).readable_text.as_deref(),
            Some("\"Alice\" 置顶了一条消息")
        );
        let unpin = pin.replace("<op><![CDATA[1]]></op>", "<op><![CDATA[2]]></op>");
        assert_eq!(
            parse_rich_message(10000, 0, &unpin, &caps).readable_text.as_deref(),
            Some("\"Alice\" 移除了置顶消息")
        );

        // 10. Inline $wxid_...$ placeholder resolution
        let resolved = resolve_inline_wxid_placeholders(
            "你领取了$wxid_alice01$和$wxid_unknown$的红包",
            |h| (h == "wxid_alice01").then(|| "Alice".to_string()),
        );
        assert_eq!(resolved, "你领取了Alice和$wxid_unknown$的红包");
    }

    #[test]
    fn parses_solitaire_prefixed_refermsg_html_links_and_edge_rich_xml() {
        let caps = HashMap::new();

        // 1. Solitaire XML
        let sol = r#"<solitaire><tt>0-10</tt><content><s>2</s><i><u>wxid_a</u><s>.</s><c>Alice</c></i><i><u>wxid_b</u><s>.</s><c></c></i></content></solitaire>"#;
        let parsed_sol = parse_solitaire_content(sol, |u| (u == "wxid_b").then(|| "Bob".into()));
        assert_eq!(parsed_sol, "1. Alice\n2. Bob");

        // 2. Group chat refermsg with `wxid_:\n<?xml ...><msg><img ...`
        let ref_img = r#"<msg><appmsg><title>haha</title><type>57</type><refermsg><type>3</type><displayname>Alice</displayname><content>wxid_alice:
&lt;?xml version="1.0"?&gt;
&lt;msg&gt;&lt;img aeskey="abc" /&gt;&lt;/msg&gt;</content></refermsg></appmsg></msg>"#;
        assert_eq!(
            extract_reply_preview(ref_img),
            Some(("Alice".to_string(), "[图片]".to_string()))
        );

        // 3. Link card with HTML <a> tags stripped and empty title fallback to URL / label
        let link_html = r#"<msg><appmsg><title>新闻</title><des><![CDATA[推荐：<a href="https://example.com">点击查看</a>]]></des><type>5</type></appmsg></msg>"#;
        assert_eq!(
            parse_rich_message(49, 5, link_html, &caps)
                .readable_text
                .as_deref(),
            Some("[链接] 新闻 — 推荐：点击查看")
        );
        let link_empty = r#"<msg><appmsg><title /><type>5</type><url>https://example.com/a</url></appmsg></msg>"#;
        assert_eq!(
            parse_rich_message(49, 5, link_empty, &caps)
                .readable_text
                .as_deref(),
            Some("[链接] https://example.com/a")
        );
        let note_empty = r#"<msg><appmsg><title /><des /><type>24</type><url>https://support.weixin.qq.com/update/</url></appmsg></msg>"#;
        assert_eq!(
            parse_rich_message(49, 24, note_empty, &caps)
                .readable_text
                .as_deref(),
            Some("[笔记]")
        );

        // 4. Empty-title merged forward, whitespace-title quote, (67, 0) WeCom kefu card, (62, 0) sight video
        let fwd_empty = r#"<?xml version="1.0"?><msg><appmsg><title /><type>19</type></appmsg></msg>"#;
        assert_eq!(extract_forwarded_record(fwd_empty).0.as_deref(), Some("[聊天记录]"));
        let quote_ws = "<msg><appmsg><title>\u{00a0} </title><type>57</type><refermsg><svrid>42</svrid></refermsg></appmsg></msg>";
        assert_eq!(extract_quote_fields(quote_ws), Some((String::new(), Some(42))));
        let kefu = r#"<msg nickname="售前客服" openimdesc="示例公司" />"#;
        assert_eq!(
            parse_rich_message(67, 0, kefu, &caps).readable_text.as_deref(),
            Some("[企业微信名片] 售前客服 · 示例公司")
        );
        assert_eq!(
            parse_rich_message(62, 0, "<msg><videomsg /></msg>", &caps)
                .readable_text
                .as_deref(),
            Some("[视频]")
        );

        // 5. Group split (群收款) detection
        let split_xml = r#"<msg><appmsg><type>2001</type><thumburl><![CDATA[https://wx.gtimg.com/hongbao/img/newaa_3x.png]]></thumburl><wcpayinfo><sendertitle>活动收款</sendertitle></wcpayinfo></appmsg></msg>"#;
        assert!(is_group_split_xml(split_xml));
        assert_eq!(
            parse_rich_message(49, 2001, split_xml, &caps)
                .readable_text
                .as_deref(),
            Some("[群收款] 活动收款")
        );
    }

    #[test]
    fn extract_link_card_meta_handles_video_cdata_lowurl_and_filters_stubs() {
        // Video link card (sub_type=4) with XML-escaped query params and <appinfo><appname>
        let video_xml = r#"<?xml version="1.0"?>
        <msg>
            <appmsg>
                <title>Example Hotel Review</title>
                <type>4</type>
                <url>https://www.example.com/item/123?a=1&amp;b=2</url>
                <lowurl>https://m.example.com/item/123</lowurl>
            </appmsg>
            <appinfo><version>1</version><appname>ExampleApp</appname></appinfo>
        </msg>"#;
        assert_eq!(
            extract_link_card_meta(video_xml),
            LinkCardMeta {
                url: Some("https://www.example.com/item/123?a=1&b=2".into()),
                source: Some("ExampleApp".into()),
            }
        );

        // CDATA URL and CDATA appname
        let cdata_xml = r#"<msg><appmsg><type>5</type><url><![CDATA[https://news.example.org/post?x=1&y=2]]></url><sourcedisplayname><![CDATA[News]]></sourcedisplayname></appmsg><appinfo><appname><![CDATA[Reader]]></appname></appinfo></msg>"#;
        assert_eq!(
            extract_link_card_meta(cdata_xml),
            LinkCardMeta {
                url: Some("https://news.example.org/post?x=1&y=2".into()),
                source: Some("Reader".into()),
            }
        );

        // Upgrade stub in <url> falls back to valid <lowurl>
        let fallback_xml = r#"<msg><appmsg><type>92</type><url>https://support.weixin.qq.com/update/?type=1</url><lowurl>https://music.example.com/track/7</lowurl><sourcedisplayname>MusicBox</sourcedisplayname></appmsg></msg>"#;
        assert_eq!(
            extract_link_card_meta(fallback_xml),
            LinkCardMeta {
                url: Some("https://music.example.com/track/7".into()),
                source: Some("MusicBox".into()),
            }
        );

        // Mini-program relative path, javascript scheme, and WeChat upgrade/waerrpage/notsupport stubs are rejected
        for bad in [
            "pages/wxLogin/authIndex?foo=1",
            "javascript:alert(1)",
            "https://support.weixin.qq.com/update/",
            "https://support.weixin.qq.com/cgi-bin/mmsupport-bin/readtemplate?t=page/common_page__upgrade",
            "https://mp.weixin.qq.com/mp/waerrpage?appid=wx123&type=upgrade#wechat_redirect",
            "https://support.weixin.qq.com/cgi-bin/mmsupportacctnodeweb-bin/pages/notsupport",
        ] {
            let xml = format!("<msg><appmsg><type>5</type><url><![CDATA[{bad}]]></url></appmsg></msg>");
            assert_eq!(extract_link_card_meta(&xml).url, None, "should reject {bad}");
        }

        // Malformed closing tag in sub_type=44 still extracts sourcedisplayname and rejects waerrpage
        let malformed_xml = r#"<msg><appmsg><type>44</type><url>https://mp.weixin.qq.com/mp/waerrpage?type=upgrade</url><sourcedisplayname>Reviews</sourcedisplayname></appmsg><appinfo><appname><![CDATA[]]></appnamemultilanguagekey></appinfo></msg>"#;
        assert_eq!(
            extract_link_card_meta(malformed_xml),
            LinkCardMeta {
                url: None,
                source: Some("Reviews".into()),
            }
        );
    }

    #[test]
    fn extract_rich_payload_covers_all_variants_from_raw_xml() {
        // 1. Transfer (with group-chat prefix and fullwidth currency normalized to ¥)
        let tr_xml = "wxid_a:\n<msg><appmsg><wcpayinfo><paysubtype>1</paysubtype><feedesc><![CDATA[￥88.50]]></feedesc><pay_memo>午饭</pay_memo><transferid>T_001</transferid><payer_username>wxid_a</payer_username><receiver_username>wxid_b</receiver_username></wcpayinfo></appmsg></msg>";
        assert_eq!(
            extract_rich_payload(49, 2000, tr_xml, "[发起转账 ￥88.50] 午饭"),
            Some(RichPayload::Transfer {
                amount: Some("¥88.50".into()),
                memo: Some("午饭".into()),
                pay_subtype: Some("1".into()),
                transfer_id: Some("T_001".into()),
                payer: Some("wxid_a".into()),
                receiver: Some("wxid_b".into()),
            })
        );

        // 2. RedPacket (regular + group split)
        let rp_xml = r#"<msg><appmsg><type>2001</type><wcpayinfo><sendertitle>恭喜发财</sendertitle></wcpayinfo></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 2001, rp_xml, "[微信红包] 恭喜发财"),
            Some(RichPayload::RedPacket {
                wish: Some("恭喜发财".into()),
                is_group_split: false,
            })
        );
        let split_xml = r#"<msg><appmsg><type>2001</type><thumburl><![CDATA[https://wx.gtimg.com/hongbao/img/newaa_3x.png]]></thumburl><wcpayinfo><sendertitle>周末聚餐AA</sendertitle></wcpayinfo></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 2001, split_xml, "[群收款] 周末聚餐AA"),
            Some(RichPayload::RedPacket {
                wish: Some("周末聚餐AA".into()),
                is_group_split: true,
            })
        );
        assert_eq!(
            extract_rich_payload(49, 2003, rp_xml, "[微信红包] 恭喜发财"),
            Some(RichPayload::RedPacket {
                wish: Some("恭喜发财".into()),
                is_group_split: false,
            })
        );

        // 3. Location (48 with parenthesized POI + coordinates, and 49/17 live location share)
        let loc_xml = r#"<msg><location x="39.9087" y="116.4605" scale="16" label="北京市朝阳区建国门外大街1号" poiname="星巴克(国贸店)" /></msg>"#;
        assert_eq!(
            extract_rich_payload(
                48,
                0,
                loc_xml,
                "[位置] 星巴克(国贸店) (北京市朝阳区建国门外大街1号)"
            ),
            Some(RichPayload::Location {
                poi: Some("星巴克(国贸店)".into()),
                label: Some("北京市朝阳区建国门外大街1号".into()),
                lat: Some("39.9087".into()),
                lng: Some("116.4605".into()),
            })
        );
        let live_loc_xml =
            r#"<msg><appmsg><title>我发起了位置共享</title><type>17</type></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 17, live_loc_xml, "[位置共享] 我发起了位置共享"),
            Some(RichPayload::Location {
                poi: Some("我发起了位置共享".into()),
                label: None,
                lat: None,
                lng: None,
            })
        );

        // 4. ContactCard (personal 42 + WeCom 66/67)
        let card_xml = r#"<msg username="wxid_alice" nickname="Alice" alias="alice_2026" />"#;
        assert_eq!(
            extract_rich_payload(42, 0, card_xml, "[名片] Alice"),
            Some(RichPayload::ContactCard {
                nickname: "Alice".into(),
                alias: Some("alice_2026".into()),
                username: Some("wxid_alice".into()),
            })
        );
        let wecom_xml = r#"<msg username="10086@openim" nickname="小孙" openimdesc="示例公司" />"#;
        assert_eq!(
            extract_rich_payload(66, 0, wecom_xml, "[企业微信名片] 小孙 · 示例公司"),
            Some(RichPayload::ContactCard {
                nickname: "小孙".into(),
                alias: Some("示例公司".into()),
                username: Some("10086@openim".into()),
            })
        );

        // 5. VoipCall (video room_type=0, voice room_type=1, legacy invitetype+duration, literal token)
        let voip_video = r#"<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg><msg><![CDATA[通话时长 01:05]]></msg><room_type>0</room_type></VoIPBubbleMsg></voipmsg>"#;
        assert_eq!(
            extract_rich_payload(50, 0, voip_video, "[语音/视频通话]"),
            Some(RichPayload::VoipCall {
                media_type: "video".into(),
                text: "通话时长 01:05".into(),
            })
        );
        let voip_voice = r#"<voipmsg type="VoIPBubbleMsg"><VoIPBubbleMsg><msg><![CDATA[已取消]]></msg><room_type>1</room_type></VoIPBubbleMsg></voipmsg>"#;
        assert_eq!(
            extract_rich_payload(50, 0, voip_voice, "[语音/视频通话]"),
            Some(RichPayload::VoipCall {
                media_type: "voice".into(),
                text: "已取消".into(),
            })
        );
        let voip_legacy = r#"<voipinvitemsg><invitetype>0</invitetype></voipinvitemsg><voiplocalinfo><duration>125</duration></voiplocalinfo>"#;
        assert_eq!(
            extract_rich_payload(50, 0, voip_legacy, "[语音/视频通话]"),
            Some(RichPayload::VoipCall {
                media_type: "video".into(),
                text: "通话时长 02:05".into(),
            })
        );
        assert_eq!(
            extract_rich_payload(50, 0, "voip_content_video", "[语音/视频通话]"),
            Some(RichPayload::VoipCall {
                media_type: "video".into(),
                text: "视频通话".into(),
            })
        );

        // 6. Channels (video 51 + live 63)
        let ch_xml = r#"<msg><appmsg><type>51</type><finderFeed><nickname>科普君</nickname><desc>量子计算入门</desc></finderFeed></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 51, ch_xml, "[视频号] 科普君: 量子计算入门"),
            Some(RichPayload::Channels {
                author: Some("科普君".into()),
                title: Some("量子计算入门".into()),
                is_live: false,
            })
        );
        let ch_live_xml = r#"<msg><appmsg><type>63</type><finderLive><nickname>主播A</nickname><desc>晚间答疑</desc></finderLive></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 63, ch_live_xml, "[视频号直播] 主播A: 晚间答疑"),
            Some(RichPayload::Channels {
                author: Some("主播A".into()),
                title: Some("晚间答疑".into()),
                is_live: true,
            })
        );

        // 7. MiniProgram (33 & 36)
        let mp_xml = r#"<msg><appmsg><title>航班动态</title><sourcedisplayname>航旅纵横</sourcedisplayname></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 33, mp_xml, "[小程序 · 航旅纵横] 航班动态"),
            Some(RichPayload::MiniProgram {
                app_name: Some("航旅纵横".into()),
                title: Some("航班动态".into()),
            })
        );
        assert_eq!(
            extract_rich_payload(49, 36, mp_xml, "[小程序 · 航旅纵横] 航班动态"),
            Some(RichPayload::MiniProgram {
                app_name: Some("航旅纵横".into()),
                title: Some("航班动态".into()),
            })
        );

        // 8. Music (49, 3) with hyphenated title and <dataurl> fallback
        let music_xml = r#"<msg><appmsg><title>A-B</title><des>Artist</des><type>3</type><url>https://music.example.com/1</url></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 3, music_xml, "[音乐] A-B — Artist"),
            Some(RichPayload::Music {
                title: "A-B".into(),
                artist: Some("Artist".into()),
                url: Some("https://music.example.com/1".into()),
            })
        );
        let music_dataurl_xml = r#"<msg><appmsg><title>Anti-Hero</title><type>3</type><dataurl>https://cdn.example.com/song.mp3</dataurl></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 3, music_dataurl_xml, "[音乐] Anti-Hero"),
            Some(RichPayload::Music {
                title: "Anti-Hero".into(),
                artist: None,
                url: Some("https://cdn.example.com/song.mp3".into()),
            })
        );

        // 9. Announcement (49, 87)
        let ann_xml = r#"<msg><appmsg><type>87</type><announcement><![CDATA[<group_notice_item><datalist><dataitem datatype="1"><datadesc>明天上午十点开会</datadesc></dataitem></datalist></group_notice_item>]]></announcement></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 87, ann_xml, "[群公告] 明天上午十点开会"),
            Some(RichPayload::Announcement {
                text: "明天上午十点开会".into(),
            })
        );

        // 10. Gift (49, 124)
        let gift_xml = r#"<msg><appmsg><title>微信礼物</title><type>124</type><ecsgift><wishmessage><![CDATA[生日快乐]]></wishmessage></ecsgift></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 124, gift_xml, "[微信礼物] 生日快乐"),
            Some(RichPayload::Gift {
                title: "生日快乐".into(),
            })
        );

        // 11. LinkCard (regular + service notice via gh_3dfda90e39d6 / template_detail)
        let link_xml = r#"<msg><appmsg><title>Rust 1.90 发布</title><des>更快的编译器与新特性</des><type>5</type><url>https://blog.rust-lang.org/post</url><sourcedisplayname>Rust Blog</sourcedisplayname></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 5, link_xml, "[链接] Rust 1.90 发布 — 更快的编译器与新特性"),
            Some(RichPayload::LinkCard {
                title: "Rust 1.90 发布".into(),
                desc: Some("更快的编译器与新特性".into()),
                url: Some("https://blog.rust-lang.org/post".into()),
                source: Some("Rust Blog".into()),
                is_service_notice: false,
            })
        );
        let pay_notice_xml = r#"<msg><fromusername>gh_3dfda90e39d6</fromusername><appmsg><title>付款成功</title><des>金额 ¥12.00</des><type>5</type></appmsg></msg>"#;
        assert_eq!(
            extract_rich_payload(49, 5, pay_notice_xml, "[链接] 付款成功 — 金额 ¥12.00"),
            Some(RichPayload::LinkCard {
                title: "付款成功".into(),
                desc: Some("金额 ¥12.00".into()),
                url: None,
                source: None,
                is_service_notice: true,
            })
        );

        // 12. Sticker (47 and 49/8)
        let st_xml = r#"<msg><emoji md5="AABBCCDD0011223344556677889900FF" cdnurl="https://example.com/e.gif" /></msg>"#;
        assert_eq!(
            extract_rich_payload(47, 0, st_xml, "[表情: 点赞]"),
            Some(RichPayload::Sticker {
                md5: Some("aabbccdd0011223344556677889900ff".into()),
                caption: Some("点赞".into()),
            })
        );
        assert_eq!(
            extract_rich_payload(49, 8, st_xml, "[表情]"),
            Some(RichPayload::Sticker {
                md5: Some("aabbccdd0011223344556677889900ff".into()),
                caption: None,
            })
        );

        // 13. System (10000 and 10002, including resolved $wxid_...$ preference)
        let sys_xml = r#"<sysmsg type="revokemsg"><revokemsg><content>"张三" 撤回了一条消息</content><revoketime>0</revoketime></revokemsg></sysmsg>"#;
        assert_eq!(
            extract_rich_payload(10000, 0, sys_xml, "\"张三\" 撤回了一条消息"),
            Some(RichPayload::System {
                text: "\"张三\" 撤回了一条消息".into(),
            })
        );
        let wxid_sys_xml = "<_wc_custom_link_>你领取了$wxid_alice$的红包</_wc_custom_link_>";
        assert_eq!(
            extract_rich_payload(10002, 0, wxid_sys_xml, "你领取了Alice的红包"),
            Some(RichPayload::System {
                text: "你领取了Alice的红包".into(),
            })
        );

        // Non-rich types return None
        for (mt, st) in [
            (1, 0),
            (3, 0),
            (34, 0),
            (43, 0),
            (62, 0),
            (49, 1),
            (49, 6),
            (49, 19),
            (49, 57),
        ] {
            assert_eq!(
                extract_rich_payload(mt, st, "<msg />", "hello"),
                None,
                "({mt}, {st}) should not produce RichPayload"
            );
        }
    }

    #[test]
    fn derive_rich_payload_from_text_handles_all_variants_and_regex_edge_cases() {
        // Edge case 1: Location POI containing parentheses + address
        assert_eq!(
            derive_rich_payload_from_text(
                48,
                0,
                "[位置] 星巴克(国贸店) (北京市朝阳区建国门外大街1号)",
                None,
                None,
            ),
            Some(RichPayload::Location {
                poi: Some("星巴克(国贸店)".into()),
                label: Some("北京市朝阳区建国门外大街1号".into()),
                lat: None,
                lng: None,
            })
        );
        // Edge case 2: Location POI containing parentheses with NO address
        assert_eq!(
            derive_rich_payload_from_text(48, 0, "[位置] 星巴克(国贸店)", None, None),
            Some(RichPayload::Location {
                poi: Some("星巴克(国贸店)".into()),
                label: None,
                lat: None,
                lng: None,
            })
        );
        // Edge case 3: Location POI with parens AND address with nested parens
        assert_eq!(
            derive_rich_payload_from_text(
                48,
                0,
                "[位置] 星巴克(国贸店) (北京市朝阳区(国贸桥))",
                None,
                None,
            ),
            Some(RichPayload::Location {
                poi: Some("星巴克(国贸店)".into()),
                label: Some("北京市朝阳区(国贸桥)".into()),
                lat: None,
                lng: None,
            })
        );
        // Live location share
        assert_eq!(
            derive_rich_payload_from_text(49, 17, "[位置共享] 我发起了位置共享", None, None),
            Some(RichPayload::Location {
                poi: Some("我发起了位置共享".into()),
                label: None,
                lat: None,
                lng: None,
            })
        );

        // Edge case 4: Hyphenated music title `"A-B - Artist"`
        assert_eq!(
            derive_rich_payload_from_text(
                49,
                3,
                "[音乐] A-B - Artist",
                Some("https://music.example.com/ab"),
                Some("QQ音乐"),
            ),
            Some(RichPayload::Music {
                title: "A-B".into(),
                artist: Some("Artist".into()),
                url: Some("https://music.example.com/ab".into()),
            })
        );
        // Edge case 5: Hyphenated music title with NO artist
        assert_eq!(
            derive_rich_payload_from_text(49, 3, "[音乐] Anti-Hero", None, None),
            Some(RichPayload::Music {
                title: "Anti-Hero".into(),
                artist: None,
                url: None,
            })
        );
        // Standard em-dash music title
        assert_eq!(
            derive_rich_payload_from_text(49, 3, "[音乐] A-B — Artist Name", None, None),
            Some(RichPayload::Music {
                title: "A-B".into(),
                artist: Some("Artist Name".into()),
                url: None,
            })
        );

        // Transfer subtypes from display text
        assert_eq!(
            derive_rich_payload_from_text(49, 2000, "[发起转账 ￥128.00] 房租", None, None),
            Some(RichPayload::Transfer {
                amount: Some("¥128.00".into()),
                memo: Some("房租".into()),
                pay_subtype: Some("1".into()),
                transfer_id: None,
                payer: None,
                receiver: None,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 2000, "[已收款 ¥128.00]", None, None),
            Some(RichPayload::Transfer {
                amount: Some("¥128.00".into()),
                memo: None,
                pay_subtype: Some("3".into()),
                transfer_id: None,
                payer: None,
                receiver: None,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 2000, "[已退还 ¥10.00]", None, None),
            Some(RichPayload::Transfer {
                amount: Some("¥10.00".into()),
                memo: None,
                pay_subtype: Some("4".into()),
                transfer_id: None,
                payer: None,
                receiver: None,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 2000, "[已过期 ¥5.00]", None, None),
            Some(RichPayload::Transfer {
                amount: Some("¥5.00".into()),
                memo: None,
                pay_subtype: Some("5".into()),
                transfer_id: None,
                payer: None,
                receiver: None,
            })
        );

        // RedPacket & group split
        assert_eq!(
            derive_rich_payload_from_text(49, 2001, "[微信红包] 新年快乐", None, None),
            Some(RichPayload::RedPacket {
                wish: Some("新年快乐".into()),
                is_group_split: false,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 2001, "[群收款] 球场费", None, None),
            Some(RichPayload::RedPacket {
                wish: Some("球场费".into()),
                is_group_split: true,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 2003, "[微信红包]", None, None),
            Some(RichPayload::RedPacket {
                wish: None,
                is_group_split: false,
            })
        );

        // ContactCard (personal + WeCom)
        assert_eq!(
            derive_rich_payload_from_text(42, 0, "[名片] Bob", None, None),
            Some(RichPayload::ContactCard {
                nickname: "Bob".into(),
                alias: None,
                username: None,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(67, 0, "[企业微信名片] 售前客服 · 示例公司", None, None),
            Some(RichPayload::ContactCard {
                nickname: "售前客服".into(),
                alias: Some("示例公司".into()),
                username: None,
            })
        );

        // VoipCall
        assert_eq!(
            derive_rich_payload_from_text(50, 0, "[语音/视频通话]", None, None),
            Some(RichPayload::VoipCall {
                media_type: "voice".into(),
                text: "语音/视频通话".into(),
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(50, 0, "视频通话 03:20", None, None),
            Some(RichPayload::VoipCall {
                media_type: "video".into(),
                text: "视频通话 03:20".into(),
            })
        );

        // Channels (video & live)
        assert_eq!(
            derive_rich_payload_from_text(49, 51, "[视频号] 科普君: 量子计算", None, None),
            Some(RichPayload::Channels {
                author: Some("科普君".into()),
                title: Some("量子计算".into()),
                is_live: false,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 63, "[视频号直播] 晚间直播", None, None),
            Some(RichPayload::Channels {
                author: None,
                title: Some("晚间直播".into()),
                is_live: true,
            })
        );

        // MiniProgram
        assert_eq!(
            derive_rich_payload_from_text(49, 33, "[小程序 · 航旅纵横] 航班动态", None, None),
            Some(RichPayload::MiniProgram {
                app_name: Some("航旅纵横".into()),
                title: Some("航班动态".into()),
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 36, "[小程序] 预约挂号", None, None),
            Some(RichPayload::MiniProgram {
                app_name: None,
                title: Some("预约挂号".into()),
            })
        );

        // Announcement & Gift
        assert_eq!(
            derive_rich_payload_from_text(49, 87, "[群公告] 本周停水通知", None, None),
            Some(RichPayload::Announcement {
                text: "本周停水通知".into(),
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 124, "[微信礼物] 祝你开心", None, None),
            Some(RichPayload::Gift {
                title: "祝你开心".into(),
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 124, "[微信礼物]", None, None),
            Some(RichPayload::Gift {
                title: "微信礼物".into(),
            })
        );

        // All non-music LINK_CARD_SUB_TYPES -> LinkCard, plus service-notice heuristics
        for &sub in &[4, 5, 24, 44, 53, 68, 92, 135] {
            let derived = derive_rich_payload_from_text(
                49,
                sub,
                "[链接] 示例标题 — 示例摘要",
                Some("https://example.com"),
                Some("示例来源"),
            );
            assert_eq!(
                derived,
                Some(RichPayload::LinkCard {
                    title: "示例标题".into(),
                    desc: Some("示例摘要".into()),
                    url: Some("https://example.com".into()),
                    source: Some("示例来源".into()),
                    is_service_notice: false,
                }),
                "sub_type={sub} should derive LinkCard"
            );
        }
        assert_eq!(
            derive_rich_payload_from_text(49, 5, "[链接] 信用卡交易提醒 — 消费 ¥50", None, None),
            Some(RichPayload::LinkCard {
                title: "信用卡交易提醒".into(),
                desc: Some("消费 ¥50".into()),
                url: None,
                source: None,
                is_service_notice: true,
            })
        );
        assert!(is_service_notice_sender("notifymessage"));
        assert!(is_service_notice_sender("gh_3dfda90e39d6"));
        assert!(is_service_notice_sender("brandservicebox@hardcode"));
        assert!(!is_service_notice_sender("wxid_alice"));

        // Sticker & System
        assert_eq!(
            derive_rich_payload_from_text(47, 0, "[表情: 鼓掌]", None, None),
            Some(RichPayload::Sticker {
                md5: None,
                caption: Some("鼓掌".into()),
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(49, 8, "[表情]", None, None),
            Some(RichPayload::Sticker {
                md5: None,
                caption: None,
            })
        );
        assert_eq!(
            derive_rich_payload_from_text(10000, 0, "你撤回了一条消息", None, None),
            Some(RichPayload::System {
                text: "你撤回了一条消息".into(),
            })
        );

        // Non-rich type returns None
        assert_eq!(
            derive_rich_payload_from_text(1, 0, "普通文本", None, None),
            None
        );
    }

    #[test]
    fn rich_payload_serde_uses_kind_tag_and_round_trips() {
        let payload = RichPayload::LinkCard {
            title: "文章标题".into(),
            desc: None,
            url: Some("https://example.com/a".into()),
            source: Some("公众号".into()),
            is_service_notice: false,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["kind"], "link_card");
        assert_eq!(json["title"], "文章标题");
        assert!(json.get("desc").is_none());
        assert_eq!(json["url"], "https://example.com/a");
        assert_eq!(json["source"], "公众号");
        assert_eq!(json["is_service_notice"], false);
        let decoded: RichPayload = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, payload);

        // Verify re-export via crate::wire / crate root
        let _: crate::RichPayload = decoded;
    }

    #[cfg(feature = "ts")]
    #[test]
    fn rich_payload_ts_rs_declaration_includes_kind_tag() {
        use ts_rs::{Config, TS};
        let decl = RichPayload::decl(&Config::default());
        assert!(decl.contains("\"kind\""), "TS decl missing kind tag: {decl}");
        assert!(decl.contains("\"transfer\""), "TS decl missing transfer: {decl}");
        assert!(decl.contains("\"link_card\""), "TS decl missing link_card: {decl}");
    }
}
