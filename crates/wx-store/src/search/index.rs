//! Tantivy message index lifecycle: incremental sync, compaction, staged rebuilds, and atomic swaps.
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{ensure, Context, Result};
use fs4::FileExt;
use rusqlite::{params, OptionalExtension, Transaction};
use tempfile::TempDir;

use super::{extract_forwarded_texts, stable_ord, RebuildReport, SQL_IN_CHUNK_SIZE};
use crate::{
    db::{now_ms, ArchiveDb, ArchivePaths},
    lexical::{self, Document, Lexical, LexicalReadOnly, Passage},
};

/// Resolve the active `views/tantivy` directory, initializing a fresh versioned target if absent.
/// Only the chat `messages/` index lives in Tantivy; `articles` and `moments` use transactional SQLite FTS5.
pub fn ensure_index_dir(paths: &ArchivePaths, epoch: &str) -> Result<PathBuf> {
    let link = paths.tantivy_link();
    if let Ok(target) = resolve_active_dir(paths) {
        if target.join("messages").is_dir() {
            return Ok(target);
        }
    }
    fs::create_dir_all(paths.views_dir())?;
    let dir_name = format!("tantivy-{}", now_ms());
    let dir = paths.views_dir().join(&dir_name);
    fs::create_dir_all(dir.join("messages"))?;
    let _ = Lexical::open_incremental(&dir.join("messages"), epoch)?;
    atomic_swap_symlink(&link, Path::new(&dir_name))?;
    Ok(dir)
}

/// Resolve the active symlink `views/tantivy` to its concrete target path if present.
pub fn resolve_active_dir(paths: &ArchivePaths) -> Result<PathBuf> {
    let link = paths.tantivy_link();
    let target = fs::read_link(&link)
        .with_context(|| format!("search index symlink missing at {}", link.display()))?;
    if target.is_absolute() {
        Ok(target)
    } else {
        Ok(paths.views_dir().join(target))
    }
}

const INDEX_CHUNK_SIZE: usize = 50_000;

/// Whether a flush has new messages or mutations to publish.
pub fn has_pending_messages(db: &ArchiveDb) -> Result<bool> {
    Ok(db.conn().query_row(
        "SELECT EXISTS(SELECT 1 FROM index_dirty)
             OR EXISTS(SELECT 1 FROM index_append)",
        [],
        |r| r.get(0),
    )?)
}

/// Count pending message identities without double-counting edits to pending appends.
pub(crate) fn pending_message_count(db: &ArchiveDb) -> Result<i64> {
    Ok(db.conn().query_row(
        "SELECT (SELECT COUNT(*) FROM messages WHERE id >= (SELECT first_id FROM index_append))
              + (SELECT COUNT(*) FROM index_dirty d
                 WHERE d.entity_kind = 'message'
                   AND (NOT EXISTS (SELECT 1 FROM index_append WHERE first_id <= d.entity_id)
                        OR NOT EXISTS (SELECT 1 FROM messages WHERE id = d.entity_id)))",
        [],
        |r| r.get(0),
    )?)
}

/// Error returned when another index rebuild already holds the exclusive rebuild lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildBusyError;

impl std::fmt::Display for RebuildBusyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another index rebuild is running")
    }
}

impl std::error::Error for RebuildBusyError {}

/// Publish pending messages and combine only tiny segments (caller holds `write.lock`).
pub fn sync_dirty(db: &ArchiveDb) -> Result<usize> {
    sync_dirty_with_progress(db, |_, _| {})
}

/// Publish pending messages while reporting incremental `(done, total)` progress (caller holds `write.lock`).
pub fn sync_dirty_with_progress<F: FnMut(u64, u64)>(
    db: &ArchiveDb,
    mut on_progress: F,
) -> Result<usize> {
    let dir = ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    let rebuild_through = live_rebuild_through(db)?;
    let total = pending_message_count(db)?.max(0) as u64;
    on_progress(0, total);
    let processed = sync_pending_into_dir(db, &dir, None, rebuild_through, |done| {
        on_progress(done.min(total), total);
    })?;
    if total > 0 {
        on_progress(total, total);
    }
    Ok(processed)
}

