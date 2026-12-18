//! Hybrid search engine:
//! - Chat messages: high-scale Tantivy `messages/` index (`views/tantivy -> tantivy-<ts>/`)
//!   with single-pass room/sender/month/`kind_mask` fast-field faceting.
//! - Official-account articles & Moments: transactional SQLite FTS5 (`articles_fts`, `moments_fts`)
//!   using the exact same pure-Rust `mixed-clause-v1` token codec.
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use fs4::FileExt;
use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::{
    db::{now_ms, ArchiveDb, ArchivePaths},
    lexical::{
        self, Document, Lexical, LexicalReadOnly, Passage, Query, FACET_KIND, FACET_MONTH,
        FACET_NONE, FACET_ROOM, FACET_SENDER,
    },
};

const SAME_IMAGE_CANDIDATE_CAP: usize = 2_048;

/// Stable 64-bit ordinal derived from a UTF-8 identifier (room_id, sender, publisher_id).
pub fn stable_ord(value: &str) -> u64 {
    let digest = Sha256::digest(value.as_bytes());
    u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MessageSearchQuery {
    pub text: String,
    pub room: Option<String>,
    pub sender: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub kind: Option<String>,
    pub has_image: bool,
    pub same_image: bool,
    pub exclude: Option<String>,
    pub limit: usize,
    pub relevance: bool,
    pub cursor: Option<String>,
    #[serde(default)]
    pub skip_facets: bool,
}

/// Cached ordinal -> identifier lookup maps for resolving Tantivy facet keys without scanning `messages`.
#[derive(Debug, Clone, Default)]
pub struct OrdMaps {
    pub room_map: HashMap<u64, String>,
    pub sender_map: HashMap<u64, String>,
    /// True once a full `messages` distinct-sender fallback scan has been merged in.
    pub is_complete: bool,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Snippet {
    pub kind: String,
    pub text: String,
    pub spans: Vec<(usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SearchHitAttachment {
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: Option<i64>,
    pub mime: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_ref_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MessageHit {
    pub id: i64,
    pub msg_key: String,
    pub room_id: String,
    pub sender: String,
    pub sent_ts: i64,
    pub recalled: bool,
    pub snippets: Vec<Snippet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachment: Option<SearchHitAttachment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_title: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct StructuredFacets {
    pub room: BTreeMap<String, usize>,
    pub sender: BTreeMap<String, usize>,
    pub kind: BTreeMap<String, usize>,
    pub month: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MessageSearchResponse {
    pub total: usize,
    pub facets: StructuredFacets,
    pub hits: Vec<MessageHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArticleSearchQuery {
    pub text: String,
    pub publisher: Option<String>,
    pub state: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub cursor: Option<String>,
    pub limit: usize,
    pub relevance: bool,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ArticleHit {
    pub id: i64,
    pub canonical_key: String,
    pub publisher_id: String,
    pub publisher_name: Option<String>,
    pub title: Option<String>,
    pub published_ts: Option<i64>,
    pub capture_state: String,
    pub snippets: Vec<Snippet>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ArticleSearchResponse {
    pub total: usize,
    pub hits: Vec<ArticleHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub state_counts: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MomentSearchQuery {
    pub text: String,
    pub author: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub cursor: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentSearchResponse {
    pub total: usize,
    pub hits: Vec<crate::db::MomentRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebuildReport {
    pub target_dir: String,
    pub messages_indexed: u64,
    pub articles_indexed: u64,
    pub moments_indexed: u64,
}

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
const SQL_IN_CHUNK_SIZE: usize = 500;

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

/// Publish pending messages and combine only tiny segments (caller holds `write.lock`).
pub fn sync_dirty(db: &ArchiveDb) -> Result<usize> {
    let dir = ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    let rebuild_through = live_rebuild_through(db)?;
    sync_pending_into_dir(db, &dir, None, rebuild_through)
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
fn sync_pending_into_dir(
    db: &ArchiveDb,
    dir: &Path,
    replay_after: Option<i64>,
    rebuild_through: Option<i64>,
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
    loop {
        let ids: Vec<i64> = {
            // Bound each input before merging so SQLite never sorts the entire pending suffix.
            let mut stmt = db.conn().prepare_cached(
                "SELECT entity_id FROM (
                     SELECT entity_id FROM index_dirty
                     WHERE entity_kind = 'message' AND entity_id > ?1
                     ORDER BY entity_id LIMIT ?4
                 )
                 UNION
                 SELECT message_id FROM (
                     SELECT message_id FROM index_rebuild_changes WHERE ?3 AND message_id > ?1
                     ORDER BY message_id LIMIT ?4
                 )
                 UNION
                 SELECT id FROM (
                     SELECT id FROM messages WHERE id >= ?2 AND id > ?1
                     ORDER BY id LIMIT ?4
                 )
                 ORDER BY 1 LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![
                    after,
                    first_id,
                    replay_after.is_some(),
                    INDEX_CHUNK_SIZE as i64
                ],
                |r| r.get(0),
            )?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let Some(&last_id) = ids.last() else { break };
        // A purged tail ID can be reused by SQLite before the next flush. Reconcile current
        // existence instead of treating an older delete record as authoritative.
        let mut loaded = load_message_docs_by_ids(db, &ids)?;
        let mut upserts = Vec::with_capacity(loaded.len());
        let mut deletes = Vec::new();
        for id in &ids {
            if let Some(doc) = loaded.remove(id) {
                upserts.push(doc);
            } else {
                deletes.push(*id as u64);
            }
        }
        let mut idx = Lexical::open_incremental(&dir.join("messages"), &db.meta().archive_uid)?;
        let next_seq = idx.seq() + 1;
        idx.apply(&upserts, &deletes, next_seq)?;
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
    let (staging, _lease) = new_rebuild_directory(db.paths())?;
    let messages_indexed = build_staging_from_db(db, staging.path(), i64::MAX)?;
    publish_rebuild(db, staging, messages_indexed)
}

pub struct RebuildSession {
    root: PathBuf,
    through: i64,
    staging: TempDir,
    _lease: File,
}

pub struct StagedRebuild(RebuildSession);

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
        let ro = ArchiveDb::open_readonly(&self.root)?;
        build_staging_from_db(&ro, self.staging.path(), self.through)?;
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
    sync_pending_into_dir(db, staging.path(), Some(replay_after), None)?;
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
    let lease = try_rebuild_lease(&views)?.context("another index rebuild is running")?;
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

fn live_rebuild_through(db: &ArchiveDb) -> Result<Option<i64>> {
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

fn build_staging_from_db(db: &ArchiveDb, staging: &Path, through: i64) -> Result<u64> {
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
            if expected_msgs % 500_000 < INDEX_CHUNK_SIZE as u64 {
                eprintln!("[rebuild] messages streamed: {expected_msgs}");
            }
        }
    }
    if expected_msgs > 0 {
        msg_idx.commit_fresh(1)?;
    }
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

/// Read-only handle for the chat `messages/` Tantivy index (`articles` & `moments` query
/// transactional SQLite FTS5 directly).
pub struct SearchReader {
    paths: ArchivePaths,
    epoch: String,
    active_target: PathBuf,
    messages: LexicalReadOnly,
}

impl SearchReader {
    pub fn open(paths: &ArchivePaths, epoch: &str) -> Result<Self> {
        let active_target = resolve_active_dir(paths)?;
        let messages = LexicalReadOnly::open(&active_target.join("messages"), epoch)?;
        Ok(Self {
            paths: paths.clone(),
            epoch: epoch.to_string(),
            active_target,
            messages,
        })
    }

    /// Reload reader if the symlink swapped or new commits landed (releases old segment handles).
    pub fn refresh(&mut self) -> Result<()> {
        let current = resolve_active_dir(&self.paths)?;
        if current != self.active_target {
            self.messages = LexicalReadOnly::open(&current.join("messages"), &self.epoch)?;
            self.active_target = current;
        } else {
            self.messages.reload()?;
        }
        Ok(())
    }

    pub fn segment_stats(&self) -> lexical::SegmentStats {
        self.messages.segment_stats()
    }

    pub fn search_messages(
        &self,
        db: &ArchiveDb,
        q: &MessageSearchQuery,
    ) -> Result<MessageSearchResponse> {
        execute_message_search(db, &self.messages, q, None, None)
    }

    pub fn search_messages_with_maps(
        &self,
        db: &ArchiveDb,
        q: &MessageSearchQuery,
        ord_maps: Option<&OrdMaps>,
        on_full_fallback: Option<&mut dyn FnMut(&OrdMaps)>,
    ) -> Result<MessageSearchResponse> {
        execute_message_search(db, &self.messages, q, ord_maps, on_full_fallback)
    }

    pub fn search_articles(
        &self,
        db: &ArchiveDb,
        q: &ArticleSearchQuery,
    ) -> Result<ArticleSearchResponse> {
        execute_article_search_fts(db, q)
    }

    pub fn search_moments(
        &self,
        db: &ArchiveDb,
        text: &str,
        limit: usize,
    ) -> Result<MomentSearchResponse> {
        self.search_moments_query(
            db,
            &MomentSearchQuery {
                text: text.to_string(),
                limit,
                ..Default::default()
            },
        )
    }

    pub fn search_moments_query(
        &self,
        db: &ArchiveDb,
        q: &MomentSearchQuery,
    ) -> Result<MomentSearchResponse> {
        execute_moment_search_fts(db, q)
    }

    /// Count-only fast query against the message lexical index.
    pub fn count_messages(&self, q: &MessageSearchQuery) -> Result<usize> {
        let has_filter = q.room.is_some()
            || q.sender.is_some()
            || q.after.is_some()
            || q.before.is_some()
            || q.kind.is_some()
            || q.has_image
            || q.same_image;
        if q.text.trim().is_empty() && !has_filter {
            return Ok(0);
        }
        let lex_q = Query {
            text: q.text.clone(),
            room: q.room.as_deref().map(stable_ord),
            sender: q.sender.as_deref().map(stable_ord),
            after: q.after,
            before: q.before,
            kind: q.kind.clone(),
            has_image: q.has_image || q.same_image,
            exclude: q.exclude.clone(),
            limit: 0,
            relevance: false,
        };
        self.messages.count(&lex_q)
    }
}

/// One-shot read-only message search (used by CLI).
pub fn search_messages(db: &ArchiveDb, q: &MessageSearchQuery) -> Result<MessageSearchResponse> {
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;
    reader.search_messages(db, q)
}

/// One-shot read-only article search via transactional SQLite FTS5 (`articles_fts`).
pub fn search_articles(db: &ArchiveDb, q: &ArticleSearchQuery) -> Result<ArticleSearchResponse> {
    execute_article_search_fts(db, q)
}

/// One-shot read-only moments search via transactional SQLite FTS5 (`moments_fts`).
pub fn search_moments_query(db: &ArchiveDb, q: &MomentSearchQuery) -> Result<MomentSearchResponse> {
    execute_moment_search_fts(db, q)
}

/// Count-only SQLite FTS5 query for articles matching `q`.
pub fn count_articles_fts(db: &ArchiveDb, q: &ArticleSearchQuery) -> Result<usize> {
    let match_expr = lexical::fts5_compile_match_expr(
        &q.text,
        None,
        &["body_pair"],
        &["body_unit"],
    )?;
    let pub_filter = q
        .publisher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cnt: i64 = db.conn().query_row(
        "SELECT COUNT(*)
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
           AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)",
        params![match_expr, pub_filter, q.after, q.before],
        |r| r.get(0),
    )?;
    Ok(cnt.max(0) as usize)
}

/// Count-only SQLite FTS5 query for moments matching `q`.
pub fn count_moments_fts(db: &ArchiveDb, q: &MomentSearchQuery) -> Result<usize> {
    let match_expr = lexical::fts5_compile_match_expr(
        &q.text,
        None,
        &["body_pair", "comment_pair"],
        &["body_unit", "comment_unit"],
    )?;
    let author_filter = q
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cnt: i64 = db.conn().query_row(
        "SELECT COUNT(*)
         FROM moments_fts f
         JOIN moments m ON m.id = f.rowid
         WHERE moments_fts MATCH ?1
           AND (?2 IS NULL OR m.author = ?2)
           AND (?3 IS NULL OR m.posted_ts >= ?3)
           AND (?4 IS NULL OR m.posted_ts < ?4)",
        params![match_expr, author_filter, q.after, q.before],
        |r| r.get(0),
    )?;
    Ok(cnt.max(0) as usize)
}

// ============================================================================
// Internal Search Execution & Document Builders
// ============================================================================

fn execute_message_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &MessageSearchQuery,
    cached_maps: Option<&OrdMaps>,
    on_full_fallback: Option<&mut dyn FnMut(&OrdMaps)>,
) -> Result<MessageSearchResponse> {
    let limit = if q.limit == 0 { 30 } else { q.limit };
    if q.same_image {
        ensure!(
            !q.relevance,
            "--same-image requires chronological order (cannot combine with --relevance)"
        );
        ensure!(
            q.kind.is_none() || q.kind.as_deref() == Some("ocr"),
            "--same-image applies only to OCR queries"
        );
    }

    let has_filter = q.room.is_some()
        || q.sender.is_some()
        || q.after.is_some()
        || q.before.is_some()
        || q.kind.is_some()
        || q.has_image
        || q.same_image;
    if q.text.trim().is_empty() && !has_filter {
        return Ok(MessageSearchResponse {
            total: 0,
            facets: StructuredFacets::default(),
            hits: Vec::new(),
            next_cursor: None,
        });
    }

    let lex_q = Query {
        text: q.text.clone(),
        room: q.room.as_deref().map(stable_ord),
        sender: q.sender.as_deref().map(stable_ord),
        after: q.after,
        before: q.before,
        kind: if q.same_image {
            Some("ocr".to_string())
        } else {
            q.kind.clone()
        },
        has_image: q.has_image || q.same_image,
        exclude: q.exclude.clone(),
        limit: if q.same_image {
            SAME_IMAGE_CANDIDATE_CAP + 1
        } else {
            limit
        },
        relevance: if q.text.trim().is_empty() {
            false
        } else {
            q.relevance
        },
    };

    let main_facet_mask = if q.same_image || q.skip_facets {
        FACET_NONE
    } else {
        let mut mask = FACET_NONE;
        if lex_q.room.is_none() {
            mask |= FACET_ROOM;
        }
        if lex_q.sender.is_none() {
            mask |= FACET_SENDER;
        }
        if lex_q.after.is_none() && lex_q.before.is_none() {
            mask |= FACET_MONTH;
        }
        if lex_q.kind.is_none() {
            mask |= FACET_KIND;
        }
        mask
    };

    let res = if q.same_image {
        reader.search_with_facets(&lex_q, FACET_NONE)?
    } else {
        reader.search_cursor_with_facets(&lex_q, q.cursor.as_deref(), main_facet_mask)?
    };

    if q.same_image {
        if res.total > SAME_IMAGE_CANDIDATE_CAP {
            bail!(
                "--same-image matched {} candidates (cap {}); narrow time range, room, or sender",
                res.total,
                SAME_IMAGE_CANDIDATE_CAP
            );
        }
        let mut verified_hits = Vec::new();
        let mut facets = StructuredFacets::default();
        let mut total_verified = 0usize;
        for hit in &res.hits {
            let id = hit.key as i64;
            if let Some((msg_hit, room_id)) = verify_and_hydrate_same_image(db, id, &q.text)? {
                total_verified += 1;
                *facets.room.entry(room_id).or_default() += 1;
                *facets.sender.entry(msg_hit.sender.clone()).or_default() += 1;
                *facets.kind.entry("ocr".to_string()).or_default() += 1;
                if let Some(m) = lexical::unix_secs_to_month_string(msg_hit.sent_ts) {
                    *facets.month.entry(m).or_default() += 1;
                }
                if verified_hits.len() < limit {
                    verified_hits.push(msg_hit);
                }
            }
        }
        populate_hit_blob_ref_counts(db, &mut verified_hits);
        return Ok(MessageSearchResponse {
            total: total_verified,
            facets,
            hits: verified_hits,
            next_cursor: None,
        });
    }

    let facets = if q.skip_facets {
        StructuredFacets::default()
    } else {
        let is_unfiltered = |fq: &Query| {
            fq.text.trim().is_empty()
                && fq.room.is_none()
                && fq.sender.is_none()
                && fq.after.is_none()
                && fq.before.is_none()
                && fq.kind.is_none()
                && !fq.has_image
                && fq.exclude.as_deref().is_none_or(|s| s.trim().is_empty())
        };
        // Disjunctive faceting: each facet dimension drops its own active filter so users
        // can switch rooms/senders/months/kinds without clearing first.
        let mut precomputed_room_facets: Option<BTreeMap<String, usize>> = None;
        let room_raw = if lex_q.room.is_some() {
            let mut fq = lex_q.clone();
            fq.room = None;
            fq.limit = 0;
            fq.relevance = false;
            if is_unfiltered(&fq) {
                // Fast O(rooms) lookup from pre-aggregated `room_stats` instead of scanning all docs.
                let mut rooms = BTreeMap::new();
                if let Ok(mut stmt) = db
                    .conn()
                    .prepare("SELECT room_id, msg_count FROM room_stats WHERE msg_count > 0")
                {
                    if let Ok(mut rows) = stmt.query([]) {
                        while let Ok(Some(r)) = rows.next() {
                            if let (Ok(rid), Ok(cnt)) = (r.get::<_, String>(0), r.get::<_, i64>(1)) {
                                rooms.insert(rid, cnt.max(0) as usize);
                            }
                        }
                    }
                }
                precomputed_room_facets = Some(rooms);
                BTreeMap::new()
            } else {
                reader.search_with_facets_allow_all(&fq, FACET_ROOM)?.facets
            }
        } else {
            res.facets
        };
        let sender_raw = if lex_q.sender.is_some() {
            let mut fq = lex_q.clone();
            fq.sender = None;
            fq.limit = 0;
            fq.relevance = false;
            reader
                .search_with_facets_allow_all(&fq, FACET_SENDER)?
                .sender_facets
        } else {
            res.sender_facets
        };
        let month_facets = if lex_q.after.is_some() || lex_q.before.is_some() {
            let mut fq = lex_q.clone();
            fq.after = None;
            fq.before = None;
            fq.limit = 0;
            fq.relevance = false;
            reader
                .search_with_facets_allow_all(&fq, FACET_MONTH)?
                .month_facets
        } else {
            res.month_facets
        };

        // Single-pass `kind_mask` faceting: kinds that only appear in single-kind hits already have
        // their exact count in `single_kind_counts` (zero extra Tantivy queries); only kinds present
        // in multi-kind docs require an exact per-kind count pass.
        let (single_kind_counts, multi_kind_mask) = if lex_q.kind.is_some() {
            let mut fq = lex_q.clone();
            fq.kind = None;
            fq.limit = 0;
            fq.relevance = false;
            let kr = reader.search_with_facets_allow_all(&fq, FACET_KIND)?;
            (kr.single_kind_counts, kr.multi_kind_mask)
        } else {
            (res.single_kind_counts, res.multi_kind_mask)
        };
        let mut kind_facets = BTreeMap::new();
        const KIND_SLOTS: [(&str, usize); 5] = [
            ("body", 0),
            ("ocr", 1),
            ("forward", 2),
            ("voice", 3),
            ("file", 4),
        ];
        for (k, slot) in KIND_SLOTS {
            let cnt = if (multi_kind_mask & (1u8 << slot)) == 0 {
                single_kind_counts[slot] as usize
            } else {
                let mut fq = lex_q.clone();
                fq.kind = Some(k.to_string());
                fq.limit = 0;
                fq.relevance = false;
                reader.count(&fq).unwrap_or(0)
            };
            if cnt > 0 {
                kind_facets.insert(k.to_string(), cnt);
            }
        }

        let owned_maps;
        let maps = match cached_maps {
            Some(m) => m,
            None => {
                owned_maps = load_ord_maps_fast(db)?;
                &owned_maps
            }
        };
        let missing_any = room_raw.keys().any(|k| !maps.room_map.contains_key(k))
            || sender_raw.keys().any(|k| !maps.sender_map.contains_key(k));
        let fallback_maps;
        let resolved_maps = if missing_any {
            fallback_maps = load_ord_maps_full(db)?;
            if let Some(cb) = on_full_fallback {
                cb(&fallback_maps);
            }
            &fallback_maps
        } else {
            maps
        };

        let room_facets = if let Some(pre) = precomputed_room_facets {
            pre
        } else {
            let mut rf = BTreeMap::new();
            for (ord, count) in room_raw {
                let room_name = resolved_maps
                    .room_map
                    .get(&ord)
                    .cloned()
                    .unwrap_or_else(|| format!("ord:{ord}"));
                rf.insert(room_name, count);
            }
            rf
        };
        let mut sender_facets = BTreeMap::new();
        for (ord, count) in sender_raw {
            let sender_name = resolved_maps
                .sender_map
                .get(&ord)
                .cloned()
                .unwrap_or_else(|| format!("ord:{ord}"));
            sender_facets.insert(sender_name, count);
        }

        StructuredFacets {
            room: room_facets,
            sender: sender_facets,
            kind: kind_facets,
            month: month_facets,
        }
    };

    let hit_ids: Vec<i64> = res.hits.iter().map(|h| h.key as i64).collect();
    let hits = hydrate_message_hits_batch(db, &hit_ids, &q.text, q.kind.as_deref())?;

    Ok(MessageSearchResponse {
        total: res.total,
        facets,
        hits,
        next_cursor: res.next_cursor,
    })
}

fn execute_article_search_fts(
    db: &ArchiveDb,
    q: &ArticleSearchQuery,
) -> Result<ArticleSearchResponse> {
    let limit = if q.limit == 0 { 20 } else { q.limit };
    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let pub_filter = q
        .publisher
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let state_filter = q
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");

    let match_expr = lexical::fts5_compile_match_expr(
        &q.text,
        None,
        &["body_pair"],
        &["body_unit"],
    )?;

    // 1. Exact state counts across ALL matching articles (no 2,000-row cap!).
    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unfiltered_total = 0usize;
    {
        let mut st = db.conn().prepare(
            "SELECT a.capture_state, COUNT(*)
             FROM articles_fts f
             JOIN articles a ON a.id = f.rowid
             WHERE articles_fts MATCH ?1
               AND (?2 IS NULL OR a.publisher_id = ?2)
               AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
               AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)
             GROUP BY a.capture_state",
        )?;
        let mut rows = st.query(params![match_expr, pub_filter, q.after, q.before])?;
        while let Some(r) = rows.next()? {
            let cs: String = r.get(0)?;
            let c = r.get::<_, i64>(1)?.max(0) as usize;
            unfiltered_total += c;
            state_counts.insert(cs, c);
        }
    }

    let total = match state_filter {
        None => unfiltered_total,
        Some("todo") => ["pending", "partial", "blocked", "failed"]
            .iter()
            .filter_map(|k| state_counts.get(*k))
            .sum(),
        Some(st_name) => state_counts.get(st_name).copied().unwrap_or(0),
    };
    if total == 0 || offset >= total {
        return Ok(ArticleSearchResponse {
            total,
            hits: Vec::new(),
            next_cursor: None,
            state_counts,
        });
    }

    let state_clause = match state_filter {
        None => "",
        Some("todo") => " AND a.capture_state IN ('pending', 'partial', 'blocked', 'failed')",
        Some(_) => " AND a.capture_state = ?5",
    };
    let order_clause = if q.relevance {
        "ORDER BY bm25(articles_fts) ASC, COALESCE(a.published_ts, a.updated_ms / 1000) DESC, a.id DESC"
    } else {
        "ORDER BY COALESCE(a.published_ts, a.updated_ms / 1000) DESC, a.id DESC"
    };

    let sql = format!(
        "SELECT a.id
         FROM articles_fts f
         JOIN articles a ON a.id = f.rowid
         WHERE articles_fts MATCH ?1
           AND (?2 IS NULL OR a.publisher_id = ?2)
           AND (?3 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) >= ?3)
           AND (?4 IS NULL OR COALESCE(a.published_ts, a.updated_ms / 1000) < ?4)
           {state_clause}
         {order_clause}
         LIMIT ?6 OFFSET ?7"
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let hit_ids: Vec<i64> = stmt
        .query_map(
            params![
                match_expr,
                pub_filter,
                q.after,
                q.before,
                state_filter,
                limit as i64,
                offset as i64
            ],
            |r| r.get(0),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let hits = hydrate_article_hits_batch(db, &hit_ids, &q.text)?;
    let next_offset = offset + hits.len();
    let next_cursor = (next_offset < total && !hits.is_empty()).then(|| next_offset.to_string());

    Ok(ArticleSearchResponse {
        total,
        hits,
        next_cursor,
        state_counts,
    })
}

/// Fast ordinal lookup built purely from small metadata tables (`contacts`, `room_stats`,
/// `room_members`) without scanning the multi-million-row `messages` table.
pub fn load_ord_maps_fast(db: &ArchiveDb) -> Result<OrdMaps> {
    let mut room_map = HashMap::new();
    let mut sender_map = HashMap::new();
    if let Ok(mut stmt) = db.conn().prepare("SELECT handle FROM contacts") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(handle) = r.get::<_, String>(0) {
                    let ord = stable_ord(&handle);
                    room_map.entry(ord).or_insert_with(|| handle.clone());
                    sender_map.entry(ord).or_insert(handle);
                }
            }
        }
    }
    if let Ok(mut stmt) = db.conn().prepare("SELECT room_id FROM room_stats") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(room) = r.get::<_, String>(0) {
                    let ord = stable_ord(&room);
                    room_map.entry(ord).or_insert_with(|| room.clone());
                    sender_map.entry(ord).or_insert(room);
                }
            }
        }
    }
    if let Ok(mut stmt) = db.conn().prepare("SELECT DISTINCT member_id FROM room_members") {
        if let Ok(mut rows) = stmt.query([]) {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(member) = r.get::<_, String>(0) {
                    sender_map.entry(stable_ord(&member)).or_insert(member);
                }
            }
        }
    }
    Ok(OrdMaps {
        room_map,
        sender_map,
        is_complete: false,
    })
}

/// Complete ordinal lookup including a fallback scan over `messages` for any handles absent
/// from `contacts` / `room_stats` / `room_members`.
pub fn load_ord_maps_full(db: &ArchiveDb) -> Result<OrdMaps> {
    let mut maps = load_ord_maps_fast(db)?;
    {
        // Loose index scan over `idx_messages_timeline(room_id, ...)` so distinct room lookup
        // runs in O(distinct_rooms * log N) milliseconds even on 10M+ message tables.
        let mut stmt = db.conn().prepare(
            "WITH RECURSIVE rooms(room_id) AS (
                 SELECT MIN(room_id) FROM messages
                 UNION ALL
                 SELECT (SELECT MIN(room_id) FROM messages WHERE room_id > rooms.room_id)
                 FROM rooms
                 WHERE rooms.room_id IS NOT NULL
             )
             SELECT room_id FROM rooms WHERE room_id IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let room: String = r.get(0)?;
            maps.room_map.entry(stable_ord(&room)).or_insert(room);
        }
    }
    {
        // Loose index scan over `idx_messages_sender_ts(sender, sent_ts)` so distinct sender
        // lookup runs in O(distinct_senders * log N) instead of scanning every message row.
        let mut stmt = db.conn().prepare(
            "WITH RECURSIVE senders(sender) AS (
                 SELECT MIN(sender) FROM messages
                 UNION ALL
                 SELECT (SELECT MIN(sender) FROM messages WHERE sender > senders.sender)
                 FROM senders
                 WHERE senders.sender IS NOT NULL
             )
             SELECT sender FROM senders WHERE sender IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let sender: String = r.get(0)?;
            maps.sender_map.entry(stable_ord(&sender)).or_insert(sender);
        }
    }
    maps.is_complete = true;
    Ok(maps)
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

fn load_message_docs_by_ids(db: &ArchiveDb, ids: &[i64]) -> Result<HashMap<i64, Document>> {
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

struct MsgHydrateRow {
    msg_key: String,
    room_id: String,
    sender: String,
    sent_ts: i64,
    recalled: i64,
    text: String,
    fwd_json: Option<String>,
    note: Option<String>,
}

fn hydrate_message_hits_batch(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
    kind_filter: Option<&str>,
) -> Result<Vec<MessageHit>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows_by_id: HashMap<i64, MsgHydrateRow> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, msg_key, room_id, sender, sent_ts, recalled, text, forwarded_json, note
             FROM messages WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            rows_by_id.insert(
                id,
                MsgHydrateRow {
                    msg_key: r.get(1)?,
                    room_id: r.get(2)?,
                    sender: r.get(3)?,
                    sent_ts: r.get(4)?,
                    recalled: r.get(5)?,
                    text: r.get(6)?,
                    fwd_json: r.get(7)?,
                    note: r.get(8)?,
                },
            );
        }
    }
    let mut atts_by_msg = db.attachments_for_messages(ids)?;
    let allow = |k: &str| kind_filter.is_none() || kind_filter == Some(k);
    let mut hits = Vec::with_capacity(ids.len());

    for &id in ids {
        let Some(MsgHydrateRow {
            msg_key,
            room_id,
            sender,
            sent_ts,
            recalled,
            text,
            fwd_json,
            note,
        }) = rows_by_id.remove(&id)
        else {
            continue;
        };

        let mut snippets = Vec::new();
        let mut hit_attachment: Option<SearchHitAttachment> = None;
        let mut forward_title: Option<String> = None;

        if allow("body") {
            if !text.is_empty() {
                let spans = lexical::spans(&text, query_text).unwrap_or_default();
                if !spans.is_empty() || query_text.trim().is_empty() {
                    snippets.push(Snippet {
                        kind: "body".into(),
                        text: text.clone(),
                        spans,
                        offset_ms: None,
                    });
                }
            }
            if let Some(n) = note.filter(|s| !s.is_empty()) {
                let spans = lexical::spans(&n, query_text).unwrap_or_default();
                if !spans.is_empty() {
                    snippets.push(Snippet {
                        kind: "note".into(),
                        text: n,
                        spans,
                        offset_ms: None,
                    });
                }
            }
        }
        if allow("forward") {
            if let Some(fj) = &fwd_json {
                for piece in extract_forwarded_texts(fj) {
                    let spans = lexical::spans(&piece, query_text).unwrap_or_default();
                    if !spans.is_empty() {
                        if forward_title.is_none() {
                            forward_title = extract_forward_title(fj, &text);
                        }
                        snippets.push(Snippet {
                            kind: "forward".into(),
                            text: piece,
                            spans,
                            offset_ms: None,
                        });
                    }
                }
            }
        }
        for att in atts_by_msg.remove(&id).unwrap_or_default() {
            let to_hit_att = |a: &crate::db::AttachmentRow| SearchHitAttachment {
                blob_sha256: a.blob_sha256.clone(),
                thumb_sha256: a.thumb_sha256.clone(),
                filename: a.filename.clone(),
                size_bytes: a.bytes,
                mime: a.mime.clone(),
                width: a.width,
                height: a.height,
                blob_ref_count: None,
            };
            if allow("ocr") {
                if let Some(ocr) = att.ocr_text.as_deref().filter(|s| !s.is_empty()) {
                    let spans = lexical::spans(ocr, query_text).unwrap_or_default();
                    if !spans.is_empty() {
                        if hit_attachment.is_none() {
                            hit_attachment = Some(to_hit_att(&att));
                        }
                        snippets.push(Snippet {
                            kind: "ocr".into(),
                            text: ocr.to_string(),
                            spans,
                            offset_ms: None,
                        });
                    }
                }
            }
            if allow("voice") {
                if let Some(tr) = att.transcript_text.as_deref().filter(|s| !s.is_empty()) {
                    let spans = lexical::spans(tr, query_text).unwrap_or_default();
                    if !spans.is_empty() {
                        let offset_ms = find_voice_segment_offset(
                            att.transcript_segments_json.as_deref(),
                            query_text,
                        );
                        snippets.push(Snippet {
                            kind: "voice".into(),
                            text: tr.to_string(),
                            spans,
                            offset_ms,
                        });
                    }
                }
            }
            if allow("file") {
                if let Some(fname) = att.filename.as_deref().filter(|s| !s.is_empty()) {
                    let spans = lexical::spans(fname, query_text).unwrap_or_default();
                    if !spans.is_empty() {
                        if hit_attachment.is_none() {
                            hit_attachment = Some(to_hit_att(&att));
                        }
                        snippets.push(Snippet {
                            kind: "file".into(),
                            text: fname.to_string(),
                            spans,
                            offset_ms: None,
                        });
                    }
                }
            }
        }
        if snippets.is_empty() && !text.is_empty() {
            snippets.push(Snippet {
                kind: "body".into(),
                text,
                spans: vec![],
                offset_ms: None,
            });
        }

        hits.push(MessageHit {
            id,
            msg_key,
            room_id,
            sender,
            sent_ts,
            recalled: recalled != 0,
            snippets,
            attachment: hit_attachment,
            forward_title,
        });
    }

    populate_hit_blob_ref_counts(db, &mut hits);
    Ok(hits)
}

pub(crate) fn populate_hit_blob_ref_counts(db: &ArchiveDb, hits: &mut [MessageHit]) {
    let shas: Vec<String> = hits
        .iter()
        .filter_map(|h| h.attachment.as_ref()?.blob_sha256.clone())
        .collect();
    if shas.is_empty() {
        return;
    }
    if let Ok(counts) = db.blob_ref_counts_batch(&shas) {
        for h in hits {
            if let Some(att) = h.attachment.as_mut() {
                if let Some(sha) = att.blob_sha256.as_deref() {
                    if let Some(&cnt) = counts.get(sha) {
                        att.blob_ref_count = Some(cnt);
                    }
                }
            }
        }
    }
}

fn find_voice_segment_offset(segments_json: Option<&str>, query_text: &str) -> Option<i64> {
    let raw = segments_json?;
    let segs: Vec<serde_json::Value> = serde_json::from_str(raw).ok()?;
    for seg in segs {
        let seg_text = seg.get("text").and_then(|v| v.as_str()).unwrap_or("");
        if !seg_text.is_empty()
            && lexical::spans(seg_text, query_text)
                .map(|sp| !sp.is_empty())
                .unwrap_or(false)
        {
            if let Some(ms) = seg.get("start_ms").and_then(|v| v.as_i64()) {
                return Some(ms);
            }
        }
    }
    None
}

fn extract_forward_title(fwd_json: &str, fallback_text: &str) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(fwd_json) {
        if let Some(title) = val
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(title.to_string());
        }
    }
    let first_line = fallback_text.lines().next().map(str::trim).unwrap_or("");
    if !first_line.is_empty() {
        Some(first_line.to_string())
    } else {
        None
    }
}

fn verify_and_hydrate_same_image(
    db: &ArchiveDb,
    id: i64,
    query_text: &str,
) -> Result<Option<(MessageHit, String)>> {
    let atts = db.attachments_for_message(id)?;
    let mut matching_snippets = Vec::new();
    let mut hit_attachment: Option<SearchHitAttachment> = None;
    for att in atts {
        if let Some(ocr) = att.ocr_text.as_deref().filter(|s| !s.is_empty()) {
            let spans = lexical::passage_spans(ocr, query_text, true)?;
            if !spans.is_empty() {
                if hit_attachment.is_none() {
                    hit_attachment = Some(SearchHitAttachment {
                        blob_sha256: att.blob_sha256.clone(),
                        thumb_sha256: att.thumb_sha256.clone(),
                        filename: att.filename.clone(),
                        size_bytes: att.bytes,
                        mime: att.mime.clone(),
                        width: att.width,
                        height: att.height,
                        blob_ref_count: None,
                    });
                }
                matching_snippets.push(Snippet {
                    kind: "ocr".into(),
                    text: ocr.to_string(),
                    spans,
                    offset_ms: None,
                });
            }
        }
    }
    if matching_snippets.is_empty() {
        return Ok(None);
    }
    let row: Option<(String, String, String, i64, i64)> = db
        .conn()
        .query_row(
            "SELECT msg_key, room_id, sender, sent_ts, recalled FROM messages WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((msg_key, room_id, sender, sent_ts, recalled)) = row else {
        return Ok(None);
    };
    let hit = MessageHit {
        id,
        msg_key,
        room_id: room_id.clone(),
        sender,
        sent_ts,
        recalled: recalled != 0,
        snippets: matching_snippets,
        attachment: hit_attachment,
        forward_title: None,
    };
    Ok(Some((hit, room_id)))
}

struct ArtHydrateRow {
    canonical_key: String,
    publisher_id: String,
    publisher_name: Option<String>,
    title: Option<String>,
    published_ts: Option<i64>,
    capture_state: String,
    body: String,
}

fn hydrate_article_hits_batch(
    db: &ArchiveDb,
    ids: &[i64],
    query_text: &str,
) -> Result<Vec<ArticleHit>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows_by_id: HashMap<i64, ArtHydrateRow> = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, canonical_key, publisher_id, publisher_name, title, published_ts,
                    capture_state, body_text
             FROM articles WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            rows_by_id.insert(
                id,
                ArtHydrateRow {
                    canonical_key: r.get(1)?,
                    publisher_id: r.get(2)?,
                    publisher_name: r.get(3)?,
                    title: r.get(4)?,
                    published_ts: r.get(5)?,
                    capture_state: r.get(6)?,
                    body: r.get(7)?,
                },
            );
        }
    }

    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        let Some(ArtHydrateRow {
            canonical_key,
            publisher_id,
            publisher_name,
            title,
            published_ts,
            capture_state,
            body,
        }) = rows_by_id.remove(&id)
        else {
            continue;
        };

        let mut snippets = Vec::new();
        if let Some(t) = &title {
            let spans = lexical::spans(t, query_text).unwrap_or_default();
            if !spans.is_empty() {
                snippets.push(Snippet {
                    kind: "title".into(),
                    text: t.clone(),
                    spans,
                    offset_ms: None,
                });
            }
        }
        if !body.is_empty() {
            let spans = lexical::spans(&body, query_text).unwrap_or_default();
            if !spans.is_empty() {
                // Return bounded excerpt around first match.
                let (s0, e0) = spans[0];
                let start = floor_char_boundary(&body, s0.saturating_sub(80));
                let end = ceil_char_boundary(&body, (e0 + 160).min(body.len()));
                let slice = body[start..end].to_string();
                let adj_spans: Vec<(usize, usize)> = spans
                    .into_iter()
                    .filter(|&(a, b)| a >= start && b <= end)
                    .map(|(a, b)| (a - start, b - start))
                    .collect();
                snippets.push(Snippet {
                    kind: "body".into(),
                    text: slice,
                    spans: adj_spans,
                    offset_ms: None,
                });
            }
        }
        out.push(ArticleHit {
            id,
            canonical_key,
            publisher_id,
            publisher_name,
            title,
            published_ts,
            capture_state,
            snippets,
        });
    }
    Ok(out)
}

