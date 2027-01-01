//! V2 Tantivy message-first lexical search index (`mixed-clause-v1`).
//!
//! One live Tantivy document represents one current logical root message within an epoch-scoped
//! index. Independent passages (body, OCR, forward, voice, file) are indexed as distinct field
//! values in `{kind}_pair` (positional adjacent unit pairs) and `{kind}_unit` (basic standalone
//! units) without storing original text in Tantivy.

mod analyzer;
pub(crate) use analyzer::passage_spans;
pub use analyzer::{
    fts5_compile_match_expr, fts5_compile_match_expr_with_mode, fts5_encode_passage, is_han,
    query_has_unquoted_clauses, SearchMode,
};
mod collector;
mod min_should;
mod schema;
mod st_table;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::ops::Bound;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use tantivy::collector::Count;
use tantivy::directory::MmapDirectory;
use tantivy::merge_policy::NoMergePolicy;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, FuzzyTermQuery,
    Occur, PhraseQuery, Query as TantivyQuery, RangeQuery, TermQuery,
};
use tantivy::schema::{IndexRecordOption, Term};
use tantivy::{Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Searcher, SegmentId};

use self::analyzer::{
    encode_pair, encode_unit, expand_pair_variants, expand_phrase_variants, expand_unit_variants,
    match_spans, match_spans_for_mode, parse_query_clauses, parse_smart_query_clauses, QueryClause,
    Unit, UnitClass, MIN_ASCII_FUZZY_LEN,
};
use self::collector::{ChronologicalFacetCollector, RelevanceFacetCollector};
use self::min_should::min_should_match_query;
#[allow(unused_imports)]
pub(crate) use self::collector::{
    FACET_ALL, FACET_DAY, FACET_KIND, FACET_MONTH, FACET_NONE, FACET_ROOM, FACET_SENDER,
};
use self::schema::{
    build_schema, build_tantivy_document, validate_schema, CommitMeta, SchemaFields, SourceKind,
    FIELD_EVENT_TIME,
};

/// Default IndexWriter heap budget (64 MiB across 2 indexing threads).
const DEFAULT_WRITER_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_WRITER_THREADS: usize = 2;

/// Lightweight incremental writer heap budget (15 MiB on a single indexing thread).
const INCREMENTAL_WRITER_BUDGET_BYTES: usize = 15 * 1024 * 1024;
const INCREMENTAL_WRITER_THREADS: usize = 1;

/// Disjoint size-tiered synchronous compaction bands for short-lived CLI writers running with
/// `NoMergePolicy`.
///
/// Each band `[min_docs, max_docs)` satisfies `threshold * max(min_docs, 1) >= max_docs`,
/// so merging `threshold..=max_merge` segments from a band graduates the result directly to the
/// next band in a single merge instead of repeatedly rewriting a growing segment alongside tiny
/// 1-doc realtime commits. Large base segments (`>= 200_000` docs, e.g. from `wx-db rebuild`) are
/// never rewritten on incremental commits.
#[derive(Debug, Clone, Copy)]
struct CompactionBand {
    min_docs: u32,
    max_docs: u32,
    threshold: usize,
    max_merge: usize,
}

const COMPACT_SEGMENT_THRESHOLD: usize = 32;
const BASE_SEGMENT_MIN_DOCS: u32 = 200_000;
const COMPACTION_BANDS: [CompactionBand; 4] = [
    CompactionBand {
        min_docs: 0,
        max_docs: 32,
        threshold: COMPACT_SEGMENT_THRESHOLD,
        max_merge: 64,
    },
    CompactionBand {
        min_docs: 32,
        max_docs: 1_024,
        threshold: 32,
        max_merge: 64,
    },
    CompactionBand {
        min_docs: 1_024,
        max_docs: 16_384,
        threshold: 16,
        max_merge: 32,
    },
    CompactionBand {
        min_docs: 16_384,
        max_docs: BASE_SEGMENT_MIN_DOCS,
        threshold: 13,
        max_merge: 16,
    },
];

/// One logical root message document to index.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Document {
    pub key: u64,
    pub version: u64,
    pub room: u64,
    pub sender: u64,
    pub time: i64,
    pub order: i64,
    pub has_image: bool,
    pub passages: Vec<Passage>,
}

/// One independent searchable passage belonging to a root `Document`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Passage {
    pub kind: String,
    pub text: String,
}

/// One winning root message hit returned from `Lexical::search`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Hit {
    pub key: u64,
    pub version: u64,
}

/// Exact search results, untruncated room/sender/month/day/kind facets, and bounded top-K hits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Results {
    pub total: usize,
    pub facets: BTreeMap<u64, usize>,
    pub sender_facets: BTreeMap<u64, usize>,
    pub month_facets: BTreeMap<String, usize>,
    #[serde(default)]
    pub day_facets: BTreeMap<String, usize>,
    #[serde(default)]
    pub single_kind_counts: [u64; 5],
    #[serde(default)]
    pub multi_kind_mask: u8,
    pub hits: Vec<Hit>,
    pub next_cursor: Option<String>,
}

pub fn unix_secs_to_month_string(ts: i64) -> Option<String> {
    unix_secs_to_month_string_with_tz(ts, 0)
}

pub fn unix_secs_to_month_string_with_tz(ts: i64, tz_offset_mins: i32) -> Option<String> {
    let tz_secs = collector::clamp_tz_secs(tz_offset_mins);
    collector::unix_secs_to_month_key_with_tz(ts, tz_secs).map(collector::format_month_key)
}

pub fn unix_secs_to_day_string_with_tz(ts: i64, tz_offset_mins: i32) -> Option<String> {
    let tz_secs = collector::clamp_tz_secs(tz_offset_mins);
    collector::unix_secs_to_day_key(ts, tz_secs).map(collector::format_day_key)
}

fn parse_chrono_cursor(raw: &str) -> Result<(i64, i64, u64)> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 4 || parts[0] != "c" {
        bail!("invalid chronological cursor");
    }
    Ok((
        parts[1].parse::<i64>()?,
        parts[2].parse::<i64>()?,
        parts[3].parse::<u64>()?,
    ))
}

fn parse_rel_cursor(raw: &str) -> Result<(u32, i64, i64, u64)> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 5 || parts[0] != "r" {
        bail!("invalid relevance cursor");
    }
    if parts[1].len() != 8 || !parts[1].bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid relevance cursor");
    }
    Ok((
        u32::from_str_radix(parts[1], 16)?,
        parts[2].parse::<i64>()?,
        parts[3].parse::<i64>()?,
        parts[4].parse::<u64>()?,
    ))
}