/// Run one full compaction pass over the active message index without rewriting base segments.
/// Can run with no pending messages. The caller holds `write.lock`.
pub fn compact_message_index(db: &ArchiveDb) -> Result<usize> {
    let dir = resolve_active_dir(db.paths())?;
    let mut writer = Lexical::open_incremental(&dir.join("messages"), &db.meta().archive_uid)?;
    writer.compact_small_segments(true)
}

/// A live flush acknowledges each durable commit. A staged rebuild instead reconciles both
/// pending and already acknowledged mutations and leaves the queues intact until publication.
fn sync_pending_into_dir<F: FnMut(u64)>(
    db: &ArchiveDb,
    dir: &Path,
    replay_after: Option<i64>,
    rebuild_through: Option<i64>,
    mut on_chunk_done: F,
) -> Result<usize> {
    let mut total_processed = 0;
    let mut after = 0i64;
    let first_id: Option<i64> = if let Some(after) = replay_after {
        // Include the current suffix even if the live index has already advanced its cursor.
        after.checked_add(1)
    } else {
        db.conn()
            .query_row(
                "SELECT first_id FROM index_append WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .optional()?
    };
    let mut writer: Option<lexical::LexicalWriter> = None;
    loop {
        let batch: Vec<(i64, bool)> = {
            // Bound each input before merging so SQLite never sorts the entire pending suffix,
            // while distinguishing pure appends (`needs_delete = 0`) from dirty updates/deletes.
            let mut stmt = db.conn().prepare_cached(
                "SELECT id, MAX(needs_delete) FROM (
                     SELECT entity_id AS id, 1 AS needs_delete FROM (
                         SELECT entity_id FROM index_dirty
                         WHERE entity_kind = 'message' AND entity_id > ?1
                         ORDER BY entity_id LIMIT ?4
                     )
                     UNION ALL
                     SELECT message_id AS id, 1 AS needs_delete FROM (
                         SELECT message_id FROM index_rebuild_changes WHERE ?3 AND message_id > ?1
                         ORDER BY message_id LIMIT ?4
                     )
                     UNION ALL
                     SELECT id, 0 AS needs_delete FROM (
                         SELECT id FROM messages WHERE id >= ?2 AND id > ?1
                         ORDER BY id LIMIT ?4
                     )
                 )
                 GROUP BY id
                 ORDER BY id LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![
                    after,
                    first_id,
                    replay_after.is_some(),
                    INDEX_CHUNK_SIZE as i64
                ],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0)),
            )?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let Some(&(last_id, _)) = batch.last() else {
            break;
        };
        // A purged tail ID can be reused by SQLite before the next flush. Reconcile current
        // existence instead of treating an older delete record as authoritative.
        let ids: Vec<i64> = batch.iter().map(|&(id, _)| id).collect();
        let mut loaded = load_message_docs_by_ids(db, &ids)?;
        let mut appends = Vec::new();
        let mut upserts = Vec::new();
        let mut deletes = Vec::new();
        for &(id, needs_delete) in &batch {
            if let Some(doc) = loaded.remove(&id) {
                if !needs_delete && replay_after.is_none() {
                    appends.push(doc);
                } else {
                    upserts.push(doc);
                }
            } else {
                deletes.push(id as u64);
            }
        }
        if writer.is_none() {
            writer = Some(Lexical::open_incremental(
                &dir.join("messages"),
                &db.meta().archive_uid,
            )?);
        }
        let idx = writer.as_mut().expect("lexical writer initialized");
        let next_seq = idx.seq() + 1;
        idx.apply_with_appends(&appends, &upserts, &deletes, next_seq)?;
        if replay_after.is_none() {
            let tx = db.conn().unchecked_transaction()?;
            if let Some(through) = rebuild_through {
                // The staging scan may already have copied these IDs. Preserve them in the
                // same transaction that removes them from the live queue, including deletes.
                tx.execute(
                    "INSERT OR IGNORE INTO index_rebuild_changes (message_id)
                     SELECT entity_id FROM index_dirty
                     WHERE entity_kind = 'message' AND entity_id <= ?1",
                    [last_id.min(through)],
                )?;
            }
            tx.execute(
                "DELETE FROM index_dirty WHERE entity_kind = 'message' AND entity_id <= ?1",
                [last_id],
            )?;
            if first_id.is_some_and(|first| last_id >= first) {
                let next: Option<i64> = tx.query_row(
                    "SELECT MIN(id) FROM messages WHERE id > ?1",
                    [last_id],
                    |r| r.get(0),
                )?;
                if let Some(next) = next {
                    tx.execute(
                        "UPDATE index_append SET first_id = ?1 WHERE singleton = 1",
                        [next],
                    )?;
                } else {
                    tx.execute("DELETE FROM index_append WHERE singleton = 1", [])?;
                }
            }
            tx.commit()?;
            let _ = idx.compact_small_segments(false)?;
        }
        after = last_id;
        total_processed += ids.len();
        on_chunk_done(total_processed as u64);
    }
    if replay_after.is_none() && first_id.is_some_and(|first| after < first) {
        // Every remaining append was removed before it could be indexed.
        db.conn()
            .execute("DELETE FROM index_append WHERE singleton = 1", [])?;
    }
    Ok(total_processed)
}

