//! Offline WeChat push XML parser (PA06–PA07).
//!
//! Parses one observed push payload into bounded, filtered,
//! evidence-located candidates without network access, external entities, or
//! platform coverage claims.
mod reconcile;
mod url;
mod xml;

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum raw push XML size accepted (1 MiB).
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
/// Maximum XML element nesting depth accepted.
pub const MAX_DEPTH: usize = 64;
/// Maximum XML events processed per push.
pub const MAX_EVENTS: usize = 32_768;
/// Maximum `<item>` elements accepted per push.
pub const MAX_ITEMS: usize = 512;
/// Maximum cumulative decoded text bytes retained per push (1 MiB).
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Maximum single URL length accepted (8 KiB).
pub const MAX_URL_BYTES: usize = 8 * 1024;

pub(crate) const MAX_CATEGORIES: usize = 64;
pub(crate) const MAX_TAG_BYTES: usize = 128;
pub(crate) const MAX_PATH_BYTES: usize = 512;
pub(crate) const MAX_ATTRS_PER_ELEMENT: usize = 64;
pub(crate) const MAX_ALTERNATE_URLS: usize = 8;
pub(crate) const MAX_GAPS: usize = 128;
pub(crate) const MAX_UNKNOWN_NODES: usize = 64;
pub(crate) const MAX_REDACTIONS: usize = 128;

/// Explicit non-claim scope statement attached to every parsed push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeNotice {
    pub candidates_only: bool,
    pub certifies_platform_coverage: bool,
    pub denominator: String,
}

impl Default for ScopeNotice {
    fn default() -> Self {
        Self {
            candidates_only: true,
            certifies_platform_coverage: false,
            denominator: "single_observed_push_xml".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMode {
    /// Filters selected URL parameters and personal handles. Output is still private.
    Standard,
    /// Additional masking of text and links. Host names and structural metadata are still private.
    Strict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushShape {
    OuterOnly,
    NestedOnly,
    OuterAndNested,
    NonArticleAppmsg,
    NoAppmsg,
}

/// Publisher metadata hints; display names are never canonical identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublisherHint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub evidence_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadOutcome {
    None,
    OuterOnly,
    DuplicateHead,
    DistinctHead,
    Wrapper,
    ServiceOrNonArticle,
    Unresolved,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadReconciliation {
    pub outcome: HeadOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outer_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_item_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Per-`<category>` count check in the exact scope that declared `count`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategorySummary {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_count: Option<usize>,
    pub observed_items: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count_matches: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocatedValue {
    pub path: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateOrigin {
    OuterAppmsg,
    NestedItem,
    OuterAndNestedItem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    /// URL-bearing article candidate (still unverified and unfetched).
    Article,
    /// Article position missing a usable HTTP(S) URL.
    MissingUrl,
    /// Unresolved head, wrapper, URL, or parameter conflict.
    Ambiguous,
    /// Service account template notice (not an article candidate).
    ServiceNotice,
    /// Other non-article appmsg payload (e.g. mini-program, file, payment).
    NonArticle,
}

impl CandidateStatus {
    pub(crate) fn is_non_article(self) -> bool {
        matches!(self, Self::ServiceNotice | Self::NonArticle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub order: usize,
    pub origin: CandidateOrigin,
    pub status: CandidateStatus,
    pub evidence_paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_position: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<LocatedValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternate_urls: Vec<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pub_time: Option<LocatedValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_show_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeats_position_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Explicit counts for one parsed push; never certifies external coverage.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_category_positions: Option<usize>,
    pub observed_nested_items: usize,
    pub total_candidates: usize,
    pub article_candidates: usize,
    pub url_bearing_candidates: usize,
    pub missing_url_candidates: usize,
    pub ambiguous_candidates: usize,
    pub non_article_entries: usize,
    pub repeated_positions: usize,
    pub gaps: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapKind {
    NoAppmsg,
    MissingUrl,
    InvalidUrl,
    UnsupportedUrlScheme,
    CountMismatch,
    InvalidDeclaredCount,
    AmbiguousHead,
    UnsupportedNode,
    DuplicateField,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gap {
    pub kind: GapKind,
    pub path: String,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactionKind {
    UrlUserinfo,
    UrlCredentialParam,
    RecipientIdentifier,
    PersonalSenderIdentifier,
    ContentRedacted,
}

/// Audit record of redactions performed; never stores secret values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionRecord {
    pub path: String,
    pub kind: RedactionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
}

/// Structured offline parse result for one observed WeChat push XML payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Push {
    pub scope: ScopeNotice,
    pub redaction: RedactionMode,
    pub root_tag: String,
    pub shape: PushShape,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appmsg_type: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<PublisherHint>,
    pub head: HeadReconciliation,
    pub categories: Vec<CategorySummary>,
    pub candidates: Vec<Candidate>,
    pub counts: Counts,
    pub gaps: Vec<Gap>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_nodes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redactions: Vec<RedactionRecord>,
}

impl Push {
    /// Return a copy at the requested redaction level (`Standard` or `Strict`).
    pub fn redacted(&self, mode: RedactionMode) -> Self {
        if mode == RedactionMode::Standard || self.redaction == RedactionMode::Strict {
            return self.clone();
        }
        let mut out = self.clone();
        out.redaction = RedactionMode::Strict;
        if let Some(p) = &mut out.publisher {
            p.username = p.username.as_ref().map(|_| "[REDACTED]".into());
            p.display_name = p.display_name.as_ref().map(|_| "[REDACTED]".into());
        }
        for c in &mut out.categories {
            c.name = c.name.as_ref().map(|_| "[REDACTED]".into());
            c.category_type = None;
        }
        for cand in &mut out.candidates {
            cand.pub_time = None;
            cand.item_show_type = None;
            if let Some(u) = &mut cand.url {
                u.value = redact_url_strict(&u.value);
            }
            for u in &mut cand.alternate_urls {
                u.value = redact_url_strict(&u.value);
            }
            if let Some(c) = &mut cand.cover {
                c.value = redact_url_strict(&c.value);
            }
            for lv in [&mut cand.title, &mut cand.summary, &mut cand.author]
                .into_iter()
                .flatten()
            {
                lv.value = "[REDACTED]".into();
            }
        }
        url::push_redaction(
            &mut out.redactions,
            &out.root_tag,
            RedactionKind::ContentRedacted,
            None,
        );
        out
    }
}

fn redact_url_strict(raw: &str) -> String {
    let digest = hex::encode(Sha256::digest(raw.as_bytes()));
    let short = &digest[..12];
    match ::url::Url::parse(raw) {
        Ok(u) => format!(
            "{}://{}/[redacted:sha256:{}]",
            u.scheme(),
            u.host_str().unwrap_or("unknown"),
            short
        ),
        Err(_) => format!("[redacted:sha256:{short}]"),
    }
}

/// Parse one offline push XML payload into structured, filtered candidates.
pub fn parse(raw: &[u8]) -> Result<Push> {
    xml::validate_raw_bytes(raw)?;
    let text = std::str::from_utf8(raw).context("push XML is not valid UTF-8")?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    ensure!(!text.trim().is_empty(), "empty push XML");
    let doc = xml::parse_xml(text)?;
    Ok(reconcile::reconcile(doc))
}