/// Typed lexical query plan.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub room: Option<u64>,
    pub sender: Option<u64>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub kind: Option<String>,
    pub has_image: bool,
    pub exclude: Option<String>,
    pub limit: usize,
    pub relevance: bool,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub fallback: bool,
    #[serde(default)]
    pub tz_offset_mins: i32,
}

#[derive(Clone)]
struct PublishedSnapshot {
    searcher: Searcher,
    seq: u64,
}

/// A cheap pin on a committed searcher. It owns neither the writer nor the
/// reloadable reader, so a concurrent commit cannot change its hit set.
#[derive(Clone)]
pub(crate) struct LexicalReader {
    fields: SchemaFields,
    published: PublishedSnapshot,
}

/// Epoch-scoped Tantivy lexical index with single-writer incremental publication and
/// atomic `(Searcher, seq)` reader snapshots.
pub struct Lexical {
    #[allow(dead_code)]
    index: Index,
    reader: IndexReader,
    writer: Mutex<IndexWriter>,
    fields: SchemaFields,
    epoch: String,
    published: PublishedSnapshot,
    max_root_key: Option<u64>,
    pending_fresh_max_key: u64,
}

fn load_validated_commit_meta(index: &Index, epoch: &str) -> Result<CommitMeta> {
    let metas = index.load_metas()?;
    let payload = metas.payload.as_deref().ok_or_else(|| {
        anyhow!("existing lexical index is missing authoritative commit metadata payload")
    })?;
    let meta: CommitMeta = serde_json::from_str(payload)
        .context("failed to parse lexical index commit metadata payload")?;
    meta.validate(epoch)?;
    Ok(meta)
}

fn open_or_create_writer(
    dir: &Path,
    epoch: &str,
    num_threads: usize,
    writer_budget_bytes: usize,
) -> Result<(Index, SchemaFields, IndexWriter, u64, Option<u64>)> {
    if epoch.is_empty() {
        bail!("lexical index epoch must not be empty");
    }
    let threads = num_threads.max(1);
    let budget = writer_budget_bytes.max(threads * 15 * 1024 * 1024);

    fs::create_dir_all(dir)
        .with_context(|| format!("failed to create lexical index directory {}", dir.display()))?;
    let directory = MmapDirectory::open(dir)
        .with_context(|| format!("failed to open lexical index directory {}", dir.display()))?;

    if Index::exists(&directory)? {
        let index = Index::open(directory)
            .with_context(|| format!("failed to open Tantivy index in {}", dir.display()))?;
        let fields = validate_schema(&index.schema())?;
        let meta = load_validated_commit_meta(&index, epoch)?;
        let writer: IndexWriter = index.writer_with_num_threads(threads, budget)?;
        // Disable automatic background merging: short-lived CLI invocations exit right after
        // commit, which would abort LogMergePolicy merges mid-flight and cause segment explosion
        // & SSD write amplification. Bounded compaction runs explicitly via `compact_small_segments()`.
        writer.set_merge_policy(Box::new(NoMergePolicy));
        let max_root_key = meta.max_root_key.or_else(|| {
            index
                .searchable_segment_metas()
                .ok()
                .filter(|segs| segs.iter().all(|m| m.num_docs() == 0))
                .map(|_| 0)
        });
        Ok((index, fields, writer, meta.seq, max_root_key))
    } else {
        let (schema, fields) = build_schema();
        let index = Index::create(directory, schema, IndexSettings::default())
            .with_context(|| format!("failed to create Tantivy index in {}", dir.display()))?;
        let mut writer: IndexWriter = index.writer_with_num_threads(threads, budget)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));

        let init_meta = CommitMeta::with_max_root_key(epoch.to_string(), 0, Some(0));
        let payload = serde_json::to_string(&init_meta)?;
        let mut prepared = writer.prepare_commit()?;
        prepared.set_payload(&payload);
        prepared.commit()?;
        Ok((index, fields, writer, 0, Some(0)))
    }
}

struct ApplyContext<'a> {
    fields: &'a SchemaFields,
    epoch: &'a str,
    current_seq: u64,
    is_empty_index: bool,
    max_root_key: Option<u64>,
}

fn apply_ops_with_writer(
    writer: &mut IndexWriter,
    ctx: ApplyContext<'_>,
    appends: &[Document],
    upserts: &[Document],
    removed: &[u64],
    seq: u64,
) -> Result<Option<u64>> {
    if seq < ctx.current_seq {
        bail!(
            "cannot regress lexical sequence from {} to {}",
            ctx.current_seq,
            seq
        );
    }

    // Coalesce duplicate root keys within the batch (upserts override appends; last occurrence
    // wins) and validate all documents before mutating the writer so invalid inputs leave the
    // index untouched.
    let mut last_by_key: HashMap<u64, (bool, usize)> =
        HashMap::with_capacity(appends.len() + upserts.len());
    for (idx, doc) in appends.iter().enumerate() {
        last_by_key.insert(doc.key, (false, idx));
    }
    for (idx, doc) in upserts.iter().enumerate() {
        last_by_key.insert(doc.key, (true, idx));
    }

    let mut prepared_docs = Vec::with_capacity(last_by_key.len());
    let mut batch_max_key = 0u64;
    for (idx, doc) in appends.iter().enumerate() {
        if last_by_key.get(&doc.key).copied() == Some((false, idx)) {
            let tdoc = build_tantivy_document(ctx.fields, doc)?;
            batch_max_key = batch_max_key.max(doc.key);
            prepared_docs.push((doc.key, false, tdoc));
        }
    }
    for (idx, doc) in upserts.iter().enumerate() {
        if last_by_key.get(&doc.key).copied() == Some((true, idx)) {
            let tdoc = build_tantivy_document(ctx.fields, doc)?;
            batch_max_key = batch_max_key.max(doc.key);
            prepared_docs.push((doc.key, true, tdoc));
        }
    }

    let next_max_root_key = match ctx.max_root_key {
        Some(prev) => Some(prev.max(batch_max_key)),
        None if ctx.is_empty_index => Some(batch_max_key),
        None => None,
    };
    let payload = serde_json::to_string(&CommitMeta::with_max_root_key(
        ctx.epoch.to_string(),
        seq,
        next_max_root_key,
    ))?;
    let root_key_field = ctx.fields.root_key;

    let commit_res: Result<()> = (|| {
        if !ctx.is_empty_index {
            let mut delete_keys: HashSet<u64> =
                HashSet::with_capacity(removed.len() + upserts.len());
            for &key in removed {
                if delete_keys.insert(key) {
                    writer.delete_term(Term::from_field_u64(root_key_field, key));
                }
            }
            for &(key, is_upsert, _) in &prepared_docs {
                // Pure appends strictly above the committed `max_root_key` watermark cannot exist
                // in any prior segment (even after crash replay), so skip redundant tombstones.
                let can_skip_delete =
                    !is_upsert && ctx.max_root_key.is_some_and(|max_k| key > max_k);
                if !can_skip_delete && delete_keys.insert(key) {
                    writer.delete_term(Term::from_field_u64(root_key_field, key));
                }
            }
        }

        for (_, _, tdoc) in prepared_docs {
            writer.add_document(tdoc)?;
        }

        let mut prepared = writer.prepare_commit()?;
        prepared.set_payload(&payload);
        prepared.commit()?;
        Ok(())
    })();

    if let Err(err) = commit_res {
        let _ = writer.rollback();
        return Err(err);
    }

    Ok(next_max_root_key)
}