/// Full offline rebuild of Tantivy and SQLite FTS5 while the caller owns the archive writer.
pub fn rebuild(db: &ArchiveDb) -> Result<RebuildReport> {
    rebuild_with_progress(db, |_, _| {})
}

/// Full offline rebuild of Tantivy and SQLite FTS5 reporting `(done, total)` message progress.
pub fn rebuild_with_progress<F: FnMut(u64, u64)>(
    db: &ArchiveDb,
    on_progress: F,
) -> Result<RebuildReport> {
    let (staging, _lease) = new_rebuild_directory(db.paths())?;
    let messages_indexed =
        build_staging_from_db_with_progress(db, staging.path(), i64::MAX, on_progress)?;
    publish_rebuild(db, staging, messages_indexed)
}

pub struct RebuildSession {
    root: PathBuf,
    through: i64,
    pub(super) staging: TempDir,
    _lease: File,
}

pub struct StagedRebuild(pub(super) RebuildSession);

/// Register before scanning so live commits retain any deltas the scan might miss. The separate
/// rebuild lease rules out overlapping generations and is released on cancellation or process exit.
pub fn rebuild_begin(db: &ArchiveDb) -> Result<RebuildSession> {
    let (staging, lease) = new_rebuild_directory(db.paths())?;
    let tx = db.conn().unchecked_transaction()?;
    clear_rebuild_tracking(&tx)?;
    let through = tx.query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| {
        r.get(0)
    })?;
    tx.execute(
        "INSERT INTO index_rebuild (singleton, through) VALUES (1, ?1)",
        [through],
    )?;
    tx.commit()?;
    Ok(RebuildSession {
        root: db.paths().root().to_path_buf(),
        through,
        staging,
        _lease: lease,
    })
}

impl RebuildSession {
    /// Scan in short read-only chunks without holding `write.lock` or pinning the WAL.
    pub fn stage(self) -> Result<StagedRebuild> {
        self.stage_with_progress(|_, _| {})
    }

    /// Scan in short read-only chunks while reporting `(done, total)` message progress.
    pub fn stage_with_progress<F: FnMut(u64, u64)>(
        self,
        on_progress: F,
    ) -> Result<StagedRebuild> {
        let ro = ArchiveDb::open_readonly(&self.root)?;
        build_staging_from_db_with_progress(&ro, self.staging.path(), self.through, on_progress)?;
        Ok(StagedRebuild(self))
    }
}

