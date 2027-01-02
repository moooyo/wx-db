//! Ordered rich-text and static gallery extraction from a selected subtree.
use std::collections::HashSet;

use super::*;

#[derive(Default)]
pub(super) struct Resources {
    pub images: usize,
    pub backgrounds: usize,
    pub embedded: bool,
    pub limit: bool,
}

/// Returns the byte offset of the first ASCII case-insensitive match of an ASCII `needle`.
pub(super) fn find_ignore_ascii_case(haystack: &str, needle: &str) -> Option<usize> {
    debug_assert!(needle.is_ascii());
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() {
        return Some(0);
    }
    if nb.len() > hb.len() {
        return None;
    }
    hb.windows(nb.len())
        .position(|w| w.eq_ignore_ascii_case(nb))
}

pub(super) fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    find_ignore_ascii_case(haystack, needle).is_some()
}

/// Upper bound on bytes inspected inside a single inline `style` attribute.
const MAX_INLINE_STYLE_SCAN_BYTES: usize = 16 * 1024;

fn cap_inline_style(style: &str) -> &str {
    if style.len() <= MAX_INLINE_STYLE_SCAN_BYTES {
        return style;
    }
    let mut end = MAX_INLINE_STYLE_SCAN_BYTES;
    while end > 0 && !style.is_char_boundary(end) {
        end -= 1;
    }
    &style[..end]
}

pub(super) fn inventory_body(root: TreeNode<'_>) -> Resources {
    let mut out = Resources::default();
    let mut stack = vec![(root, 0)];
    let mut count = 0;
    while let Some((node, depth)) = stack.pop() {
        count += 1;
        if count > MAX_DOM_NODES || depth > MAX_DOM_DEPTH {
            out.limit = true;
            break;
        }
        if let Some(el) = as_el(node) {
            let tag = el.name();
            if matches!(tag, "script" | "style" | "noscript" | "template") {
                continue;
            }
            if tag == "img" && !is_svg_only_img_el(el) && !is_tiny_decorative_img(node, el) {
                out.images += 1;
            }
            if matches!(
                tag,
                "video"
                    | "audio"
                    | "iframe"
                    | "embed"
                    | "object"
                    | "svg"
                    | "canvas"
                    | "mpvoice"
                    | "qqmusic"
            ) || tag.starts_with("mp-")
            {
                out.embedded = true;
            }
            if let Some(style) = el.attr("style") {
                let style = cap_inline_style(style);
                if contains_ignore_ascii_case(style, "background") {
                    let mut rest = style;
                    while let Some(idx) = find_ignore_ascii_case(rest, "url(") {
                        let after = &rest[idx + 4..];
                        let Some(end) = after.find(')') else {
                            break;
                        };
                        let candidate = after[..end]
                            .trim()
                            .trim_matches(|c| c == '"' || c == '\'');
                        if !is_svg_image_url(candidate) {
                            out.backgrounds += 1;
                        }
                        rest = &after[end + 1..];
                    }
                }
            }
        }
        push_children_rev(&mut stack, node, depth + 1);
    }
    out
}

