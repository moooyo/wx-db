//! Safe, 100%-offline HTML renderer for archived articles (zero external requests).
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    io::{Read as _, Write as _},
    path::PathBuf,
};

use anyhow::{anyhow, Result};
use rusqlite::OptionalExtension;
use serde::Serialize;

use crate::{
    articles::{
        extract::{self, NodeKind},
        mhtml,
    },
    db::{ArchiveDb, ArchivePaths},
    objects,
};

const ARTICLE_DOC_DERIVATIVE_SUFFIX: &str = "article-doc.v1.zst";
const MAX_ARTICLE_DOC_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Content-addressed derivative path for a cached extracted [`extract::Document`] AST:
/// `views/derivatives/<xx>/<html_sha256>.article-doc.v1.zst`.
pub(crate) fn article_doc_cache_path(paths: &ArchivePaths, html_sha256: &str) -> Result<PathBuf> {
    objects::validate_sha256(html_sha256)?;
    Ok(paths
        .derivatives_dir()
        .join(&html_sha256[..2])
        .join(format!("{html_sha256}.{ARTICLE_DOC_DERIVATIVE_SUFFIX}")))
}

/// Read a cached extracted [`extract::Document`] AST if present, valid, and matching
/// [`extract::PARSER_VERSION`].
pub(crate) fn read_cached_article_doc(
    paths: &ArchivePaths,
    html_sha256: &str,
) -> Option<extract::Document> {
    let path = article_doc_cache_path(paths, html_sha256).ok()?;
    let meta_len = fs::metadata(&path).ok()?.len();
    if meta_len > MAX_ARTICLE_DOC_CACHE_BYTES as u64 {
        return None;
    }
    let compressed =
        crate::media::read_file_bounded(&path, MAX_ARTICLE_DOC_CACHE_BYTES as u64).ok()?;
    let mut decoder = zstd::stream::read::Decoder::new(compressed.as_slice()).ok()?;
    let _ = decoder.window_log_max(23);
    let mut raw = Vec::new();
    decoder
        .take((MAX_ARTICLE_DOC_CACHE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_ARTICLE_DOC_CACHE_BYTES {
        return None;
    }
    let doc: extract::Document = serde_json::from_slice(&raw).ok()?;
    if doc.parser_version != extract::PARSER_VERSION {
        return None;
    }
    Some(doc)
}

/// Atomically persist a zstd-compressed JSON copy of `doc` under
/// `views/derivatives/<xx>/<html_sha256>.article-doc.v1.zst`.
pub(crate) fn write_cached_article_doc(
    paths: &ArchivePaths,
    html_sha256: &str,
    doc: &extract::Document,
) -> Result<PathBuf> {
    let dst = article_doc_cache_path(paths, html_sha256)?;
    let json = serde_json::to_vec(doc)?;
    let compressed = zstd::bulk::compress(&json, 3)?;
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("missing derivative shard directory"))?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".tmp-article-doc-")
        .suffix(".zst")
        .tempfile_in(parent)?;
    tmp.write_all(&compressed)?;
    tmp.persist(&dst).map_err(|e| e.error)?;
    Ok(dst)
}