/// Under writer ownership, reconcile against current SQLite rows and atomically publish.
pub fn rebuild_finalize_commit(db: &ArchiveDb, staged: StagedRebuild) -> Result<RebuildReport> {
    let RebuildSession {
        root,
        staging,
        _lease,
        ..
    } = staged.0;
    ensure!(
        db.paths().root() == root,
        "rebuild belongs to another archive"
    );
    let replay_after = db.conn().query_row(
        "SELECT COALESCE(first_reused_id - 1, through) FROM index_rebuild WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    sync_pending_into_dir(db, staging.path(), Some(replay_after), None, |_| {})?;
    let messages_indexed =
        LexicalReadOnly::open(&staging.path().join("messages"), &db.meta().archive_uid)?.num_docs();
    publish_rebuild(db, staging, messages_indexed)
}

/// CLI rebuild: release `write.lock` between registration and finalization.
pub fn rebuild_lock_free(root: &Path) -> Result<RebuildReport> {
    let session = rebuild_begin(&ArchiveDb::open(root)?)?;
    let staged = session.stage()?;
    rebuild_finalize_commit(&ArchiveDb::open(root)?, staged)
}

fn new_rebuild_directory(paths: &ArchivePaths) -> Result<(TempDir, File)> {
    let views = paths.views_dir();
    fs::create_dir_all(&views)?;
    let lease = try_rebuild_lease(&views)?.ok_or(RebuildBusyError)?;
    // Reclaim space before building: drop any retained previous generation or abandoned staging dir.
    prune_inactive_generations(paths, None)?;
    let staging = tempfile::Builder::new()
        .prefix("tantivy-")
        .tempdir_in(&views)?;
    Ok((staging, lease))
}

/// The caller owns both the archive writer and the rebuild lease.
///
/// When `retain` is `Some`, that generation is preserved alongside the active one so concurrent
/// readers that resolved the old symlink target right before the swap can finish opening it.
fn prune_inactive_generations(paths: &ArchivePaths, retain: Option<&Path>) -> Result<()> {
    let views = fs::canonicalize(paths.views_dir())?;
    let active = match fs::canonicalize(paths.tantivy_link()) {
        Ok(active) => Some(active),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).context("failed to resolve the active search generation"),
    };
    let retain = retain.and_then(|p| fs::canonicalize(p).ok());
    for entry in fs::read_dir(views)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with("tantivy-")
            && entry.file_type()?.is_dir()
            && !active
                .as_ref()
                .is_some_and(|active| active.starts_with(&path))
            && !retain
                .as_ref()
                .is_some_and(|retain| retain.starts_with(&path))
        {
            fs::remove_dir_all(&path).with_context(|| {
                format!("failed to remove search generation {}", path.display())
            })?;
        }
    }
    Ok(())
}

fn try_rebuild_lease(views: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(views.join("rebuild.lock"))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(err) if err.kind() == fs4::lock_contended_error().kind() => Ok(None),
        Err(err) => Err(err).context("failed to acquire rebuild.lock"),
    }
}

pub(super) fn live_rebuild_through(db: &ArchiveDb) -> Result<Option<i64>> {
    let through = db
        .conn()
        .query_row(
            "SELECT through FROM index_rebuild WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if through.is_some() && try_rebuild_lease(&db.paths().views_dir())?.is_some() {
        // No process owns this registration anymore. Normal indexing can discard it.
        let tx = db.conn().unchecked_transaction()?;
        clear_rebuild_tracking(&tx)?;
        tx.commit()?;
        return Ok(None);
    }
    Ok(through)
}

fn clear_rebuild_tracking(tx: &Transaction<'_>) -> Result<()> {
    tx.execute("DELETE FROM index_rebuild_changes", [])?;
    tx.execute("DELETE FROM index_rebuild", [])?;
    Ok(())
}