fn execute_moment_search_fts(
    db: &ArchiveDb,
    q: &MomentSearchQuery,
) -> Result<MomentSearchResponse> {
    let limit = if q.limit == 0 { 30 } else { q.limit };
    let offset: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.parse::<usize>().ok())
        .unwrap_or(0);
    let author_filter = q
        .author
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let match_expr = lexical::fts5_compile_match_expr(
        &q.text,
        None,
        &["body_pair", "comment_pair"],
        &["body_unit", "comment_unit"],
    )?;

    let total: usize = db
        .conn()
        .query_row(
            "SELECT COUNT(*)
             FROM moments_fts f
             JOIN moments m ON m.id = f.rowid
             WHERE moments_fts MATCH ?1
               AND (?2 IS NULL OR m.author = ?2)
               AND (?3 IS NULL OR m.posted_ts >= ?3)
               AND (?4 IS NULL OR m.posted_ts < ?4)",
            params![match_expr, author_filter, q.after, q.before],
            |r| r.get::<_, i64>(0),
        )?
        .max(0) as usize;

    if total == 0 || offset >= total {
        return Ok(MomentSearchResponse {
            total,
            hits: Vec::new(),
            next_cursor: None,
        });
    }

    let mut stmt = db.conn().prepare(
        "SELECT m.id, m.tid, m.author,
                COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                m.media_json, m.likes_json, m.comments_json, m.note,
                (SELECT NULLIF(json_group_array(tag ORDER BY tag), '[]') FROM entity_tags
                 WHERE entity_kind = 'moment' AND entity_id = m.id)
         FROM moments_fts f
         JOIN moments m ON m.id = f.rowid
         LEFT JOIN contacts c ON c.handle = m.author
         WHERE moments_fts MATCH ?1
           AND (?2 IS NULL OR m.author = ?2)
           AND (?3 IS NULL OR m.posted_ts >= ?3)
           AND (?4 IS NULL OR m.posted_ts < ?4)
         ORDER BY m.posted_ts DESC, m.id DESC
         LIMIT ?5 OFFSET ?6",
    )?;
    let hits: Vec<crate::db::MomentRow> = stmt
        .query_map(
            params![
                match_expr,
                author_filter,
                q.after,
                q.before,
                limit as i64,
                offset as i64
            ],
            |r| {
                Ok(crate::db::MomentRow {
                    id: r.get(0)?,
                    tid: r.get(1)?,
                    author: r.get(2)?,
                    author_name: r.get(3)?,
                    author_avatar: r.get(4)?,
                    posted_ts: r.get(5)?,
                    text: r.get(6)?,
                    location: r.get(7)?,
                    link_title: r.get(8)?,
                    link_url: r.get(9)?,
                    media_json: r.get(10)?,
                    likes_json: r.get(11)?,
                    comments_json: r.get(12)?,
                    note: r.get(13)?,
                    tags_json: r.get(14)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let next_offset = offset + hits.len();
    let next_cursor = (next_offset < total && !hits.is_empty()).then(|| next_offset.to_string());

    Ok(MomentSearchResponse {
        total,
        hits,
        next_cursor,
    })
}

fn extract_forwarded_texts(json_str: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
        collect_json_texts(&val, &mut out);
    }
    out
}

fn collect_json_texts(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_texts(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["text", "title", "desc", "summary"] {
                if let Some(serde_json::Value::String(s)) = map.get(key) {
                    out.push(s.clone());
                }
            }
            for key in ["items", "children", "forwarded"] {
                if let Some(sub) = map.get(key) {
                    collect_json_texts(sub, out);
                }
            }
        }
        _ => {}
    }
}

fn atomic_swap_symlink(link: &Path, target: &Path) -> Result<()> {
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
        bail!("atomic symlink swap requires a Unix platform");
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{IngestRecord, MessageInput};

    fn message(id: i64, text: &str) -> IngestRecord {
        IngestRecord::Message(MessageInput {
            msg_key: format!("srv:room:{id}"),
            source_key: None,
            room_id: "room".into(),
            sender: "alice".into(),
            server_id: Some(id),
            msg_type: 1,
            sub_type: 0,
            sent_ts: id,
            sort_seq: id,
            outgoing: false,
            recalled: false,
            text: text.into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })
    }

    fn hit_count(db: &ArchiveDb, text: &str) -> Result<usize> {
        Ok(search_messages(
            db,
            &MessageSearchQuery {
                text: text.into(),
                skip_facets: true,
                ..Default::default()
            },
        )?
        .total)
    }

    #[test]
    fn routine_sync_leaves_larger_merges_for_explicit_maintenance() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        for batch in 0..32 {
            let records: Vec<_> = (1..=40)
                .map(|n| message(batch * 40 + n, "compaction probe"))
                .collect();
            db.ingest_batch(&records)?;
            assert_eq!(sync_dirty(&db)?, 40);
        }
        assert!(!has_pending_messages(&db)?);
        let index = resolve_active_dir(db.paths())?.join("messages");
        let segment_count = || -> Result<usize> {
            Ok(tantivy::Index::open_in_dir(&index)?.searchable_segment_metas()?.len())
        };
        let epoch = &db.meta().archive_uid;
        let sequence = LexicalReadOnly::open(&index, epoch)?.seq();
        assert_eq!(segment_count()?, 32);
        assert_eq!(hit_count(&db, "compaction")?, 1_280);
        assert_eq!(compact_message_index(&db)?, 32);
        assert_eq!(segment_count()?, 1);
        assert_eq!(LexicalReadOnly::open(&index, epoch)?.seq(), sequence);
        assert_eq!(hit_count(&db, "compaction")?, 1_280);
        assert_eq!(compact_message_index(&db)?, 0);
        Ok(())
    }

    #[test]
    fn appends_use_one_cursor_and_replay_after_a_committed_index_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "alpha"), message(2, "beta")])?;
        db.ingest_batch(&[message(3, "gamma")])?;
        let dirty: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM index_dirty", [], |r| r.get(0))?;
        let first: i64 = db
            .conn()
            .query_row("SELECT first_id FROM index_append", [], |r| r.get(0))?;
        assert_eq!((dirty, first), (0, 1));
        db.set_annotation("message", 1, None, Some(&["blue".into()]))?;
        assert_eq!(db.status_summary()?.index_dirty, 3);

        let target = ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
        {
            let mut idx =
                Lexical::open_incremental(&target.join("messages"), &db.meta().archive_uid)?;
            let docs = load_message_docs_by_ids(&db, &[1])?;
            // Simulate interruption after the first index commit but before the SQLite cursor update.
            idx.apply(std::slice::from_ref(&docs[&1]), &[], 1)?;
        }
        drop(db);
        let db = ArchiveDb::open(dir.path())?;
        assert!(has_pending_messages(&db)?);
        assert_eq!(sync_dirty(&db)?, 3);
        assert_eq!(hit_count(&db, "alpha")?, 1);
        assert_eq!(hit_count(&db, "blue")?, 1);
        assert_eq!(hit_count(&db, "gamma")?, 1);
        assert!(!has_pending_messages(&db)?);
        Ok(())
    }

    #[test]
    fn appended_messages_survive_rowid_reuse_and_staged_rebuild() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "discarded")])?;
        sync_dirty(&db)?;
        db.purge_record("message", 1, false, false)?;
        db.ingest_batch(&[message(2, "replacement")])?;
        // SQLite reuses the deleted maximum ID; process its earlier delete and append together.
        assert_eq!(db.get_message_by_id(1)?.unwrap().server_id, Some(2));
        assert_eq!(sync_dirty(&db)?, 1);
        assert_eq!(hit_count(&db, "discarded")?, 0);
        assert_eq!(hit_count(&db, "replacement")?, 1);
        let session = rebuild_begin(&db)?;
        drop(db);

        let stage = session.stage()?;
        let mut db = ArchiveDb::open(dir.path())?;
        db.ingest_batch(&[message(3, "arrived")])?;
        // The live flush clears its cursor while the staged index is still waiting to publish.
        sync_dirty(&db)?;
        let report = rebuild_finalize_commit(&db, stage)?;
        assert_eq!(report.messages_indexed, 2);
        assert_eq!(hit_count(&db, "arrived")?, 1);
        assert!(!has_pending_messages(&db)?);
        Ok(())
    }

    #[test]
    fn staged_rebuild_preserves_deletes_already_published_to_live_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[
            message(1, "purgeprobe"),
            message(2, "pendingpurge"),
            message(3, "keep"),
        ])?;
        sync_dirty(&db)?;
        let stage = rebuild_begin(&db)?.stage()?;

        db.purge_record("message", 1, true, false)?;
        sync_dirty(&db)?;
        assert_eq!(hit_count(&db, "purgeprobe")?, 0);
        assert!(!has_pending_messages(&db)?);
        db.purge_record("message", 2, true, false)?;
        assert!(has_pending_messages(&db)?);

        assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 1);
        assert_eq!(hit_count(&db, "purgeprobe")?, 0);
        assert_eq!(hit_count(&db, "pendingpurge")?, 0);
        assert_eq!(hit_count(&db, "keep")?, 1);
        assert!(!has_pending_messages(&db)?);
        Ok(())
    }

    #[test]
    fn staged_rebuild_replays_enrichment_without_a_message_timestamp_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.conn().execute_batch(
            "INSERT INTO messages (id, msg_key, room_id, sender, msg_type, sent_ts,
                                   sort_seq, raw_json, updated_ms)
             VALUES (1, 'sample', 'room', 'sender', 34, 1, 1, '', 1);
             INSERT INTO blobs (sha256, bytes, transcript_text, first_seen_ms)
             VALUES ('blob', 1, 'original', 1);
             INSERT INTO message_attachments (message_id, slot, role, blob_sha256)
             VALUES (1, 'voice', 'voice', 'blob');",
        )?;
        rebuild(&db)?;
        let stage = rebuild_begin(&db)?.stage()?;

        assert_eq!(
            db.update_blob_enrichment("blob", None, Some("revised"), None, None)?,
            1
        );
        sync_dirty(&db)?;
        assert!(!has_pending_messages(&db)?);
        assert_eq!(hit_count(&db, "revised")?, 1);

        assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 1);
        assert_eq!(hit_count(&db, "original")?, 0);
        assert_eq!(hit_count(&db, "revised")?, 1);
        Ok(())
    }

    #[test]
    fn staged_rebuild_replays_appends_into_gaps_below_the_scan_frontier() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "keep"), message(2, "gap"), message(3, "tail")])?;
        db.purge_record("message", 2, true, false)?;
        sync_dirty(&db)?;
        let stage = rebuild_begin(&db)?.stage()?;

        db.purge_record("message", 3, true, false)?;
        sync_dirty(&db)?;
        db.ingest_batch(&[message(4, "replacement")])?;
        assert_eq!(db.get_message_by_id(2)?.unwrap().server_id, Some(4));
        sync_dirty(&db)?;
        assert!(!has_pending_messages(&db)?);

        assert_eq!(rebuild_finalize_commit(&db, stage)?.messages_indexed, 2);
        assert_eq!(hit_count(&db, "replacement")?, 1);
        assert_eq!(hit_count(&db, "tail")?, 0);
        Ok(())
    }

    #[test]
    fn abandoned_rebuild_releases_its_lease_and_live_flush_discards_tracking() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "keep"), message(2, "discard")])?;
        sync_dirty(&db)?;
        let stage = rebuild_begin(&db)?.stage()?;
        let staging = stage.0.staging.path().to_path_buf();
        assert!(rebuild_begin(&db).is_err());
        assert!(rebuild(&db).is_err());
        db.purge_record("message", 2, true, false)?;
        sync_dirty(&db)?;
        assert_eq!(live_rebuild_through(&db)?, Some(2));

        drop(stage);
        assert!(!staging.exists());
        db.set_annotation("message", 1, Some(Some("change")), None)?;
        assert_eq!(sync_dirty(&db)?, 1);
        let tracking_rows: i64 = db.conn().query_row(
            "SELECT (SELECT COUNT(*) FROM index_rebuild) + (SELECT COUNT(*) FROM index_rebuild_changes)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(tracking_rows, 0);
        assert_eq!(hit_count(&db, "change")?, 1);
        assert_eq!(
            rebuild_finalize_commit(&db, rebuild_begin(&db)?.stage()?)?.messages_indexed,
            1
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rebuild_retry_reclaims_abandoned_generations_before_staging() -> Result<()> {
        use std::{os::unix::process::ExitStatusExt, process::Command};

        const ROOT: &str = "WX_DB_TEST_INTERRUPTED_REBUILD_ROOT";
        const PUBLISHED: &str = "WX_DB_TEST_INTERRUPTED_REBUILD_PUBLISHED";
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            let session = rebuild_begin(&ArchiveDb::open(&root)?)?;
            let staged = session.stage()?;
            let staging = staged.0.staging.path();
            fs::write(
                root.join("interrupted-generation"),
                staging.file_name().unwrap().to_string_lossy().as_bytes(),
            )?;
            let db = ArchiveDb::open(&root)?;
            if std::env::var_os(PUBLISHED).is_some() {
                // Stop after the atomic switch but before clearing queues and old generations.
                // Use an absolute target to exercise both forms of the active link.
                atomic_swap_symlink(&db.paths().tantivy_link(), staging)?;
            }
            Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()?;
            bail!("test process was not killed");
        }

        for published in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut db = ArchiveDb::init(dir.path(), "owner")?;
            db.ingest_batch(&[message(1, "visible")])?;
            sync_dirty(&db)?;
            let original = resolve_active_dir(db.paths())?;
            let unrelated = db.paths().views_dir().join("unrelated");
            fs::create_dir(&unrelated)?;
            db.ingest_batch(&[message(2, "queued")])?;
            drop(db);

            let mut child = Command::new(std::env::current_exe()?);
            child.args([
                "--exact",
                "search::tests::rebuild_retry_reclaims_abandoned_generations_before_staging",
            ]);
            child.env(ROOT, dir.path()).env_remove(PUBLISHED);
            if published {
                child.env(PUBLISHED, "1");
            }
            assert_eq!(child.status()?.signal(), Some(9));

            let db = ArchiveDb::open(dir.path())?;
            let active = resolve_active_dir(db.paths())?;
            assert_eq!(active != original, published);
            let generation = fs::read_to_string(dir.path().join("interrupted-generation"))?;
            let staged = db.paths().views_dir().join(generation);
            let stale = if published { original } else { staged };
            assert!(stale.join("messages/meta.json").is_file());
            assert_eq!(hit_count(&db, "visible")?, 1);
            assert!(has_pending_messages(&db)?);

            let retry = rebuild_begin(&db)?;
            assert!(
                !stale.exists(),
                "unreferenced generation survived retry setup"
            );
            assert_eq!(resolve_active_dir(db.paths())?, active);
            assert!(unrelated.is_dir());
            assert_eq!(hit_count(&db, "visible")?, 1);
            assert_eq!(hit_count(&db, "queued")?, usize::from(published));
            assert!(has_pending_messages(&db)?);
            assert_eq!(
                rebuild_finalize_commit(&db, retry.stage()?)?.messages_indexed,
                2
            );
            assert_eq!(hit_count(&db, "visible")?, 1);
            assert_eq!(hit_count(&db, "queued")?, 1);
            assert!(!has_pending_messages(&db)?);
        }
        Ok(())
    }

    #[test]
    fn rebuild_lock_free_streams_readonly_and_swaps_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let mut db = ArchiveDb::init(dir.path(), "owner")?;
            db.ingest_batch(&[message(1, "lock_free_rebuild_probe")])?;
        }

        let rep = rebuild_lock_free(dir.path())?;
        assert_eq!(rep.messages_indexed, 1);

        let ro = ArchiveDb::open_readonly(dir.path())?;
        let dirty_left: i64 =
            ro.conn()
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(dirty_left, 0);

        let reader = SearchReader::open(ro.paths(), &ro.meta().archive_uid)?;
        let res = reader.search_messages(
            &ro,
            &MessageSearchQuery {
                text: "lock_free_rebuild_probe".into(),
                limit: 10,
                ..Default::default()
            },
        )?;
        assert_eq!(res.total, 1);
        Ok(())
    }

    #[test]
    fn publish_rebuild_retains_superseded_generation_until_next_rebuild() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "owner")?;
        db.ingest_batch(&[message(1, "generation_probe")])?;
        sync_dirty(&db)?;
        let gen1 = fs::canonicalize(resolve_active_dir(db.paths())?)?;

        let stage = rebuild_begin(&db)?.stage()?;
        // Simulate an older stale generation created before publication.
        let stale = db.paths().views_dir().join("tantivy-stale-old");
        fs::create_dir_all(&stale)?;

        rebuild_finalize_commit(&db, stage)?;
        let gen2 = fs::canonicalize(resolve_active_dir(db.paths())?)?;
        assert_ne!(gen1, gen2);
        // The older stale generation is removed, while the just-superseded generation stays openable
        // for concurrent readers that resolved the symlink right before the swap.
        assert!(!stale.exists());
        assert!(gen1.is_dir());
        let old_reader = LexicalReadOnly::open(&gen1.join("messages"), &db.meta().archive_uid)?;
        assert_eq!(old_reader.num_docs(), 1);
        drop(old_reader);

        // The next rebuild reclaims the retained superseded generation before staging.
        let next = rebuild_begin(&db)?;
        assert!(!gen1.exists());
        assert!(gen2.is_dir());
        rebuild_finalize_commit(&db, next.stage()?)?;
        assert!(gen2.is_dir());
        Ok(())
    }
}
