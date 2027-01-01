//! Hybrid search engine:
//! - Chat messages: high-scale Tantivy `messages/` index (`views/tantivy -> tantivy-<ts>/`)
//!   with single-pass room/sender/month/`kind_mask` fast-field faceting.
//! - Official-account articles & Moments: transactional SQLite FTS5 (`articles_fts`, `moments_fts`)
//!   using the exact same pure-Rust `mixed-clause-v1` token codec.
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    db::{ArchiveDb, ArchivePaths},
    lexical::{self, LexicalReadOnly, Query},
};

pub use crate::lexical::SearchMode;

mod fts;
mod index;
mod messages;

pub use fts::{
    count_articles_fts, count_moments_fts, hydrate_article_hits_by_ids, hydrate_moments_by_ids,
    search_articles, search_moments_query,
};
use fts::{execute_article_search_fts, execute_moment_search_fts};
pub(crate) use index::pending_message_count;
pub use index::{
    compact_message_index, ensure_index_dir, has_pending_messages, rebuild, rebuild_begin,
    rebuild_finalize_commit, rebuild_lock_free, rebuild_with_progress, resolve_active_dir,
    sync_dirty, sync_dirty_with_progress, RebuildBusyError, RebuildSession, StagedRebuild,
};
use messages::{execute_message_search, execute_message_search_ids};
pub(crate) use messages::populate_hit_blob_ref_counts;
pub use messages::{
    hydrate_message_hits_by_ids, load_ord_maps_fast, load_ord_maps_full, search_messages,
};

const SQL_IN_CHUNK_SIZE: usize = 500;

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
    #[serde(default)]
    pub tag: Option<String>,
    pub has_image: bool,
    pub same_image: bool,
    pub exclude: Option<String>,
    pub limit: usize,
    pub relevance: bool,
    pub cursor: Option<String>,
    #[serde(default)]
    pub skip_facets: bool,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub tz_offset_mins: i32,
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
    #[serde(default)]
    pub semantic: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct StructuredFacets {
    pub room: BTreeMap<String, usize>,
    pub sender: BTreeMap<String, usize>,
    pub kind: BTreeMap<String, usize>,
    pub month: BTreeMap<String, usize>,
    pub day: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct MessageSearchResponse {
    pub total: usize,
    pub facets: StructuredFacets,
    pub hits: Vec<MessageHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub fallback: bool,
}

/// Unhydrated lexical message search output for hybrid RRF fusion before final page hydration.
#[derive(Debug, Clone)]
pub struct MessageIdSearchResponse {
    pub total: usize,
    pub facets: StructuredFacets,
    pub ids: Vec<i64>,
    pub next_cursor: Option<String>,
    pub fallback: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArticleSearchQuery {
    pub text: String,
    pub publisher: Option<String>,
    pub state: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub cursor: Option<String>,
    pub limit: usize,
    pub relevance: bool,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub tz_offset_mins: i32,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
    pub snippets: Vec<Snippet>,
    #[serde(default)]
    pub semantic: bool,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub month_facets: BTreeMap<String, usize>,
    #[serde(default)]
    pub fallback: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MomentSearchQuery {
    pub text: String,
    pub author: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub cursor: Option<String>,
    pub limit: usize,
    #[serde(default)]
    pub relevance: bool,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub tz_offset_mins: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentSearchResponse {
    pub total: usize,
    pub hits: Vec<crate::db::MomentRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub month_facets: BTreeMap<String, usize>,
    #[serde(default)]
    pub fallback: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebuildReport {
    pub target_dir: String,
    pub messages_indexed: u64,
    pub articles_indexed: u64,
    pub moments_indexed: u64,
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

    /// Return lexical message IDs + facets without hydrating SQLite rows (used by hybrid RRF).
    pub fn search_message_ids_with_maps(
        &self,
        db: &ArchiveDb,
        q: &MessageSearchQuery,
        ord_maps: Option<&OrdMaps>,
        on_full_fallback: Option<&mut dyn FnMut(&OrdMaps)>,
    ) -> Result<MessageIdSearchResponse> {
        execute_message_search_ids(db, &self.messages, q, ord_maps, on_full_fallback)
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
            || q.tag.as_deref().is_some_and(|t| !t.trim().is_empty())
            || q.has_image
            || q.same_image;
        if q.text.trim().is_empty() && !has_filter {
            return Ok(0);
        }
        let mut lex_q = Query {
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
            mode: q.mode,
            fallback: false,
            tz_offset_mins: q.tz_offset_mins,
        };
        let cnt = self.messages.count(&lex_q)?;
        if cnt == 0
            && !q.same_image
            && q.mode == SearchMode::Smart
            && !q.text.trim().is_empty()
            && lexical::query_has_unquoted_clauses(&q.text)
        {
            lex_q.fallback = true;
            return self.messages.count(&lex_q);
        }
        Ok(cnt)
    }

    /// Tag-aware count query (delegates to `count_messages` when `q.tag` is unset).
    pub fn count_messages_with_db(&self, db: &ArchiveDb, q: &MessageSearchQuery) -> Result<usize> {
        if q.tag.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            let mut cq = q.clone();
            cq.limit = 1;
            cq.skip_facets = true;
            cq.cursor = None;
            return Ok(execute_message_search(db, &self.messages, &cq, None, None)?.total);
        }
        self.count_messages(q)
    }
}

pub(super) fn can_try_smart_fallback(mode: SearchMode, text: &str) -> bool {
    mode == SearchMode::Smart
        && !text.trim().is_empty()
        && lexical::query_has_unquoted_clauses(text)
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

#[cfg(test)]
mod tests;
