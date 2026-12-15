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
    lexical::{self, Document, Lexical, LexicalReadOnly, Passage, Query},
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
}

#[derive(Debug, Clone, Serialize)]
pub struct Snippet {
    pub kind: String,
    pub text: String,
    pub spans: Vec<(usize, usize)>,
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
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageSearchResponse {
    pub total: usize,
    pub facets: BTreeMap<String, usize>,
    pub hits: Vec<MessageHit>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArticleSearchQuery {
    pub text: String,
    pub publisher: Option<String>,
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
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentSearchResponse {
    pub total: usize,
    pub hits: Vec<crate::db::MomentRow>,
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
                let _ = Lexical::open(&target.join("moments"), epoch)?;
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
    let _ = Lexical::open(&dir.join("messages"), epoch)?;
    let _ = Lexical::open(&dir.join("articles"), epoch)?;
    let _ = Lexical::open(&dir.join("moments"), epoch)?;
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

/// Drain all rows from `index_dirty` into Tantivy incrementally (caller holds `write.lock`).
pub fn sync_dirty(db: &ArchiveDb) -> Result<usize> {
    let dirty: Vec<(String, i64, String)> = {
        let mut stmt = db.conn().prepare(
            "SELECT entity_kind, entity_id, op FROM index_dirty ORDER BY entity_kind, entity_id",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    if dirty.is_empty() {
        return Ok(0);
    }

    let epoch = &db.meta().archive_uid;
    let dir = ensure_index_dir(db.paths(), epoch)?;

    let mut msg_upserts = Vec::new();
    let mut msg_deletes = Vec::new();
    let mut art_upserts = Vec::new();
    let mut art_deletes = Vec::new();
    let mut mom_upserts = Vec::new();
    let mut mom_deletes = Vec::new();

    for (kind, id, op) in &dirty {
        match (kind.as_str(), op.as_str()) {
            ("message", "delete") => msg_deletes.push(*id as u64),
            ("message", _) => {
                if let Some(doc) = load_message_doc(db, *id)? {
                    msg_upserts.push(doc);
                } else {
                    msg_deletes.push(*id as u64);
                }
            }
            ("article", "delete") => art_deletes.push(*id as u64),
            ("article", _) => {
                if let Some(doc) = load_article_doc(db, *id)? {
                    art_upserts.push(doc);
                } else {
                    art_deletes.push(*id as u64);
                }
            }
            ("moment", "delete") => mom_deletes.push(*id as u64),
            ("moment", _) => {
                if let Some(doc) = load_moment_doc(db, *id)? {
                    mom_upserts.push(doc);
                } else {
                    mom_deletes.push(*id as u64);
                }
            }
            _ => {}
        }
    }

    if !msg_upserts.is_empty() || !msg_deletes.is_empty() {
        let mut idx = Lexical::open(&dir.join("messages"), epoch)?;
        let next_seq = idx.seq() + 1;
        idx.apply(&msg_upserts, &msg_deletes, next_seq)?;
    }
    if !art_upserts.is_empty() || !art_deletes.is_empty() {
        let mut idx = Lexical::open(&dir.join("articles"), epoch)?;
        let next_seq = idx.seq() + 1;
        idx.apply(&art_upserts, &art_deletes, next_seq)?;
    }
    if !mom_upserts.is_empty() || !mom_deletes.is_empty() {
        let mut idx = Lexical::open(&dir.join("moments"), epoch)?;
        let next_seq = idx.seq() + 1;
        idx.apply(&mom_upserts, &mom_deletes, next_seq)?;
    }

    // Remove processed entries from index_dirty.
    for (kind, id, _) in &dirty {
        db.conn().execute(
            "DELETE FROM index_dirty WHERE entity_kind = ?1 AND entity_id = ?2",
            params![kind, id],
        )?;
    }

    Ok(dirty.len())
}

/// Full offline rebuild into `views/tantivy-<ts>/`, verify counts, atomically swap `views/tantivy`
/// symlink, and remove superseded `views/tantivy-*` directories.
pub fn rebuild(db: &ArchiveDb) -> Result<RebuildReport> {
    let epoch = &db.meta().archive_uid;
    let views = db.paths().views_dir();
    fs::create_dir_all(&views)?;

    let stamp = format!("tantivy-{}-{}", now_ms(), std::process::id());
    let staging = views.join(&stamp);
    fs::create_dir_all(staging.join("messages"))?;
    fs::create_dir_all(staging.join("articles"))?;

    // Build messages sub-index.
    let msg_ids: Vec<i64> = {
        let mut stmt = db.conn().prepare("SELECT id FROM messages ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    let mut msg_docs = Vec::with_capacity(msg_ids.len());
    for id in msg_ids {
        if let Some(doc) = load_message_doc(db, id)? {
            msg_docs.push(doc);
        }
    }
    let mut msg_idx = Lexical::open(&staging.join("messages"), epoch)?;
    if !msg_docs.is_empty() {
        msg_idx.apply(&msg_docs, &[], 1)?;
    }
    let messages_indexed = msg_idx.num_docs();
    ensure!(
        messages_indexed == msg_docs.len() as u64,
        "message index count mismatch ({} vs {})",
        messages_indexed,
        msg_docs.len()
    );
    drop(msg_idx);

    // Build articles sub-index.
    let art_ids: Vec<i64> = {
        let mut stmt = db.conn().prepare("SELECT id FROM articles ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    let mut art_docs = Vec::with_capacity(art_ids.len());
    for id in art_ids {
        if let Some(doc) = load_article_doc(db, id)? {
            art_docs.push(doc);
        }
    }
    let mut art_idx = Lexical::open(&staging.join("articles"), epoch)?;
    if !art_docs.is_empty() {
        art_idx.apply(&art_docs, &[], 1)?;
    }
    let articles_indexed = art_idx.num_docs();
    ensure!(
        articles_indexed == art_docs.len() as u64,
        "article index count mismatch ({} vs {})",
        articles_indexed,
        art_docs.len()
    );
    drop(art_idx);

    // Build moments sub-index.
    fs::create_dir_all(staging.join("moments"))?;
    let mom_ids: Vec<i64> = {
        let mut stmt = db.conn().prepare("SELECT id FROM moments ORDER BY id")?;
        let rows = stmt
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    let mut mom_docs = Vec::with_capacity(mom_ids.len());
    for id in mom_ids {
        if let Some(doc) = load_moment_doc(db, id)? {
            mom_docs.push(doc);
        }
    }
    let mut mom_idx = Lexical::open(&staging.join("moments"), epoch)?;
    if !mom_docs.is_empty() {
        mom_idx.apply(&mom_docs, &[], 1)?;
    }
    let moments_indexed = mom_idx.num_docs();
    drop(mom_idx);

    // Atomically swap symlink `views/tantivy -> <stamp>`.
    atomic_swap_symlink(&db.paths().tantivy_link(), Path::new(&stamp))?;
    db.conn().execute("DELETE FROM index_dirty", [])?;

    // Clean up older `views/tantivy-*` directories.
    if let Ok(entries) = fs::read_dir(&views) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with("tantivy-") && name_s != stamp {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    Ok(RebuildReport {
        target_dir: staging.display().to_string(),
        messages_indexed,
        articles_indexed,
        moments_indexed,
    })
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
        execute_message_search(db, &self.messages, q)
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
        let Some(reader) = self.moments.as_ref() else {
            return Ok(MomentSearchResponse {
                total: 0,
                hits: vec![],
            });
        };
        execute_moment_search(db, reader, text, limit)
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

    let res = reader.search(&lex_q)?;
    let room_map = load_room_ord_map(db)?;

    if q.same_image {
        if res.total > SAME_IMAGE_CANDIDATE_CAP {
            bail!(
                "--same-image matched {} candidates (cap {}); narrow time range, room, or sender",
                res.total,
                SAME_IMAGE_CANDIDATE_CAP
            );
        }
        let mut verified_hits = Vec::new();
        let mut verified_facets: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_verified = 0usize;
        for hit in &res.hits {
            let id = hit.key as i64;
            if let Some((msg_hit, room_id)) = verify_and_hydrate_same_image(db, id, &q.text)? {
                total_verified += 1;
                *verified_facets.entry(room_id).or_default() += 1;
                if verified_hits.len() < limit {
                    verified_hits.push(msg_hit);
                }
            }
        }
        return Ok(MessageSearchResponse {
            total: total_verified,
            facets: verified_facets,
            hits: verified_hits,
        });
    }

    let mut facets = BTreeMap::new();
    for (ord, count) in res.facets {
        let room_name = room_map
            .get(&ord)
            .cloned()
            .unwrap_or_else(|| format!("ord:{ord}"));
        facets.insert(room_name, count);
    }

    let mut hits = Vec::with_capacity(res.hits.len());
    for hit in res.hits {
        if let Some(hydrated) = hydrate_message_hit(db, hit.key as i64, &q.text, q.kind.as_deref())?
        {
            hits.push(hydrated);
        }
    }

    Ok(MessageSearchResponse {
        total: res.total,
        facets,
        hits,
    })
}

fn execute_article_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    q: &ArticleSearchQuery,
) -> Result<ArticleSearchResponse> {
    let limit = if q.limit == 0 { 20 } else { q.limit };
    let lex_q = Query {
        text: q.text.clone(),
        room: None,
        sender: q.publisher.as_deref().map(stable_ord),
        after: None,
        before: None,
        kind: None,
        has_image: false,
        exclude: None,
        limit,
        relevance: q.relevance,
    };
    let res = reader.search(&lex_q)?;
    let mut hits = Vec::with_capacity(res.hits.len());
    for hit in res.hits {
        if let Some(h) = hydrate_article_hit(db, hit.key as i64, &q.text)? {
            hits.push(h);
        }
    }
    Ok(ArticleSearchResponse {
        total: res.total,
        hits,
    })
}

fn load_room_ord_map(db: &ArchiveDb) -> Result<HashMap<u64, String>> {
    let mut stmt = db.conn().prepare("SELECT DISTINCT room_id FROM messages")?;
    let mut rows = stmt.query([])?;
    let mut map = HashMap::new();
    while let Some(r) = rows.next()? {
        let room: String = r.get(0)?;
        map.insert(stable_ord(&room), room);
    }
    Ok(map)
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

fn load_message_doc(db: &ArchiveDb, id: i64) -> Result<Option<Document>> {
    let row = db
        .conn()
        .query_row(
            "SELECT room_id, sender, sent_ts, sort_seq, text, forwarded_json, note, tags_json, updated_ms
             FROM messages WHERE id = ?1",
            [id],
            |r| {
                Ok(MsgDocRow {
                    room_id: r.get(0)?,
                    sender: r.get(1)?,
                    sent_ts: r.get(2)?,
                    sort_seq: r.get(3)?,
                    text: r.get(4)?,
                    fwd_json: r.get(5)?,
                    note: r.get(6)?,
                    tags_json: r.get(7)?,
                    updated_ms: r.get(8)?,
                })
            },
        )
        .optional()?;

    let Some(MsgDocRow {
        room_id,
        sender,
        sent_ts,
        sort_seq,
        text,
        fwd_json,
        note,
        tags_json,
        updated_ms,
    }) = row
    else {
        return Ok(None);
    };

    let mut passages = Vec::new();
    if !text.trim().is_empty() {
        passages.push(Passage {
            kind: "body".into(),
            text,
        });
    }
    if let Some(n) = note.filter(|s| !s.trim().is_empty()) {
        passages.push(Passage {
            kind: "body".into(),
            text: n,
        });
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
    if let Some(fj) = fwd_json {
        for piece in extract_forwarded_texts(&fj) {
            if !piece.trim().is_empty() {
                passages.push(Passage {
                    kind: "forward".into(),
                    text: piece,
                });
            }
        }
    }

    let atts = db.attachments_for_message(id)?;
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

    Ok(Some(Document {
        key: id as u64,
        version: updated_ms.max(0) as u64,
        room: stable_ord(&room_id),
        sender: stable_ord(&sender),
        time: sent_ts,
        order: sort_seq,
        has_image,
        passages,
    }))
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

fn load_article_doc(db: &ArchiveDb, id: i64) -> Result<Option<Document>> {
    let row = db
        .conn()
        .query_row(
            "SELECT publisher_id, publisher_name, title, author, published_ts,
                    body_text, note, tags_json, updated_ms
             FROM articles WHERE id = ?1",
            [id],
            |r| {
                Ok(ArtDocRow {
                    pub_id: r.get(0)?,
                    pub_name: r.get(1)?,
                    title: r.get(2)?,
                    author: r.get(3)?,
                    pub_ts: r.get(4)?,
                    body_text: r.get(5)?,
                    note: r.get(6)?,
                    tags_json: r.get(7)?,
                    updated_ms: r.get(8)?,
                })
            },
        )
        .optional()?;

    let Some(ArtDocRow {
        pub_id,
        pub_name,
        title,
        author,
        pub_ts,
        body_text,
        note,
        tags_json,
        updated_ms,
    }) = row
    else {
        return Ok(None);
    };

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

    Ok(Some(Document {
        key: id as u64,
        version: updated_ms.max(0) as u64,
        room: stable_ord(&pub_id),
        sender: stable_ord(&pub_id),
        time: pub_ts.unwrap_or(updated_ms / 1000),
        order: id,
        has_image: false,
        passages,
    }))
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

fn hydrate_message_hit(
    db: &ArchiveDb,
    id: i64,
    query_text: &str,
    kind_filter: Option<&str>,
) -> Result<Option<MessageHit>> {
    let row = db
        .conn()
        .query_row(
            "SELECT msg_key, room_id, sender, sent_ts, recalled, text, forwarded_json, note
                 FROM messages WHERE id = ?1",
            [id],
            |r| {
                Ok(MsgHydrateRow {
                    msg_key: r.get(0)?,
                    room_id: r.get(1)?,
                    sender: r.get(2)?,
                    sent_ts: r.get(3)?,
                    recalled: r.get(4)?,
                    text: r.get(5)?,
                    fwd_json: r.get(6)?,
                    note: r.get(7)?,
                })
            },
        )
        .optional()?;
    let Some(MsgHydrateRow {
        msg_key,
        room_id,
        sender,
        sent_ts,
        recalled,
        text,
        fwd_json,
        note,
    }) = row
    else {
        return Ok(None);
    };

    let mut snippets = Vec::new();
    let allow = |k: &str| kind_filter.is_none() || kind_filter == Some(k);

    if allow("body") {
        if !text.is_empty() {
            let spans = lexical::spans(&text, query_text).unwrap_or_default();
            if !spans.is_empty() || query_text.trim().is_empty() {
                snippets.push(Snippet {
                    kind: "body".into(),
                    text: text.clone(),
                    spans,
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
                });
            }
        }
    }
    if allow("forward") {
        if let Some(fj) = fwd_json {
            for piece in extract_forwarded_texts(&fj) {
                let spans = lexical::spans(&piece, query_text).unwrap_or_default();
                if !spans.is_empty() {
                    snippets.push(Snippet {
                        kind: "forward".into(),
                        text: piece,
                        spans,
                    });
                }
            }
        }
    }
    for att in db.attachments_for_message(id)? {
        if allow("ocr") {
            if let Some(ocr) = att.ocr_text.filter(|s| !s.is_empty()) {
                let spans = lexical::spans(&ocr, query_text).unwrap_or_default();
                if !spans.is_empty() {
                    snippets.push(Snippet {
                        kind: "ocr".into(),
                        text: ocr,
                        spans,
                    });
                }
            }
        }
        if allow("voice") {
            if let Some(tr) = att.transcript_text.filter(|s| !s.is_empty()) {
                let spans = lexical::spans(&tr, query_text).unwrap_or_default();
                if !spans.is_empty() {
                    snippets.push(Snippet {
                        kind: "voice".into(),
                        text: tr,
                        spans,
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
        });
    }

    Ok(Some(MessageHit {
        id,
        msg_key,
        room_id,
        sender,
        sent_ts,
        recalled: recalled != 0,
        snippets,
    }))
}

fn verify_and_hydrate_same_image(
    db: &ArchiveDb,
    id: i64,
    query_text: &str,
) -> Result<Option<(MessageHit, String)>> {
    let atts = db.attachments_for_message(id)?;
    let mut matching_snippets = Vec::new();
    for att in atts {
        if let Some(ocr) = att.ocr_text.filter(|s| !s.is_empty()) {
            let spans = lexical::passage_spans(&ocr, query_text, true)?;
            if !spans.is_empty() {
                matching_snippets.push(Snippet {
                    kind: "ocr".into(),
                    text: ocr,
                    spans,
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

fn hydrate_article_hit(db: &ArchiveDb, id: i64, query_text: &str) -> Result<Option<ArticleHit>> {
    let row = db
        .conn()
        .query_row(
            "SELECT canonical_key, publisher_id, publisher_name, title, published_ts,
                    capture_state, body_text
             FROM articles WHERE id = ?1",
            [id],
            |r| {
                Ok(ArtHydrateRow {
                    canonical_key: r.get(0)?,
                    publisher_id: r.get(1)?,
                    publisher_name: r.get(2)?,
                    title: r.get(3)?,
                    published_ts: r.get(4)?,
                    capture_state: r.get(5)?,
                    body: r.get(6)?,
                })
            },
        )
        .optional()?;
    let Some(ArtHydrateRow {
        canonical_key,
        publisher_id,
        publisher_name,
        title,
        published_ts,
        capture_state,
        body,
    }) = row
    else {
        return Ok(None);
    };

    let mut snippets = Vec::new();
    if let Some(t) = &title {
        let spans = lexical::spans(t, query_text).unwrap_or_default();
        if !spans.is_empty() {
            snippets.push(Snippet {
                kind: "title".into(),
                text: t.clone(),
                spans,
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
            });
        }
    }
    Ok(Some(ArticleHit {
        id,
        canonical_key,
        publisher_id,
        publisher_name,
        title,
        published_ts,
        capture_state,
        snippets,
    }))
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

fn load_moment_doc(db: &ArchiveDb, id: i64) -> Result<Option<Document>> {
    let row = db
        .conn()
        .query_row(
            "SELECT author, posted_ts, text, location, link_title, comments_json, note, updated_ms
             FROM moments WHERE id = ?1",
            [id],
            |r| {
                Ok(MomentDocRow {
                    author: r.get(0)?,
                    posted_ts: r.get(1)?,
                    text: r.get(2)?,
                    location: r.get(3)?,
                    link_title: r.get(4)?,
                    comments_json: r.get(5)?,
                    note: r.get(6)?,
                    updated_ms: r.get(7)?,
                })
            },
        )
        .optional()?;
    let Some(m) = row else {
        return Ok(None);
    };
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
    Ok(Some(Document {
        key: id as u64,
        version: m.updated_ms.max(0) as u64,
        room: stable_ord(&m.author),
        sender: stable_ord(&m.author),
        time: m.posted_ts,
        order: id,
        has_image: false,
        passages,
    }))
}

fn execute_moment_search(
    db: &ArchiveDb,
    reader: &LexicalReadOnly,
    text: &str,
    limit: usize,
) -> Result<MomentSearchResponse> {
    let lim = if limit == 0 { 30 } else { limit };
    let lex_q = Query {
        text: text.to_string(),
        limit: lim,
        ..Default::default()
    };
    let res = reader.search(&lex_q)?;
    let mut hits = Vec::with_capacity(res.hits.len());
    for h in res.hits {
        let id = h.key as i64;
        if let Some(row) = db
            .conn()
            .query_row(
                "SELECT m.id, m.tid, m.author,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author),
                        c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                        m.media_json, m.likes_json, m.comments_json, m.note, m.tags_json
                 FROM moments m
                 LEFT JOIN contacts c ON c.handle = m.author
                 WHERE m.id = ?1",
                [id],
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
            )
            .optional()?
        {
            hits.push(row);
        }
    }
    Ok(MomentSearchResponse {
        total: res.total,
        hits,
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
