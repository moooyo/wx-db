use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

use crate::pay_xml::sanitize_wechat_xml;

/// Normalized lightweight rendering card stored in `messages.rich_payload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RichPayload {
    Link {
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        desc: Option<String>,
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_name: Option<String>,
    },
    MiniApp {
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        app_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        page_path: Option<String>,
    },
    Finder {
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        author: Option<String>,
    },
    Quote {
        #[serde(skip_serializing_if = "Option::is_none")]
        quoted_sender: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quoted_content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        quoted_server_id: Option<i64>,
    },
    Forwarded {
        title: String,
        item_count: usize,
    },
    File {
        file_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_ext: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        byte_size: Option<u64>,
    },
    Location {
        label: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        poi_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lat: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        lng: Option<f64>,
    },
}

/// Flattened recursive item extracted from a merged-forward `<recorditem>` message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardedItemDraft {
    /// Index into the parent `Vec<ForwardedItemDraft>` if nested inside another merged forward.
    pub parent_idx: Option<usize>,
    pub seq_in_parent: i64,
    pub original_sender: Option<String>,
    pub original_time_text: Option<String>,
    pub original_time_ts: Option<i64>,
    pub item_type: i32,
    pub display_text: String,
}

/// URL extracted for `message_links` domain indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedLink {
    pub url: String,
    pub domain: String,
    pub title: Option<String>,
}

/// Result of parsing raw WeChat message content into canonical `core.db` fields.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedMessageContent {
    pub display_text: String,
    pub rich_payload: Option<RichPayload>,
    pub reply_to_server_id: Option<i64>,
    pub revoked_target_server_id: Option<i64>,
    pub is_recall_notice: bool,
    pub forwarded_items: Vec<ForwardedItemDraft>,
    pub links: Vec<ExtractedLink>,
}

/// Strip leading `"wxid_xxx:\n"` sender prefix present in group chat `message_content`.
pub fn strip_group_sender_prefix<'a>(talker: &str, raw: &'a str) -> (Option<&'a str>, &'a str) {
    if !talker.ends_with("@chatroom") {
        return (None, raw);
    }
    if let Some((prefix, rest)) = raw.split_once('\n') {
        if let Some(sender) = prefix.strip_suffix(':') {
            if !sender.is_empty() && !sender.contains(' ') && !sender.contains('<') {
                return (Some(sender), rest);
            }
        }
    }
    (None, raw)
}

/// Parse a WeChat message's raw content into clean `display_text`, optional `rich_payload`,
/// quote/recall references, recursive forwarded items, and extracted links.
pub fn parse_message_rich(
    talker: &str,
    msg_type: u32,
    sub_type: u32,
    raw_content: &str,
) -> ParsedMessageContent {
    let (_, body) = strip_group_sender_prefix(talker, raw_content);

    match msg_type {
        1 => ParsedMessageContent {
            display_text: body.to_string(),
            rich_payload: None,
            reply_to_server_id: None,
            revoked_target_server_id: None,
            is_recall_notice: false,
            forwarded_items: Vec::new(),
            links: extract_plain_urls(body),
        },
        3 => simple_placeholder("[图片]"),
        34 => simple_placeholder("[语音]"),
        43 => simple_placeholder("[视频]"),
        47 => simple_placeholder("[表情]"),
        48 => parse_location_xml(body),
        49 => parse_appmsg_xml(body, sub_type),
        10002 => parse_sysmsg_xml(body),
        10000 => ParsedMessageContent {
            display_text: strip_html_tags_basic(body),
            rich_payload: None,
            reply_to_server_id: None,
            revoked_target_server_id: None,
            is_recall_notice: body.contains("撤回了一条消息"),
            forwarded_items: Vec::new(),
            links: Vec::new(),
        },
        _ => ParsedMessageContent {
            display_text: if body.trim_start().starts_with('<') {
                format!("[消息 type={msg_type}]")
            } else {
                body.to_string()
            },
            rich_payload: None,
            reply_to_server_id: None,
            revoked_target_server_id: None,
            is_recall_notice: false,
            forwarded_items: Vec::new(),
            links: Vec::new(),
        },
    }
}

