use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags};
use serde::Serialize;

use super::{
    queries::{load_message_attachments, read_message_row},
    ArchiveDb, MessageRow, EXTENSIONS_VERSION,
};

const COLD_SCHEMA_VERSION: i64 = 1;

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
    tx.pragma_update(None, "user_version", COLD_SCHEMA_VERSION)?;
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
    // Copy parents first so foreign keys can be checked on insert. Deferred checks would
    // rescan the growing destination attachment table for each blob inserted later.
    let blobs = tx.execute(
        "INSERT INTO main.blobs
         SELECT b.sha256, b.bytes, b.mime, b.media_kind, b.status, b.ocr_text, b.transcript_text,
                b.transcript_segments_json, b.enrich_model, b.first_seen_ms, b.purged_ms, b.purge_reason
         FROM (
             SELECT a.blob_sha256 AS sha
             FROM main.messages m CROSS JOIN source.message_attachments a ON a.message_id = m.id
             WHERE a.blob_sha256 IS NOT NULL
             UNION
             SELECT a.thumb_sha256
             FROM main.messages m CROSS JOIN source.message_attachments a ON a.message_id = m.id
             WHERE a.thumb_sha256 IS NOT NULL
         ) refs CROSS JOIN source.blobs b ON b.sha256 = refs.sha",
        [],
    )?;
    let attachments = tx.execute(
        "INSERT INTO main.message_attachments
         SELECT a.message_id, a.slot, a.role, a.quality, a.blob_sha256, a.thumb_sha256,
                a.filename, a.duration_ms, a.width, a.height
         FROM main.messages m CROSS JOIN source.message_attachments a ON a.message_id = m.id",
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

/// The same chronological key used by the hot archive's timeline pagination.
pub type TimelineKey = (i64, i64, i64);

#[derive(Clone, Copy)]
pub enum TimelinePage {
    Latest,
    Before(TimelineKey),
    After(TimelineKey),
}

/// An explicit, read-only view over the live archive and staged candidates. A live row
/// takes precedence over a candidate row with the same archive-local message ID.
/// Does not activate the candidates or alter normal archive reads.
pub struct ColdTimeline {
    hot: ArchiveDb,
    cold: Vec<ColdSource>,
}

struct ColdSource {
    db: Connection,
    year: i32,
    start: i64,
    end: i64,
}

impl ColdTimeline {
    pub fn open(root: &Path, candidates: &[PathBuf]) -> Result<Self> {
        let hot = ArchiveDb::open_readonly(root)?;
        let mut cold = Vec::with_capacity(candidates.len());
        for path in candidates {
            let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("open cold candidate {}", path.display()))?;
            let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
            ensure!(
                version == COLD_SCHEMA_VERSION,
                "unsupported cold candidate schema {version}"
            );
            let (uid, year, start, end): (String, i32, i64, i64) = db
                .query_row(
                    "SELECT archive_uid, year, start_ts, end_ts FROM cold_year",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .with_context(|| format!("read cold year metadata from {}", path.display()))?;
            ensure!(
                uid == hot.meta().archive_uid,
                "cold year {year} belongs to a different archive"
            );
            cold.push(ColdSource {
                db,
                year,
                start,
                end,
            });
        }
        cold.sort_unstable_by_key(|s| s.start);
        for pair in cold.windows(2) {
            ensure!(
                pair[0].end <= pair[1].start,
                "overlapping cold years {} and {}",
                pair[0].year,
                pair[1].year
            );
        }
        Ok(Self { hot, cold })
    }

    /// Return a chronological page. Scan candidates in bounded batches and suppress copies
    /// already present in the hot archive before applying the final page limit.
    pub fn room_messages(
        &mut self,
        room: &str,
        sender: Option<&str>,
        page: TimelinePage,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let tx = self.hot.conn.transaction()?;
        let sender = sender.map(str::trim).filter(|s| !s.is_empty());
        let mut hot_rows = timeline_rows(&tx, false, room, sender, page, limit)?;
        let hot_boundary = if hot_rows.len() == limit {
            hot_rows.last().map(timeline_key)
        } else {
            None
        };
        let ascending = matches!(page, TimelinePage::After(_));
        let mut merged = Vec::new();
        for offset in 0..self.cold.len() {
            let index = if ascending {
                offset
            } else {
                self.cold.len() - 1 - offset
            };
            let source = &self.cold[index];
            let overlaps = match page {
                TimelinePage::Latest => true,
                TimelinePage::Before((ts, ..)) => source.start <= ts,
                TimelinePage::After((ts, ..)) => ts < source.end,
            };
            let can_compete = hot_boundary.is_none_or(|(ts, ..)| {
                if ascending {
                    source.start <= ts
                } else {
                    ts < source.end
                }
            });
            if !overlaps || !can_compete {
                continue;
            }
            // Years are disjoint and sorted in page order. Only the first `limit` cold-only
            // rows can make the merged page, even if the caller opened many candidates.
            let mut cursor = page;
            while merged.len() < limit {
                let remaining = limit - merged.len();
                let batch = timeline_rows(&source.db, true, room, sender, cursor, remaining)?;
                let Some(last) = batch.last() else { break };
                cursor = if ascending {
                    TimelinePage::After(timeline_key(last))
                } else {
                    TimelinePage::Before(timeline_key(last))
                };
                let complete = batch.len() < remaining;
                let count = batch
                    .iter()
                    .take_while(|row| {
                        hot_boundary.is_none_or(|key| {
                            if ascending {
                                timeline_key(row) < key
                            } else {
                                timeline_key(row) > key
                            }
                        })
                    })
                    .count();
                // Probe by ID rather than by timeline key: a hot row can change its order
                // or stop matching the filter, but still supersedes its older copy.
                let hot_ids = present_message_ids(&tx, &batch[..count])?;
                let exhausted = complete || count < batch.len();
                merged.extend(
                    batch
                        .into_iter()
                        .take(count)
                        .filter(|row| !hot_ids.contains(&row.id))
                        .map(|row| (Some(index), row)),
                );
                if exhausted {
                    break;
                }
            }
            if merged.len() == limit {
                break;
            }
        }
        merged.extend(hot_rows.drain(..).map(|row| (None, row)));
        merged.sort_unstable_by_key(|(_, row)| timeline_key(row));
        if ascending {
            merged.truncate(limit);
        } else {
            merged.drain(..merged.len().saturating_sub(limit));
        }
        // Hydrate only the final page. The number of databases is not limited by SQLite ATTACH.
        let mut ids_by_source = std::collections::BTreeMap::<_, Vec<_>>::new();
        let mut ids = std::collections::HashSet::with_capacity(merged.len());
        for (source, row) in &merged {
            ensure!(ids.insert(row.id), "message {} appears in more than one candidate; use candidates from the same snapshot", row.id);
            ids_by_source.entry(*source).or_default().push(row.id);
        }
        let mut attachments = std::collections::HashMap::new();
        for (source, ids) in ids_by_source {
            let db = source.map_or(&*tx, |i| &self.cold[i].db);
            attachments.extend(load_message_attachments(db, &ids)?);
        }
        for (_, row) in &mut merged {
            row.attachments = attachments.remove(&row.id).unwrap_or_default();
        }
        tx.commit()?;
        Ok(merged.into_iter().map(|(_, row)| row).collect())
    }
}

fn present_message_ids(
    db: &Connection,
    rows: &[MessageRow],
) -> Result<std::collections::HashSet<i64>> {
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    for chunk in rows.chunks(500) {
        let params = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!("SELECT id FROM messages WHERE id IN ({params})");
        let mut stmt = db.prepare_cached(&sql)?;
        for id in stmt.query_map(
            rusqlite::params_from_iter(chunk.iter().map(|row| row.id)),
            |r| r.get(0),
        )? {
            ids.insert(id?);
        }
    }
    Ok(ids)
}

fn timeline_key(row: &MessageRow) -> TimelineKey {
    (row.sent_ts, row.sort_seq, row.id)
}

fn timeline_rows(
    db: &Connection,
    cold: bool,
    room: &str,
    sender: Option<&str>,
    page: TimelinePage,
    limit: usize,
) -> Result<Vec<MessageRow>> {
    let (key, predicate, order) = match page {
        TimelinePage::Latest => (None, "", "sent_ts DESC, sort_seq DESC, id DESC"),
        TimelinePage::Before(key) => (
            Some(key),
            "AND (sent_ts, sort_seq, id) < (?4, ?5, ?6)",
            "sent_ts DESC, sort_seq DESC, id DESC",
        ),
        TimelinePage::After(key) => (
            Some(key),
            "AND (sent_ts, sort_seq, id) > (?4, ?5, ?6)",
            "sent_ts, sort_seq, id",
        ),
    };
    let tags = if cold {
        "FROM message_tags WHERE message_id = messages.id"
    } else {
        "FROM entity_tags WHERE entity_kind = 'message' AND entity_id = messages.id"
    };
    let sql = format!(
        "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts,
                sort_seq, outgoing, recalled, text, reply_to_key, forwarded_json, note,
                (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') {tags}), meta_json
         FROM messages WHERE room_id = ?1 AND (?2 IS NULL OR sender = ?2) {predicate}
         ORDER BY {order} LIMIT ?3"
    );
    let mut stmt = db.prepare_cached(&sql)?;
    let limit = i64::try_from(limit)?;
    let mut rows = match key {
        Some((ts, seq, id)) => stmt.query(params![room, sender, limit, ts, seq, id])?,
        None => stmt.query(params![room, sender, limit])?,
    };
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(read_message_row(row)?);
    }
    Ok(out)
}