#[derive(Debug, Clone, Serialize)]
pub struct ArticleRefInfo {
    pub message_id: i64,
    pub room_id: String,
    pub room_title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_avatar: Option<String>,
    pub sender_name: String,
    pub sent_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenderedArticle {
    pub id: i64,
    pub canonical_key: String,
    pub canonical_url: String,
    pub publisher_id: String,
    pub publisher_name: Option<String>,
    pub title: Option<String>,
    pub author: Option<String>,
    pub published_ts: Option<i64>,
    pub captured_ms: Option<i64>,
    pub capture_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    pub asset_count: usize,
    pub missing_images: usize,
    pub refs: Vec<ArticleRefInfo>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
    pub safe_html: String,
}

pub(crate) fn effective_failure_reason(
    capture_state: &str,
    canonical_url: &str,
    stored: Option<String>,
) -> Option<String> {
    if matches!(capture_state, "complete" | "deleted") {
        return None;
    }
    stored.filter(|s| !s.is_empty()).or_else(|| {
        (matches!(capture_state, "blocked" | "pending")
            && super::fetch::is_unsigned_long_wechat_url(canonical_url))
        .then(|| "unsigned_url".into())
    })
}

struct ArticleRow {
    canonical_key: String,
    canonical_url: String,
    publisher_id: String,
    publisher_name: Option<String>,
    title: Option<String>,
    author: Option<String>,
    published_ts: Option<i64>,
    captured_ms: Option<i64>,
    capture_state: String,
    failure_reason: Option<String>,
    html_sha256: Option<String>,
    body_text: String,
    note: Option<String>,
    tags_json: Option<String>,
    updated_ms: i64,
}

/// Render an archived article into sanitized offline HTML referencing only local `/blob/<sha256>` routes.
pub fn render_offline(db: &ArchiveDb, article_id: i64) -> Result<RenderedArticle> {
    render_offline_with_html_cache(db, article_id, |_| None, |_, _, _| {})
}

/// Render an archived article while consulting an in-memory cache keyed by `(article_id, updated_ms)`
/// for the sanitized `(safe_html, missing_images)` pair.
pub fn render_offline_with_html_cache<G, S>(
    db: &ArchiveDb,
    article_id: i64,
    get_cached: G,
    put_cached: S,
) -> Result<RenderedArticle>
where
    G: FnOnce((i64, i64)) -> Option<(String, usize)>,
    S: FnOnce((i64, i64), String, usize),
{
    let row = db
        .conn()
        .query_row(
            "SELECT canonical_key, canonical_url, publisher_id, publisher_name, title, author,
                    published_ts, captured_ms, capture_state, html_sha256, body_text,
                    note, (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                           WHERE entity_kind = 'article' AND entity_id = articles.id), updated_ms,
                    (SELECT last_error FROM article_fetch_state WHERE article_id = articles.id)
             FROM articles WHERE id = ?1",
            [article_id],
            |r| {
                let canonical_url: String = r.get(1)?;
                let capture_state: String = r.get(8)?;
                let failure_reason =
                    effective_failure_reason(&capture_state, &canonical_url, r.get(14)?);
                Ok(ArticleRow {
                    canonical_key: r.get(0)?,
                    canonical_url,
                    publisher_id: r.get(2)?,
                    publisher_name: r.get(3)?,
                    title: r.get(4)?,
                    author: r.get(5)?,
                    published_ts: r.get(6)?,
                    captured_ms: r.get(7)?,
                    capture_state,
                    failure_reason,
                    html_sha256: r.get(9)?,
                    body_text: r.get(10)?,
                    note: r.get(11)?,
                    tags_json: r.get(12)?,
                    updated_ms: r.get(13)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("article {article_id} not found"))?;

    let assets = db.article_assets_map(article_id)?;

    let cache_key = (article_id, row.updated_ms);
    let (safe_html, missing_images) = if let Some(hit) = get_cached(cache_key) {
        hit
    } else {
        let rendered = if let Some(sha) = &row.html_sha256 {
            if let Some(doc) = read_cached_article_doc(db.paths(), sha) {
                render_document_with_stats(&doc, &assets)
            } else {
                let p = objects::object_path(db.paths(), sha)?;
                if let Ok(meta) = fs::metadata(&p) {
                    if meta.len() <= extract::MAX_INPUT_BYTES as u64 {
                        let raw = crate::media::read_file_bounded(
                            &p,
                            extract::MAX_INPUT_BYTES as u64,
                        )?;
                        let decoded = super::decode_archived_html(raw)?;
                        let html = match mhtml::parse_html_only(&decoded) {
                            Ok(html) => html,
                            Err(_) => decoded,
                        };
                        match extract::extract(&html) {
                            Ok(doc) => {
                                let _ = write_cached_article_doc(db.paths(), sha, &doc);
                                render_document_with_stats(&doc, &assets)
                            }
                            Err(_) => (render_fallback_text(&row.body_text), 0),
                        }
                    } else {
                        (render_fallback_text(&row.body_text), 0)
                    }
                } else {
                    (render_fallback_text(&row.body_text), 0)
                }
            }
        } else {
            (render_fallback_text(&row.body_text), 0)
        };
        put_cached(cache_key, rendered.0.clone(), rendered.1);
        rendered
    };

    let refs = load_article_refs(db, article_id).unwrap_or_default();

    Ok(RenderedArticle {
        id: article_id,
        canonical_key: row.canonical_key,
        canonical_url: row.canonical_url,
        publisher_id: row.publisher_id,
        publisher_name: row.publisher_name,
        title: row.title,
        author: row.author,
        published_ts: row.published_ts,
        captured_ms: row.captured_ms,
        capture_state: row.capture_state,
        failure_reason: row.failure_reason,
        asset_count: assets.len(),
        missing_images,
        refs,
        note: row.note,
        tags_json: row.tags_json,
        safe_html,
    })
}

fn load_article_refs(db: &ArchiveDb, article_id: i64) -> Result<Vec<ArticleRefInfo>> {
    let mut stmt = db.conn().prepare(
        "SELECT m.id,
                m.room_id,
                COALESCE(NULLIF(rc.remark,''), NULLIF(rc.nickname,''), m.room_id) AS room_title,
                rc.avatar_sha256,
                COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), m.sender) AS sender_name,
                m.sent_ts
         FROM article_refs ar
         JOIN messages m ON m.id = ar.message_id
         LEFT JOIN contacts rc ON rc.handle = m.room_id
         LEFT JOIN contacts sc ON sc.handle = m.sender
         WHERE ar.article_id = ?1
         ORDER BY m.sent_ts DESC
         LIMIT 20",
    )?;
    let rows = stmt
        .query_map([article_id], |r| {
            Ok(ArticleRefInfo {
                message_id: r.get(0)?,
                room_id: r.get(1)?,
                room_title: r.get(2)?,
                room_avatar: r.get(3)?,
                sender_name: r.get(4)?,
                sent_ts: r.get(5)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
fn render_document(doc: &extract::Document, assets: &BTreeMap<String, String>) -> String {
    render_document_with_stats(doc, assets).0
}

fn render_document_with_stats(
    doc: &extract::Document,
    assets: &BTreeMap<String, String>,
) -> (String, usize) {
    let img_by_slot: BTreeMap<&str, (Option<&str>, Option<u16>)> = doc
        .images
        .iter()
        .map(|im| (im.slot.as_str(), (im.url.as_deref(), im.display_width_px)))
        .collect();
    let mut assets_by_base: BTreeMap<&str, &str> = BTreeMap::new();
    for (url, sha) in assets {
        assets_by_base
            .entry(super::fetch::strip_url_fragment(url))
            .or_insert(sha.as_str());
    }

    let estimated_cap: usize = doc
        .nodes
        .iter()
        .map(|n| {
            let overhead = if n.kind == NodeKind::Figure { 160 } else { 32 };
            n.text.len().saturating_add(overhead)
        })
        .sum();
    let mut out = String::with_capacity(estimated_cap);
    let mut missing = 0usize;
    for node in &doc.nodes {
        match node.kind {
            NodeKind::Heading => {
                let lvl = node.level.unwrap_or(2).clamp(1, 6);
                let _ = write!(out, "<h{lvl}>");
                write_escaped_html(&mut out, &node.text);
                let _ = writeln!(out, "</h{lvl}>");
            }
            NodeKind::Paragraph => {
                out.push_str("<p>");
                write_escaped_html(&mut out, &node.text);
                out.push_str("</p>\n");
            }
            NodeKind::Quote => {
                out.push_str("<blockquote>");
                write_escaped_html(&mut out, &node.text);
                out.push_str("</blockquote>\n");
            }
            NodeKind::ListItem => {
                out.push_str("<li>");
                write_escaped_html(&mut out, &node.text);
                out.push_str("</li>\n");
            }
            NodeKind::Code => {
                out.push_str("<pre><code>");
                write_escaped_html(&mut out, &node.text);
                out.push_str("</code></pre>\n");
            }
            NodeKind::Table => {
                out.push_str("<pre class=\"table\">");
                write_escaped_html(&mut out, &node.text);
                out.push_str("</pre>\n");
            }
            NodeKind::Figure => {
                let (img_url, display_w) = node
                    .slot
                    .as_deref()
                    .and_then(|s| img_by_slot.get(s).copied())
                    .unwrap_or((None, None));
                let sha = img_url
                    .and_then(|u| {
                        assets
                            .get(u)
                            .map(String::as_str)
                            .or_else(|| assets_by_base.get(super::fetch::strip_url_fragment(u)).copied())
                    })
                    .filter(|h| objects::validate_sha256(h).is_ok());
                out.push_str("<figure>");
                if let Some(hash) = sha {
                    if let Some(w) = display_w {
                        let _ = write!(
                            out,
                            "<img src=\"/blob/{hash}\" loading=\"lazy\" alt=\"illustration\" style=\"width: min({w}px, 100%); height: auto;\">"
                        );
                    } else {
                        let _ = write!(
                            out,
                            "<img src=\"/blob/{hash}\" loading=\"lazy\" alt=\"illustration\">"
                        );
                    }
                } else {
                    missing += 1;
                    out.push_str("<div class=\"missing-img\">[图片未离线保存]</div>");
                }
                if !node.text.trim().is_empty() {
                    out.push_str("<figcaption>");
                    write_escaped_html(&mut out, &node.text);
                    out.push_str("</figcaption>");
                }
                out.push_str("</figure>\n");
            }
            NodeKind::Media | NodeKind::Unknown => {
                if !node.text.trim().is_empty() {
                    out.push_str("<p class=\"muted\">");
                    write_escaped_html(&mut out, &node.text);
                    out.push_str("</p>\n");
                }
            }
        }
    }
    (out, missing)
}

fn render_fallback_text(body: &str) -> String {
    let mut out = String::with_capacity(body.len().saturating_add(64));
    for line in body.lines() {
        if !line.trim().is_empty() {
            out.push_str("<p>");
            write_escaped_html(&mut out, line);
            out.push_str("</p>\n");
        }
    }
    out
}

fn write_escaped_html(out: &mut String, s: &str) {
    let mut last = 0;
    for (idx, ch) in s.char_indices() {
        let escaped = match ch {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#39;",
            _ => continue,
        };
        if idx > last {
            out.push_str(&s[last..idx]);
        }
        out.push_str(escaped);
        last = idx + ch.len_utf8();
    }
    if last < s.len() {
        out.push_str(&s[last..]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{ArticleInput, IngestRecord};

    #[test]
    fn render_document_rejects_malicious_asset_hash() {
        let html = br#"<html><body><div id="js_content"><p>hello</p><img data-src="https://mmbiz.qpic.cn/a.png"></div></body></html>"#;
        let doc = extract::extract(html).expect("extract");
        let mut assets = BTreeMap::new();
        assets.insert(
            "https://mmbiz.qpic.cn/a.png".to_string(),
            "deadbeef\" onerror=\"alert(1)".to_string(),
        );
        let rendered = render_document(&doc, &assets);
        assert!(!rendered.contains("onerror"));
        assert!(rendered.contains("图片未离线保存"));
    }

    #[test]
    fn render_offline_writes_and_reuses_article_doc_derivative_cache() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let html = br#"<!DOCTYPE html><html><head><title>Cached AST Test</title></head><body><div id="js_content"><h2>Section One</h2><p>Paragraph from cached AST.</p></div></body></html>"#;
        let (sha, _) = objects::put_bytes(db.paths(), html)?;

        db.ingest_batch(&[IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test-cached-ast".to_string(),
            publisher_id: "pub-1".to_string(),
            publisher_name: Some("Test Pub".to_string()),
            title: Some("Cached AST Test".to_string()),
            author: None,
            published_ts: None,
            canonical_url: "https://mp.weixin.qq.com/s/test-cached-ast".to_string(),
            capture_state: "complete".to_string(),
            html_sha256: Some(sha.clone()),
            body_text: "fallback plain text".to_string(),
            assets: BTreeMap::new(),
            force: true,
            ref_msg_key: None,
            ref_item_index: 0,
        })])?;
        let article_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:test-cached-ast'",
            [],
            |r| r.get(0),
        )?;

        let cache_path = article_doc_cache_path(db.paths(), &sha)?;
        assert!(
            !cache_path.exists(),
            "derivative must not exist before first render"
        );

        // 1. First render parses raw HTML and writes the `.article-doc.v1.zst` derivative.
        let first = render_offline(&db, article_id)?;
        assert!(first.safe_html.contains("<h2>Section One</h2>"));
        assert!(first.safe_html.contains("<p>Paragraph from cached AST.</p>"));
        assert!(
            cache_path.is_file(),
            "first render must populate {}",
            cache_path.display()
        );

        // 2. Remove raw object blob to prove subsequent renders read strictly from the cached AST.
        let obj_path = objects::object_path(db.paths(), &sha)?;
        fs::remove_file(&obj_path)?;
        assert!(!obj_path.exists());

        let second = render_offline(&db, article_id)?;
        assert_eq!(second.safe_html, first.safe_html);

        // 3. Stale parser_version in cache is ignored and refreshed from raw HTML when restored.
        let mut stale_doc = read_cached_article_doc(db.paths(), &sha).expect("cached doc");
        stale_doc.parser_version = "stale_parser_v0".to_string();
        write_cached_article_doc(db.paths(), &sha, &stale_doc)?;
        assert!(read_cached_article_doc(db.paths(), &sha).is_none());

        objects::put_bytes(db.paths(), html)?;
        let third = render_offline(&db, article_id)?;
        assert_eq!(third.safe_html, first.safe_html);
        let refreshed = read_cached_article_doc(db.paths(), &sha).expect("refreshed doc");
        assert_eq!(refreshed.parser_version, extract::PARSER_VERSION);

        Ok(())
    }

    #[test]
    fn render_offline_decodes_zstd_archived_html_blob() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let html = br#"<!DOCTYPE html><html><head><title>Zstd HTML</title></head><body><div id="js_content"><p>Compressed article body.</p></div></body></html>"#;
        let compressed = super::super::encode_archived_html(html)?;
        let (sha, _) = objects::put_bytes(db.paths(), &compressed)?;

        db.ingest_batch(&[IngestRecord::Article(ArticleInput {
            canonical_key: "mp:test-zstd-html".to_string(),
            publisher_id: "pub-1".to_string(),
            publisher_name: Some("Test Pub".to_string()),
            title: Some("Zstd HTML".to_string()),
            author: None,
            published_ts: None,
            canonical_url: "https://mp.weixin.qq.com/s/test-zstd-html".to_string(),
            capture_state: "complete".to_string(),
            html_sha256: Some(sha),
            body_text: "fallback".to_string(),
            assets: BTreeMap::new(),
            force: true,
            ref_msg_key: None,
            ref_item_index: 0,
        })])?;
        let article_id: i64 = db.conn().query_row(
            "SELECT id FROM articles WHERE canonical_key = 'mp:test-zstd-html'",
            [],
            |r| r.get(0),
        )?;

        let rendered = render_offline(&db, article_id)?;
        assert!(rendered.safe_html.contains("<p>Compressed article body.</p>"));
        Ok(())
    }
}
