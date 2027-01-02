//! WeChat system message (`<sysmsg>`), pat/revoke/group-rename, `$wxid_` placeholder, and
//! `<solitaire>` XML parsers.
use std::collections::HashMap;

use quick_xml::{events::Event, Reader};

use super::{event_attr, extract_tag_text, strip_xml_tags};

/// Collapse runs of ASCII/Unicode whitespace into single spaces and trim ends.
fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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

/// Hard cap on expanded `<sysmsg type="sysmsgtemplate">` output bytes to prevent memory exhaustion.
const MAX_SYSMSG_OUTPUT_BYTES: usize = 64 * 1024;

/// Append as much of `s` as fits within `max_bytes` without splitting a UTF-8 codepoint.
/// Returns `true` once `out` reaches `max_bytes`.
fn push_str_capped(out: &mut String, s: &str, max_bytes: usize) -> bool {
    let remaining = max_bytes.saturating_sub(out.len());
    if s.len() <= remaining {
        out.push_str(s);
        return out.len() >= max_bytes;
    }
    let mut end = remaining;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&s[..end]);
    true
}

/// Single-pass left-to-right `$name$` placeholder expansion over `template`.
/// Substituted values are written directly to the output buffer and never re-scanned,
/// preventing exponential ("Billion Laughs") or quadratic template expansion.
fn expand_sysmsg_template(template: &str, links: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len().min(MAX_SYSMSG_OUTPUT_BYTES));
    let mut rest = template;
    while !rest.is_empty() {
        let Some(dollar_pos) = rest.find('$') else {
            push_str_capped(&mut out, rest, MAX_SYSMSG_OUTPUT_BYTES);
            break;
        };
        if dollar_pos > 0 && push_str_capped(&mut out, &rest[..dollar_pos], MAX_SYSMSG_OUTPUT_BYTES)
        {
            break;
        }
        let after_open = &rest[dollar_pos + 1..];
        let Some(close_rel) = after_open.find('$') else {
            push_str_capped(&mut out, &rest[dollar_pos..], MAX_SYSMSG_OUTPUT_BYTES);
            break;
        };
        let name = &after_open[..close_rel];
        if let Some(val) = links.get(name) {
            if push_str_capped(&mut out, val, MAX_SYSMSG_OUTPUT_BYTES) {
                break;
            }
            rest = &after_open[close_rel + 1..];
        } else {
            // Not a known link placeholder; emit up to the next `$` so it can start a valid token.
            if push_str_capped(
                &mut out,
                &rest[dollar_pos..dollar_pos + 1 + close_rel],
                MAX_SYSMSG_OUTPUT_BYTES,
            ) {
                break;
            }
            rest = &after_open[close_rel..];
        }
    }
    out
}

fn parse_sysmsgtemplate(xml: &str) -> Option<String> {
    let (plain, template, links) = parse_sysmsgtemplate_parts(xml)?;
    if !plain.is_empty() && !has_template_placeholder(&plain) {
        let mut capped = String::with_capacity(plain.len().min(MAX_SYSMSG_OUTPUT_BYTES));
        push_str_capped(&mut capped, &plain, MAX_SYSMSG_OUTPUT_BYTES);
        let out = collapse_ws(&capped);
        if !out.is_empty() {
            return Some(out);
        }
    }
    if template.is_empty() {
        return None;
    }
    let rendered = expand_sysmsg_template(&template, &links).replace("\\n", " ");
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
