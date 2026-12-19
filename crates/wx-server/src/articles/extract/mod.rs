//! Bounded offline static HTML extractor for owner-supplied WeChat articles (PA08–PA10).
//!
//! Parses UTF-8 HTML5 locally without network calls, JavaScript execution, or URL rewriting.
//! Output remains private owner data; completeness is reported conservatively.

use anyhow::{ensure, Context, Result};
use scraper::{node::Element, Html, Node};
use serde::{Deserialize, Serialize};
mod body;
mod cgi_data;
mod preflight;
pub(crate) use body::is_svg_image_url;
use body::{
    contains_ignore_ascii_case, extract_gallery, flush_run, inventory_body, walk_body,
};
use preflight::preflight_check;

pub const PARSER_VERSION: &str = "wechat_static_html_v4";
pub const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DOM_NODES: usize = 32_768;
pub const MAX_DOM_DEPTH: usize = 128;
pub const MAX_OUTPUT_NODES: usize = 4_096;
pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_IMAGES: usize = 512;
pub const MAX_URL_BYTES: usize = 4 * 1024;
pub const MAX_GAPS: usize = 128;

const MAX_PREPARSE_TAGS: usize = 65_536;
const MAX_PREPARSE_NESTING: usize = 1_024;
const MAX_ALTERNATES: usize = 8;
const SHORT_TEXT_MAX_CHARS: usize = 140;
const BR_SENTINEL: char = '\x0B';

type TreeNode<'a> = ego_tree::NodeRef<'a, Node>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    pub parser_version: String,
    pub kind: DocumentKind,
    pub completeness: Completeness,
    pub inventory_complete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byline: Option<Byline>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) challenge_evidence: Option<ChallengeEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    pub hints: Hints,
    pub nodes: Vec<ContentNode>,
    pub images: Vec<Illustration>,
    pub gaps: Vec<Gap>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentKind {
    RichText,
    ShortText,
    Gallery,
    PaywallPreview,
    Notice,
    Challenge,
    UnsupportedTemplate,
    Unrelated,
}

/// Strong signals, safe to report without including response text or URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ChallengeEvidence {
    VerificationForm,
    VerificationImage,
    VerificationPrompt,
    NoticePrompt,
    VerificationScript,
}

