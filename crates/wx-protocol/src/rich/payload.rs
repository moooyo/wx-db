//! Structured, frontend-ready [`RichPayload`] extraction from WeChat XML and display text.
use quick_xml::{events::Event, Reader};
use serde::{Deserialize, Serialize};

use super::{
    event_attr, extract_link_card_meta, extract_red_envelope_wish, extract_tag_text,
    extract_transfer_details, extract_xml_attr, is_group_split_xml, is_link_card_sub_type,
    is_usable_external_url, parse_system_message, strip_group_xml_prefix, strip_inline_html_tags,
};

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