impl Lexical {
    /// Opens an existing scoped lexical index at `dir` or creates a new one bound to `epoch`.
    ///
    /// Existing indexes with a missing, malformed, or incompatible commit payload (`epoch`,
    /// schema version, or analyzer version) fail closed with an error.
    pub fn open(dir: &Path, epoch: &str) -> Result<Self> {
        Self::open_with_writer_config(
            dir,
            epoch,
            DEFAULT_WRITER_THREADS,
            DEFAULT_WRITER_BUDGET_BYTES,
        )
    }

    /// Opens a lightweight write-only incremental writer (1 thread, 15 MiB heap budget) that
    /// skips constructing or reloading an `IndexReader`. Ideal for short-lived `sync_dirty` runs.
    pub fn open_incremental(dir: &Path, epoch: &str) -> Result<LexicalWriter> {
        LexicalWriter::open(dir, epoch)
    }

    /// Opens or creates a scoped lexical index with explicit writer thread count and heap budget.
    pub fn open_with_writer_config(
        dir: &Path,
        epoch: &str,
        num_threads: usize,
        writer_budget_bytes: usize,
    ) -> Result<Self> {
        let (index, fields, writer, seq, max_root_key) =
            open_or_create_writer(dir, epoch, num_threads, writer_budget_bytes)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let published = PublishedSnapshot {
            searcher: reader.searcher(),
            seq,
        };

        Ok(Self {
            index,
            reader,
            writer: Mutex::new(writer),
            fields,
            epoch: epoch.to_string(),
            published,
            max_root_key,
            pending_fresh_max_key: 0,
        })
    }

    /// Returns the reader-visible committed sequence number paired with the published snapshot.
    #[inline]
    pub fn seq(&self) -> u64 {
        self.published.seq
    }

    /// Returns the number of live root documents in the published snapshot.
    #[inline]
    pub fn num_docs(&self) -> u64 {
        self.published.searcher.num_docs()
    }

    /// Returns the number of active segments in the published snapshot.
    #[inline]
    pub fn num_segments(&self) -> usize {
        self.published.searcher.segment_readers().len()
    }

    /// Atomically applies root replacements (`docs`) and tombstones (`removed`), commits with
    /// authoritative metadata payload `(epoch, seq, schema_version, analyzer_version)`, reloads
    /// the reader, and publishes the new `(Searcher, seq)` pair.
    ///
    /// If any document fails validation, no changes are written to the index and the published
    /// snapshot remains unchanged.
    pub fn apply(&mut self, docs: &[Document], removed: &[u64], seq: u64) -> Result<()> {
        let is_empty_index = self.published.searcher.num_docs() == 0;
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        let next_max_root_key = apply_ops_with_writer(
            writer,
            ApplyContext {
                fields: &self.fields,
                epoch: &self.epoch,
                current_seq: self.published.seq,
                is_empty_index,
                max_root_key: self.max_root_key,
            },
            &[],
            docs,
            removed,
            seq,
        )?;

        self.reader.reload()?;
        let new_searcher = self.reader.searcher();
        self.published = PublishedSnapshot {
            searcher: new_searcher,
            seq,
        };
        self.max_root_key = next_max_root_key;
        Ok(())
    }

    /// Streams a chunk of unique documents into a freshly created index without issuing
    /// per-document `delete_term` tombstones or intermediate commits. Call `commit_fresh`
    /// once all chunks have been added.
    pub fn add_fresh_docs(&mut self, docs: &[Document]) -> Result<()> {
        if docs.is_empty() {
            return Ok(());
        }
        let mut prepared = Vec::with_capacity(docs.len());
        let mut chunk_max = 0u64;
        for doc in docs {
            prepared.push(build_tantivy_document(&self.fields, doc)?);
            chunk_max = chunk_max.max(doc.key);
        }
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        for tdoc in prepared {
            writer.add_document(tdoc)?;
        }
        self.pending_fresh_max_key = self.pending_fresh_max_key.max(chunk_max);
        Ok(())
    }

    /// Commits all documents previously streamed via `add_fresh_docs` and reloads the reader.
    pub fn commit_fresh(&mut self, seq: u64) -> Result<()> {
        let next_max_root_key = match self.max_root_key {
            Some(prev) => Some(prev.max(self.pending_fresh_max_key)),
            None if self.published.searcher.num_docs() == 0 => Some(self.pending_fresh_max_key),
            None => None,
        };
        let payload = serde_json::to_string(&CommitMeta::with_max_root_key(
            self.epoch.clone(),
            seq,
            next_max_root_key,
        ))?;
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        let commit_res: Result<()> = (|| {
            let mut prepared = writer.prepare_commit()?;
            prepared.set_payload(&payload);
            prepared.commit()?;
            Ok(())
        })();
        if let Err(err) = commit_res {
            let _ = writer.rollback();
            self.pending_fresh_max_key = 0;
            return Err(err);
        }
        self.reader.reload()?;
        let new_searcher = self.reader.searcher();
        self.published = PublishedSnapshot {
            searcher: new_searcher,
            seq,
        };
        self.max_root_key = next_max_root_key;
        self.pending_fresh_max_key = 0;
        Ok(())
    }

    /// Synchronously compacts accumulated small/medium incremental segments without touching
    /// large base segments (from `wx-db rebuild`), waiting for merge completion and file GC
    /// before returning so short-lived CLI processes never leave aborted `.tmp*` merge files.
    ///
    /// Returns the number of segments merged (0 when below threshold).
    pub fn compact_small_segments(&mut self) -> Result<usize> {
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        let total_merged = compact_segments_in_bands(&self.index, writer, &COMPACTION_BANDS)?;
        if total_merged > 0 {
            self.reader.reload()?;
            self.published.searcher = self.reader.searcher();
        }
        Ok(total_merged)
    }