impl ChallengeEvidence {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::VerificationForm => "verification_form",
            Self::VerificationImage => "verification_image",
            Self::VerificationPrompt => "verification_prompt",
            Self::NoticePrompt => "notice_prompt",
            Self::VerificationScript => "verification_script",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Extracted,
    Partial,
    PreviewOnly,
    Truncated,
    NoticeOnly,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Byline {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Hints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub og_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_original_url: Option<String>,
    pub truncated_by_caps: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Heading,
    Paragraph,
    Quote,
    ListItem,
    Table,
    Code,
    Figure,
    Media,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentNode {
    pub id: String,
    pub kind: NodeKind,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageRole {
    Inline,
    Gallery,
    Background,
    Poster,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Illustration {
    pub slot: String,
    pub url: Option<String>,
    pub role: ImageRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_width_px: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    MissingBody,
    UnsupportedTemplate,
    PaywallPreview,
    NoticePage,
    ChallengePage,
    MissingImageUrl,
    OversizeUrl,
    UnsupportedMedia,
    DomNodeLimit,
    DepthLimit,
    OutputNodeLimit,
    TextLimit,
    ImageLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub kind: GapKind,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
}

impl Document {
    /// Join all non-empty extracted node texts with newlines for full-text search indexing.
    pub fn plain_text(&self) -> String {
        let mut parts = Vec::new();
        for node in &self.nodes {
            let t = node.text.trim();
            if !t.is_empty() {
                parts.push(t);
            }
        }
        parts.join("\n")
    }
}

pub fn extract(raw: &[u8]) -> Result<Document> {
    ensure!(
        raw.len() <= MAX_INPUT_BYTES,
        "input HTML exceeds MAX_INPUT_BYTES ({} > {})",
        raw.len(),
        MAX_INPUT_BYTES
    );
    let html_str = std::str::from_utf8(raw).context("input HTML must be valid UTF-8")?;
    preflight_check(html_str.as_bytes())?;

    let parsed = Html::parse_document(html_str);
    let mut state = State::default();
    let mut scan = scan_document(parsed.tree.root(), &mut state);

    if scan.challenge_evidence.is_none()
        && scan.notice_text.is_none()
        && scan.body.is_none()
    {
        if cgi_data::detect_verify_script(html_str) {
            scan.challenge_evidence = Some(ChallengeEvidence::VerificationScript);
        } else if cgi_data::detect_private_shell(html_str) {
            scan.wechat_shell = true;
            scan.private_shell = true;
        }
    }

    let blocked_by_notice = scan.challenge_evidence.is_some() || scan.notice_text.is_some();
    let mut cgi_gallery = false;
    if !blocked_by_notice {
        if let Some((body_node, body_source, is_gallery)) = scan.body {
            state.hints.body_source = Some(body_source.into());
            // Specialized extractors for code, tables and captions may consume a
            // subtree without walking it as prose. Check its resource inventory
            // independently so that an embedded asset cannot silently disappear.
            let resources = inventory_body(body_node);

            if is_gallery {
                extract_gallery(body_node, scan.gallery_caption.clone(), &mut state);
            } else {
                let mut run = InlineRun::default();
                walk_body(body_node, 0, 0, 0, &mut run, &mut state);
                flush_run(&mut run, 0, &mut state);
            }
            let unresolved = resources.embedded
                || resources.images > state.images.len()
                || resources.limit
                || resources.backgrounds
                    > state
                        .images
                        .iter()
                        .filter(|img| img.source.as_deref() == Some("style"))
                        .count();
            if unresolved && !state.has_unsupported_media {
                state.has_unsupported_media = true;
                state.push_gap(
                    GapKind::UnsupportedMedia,
                    "embedded content or incomplete resource enumeration",
                    None,
                );
            }
        }
        // Client-rendered WeChat templates (`item_show_type` 8 and 10) ship an empty
        // `.share_media_swiper_content` shell (or no body container at all) and populate
        // content from `window.cgiDataNew`.
        if state.nodes.is_empty() && state.images.is_empty() && scan.wechat_shell {
            let had_unsupported = state.has_unsupported_media;
            let gap_len = state.gaps.len();
            if let Some(is_gallery) = cgi_data::extract_cgi_data_new(html_str, &mut scan, &mut state)
            {
                cgi_gallery = is_gallery;
                if had_unsupported {
                    state.has_unsupported_media = false;
                    state.gaps.drain(..gap_len);
                }
            }
        }
    }

    let title = scan
        .dom_title
        .clone()
        .or_else(|| state.hints.og_title.clone())
        .or_else(|| state.hints.page_title.clone());
    let byline = (!scan.byline.is_empty()).then(|| scan.byline.clone());

    let (kind, completeness, notice) = classify(&scan, cgi_gallery, &mut state);
    let failure_reason = match kind {
        DocumentKind::Challenge => Some(
            if scan.challenge_evidence == Some(ChallengeEvidence::VerificationScript) {
                "verify_script"
            } else {
                "verify_challenge"
            }
            .into(),
        ),
        DocumentKind::PaywallPreview => Some("paywall_preview".into()),
        DocumentKind::UnsupportedTemplate => Some(
            if scan.private_shell {
                "private_article"
            } else if scan.media_template {
                "video_template"
            } else {
                "unsupported_template"
            }
            .into(),
        ),
        DocumentKind::Unrelated => Some("unrelated_page".into()),
        _ => None,
    };
    let inventory_complete = !state.truncated
        && !state.has_unsupported_media
        && completeness != Completeness::Unsupported;
    Ok(Document {
        parser_version: PARSER_VERSION.into(),
        kind,
        completeness,
        inventory_complete,
        title,
        byline,
        notice,
        challenge_evidence: scan.challenge_evidence,
        failure_reason,
        hints: state.hints,
        nodes: state.nodes,
        images: state.images,
        gaps: state.gaps,
    })
}

impl Byline {
    fn is_empty(&self) -> bool {
        self.author.is_none() && self.publisher.is_none() && self.published_at.is_none()
    }
}

#[derive(Default)]
struct InlineRun {
    text: String,
    links: Vec<String>,
}

#[derive(Default)]
struct State {
    hints: Hints,
    nodes: Vec<ContentNode>,
    images: Vec<Illustration>,
    gaps: Vec<Gap>,
    scan_visited_dom: usize,
    body_visited_dom: usize,
    text_bytes: usize,
    truncated: bool,
    has_missing_image: bool,
    has_unsupported_media: bool,
}

impl State {
    fn step_scan_dom(&mut self) -> bool {
        if self.scan_visited_dom >= MAX_DOM_NODES {
            self.mark_cap(GapKind::DomNodeLimit, "DOM node cap reached");
            return false;
        }
        self.scan_visited_dom += 1;
        true
    }

    fn step_body_dom(&mut self) -> bool {
        if self.body_visited_dom >= MAX_DOM_NODES {
            self.mark_cap(GapKind::DomNodeLimit, "DOM node cap reached");
            return false;
        }
        self.body_visited_dom += 1;
        true
    }

    fn check_depth(&mut self, depth: usize) -> bool {
        if depth > MAX_DOM_DEPTH {
            self.mark_cap(GapKind::DepthLimit, "DOM nesting depth cap reached");
            return false;
        }
        true
    }

    fn mark_cap(&mut self, kind: GapKind, detail: &str) {
        self.truncated = true;
        self.hints.truncated_by_caps = true;
        if !self.gaps.iter().any(|g| g.kind == kind) {
            self.push_gap(kind, detail, None);
        }
    }

    fn push_gap(&mut self, kind: GapKind, detail: impl Into<String>, slot: Option<String>) {
        if self.gaps.len() < MAX_GAPS {
            self.gaps.push(Gap {
                kind,
                detail: detail.into(),
                slot,
            });
        }
    }

    fn push_node(&mut self, mut node: ContentNode) -> Option<String> {
        if self.nodes.len() >= MAX_OUTPUT_NODES {
            self.mark_cap(GapKind::OutputNodeLimit, "output node cap reached");
            return None;
        }
        if self.text_bytes.saturating_add(node.text.len()) > MAX_TEXT_BYTES {
            self.mark_cap(GapKind::TextLimit, "extracted text byte cap reached");
            return None;
        }
        let id = format!("n{}", self.nodes.len());
        self.text_bytes += node.text.len();
        node.id = id.clone();
        self.nodes.push(node);
        Some(id)
    }

    fn push_image(&mut self, mut img: Illustration) -> Option<String> {
        if self.images.len() >= MAX_IMAGES {
            self.mark_cap(GapKind::ImageLimit, "image slot cap reached");
            return None;
        }
        let prefix = match img.role {
            ImageRole::Gallery => "gallery",
            ImageRole::Background => "bg",
            ImageRole::Poster => "poster",
            ImageRole::Inline => "img",
        };
        let slot = format!("{prefix}:{}", self.images.len());
        img.slot = slot.clone();
        if img.url.is_none() {
            self.has_missing_image = true;
        }
        self.images.push(img);
        Some(slot)
    }
}

struct Scan<'a> {
    dom_title: Option<String>,
    byline: Byline,
    body: Option<(TreeNode<'a>, &'static str, bool)>,
    gallery_caption: Option<String>,
    paywall_detected: bool,
    challenge_evidence: Option<ChallengeEvidence>,
    notice_text: Option<String>,
    wechat_shell: bool,
    media_template: bool,
    private_shell: bool,
}

fn scan_document<'a>(root: TreeNode<'a>, state: &mut State) -> Scan<'a> {
    let mut scan = Scan {
        dom_title: None,
        byline: Byline::default(),
        body: None,
        gallery_caption: None,
        paywall_detected: false,
        challenge_evidence: None,
        notice_text: None,
        wechat_shell: false,
        media_template: false,
        private_shell: false,
    };

    let mut stack = vec![(root, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if !state.step_scan_dom() {
            break;
        }
        if !state.check_depth(depth) {
            continue;
        }
        if let Some(el) = as_el(node) {
            let tag = el.name();
            if is_ignored_tag(tag) {
                continue;
            }
            let id = el.id().unwrap_or("");
            let classes = scan_classes(el);
            match tag {
                "title" if state.hints.page_title.is_none() => {
                    state.hints.page_title = collect_plain_text(node, 1024);
                }
                "meta" => inspect_meta(el, &mut scan, state),
                "link"
                    if el
                        .attr("rel")
                        .is_some_and(|r| r.eq_ignore_ascii_case("canonical")) =>
                {
                    if let UrlVal::Valid(u) = check_url(el.attr("href")) {
                        state.hints.canonical_url = Some(u);
                    }
                }
                _ => {}
            }

            if id == "js_article" || classes.wechat_shell {
                scan.wechat_shell = true;
            }
            if id == "activity-name" || classes.title {
                scan.wechat_shell = true;
                if scan.dom_title.is_none() {
                    scan.dom_title = collect_plain_text(node, 1024);
                }
            }
            if (id == "js_author_name" || (classes.meta_text && id != "publish_time"))
                && scan.byline.author.is_none()
            {
                scan.byline.author = collect_plain_text(node, 256);
            }
            if (id == "js_name" || classes.meta_nickname) && scan.byline.publisher.is_none() {
                scan.byline.publisher = collect_plain_text(node, 256);
            }
            if id == "publish_time" && scan.byline.published_at.is_none() {
                scan.byline.published_at = collect_plain_text(node, 128);
            }
            if id == "js_view_source" && state.hints.read_original_url.is_none() {
                if let UrlVal::Valid(u) = check_url(el.attr("href")) {
                    state.hints.read_original_url = Some(u);
                }
            }
            if is_paywall_el(el, id, classes.paywall) {
                scan.paywall_detected = true;
            }
            if scan.challenge_evidence.is_none() {
                scan.challenge_evidence = challenge_evidence(node, el, id, classes.challenge);
            }
            if is_notice_el(id, classes.notice) && scan.notice_text.is_none() {
                let txt = collect_plain_text(node, 2048);
                if txt.as_deref().is_some_and(looks_like_challenge_notice) {
                    scan.challenge_evidence
                        .get_or_insert(ChallengeEvidence::NoticePrompt);
                }
                scan.notice_text = txt;
            }
            if matches!(
                id,
                "js_mp_video_container" | "js_video_page_title" | "js_audio_page"
            ) || classes.media_template
            {
                scan.wechat_shell = true;
                scan.media_template = true;
            }
            if (matches!(id, "js_text_desc" | "js_image_desc") || classes.gallery_caption)
                && scan.gallery_caption.is_none()
            {
                scan.gallery_caption = collect_plain_text(node, 8192);
            }

            if id == "js_content" {
                if scan
                    .body
                    .is_some_and(|(_, selector, _)| selector == "#js_content")
                {
                    state.has_unsupported_media = true;
                    state.push_gap(
                        GapKind::UnsupportedTemplate,
                        "conflicting article body containers",
                        None,
                    );
                }
                scan.wechat_shell = true;
                scan.body = Some((node, "#js_content", false));
            } else if scan.body.is_none() && classes.rich_media_content {
                scan.wechat_shell = true;
                scan.body = Some((node, ".rich_media_content", false));
            } else if scan.body.is_none()
                && (matches!(id, "js_image_content" | "js_share_content") || classes.gallery_body)
            {
                scan.wechat_shell = true;
                let src = if id == "js_image_content" {
                    "#js_image_content"
                } else {
                    ".wx_img_swiper"
                };
                scan.body = Some((node, src, true));
            }
        }
        push_children_rev(&mut stack, node, depth + 1);
    }
    scan
}

fn inspect_meta(el: &Element, scan: &mut Scan<'_>, state: &mut State) {
    let Some(content) = el
        .attr("content")
        .map(normalize_inline)
        .filter(|s| !s.is_empty())
    else {
        return;
    };
    match el
        .attr("property")
        .or_else(|| el.attr("name"))
        .unwrap_or("")
    {
        "og:title" | "twitter:title" if state.hints.og_title.is_none() => {
            state.hints.og_title = Some(content)
        }
        "og:url" if state.hints.og_url.is_none() => {
            if content.contains("mp.weixin.qq.com") {
                scan.wechat_shell = true;
            }
            if let UrlVal::Valid(u) = check_url(Some(&content)) {
                state.hints.og_url = Some(u);
            }
        }
        "og:description" | "description" if state.hints.og_description.is_none() => {
            state.hints.og_description = Some(content);
        }
        "author" if scan.byline.author.is_none() => scan.byline.author = Some(content),
        _ => {}
    }
}

fn classify(
    scan: &Scan<'_>,
    cgi_gallery: bool,
    state: &mut State,
) -> (DocumentKind, Completeness, Option<String>) {
    // Structural challenge/notice markers always take precedence over apparent body text.
    if scan.challenge_evidence.is_some() {
        state.push_gap(
            GapKind::ChallengePage,
            "access verification or challenge page",
            None,
        );
        return (
            DocumentKind::Challenge,
            Completeness::NoticeOnly,
            scan.notice_text.clone(),
        );
    }
    if let Some(ref notice) = scan.notice_text {
        state.push_gap(
            GapKind::NoticePage,
            "unavailable or deletion notice page",
            None,
        );
        return (
            DocumentKind::Notice,
            Completeness::NoticeOnly,
            Some(notice.clone()),
        );
    }

    let has_content = !state.nodes.is_empty() || !state.images.is_empty();
    let is_gallery_region = cgi_gallery || scan.body.is_some_and(|(_, _, g)| g);

    if has_content {
        if scan.paywall_detected {
            state.push_gap(
                GapKind::PaywallPreview,
                "paywall or preview gate detected; extracted nodes are preview only",
                None,
            );
            return (
                DocumentKind::PaywallPreview,
                Completeness::PreviewOnly,
                None,
            );
        }
        let text_chars: usize = state
            .nodes
            .iter()
            .filter(|n| {
                !matches!(
                    n.kind,
                    NodeKind::Figure | NodeKind::Media | NodeKind::Unknown
                )
            })
            .map(|n| n.text.chars().count())
            .sum();
        let has_complex = state.nodes.iter().any(|n| {
            matches!(
                n.kind,
                NodeKind::Heading | NodeKind::Table | NodeKind::Code | NodeKind::Quote
            )
        });
        let kind = if is_gallery_region || (text_chars == 0 && !state.images.is_empty()) {
            DocumentKind::Gallery
        } else if text_chars > 0
            && text_chars <= SHORT_TEXT_MAX_CHARS
            && !has_complex
            && state.images.is_empty()
        {
            DocumentKind::ShortText
        } else {
            DocumentKind::RichText
        };
        let completeness = if state.truncated {
            Completeness::Truncated
        } else if state.has_missing_image || state.has_unsupported_media {
            Completeness::Partial
        } else {
            Completeness::Extracted
        };
        return (kind, completeness, None);
    }

    if scan.paywall_detected {
        state.push_gap(
            GapKind::PaywallPreview,
            "paywall gate without body text",
            None,
        );
        return (
            DocumentKind::PaywallPreview,
            Completeness::PreviewOnly,
            None,
        );
    }
    if scan.media_template || scan.wechat_shell {
        state.push_gap(
            GapKind::UnsupportedTemplate,
            "recognized WeChat shell without supported static body",
            None,
        );
        return (
            DocumentKind::UnsupportedTemplate,
            Completeness::Unsupported,
            None,
        );
    }
    state.push_gap(
        GapKind::MissingBody,
        "no recognized WeChat article body container",
        None,
    );
    (DocumentKind::Unrelated, Completeness::Unsupported, None)
}

enum UrlVal {
    Valid(String),
    Placeholder,
    Oversize,
    Missing,
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    debug_assert!(prefix.is_ascii());
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb)
}

fn check_url(raw: Option<&str>) -> UrlVal {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return UrlVal::Missing;
    };
    if starts_with_ignore_ascii_case(s, "data:")
        || starts_with_ignore_ascii_case(s, "javascript:")
        || starts_with_ignore_ascii_case(s, "vbscript:")
        || starts_with_ignore_ascii_case(s, "about:")
        || starts_with_ignore_ascii_case(s, "blob:")
    {
        return UrlVal::Placeholder;
    }
    if s.len() > MAX_URL_BYTES {
        return UrlVal::Oversize;
    }
    UrlVal::Valid(s.to_string())
}

