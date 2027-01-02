//! Bounded static extractor for WeChat's client-rendered `window.cgiDataNew` templates
//! (`item_show_type = 8` picture galleries and `item_show_type = 10` text-only posts)
//! and `mmbizwap:secitptpage/verify.html` script-rendered verification pages.
//!
//! Operates purely on static UTF-8 HTML text with linear-time scanning and zero JS execution.

use scraper::Html;

use super::{
    body::{emit_figure_image, is_svg_image_url, simple_node},
    check_url, collect_plain_text, normalize_inline, preflight, GapKind, ImageRole, NodeKind, Scan,
    State, UrlVal, MAX_IMAGES, MAX_OUTPUT_NODES, MAX_TEXT_BYTES,
};

/// Upper bound on bytes scanned inside `window.cgiDataNew = { ... }`.
const MAX_CGI_SCAN_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on a single extracted JS string literal before unescaping.
const MAX_JS_STRING_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on newline-delimited lines scanned in `cgiDataNew` text bodies.
const MAX_CGI_TEXT_LINES: usize = 8_192;
/// Upper bound on total bytes fed to `Html::parse_fragment` across a `cgiDataNew` text body.
const MAX_CGI_FRAGMENT_BYTES: usize = MAX_TEXT_BYTES;
/// Per-line and cumulative pre-parse tag bounds for `cgiDataNew` HTML fragments.
const MAX_FRAGMENT_TAGS: usize = 4_096;
const MAX_FRAGMENT_TOTAL_TAGS: usize = 16_384;
const MAX_FRAGMENT_NESTING: usize = 128;
/// Upper bound on raw metadata field bytes decoded via HTML fragment parsing.
const MAX_METADATA_DECODE_BYTES: usize = 8 * 1024;

/// Detects WeChat's JS-rendered security verification shell (`mmbizwap:secitptpage/verify.html`),
/// which ships an empty `<div class="weui-msg">` in static HTML and renders its challenge via JS.
pub(super) fn detect_verify_script(html: &str) -> bool {
    html.contains("PAGE_MID='mmbizwap:secitptpage/verify.html'")
        || html.contains("PAGE_MID=\"mmbizwap:secitptpage/verify.html\"")
        || html.contains("seajs.use('secitptpage/template/verify.js')")
        || html.contains("seajs.use(\"secitptpage/template/verify.js\")")
}

/// Detects WeChat's Vite SPA private/restricted article shell (`res.wx.qq.com/mmbizappmsg/.../assets/private*.js`),
/// which never serves public static article content and should not be retried repeatedly.
pub(super) fn detect_private_shell(html: &str) -> bool {
    html.contains("res.wx.qq.com/mmbizappmsg/")
        && (html.contains("/assets/private.")
            || html.contains("/assets/private_vite_entry.")
            || html.contains("/assets/private-legacy."))
}

#[derive(Default)]
struct CgiDataFields {
    item_show_type: Option<u32>,
    title: Option<String>,
    nick_name: Option<String>,
    author: Option<String>,
    create_time: Option<String>,
    content_noencode: Option<String>,
    text_page_content: Option<String>,
    gallery_urls: Vec<String>,
}

/// Attempts bounded static extraction from `window.cgiDataNew` for `item_show_type` 8 (picture
/// gallery / "小绿书") and 10 (text-only posts). Returns `Some(is_gallery)` when body content
/// was extracted, or `None` if no supported `cgiDataNew` payload is present.
pub(super) fn extract_cgi_data_new(
    html: &str,
    scan: &mut Scan<'_>,
    state: &mut State,
) -> Option<bool> {
    let fields = parse_cgi_data_new(html)?;
    let show_type = fields.item_show_type?;
    if show_type == 5 || show_type == 7 {
        scan.media_template = true;
        return None;
    }
    if show_type != 8 && show_type != 10 {
        return None;
    }

    if scan.dom_title.is_none() {
        scan.dom_title = fields
            .title
            .as_deref()
            .map(decode_metadata_field)
            .filter(|s| !s.is_empty());
    }
    if scan.byline.publisher.is_none() {
        scan.byline.publisher = fields
            .nick_name
            .as_deref()
            .map(decode_metadata_field)
            .filter(|s| !s.is_empty());
    }
    if scan.byline.author.is_none() {
        scan.byline.author = fields
            .author
            .as_deref()
            .map(decode_metadata_field)
            .filter(|s| !s.is_empty());
    }
    if scan.byline.published_at.is_none() {
        scan.byline.published_at = fields
            .create_time
            .as_deref()
            .map(normalize_inline)
            .filter(|s| !s.is_empty());
    }

    let mut emitted_images = 0usize;
    if show_type == 8 {
        for raw_url in &fields.gallery_urls {
            if let UrlVal::Valid(url) = check_url(Some(raw_url)) {
                if is_svg_image_url(&url) {
                    continue;
                }
                if emit_figure_image(
                    Some(url),
                    Some("cgiDataNew"),
                    ImageRole::Gallery,
                    None,
                    None,
                    Vec::new(),
                    state,
                )
                .is_some()
                {
                    emitted_images += 1;
                }
            }
        }
    }

    let raw_text = fields
        .content_noencode
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if show_type == 10 {
                fields
                    .text_page_content
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        });

    let mut emitted_text = 0usize;
    if let Some(body) = raw_text {
        emitted_text = emit_text_paragraphs(body, state);
    }

    if emitted_images == 0 && emitted_text == 0 {
        return None;
    }

    state.hints.body_source = Some(
        if show_type == 8 {
            "cgiDataNew:picture_page"
        } else {
            "cgiDataNew:text_page"
        }
        .into(),
    );
    Some(show_type == 8 && emitted_images > 0)
}