    /// Executes a typed lexical query against the currently published snapshot.
    pub fn search(&self, q: &Query) -> Result<Results> {
        self.snapshot().page(q, None)
    }
    pub(crate) fn snapshot(&self) -> LexicalReader {
        LexicalReader {
            fields: self.fields,
            published: self.published.clone(),
        }
    }
}

fn compact_segments_in_bands(
    index: &Index,
    writer: &mut IndexWriter,
    bands: &[CompactionBand],
) -> Result<usize> {
    let mut total_merged = 0usize;
    for band in bands {
        let mut candidates: Vec<(u32, SegmentId)> = index
            .searchable_segment_metas()?
            .into_iter()
            .filter(|m| {
                let docs = m.num_docs();
                docs >= band.min_docs && docs < band.max_docs
            })
            .map(|m| (m.num_docs(), m.id()))
            .collect();
        if candidates.len() < band.threshold {
            continue;
        }
        candidates.sort_by_key(|(docs, _)| *docs);
        let ids: Vec<SegmentId> = candidates
            .into_iter()
            .take(band.max_merge)
            .map(|(_, id)| id)
            .collect();
        let count = ids.len();
        let _ = writer.merge(&ids).wait()?;
        let _ = writer.garbage_collect_files().wait()?;
        total_merged += count;
    }
    Ok(total_merged)
}

/// Lightweight write-only incremental Tantivy writer (1 indexing thread, 15 MiB heap budget)
/// that avoids opening or reloading an `IndexReader`.
pub struct LexicalWriter {
    index: Index,
    writer: IndexWriter,
    fields: SchemaFields,
    epoch: String,
    seq: u64,
    max_root_key: Option<u64>,
}

impl LexicalWriter {
    pub fn open(dir: &Path, epoch: &str) -> Result<Self> {
        let (index, fields, writer, seq, max_root_key) = open_or_create_writer(
            dir,
            epoch,
            INCREMENTAL_WRITER_THREADS,
            INCREMENTAL_WRITER_BUDGET_BYTES,
        )?;
        Ok(Self {
            index,
            writer,
            fields,
            epoch: epoch.to_string(),
            seq,
            max_root_key,
        })
    }

    #[inline]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    #[inline]
    pub fn max_root_key(&self) -> Option<u64> {
        self.max_root_key
    }

    /// Atomically applies replacements and tombstones and commits without reloading any reader.
    pub fn apply(&mut self, docs: &[Document], removed: &[u64], seq: u64) -> Result<()> {
        self.apply_with_appends(&[], docs, removed, seq)
    }

    /// Atomically applies pure appends (skipping `delete_term` when strictly above the committed
    /// `max_root_key`), replacements (`upserts`), and tombstones (`removed`), and commits without
    /// reloading any reader.
    pub fn apply_with_appends(
        &mut self,
        appends: &[Document],
        upserts: &[Document],
        removed: &[u64],
        seq: u64,
    ) -> Result<()> {
        let is_empty_index = self
            .index
            .searchable_segment_metas()?
            .iter()
            .all(|m| m.num_docs() == 0);
        let next_max_root_key = apply_ops_with_writer(
            &mut self.writer,
            ApplyContext {
                fields: &self.fields,
                epoch: &self.epoch,
                current_seq: self.seq,
                is_empty_index,
                max_root_key: self.max_root_key,
            },
            appends,
            upserts,
            removed,
            seq,
        )?;
        self.seq = seq;
        self.max_root_key = next_max_root_key;
        Ok(())
    }

    /// Synchronously compacts segments. When `run_heavy_compaction` is false, only Band 0
    /// (tiny segments `[0, 32)`) is compacted so synchronous HTTP paths stay fast.
    pub fn compact_small_segments(&mut self, run_heavy_compaction: bool) -> Result<usize> {
        let bands = if run_heavy_compaction {
            &COMPACTION_BANDS[..]
        } else {
            &COMPACTION_BANDS[..1]
        };
        compact_segments_in_bands(&self.index, &mut self.writer, bands)
    }
}

/// Segment composition of a published search snapshot. Counts use live documents, like compaction.
#[derive(Debug, Default, Serialize)]
pub struct SegmentStats {
    pub total_segments: usize,
    pub base_segments: usize,
    pub mergeable_segments: usize,
    pub tiny_segments: usize,
    pub documents: u64,
}

impl SegmentStats {
    fn from_doc_counts(counts: impl IntoIterator<Item = u32>) -> Self {
        let mut stats = Self::default();
        for count in counts {
            stats.total_segments += 1;
            stats.documents += u64::from(count);
            if count >= BASE_SEGMENT_MIN_DOCS {
                stats.base_segments += 1;
            } else {
                stats.mergeable_segments += 1;
                if count < COMPACTION_BANDS[0].max_docs {
                    stats.tiny_segments += 1;
                }
            }
        }
        stats
    }
}

/// Read-only Tantivy lexical reader that never opens an `IndexWriter` or acquires the
/// exclusive writer lock, suitable for concurrent read-only `wx-db web` and CLI queries.
pub struct LexicalReadOnly {
    index: Index,
    reader: IndexReader,
    fields: SchemaFields,
    epoch: String,
    published: PublishedSnapshot,
}

impl LexicalReadOnly {
    /// Opens an existing scoped lexical index read-only and validates its commit metadata.
    pub fn open(dir: &Path, epoch: &str) -> Result<Self> {
        if epoch.is_empty() {
            bail!("lexical index epoch must not be empty");
        }
        let directory = MmapDirectory::open(dir)
            .with_context(|| format!("failed to open lexical index directory {}", dir.display()))?;
        if !Index::exists(&directory)? {
            bail!("lexical index does not exist in {}", dir.display());
        }
        let index = Index::open(directory)
            .with_context(|| format!("failed to open Tantivy index in {}", dir.display()))?;
        let fields = validate_schema(&index.schema())?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;
        let published = Self::load_snapshot(&index, &reader, epoch)?;
        Ok(Self {
            index,
            reader,
            fields,
            epoch: epoch.to_string(),
            published,
        })
    }