fn push_children_rev<'a>(stack: &mut Vec<(TreeNode<'a>, usize)>, node: TreeNode<'a>, depth: usize) {
    let start = stack.len();
    for child in node.children() {
        stack.push((child, depth));
    }
    stack[start..].reverse();
}

fn as_el(node: TreeNode<'_>) -> Option<&Element> {
    match node.value() {
        Node::Element(el) => Some(el),
        _ => None,
    }
}

fn has_class(el: &Element, names: &[&str]) -> bool {
    el.classes().any(|c| names.contains(&c))
}

#[derive(Default)]
struct ClassFlags {
    wechat_shell: bool,
    title: bool,
    meta_text: bool,
    meta_nickname: bool,
    paywall: bool,
    challenge: bool,
    notice: bool,
    media_template: bool,
    gallery_caption: bool,
    rich_media_content: bool,
    gallery_body: bool,
}

fn scan_classes(el: &Element) -> ClassFlags {
    let mut flags = ClassFlags::default();
    for cls in el.classes() {
        match cls {
            "rich_media_area_primary" | "rich_media_wrp" | "rich_media" => {
                flags.wechat_shell = true;
            }
            "rich_media_title" => flags.title = true,
            "rich_media_meta_text" => flags.meta_text = true,
            "rich_media_meta_nickname" => flags.meta_nickname = true,
            "pay_area"
            | "paid_content_preview"
            | "pay_preview"
            | "js_pay_preview_filter"
            | "js_pay_btn"
            | "read_more_pay"
            | "pay_content_preview"
            | "unpaid_area"
            | "article_pay_area" => flags.paywall = true,
            "verify_box" | "weui-captcha" | "anti_spam" | "verify_page" => {
                flags.challenge = true;
            }
            "weui-msg" | "global_error_msg" | "tips_wrp" | "msg_content" => {
                flags.notice = true;
            }
            "mp_video_box" | "share_audio_context" | "video_page_info" => {
                flags.media_template = true;
            }
            "share_notice" | "image_desc" => flags.gallery_caption = true,
            "rich_media_content" => flags.rich_media_content = true,
            "image_content" | "wx_img_swiper" | "share_media_swiper_content" => {
                flags.gallery_body = true;
            }
            _ => {}
        }
    }
    flags
}