pub(super) fn extract_gallery(root: TreeNode<'_>, caption: Option<String>, state: &mut State) {
    let mut stack = vec![(root, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if !state.step_body_dom() {
            break;
        }
        if !state.check_depth(depth) {
            continue;
        }
        if let Some(el) = as_el(node) {
            if is_ignored_tag(el.name()) {
                continue;
            }
            if el.name() == "img" {
                emit_image_el(node, el, ImageRole::Gallery, None, state);
                continue;
            }
            if has_class(
                el,
                &["swiper_item_img", "wx_img_swiper_item", "share_media_item"],
            ) {
                if let Some((url, src)) = extract_bg_or_attr_image(el) {
                    emit_figure_image(
                        Some(url),
                        Some(src),
                        ImageRole::Gallery,
                        None,
                        None,
                        Vec::new(),
                        state,
                    );
                } else if !has_descendant_img(node) {
                    if let Some(slot) = state.push_image(blank_img(ImageRole::Gallery)) {
                        state.push_gap(
                            GapKind::MissingImageUrl,
                            "gallery item missing image URL",
                            Some(slot),
                        );
                    }
                }
            }
        }
        push_children_rev(&mut stack, node, depth + 1);
    }
    if let Some(text) = caption.filter(|t| !t.is_empty()) {
        state.push_node(simple_node(NodeKind::Paragraph, text));
    }
}

/// Single-pass linear DOM walker for body regions.
pub(super) fn walk_body(
    node: TreeNode<'_>,
    depth: usize,
    quote_depth: u8,
    list_depth: u8,
    run: &mut InlineRun,
    state: &mut State,
) {
    if !state.step_body_dom() || !state.check_depth(depth) {
        return;
    }
    for child in node.children() {
        match child.value() {
            Node::Text(t) => run.text.push_str(t),
            Node::Element(el) => {
                let tag = el.name();
                if tag == "svg" {
                    extract_svg_media(child, depth + 1, quote_depth, list_depth, run, state);
                    continue;
                }
                if is_ignored_tag(tag) {
                    continue;
                }
                if tag == "br" {
                    run.text.push(BR_SENTINEL);
                    continue;
                }
                if is_inline_tag(tag) {
                    if tag == "a" && run.links.len() < 32 {
                        if let UrlVal::Valid(u) = check_url(el.attr("href")) {
                            run.links.push(u);
                        }
                    }
                    walk_body(child, depth + 1, quote_depth, list_depth, run, state);
                    continue;
                }

                flush_run(run, quote_depth, state);
                if let Some(bg_url) = extract_css_bg_url(el) {
                    emit_figure_image(
                        Some(bg_url),
                        Some("style"),
                        ImageRole::Background,
                        None,
                        None,
                        Vec::new(),
                        state,
                    );
                }

                match tag {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        let level = tag.as_bytes()[1] - b'0';
                        let mut sub = InlineRun::default();
                        collect_cell(child, depth + 1, &mut sub, state);
                        let text = normalize_inline(&sub.text);
                        if !text.is_empty() {
                            let mut n = simple_node(NodeKind::Heading, text);
                            n.level = Some(level);
                            n.links = sub.links;
                            state.push_node(n);
                        }
                    }
                    "blockquote" => {
                        let mut sub = InlineRun::default();
                        let qd = quote_depth.saturating_add(1);
                        walk_body(child, depth + 1, qd, list_depth, &mut sub, state);
                        flush_run(&mut sub, qd, state);
                    }
                    "ul" | "ol" => {
                        let mut sub = InlineRun::default();
                        walk_body(
                            child,
                            depth + 1,
                            quote_depth,
                            list_depth.saturating_add(1),
                            &mut sub,
                            state,
                        );
                        flush_run(&mut sub, quote_depth, state);
                    }
                    "li" => {
                        let mut sub = InlineRun::default();
                        let mut nested = Vec::new();
                        for li_c in child.children() {
                            if as_el(li_c).is_some_and(|e| matches!(e.name(), "ul" | "ol")) {
                                nested.push(li_c);
                            } else {
                                collect_cell_child(li_c, depth + 1, &mut sub, state);
                            }
                        }
                        let text = normalize_inline(&sub.text);
                        if !text.is_empty() {
                            let mut n = simple_node(NodeKind::ListItem, text);
                            n.depth = Some(list_depth.max(1));
                            n.links = sub.links;
                            state.push_node(n);
                        }
                        for nl in nested {
                            let mut nr = InlineRun::default();
                            walk_body(
                                nl,
                                depth + 1,
                                quote_depth,
                                list_depth.saturating_add(1),
                                &mut nr,
                                state,
                            );
                            flush_run(&mut nr, quote_depth, state);
                        }
                    }
                    "pre" => {
                        let text = collect_code(child, depth + 1, state)
                            .replace("\r\n", "\n")
                            .replace('\r', "\n");
                        if !text.trim().is_empty() {
                            state.push_node(simple_node(NodeKind::Code, text));
                        }
                    }
                    "table" => extract_table(child, depth + 1, state),
                    "figure" => extract_figure(child, depth + 1, state),
                    "img" => emit_image_el(child, el, ImageRole::Inline, None, state),
                    "video"
                    | "audio"
                    | "iframe"
                    | "mpvoice"
                    | "qqmusic"
                    | "mp-common-videosnap"
                    | "mp-common-mpaudio"
                    | "mp-miniprogram"
                    | "mp-common-profile" => extract_media(child, el, state),
                    _ => {
                        let mut sub = InlineRun::default();
                        walk_body(child, depth + 1, quote_depth, list_depth, &mut sub, state);
                        flush_run(&mut sub, quote_depth, state);
                    }
                }
            }
            _ => {}
        }
    }
}

