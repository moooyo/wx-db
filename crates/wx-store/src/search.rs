//! Unified Tantivy search index wrapper over `views/tantivy -> tantivy-<ts>/`.
//!
//! Stores `messages/` and `articles/` sub-indexes inside a single atomically-swapped
//! symlink target, draining `archive.db`'s `index_dirty` queue incrementally.
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    db::{now_ms, ArchiveDb, ArchivePaths},
    lexical::{
        self, Document, Lexical, LexicalReadOnly, Passage, Query, FACET_MONTH, FACET_NONE,
        FACET_ROOM, FACET_SENDER,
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
pub struct Snippet {
    pub kind: String,
    pub text: String,
    pub spans: Vec<(usize, usize)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHitAttachment {
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: Option<i64>,
    pub mime: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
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
pub struct StructuredFacets {
    pub room: BTreeMap<String, usize>,
    pub sender: BTreeMap<String, usize>,
    pub kind: BTreeMap<String, usize>,
    pub month: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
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
pub fn ensure_index_dir(paths: &ArchivePaths, epoch: &str) -> Result<PathBuf> {
    let link = paths.tantivy_link();
    if let Ok(target) = resolve_active_dir(paths) {
        if target.join("messages").is_dir() && target.join("articles").is_dir() {
            if !target.join("moments").is_dir() {
                fs::create_dir_all(target.join("moments"))?;
                let _ = Lexical::open_incremental(&target.join("moments"), epoch)?;
            }
            return Ok(target);
        }
    }
    fs::create_dir_all(paths.views_dir())?;
    let dir_name = format!("tantivy-{}", now_ms());
    let dir = paths.views_dir().join(&dir_name);
    fs::create_dir_all(dir.join("messages"))?;
    fs::create_dir_all(dir.join("articles"))?;
    fs::create_dir_all(dir.join("moments"))?;
    let _ = Lexical::open_incremental(&dir.join("messages"), epoch)?;
    let _ = Lexical::open_incremental(&dir.join("articles"), epoch)?;
    let _ = Lexical::open_incremental(&dir.join("moments"), epoch)?;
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

/// Drain all rows from `index_dirty` into Tantivy incrementally in bounded chunks (caller holds `write.lock`),
/// running full multi-band segment compaction.
pub fn sync_dirty(db: &ArchiveDb) -> Result<usize> {
    sync_dirty_opts(db, true)
}

/// Drain all rows from `index_dirty` into Tantivy using a lightweight single-thread incremental
/// writer (15 MiB heap, no `IndexReader` open/reload). When `run_heavy_compaction` is false,
/// only Band 0 tiny-segment compaction runs so synchronous HTTP flushes stay fast.
pub fn sync_dirty_opts(db: &ArchiveDb, run_heavy_compaction: bool) -> Result<usize> {
    let epoch = &db.meta().archive_uid;
    let dir = ensure_index_dir(db.paths(), epoch)?;
    sync_dirty_into_dir(db, &dir, run_heavy_compaction)
}

fn sync_dirty_into_dir(db: &ArchiveDb, dir: &Path, run_heavy_compaction: bool) -> Result<usize> {
    let epoch = &db.meta().archive_uid;
    let mut total_processed = 0usize;

    loop {
        let dirty: Vec<(String, i64, String)> = {
            let mut stmt = db.conn().prepare(
                "SELECT entity_kind, entity_id, op FROM index_dirty
                 ORDER BY entity_kind, entity_id
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map([INDEX_CHUNK_SIZE as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        if dirty.is_empty() {
            break;
        }

        let mut msg_upsert_ids = Vec::new();
        let mut msg_deletes = Vec::new();
        let mut art_upsert_ids = Vec::new();
        let mut art_deletes = Vec::new();
        let mut mom_upsert_ids = Vec::new();
        let mut mom_deletes = Vec::new();

        for (kind, id, op) in &dirty {
            match (kind.as_str(), op.as_str()) {
                ("message", "delete") => msg_deletes.push(*id as u64),
                ("message", _) => msg_upsert_ids.push(*id),
                ("article", "delete") => art_deletes.push(*id as u64),
                ("article", _) => art_upsert_ids.push(*id),
                ("moment", "delete") => mom_deletes.push(*id as u64),
                ("moment", _) => mom_upsert_ids.push(*id),
                _ => {}
            }
        }

        let mut msg_upserts = Vec::with_capacity(msg_upsert_ids.len());
        if !msg_upsert_ids.is_empty() {
            let mut loaded = load_message_docs_by_ids(db, &msg_upsert_ids)?;
            for id in msg_upsert_ids {
                if let Some(doc) = loaded.remove(&id) {
                    msg_upserts.push(doc);
                } else {
                    msg_deletes.push(id as u64);
                }
            }
        }

        let mut art_upserts = Vec::with_capacity(art_upsert_ids.len());
        if !art_upsert_ids.is_empty() {
            let mut loaded = load_article_docs_by_ids(db, &art_upsert_ids)?;
            for id in art_upsert_ids {
                if let Some(doc) = loaded.remove(&id) {
                    art_upserts.push(doc);
                } else {
                    art_deletes.push(id as u64);
                }
            }
        }

        let mut mom_upserts = Vec::with_capacity(mom_upsert_ids.len());
        if !mom_upsert_ids.is_empty() {
            let mut loaded = load_moment_docs_by_ids(db, &mom_upsert_ids)?;
            for id in mom_upsert_ids {
                if let Some(doc) = loaded.remove(&id) {
                    mom_upserts.push(doc);
                } else {
                    mom_deletes.push(id as u64);
                }
            }
        }

        if !msg_upserts.is_empty() || !msg_deletes.is_empty() {
            let mut idx = Lexical::open_incremental(&dir.join("messages"), epoch)?;
            let next_seq = idx.seq() + 1;
            idx.apply(&msg_upserts, &msg_deletes, next_seq)?;
            let _ = idx.compact_small_segments(run_heavy_compaction)?;
        }
        if !art_upserts.is_empty() || !art_deletes.is_empty() {
            let mut idx = Lexical::open_incremental(&dir.join("articles"), epoch)?;
            let next_seq = idx.seq() + 1;
            idx.apply(&art_upserts, &art_deletes, next_seq)?;
            let _ = idx.compact_small_segments(run_heavy_compaction)?;
        }
        if !mom_upserts.is_empty() || !mom_deletes.is_empty() {
            let mut idx = Lexical::open_incremental(&dir.join("moments"), epoch)?;
            let next_seq = idx.seq() + 1;
            idx.apply(&mom_upserts, &mom_deletes, next_seq)?;
            let _ = idx.compact_small_segments(run_heavy_compaction)?;
        }

        // Remove processed chunk inside a single transaction.
        let tx = db.conn().unchecked_transaction()?;
        {
            let mut del =
                tx.prepare("DELETE FROM index_dirty WHERE entity_kind = ?1 AND entity_id = ?2")?;
            for (kind, id, _) in &dirty {
                del.execute(params![kind, id])?;
            }
        }
        tx.commit()?;
        total_processed += dirty.len();
    }

    Ok(total_processed)
}

/// Full offline rebuild into `views/tantivy-<ts>/` using bounded keyset-paginated streaming
/// (constant RAM even at 10M+ messages), verify counts, atomically swap `views/tantivy`
/// symlink, and remove superseded `views/tantivy-*` directories.
pub fn rebuild(db: &ArchiveDb) -> Result<RebuildReport> {
    let views = db.paths().views_dir();
    fs::create_dir_all(&views)?;
    let stamp = format!("tantivy-{}-{}", now_ms(), std::process::id());
    let staging = views.join(&stamp);
    let (messages_indexed, articles_indexed, moments_indexed) =
        build_staging_from_db(db, &staging)?;
    finalize_rebuild_swap(db, &views, &stamp)?;
    Ok(RebuildReport {
        target_dir: staging.display().to_string(),
        messages_indexed,
        articles_indexed,
        moments_indexed,
    })
}

/// Staged Tantivy rebuild produced lock-free by [`rebuild_stage_readonly`], ready to be committed
/// inside a single-writer transaction via [`rebuild_finalize_commit`].
pub struct StagedRebuild {
    views: PathBuf,
    stamp: String,
    staging: PathBuf,
    old_seqs: (Option<u64>, Option<u64>, Option<u64>),
    snap_msg_max: i64,
    snap_art_max: i64,
    snap_mom_max: i64,
    snap_wall_ms: i64,
    rep_counts: (u64, u64, u64),
}

/// Phase 1 (lock-free, read-only WAL snapshot): build `views/tantivy-<ts>/` without holding `write.lock`.
pub fn rebuild_stage_readonly(root: &Path) -> Result<StagedRebuild> {
    let paths = ArchivePaths::new(root);
    let views = paths.views_dir();
    fs::create_dir_all(&views)?;
    let stamp = format!("tantivy-{}-{}", now_ms(), std::process::id());
    let staging = views.join(&stamp);

    let ro = ArchiveDb::open_readonly(root)?;
    let epoch = ro.meta().archive_uid.clone();
    let old_seqs = read_active_tantivy_seqs(ro.paths(), &epoch);
    let snap_wall_ms = now_ms().saturating_sub(5_000);
    ro.conn().execute_batch("BEGIN DEFERRED;")?;
    let snap_msg_max: i64 = ro
        .conn()
        .query_row("SELECT COALESCE(MAX(id), 0) FROM messages", [], |r| r.get(0))?;
    let snap_art_max: i64 = ro
        .conn()
        .query_row("SELECT COALESCE(MAX(id), 0) FROM articles", [], |r| r.get(0))?;
    let snap_mom_max: i64 = ro
        .conn()
        .query_row("SELECT COALESCE(MAX(id), 0) FROM moments", [], |r| r.get(0))?;
    let counts = build_staging_from_db(&ro, &staging);
    let _ = ro.conn().execute_batch("COMMIT;");
    let rep_counts = match counts {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
    };

    Ok(StagedRebuild {
        views,
        stamp,
        staging,
        old_seqs,
        snap_msg_max,
        snap_art_max,
        snap_mom_max,
        snap_wall_ms,
        rep_counts,
    })
}

/// Phase 2 (under writer ownership): replay concurrent deltas and atomically swap `views/tantivy`.
pub fn rebuild_finalize_commit(rw: &ArchiveDb, mut staged: StagedRebuild) -> Result<RebuildReport> {
    let epoch = rw.meta().archive_uid.clone();
    let cur_seqs = read_active_tantivy_seqs(rw.paths(), &epoch);
    let _ = sync_dirty_into_dir(rw, &staged.staging, false)?;
    if cur_seqs != staged.old_seqs {
        replay_concurrent_deltas(
            rw,
            &staged.staging,
            staged.snap_msg_max,
            staged.snap_art_max,
            staged.snap_mom_max,
            staged.snap_wall_ms,
        )?;
    }
    if let Ok(r) = LexicalReadOnly::open(&staged.staging.join("messages"), &epoch) {
        staged.rep_counts.0 = r.num_docs();
    }
    if let Ok(r) = LexicalReadOnly::open(&staged.staging.join("articles"), &epoch) {
        staged.rep_counts.1 = r.num_docs();
    }
    if let Ok(r) = LexicalReadOnly::open(&staged.staging.join("moments"), &epoch) {
        staged.rep_counts.2 = r.num_docs();
    }

    finalize_rebuild_swap(rw, &staged.views, &staged.stamp)?;
    Ok(RebuildReport {
        target_dir: staged.staging.display().to_string(),
        messages_indexed: staged.rep_counts.0,
        articles_indexed: staged.rep_counts.1,
        moments_indexed: staged.rep_counts.2,
    })
}

/// Lock-free two-phase rebuild: streams the full SQLite WAL snapshot into `views/tantivy-<ts>/`
/// strictly read-only (zero `write.lock` held during multi-minute indexing so live `/api/sync/*`
/// and Web UI writes never stall), then briefly acquires `write.lock` only to replay any delta
/// writes and atomically swap the `views/tantivy` symlink.
pub fn rebuild_lock_free(root: &Path) -> Result<RebuildReport> {
    let staged = rebuild_stage_readonly(root)?;
    let rw = ArchiveDb::open(root)?;
    rebuild_finalize_commit(&rw, staged)
}

fn read_active_tantivy_seqs(paths: &ArchivePaths, epoch: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let active = paths.tantivy_link();
    if !active.is_dir() {
        return (None, None, None);
    }
    let m = LexicalReadOnly::open(&active.join("messages"), epoch)
        .ok()
        .map(|r| r.seq());
    let a = LexicalReadOnly::open(&active.join("articles"), epoch)
        .ok()
        .map(|r| r.seq());
    let s = LexicalReadOnly::open(&active.join("moments"), epoch)
        .ok()
        .map(|r| r.seq());
    (m, a, s)
}

fn replay_concurrent_deltas(
    db: &ArchiveDb,
    staging: &Path,
    snap_msg_max: i64,
    snap_art_max: i64,
    snap_mom_max: i64,
    snap_wall_ms: i64,
) -> Result<()> {
    let epoch = &db.meta().archive_uid;
    let msg_ids: Vec<i64> = {
        let mut st = db.conn().prepare(
            "SELECT id FROM messages WHERE id > ?1 OR updated_ms >= ?2 ORDER BY id",
        )?;
        let out = st
            .query_map(params![snap_msg_max, snap_wall_ms], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    if !msg_ids.is_empty() {
        let mut idx = Lexical::open_incremental(&staging.join("messages"), epoch)?;
        for chunk in msg_ids.chunks(INDEX_CHUNK_SIZE) {
            let mut loaded = load_message_docs_by_ids(db, chunk)?;
            let docs: Vec<Document> = chunk.iter().filter_map(|id| loaded.remove(id)).collect();
            if !docs.is_empty() {
                let next_seq = idx.seq() + 1;
                idx.apply(&docs, &[], next_seq)?;
            }
        }
    }

    let art_ids: Vec<i64> = {
        let mut st = db.conn().prepare(
            "SELECT id FROM articles WHERE id > ?1 OR updated_ms >= ?2 ORDER BY id",
        )?;
        let out = st
            .query_map(params![snap_art_max, snap_wall_ms], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    if !art_ids.is_empty() {
        let mut idx = Lexical::open_incremental(&staging.join("articles"), epoch)?;
        let mut loaded = load_article_docs_by_ids(db, &art_ids)?;
        let docs: Vec<Document> = art_ids.iter().filter_map(|id| loaded.remove(id)).collect();
        if !docs.is_empty() {
            let next_seq = idx.seq() + 1;
            idx.apply(&docs, &[], next_seq)?;
        }
    }

    let mom_ids: Vec<i64> = {
        let mut st = db.conn().prepare(
            "SELECT id FROM moments WHERE id > ?1 OR updated_ms >= ?2 ORDER BY id",
        )?;
        let out = st
            .query_map(params![snap_mom_max, snap_wall_ms], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    if !mom_ids.is_empty() {
        let mut idx = Lexical::open_incremental(&staging.join("moments"), epoch)?;
        let mut loaded = load_moment_docs_by_ids(db, &mom_ids)?;
        let docs: Vec<Document> = mom_ids.iter().filter_map(|id| loaded.remove(id)).collect();
        if !docs.is_empty() {
            let next_seq = idx.seq() + 1;
            idx.apply(&docs, &[], next_seq)?;
        }
    }
    Ok(())
}

fn build_staging_from_db(db: &ArchiveDb, staging: &Path) -> Result<(u64, u64, u64)> {
    let epoch = &db.meta().archive_uid;
    fs::create_dir_all(staging.join("messages"))?;
    fs::create_dir_all(staging.join("articles"))?;
    fs::create_dir_all(staging.join("moments"))?;

    // Stream messages sub-index in 50k-row chunks using 2 range queries per chunk
    // (eliminating N+1 queries) and a wider multi-threaded Tantivy writer budget.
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
        let next_last = load_message_docs_chunk(db, last_id, INDEX_CHUNK_SIZE, &mut chunk_docs)?;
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

    // Stream articles sub-index in 50k-row chunks.
    let mut art_idx = Lexical::open(&staging.join("articles"), epoch)?;
    let mut expected_arts = 0u64;
    let mut last_art_id = 0i64;
    loop {
        let ids: Vec<i64> = {
            let mut stmt = db
                .conn()
                .prepare("SELECT id FROM articles WHERE id > ?1 ORDER BY id LIMIT ?2")?;
            let rows = stmt
                .query_map(params![last_art_id, INDEX_CHUNK_SIZE as i64], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        if ids.is_empty() {
            break;
        }
        last_art_id = *ids.last().unwrap();
        chunk_docs.clear();
        let mut loaded = load_article_docs_by_ids(db, &ids)?;
        for id in ids {
            if let Some(doc) = loaded.remove(&id) {
                chunk_docs.push(doc);
            }
        }
        if !chunk_docs.is_empty() {
            art_idx.add_fresh_docs(&chunk_docs)?;
            expected_arts += chunk_docs.len() as u64;
        }
    }
    if expected_arts > 0 {
        art_idx.commit_fresh(1)?;
    }
    let articles_indexed = art_idx.num_docs();
    ensure!(
        articles_indexed == expected_arts,
        "article index count mismatch ({} vs {})",
        articles_indexed,
        expected_arts
    );
    drop(art_idx);

    // Stream moments sub-index in 50k-row chunks.
    let mut mom_idx = Lexical::open(&staging.join("moments"), epoch)?;
    let mut expected_moms = 0u64;
    let mut last_mom_id = 0i64;
    loop {
        let ids: Vec<i64> = {
            let mut stmt = db
                .conn()
                .prepare("SELECT id FROM moments WHERE id > ?1 ORDER BY id LIMIT ?2")?;
            let rows = stmt
                .query_map(params![last_mom_id, INDEX_CHUNK_SIZE as i64], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        if ids.is_empty() {
            break;
        }
        last_mom_id = *ids.last().unwrap();
        chunk_docs.clear();
        let mut loaded = load_moment_docs_by_ids(db, &ids)?;
        for id in ids {
            if let Some(doc) = loaded.remove(&id) {
                chunk_docs.push(doc);
            }
        }
        if !chunk_docs.is_empty() {
            mom_idx.add_fresh_docs(&chunk_docs)?;
            expected_moms += chunk_docs.len() as u64;
        }
    }
    if expected_moms > 0 {
        mom_idx.commit_fresh(1)?;
    }
    let moments_indexed = mom_idx.num_docs();
    drop(mom_idx);

    Ok((messages_indexed, articles_indexed, moments_indexed))
}

fn finalize_rebuild_swap(db: &ArchiveDb, views: &Path, stamp: &str) -> Result<()> {
    // Atomically swap symlink `views/tantivy -> <stamp>`.
    atomic_swap_symlink(&db.paths().tantivy_link(), Path::new(stamp))?;
    db.conn().execute("DELETE FROM index_dirty", [])?;

    // Clean up older `views/tantivy-*` directories.
    if let Ok(entries) = fs::read_dir(views) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with("tantivy-") && name_s != stamp {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

/// Read-only handle set for `wx-db web` that watches symlink changes and supports 60s `reload()`.
pub struct SearchReader {
    paths: ArchivePaths,
    epoch: String,
    active_target: PathBuf,
    messages: LexicalReadOnly,
    articles: LexicalReadOnly,
    moments: Option<LexicalReadOnly>,
}

impl SearchReader {
    pub fn open(paths: &ArchivePaths, epoch: &str) -> Result<Self> {
        let active_target = resolve_active_dir(paths)?;
        let messages = LexicalReadOnly::open(&active_target.join("messages"), epoch)?;
        let articles = LexicalReadOnly::open(&active_target.join("articles"), epoch)?;
        let moments = LexicalReadOnly::open(&active_target.join("moments"), epoch).ok();
        Ok(Self {
            paths: paths.clone(),
            epoch: epoch.to_string(),
            active_target,
            messages,
            articles,
            moments,
        })
    }

    /// Reload readers if the symlink swapped or new commits landed (releases old segment handles).
    pub fn refresh(&mut self) -> Result<()> {
        let current = resolve_active_dir(&self.paths)?;
        if current != self.active_target {
            self.messages = LexicalReadOnly::open(&current.join("messages"), &self.epoch)?;
            self.articles = LexicalReadOnly::open(&current.join("articles"), &self.epoch)?;
            self.moments = LexicalReadOnly::open(&current.join("moments"), &self.epoch).ok();
            self.active_target = current;
        } else {
            self.messages.reload()?;
            self.articles.reload()?;
            if let Some(m) = self.moments.as_mut() {
                let _ = m.reload();
            } else {
                self.moments = LexicalReadOnly::open(&current.join("moments"), &self.epoch).ok();
            }
        }
        Ok(())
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
        execute_article_search(db, &self.articles, q)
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
        let Some(reader) = self.moments.as_ref() else {
            return Ok(MomentSearchResponse {
                total: 0,
                hits: vec![],
                next_cursor: None,
            });
        };
        execute_moment_search(db, reader, q)
    }

    /// Count-only fast query against the message lexical index.
    pub fn count_messages(&self, q: &MessageSearchQuery) -> Result<usize> {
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

    /// Count-only fast query against the moments lexical index.
    pub fn count_moments(&self, q: &MomentSearchQuery) -> Result<usize> {
        let Some(reader) = self.moments.as_ref() else {
            return Ok(0);
        };
        let lex_q = Query {
            text: q.text.clone(),
            sender: q.author.as_deref().map(stable_ord),
            after: q.after,
            before: q.before,
            limit: 0,
            ..Default::default()
        };
        reader.count(&lex_q)
    }

    /// Count-only fast query against the articles lexical index.
    pub fn count_articles(&self, q: &ArticleSearchQuery) -> Result<usize> {
        let lex_q = Query {
            text: q.text.clone(),
            sender: q.publisher.as_deref().map(stable_ord),
            after: q.after,
            before: q.before,
            limit: 0,
            ..Default::default()
        };
        self.articles.count(&lex_q)
    }
}

/// One-shot read-only message search (used by CLI).
pub fn search_messages(db: &ArchiveDb, q: &MessageSearchQuery) -> Result<MessageSearchResponse> {
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;
    reader.search_messages(db, q)
}

/// One-shot read-only article search (used by CLI).
pub fn search_articles(db: &ArchiveDb, q: &ArticleSearchQuery) -> Result<ArticleSearchResponse> {
    let reader = SearchReader::open(db.paths(), &db.meta().archive_uid)?;
    reader.search_articles(db, q)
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
        relevance: q.relevance,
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
        // Disjunctive faceting: each facet dimension drops its own active filter so users
        // can switch rooms/senders/months/kinds without clearing first.
        let room_raw = if lex_q.room.is_some() {
            let mut fq = lex_q.clone();
            fq.room = None;
            fq.limit = 0;
            fq.relevance = false;
            reader.search_with_facets(&fq, FACET_ROOM)?.facets
        } else {
            res.facets
        };
        let sender_raw = if lex_q.sender.is_some() {
            let mut fq = lex_q.clone();
            fq.sender = None;
            fq.limit = 0;
            fq.relevance = false;
            reader.search_with_facets(&fq, FACET_SENDER)?.sender_facets
        } else {
            res.sender_facets
        };
        let month_facets = if lex_q.after.is_some() || lex_q.before.is_some() {
            let mut fq = lex_q.clone();
            fq.after = None;
            fq.before = None;
            fq.limit = 0;
            fq.relevance = false;
            reader.search_with_facets(&fq, FACET_MONTH)?.month_facets
        } else {
            res.month_facets
        };

        let mut kind_facets = BTreeMap::new();
        for k in ["body", "ocr", "voice", "forward", "file"] {
            let mut fq = lex_q.clone();
            fq.kind = Some(k.to_string());
            fq.limit = 0;
            fq.relevance = false;
            if let Ok(cnt) = reader.count(&fq) {
                if cnt > 0 {
                    kind_facets.insert(k.to_string(), cnt);
                }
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

        let mut room_facets = BTreeMap::new();
        for (ord, count) in room_raw {
            let room_name = resolved_maps
                .room_map
                .get(&ord)
                .cloned()
                .unwrap_or_else(|| format!("ord:{ord}"));
            room_facets.insert(room_name, count);
        }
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

fn execute_article_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &ArticleSearchQuery,
) -> Result<ArticleSearchResponse> {
    let limit = if q.limit == 0 { 20 } else { q.limit };
    let state_filter = q
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "all");

    let lex_q = Query {
        text: q.text.clone(),
        room: None,
        sender: q.publisher.as_deref().map(stable_ord),
        after: q.after,
        before: q.before,
        kind: None,
        has_image: false,
        exclude: None,
        // Fetch slightly more when post-filtering by capture_state so we can fill a page cleanly.
        limit: if state_filter.is_some() { 2_000 } else { limit },
        relevance: q.relevance,
    };
    let res = if state_filter.is_some() {
        reader.search_with_facets(&lex_q, FACET_NONE)?
    } else {
        reader.search_cursor_with_facets(&lex_q, q.cursor.as_deref(), FACET_NONE)?
    };

    let hit_ids: Vec<i64> = res.hits.iter().map(|h| h.key as i64).collect();
    if hit_ids.is_empty() {
        return Ok(ArticleSearchResponse {
            total: if state_filter.is_some() { 0 } else { res.total },
            hits: Vec::new(),
            next_cursor: None,
            state_counts: BTreeMap::new(),
        });
    }

    if let Some(st_filter) = state_filter {
        // Lightweight batched state lookup avoids reading full `body_text` and running span
        // highlighting on up to 2,000 candidates before filtering down to `<= limit` hits.
        let mut states_by_id: HashMap<i64, String> = HashMap::with_capacity(hit_ids.len());
        for chunk in hit_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!("SELECT id, capture_state FROM articles WHERE id IN ({placeholders})");
            let mut stmt = db.conn().prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                states_by_id.insert(r.get(0)?, r.get(1)?);
            }
        }

        let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut filtered_total = 0usize;
        let mut eligible_after_cursor = 0usize;
        let skip_after_id: Option<i64> = q.cursor.as_deref().and_then(|c| c.parse::<i64>().ok());
        let mut past_cursor = skip_after_id.is_none();
        let mut selected_ids = Vec::with_capacity(limit);

        for id in hit_ids {
            let Some(capture_state) = states_by_id.get(&id) else {
                continue;
            };
            *state_counts.entry(capture_state.clone()).or_default() += 1;
            let matches_state = match st_filter {
                "todo" => matches!(
                    capture_state.as_str(),
                    "pending" | "partial" | "blocked" | "failed"
                ),
                st => capture_state == st,
            };
            if matches_state {
                filtered_total += 1;
                if !past_cursor {
                    if Some(id) == skip_after_id {
                        past_cursor = true;
                    }
                    continue;
                }
                eligible_after_cursor += 1;
                if selected_ids.len() < limit {
                    selected_ids.push(id);
                }
            }
        }

        let hits = hydrate_article_hits_batch(db, &selected_ids, &q.text)?;
        let has_more = eligible_after_cursor > hits.len();
        let next_cursor = if has_more {
            hits.last().map(|h| h.id.to_string())
        } else {
            None
        };
        return Ok(ArticleSearchResponse {
            total: filtered_total,
            hits,
            next_cursor,
            state_counts,
        });
    }

    let hits = hydrate_article_hits_batch(db, &hit_ids, &q.text)?;
    let mut state_counts: BTreeMap<String, usize> = BTreeMap::new();
    for h in &hits {
        *state_counts.entry(h.capture_state.clone()).or_default() += 1;
    }

    Ok(ArticleSearchResponse {
        total: res.total,
        hits,
        next_cursor: res.next_cursor,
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

/// Batch-load up to `limit` message documents with `id > after_id` using 2 range queries
/// (1 for `messages`, 1 for `message_attachments LEFT JOIN blobs`), returning the max `id` seen.
fn load_message_docs_chunk(
    db: &ArchiveDb,
    after_id: i64,
    limit: usize,
    out: &mut Vec<Document>,
) -> Result<Option<i64>> {
    out.clear();
    let msg_rows: Vec<(i64, MsgDocRow)> = {
        let mut stmt = db.conn().prepare(
            "SELECT id, room_id, sender, sent_ts, sort_seq, text, forwarded_json, note, tags_json, updated_ms
             FROM messages
             WHERE id > ?1
             ORDER BY id
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![after_id, limit as i64], |r| {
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
                        tags_json: r.get(8)?,
                        updated_ms: r.get(9)?,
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

    for (id, m) in msg_rows {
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
    tags_json: Option<String>,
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
    if let Some(tj) = m.tags_json {
        if let Ok(tags) = serde_json::from_str::<Vec<String>>(&tj) {
            let joined = tags.join(" ");
            if !joined.trim().is_empty() {
                passages.push(Passage {
                    kind: "body".into(),
                    text: joined,
                });
            }
        }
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
            "SELECT id, room_id, sender, sent_ts, sort_seq, text, forwarded_json, note, tags_json, updated_ms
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
                        tags_json: r.get(8)?,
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

struct ArtDocRow {
    pub_id: String,
    pub_name: Option<String>,
    title: Option<String>,
    author: Option<String>,
    pub_ts: Option<i64>,
    body_text: String,
    note: Option<String>,
    tags_json: Option<String>,
    updated_ms: i64,
}

fn build_article_document(id: i64, row: ArtDocRow) -> Document {
    let ArtDocRow {
        pub_id,
        pub_name,
        title,
        author,
        pub_ts,
        body_text,
        note,
        tags_json,
        updated_ms,
    } = row;
    let mut passages = Vec::new();
    for field in [title, author, pub_name, note] {
        if let Some(t) = field.filter(|s| !s.trim().is_empty()) {
            passages.push(Passage {
                kind: "body".into(),
                text: t,
            });
        }
    }
    if let Some(tj) = tags_json {
        if let Ok(tags) = serde_json::from_str::<Vec<String>>(&tj) {
            let joined = tags.join(" ");
            if !joined.trim().is_empty() {
                passages.push(Passage {
                    kind: "body".into(),
                    text: joined,
                });
            }
        }
    }
    if !body_text.trim().is_empty() {
        passages.push(Passage {
            kind: "body".into(),
            text: body_text,
        });
    }

    sanitize_passages(&mut passages);
    Document {
        key: id as u64,
        version: updated_ms.max(0) as u64,
        room: stable_ord(&pub_id),
        sender: stable_ord(&pub_id),
        time: pub_ts.unwrap_or(updated_ms / 1000),
        order: id,
        has_image: false,
        passages,
    }
}

fn load_article_docs_by_ids(db: &ArchiveDb, ids: &[i64]) -> Result<HashMap<i64, Document>> {
    let mut out = HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(out);
    }
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, publisher_id, publisher_name, title, author, published_ts,
                    body_text, note, tags_json, updated_ms
             FROM articles WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let row = ArtDocRow {
                pub_id: r.get(1)?,
                pub_name: r.get(2)?,
                title: r.get(3)?,
                author: r.get(4)?,
                pub_ts: r.get(5)?,
                body_text: r.get(6)?,
                note: r.get(7)?,
                tags_json: r.get(8)?,
                updated_ms: r.get(9)?,
            };
            out.insert(id, build_article_document(id, row));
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

    Ok(hits)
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

struct MomentDocRow {
    author: String,
    posted_ts: i64,
    text: String,
    location: Option<String>,
    link_title: Option<String>,
    comments_json: Option<String>,
    note: Option<String>,
    updated_ms: i64,
}

fn build_moment_document(id: i64, m: MomentDocRow) -> Document {
    let mut passages = Vec::new();
    if !m.text.trim().is_empty() {
        passages.push(Passage {
            kind: "body".into(),
            text: m.text,
        });
    }
    for opt in [m.location, m.link_title, m.note] {
        if let Some(t) = opt.filter(|s| !s.trim().is_empty()) {
            passages.push(Passage {
                kind: "body".into(),
                text: t,
            });
        }
    }
    if let Some(cj) = m.comments_json {
        if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(&cj) {
            for it in items {
                if let Some(c) = it
                    .get("content")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    passages.push(Passage {
                        kind: "forward".into(),
                        text: c.to_string(),
                    });
                }
            }
        }
    }
    sanitize_passages(&mut passages);
    Document {
        key: id as u64,
        version: m.updated_ms.max(0) as u64,
        room: stable_ord(&m.author),
        sender: stable_ord(&m.author),
        time: m.posted_ts,
        order: id,
        has_image: false,
        passages,
    }
}

fn load_moment_docs_by_ids(db: &ArchiveDb, ids: &[i64]) -> Result<HashMap<i64, Document>> {
    let mut out = HashMap::with_capacity(ids.len());
    if ids.is_empty() {
        return Ok(out);
    }
    for chunk in ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, author, posted_ts, text, location, link_title, comments_json, note, updated_ms
             FROM moments WHERE id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let row = MomentDocRow {
                author: r.get(1)?,
                posted_ts: r.get(2)?,
                text: r.get(3)?,
                location: r.get(4)?,
                link_title: r.get(5)?,
                comments_json: r.get(6)?,
                note: r.get(7)?,
                updated_ms: r.get(8)?,
            };
            out.insert(id, build_moment_document(id, row));
        }
    }
    Ok(out)
}

fn execute_moment_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &MomentSearchQuery,
) -> Result<MomentSearchResponse> {
    let lim = if q.limit == 0 { 30 } else { q.limit };
    let lex_q = Query {
        text: q.text.clone(),
        sender: q.author.as_deref().map(stable_ord),
        after: q.after,
        before: q.before,
        limit: lim,
        ..Default::default()
    };
    let res = reader.search_cursor_with_facets(&lex_q, q.cursor.as_deref(), FACET_NONE)?;
    let hit_ids: Vec<i64> = res.hits.iter().map(|h| h.key as i64).collect();
    if hit_ids.is_empty() {
        return Ok(MomentSearchResponse {
            total: res.total,
            hits: Vec::new(),
            next_cursor: res.next_cursor,
        });
    }

    let mut rows_by_id: HashMap<i64, crate::db::MomentRow> = HashMap::with_capacity(hit_ids.len());
    for chunk in hit_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note, m.tags_json
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             WHERE m.id IN ({placeholders})"
        );
        let mut stmt = db.conn().prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            rows_by_id.insert(
                id,
                crate::db::MomentRow {
                    id,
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
                },
            );
        }
    }

    let mut hits = Vec::with_capacity(hit_ids.len());
    for id in hit_ids {
        if let Some(row) = rows_by_id.remove(&id) {
            hits.push(row);
        }
    }
    Ok(MomentSearchResponse {
        total: res.total,
        hits,
        next_cursor: res.next_cursor,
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

    #[test]
    fn rebuild_lock_free_streams_readonly_and_swaps_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let mut db = ArchiveDb::init(dir.path(), "owner")?;
            db.ingest_batch(&[IngestRecord::Message(MessageInput {
                msg_key: "srv:room_lf:1".into(),
                source_key: None,
                room_id: "room_lf".into(),
                sender: "wxid_alice".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "lock_free_rebuild_probe".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            })])?;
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
}
