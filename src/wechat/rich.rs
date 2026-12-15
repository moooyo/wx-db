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
        // Contact card
        (42, _) => parse_contact_card(body_raw),
        // VoIP voice/video call
        (50, _) => RichMessageInfo {
            readable_text: Some("[语音/视频通话]".into()),
            ..Default::default()
        },
        // System / pat notices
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
        (49, 62) => RichMessageInfo {
            readable_text: Some(
                extract_tag_text(body_raw, "title")
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| strip_xml_tags(body_raw)),
            ),
            ..Default::default()
        },
        (49, 3) | (49, 4) | (49, 5) | (49, 24) | (49, 44) | (49, 53) | (49, 87) | (49, 135) => {
            parse_link_card(body_raw, sub_type)
        }
        (49, 1) => RichMessageInfo {
            readable_text: extract_tag_text(body_raw, "title"),
            ..Default::default()
        },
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

fn parse_contact_card(xml: &str) -> RichMessageInfo {
    let nick = extract_attr(xml, "nickname").unwrap_or_default();
    let text = if nick.is_empty() {
        "[联系人名片]".to_string()
    } else {
        format!("[名片] {nick}")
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

fn parse_transfer(xml: &str) -> RichMessageInfo {
    let fee = extract_tag_text(xml, "feedesc").unwrap_or_default();
    let memo = extract_tag_text(xml, "pay_memo").unwrap_or_default();
    let sub = extract_tag_text(xml, "paysubtype").unwrap_or_default();
    let tid = extract_tag_text(xml, "transferid");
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
    let title = extract_tag_text(xml, "sendertitle")
        .or_else(|| extract_tag_text(xml, "receivertitle"))
        .or_else(|| extract_tag_text(xml, "title"))
        .unwrap_or_default();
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
        3 => "[音乐]",
        4 => "[视频链接]",
        5 => "[链接]",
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
                if matches!(name.as_str(), "session" | "newmsgid") {
                    skip_depth += 1;
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                if matches!(name.as_str(), "session" | "newmsgid") && skip_depth > 0 {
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

fn extract_attr(xml: &str, attr: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pat = format!("{attr}={quote}");
        if let Some(pos) = xml.find(&pat) {
            let rest = &xml[pos + pat.len()..];
            if let Some(end) = rest.find(quote) {
                let val = rest[..end].trim();
                if !val.is_empty() {
                    return Some(val.replace("&amp;", "&"));
                }
            }
        }
    }
    None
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
    }
}