pub(super) fn flush_run(run: &mut InlineRun, quote_depth: u8, state: &mut State) {
    let text = normalize_inline(&run.text);
    run.text.clear();
    let links = std::mem::take(&mut run.links);
    if text.is_empty() {
        return;
    }
    let mut n = simple_node(
        if quote_depth > 0 {
            NodeKind::Quote
        } else {
            NodeKind::Paragraph
        },
        text,
    );
    n.depth = (quote_depth > 0).then_some(quote_depth);
    n.links = links;
    state.push_node(n);
}

fn collect_cell(node: TreeNode<'_>, depth: usize, run: &mut InlineRun, state: &mut State) {
    if !state.step_body_dom() || !state.check_depth(depth) {
        return;
    }
    for c in node.children() {
        collect_cell_child(c, depth + 1, run, state);
    }
}

fn collect_cell_child(child: TreeNode<'_>, depth: usize, run: &mut InlineRun, state: &mut State) {
    match child.value() {
        Node::Text(t) => run.text.push_str(t),
        Node::Element(el) => {
            if is_ignored_tag(el.name()) {
                return;
            }
            match el.name() {
                "br" => run.text.push(BR_SENTINEL),
                "img" => emit_image_el(child, el, ImageRole::Inline, None, state),
                "a" => {
                    if run.links.len() < 32 {
                        if let UrlVal::Valid(u) = check_url(el.attr("href")) {
                            run.links.push(u);
                        }
                    }
                    collect_cell(child, depth, run, state);
                }
                _ => collect_cell(child, depth, run, state),
            }
        }
        _ => {}
    }
}

fn collect_code(node: TreeNode<'_>, depth: usize, state: &mut State) -> String {
    let (mut out, mut stack) = (String::new(), vec![(node, depth)]);
    while let Some((cur, d)) = stack.pop() {
        if !state.step_body_dom() || !state.check_depth(d) {
            break;
        }
        match cur.value() {
            Node::Text(t) => out.push_str(t),
            Node::Element(el) if is_ignored_tag(el.name()) => continue,
            Node::Element(el) if el.name() == "br" => out.push('\n'),
            Node::Element(_) => push_children_rev(&mut stack, cur, d + 1),
            _ => {}
        }
    }
    out
}

fn extract_table(table: TreeNode<'_>, depth: usize, state: &mut State) {
    let (mut rows, mut stack) = (Vec::new(), vec![(table, depth)]);
    while let Some((cur, d)) = stack.pop() {
        if !state.step_body_dom() || !state.check_depth(d) {
            break;
        }
        if let Some(el) = as_el(cur) {
            if is_ignored_tag(el.name()) {
                continue;
            }
            if el.name() == "tr" {
                let mut cells = Vec::new();
                for cell in cur.children() {
                    if as_el(cell).is_some_and(|e| matches!(e.name(), "td" | "th")) {
                        let mut sub = InlineRun::default();
                        collect_cell(cell, d + 1, &mut sub, state);
                        cells.push(normalize_inline(&sub.text));
                    }
                }
                if !cells.is_empty() {
                    rows.push(cells);
                }
                continue;
            }
        }
        push_children_rev(&mut stack, cur, d + 1);
    }
    if !rows.is_empty() {
        let text = rows
            .iter()
            .map(|r| r.join(" | "))
            .collect::<Vec<_>>()
            .join("\n");
        let mut n = simple_node(NodeKind::Table, text);
        n.rows = rows;
        state.push_node(n);
    }
}