fn emit_text_paragraphs(raw: &str, state: &mut State) -> usize {
    let mut count = 0usize;
    let mut lines_seen = 0usize;
    let mut fragment_bytes = 0usize;
    let mut remaining_tags = MAX_FRAGMENT_TOTAL_TAGS;

    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        for subline in line.split('\r') {
            lines_seen += 1;
            if lines_seen > MAX_CGI_TEXT_LINES {
                state.mark_cap(GapKind::OutputNodeLimit, "cgiDataNew text line cap reached");
                return count;
            }
            if subline.trim().is_empty() {
                continue;
            }
            let cleaned = if !subline.contains('<') && !subline.contains('&') {
                subline.to_string()
            } else {
                if fragment_bytes.saturating_add(subline.len()) > MAX_CGI_FRAGMENT_BYTES {
                    state.mark_cap(GapKind::TextLimit, "cgiDataNew HTML fragment byte cap reached");
                    return count;
                }
                let max_tags = remaining_tags.min(MAX_FRAGMENT_TAGS);
                match strip_inline_html(subline, max_tags) {
                    Some((stripped, tags_used)) => {
                        remaining_tags = remaining_tags.saturating_sub(tags_used);
                        fragment_bytes += subline.len();
                        stripped
                    }
                    None => {
                        state.mark_cap(
                            GapKind::DepthLimit,
                            "cgiDataNew HTML fragment exceeds pre-parse bounds",
                        );
                        return count;
                    }
                }
            };
            let text = normalize_inline(&cleaned);
            // Skip empty, NBSP-only, or zero-width-space-only separator lines common in WeChat posts.
            if text
                .chars()
                .all(|c| c.is_whitespace() || matches!(c, '\u{200b}' | '\u{feff}'))
            {
                continue;
            }
            if state.push_node(simple_node(NodeKind::Paragraph, text)).is_some() {
                count += 1;
            } else {
                return count;
            }
            if state.nodes.len() >= MAX_OUTPUT_NODES || state.text_bytes >= MAX_TEXT_BYTES {
                return count;
            }
        }
    }
    count
}

fn decode_metadata_field(raw: &str) -> String {
    let decoded = if raw.contains('&') {
        let end = floor_char_boundary(raw, raw.len().min(MAX_METADATA_DECODE_BYTES));
        let capped = &raw[..end];
        let escaped = capped.replace('<', "&lt;");
        if preflight::check_html_bounds(
            escaped.as_bytes(),
            MAX_FRAGMENT_TAGS,
            MAX_FRAGMENT_NESTING,
        )
        .is_ok()
        {
            let frag = Html::parse_fragment(&escaped);
            collect_plain_text(*frag.root_element(), 4096).unwrap_or_default()
        } else {
            capped.to_string()
        }
    } else {
        raw.to_string()
    };
    normalize_inline(&decoded)
}

fn strip_inline_html(line: &str, max_tags: usize) -> Option<(String, usize)> {
    if !line.contains('<') && !line.contains('&') {
        return Some((line.to_string(), 0));
    }
    let tags = preflight::check_html_bounds(line.as_bytes(), max_tags, MAX_FRAGMENT_NESTING).ok()?;
    let frag = Html::parse_fragment(line);
    let plain = collect_plain_text(*frag.root_element(), MAX_TEXT_BYTES).unwrap_or_default();
    Some((plain, tags))
}

