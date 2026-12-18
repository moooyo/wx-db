//! Candidate selection SQL queries and batch attempt commit helpers for `wx-db enrich`.
use std::{collections::HashSet, path::PathBuf};

use anyhow::Result;

use crate::{db::ArchiveDb, objects, search};

use super::{CompletedWork, EnrichOptions, EnrichReport, WorkerResult};

pub(super) fn select_candidates(db: &ArchiveDb, opts: &EnrichOptions) -> Result<Vec<(String, PathBuf)>> {
    let role_filter = if opts.kind == "ocr" { "image" } else { "voice" };
    let null_col = if opts.kind == "ocr" {
        "b.ocr_text"
    } else {
        "b.transcript_text"
    };
    let has_attempts_table: bool = db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'enrich_attempts')",
        [],
        |r| r.get(0),
    )?;
    let has_next_retry_col: bool = if has_attempts_table {
        db.conn()
            .prepare("PRAGMA table_info(enrich_attempts)")
            .and_then(|mut st| {
                let mut rows = st.query([])?;
                while let Some(r) = rows.next()? {
                    if r.get::<_, String>(1)? == "next_retry_ms" {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .unwrap_or(false)
    } else {
        false
    };
    let now = crate::db::now_ms();

    let shas: Vec<String> = if opts.retry_errors || opts.retry_stale_empty {
        if !has_attempts_table {
            return Ok(Vec::new());
        }
        let attempt_filter = match (opts.retry_errors, opts.retry_stale_empty) {
            (true, true) => format!(
                "(ea.outcome LIKE 'err:%' OR (ea.outcome = 'empty' AND ea.model IS NOT :model AND {null_col} IS NULL))"
            ),
            (true, false) => "ea.outcome LIKE 'err:%'".to_string(),
            (false, true) => {
                format!("ea.outcome = 'empty' AND ea.model IS NOT :model AND {null_col} IS NULL")
            }
            (false, false) => unreachable!(),
        };
        if opts.since.is_none() && opts.room.is_none() {
            let sql = format!(
                "SELECT ea.blob_sha256
                 FROM enrich_attempts ea
                 CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
                 WHERE ea.kind = :kind
                   AND {attempt_filter}
                   AND b.status = 'present'
                   AND b.bytes >= :min_bytes
                   AND EXISTS (
                       SELECT 1 FROM message_attachments ma
                       WHERE ma.blob_sha256 = ea.blob_sha256
                         AND ma.blob_sha256 IS NOT NULL
                         AND ma.role = :role
                   )
                 ORDER BY ea.attempted_ms ASC, ea.blob_sha256 ASC
                 LIMIT :limit"
            );
            let mut stmt = db.conn().prepare(&sql)?;
            let mut rows = if opts.retry_stale_empty {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":model": &opts.model,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":limit": opts.limit as i64,
                })?
            } else {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":limit": opts.limit as i64,
                })?
            };
            let mut out = Vec::with_capacity(opts.limit.min(1024));
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            out
        } else {
            let sql = format!(
                "SELECT ea.blob_sha256
                 FROM enrich_attempts ea
                 CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
                 JOIN message_attachments ma ON ma.blob_sha256 = ea.blob_sha256
                 JOIN messages m ON m.id = ma.message_id
                 WHERE ea.kind = :kind
                   AND {attempt_filter}
                   AND ma.blob_sha256 IS NOT NULL
                   AND b.status = 'present'
                   AND b.bytes >= :min_bytes
                   AND ma.role = :role
                   AND (:since = 0 OR m.sent_ts >= :since)
                   AND (:room = '' OR m.room_id = :room)
                 GROUP BY ea.blob_sha256
                 ORDER BY ea.attempted_ms ASC, ea.blob_sha256 ASC
                 LIMIT :limit"
            );
            let mut stmt = db.conn().prepare(&sql)?;
            let since_val = opts.since.unwrap_or(0);
            let room_val = opts.room.as_deref().unwrap_or("");
            let mut rows = if opts.retry_stale_empty {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":model": &opts.model,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":since": since_val,
                    ":room": room_val,
                    ":limit": opts.limit as i64,
                })?
            } else {
                stmt.query(rusqlite::named_params! {
                    ":kind": &opts.kind,
                    ":min_bytes": opts.min_bytes as i64,
                    ":role": role_filter,
                    ":since": since_val,
                    ":room": room_val,
                    ":limit": opts.limit as i64,
                })?
            };
            let mut out = Vec::with_capacity(opts.limit.min(1024));
            while let Some(r) = rows.next()? {
                out.push(r.get::<_, String>(0)?);
            }
            out
        }
    } else if opts.since.is_none() && opts.room.is_none() {
        // Fast path: scan `message_attachments` in reverse PK (`message_id DESC`) order and probe
        // `blobs` by PK without touching the multi-million-row `messages` table or sorting all
        // un-enriched blobs.
        let mut sql = "SELECT ma.blob_sha256
             FROM message_attachments ma
             CROSS JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.role = ?2
               AND ma.blob_sha256 IS NOT NULL
               AND b.status = 'present'
               AND b.bytes >= ?1"
            .to_string();
        if !opts.force {
            sql.push_str(&format!(" AND {null_col} IS NULL"));
            if has_attempts_table {
                if has_next_retry_col {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?3 AND ea.blob_sha256 = b.sha256 \
                             AND (ea.next_retry_ms = 0 OR ea.next_retry_ms > ?4))",
                    );
                } else {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?3 AND ea.blob_sha256 = b.sha256)",
                    );
                }
            }
        }
        sql.push_str(" ORDER BY ma.message_id DESC");

        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = if !opts.force && has_attempts_table {
            if has_next_retry_col {
                stmt.query(rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.kind,
                    now
                ])?
            } else {
                stmt.query(rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.kind
                ])?
            }
        } else {
            stmt.query(rusqlite::params![opts.min_bytes as i64, role_filter])?
        };
        let mut seen = HashSet::with_capacity(opts.limit.min(1024));
        let mut out = Vec::with_capacity(opts.limit.min(1024));
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            if !seen.insert(sha.clone()) {
                continue;
            }
            out.push(sha);
            if out.len() >= opts.limit {
                break;
            }
        }
        out
    } else {
        let mut sql = "SELECT b.sha256
             FROM blobs b
             JOIN message_attachments ma ON ma.blob_sha256 = b.sha256
             JOIN messages m ON m.id = ma.message_id
             WHERE b.status = 'present'
               AND b.bytes >= ?1
               AND ma.role = ?2
               AND (?3 = 0 OR m.sent_ts >= ?3)
               AND (?4 = '' OR m.room_id = ?4)"
            .to_string();
        if !opts.force {
            sql.push_str(&format!(" AND {null_col} IS NULL"));
            if has_attempts_table {
                if has_next_retry_col {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?5 AND ea.blob_sha256 = b.sha256 \
                             AND (ea.next_retry_ms = 0 OR ea.next_retry_ms > ?6))",
                    );
                } else {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM enrich_attempts ea \
                           WHERE ea.kind = ?5 AND ea.blob_sha256 = b.sha256)",
                    );
                }
            }
        }
        if !opts.force && has_attempts_table {
            if has_next_retry_col {
                sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?7");
            } else {
                sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?6");
            }
        } else {
            sql.push_str(" GROUP BY b.sha256 ORDER BY MAX(m.sent_ts) DESC LIMIT ?5");
        }

        let mut stmt = db.conn().prepare(&sql)?;
        if !opts.force && has_attempts_table {
            if has_next_retry_col {
                let rows = stmt.query_map(
                    rusqlite::params![
                        opts.min_bytes as i64,
                        role_filter,
                        opts.since.unwrap_or(0),
                        opts.room.as_deref().unwrap_or(""),
                        opts.kind,
                        now,
                        opts.limit as i64,
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                let rows = stmt.query_map(
                    rusqlite::params![
                        opts.min_bytes as i64,
                        role_filter,
                        opts.since.unwrap_or(0),
                        opts.room.as_deref().unwrap_or(""),
                        opts.kind,
                        opts.limit as i64,
                    ],
                    |r| r.get::<_, String>(0),
                )?;
                rows.collect::<std::result::Result<Vec<_>, _>>()?
            }
        } else {
            let rows = stmt.query_map(
                rusqlite::params![
                    opts.min_bytes as i64,
                    role_filter,
                    opts.since.unwrap_or(0),
                    opts.room.as_deref().unwrap_or(""),
                    opts.limit as i64,
                ],
                |r| r.get::<_, String>(0),
            )?;
            rows.collect::<std::result::Result<Vec<_>, _>>()?
        }
    };

    let mut resolved = Vec::with_capacity(shas.len());
    for sha in shas {
        let path = objects::object_path(db.paths(), &sha)?;
        resolved.push((sha, path));
    }
    Ok(resolved)
}