    fn load_snapshot(
        index: &Index,
        reader: &IndexReader,
        epoch: &str,
    ) -> Result<PublishedSnapshot> {
        reader.reload()?;
        let searcher = reader.searcher();
        let meta = load_validated_commit_meta(index, epoch)?;
        Ok(PublishedSnapshot {
            searcher,
            seq: meta.seq,
        })
    }

    /// Reloads the reader to observe new commits and release deleted segment handles.
    pub fn reload(&mut self) -> Result<()> {
        self.published = Self::load_snapshot(&self.index, &self.reader, &self.epoch)?;
        Ok(())
    }

    pub fn seq(&self) -> u64 {
        self.published.seq
    }

    pub fn num_docs(&self) -> u64 {
        self.published.searcher.num_docs()
    }

    pub fn segment_stats(&self) -> SegmentStats {
        SegmentStats::from_doc_counts(
            self.published
                .searcher
                .segment_readers()
                .iter()
                .map(|r| r.num_docs()),
        )
    }

    pub fn search(&self, q: &Query) -> Result<Results> {
        self.search_cursor_with_facets(q, None, FACET_ALL)
    }

    pub(crate) fn search_with_facets(&self, q: &Query, facet_mask: u8) -> Result<Results> {
        self.search_cursor_with_facets(q, None, facet_mask)
    }

    /// Fast count-only search using Tantivy's `Count` collector without fast-field or facet overhead.
    pub fn count(&self, q: &Query) -> Result<usize> {
        let reader = LexicalReader {
            fields: self.fields,
            published: self.published.clone(),
        };
        reader.count(q)
    }

    #[cfg(test)]
    pub(crate) fn search_cursor(&self, q: &Query, cursor: Option<&str>) -> Result<Results> {
        self.search_cursor_with_facets(q, cursor, FACET_ALL)
    }

    pub(crate) fn search_with_facets_allow_all(
        &self,
        q: &Query,
        facet_mask: u8,
    ) -> Result<Results> {
        let reader = LexicalReader {
            fields: self.fields,
            published: self.published.clone(),
        };
        reader.page_with_rel_opts(q, None, None, facet_mask, true)
    }

    pub(crate) fn search_cursor_with_facets(
        &self,
        q: &Query,
        cursor: Option<&str>,
        facet_mask: u8,
    ) -> Result<Results> {
        let reader = LexicalReader {
            fields: self.fields,
            published: self.published.clone(),
        };
        let (chrono_cur, rel_cur) = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            None => (None, None),
            Some(c) if q.relevance => (None, Some(parse_rel_cursor(c)?)),
            Some(c) => (Some(parse_chrono_cursor(c)?), None),
        };
        reader.page_with_rel(q, chrono_cur, rel_cur, facet_mask)
    }
}

/// Compiles a `kind_mask` bit filter matching all 5-bit masks (0..32) that have `kind`'s bit set.
fn compile_kind_mask_filter(field: tantivy::schema::Field, kind: SourceKind) -> Box<dyn TantivyQuery> {
    let bit = 1u64 << (kind as u32);
    let mut subqueries: Vec<Box<dyn TantivyQuery>> = Vec::with_capacity(16);
    for mask in 1u64..32 {
        if (mask & bit) != 0 {
            subqueries.push(Box::new(TermQuery::new(
                Term::from_field_u64(field, mask),
                IndexRecordOption::Basic,
            )));
        }
    }
    Box::new(BooleanQuery::union(subqueries))
}