fn is_ignored_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style" | "noscript" | "template" | "svg")
}

fn is_paywall_el(el: &Element, id: &str, class_match: bool) -> bool {
    class_match
        || el.name().eq_ignore_ascii_case("mp-pay-preview-filter")
        || matches!(
            id,
            "js_pay_area"
                | "js_paywall"
                | "js_unpaid_area"
                | "js_preview_area"
                | "js_pay_btn"
                | "js_paid_preview"
        )
        || el.attr("data-is-pay") == Some("1")
        || el.attr("data-preview") == Some("1")
        || el.attr("data-paywall") == Some("1")
}

fn challenge_evidence(
    node: TreeNode<'_>,
    el: &Element,
    id: &str,
    class_match: bool,
) -> Option<ChallengeEvidence> {
    if el.name() == "form" && el.attr("action").is_some_and(is_verification_action) {
        return Some(ChallengeEvidence::VerificationForm);
    }
    let container = class_match
        || matches!(
            id,
            "js_verify" | "seccodeImage" | "js_anti_spam" | "verify_box" | "js_captcha"
        );
    if !container {
        return None;
    }
    if id == "seccodeImage"
        && el.name() == "img"
        && matches!(check_url(el.attr("src")), UrlVal::Valid(_))
    {
        return Some(ChallengeEvidence::VerificationImage);
    }
    // Container IDs and classes alone are not evidence: client-rendered pages ship
    // empty verification templates next to valid article content.
    collect_plain_text(node, 2048)
        .as_deref()
        .is_some_and(looks_like_challenge_notice)
        .then_some(ChallengeEvidence::VerificationPrompt)
}