fn simple_placeholder(label: &str) -> ParsedMessageContent {
    ParsedMessageContent {
        display_text: label.to_string(),
        rich_payload: None,
        reply_to_server_id: None,
        revoked_target_server_id: None,
        is_recall_notice: false,
        forwarded_items: Vec::new(),
        links: Vec::new(),
    }
}

fn parse_location_xml(body: &str) -> ParsedMessageContent {
    let sanitized = sanitize_wechat_xml(body);
    let mut reader = Reader::from_str(&sanitized);
    let mut buf = Vec::new();
    let mut label = String::new();
    let mut poi_name = None;
    let mut lat = None;
    let mut lng = None;

    while let Ok(ev) = reader.read_event_into(&mut buf) {
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) if e.name().as_ref() == b"location" => {
                for attr in e.attributes().flatten() {
                    let val = attr.unescape_value().unwrap_or_default().into_owned();
                    match attr.key.as_ref() {
                        b"label" => label = val,
                        b"poiname" if !val.is_empty() => poi_name = Some(val),
                        b"x" => lat = val.parse::<f64>().ok(),
                        b"y" => lng = val.parse::<f64>().ok(),
                        _ => {}
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    let display = match (&poi_name, label.is_empty()) {
        (Some(poi), false) => format!("[位置] {poi} · {label}"),
        (Some(poi), true) => format!("[位置] {poi}"),
        (None, false) => format!("[位置] {label}"),
        (None, true) => "[位置]".to_string(),
    };

    ParsedMessageContent {
        display_text: display,
        rich_payload: (!label.is_empty() || poi_name.is_some()).then_some(RichPayload::Location {
            label,
            poi_name,
            lat,
            lng,
        }),
        reply_to_server_id: None,
        revoked_target_server_id: None,
        is_recall_notice: false,
        forwarded_items: Vec::new(),
        links: Vec::new(),
    }
}

fn parse_sysmsg_xml(body: &str) -> ParsedMessageContent {
    let sanitized = sanitize_wechat_xml(body);
    let mut reader = Reader::from_str(&sanitized);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut path = Vec::<String>::new();
    let mut is_revoke = body.contains("revokemsg");
    let mut new_msg_id = String::new();
    let mut replace_msg = String::new();

    while let Ok(ev) = reader.read_event_into(&mut buf) {
        match ev {
            Event::Start(ref e) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "revokemsg" {
                    is_revoke = true;
                }
                path.push(name);
            }
            Event::End(_) => {
                path.pop();
            }
            Event::Text(ref e) => {
                let text = e.unescape().unwrap_or_default().into_owned();
                if ends_with(&path, &["revokemsg", "newmsgid"]) {
                    new_msg_id.push_str(&text);
                } else if ends_with(&path, &["revokemsg", "replacemsg"]) {
                    replace_msg.push_str(&text);
                }
            }
            Event::CData(ref e) => {
                let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                if ends_with(&path, &["revokemsg", "newmsgid"]) {
                    new_msg_id.push_str(&text);
                } else if ends_with(&path, &["revokemsg", "replacemsg"]) {
                    replace_msg.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    ParsedMessageContent {
        display_text: if !replace_msg.is_empty() {
            replace_msg
        } else if is_revoke {
            "[撤回了一条消息]".to_string()
        } else {
            "[系统消息]".to_string()
        },
        rich_payload: None,
        reply_to_server_id: None,
        revoked_target_server_id: new_msg_id.trim().parse::<i64>().ok(),
        is_recall_notice: is_revoke,
        forwarded_items: Vec::new(),
        links: Vec::new(),
    }
}

fn parse_appmsg_xml(body: &str, hint_sub_type: u32) -> ParsedMessageContent {
    let sanitized = sanitize_wechat_xml(body);
    let mut reader = Reader::from_str(&sanitized);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut path = Vec::<String>::new();

    let mut xml_type: Option<u32> = None;
    let mut title = String::new();
    let mut des = String::new();
    let mut url = String::new();
    let mut source_name = String::new();
    let mut file_ext = String::new();
    let mut file_size = String::new();
    let mut miniapp_page = String::new();
    let mut finder_author = String::new();
    let mut finder_desc = String::new();
    let mut refer_svrid = String::new();
    let mut refer_sender = String::new();
    let mut refer_content = String::new();
    let mut recorditem_raw = String::new();

    while let Ok(ev) = reader.read_event_into(&mut buf) {
        match ev {
            Event::Start(ref e) => {
                path.push(String::from_utf8_lossy(e.name().as_ref()).into_owned());
            }
            Event::End(_) => {
                path.pop();
            }
            Event::Text(ref e) => {
                let text = e.unescape().unwrap_or_default().into_owned();
                capture_appmsg_field(
                    &path,
                    &text,
                    &mut xml_type,
                    &mut title,
                    &mut des,
                    &mut url,
                    &mut source_name,
                    &mut file_ext,
                    &mut file_size,
                    &mut miniapp_page,
                    &mut finder_author,
                    &mut finder_desc,
                    &mut refer_svrid,
                    &mut refer_sender,
                    &mut refer_content,
                    &mut recorditem_raw,
                );
            }
            Event::CData(ref e) => {
                let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                capture_appmsg_field(
                    &path,
                    &text,
                    &mut xml_type,
                    &mut title,
                    &mut des,
                    &mut url,
                    &mut source_name,
                    &mut file_ext,
                    &mut file_size,
                    &mut miniapp_page,
                    &mut finder_author,
                    &mut finder_desc,
                    &mut refer_svrid,
                    &mut refer_sender,
                    &mut refer_content,
                    &mut recorditem_raw,
                );
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }

    let effective_sub = xml_type.unwrap_or(hint_sub_type);
    let mut links = Vec::new();
    if let Some(link) = make_extracted_link(&url, (!title.is_empty()).then(|| title.clone())) {
        links.push(link);
    }

    match effective_sub {
        // Quote / reply message
        57 => {
            let quoted_svrid = refer_svrid.trim().parse::<i64>().ok();
            ParsedMessageContent {
                display_text: title,
                rich_payload: Some(RichPayload::Quote {
                    quoted_sender: (!refer_sender.is_empty()).then_some(refer_sender),
                    quoted_content: (!refer_content.is_empty()).then_some(refer_content),
                    quoted_server_id: quoted_svrid,
                }),
                reply_to_server_id: quoted_svrid,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
        // Merged forward chat record (<recorditem>)
        19 => {
            let mut forwarded_items = Vec::new();
            if !recorditem_raw.is_empty() {
                parse_recorditem_recursive(&recorditem_raw, None, 0, &mut forwarded_items);
            }
            let display = if !title.is_empty() {
                format!("[聊天记录] {title}")
            } else {
                "[聊天记录]".to_string()
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: Some(RichPayload::Forwarded {
                    title,
                    item_count: forwarded_items.len(),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items,
                links,
            }
        }
        // File attachment
        6 => {
            let display = if !title.is_empty() {
                format!("[文件] {title}")
            } else {
                "[文件]".to_string()
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: (!title.is_empty()).then_some(RichPayload::File {
                    file_name: title,
                    file_ext: (!file_ext.is_empty()).then_some(file_ext),
                    byte_size: file_size.trim().parse::<u64>().ok(),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
        // Mini-program
        33 | 36 => {
            let display = if !title.is_empty() {
                format!("[小程序] {title}")
            } else {
                "[小程序]".to_string()
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: Some(RichPayload::MiniApp {
                    title,
                    app_name: (!source_name.is_empty()).then_some(source_name),
                    page_path: (!miniapp_page.is_empty()).then_some(miniapp_page),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
        // WeChat Channels (Finder)
        51 => {
            let effective_title = if !finder_desc.is_empty() {
                finder_desc
            } else {
                title
            };
            let display = if !effective_title.is_empty() {
                format!("[视频号] {effective_title}")
            } else {
                "[视频号]".to_string()
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: Some(RichPayload::Finder {
                    title: effective_title,
                    author: (!finder_author.is_empty()).then_some(finder_author),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
        // Link / Official account article / generic card with URL
        5 if !url.is_empty() || !title.is_empty() => {
            let display = if !title.is_empty() {
                format!("[链接] {title}")
            } else {
                format!("[链接] {url}")
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: Some(RichPayload::Link {
                    title,
                    desc: (!des.is_empty()).then_some(des),
                    url,
                    source_name: (!source_name.is_empty()).then_some(source_name),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
        // Transfers, red envelopes, WeChat Pay vouchers, generic appmsg
        _ => {
            let display = if !title.is_empty() && !des.is_empty() && des.len() <= 200 {
                format!("{title} — {des}")
            } else if !title.is_empty() {
                title
            } else if !des.is_empty() {
                des
            } else {
                format!("[卡片 sub_type={effective_sub}]")
            };
            ParsedMessageContent {
                display_text: display,
                rich_payload: (!url.is_empty()).then(|| RichPayload::Link {
                    title: String::new(),
                    desc: None,
                    url,
                    source_name: (!source_name.is_empty()).then_some(source_name),
                }),
                reply_to_server_id: None,
                revoked_target_server_id: None,
                is_recall_notice: false,
                forwarded_items: Vec::new(),
                links,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_appmsg_field(
    path: &[String],
    text: &str,
    xml_type: &mut Option<u32>,
    title: &mut String,
    des: &mut String,
    url: &mut String,
    source_name: &mut String,
    file_ext: &mut String,
    file_size: &mut String,
    miniapp_page: &mut String,
    finder_author: &mut String,
    finder_desc: &mut String,
    refer_svrid: &mut String,
    refer_sender: &mut String,
    refer_content: &mut String,
    recorditem_raw: &mut String,
) {
    if text.is_empty() {
        return;
    }
    if ends_with(path, &["appmsg", "type"]) {
        if let Ok(v) = text.trim().parse::<u32>() {
            *xml_type = Some(v);
        }
    } else if ends_with(path, &["appmsg", "title"]) {
        title.push_str(text);
    } else if ends_with(path, &["appmsg", "des"]) {
        des.push_str(text);
    } else if ends_with(path, &["appmsg", "url"]) {
        url.push_str(text);
    } else if ends_with(path, &["appmsg", "sourcedisplayname"])
        || ends_with(path, &["appinfo", "appname"])
    {
        if source_name.is_empty() {
            source_name.push_str(text);
        }
    } else if ends_with(path, &["appattach", "fileext"]) {
        file_ext.push_str(text);
    } else if ends_with(path, &["appattach", "totallen"]) {
        file_size.push_str(text);
    } else if ends_with(path, &["weappinfo", "pagepath"]) {
        miniapp_page.push_str(text);
    } else if ends_with(path, &["finderFeed", "nickname"]) {
        finder_author.push_str(text);
    } else if ends_with(path, &["finderFeed", "desc"]) {
        finder_desc.push_str(text);
    } else if ends_with(path, &["refermsg", "svrid"]) {
        refer_svrid.push_str(text);
    } else if ends_with(path, &["refermsg", "displayname"]) {
        refer_sender.push_str(text);
    } else if ends_with(path, &["refermsg", "content"]) {
        refer_content.push_str(text);
    } else if ends_with(path, &["appmsg", "recorditem"]) {
        recorditem_raw.push_str(text);
    }
}

struct PendingDataItem {
    out_idx: usize,
    item_type: i32,
    sender: String,
    time_text: String,
    desc: String,
    title: String,
    nested_record_text: String,
    child_seq: i64,
}

/// Recursively parse a `<recordinfo><datalist><dataitem>` XML payload up to depth 8.
///
/// Supports both directly nested `<dataitem><recordxml><recordinfo>...<dataitem>` elements
/// AND escaped/CDATA XML strings inside `<recordxml>`.
fn parse_recorditem_recursive(
    record_xml: &str,
    parent_idx: Option<usize>,
    depth: usize,
    out: &mut Vec<ForwardedItemDraft>,
) {
    if depth > 8 {
        return;
    }
    let sanitized = sanitize_wechat_xml(record_xml);
    let mut reader = Reader::from_str(&sanitized);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();

    let mut path = Vec::<String>::new();
    let mut root_seq = 0i64;
    let mut stack: Vec<PendingDataItem> = Vec::new();

    while let Ok(ev) = reader.read_event_into(&mut buf) {
        match ev {
            Event::Start(ref e) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "dataitem" {
                    let mut item_type = 1i32;
                    for attr in e.attributes().flatten() {
                        if attr.key.as_ref() == b"datatype" {
                            if let Ok(v) = attr.unescape_value() {
                                item_type = v.trim().parse::<i32>().unwrap_or(1);
                            }
                        }
                    }

                    let (effective_parent, seq) = match stack.last_mut() {
                        Some(p) => {
                            let s = p.child_seq;
                            p.child_seq += 1;
                            (Some(p.out_idx), s)
                        }
                        None => {
                            let s = root_seq;
                            root_seq += 1;
                            (parent_idx, s)
                        }
                    };

                    let out_idx = out.len();
                    out.push(ForwardedItemDraft {
                        parent_idx: effective_parent,
                        seq_in_parent: seq,
                        original_sender: None,
                        original_time_text: None,
                        original_time_ts: None,
                        item_type,
                        display_text: String::new(),
                    });

                    stack.push(PendingDataItem {
                        out_idx,
                        item_type,
                        sender: String::new(),
                        time_text: String::new(),
                        desc: String::new(),
                        title: String::new(),
                        nested_record_text: String::new(),
                        child_seq: 0,
                    });
                }
                path.push(name);
            }
            Event::End(ref e) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "dataitem" {
                    if let Some(done) = stack.pop() {
                        let display = if !done.desc.is_empty() {
                            done.desc
                        } else if !done.title.is_empty() {
                            done.title
                        } else {
                            match done.item_type {
                                2 => "[图片]".to_string(),
                                3 => "[语音]".to_string(),
                                4 => "[视频]".to_string(),
                                8 => "[文件]".to_string(),
                                17 => "[聊天记录]".to_string(),
                                _ => format!("[转发项 type={}]", done.item_type),
                            }
                        };
                        let slot = &mut out[done.out_idx];
                        slot.original_sender = (!done.sender.is_empty()).then_some(done.sender);
                        slot.original_time_text =
                            (!done.time_text.is_empty()).then_some(done.time_text);
                        slot.display_text = display;

                        if !done.nested_record_text.is_empty() {
                            parse_recorditem_recursive(
                                &done.nested_record_text,
                                Some(done.out_idx),
                                depth + 1,
                                out,
                            );
                        }
                    }
                }
                path.pop();
            }
            Event::Text(ref e) => {
                if let Some(cur) = stack.last_mut() {
                    let text = e.unescape().unwrap_or_default().into_owned();
                    capture_dataitem_field(
                        &path,
                        &text,
                        &mut cur.sender,
                        &mut cur.time_text,
                        &mut cur.desc,
                        &mut cur.title,
                        &mut cur.nested_record_text,
                    );
                }
            }
            Event::CData(ref e) => {
                if let Some(cur) = stack.last_mut() {
                    let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                    capture_dataitem_field(
                        &path,
                        &text,
                        &mut cur.sender,
                        &mut cur.time_text,
                        &mut cur.desc,
                        &mut cur.title,
                        &mut cur.nested_record_text,
                    );
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buf.clear();
    }
}

fn capture_dataitem_field(
    path: &[String],
    text: &str,
    sender: &mut String,
    time_text: &mut String,
    desc: &mut String,
    title: &mut String,
    nested_record: &mut String,
) {
    if text.is_empty() {
        return;
    }
    if ends_with(path, &["dataitem", "sourcename"]) {
        sender.push_str(text);
    } else if ends_with(path, &["dataitem", "sourcetime"]) {
        time_text.push_str(text);
    } else if ends_with(path, &["dataitem", "datadesc"]) {
        desc.push_str(text);
    } else if ends_with(path, &["dataitem", "datatitle"]) {
        title.push_str(text);
    } else if ends_with(path, &["dataitem", "recordxml"]) {
        nested_record.push_str(text);
    }
}

fn ends_with(path: &[String], suffix: &[&str]) -> bool {
    if path.len() < suffix.len() {
        return false;
    }
    path[path.len() - suffix.len()..]
        .iter()
        .zip(suffix)
        .all(|(a, b)| a == b)
}

fn strip_html_tags_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn extract_plain_urls(text: &str) -> Vec<ExtractedLink> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        if token.starts_with("http://") || token.starts_with("https://") {
            let clean = token.trim_end_matches(|c: char| ".,);]}>\"'，。！？".contains(c));
            if let Some(link) = make_extracted_link(clean, None) {
                out.push(link);
            }
        }
    }
    out
}

fn make_extracted_link(url: &str, title: Option<String>) -> Option<ExtractedLink> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = after_scheme.split(['/', '?', '#']).next()?;
    let domain = host.split(':').next()?.to_ascii_lowercase();
    if domain.is_empty() || !domain.contains('.') {
        return None;
    }
    Some(ExtractedLink {
        url: url.to_string(),
        domain,
        title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quote_message_and_extracts_reply_server_id() {
        let xml = r#"wxid_alice:
<msg><appmsg><title>同意这个方案</title><type>57</type>
<refermsg><svrid>88776655</svrid><displayname>Bob</displayname><content>明天上午10点开会</content></refermsg>
</appmsg></msg>"#;
        let parsed = parse_message_rich("12345@chatroom", 49, 57, xml);
        assert_eq!(parsed.display_text, "同意这个方案");
        assert_eq!(parsed.reply_to_server_id, Some(88776655));
        assert!(matches!(
            parsed.rich_payload,
            Some(RichPayload::Quote {
                quoted_server_id: Some(88776655),
                ..
            })
        ));
    }

    #[test]
    fn parses_nested_merged_forward_recorditem() {
        let inner = "&lt;recordinfo&gt;&lt;datalist&gt;&lt;dataitem datatype=&quot;1&quot;&gt;&lt;sourcename&gt;Carol&lt;/sourcename&gt;&lt;datadesc&gt;发票已发邮箱&lt;/datadesc&gt;&lt;/dataitem&gt;&lt;/datalist&gt;&lt;/recordinfo&gt;";
        let outer = format!(
            "&lt;recordinfo&gt;&lt;datalist&gt;\
             &lt;dataitem datatype=&quot;1&quot;&gt;&lt;sourcename&gt;Alice&lt;/sourcename&gt;&lt;sourcetime&gt;12-14 09:00&lt;/sourcetime&gt;&lt;datadesc&gt;核对下星巴克报销&lt;/datadesc&gt;&lt;/dataitem&gt;\
             &lt;dataitem datatype=&quot;17&quot;&gt;&lt;sourcename&gt;Bob&lt;/sourcename&gt;&lt;datatitle&gt;嵌套记录&lt;/datatitle&gt;&lt;recordxml&gt;{inner}&lt;/recordxml&gt;&lt;/dataitem&gt;\
             &lt;/datalist&gt;&lt;/recordinfo&gt;"
        );
        let xml = format!(
            "<msg><appmsg><title>报销沟通记录</title><type>19</type><recorditem>{outer}</recorditem></appmsg></msg>"
        );
        let parsed = parse_message_rich("wxid_a", 49, 19, &xml);
        assert_eq!(parsed.display_text, "[聊天记录] 报销沟通记录");
        assert_eq!(parsed.forwarded_items.len(), 3);
        assert_eq!(parsed.forwarded_items[0].parent_idx, None);
        assert_eq!(parsed.forwarded_items[0].display_text, "核对下星巴克报销");
        assert_eq!(parsed.forwarded_items[2].parent_idx, Some(1));
        assert_eq!(parsed.forwarded_items[2].display_text, "发票已发邮箱");
    }

    #[test]
    fn parses_link_card_and_extracts_domain() {
        let xml = r#"<msg><appmsg><title>Tantivy Architecture</title><des>Fast Rust search</des><type>5</type><url>https://github.com/quickwit-oss/tantivy</url><sourcedisplayname>GitHub</sourcedisplayname></appmsg></msg>"#;
        let parsed = parse_message_rich("wxid_a", 49, 5, xml);
        assert_eq!(parsed.display_text, "[链接] Tantivy Architecture");
        assert_eq!(parsed.links.len(), 1);
        assert_eq!(parsed.links[0].domain, "github.com");
    }

    #[test]
    fn parses_revoke_sysmsg_target_server_id() {
        let xml = r#"<sysmsg type="revokemsg"><revokemsg><newmsgid>998877</newmsgid><replacemsg>"Alice" 撤回了一条消息</replacemsg></revokemsg></sysmsg>"#;
        let parsed = parse_message_rich("wxid_a", 10002, 0, xml);
        assert!(parsed.is_recall_notice);
        assert_eq!(parsed.revoked_target_server_id, Some(998877));
    }
}
