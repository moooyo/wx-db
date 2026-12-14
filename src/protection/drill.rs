//! A drill reports only the capabilities actually exercised on this host. It
//! is not a signature or evidence of independent storage and never grants GC.
use super::{now_unix_ms, restore, Report};
use crate::{archive::validate_name, search::Search, Catalog};
use anyhow::{ensure, Result};
use serde::Serialize;
use std::path::Path;
use uuid::Uuid;

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Drill {
    pub drill_id: String,
    pub point: Report,
    pub declared_domain: String,
    pub restored_incarnation: String,
    pub completed_ms: i64,
    pub expires_ms: i64,
    pub catalog: crate::catalog::Health,
    pub search_documents: u64,
    pub skipped_documents: i64,
    pub indexed_articles: usize,
    pub excluded_articles: usize,
    pub validated_captures: u64,
    pub captures_with_resource_gaps: u64,
    pub authorizes_reclamation: bool,
}

/// `domain` is an explicit operator label. Never infer independence from a
/// different path or pretend that a local trial validated a second failure domain.
pub fn drill(
    repo: &Path,
    point: &str,
    identity: &Path,
    domain: &str,
    valid_seconds: u32,
) -> Result<Drill> {
    validate_name(domain)?;
    ensure!(
        (1..=31_536_000).contains(&valid_seconds),
        "drill validity must be between one second and one year"
    );
    let temp = tempfile::tempdir()?;
    let (a, report) = restore(repo, point, identity, &temp.path().join("new"))?;
    let catalog = Catalog::open(&a)?;
    let search = Search::open(&a, &catalog)?;
    let health = catalog.health()?;
    let skipped: i64 = catalog
        .db
        .query_row("SELECT count(*) FROM skipped", [], |r| r.get(0))?;
    ensure!(
        health.dirty_rooms == 0
            && health.consumed == report.cut
            && health.changes as u64 == search.seq()
            && health.messages >= skipped
            && (health.messages - skipped) as u64 == search.document_count(),
        "recreated projection does not match the recovery cut"
    );
    let mut stmt=a.db.prepare("SELECT uid FROM facts WHERE stream='article_capture' AND producer='owner-html' AND generation='offline-1' ORDER BY seq")?;
    let mut rows = stmt.query([])?;
    let (mut captures, mut gaps) = (0, 0);
    while let Some(row) = rows.next()? {
        let view = a.reading(row.get_ref(0)?.as_str()?)?;
        captures += 1;
        gaps += u64::from(!view.resources_available);
    }
    let articles =
        crate::article_search::ArticleSearch::open(&a)?.run(&a.reader()?, &Default::default())?;
    ensure!(
        articles.archive_cut == report.cut && articles.total as u64 <= captures,
        "article index does not match recovery cut"
    );
    let completed_ms = now_unix_ms()?;
    Ok(Drill {
        drill_id: Uuid::new_v4().to_string(),
        point: report,
        declared_domain: domain.into(),
        restored_incarnation: a.identity().incarnation.clone(),
        completed_ms,
        expires_ms: completed_ms + i64::from(valid_seconds) * 1000,
        catalog: health,
        search_documents: search.document_count(),
        skipped_documents: skipped,
        indexed_articles: articles.total,
        excluded_articles: articles.excluded,
        validated_captures: captures,
        captures_with_resource_gaps: gaps,
        authorizes_reclamation: false,
    })
}