fn is_verification_action(action: &str) -> bool {
    let path = action.split(['?', '#']).next().unwrap_or_default().trim();
    path.split('/').any(|part| {
        ["verify", "captcha", "antispam", "wappoc_appmsgcaptcha"]
            .iter()
            .any(|marker| part.eq_ignore_ascii_case(marker))
    })
}

fn is_notice_el(id: &str, class_match: bool) -> bool {
    class_match
        || matches!(
            id,
            "js_msg_content" | "js_deleted_content" | "page_error" | "js_error_msg"
        )
}

fn looks_like_challenge_notice(text: &str) -> bool {
    text.contains("环境异常")
        || text.contains("安全验证")
        || text.contains("完成验证")
        || text.contains("访问过于频繁")
        || contains_ignore_ascii_case(text, "wappoc_appmsgcaptcha")
        || contains_ignore_ascii_case(text, "captcha")
        || contains_ignore_ascii_case(text, "verification")
}

fn collect_plain_text(root: TreeNode<'_>, max_bytes: usize) -> Option<String> {
    let (mut raw, mut stack, mut steps) = (String::new(), vec![(root, 0usize)], 0usize);
    while let Some((cur, d)) = stack.pop() {
        steps += 1;
        if steps > 1024 || raw.len() >= max_bytes || d > MAX_DOM_DEPTH {
            break;
        }
        match cur.value() {
            Node::Text(t) => raw.push_str(t),
            Node::Element(el) if is_ignored_tag(el.name()) => continue,
            Node::Element(el) if el.name() == "br" => raw.push(BR_SENTINEL),
            Node::Element(_) => push_children_rev(&mut stack, cur, d + 1),
            _ => {}
        }
    }
    let norm = normalize_inline(&raw);
    (!norm.is_empty()).then_some(norm)
}

/// Collapses ASCII whitespace while preserving `<br>` line breaks and all non-ASCII Unicode verbatim.
fn normalize_inline(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(4096));
    let (mut pending_space, mut line_start) = (false, true);
    for ch in input.chars() {
        match ch {
            BR_SENTINEL => {
                while out.ends_with(' ') {
                    out.pop();
                }
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                pending_space = false;
                line_start = true;
            }
            ' ' | '\t' | '\r' | '\n' | '\x0C' => {
                if !line_start {
                    pending_space = true;
                }
            }
            _ => {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(ch);
                line_start = false;
            }
        }
    }
    while out.ends_with([' ', '\n']) {
        out.pop();
    }
    out
}