fn extract_figure(fig: TreeNode<'_>, depth: usize, state: &mut State) {
    let (mut caption, mut imgs, mut stack) = (None, Vec::new(), vec![(fig, depth)]);
    while let Some((cur, d)) = stack.pop() {
        if !state.step_body_dom() || !state.check_depth(d) {
            break;
        }
        if let Some(el) = as_el(cur) {
            if is_ignored_tag(el.name()) {
                continue;
            }
            if el.name() == "figcaption" && caption.is_none() {
                caption = collect_plain_text(cur, 4096);
                continue;
            }
            if el.name() == "img" {
                imgs.push((cur, el));
                continue;
            }
        }
        push_children_rev(&mut stack, cur, d + 1);
    }
    if imgs.is_empty() {
        if let Some(cap) = caption {
            state.push_node(simple_node(NodeKind::Paragraph, cap));
        }
        return;
    }
    for (idx, (img_node, img_el)) in imgs.into_iter().enumerate() {
        emit_image_el(
            img_node,
            img_el,
            ImageRole::Inline,
            (idx == 0).then(|| caption.clone()).flatten(),
            state,
        );
    }
}

fn extract_media(node: TreeNode<'_>, el: &Element, state: &mut State) {
    let tag = el.name();
    let poster_slot = (tag == "video")
        .then(|| match check_url(el.attr("poster")) {
            UrlVal::Valid(u) => state.push_image(Illustration {
                url: Some(u),
                source: Some("poster".into()),
                ..blank_img(ImageRole::Poster)
            }),
            _ => None,
        })
        .flatten();
    let label = ["name", "title", "data-title"]
        .iter()
        .find_map(|a| el.attr(a).map(normalize_inline).filter(|s| !s.is_empty()))
        .or_else(|| collect_plain_text(node, 256))
        .unwrap_or_else(|| format!("[{tag}]"));
    let kind = if matches!(tag, "mp-miniprogram" | "mp-common-profile") {
        NodeKind::Unknown
    } else {
        NodeKind::Media
    };
    let mut n = simple_node(kind, label);
    n.slot = poster_slot.clone();
    let nid = state.push_node(n);
    if poster_slot.is_some() {
        if let Some(img) = state.images.last_mut() {
            img.node_id = nid;
        }
    }
    state.has_unsupported_media = true;
    state.push_gap(
        GapKind::UnsupportedMedia,
        format!("unsupported embedded element <{tag}>"),
        None,
    );
}

/// Extracts raster images (`<svg style="background-image: url(...)">`, `<image href="...">`,
/// and `<foreignObject>` HTML content) from WeChat interactive SVG layout articles without
/// ever preserving raw `<svg>` markup. Pure vector icons with no embedded raster media or
/// `<foreignObject>` content emit nothing and leave the surrounding inline run intact.
fn extract_svg_media(
    svg_node: TreeNode<'_>,
    depth: usize,
    quote_depth: u8,
    list_depth: u8,
    run: &mut InlineRun,
    state: &mut State,
) {
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut stack = vec![(svg_node, depth)];
    while let Some((cur, d)) = stack.pop() {
        if !state.step_body_dom() {
            break;
        }
        if !state.check_depth(d) {
            continue;
        }
        if let Some(el) = as_el(cur) {
            let tag = el.name();
            if matches!(tag, "script" | "style" | "noscript" | "template") {
                continue;
            }
            if let Some(bg_url) = extract_css_bg_url(el) {
                if seen_urls.insert(bg_url.clone()) {
                    flush_run(run, quote_depth, state);
                    emit_figure_image(
                        Some(bg_url),
                        Some("style"),
                        ImageRole::Background,
                        None,
                        None,
                        Vec::new(),
                        state,
                    );
                }
            }
            if tag == "image" {
                for attr in ["href", "xlink:href", "data-src"] {
                    if let UrlVal::Valid(u) = check_url(el.attr(attr)) {
                        if !is_svg_image_url(&u) && seen_urls.insert(u.clone()) {
                            flush_run(run, quote_depth, state);
                            emit_figure_image(
                                Some(u),
                                Some("svg-image"),
                                ImageRole::Inline,
                                None,
                                None,
                                Vec::new(),
                                state,
                            );
                        }
                        break;
                    }
                }
                continue;
            }
            if tag.eq_ignore_ascii_case("foreignobject") {
                flush_run(run, quote_depth, state);
                let mut sub = InlineRun::default();
                walk_body(cur, d + 1, quote_depth, list_depth, &mut sub, state);
                flush_run(&mut sub, quote_depth, state);
                continue;
            }
        }
        push_children_rev(&mut stack, cur, d + 1);
    }
}