impl LexicalReader {
    fn compile_root_query(
        &self,
        q: &Query,
        allow_unfiltered: bool,
    ) -> Result<Option<Box<dyn TantivyQuery>>> {
        let eligible_kinds: Vec<SourceKind> = match q.kind.as_deref() {
            Some(k) => vec![SourceKind::parse(k)?],
            None => SourceKind::ALL.to_vec(),
        };

        let has_structural_filter = q.room.is_some()
            || q.sender.is_some()
            || q.after.is_some()
            || q.before.is_some()
            || q.has_image
            || q.kind.is_some();

        let (positive_clauses, negative_clauses): (Vec<QueryClause>, Vec<Vec<Unit>>) =
            match q.mode {
                SearchMode::Exact => {
                    let pos = if q.text.trim().is_empty()
                        && (has_structural_filter || allow_unfiltered)
                    {
                        Vec::new()
                    } else {
                        parse_query_clauses(&q.text)?
                            .into_iter()
                            .map(|units| QueryClause { units, exact: true })
                            .collect()
                    };
                    let neg = match q.exclude.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(ex) => parse_query_clauses(ex)?,
                        None => Vec::new(),
                    };
                    (pos, neg)
                }
                SearchMode::Smart => {
                    let pos = if q.text.trim().is_empty() {
                        if has_structural_filter || allow_unfiltered {
                            Vec::new()
                        } else {
                            return Ok(None);
                        }
                    } else {
                        let parsed = parse_smart_query_clauses(&q.text)?;
                        if parsed.is_empty() {
                            // Pure punctuation/unsupported input in Smart mode yields 0 hits cleanly.
                            return Ok(None);
                        }
                        parsed
                    };
                    let neg = match q.exclude.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(ex) => parse_smart_query_clauses(ex)?
                            .into_iter()
                            .map(|c| c.units)
                            .collect(),
                        None => Vec::new(),
                    };
                    (pos, neg)
                }
            };

        // Half-open [after, before) empty range short-circuit after validating query syntax.
        if let (Some(a), Some(b)) = (q.after, q.before) {
            if a >= b {
                return Ok(None);
            }
        }
        // If upper bound is i64::MIN, no valid known timestamp can satisfy time < i64::MIN.
        if q.before == Some(i64::MIN) {
            return Ok(None);
        }

        let mut root_clauses: Vec<(Occur, Box<dyn TantivyQuery>)> = Vec::new();

        if q.mode == SearchMode::Exact {
            for clause in &positive_clauses {
                let compiled =
                    compile_clause(&self.fields, &clause.units, &eligible_kinds, q.relevance)?;
                root_clauses.push((Occur::Must, compiled));
            }
        } else {
            let mut smart_unquoted: Vec<Box<dyn TantivyQuery>> = Vec::new();
            for clause in &positive_clauses {
                if clause.exact {
                    let compiled =
                        compile_clause(&self.fields, &clause.units, &eligible_kinds, q.relevance)?;
                    root_clauses.push((Occur::Must, compiled));
                } else {
                    let compiled = compile_smart_clause(
                        &self.fields,
                        &clause.units,
                        &eligible_kinds,
                        q.relevance,
                        q.fallback,
                    )?;
                    smart_unquoted.push(compiled);
                }
            }
            if !smart_unquoted.is_empty() {
                let k = smart_unquoted.len();
                if k == 1 {
                    root_clauses.push((Occur::Must, smart_unquoted.pop().unwrap()));
                } else if q.fallback {
                    let min_match = (k / 2).max(1);
                    root_clauses.push((
                        Occur::Must,
                        min_should_match_query(smart_unquoted, min_match),
                    ));
                } else if k == 2 {
                    for sub in smart_unquoted {
                        root_clauses.push((Occur::Must, sub));
                    }
                } else {
                    // For 3+ unquoted clauses, require ~2/3 quorum (`3->2, 4->3, 5->4, 6->4`);
                    // additive BM25 scoring naturally ranks full-match docs highest.
                    let min_match = (k * 2).div_ceil(3);
                    root_clauses.push((
                        Occur::Must,
                        min_should_match_query(smart_unquoted, min_match),
                    ));
                }
            }
        }

        // When filtering by `kind` without text clauses, intersect against indexed `kind_mask`.
        if positive_clauses.is_empty() {
            if let Some(k) = q.kind.as_deref() {
                let kind = SourceKind::parse(k)?;
                let filter = compile_kind_mask_filter(self.fields.kind_mask, kind);
                root_clauses.push((Occur::Must, maybe_neutralize(filter, q.relevance)));
            }
        }

        for clause in &negative_clauses {
            let compiled = compile_clause(&self.fields, clause, &eligible_kinds, false)?;
            root_clauses.push((Occur::MustNot, compiled));
        }

        if let Some(room) = q.room {
            let filter: Box<dyn TantivyQuery> = Box::new(TermQuery::new(
                Term::from_field_u64(self.fields.room_ord, room),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::Must, maybe_neutralize(filter, q.relevance)));
        }

        if let Some(sender) = q.sender {
            let filter: Box<dyn TantivyQuery> = Box::new(TermQuery::new(
                Term::from_field_u64(self.fields.sender_ord, sender),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::Must, maybe_neutralize(filter, q.relevance)));
        }

        if q.has_image {
            let filter: Box<dyn TantivyQuery> = Box::new(TermQuery::new(
                Term::from_field_u64(self.fields.has_image, 1),
                IndexRecordOption::Basic,
            ));
            root_clauses.push((Occur::Must, maybe_neutralize(filter, q.relevance)));
        }

        if q.after.is_some() || q.before.is_some() {
            // Half-open [after, before); unknown timestamps (i64::MIN) never satisfy a date range.
            let lower = match q.after {
                Some(a) if a > i64::MIN => Bound::Included(a),
                _ => Bound::Excluded(i64::MIN),
            };
            let upper = match q.before {
                Some(b) => Bound::Excluded(b),
                None => Bound::Unbounded,
            };
            let filter: Box<dyn TantivyQuery> = Box::new(RangeQuery::new_i64_bounds(
                FIELD_EVENT_TIME.to_string(),
                lower,
                upper,
            ));
            root_clauses.push((Occur::Must, maybe_neutralize(filter, q.relevance)));
        }

        // Tantivy BooleanQuery requires at least one positive clause when MustNot clauses exist.
        let has_positive = root_clauses.iter().any(|(occ, _)| *occ != Occur::MustNot);
        if !has_positive {
            root_clauses.push((Occur::Must, Box::new(AllQuery)));
        }

        let tantivy_query: Box<dyn TantivyQuery> =
            if root_clauses.len() == 1 && root_clauses[0].0 == Occur::Must {
                root_clauses.pop().unwrap().1
            } else {
                Box::new(BooleanQuery::new(root_clauses))
            };
        Ok(Some(tantivy_query))
    }

    fn count(&self, q: &Query) -> Result<usize> {
        let Some(tantivy_query) = self.compile_root_query(q, false)? else {
            return Ok(0);
        };
        Ok(self.published.searcher.search(&tantivy_query, &Count)?)
    }

    fn page(&self, q: &Query, boundary: Option<(i64, i64, u64)>) -> Result<Results> {
        self.page_with_rel(q, boundary, None, FACET_ALL)
    }

    fn page_with_rel(
        &self,
        q: &Query,
        boundary: Option<(i64, i64, u64)>,
        rel_boundary: Option<(u32, i64, i64, u64)>,
        facet_mask: u8,
    ) -> Result<Results> {
        self.page_with_rel_opts(q, boundary, rel_boundary, facet_mask, false)
    }

    fn page_with_rel_opts(
        &self,
        q: &Query,
        boundary: Option<(i64, i64, u64)>,
        rel_boundary: Option<(u32, i64, i64, u64)>,
        facet_mask: u8,
        allow_unfiltered: bool,
    ) -> Result<Results> {
        if q.relevance && boundary.is_some() {
            bail!("continuation requires chronological order");
        }
        let Some(tantivy_query) = self.compile_root_query(q, allow_unfiltered)? else {
            return Ok(Results {
                total: 0,
                facets: BTreeMap::new(),
                sender_facets: BTreeMap::new(),
                month_facets: BTreeMap::new(),
                day_facets: BTreeMap::new(),
                single_kind_counts: [0; 5],
                multi_kind_mask: 0,
                hits: Vec::new(),
                next_cursor: None,
            });
        };

        let searcher = &self.published.searcher;

        let results = if q.relevance {
            let mut collector = RelevanceFacetCollector::new(q.limit, q.room);
            collector.boundary = rel_boundary;
            collector.facet_mask = facet_mask;
            collector.tz_offset_mins = q.tz_offset_mins;
            searcher.search(&tantivy_query, &collector)?
        } else {
            let mut collector = ChronologicalFacetCollector::new(q.limit, q.room);
            collector.boundary = boundary;
            collector.facet_mask = facet_mask;
            collector.tz_offset_mins = q.tz_offset_mins;
            searcher.search(&tantivy_query, &collector)?
        };

        Ok(results)
    }
}

/// Computes original UTF-8 byte spans `(start, end)` in `text` for every positive clause match of
/// `query` under `mixed-clause-v1`.
///
/// Strictly overlapping windows are unioned (`next.start < cur.end`); merely touching matches
/// (`next.start == cur.end`) are preserved as separate spans.
pub fn spans(text: &str, query: &str) -> Result<Vec<(usize, usize)>> {
    match_spans(text, query)
}

/// Computes original UTF-8 byte spans `(start, end)` in `text` under `mode`.
pub fn spans_for_mode(text: &str, query: &str, mode: SearchMode) -> Result<Vec<(usize, usize)>> {
    match_spans_for_mode(text, query, mode)
}