fn build_staging_from_db_with_progress<F: FnMut(u64, u64)>(
    db: &ArchiveDb,
    staging: &Path,
    through: i64,
    mut on_progress: F,
) -> Result<u64> {
    let total_msgs = db
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE id > 0 AND id <= ?1",
            [through],
            |r| r.get::<_, i64>(0),
        )?
        .max(0) as u64;
    on_progress(0, total_msgs);

    let epoch = &db.meta().archive_uid;
    fs::create_dir_all(staging.join("messages"))?;

    let rebuild_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);
    let rebuild_budget = 512 * 1024 * 1024;
    let mut msg_idx = Lexical::open_with_writer_config(
        &staging.join("messages"),
        epoch,
        rebuild_threads,
        rebuild_budget,
    )?;
    let mut expected_msgs = 0u64;
    let mut last_id = 0i64;
    let mut chunk_docs = Vec::with_capacity(INDEX_CHUNK_SIZE);
    loop {
        let next_last =
            load_message_docs_chunk(db, last_id, through, INDEX_CHUNK_SIZE, &mut chunk_docs)?;
        let Some(new_last) = next_last else {
            break;
        };
        last_id = new_last;
        if !chunk_docs.is_empty() {
            msg_idx.add_fresh_docs(&chunk_docs)?;
            expected_msgs += chunk_docs.len() as u64;
            on_progress(expected_msgs.min(total_msgs), total_msgs);
            if expected_msgs % 500_000 < INDEX_CHUNK_SIZE as u64 {
                eprintln!("[rebuild] messages streamed: {expected_msgs}");
            }
        }
    }
    if expected_msgs > 0 {
        msg_idx.commit_fresh(1)?;
    }
    on_progress(total_msgs, total_msgs);
    let messages_indexed = msg_idx.num_docs();
    ensure!(
        messages_indexed == expected_msgs,
        "message index count mismatch ({} vs {})",
        messages_indexed,
        expected_msgs
    );
    drop(msg_idx);
    Ok(messages_indexed)
}

fn publish_rebuild(
    db: &ArchiveDb,
    staging: TempDir,
    messages_indexed: u64,
) -> Result<RebuildReport> {
    let (articles_indexed, moments_indexed) = db.rebuild_sqlite_fts()?;
    let previous = match fs::canonicalize(db.paths().tantivy_link()) {
        Ok(prev) => Some(prev),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).context("failed to resolve previous search generation"),
    };
    let name = staging.path().file_name().expect("staging directory name");
    atomic_swap_symlink(&db.paths().tantivy_link(), Path::new(name))?;
    // The generation is live. Keep it even if acknowledging the queues fails.
    let target = staging.keep();
    let tx = db.conn().unchecked_transaction()?;
    tx.execute("DELETE FROM index_dirty", [])?;
    tx.execute("DELETE FROM index_append", [])?;
    clear_rebuild_tracking(&tx)?;
    tx.commit()?;

    // Publication succeeded even if retiring older directories needs to be retried.
    // Retain the just-replaced generation so readers that resolved the symlink before the swap
    // can finish opening it; the next rebuild's staging setup will reclaim it.
    if let Err(err) = prune_inactive_generations(db.paths(), previous.as_deref()) {
        eprintln!("[rebuild] could not retire inactive search generations: {err:#}");
    }
    Ok(RebuildReport {
        target_dir: target.display().to_string(),
        messages_indexed,
        articles_indexed,
        moments_indexed,
    })
}

struct AttDocPart {
    role: String,
    filename: Option<String>,
    ocr_text: Option<String>,
    transcript_text: Option<String>,
}