/// Returns true for non-raster SVG asset URLs (such as WeChat's `mmbiz_svg` / `mmecoa_svg`
/// decorative dividers and icons) that must not be stored or served inline from `/blob/`.
pub(crate) fn is_svg_image_url(raw: &str) -> bool {
    let without_frag = raw.split('#').next().unwrap_or(raw).trim();
    let (path_part, query_part) = match without_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (without_frag, None),
    };
    let path_bytes = path_part.as_bytes();
    if contains_ignore_ascii_case(path_part, "/mmbiz_svg/")
        || contains_ignore_ascii_case(path_part, "/mmecoa_svg/")
        || (path_bytes.len() >= 4
            && path_bytes[path_bytes.len() - 4..].eq_ignore_ascii_case(b".svg"))
    {
        return true;
    }
    if let Some(query) = query_part {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.eq_ignore_ascii_case("wx_fmt") && v.eq_ignore_ascii_case("svg") {
                    return true;
                }
            }
        }
    }
    false
}

fn is_svg_only_img_el(el: &Element) -> bool {
    let mut saw_svg = false;
    for attr in ["data-src", "data-original", "data-actualsrc", "src"] {
        if let UrlVal::Valid(u) = check_url(el.attr(attr)) {
            if is_svg_image_url(&u) {
                saw_svg = true;
            } else {
                return false;
            }
        }
    }
    for u in parse_srcset(el.attr("data-srcset").or_else(|| el.attr("srcset"))) {
        if is_svg_image_url(&u) {
            saw_svg = true;
        } else {
            return false;
        }
    }
    saw_svg
}

const TINY_DECORATIVE_MAX_PX: u16 = 24;
const PRESERVED_DISPLAY_WIDTH_MAX_PX: u16 = 640;

fn parse_css_px_value(raw: &str) -> Option<u16> {
    let trimmed = raw
        .split('!')
        .next()
        .unwrap_or(raw)
        .trim();
    let num_str = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))?
        .trim();
    let val: f32 = num_str.parse().ok()?;
    if !val.is_finite() || val < 1.0 || val > 4096.0 {
        return None;
    }
    Some(val.round() as u16)
}

fn element_explicit_px_width(el: &Element, is_img: bool) -> Option<u16> {
    let mut min_px: Option<u16> = None;
    let mut css_declared_width = false;
    if let Some(style) = el.attr("style") {
        for decl in style.split(';') {
            let Some((prop, val)) = decl.split_once(':') else {
                continue;
            };
            let prop = prop.trim();
            if prop.eq_ignore_ascii_case("width") {
                css_declared_width = true;
                if let Some(px) = parse_css_px_value(val) {
                    min_px = Some(min_px.map_or(px, |m| m.min(px)));
                }
            } else if prop.eq_ignore_ascii_case("max-width") {
                if let Some(px) = parse_css_px_value(val) {
                    min_px = Some(min_px.map_or(px, |m| m.min(px)));
                }
            }
        }
    }
    if is_img && !css_declared_width {
        if let Some(raw_w) = el.attr("width").map(str::trim) {
            if let Some(px) = raw_w
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 1.0 && *v <= 4096.0)
                .map(|v| v.round() as u16)
                .or_else(|| parse_css_px_value(raw_w))
            {
                min_px = Some(min_px.map_or(px, |m| m.min(px)));
            }
        }
    }
    min_px
}

