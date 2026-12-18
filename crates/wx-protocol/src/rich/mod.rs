//! Readable extraction for rich WeChat message XML payloads (stickers, video channels,
//! mini-programs, transfers, red envelopes, locations, contact cards, VoIP, and system notices).
use std::collections::HashMap;

use quick_xml::{events::Event, Reader};

mod cards;
mod forward;
mod payload;
mod system;

use cards::{
    parse_contact_card, parse_finder_feed, parse_generic_appmsg_fallback,
    parse_group_announcement_card, parse_link_card, parse_location, parse_mini_program,
    parse_red_envelope, parse_sticker, parse_transfer, parse_wechat_gift,
};
pub use cards::{
    extract_link_card_meta, extract_quote_fields, extract_red_envelope_wish, extract_reply_preview,
    extract_transfer_details, is_group_split_xml, is_link_card_sub_type, is_usable_external_url,
    transfer_status_code_from_subtype, LinkCardMeta, ParsedTransfer, LINK_CARD_SUB_TYPES,
};
pub use forward::{extract_forwarded_media_refs, extract_forwarded_record, ForwardedMediaRef};
pub use payload::{
    derive_rich_payload_from_text, extract_rich_payload, is_service_notice_sender, RichPayload,
};
pub use system::{
    extract_group_rename_name, parse_solitaire_content, parse_system_message,
    resolve_inline_wxid_placeholders,
};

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
            let rest_low = &lower[i..];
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

#[cfg(test)]
mod tests;