pub(super) fn commit_enrich_batch(
    db: &mut ArchiveDb,
    opts: &EnrichOptions,
    batch: Vec<CompletedWork>,
    report: &mut EnrichReport,
    sync_search: bool,
) -> Result<usize> {
    let mut db_updates: Vec<crate::db::BlobEnrichBatchItem> = Vec::with_capacity(batch.len());
    let mut non_ok_attempts: Vec<(String, String)> = Vec::new();

    for (sha, outcome) in batch {
        match outcome {
            WorkerResult::MissingFile => {
                non_ok_attempts.push((sha, "err:missing_file".into()));
                report.failed += 1;
            }
            WorkerResult::DecodeErr(msg) | WorkerResult::EngineErr(msg) => {
                non_ok_attempts.push((sha, msg));
                report.failed += 1;
            }
            WorkerResult::EngineOk(text, segments_json) => {
                let clean = text.trim();
                if clean.is_empty() {
                    non_ok_attempts.push((sha, "empty".into()));
                    report.skipped_empty += 1;
                    continue;
                }
                if opts.kind == "ocr" {
                    db_updates.push(crate::db::BlobEnrichBatchItem {
                        sha256: sha,
                        ocr_text: Some(clean.to_string()),
                        transcript_text: None,
                        transcript_segments_json: None,
                    });
                } else {
                    db_updates.push(crate::db::BlobEnrichBatchItem {
                        sha256: sha,
                        ocr_text: None,
                        transcript_text: Some(clean.to_string()),
                        transcript_segments_json: segments_json,
                    });
                }
                report.enriched += 1;
            }
        }
    }

    let newly_enriched = db_updates.len();
    if !db_updates.is_empty() || !non_ok_attempts.is_empty() {
        let affected = db.commit_enrich_batch_opts(
            &db_updates,
            &opts.kind,
            &non_ok_attempts,
            Some(&opts.model),
            !opts.no_index,
        )?;
        report.messages_reindexed += affected;
    }

    if sync_search && !opts.no_index && !db_updates.is_empty() {
        let _ = search::sync_dirty(db)?;
    }
    Ok(newly_enriched)
}