/// Infers the smallest explicit CSS/HTML pixel display width from an `<img>` and up to 3
/// enclosing layout wrappers inside the article body (stopping at `#js_content` / `body`).
fn infer_display_width_px(img_node: TreeNode<'_>) -> Option<u16> {
    let mut min_px: Option<u16> = None;
    let mut cur = Some(img_node);
    for depth in 0..=3 {
        let Some(node) = cur else {
            break;
        };
        if let Some(el) = as_el(node) {
            if depth > 0
                && (el.id() == Some("js_content")
                    || has_class(el, &["rich_media_content"])
                    || matches!(el.name(), "body" | "html"))
            {
                break;
            }
            if let Some(px) = element_explicit_px_width(el, depth == 0) {
                min_px = Some(min_px.map_or(px, |m| m.min(px)));
            }
        }
        cur = node.parent();
    }
    min_px
}

fn has_meaningful_alt(alt: Option<&str>) -> bool {
    alt.map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| !matches!(s, "图片" | "image" | "img" | "icon"))
}

fn is_tiny_decorative_img(node: TreeNode<'_>, el: &Element) -> bool {
    let alt = el
        .attr("alt")
        .map(normalize_inline)
        .filter(|s| !s.is_empty());
    if has_meaningful_alt(alt.as_deref()) {
        return false;
    }
    infer_display_width_px(node).is_some_and(|w| w <= TINY_DECORATIVE_MAX_PX)
}

fn emit_image_el(
    node: TreeNode<'_>,
    el: &Element,
    role: ImageRole,
    caption: Option<String>,
    state: &mut State,
) {
    let alt = el
        .attr("alt")
        .map(normalize_inline)
        .filter(|s| !s.is_empty());
    let display_width_px = infer_display_width_px(node);
    if caption.is_none()
        && !has_meaningful_alt(alt.as_deref())
        && display_width_px.is_some_and(|w| w <= TINY_DECORATIVE_MAX_PX)
    {
        // Tiny decorative corner accents / bullet specks (e.g. 8px-24px wrappers around
        // high-resolution transparent PNGs) would otherwise blow up to full reader width.
        return;
    }
    let (mut chosen, mut saw_oversize, mut saw_svg) = (None, false, false);
    for attr in ["data-src", "data-original", "data-actualsrc", "src"] {
        match check_url(el.attr(attr)) {
            UrlVal::Valid(u) if is_svg_image_url(&u) => saw_svg = true,
            UrlVal::Valid(u) => {
                chosen = Some((u, attr));
                break;
            }
            UrlVal::Oversize => saw_oversize = true,
            UrlVal::Missing | UrlVal::Placeholder => {}
        }
    }
    let mut alternates = Vec::new();
    for u in parse_srcset(el.attr("data-srcset").or_else(|| el.attr("srcset"))) {
        if is_svg_image_url(&u) {
            saw_svg = true;
            continue;
        }
        if chosen.is_none() {
            chosen = Some((u, "srcset"));
        } else if chosen.as_ref().is_some_and(|(c, _)| c != &u)
            && !alternates.contains(&u)
            && alternates.len() < MAX_ALTERNATES
        {
            alternates.push(u);
        }
    }
    if chosen.is_none() && saw_svg {
        // Decorative SVG icons/dividers are intentionally skipped so they neither trigger
        // infinite image-refill retries nor render broken offline placeholders.
        return;
    }
    let (url, src) = match chosen {
        Some((u, s)) => (Some(u), Some(s)),
        None => (None, None),
    };
    let slot = emit_figure_image(url.clone(), src, role, alt, caption, alternates, state);
    if slot.is_some() {
        if let Some(w) = display_width_px.filter(|&w| w <= PRESERVED_DISPLAY_WIDTH_MAX_PX) {
            if let Some(img) = state.images.last_mut() {
                img.display_width_px = Some(w);
            }
        }
    }
    if url.is_none() {
        if let Some(slot) = slot {
            let (gk, msg) = if saw_oversize {
                (GapKind::OversizeUrl, "image URL exceeds MAX_URL_BYTES")
            } else {
                (
                    GapKind::MissingImageUrl,
                    "image slot has no usable URL (placeholder or missing)",
                )
            };
            state.push_gap(gk, msg, Some(slot));
        }
    }
}