fn find_cgi_data_new_object(html: &str) -> Option<&str> {
    let needle = "window.cgiDataNew";
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find(needle) {
        let after = search_from + rel + needle.len();
        let rest = html[after..].trim_start();
        if let Some(after_eq) = rest.strip_prefix('=') {
            let after_eq = after_eq.trim_start();
            if after_eq.starts_with('{') {
                return Some(after_eq);
            }
        }
        search_from = after;
    }
    None
}

fn parse_cgi_data_new(html: &str) -> Option<CgiDataFields> {
    let obj_start = find_cgi_data_new_object(html)?;
    let scan_end = floor_char_boundary(obj_start, obj_start.len().min(MAX_CGI_SCAN_BYTES));
    let bytes = &obj_start.as_bytes()[..scan_end];

    let mut out = CgiDataFields::default();
    let mut i = 1usize; // skip opening '{'
    let mut depth = 1usize;

    while i < bytes.len() && depth > 0 {
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'\'' | b'"' => {
                i = skip_js_string(bytes, i);
            }
            b if depth == 1 && is_ident_start(b) => {
                let key_start = i;
                while i < bytes.len() && is_ident_cont(bytes[i]) {
                    i += 1;
                }
                let key = &obj_start[key_start..i];
                let after_key = skip_ws_and_comments(bytes, i);
                if after_key >= bytes.len() || bytes[after_key] != b':' {
                    i = after_key;
                    continue;
                }
                let val_pos = skip_ws_and_comments(bytes, after_key + 1);
                match key {
                    "item_show_type" => {
                        let (num, next) = parse_js_u32(obj_start, bytes, val_pos);
                        if num.is_some() {
                            out.item_show_type = num;
                        }
                        i = next;
                    }
                    "title" if out.title.is_none() => {
                        let (s, next) = parse_js_string(obj_start, bytes, val_pos);
                        out.title = s;
                        i = next;
                    }
                    "nick_name" if out.nick_name.is_none() => {
                        let (s, next) = parse_js_string(obj_start, bytes, val_pos);
                        out.nick_name = s;
                        i = next;
                    }
                    "author" if out.author.is_none() => {
                        let (s, next) = parse_js_string(obj_start, bytes, val_pos);
                        out.author = s;
                        i = next;
                    }
                    "create_time" if out.create_time.is_none() => {
                        let (s, next) = parse_js_string(obj_start, bytes, val_pos);
                        out.create_time = s;
                        i = next;
                    }
                    "content_noencode" if out.content_noencode.is_none() => {
                        let (s, next) = parse_js_string(obj_start, bytes, val_pos);
                        out.content_noencode = s;
                        i = next;
                    }
                    "picture_page_info_list" if out.gallery_urls.is_empty() => {
                        let (urls, next) = parse_picture_list(obj_start, bytes, val_pos);
                        out.gallery_urls = urls;
                        i = next;
                    }
                    "text_page_info" if out.text_page_content.is_none() => {
                        let (content, next) = parse_text_page_info(obj_start, bytes, val_pos);
                        out.text_page_content = content;
                        i = next;
                    }
                    _ => {
                        i = val_pos;
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    Some(out)
}

/// Scans `picture_page_info_list: [ { cdn_url: '...', ... }, ... ]` and extracts only the direct
/// top-level `cdn_url` of each element object (ignoring nested `watermark_info` / `live_photo` /
/// `crop_info` URLs).
fn parse_picture_list(src: &str, bytes: &[u8], start: usize) -> (Vec<String>, usize) {
    if start >= bytes.len() || bytes[start] != b'[' {
        return (Vec::new(), start);
    }
    let mut urls = Vec::new();
    let mut i = start + 1;
    let mut arr_depth = 1usize; // 1 = inside `[...]`, 2 = inside direct `{...}` element
    let mut elem_has_url = false;

    while i < bytes.len() && arr_depth > 0 {
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' => {
                arr_depth += 1;
                if arr_depth == 2 {
                    elem_has_url = false;
                }
                i += 1;
            }
            b'[' => {
                arr_depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                arr_depth -= 1;
                i += 1;
            }
            b'\'' | b'"' => {
                i = skip_js_string(bytes, i);
            }
            b if arr_depth == 2 && !elem_has_url && is_ident_start(b) => {
                let key_start = i;
                while i < bytes.len() && is_ident_cont(bytes[i]) {
                    i += 1;
                }
                let key = &src[key_start..i];
                let after_key = skip_ws_and_comments(bytes, i);
                if after_key >= bytes.len() || bytes[after_key] != b':' {
                    i = after_key;
                    continue;
                }
                let val_pos = skip_ws_and_comments(bytes, after_key + 1);
                if key == "cdn_url" {
                    let (url, next) = parse_js_string(src, bytes, val_pos);
                    if let Some(u) = url.filter(|s| !s.is_empty()) {
                        if urls.len() <= MAX_IMAGES {
                            urls.push(u);
                        }
                        elem_has_url = true;
                    }
                    i = next;
                } else {
                    i = val_pos;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    (urls, i)
}

/// Scans `text_page_info: { content: '...', ... }` at depth 1 for its `content` string.
fn parse_text_page_info(src: &str, bytes: &[u8], start: usize) -> (Option<String>, usize) {
    if start >= bytes.len() || bytes[start] != b'{' {
        return (None, start);
    }
    let mut content = None;
    let mut i = start + 1;
    let mut depth = 1usize;

    while i < bytes.len() && depth > 0 {
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'\'' | b'"' => {
                i = skip_js_string(bytes, i);
            }
            b if depth == 1 && content.is_none() && is_ident_start(b) => {
                let key_start = i;
                while i < bytes.len() && is_ident_cont(bytes[i]) {
                    i += 1;
                }
                let key = &src[key_start..i];
                let after_key = skip_ws_and_comments(bytes, i);
                if after_key >= bytes.len() || bytes[after_key] != b':' {
                    i = after_key;
                    continue;
                }
                let val_pos = skip_ws_and_comments(bytes, after_key + 1);
                if key == "content" {
                    let (s, next) = parse_js_string(src, bytes, val_pos);
                    content = s;
                    i = next;
                } else {
                    i = val_pos;
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    (content, i)
}

fn parse_js_u32(src: &str, bytes: &[u8], start: usize) -> (Option<u32>, usize) {
    if start >= bytes.len() {
        return (None, start);
    }
    if bytes[start] == b'\'' || bytes[start] == b'"' {
        let (s, next) = parse_js_string(src, bytes, start);
        let parsed = s.and_then(|v| v.trim().parse::<u32>().ok());
        return (parsed, next);
    }
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start {
        return (None, start);
    }
    (src[start..i].parse::<u32>().ok(), i)
}

fn parse_js_string(src: &str, bytes: &[u8], start: usize) -> (Option<String>, usize) {
    if start >= bytes.len() || (bytes[start] != b'\'' && bytes[start] != b'"') {
        return (None, start);
    }
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if b == quote {
            let raw = &src[start + 1..i];
            let next = i + 1;
            if raw.len() > MAX_JS_STRING_BYTES {
                return (None, next);
            }
            return (Some(unescape_js_string(raw)), next);
        } else {
            i += 1;
        }
    }
    (None, bytes.len())
}

fn skip_js_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i = (i + 2).min(bytes.len());
        } else if b == quote {
            return i + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn unescape_js_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'\'' => {
                out.push('\'');
                i += 1;
            }
            b'"' => {
                out.push('"');
                i += 1;
            }
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'/' => {
                out.push('/');
                i += 1;
            }
            b'x' if i + 2 < bytes.len() => {
                if let Some(code) = parse_hex_bytes(&bytes[i + 1..i + 3]) {
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                        i += 3;
                        continue;
                    }
                }
                out.push('\\');
            }
            b'u' if i + 4 < bytes.len() => {
                if let Some(code) = parse_hex_bytes(&bytes[i + 1..i + 5]) {
                    // Handle UTF-16 surrogate pairs (`😂`).
                    if (0xD800..=0xDBFF).contains(&code)
                        && i + 10 < bytes.len()
                        && bytes[i + 5] == b'\\'
                        && bytes[i + 6] == b'u'
                    {
                        if let Some(low) = parse_hex_bytes(&bytes[i + 7..i + 11]) {
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let cp = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                                if let Some(ch) = char::from_u32(cp) {
                                    out.push(ch);
                                    i += 11;
                                    continue;
                                }
                            }
                        }
                    }
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                        i += 5;
                        continue;
                    }
                }
                out.push('\\');
            }
            _ => {
                let ch = raw[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn parse_hex_bytes(bytes: &[u8]) -> Option<u32> {
    let mut val = 0u32;
    for &b in bytes {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u32,
            b'a'..=b'f' => (b - b'a' + 10) as u32,
            b'A'..=b'F' => (b - b'A' + 10) as u32,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}
