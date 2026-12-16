//! Safe, 100%-offline HTML renderer for archived articles (zero external requests).
use std::{collections::BTreeMap, fs};

use anyhow::{anyhow, Result};
use rusqlite::OptionalExtension;
use serde::Serialize;

use crate::{
    article::{self, NodeKind},
    db::ArchiveDb,
    mhtml, objects,
};

#[derive(Debug, Clone, Serialize)]
pub struct ArticleRefInfo {
    pub message_id: i64,
    pub room_id: String,
    pub room_title: String,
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
    pub asset_count: usize,
    pub missing_images: usize,
    pub refs: Vec<ArticleRefInfo>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
    pub safe_html: String,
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
    html_sha256: Option<String>,
    body_text: String,
    assets_json: Option<String>,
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
                    published_ts, captured_ms, capture_state, html_sha256, body_text, assets_json,
                    note, tags_json, updated_ms
             FROM articles WHERE id = ?1",
            [article_id],
            |r| {
                Ok(ArticleRow {
                    canonical_key: r.get(0)?,
                    canonical_url: r.get(1)?,
                    publisher_id: r.get(2)?,
                    publisher_name: r.get(3)?,
                    title: r.get(4)?,
                    author: r.get(5)?,
                    published_ts: r.get(6)?,
                    captured_ms: r.get(7)?,
                    capture_state: r.get(8)?,
                    html_sha256: r.get(9)?,
                    body_text: r.get(10)?,
                    assets_json: r.get(11)?,
                    note: r.get(12)?,
                    tags_json: r.get(13)?,
                    updated_ms: r.get(14)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| anyhow!("article {article_id} not found"))?;

    let assets: BTreeMap<String, String> = row
        .assets_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();

    let cache_key = (article_id, row.updated_ms);
    let (safe_html, missing_images) = if let Some(hit) = get_cached(cache_key) {
        hit
    } else {
        let rendered = if let Some(sha) = &row.html_sha256 {
            let p = objects::object_path(db.paths(), sha)?;
            if p.exists() {
                let raw = fs::read(&p)?;
                let html = match mhtml::parse_html_only(&raw) {
                    Ok(html) => html,
                    Err(_) => raw,
                };
                match article::extract(&html) {
                    Ok(doc) => render_document_with_stats(&doc, &assets),
                    Err(_) => (render_fallback_text(&row.body_text), 0),
                }
            } else {
                (render_fallback_text(&row.body_text), 0)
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
                sender_name: r.get(3)?,
                sent_ts: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

#[cfg(test)]
fn render_document(doc: &article::Document, assets: &BTreeMap<String, String>) -> String {
    render_document_with_stats(doc, assets).0
}

fn render_document_with_stats(
    doc: &article::Document,
    assets: &BTreeMap<String, String>,
) -> (String, usize) {
    let img_by_slot: BTreeMap<&str, Option<&str>> = doc
        .images
        .iter()
        .map(|im| (im.slot.as_str(), im.url.as_deref()))
        .collect();

    let mut out = String::new();
    let mut missing = 0usize;
    for node in &doc.nodes {
        let txt = escape_html(&node.text);
        match node.kind {
            NodeKind::Heading => {
                let lvl = node.level.unwrap_or(2).clamp(1, 6);
                out.push_str(&format!("<h{lvl}>{txt}</h{lvl}>\n"));
            }
            NodeKind::Paragraph => {
                out.push_str(&format!("<p>{txt}</p>\n"));
            }
            NodeKind::Quote => {
                out.push_str(&format!("<blockquote>{txt}</blockquote>\n"));
            }
            NodeKind::ListItem => {
                out.push_str(&format!("<li>{txt}</li>\n"));
            }
            NodeKind::Code => {
                out.push_str(&format!("<pre><code>{txt}</code></pre>\n"));
            }
            NodeKind::Table => {
                out.push_str(&format!("<pre class=\"table\">{txt}</pre>\n"));
            }
            NodeKind::Figure => {
                let sha = node
                    .slot
                    .as_deref()
                    .and_then(|s| img_by_slot.get(s).copied().flatten())
                    .and_then(|u| assets.get(u))
                    .filter(|h| objects::validate_sha256(h).is_ok());
                out.push_str("<figure>");
                if let Some(hash) = sha {
                    out.push_str(&format!(
                        "<img src=\"/blob/{hash}\" loading=\"lazy\" alt=\"illustration\">"
                    ));
                } else {
                    missing += 1;
                    out.push_str("<div class=\"missing-img\">[Image unavailable offline]</div>");
                }
                if !node.text.trim().is_empty() {
                    out.push_str(&format!("<figcaption>{txt}</figcaption>"));
                }
                out.push_str("</figure>\n");
            }
            NodeKind::Media | NodeKind::Unknown => {
                if !node.text.trim().is_empty() {
                    out.push_str(&format!("<p class=\"muted\">{txt}</p>\n"));
                }
            }
        }
    }
    (out, missing)
}

fn render_fallback_text(body: &str) -> String {
    let mut out = String::new();
    for line in body.lines() {
        if !line.trim().is_empty() {
            out.push_str(&format!("<p>{}</p>\n", escape_html(line)));
        }
    }
    out
}

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_document_rejects_malicious_asset_hash() {
        let html = br#"<html><body><div id="js_content"><p>hello</p><img data-src="https://mmbiz.qpic.cn/a.png"></div></body></html>"#;
        let doc = article::extract(html).expect("extract");
        let mut assets = BTreeMap::new();
        assets.insert(
            "https://mmbiz.qpic.cn/a.png".to_string(),
            "deadbeef\" onerror=\"alert(1)".to_string(),
        );
        let rendered = render_document(&doc, &assets);
        assert!(!rendered.contains("onerror"));
        assert!(rendered.contains("Image unavailable offline"));
    }
}