pub(super) fn emit_figure_image(
    url: Option<String>,
    source: Option<&str>,
    role: ImageRole,
    alt: Option<String>,
    caption: Option<String>,
    alternates: Vec<String>,
    state: &mut State,
) -> Option<String> {
    let slot = state.push_image(Illustration {
        slot: String::new(),
        url,
        role,
        source: source.map(Into::into),
        alt: alt.clone(),
        caption: caption.clone(),
        node_id: None,
        alternates,
        display_width_px: None,
    })?;
    let mut n = simple_node(NodeKind::Figure, caption.or(alt).unwrap_or_default());
    n.slot = Some(slot.clone());
    let nid = state.push_node(n);
    if let Some(img) = state.images.last_mut() {
        img.node_id = nid;
    }
    Some(slot)
}

fn parse_srcset(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw else { return Vec::new() };
    let mut out = Vec::new();
    for part in raw.split(',') {
        if let Some(candidate) = part.split_ascii_whitespace().next() {
            if let UrlVal::Valid(u) = check_url(Some(candidate)) {
                out.push(u);
                if out.len() > MAX_ALTERNATES {
                    break;
                }
            }
        }
    }
    out
}

fn extract_bg_or_attr_image(el: &Element) -> Option<(String, &'static str)> {
    for attr in ["data-src", "data-original", "data-url"] {
        if let UrlVal::Valid(u) = check_url(el.attr(attr)) {
            return Some((u, attr));
        }
    }
    extract_css_bg_url(el).map(|u| (u, "style"))
}

fn extract_css_bg_url(el: &Element) -> Option<String> {
    let style = cap_inline_style(el.attr("style")?);
    let bg_idx = find_ignore_ascii_case(style, "background")?;
    let rel_url = find_ignore_ascii_case(&style[bg_idx..], "url(")?;
    let rest = &style[bg_idx + rel_url + 4..];
    let inner = rest[..rest.find(')')?]
        .trim()
        .trim_matches(|c| c == '"' || c == '\'');
    match check_url(Some(inner)) {
        UrlVal::Valid(u) if !is_svg_image_url(&u) => Some(u),
        _ => None,
    }
}

pub(super) fn simple_node(kind: NodeKind, text: String) -> ContentNode {
    ContentNode {
        id: String::new(),
        kind,
        text,
        level: None,
        depth: None,
        rows: Vec::new(),
        links: Vec::new(),
        slot: None,
    }
}

fn blank_img(role: ImageRole) -> Illustration {
    Illustration {
        slot: String::new(),
        url: None,
        role,
        source: None,
        alt: None,
        caption: None,
        node_id: None,
        alternates: Vec::new(),
        display_width_px: None,
    }
}

fn is_inline_tag(tag: &str) -> bool {
    matches!(
        tag,
        "span"
            | "a"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "s"
            | "del"
            | "ins"
            | "code"
            | "sub"
            | "sup"
            | "mark"
            | "small"
            | "font"
            | "label"
            | "abbr"
            | "time"
    )
}

fn has_descendant_img(node: TreeNode<'_>) -> bool {
    let (mut stack, mut steps) = (vec![node], 0usize);
    while let Some(cur) = stack.pop() {
        steps += 1;
        if steps > 64 {
            return false;
        }
        for c in cur.children() {
            if as_el(c).is_some_and(|e| e.name() == "img") {
                return true;
            }
            stack.push(c);
        }
    }
    false
}