fn maybe_neutralize(query: Box<dyn TantivyQuery>, relevance: bool) -> Box<dyn TantivyQuery> {
    if relevance {
        Box::new(ConstScoreQuery::new(query, 0.0))
    } else {
        query
    }
}

fn maybe_boost(query: Box<dyn TantivyQuery>, boost: f32, relevance: bool) -> Box<dyn TantivyQuery> {
    if relevance {
        Box::new(BoostQuery::new(query, boost))
    } else {
        query
    }
}

fn union_or_dismax(
    mut subqueries: Vec<Box<dyn TantivyQuery>>,
    relevance: bool,
) -> Box<dyn TantivyQuery> {
    if subqueries.len() == 1 {
        subqueries.pop().unwrap()
    } else if relevance {
        Box::new(DisjunctionMaxQuery::new(subqueries))
    } else {
        Box::new(BooleanQuery::union(subqueries))
    }
}

fn compile_unit_query(
    fields: &SchemaFields,
    unit: &Unit,
    kind: SourceKind,
    allow_st: bool,
    allow_ascii_fuzzy: bool,
    relevance: bool,
) -> Result<Box<dyn TantivyQuery>> {
    let field = fields.unit(kind);
    if unit.class == UnitClass::Han && allow_st {
        let vars = expand_unit_variants(unit);
        let subqueries: Vec<Box<dyn TantivyQuery>> = vars
            .into_iter()
            .map(|v| {
                Box::new(TermQuery::new(
                    Term::from_field_text(field, &v),
                    IndexRecordOption::Basic,
                )) as Box<dyn TantivyQuery>
            })
            .collect();
        return Ok(union_or_dismax(subqueries, relevance));
    }

    let encoded = encode_unit(unit)?;
    if unit.class == UnitClass::Letter
        && allow_ascii_fuzzy
        && encoded.len() >= MIN_ASCII_FUZZY_LEN
    {
        let term = Term::from_field_text(field, encoded);
        let fuzzy: Box<dyn TantivyQuery> = Box::new(FuzzyTermQuery::new(term.clone(), 1, true));
        if relevance {
            let exact: Box<dyn TantivyQuery> = Box::new(BoostQuery::new(
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                6.0,
            ));
            return Ok(Box::new(BooleanQuery::union(vec![exact, fuzzy])));
        }
        return Ok(fuzzy);
    }

    Ok(Box::new(TermQuery::new(
        Term::from_field_text(field, encoded),
        IndexRecordOption::Basic,
    )))
}

fn compile_pair_query(
    fields: &SchemaFields,
    left: &Unit,
    right: &Unit,
    kind: SourceKind,
    allow_st: bool,
    relevance: bool,
) -> Result<Box<dyn TantivyQuery>> {
    let field = fields.pair(kind);
    let opt = if relevance {
        IndexRecordOption::WithFreqs
    } else {
        IndexRecordOption::Basic
    };
    let vars = if allow_st {
        expand_pair_variants(left, right)?
    } else {
        vec![encode_pair(left, right)?]
    };
    let subqueries: Vec<Box<dyn TantivyQuery>> = vars
        .into_iter()
        .map(|v| {
            Box::new(TermQuery::new(Term::from_field_text(field, &v), opt))
                as Box<dyn TantivyQuery>
        })
        .collect();
    Ok(union_or_dismax(subqueries, relevance))
}

fn compile_exact_phrase_variants(
    fields: &SchemaFields,
    units: &[Unit],
    kind: SourceKind,
    allow_st: bool,
    relevance: bool,
) -> Result<Box<dyn TantivyQuery>> {
    let field = fields.pair(kind);
    let phrases = if allow_st {
        expand_phrase_variants(units)?
    } else {
        let mut pairs = Vec::with_capacity(units.len() - 1);
        for pair in units.windows(2) {
            pairs.push(encode_pair(&pair[0], &pair[1])?);
        }
        vec![pairs]
    };
    let subqueries: Vec<Box<dyn TantivyQuery>> = phrases
        .into_iter()
        .map(|pairs| {
            let terms: Vec<Term> = pairs
                .into_iter()
                .map(|p| Term::from_field_text(field, &p))
                .collect();
            Box::new(PhraseQuery::new(terms)) as Box<dyn TantivyQuery>
        })
        .collect();
    Ok(union_or_dismax(subqueries, relevance))
}

