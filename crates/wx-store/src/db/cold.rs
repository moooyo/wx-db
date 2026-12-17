use std::{fs, path::Path};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;

use super::EXTENSIONS_VERSION;

#[derive(Debug, Serialize)]
pub struct ColdYearReport {
    pub year: i32,
    pub messages: usize,
    pub raw_messages: usize,
    pub attachments: usize,
    pub blobs: usize,
    pub tags: usize,
    pub article_refs: usize,
    pub bytes: u64,
}

/// Build a read-only UTC-year candidate from an archive snapshot without changing the source.
/// The result is not registered with the live archive and contains references, not object bytes.
pub fn export_cold_year(snapshot: &Path, year: i32, output: &Path) -> Result<ColdYearReport> {
    ensure!(
        (1970..=9998).contains(&year),
        "year must be between 1970 and 9998"
    );
    ensure!(
        !output.try_exists()?,
        "cold year already exists at {}",
        output.display()
    );
    let source = fs::canonicalize(snapshot).context("open archive snapshot")?;
    let source = source
        .to_str()
        .context("archive snapshot path must be UTF-8")?;
    let source_uri = format!(
        "file:{}?mode=ro",
        source
            .replace('%', "%25")
            .replace('?', "%3F")
            .replace('#', "%23"),
    );
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = tempfile::Builder::new()
        .prefix(".cold-year-")
        .tempfile_in(parent)?;
    let mut conn = Connection::open_with_flags(
        tmp.path(),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;")?;
    conn.execute("ATTACH DATABASE ?1 AS source", [source_uri])?;
    let tx = conn.transaction()?;
    let version: i64 = tx.query_row("PRAGMA source.user_version", [], |r| r.get(0))?;
    ensure!(
        version == EXTENSIONS_VERSION,
        "expected archive snapshot schema {EXTENSIONS_VERSION}, got {version}"
    );
    tx.execute_batch(include_str!("cold.sql"))?;
    tx.execute_batch("PRAGMA defer_foreign_keys = ON; PRAGMA main.user_version = 1;")?;
    tx.execute(
        "INSERT INTO cold_year (archive_uid, year, start_ts, end_ts)
         SELECT archive_uid, ?1, unixepoch(printf('%04d-01-01', ?1)),
                unixepoch(printf('%04d-01-01', ?1 + 1))
         FROM source.meta WHERE singleton = 1",
        [year],
    )?;
    let (start, end): (i64, i64) =
        tx.query_row("SELECT start_ts, end_ts FROM cold_year", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let messages = tx.execute(
        "INSERT INTO main.messages
         SELECT id, msg_key, source_key, room_id, sender, server_id, msg_type, sub_type, sent_ts,
                sort_seq, outgoing, recalled, text, reply_to_key, forwarded_json, note, meta_json, updated_ms
         FROM source.messages WHERE sent_ts >= ?1 AND sent_ts < ?2 AND sent_ts > 0 ORDER BY id",
        params![start, end],
    )?;
    let raw_messages = tx.execute(
        "INSERT INTO main.message_raw
         SELECT r.message_id, r.raw_zstd
         FROM main.messages m CROSS JOIN source.message_raw r ON r.message_id = m.id",
        [],
    )?;
    let attachments = tx.execute(
        "INSERT INTO main.message_attachments
         SELECT a.message_id, a.slot, a.role, a.quality, a.blob_sha256, a.thumb_sha256,
                a.filename, a.duration_ms, a.width, a.height
         FROM main.messages m CROSS JOIN source.message_attachments a ON a.message_id = m.id",
        [],
    )?;
    let blobs = tx.execute(
        "INSERT INTO main.blobs
         SELECT b.sha256, b.bytes, b.mime, b.media_kind, b.status, b.ocr_text, b.transcript_text,
                b.transcript_segments_json, b.enrich_model, b.first_seen_ms, b.purged_ms, b.purge_reason
         FROM (
             SELECT blob_sha256 AS sha FROM main.message_attachments WHERE blob_sha256 IS NOT NULL
             UNION
             SELECT thumb_sha256 FROM main.message_attachments WHERE thumb_sha256 IS NOT NULL
         ) refs CROSS JOIN source.blobs b ON b.sha256 = refs.sha",
        [],
    )?;
    let tags = tx.execute(
        "INSERT INTO main.message_tags
         SELECT t.entity_id, t.tag
         FROM main.messages m CROSS JOIN source.entity_tags t
           ON t.entity_kind = 'message' AND t.entity_id = m.id",
        [],
    )?;
    let article_refs = tx.execute(
        "INSERT INTO main.article_refs
         SELECT r.article_id, a.canonical_key, r.message_id, r.item_index, r.room_id
         FROM main.messages m CROSS JOIN source.article_refs r ON r.message_id = m.id
         CROSS JOIN source.articles a ON a.id = r.article_id",
        [],
    )?;
    tx.execute_batch(
        "CREATE INDEX main.idx_messages_timeline ON messages (room_id, sent_ts, sort_seq, id);",
    )?;
    tx.commit()?;
    conn.close().map_err(|(_, err)| err)?;

    let bytes = tmp.as_file().metadata()?.len();
    let mut permissions = tmp.as_file().metadata()?.permissions();
    permissions.set_readonly(true);
    tmp.as_file().set_permissions(permissions)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(output)
        .context("publish cold year without replacing an existing file")?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(ColdYearReport {
        year,
        messages,
        raw_messages,
        attachments,
        blobs,
        tags,
        article_refs,
        bytes,
    })
}