/// Batch-load up to `limit` message documents using range queries over messages, tags, and
/// attachments. Return the largest message ID in the batch.
fn load_message_docs_chunk(
    db: &ArchiveDb,
    after_id: i64,
    through: i64,
    limit: usize,
    out: &mut Vec<Document>,
) -> Result<Option<i64>> {
    out.clear();
    let msg_rows: Vec<(i64, MsgDocRow)> = {
        let mut stmt = db.conn().prepare(
            "SELECT id, room_id, sender, sent_ts, sort_seq, text, forwarded_json, note, updated_ms
             FROM messages
             WHERE id > ?1 AND id <= ?2
             ORDER BY id
             LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![after_id, through, limit as i64], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    MsgDocRow {
                        room_id: r.get(1)?,
                        sender: r.get(2)?,
                        sent_ts: r.get(3)?,
                        sort_seq: r.get(4)?,
                        text: r.get(5)?,
                        fwd_json: r.get(6)?,
                        note: r.get(7)?,
                        tags: None,
                        updated_ms: r.get(8)?,
                    },
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    if msg_rows.is_empty() {
        return Ok(None);
    }
    let min_id = msg_rows.first().unwrap().0;
    let max_id = msg_rows.last().unwrap().0;

    let mut atts_by_msg: HashMap<i64, Vec<AttDocPart>> = HashMap::new();
    {
        let mut stmt = db.conn().prepare(
            "SELECT ma.message_id, ma.role, ma.filename, b.ocr_text, b.transcript_text
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id BETWEEN ?1 AND ?2
             ORDER BY ma.message_id, ma.slot",
        )?;
        let mut rows = stmt.query(params![min_id, max_id])?;
        while let Some(r) = rows.next()? {
            let mid: i64 = r.get(0)?;
            atts_by_msg.entry(mid).or_default().push(AttDocPart {
                role: r.get(1)?,
                filename: r.get(2)?,
                ocr_text: r.get(3)?,
                transcript_text: r.get(4)?,
            });
        }
    }

    let mut tag_stmt = db.conn().prepare_cached(
        "SELECT entity_id, group_concat(tag, ' ' ORDER BY tag) FROM entity_tags
         WHERE entity_kind = 'message' AND entity_id BETWEEN ?1 AND ?2 GROUP BY entity_id",
    )?;
    let mut tag_rows = tag_stmt.query(params![min_id, max_id])?;
    let mut tags = HashMap::new();
    while let Some(row) = tag_rows.next()? {
        tags.insert(row.get::<_, i64>(0)?, row.get::<_, String>(1)?);
    }
    for (id, mut m) in msg_rows {
        m.tags = tags.remove(&id);
        let atts = atts_by_msg.remove(&id).unwrap_or_default();
        out.push(build_message_document(id, m, atts));
    }

    Ok(Some(max_id))
}

const MAX_PASSAGE_CONTIGUOUS_RUN: usize = 400;
const MAX_PASSAGE_BYTES: usize = 512 * 1024;
const MAX_DOC_PASSAGES: usize = 4_096;

/// Ensure archived real-world chat spam (e.g. a 5,453-digit continuous string with no spaces
/// or a huge forwarded chain) never violates `mixed-clause-v1` term/position/passage budgets.
fn sanitize_passages(passages: &mut Vec<Passage>) {
    if passages.len() > MAX_DOC_PASSAGES {
        passages.truncate(MAX_DOC_PASSAGES);
    }
    for p in passages.iter_mut() {
        if p.text.len() <= MAX_PASSAGE_CONTIGUOUS_RUN {
            continue;
        }
        let mut src = p.text.as_str();
        if src.len() > MAX_PASSAGE_BYTES {
            let mut end = MAX_PASSAGE_BYTES;
            while end > 0 && !src.is_char_boundary(end) {
                end -= 1;
            }
            src = &src[..end];
        }
        let mut out = String::with_capacity(src.len() + src.len() / MAX_PASSAGE_CONTIGUOUS_RUN);
        let mut run_len = 0usize;
        for ch in src.chars() {
            let is_alnum = ch.is_ascii_alphanumeric()
                || matches!(ch, '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}');
            if is_alnum {
                if run_len >= MAX_PASSAGE_CONTIGUOUS_RUN {
                    out.push(' ');
                    run_len = 0;
                }
                run_len += 1;
            } else {
                run_len = 0;
            }
            out.push(ch);
        }
        p.text = out;
    }
}

struct MsgDocRow {
    room_id: String,
    sender: String,
    sent_ts: i64,
    sort_seq: i64,
    text: String,
    fwd_json: Option<String>,
    note: Option<String>,
    tags: Option<String>,
    updated_ms: i64,
}

fn build_message_document(id: i64, m: MsgDocRow, atts: Vec<AttDocPart>) -> Document {
    let mut passages = Vec::new();
    if !m.text.trim().is_empty() {
        passages.push(Passage {
            kind: "body".into(),
            text: m.text,
        });
    }
    if let Some(n) = m.note.filter(|s| !s.trim().is_empty()) {
        passages.push(Passage {
            kind: "body".into(),
            text: n,
        });
    }
    if let Some(tags) = m.tags {
        passages.push(Passage {
            kind: "body".into(),
            text: tags,
        });
    }
    if let Some(fj) = m.fwd_json {
        for piece in extract_forwarded_texts(&fj) {
            if !piece.trim().is_empty() {
                passages.push(Passage {
                    kind: "forward".into(),
                    text: piece,
                });
            }
        }
    }
    let mut has_image = false;
    for att in atts {
        if att.role == "image" {
            has_image = true;
        }
        if let Some(fname) = att.filename.filter(|s| !s.trim().is_empty()) {
            passages.push(Passage {
                kind: "file".into(),
                text: fname,
            });
        }
        if let Some(ocr) = att.ocr_text.filter(|s| !s.trim().is_empty()) {
            passages.push(Passage {
                kind: "ocr".into(),
                text: ocr,
            });
        }
        if let Some(tr) = att.transcript_text.filter(|s| !s.trim().is_empty()) {
            passages.push(Passage {
                kind: "voice".into(),
                text: tr,
            });
        }
    }
    sanitize_passages(&mut passages);
    Document {
        key: id as u64,
        version: m.updated_ms.max(0) as u64,
        room: stable_ord(&m.room_id),
        sender: stable_ord(&m.sender),
        time: m.sent_ts,
        order: m.sort_seq,
        has_image,
        passages,
    }
}

pub(super) fn load_message_docs_by_ids(db: &ArchiveDb, ids: &[i64]) -> Result<HashMap<i64, Document>> {
    let mut out = HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(out);
    }
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, room_id, sender, sent_ts, sort_seq, text, forwarded_json, note,
                    (SELECT group_concat(tag, ' ' ORDER BY tag) FROM entity_tags
                     WHERE entity_kind = 'message' AND entity_id = messages.id), updated_ms
             FROM messages WHERE id IN ({placeholders})"
        );
        let mut msg_rows: Vec<(i64, MsgDocRow)> = Vec::with_capacity(chunk.len());
        {
            let mut stmt = db.conn().prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                msg_rows.push((
                    r.get(0)?,
                    MsgDocRow {
                        room_id: r.get(1)?,
                        sender: r.get(2)?,
                        sent_ts: r.get(3)?,
                        sort_seq: r.get(4)?,
                        text: r.get(5)?,
                        fwd_json: r.get(6)?,
                        note: r.get(7)?,
                        tags: r.get(8)?,
                        updated_ms: r.get(9)?,
                    },
                ));
            }
        }
        if msg_rows.is_empty() {
            continue;
        }
        let att_sql = format!(
            "SELECT ma.message_id, ma.role, ma.filename, b.ocr_text, b.transcript_text
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id IN ({placeholders})
             ORDER BY ma.message_id, ma.slot"
        );
        let mut atts_by_msg: HashMap<i64, Vec<AttDocPart>> = HashMap::new();
        {
            let mut stmt = db.conn().prepare(&att_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                let mid: i64 = r.get(0)?;
                atts_by_msg.entry(mid).or_default().push(AttDocPart {
                    role: r.get(1)?,
                    filename: r.get(2)?,
                    ocr_text: r.get(3)?,
                    transcript_text: r.get(4)?,
                });
            }
        }
        for (id, m) in msg_rows {
            let atts = atts_by_msg.remove(&id).unwrap_or_default();
            out.insert(id, build_message_document(id, m, atts));
        }
    }
    Ok(out)
}

pub(super) fn atomic_swap_symlink(link: &Path, target: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let parent = link.parent().expect("views dir");
        fs::create_dir_all(parent)?;
        let tmp_link = parent.join(format!(".tantivy-link-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_file(&tmp_link);
        std::os::unix::fs::symlink(target, &tmp_link)?;
        fs::rename(&tmp_link, link)?;
        File::open(parent)?.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        anyhow::bail!("atomic symlink swap requires a Unix platform");
    }
}