fn compile_relaxed_clause_for_kind(
    fields: &SchemaFields,
    units: &[Unit],
    kind: SourceKind,
    relevance: bool,
    fallback: bool,
) -> Result<Box<dyn TantivyQuery>> {
    let m = units.len();
    match m {
        0 => bail!("cannot compile empty clause"),
        1 => compile_unit_query(fields, &units[0], kind, true, true, relevance),
        2 => {
            let all_units = BooleanQuery::intersection(vec![
                compile_unit_query(fields, &units[0], kind, true, true, relevance)?,
                compile_unit_query(fields, &units[1], kind, true, true, relevance)?,
            ]);
            if relevance {
                let exact_pair = maybe_boost(
                    compile_pair_query(fields, &units[0], &units[1], kind, true, true)?,
                    8.0,
                    true,
                );
                let relaxed = maybe_boost(Box::new(all_units), 1.5, true);
                Ok(Box::new(BooleanQuery::union(vec![exact_pair, relaxed])))
            } else {
                Ok(Box::new(all_units))
            }
        }
        3 => {
            let pair_queries: Vec<Box<dyn TantivyQuery>> = units
                .windows(2)
                .map(|w| compile_pair_query(fields, &w[0], &w[1], kind, true, relevance))
                .collect::<Result<Vec<_>>>()?;
            let unit_queries: Vec<Box<dyn TantivyQuery>> = units
                .iter()
                .map(|u| compile_unit_query(fields, u, kind, true, true, relevance))
                .collect::<Result<Vec<_>>>()?;

            if fallback {
                let any_pair = maybe_boost(
                    Box::new(BooleanQuery::union(pair_queries)),
                    4.0,
                    relevance,
                );
                let two_of_three_units = maybe_boost(
                    min_should_match_query(unit_queries, 2),
                    1.0,
                    relevance,
                );
                Ok(Box::new(BooleanQuery::union(vec![
                    any_pair,
                    two_of_three_units,
                ])))
            } else {
                let all_units: Box<dyn TantivyQuery> =
                    Box::new(BooleanQuery::intersection(unit_queries));
                if relevance {
                    let exact = maybe_boost(
                        compile_exact_phrase_variants(fields, units, kind, true, true)?,
                        10.0,
                        true,
                    );
                    let pair_signal = maybe_boost(
                        Box::new(BooleanQuery::union(pair_queries)),
                        3.0,
                        true,
                    );
                    // Require all 3 units (no single-pair noise), while boosting exact phrase
                    // and adjacent-pair hits strongly above scattered co-occurrences.
                    Ok(Box::new(BooleanQuery::new(vec![
                        (Occur::Must, all_units),
                        (Occur::Should, exact),
                        (Occur::Should, pair_signal),
                    ])))
                } else {
                    Ok(all_units)
                }
            }
        }
        4 => {
            let pair_queries: Vec<Box<dyn TantivyQuery>> = units
                .windows(2)
                .map(|w| compile_pair_query(fields, &w[0], &w[1], kind, true, relevance))
                .collect::<Result<Vec<_>>>()?;
            let unit_queries: Vec<Box<dyn TantivyQuery>> = units
                .iter()
                .map(|u| compile_unit_query(fields, u, kind, true, true, relevance))
                .collect::<Result<Vec<_>>>()?;

            if fallback {
                let any_pair = maybe_boost(
                    Box::new(BooleanQuery::union(pair_queries)),
                    3.0,
                    relevance,
                );
                let three_units = maybe_boost(
                    min_should_match_query(unit_queries, 3),
                    1.5,
                    relevance,
                );
                Ok(Box::new(BooleanQuery::union(vec![any_pair, three_units])))
            } else {
                let pair_queries_clone: Vec<Box<dyn TantivyQuery>> =
                    pair_queries.iter().map(|q| q.box_clone()).collect();
                let two_pairs = maybe_boost(
                    min_should_match_query(pair_queries, 2),
                    4.0,
                    relevance,
                );
                // Interior 1-char typo guard: 1/3 pair AND 3/4 units (catches `报消发票`, `身价证号`
                // while rejecting unrelated messages containing only a single 2-char word).
                let interior_typo: Box<dyn TantivyQuery> = maybe_boost(
                    Box::new(BooleanQuery::intersection(vec![
                        Box::new(BooleanQuery::union(pair_queries_clone)),
                        min_should_match_query(unit_queries, 3),
                    ])),
                    2.5,
                    relevance,
                );
                let mut branches = vec![two_pairs, interior_typo];
                if relevance {
                    branches.push(maybe_boost(
                        compile_exact_phrase_variants(fields, units, kind, true, true)?,
                        12.0,
                        true,
                    ));
                }
                Ok(Box::new(BooleanQuery::union(branches)))
            }
        }
        _ => {
            let p = m - 1;
            let pair_queries: Vec<Box<dyn TantivyQuery>> = units
                .windows(2)
                .map(|w| compile_pair_query(fields, &w[0], &w[1], kind, true, relevance))
                .collect::<Result<Vec<_>>>()?;

            if fallback {
                let min_pairs = (p / 3).max(1);
                Ok(maybe_boost(
                    min_should_match_query(pair_queries, min_pairs),
                    2.5,
                    relevance,
                ))
            } else {
                let min_pairs = if m <= 7 {
                    // 5->2/4, 6->3/5, 7->3/6 (survives any 1-char typo or insertion/reorder)
                    p.div_ceil(2)
                } else {
                    // Longer natural-language sentences: ~40% bigram coverage (min 3)
                    (p * 40).div_ceil(100).max(3)
                };
                let quorum = maybe_boost(
                    min_should_match_query(pair_queries, min_pairs),
                    4.0,
                    relevance,
                );
                if relevance {
                    let exact = maybe_boost(
                        compile_exact_phrase_variants(fields, units, kind, true, true)?,
                        14.0,
                        true,
                    );
                    Ok(Box::new(BooleanQuery::union(vec![exact, quorum])))
                } else {
                    Ok(quorum)
                }
            }
        }
    }
}

fn compile_smart_clause(
    fields: &SchemaFields,
    units: &[Unit],
    eligible_kinds: &[SourceKind],
    relevance: bool,
    fallback: bool,
) -> Result<Box<dyn TantivyQuery>> {
    if eligible_kinds.len() == 1 {
        return compile_relaxed_clause_for_kind(
            fields,
            units,
            eligible_kinds[0],
            relevance,
            fallback,
        );
    }

    let mut subqueries = Vec::with_capacity(eligible_kinds.len());
    for &kind in eligible_kinds {
        subqueries.push(compile_relaxed_clause_for_kind(
            fields,
            units,
            kind,
            relevance,
            fallback,
        )?);
    }
    Ok(union_or_dismax(subqueries, relevance))
}

fn compile_clause_for_kind(
    fields: &SchemaFields,
    units: &[Unit],
    kind: SourceKind,
    relevance: bool,
) -> Result<Box<dyn TantivyQuery>> {
    match units.len() {
        0 => bail!("cannot compile empty clause"),
        1 => {
            let encoded = encode_unit(&units[0])?;
            Ok(Box::new(TermQuery::new(
                Term::from_field_text(fields.unit(kind), encoded),
                IndexRecordOption::Basic,
            )))
        }
        2 => {
            let encoded = encode_pair(&units[0], &units[1])?;
            let opt = if relevance {
                IndexRecordOption::WithFreqs
            } else {
                IndexRecordOption::Basic
            };
            Ok(Box::new(TermQuery::new(
                Term::from_field_text(fields.pair(kind), &encoded),
                opt,
            )))
        }
        _ => {
            let mut terms = Vec::with_capacity(units.len() - 1);
            for pair in units.windows(2) {
                let encoded = encode_pair(&pair[0], &pair[1])?;
                terms.push(Term::from_field_text(fields.pair(kind), &encoded));
            }
            Ok(Box::new(PhraseQuery::new(terms)))
        }
    }
}

fn compile_clause(
    fields: &SchemaFields,
    units: &[Unit],
    eligible_kinds: &[SourceKind],
    relevance: bool,
) -> Result<Box<dyn TantivyQuery>> {
    if eligible_kinds.len() == 1 {
        return compile_clause_for_kind(fields, units, eligible_kinds[0], relevance);
    }

    let mut subqueries = Vec::with_capacity(eligible_kinds.len());
    for &kind in eligible_kinds {
        subqueries.push(compile_clause_for_kind(fields, units, kind, relevance)?);
    }

    if relevance {
        Ok(Box::new(DisjunctionMaxQuery::new(subqueries)))
    } else {
        Ok(Box::new(BooleanQuery::union(subqueries)))
    }
}

#[cfg(test)]
mod tests;
