//! V2 Tantivy message-first lexical search index (`mixed-clause-v1`).
//!
//! One live Tantivy document represents one current logical root message within an epoch-scoped
//! index. Independent passages (body, OCR, forward, voice, file) are indexed as distinct field
//! values in `{kind}_pair` (positional adjacent unit pairs) and `{kind}_unit` (basic standalone
//! units) without storing original text in Tantivy.

mod analyzer;
pub(crate) use analyzer::passage_spans;
pub use analyzer::{fts5_compile_match_expr, fts5_encode_passage};
mod collector;
mod schema;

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
    AllQuery, BooleanQuery, ConstScoreQuery, DisjunctionMaxQuery, Occur, PhraseQuery,
    Query as TantivyQuery, RangeQuery, TermQuery,
};
use tantivy::schema::{IndexRecordOption, Term};
use tantivy::{Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Searcher, SegmentId};

use self::analyzer::{encode_pair, encode_unit, match_spans, parse_query_clauses, Unit};
use self::collector::{ChronologicalFacetCollector, RelevanceFacetCollector};
#[allow(unused_imports)]
pub(crate) use self::collector::{
    FACET_ALL, FACET_KIND, FACET_MONTH, FACET_NONE, FACET_ROOM, FACET_SENDER,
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

/// Exact search results, untruncated room/sender/month/kind facets, and bounded top-K hits.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Results {
    pub total: usize,
    pub facets: BTreeMap<u64, usize>,
    pub sender_facets: BTreeMap<u64, usize>,
    pub month_facets: BTreeMap<String, usize>,
    #[serde(default)]
    pub single_kind_counts: [u64; 5],
    #[serde(default)]
    pub multi_kind_mask: u8,
    pub hits: Vec<Hit>,
    pub next_cursor: Option<String>,
}

pub(crate) fn unix_secs_to_month_string(ts: i64) -> Option<String> {
    collector::unix_secs_to_month_key(ts).map(|ym| {
        let year = ym.div_euclid(12);
        let month = ym.rem_euclid(12) + 1;
        format!("{year:04}-{month:02}")
    })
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
) -> Result<(Index, SchemaFields, IndexWriter, u64)> {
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
        Ok((index, fields, writer, meta.seq))
    } else {
        let (schema, fields) = build_schema();
        let index = Index::create(directory, schema, IndexSettings::default())
            .with_context(|| format!("failed to create Tantivy index in {}", dir.display()))?;
        let mut writer: IndexWriter = index.writer_with_num_threads(threads, budget)?;
        writer.set_merge_policy(Box::new(NoMergePolicy));

        let init_meta = CommitMeta::new(epoch.to_string(), 0);
        let payload = serde_json::to_string(&init_meta)?;
        let mut prepared = writer.prepare_commit()?;
        prepared.set_payload(&payload);
        prepared.commit()?;
        Ok((index, fields, writer, 0))
    }
}

struct ApplyContext<'a> {
    fields: &'a SchemaFields,
    epoch: &'a str,
    current_seq: u64,
    is_empty_index: bool,
}

fn apply_ops_with_writer(
    writer: &mut IndexWriter,
    ctx: ApplyContext<'_>,
    docs: &[Document],
    removed: &[u64],
    seq: u64,
) -> Result<()> {
    if seq < ctx.current_seq {
        bail!(
            "cannot regress lexical sequence from {} to {}",
            ctx.current_seq,
            seq
        );
    }

    // Coalesce duplicate root keys within the batch (last occurrence wins) and validate all
    // documents before mutating the writer so invalid inputs leave the index untouched.
    let mut last_idx_by_key: HashMap<u64, usize> = HashMap::with_capacity(docs.len());
    for (idx, doc) in docs.iter().enumerate() {
        last_idx_by_key.insert(doc.key, idx);
    }

    let mut prepared_docs = Vec::with_capacity(last_idx_by_key.len());
    for (idx, doc) in docs.iter().enumerate() {
        if last_idx_by_key.get(&doc.key).copied() == Some(idx) {
            let tdoc = build_tantivy_document(ctx.fields, doc)?;
            prepared_docs.push((doc.key, tdoc));
        }
    }

    let payload = serde_json::to_string(&CommitMeta::new(ctx.epoch.to_string(), seq))?;
    let root_key_field = ctx.fields.root_key;

    let commit_res: Result<()> = (|| {
        if !ctx.is_empty_index {
            let mut delete_keys: HashSet<u64> =
                HashSet::with_capacity(removed.len() + prepared_docs.len());
            for &key in removed {
                if delete_keys.insert(key) {
                    writer.delete_term(Term::from_field_u64(root_key_field, key));
                }
            }
            for (key, _) in &prepared_docs {
                if delete_keys.insert(*key) {
                    writer.delete_term(Term::from_field_u64(root_key_field, *key));
                }
            }
        }

        for (_, tdoc) in prepared_docs {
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

    Ok(())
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
        let (index, fields, writer, seq) =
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
        apply_ops_with_writer(
            writer,
            ApplyContext {
                fields: &self.fields,
                epoch: &self.epoch,
                current_seq: self.published.seq,
                is_empty_index,
            },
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
        for doc in docs {
            prepared.push(build_tantivy_document(&self.fields, doc)?);
        }
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        for tdoc in prepared {
            writer.add_document(tdoc)?;
        }
        Ok(())
    }

    /// Commits all documents previously streamed via `add_fresh_docs` and reloads the reader.
    pub fn commit_fresh(&mut self, seq: u64) -> Result<()> {
        let payload = serde_json::to_string(&CommitMeta::new(self.epoch.clone(), seq))?;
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
            return Err(err);
        }
        self.reader.reload()?;
        let new_searcher = self.reader.searcher();
        self.published = PublishedSnapshot {
            searcher: new_searcher,
            seq,
        };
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

    /// Waits for any background segment merges to finish and reloads the published reader.
    pub fn wait_merging_threads(&mut self) -> Result<()> {
        let writer = self
            .writer
            .get_mut()
            .map_err(|_| anyhow!("lexical index writer mutex poisoned"))?;
        writer.commit()?;
        // Wait by triggering a fresh reader reload after commit; explicit merge draining is
        // handled via commit + merge policy in Tantivy without dropping the long-lived writer.
        self.reader.reload()?;
        self.published.searcher = self.reader.searcher();
        Ok(())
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
}

impl LexicalWriter {
    pub fn open(dir: &Path, epoch: &str) -> Result<Self> {
        let (index, fields, writer, seq) = open_or_create_writer(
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
        })
    }

    #[inline]
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Atomically applies replacements and tombstones and commits without reloading any reader.
    pub fn apply(&mut self, docs: &[Document], removed: &[u64], seq: u64) -> Result<()> {
        let is_empty_index = self
            .index
            .searchable_segment_metas()?
            .iter()
            .all(|m| m.num_docs() == 0);
        apply_ops_with_writer(
            &mut self.writer,
            ApplyContext {
                fields: &self.fields,
                epoch: &self.epoch,
                current_seq: self.seq,
                is_empty_index,
            },
            docs,
            removed,
            seq,
        )?;
        self.seq = seq;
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

    pub fn search_cursor(&self, q: &Query, cursor: Option<&str>) -> Result<Results> {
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

        let positive_clauses = if q.text.trim().is_empty() && (has_structural_filter || allow_unfiltered) {
            Vec::new()
        } else {
            parse_query_clauses(&q.text)?
        };
        let negative_clauses = match q.exclude.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(ex) => parse_query_clauses(ex)?,
            None => Vec::new(),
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

        for clause in &positive_clauses {
            let compiled = compile_clause(&self.fields, clause, &eligible_kinds, q.relevance)?;
            root_clauses.push((Occur::Must, compiled));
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
            searcher.search(&tantivy_query, &collector)?
        } else {
            let mut collector = ChronologicalFacetCollector::new(q.limit, q.room);
            collector.boundary = boundary;
            collector.facet_mask = facet_mask;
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

fn maybe_neutralize(query: Box<dyn TantivyQuery>, relevance: bool) -> Box<dyn TantivyQuery> {
    if relevance {
        Box::new(ConstScoreQuery::new(query, 0.0))
    } else {
        query
    }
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
mod tests {
    use super::analyzer::{
        parse_single_clause, MAX_ENCODED_TERM_BYTES, MAX_PASSAGES_PER_DOC, MAX_QUERY_CLAUSES,
        MAX_UNITS_PER_CLAUSE,
    };
    use super::*;
    use regex::Regex;
    use tempfile::TempDir;

    #[test]
    fn segment_stats_use_compaction_boundaries() {
        let stats = SegmentStats::from_doc_counts([31, 32, 199_999, 200_000]);
        assert_eq!(stats.total_segments, 4);
        assert_eq!(stats.base_segments, 1);
        assert_eq!(stats.mergeable_segments, 3);
        assert_eq!(stats.tiny_segments, 1);
        assert_eq!(stats.documents, 400_062);
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn lexical_is_send_and_sync() {
        assert_send_sync::<Lexical>();
        assert_send_sync::<Document>();
        assert_send_sync::<Query>();
        assert_send_sync::<Results>();
    }

    // ========================================================================
    // Independent regex-based sliding-window oracle (T01 requirement)
    // ========================================================================

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum OracleClass {
        Han,
        Letter,
        Digit,
        Conn,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OracleUnit {
        class: OracleClass,
        text: String,
    }

    fn oracle_fold_char(c: char) -> char {
        let cp = c as u32;
        if (0xFF01..=0xFF5E).contains(&cp) {
            char::from_u32(cp - 0xFEE0).unwrap()
        } else {
            c
        }
    }

    fn oracle_runs(input: &str) -> Vec<Vec<OracleUnit>> {
        // Independent regex tokenizer over folded string (does not share code with analyzer.rs).
        let folded: String = input.chars().map(oracle_fold_char).collect();
        let re = Regex::new(
            r"(?x)
              (?P<han>[\u{3400}-\u{4DBF}\u{4E00}-\u{9FFF}\u{F900}-\u{FA6D}\u{FA70}-\u{FAD9}\u{20000}-\u{2A6DF}\u{2A700}-\u{2B739}\u{2B740}-\u{2B81D}\u{2B820}-\u{2CEA1}\u{2CEB0}-\u{2EBE0}\u{2EBF0}-\u{2EE5D}\u{2F800}-\u{2FA1D}\u{30000}-\u{3134A}\u{31350}-\u{323AF}\u{323B0}-\u{3347F}])
            | (?P<letter>[A-Za-z]+)
            | (?P<digit>[0-9]+)
            | (?P<conn>[.\-_])
            | (?P<hspace>[\x20\t\u{00A0}\u{3000}]+)
            | (?P<other>.)
            ",
        )
        .unwrap();

        #[derive(Debug, Clone)]
        enum Tok {
            Unit(OracleUnit),
            Conn(String),
            HSpace,
            Hard,
        }

        let mut raw = Vec::new();
        let mut cursor = 0;
        for m in re.captures_iter(&folded) {
            let full = m.get(0).unwrap();
            if full.start() > cursor {
                // Newlines are not matched by `.` without (?s)
                raw.push(Tok::Hard);
            }
            cursor = full.end();
            if let Some(h) = m.name("han") {
                raw.push(Tok::Unit(OracleUnit {
                    class: OracleClass::Han,
                    text: h.as_str().to_string(),
                }));
            } else if let Some(l) = m.name("letter") {
                raw.push(Tok::Unit(OracleUnit {
                    class: OracleClass::Letter,
                    text: l.as_str().to_ascii_lowercase(),
                }));
            } else if let Some(d) = m.name("digit") {
                raw.push(Tok::Unit(OracleUnit {
                    class: OracleClass::Digit,
                    text: d.as_str().to_string(),
                }));
            } else if let Some(c) = m.name("conn") {
                raw.push(Tok::Conn(c.as_str().to_string()));
            } else if m.name("hspace").is_some() {
                raw.push(Tok::HSpace);
            } else {
                raw.push(Tok::Hard);
            }
        }
        if cursor < folded.len() {
            raw.push(Tok::Hard);
        }

        let is_alnum = |t: Option<&Tok>| {
            matches!(
                t,
                Some(Tok::Unit(OracleUnit {
                    class: OracleClass::Letter | OracleClass::Digit,
                    ..
                }))
            )
        };

        let mut runs: Vec<Vec<OracleUnit>> = Vec::new();
        let mut cur: Vec<OracleUnit> = Vec::new();
        let mut saw_space = false;

        for i in 0..raw.len() {
            match &raw[i] {
                Tok::HSpace => {
                    saw_space = true;
                }
                Tok::Hard => {
                    if !cur.is_empty() {
                        runs.push(std::mem::take(&mut cur));
                    }
                    saw_space = false;
                }
                Tok::Conn(s) => {
                    let prev_ok = i > 0 && is_alnum(raw.get(i - 1));
                    let next_ok = is_alnum(raw.get(i + 1));
                    if prev_ok && next_ok && !saw_space {
                        cur.push(OracleUnit {
                            class: OracleClass::Conn,
                            text: s.clone(),
                        });
                    } else {
                        if !cur.is_empty() {
                            runs.push(std::mem::take(&mut cur));
                        }
                        saw_space = false;
                    }
                }
                Tok::Unit(u) => {
                    if saw_space {
                        let bridge = cur.last().is_some_and(|prev| {
                            prev.class != OracleClass::Conn && prev.class != u.class
                        });
                        if !bridge && !cur.is_empty() {
                            runs.push(std::mem::take(&mut cur));
                        }
                        saw_space = false;
                    }
                    cur.push(u.clone());
                }
            }
        }
        if !cur.is_empty() {
            runs.push(cur);
        }
        runs
    }

    fn oracle_matches_clause(passage: &str, clause: &str) -> bool {
        let q_runs = oracle_runs(clause);
        assert_eq!(q_runs.len(), 1, "expected single run for clause {clause:?}");
        let q = &q_runs[0];
        let p_runs = oracle_runs(passage);
        p_runs
            .iter()
            .any(|run| run.len() >= q.len() && run.windows(q.len()).any(|w| w == q.as_slice()))
    }

    // ========================================================================
    // T01: Golden mixed-script fixtures + independent oracle + spans + rejects
    // ========================================================================

    #[test]
    fn t01_mixed_script_golden_fixtures_and_oracle() {
        #[derive(Deserialize)]
        struct MixedFixture {
            passages: Vec<String>,
            clauses: Vec<(String, Vec<usize>)>,
            spans: Vec<(usize, String, [usize; 2], String)>,
            reject_as_single_clause: Vec<String>,
        }

        let fixture_json = include_str!("../../../docs/tantivy-mixed-fixtures.json");
        let fixture: MixedFixture = serde_json::from_str(fixture_json).unwrap();

        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "t01-epoch").unwrap();

        let docs: Vec<Document> = fixture
            .passages
            .iter()
            .enumerate()
            .map(|(idx, text)| Document {
                key: idx as u64,
                version: 1,
                room: (idx % 5) as u64,
                sender: 1,
                time: 10_000 - idx as i64,
                order: idx as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".to_string(),
                    text: text.clone(),
                }],
            })
            .collect();

        lex.apply(&docs, &[], 1).unwrap();
        assert_eq!(lex.seq(), 1);
        assert_eq!(lex.num_docs(), fixture.passages.len() as u64);

        // 1. Verify all 35 clauses against both Tantivy and the independent regex oracle.
        for (clause, expected_ids) in &fixture.clauses {
            let q = Query {
                text: clause.clone(),
                limit: 100,
                ..Default::default()
            };
            let res = lex.search(&q).unwrap();
            let mut got_ids: Vec<usize> = res.hits.iter().map(|h| h.key as usize).collect();
            got_ids.sort_unstable();
            assert_eq!(
                &got_ids, expected_ids,
                "Tantivy mismatch for clause {clause:?}"
            );
            assert_eq!(res.total, expected_ids.len());

            // Verify exact facets match expected IDs.
            let mut expected_facets: BTreeMap<u64, usize> = BTreeMap::new();
            for &id in expected_ids {
                *expected_facets.entry((id % 5) as u64).or_insert(0) += 1;
            }
            assert_eq!(res.facets, expected_facets);

            // Verify independent regex oracle agrees on every passage.
            let oracle_ids: Vec<usize> = fixture
                .passages
                .iter()
                .enumerate()
                .filter(|(_, p)| oracle_matches_clause(p, clause))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                &oracle_ids, expected_ids,
                "Independent oracle mismatch for clause {clause:?}"
            );

            // Verify spans() agrees on match presence for every passage.
            for (pid, p) in fixture.passages.iter().enumerate() {
                let sp = spans(p, clause).unwrap();
                let expected_hit = expected_ids.contains(&pid);
                assert_eq!(
                    !sp.is_empty(),
                    expected_hit,
                    "spans() presence mismatch for passage {pid} ({p:?}) and clause {clause:?}"
                );
            }
        }

        // 2. Verify all golden span assertions (including unioning overlaps & keeping touching separate).
        type SliceExpectation = (usize, usize, String);
        let mut expected_spans_by_pair: HashMap<(usize, String), Vec<SliceExpectation>> =
            HashMap::new();
        for (pid, clause, [s, e], slice) in &fixture.spans {
            expected_spans_by_pair
                .entry((*pid, clause.clone()))
                .or_default()
                .push((*s, *e, slice.clone()));
        }
        for ((pid, clause), expected_list) in expected_spans_by_pair {
            let text = &fixture.passages[pid];
            let got = spans(text, &clause).unwrap();
            let expected_coords: Vec<(usize, usize)> =
                expected_list.iter().map(|(s, e, _)| (*s, *e)).collect();
            assert_eq!(
                got, expected_coords,
                "span coordinates mismatch for passage {pid} ({text:?}) clause {clause:?}"
            );
            for ((s, e), (_, _, expected_slice)) in got.iter().zip(expected_list.iter()) {
                assert_eq!(&text[*s..*e], expected_slice.as_str());
            }
        }

        // 3. Verify all 11 rejected single clauses.
        for bad in &fixture.reject_as_single_clause {
            assert!(
                parse_single_clause(bad).is_err(),
                "expected single clause {bad:?} to be rejected"
            );
            // Inside quotes, a rejected single clause must also fail full query parsing.
            let quoted = format!("\"{bad}\"");
            let q = Query {
                text: quoted,
                limit: 10,
                ..Default::default()
            };
            assert!(
                lex.search(&q).is_err(),
                "expected quoted query for {bad:?} to be rejected"
            );
        }

        // 4. Verify unquoted `优 惠券` parses as TWO independent Boolean clauses (NOT contiguous `优惠券`).
        let split_res = lex
            .search(&Query {
                text: "优 惠券".to_string(),
                limit: 100,
                ..Default::default()
            })
            .unwrap();
        let mut split_ids: Vec<usize> = split_res.hits.iter().map(|h| h.key as usize).collect();
        split_ids.sort_unstable();
        assert_eq!(split_ids, vec![19, 20, 21, 22]);
    }

    #[test]
    fn t01_extended_unicode_combining_quotes_and_budgets() {
        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "t01-unicode").unwrap();

        let docs = vec![
            // Han Ext A (㐀 U+3400), Ext B (𠮷 U+20BB7), Ext C (𪜀 U+2A700), Ext G (𰀀 U+30000), Ext H (𱍐 U+31350)
            Document {
                key: 1,
                version: 1,
                room: 1,
                sender: 1,
                time: 100,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "㐀𠮷𪜀𰀀𱍐".into(),
                }],
            },
            // NFD accented `cafe\u{0301}` vs NFC `caf\u{00E9}` and IVS `葛\u{E0100}饰`
            Document {
                key: 2,
                version: 1,
                room: 1,
                sender: 1,
                time: 101,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "cafe\u{0301} 葛\u{E0100}饰".into(),
                }],
            },
            // NFC `café`
            Document {
                key: 3,
                version: 1,
                room: 1,
                sender: 1,
                time: 102,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "caf\u{00E9} plain cafe".into(),
                }],
            },
            // Quoted phrase bridging test
            Document {
                key: 4,
                version: 1,
                room: 1,
                sender: 1,
                time: 103,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "在 A 座 101 室".into(),
                }],
            },
        ];
        lex.apply(&docs, &[], 1).unwrap();

        // All Han extensions match cleanly.
        let r = lex
            .search(&Query {
                text: "㐀𠮷𪜀𰀀𱍐".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(r.hits[0].key, 1);

        // NFD `cafe\u{0301}` must NOT falsely match `cafe` (no accent stripping!).
        let r_cafe = lex
            .search(&Query {
                text: "cafe".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            r_cafe.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
            vec![3]
        );

        // Both NFD and NFC match `caf` without cutting combining mark from `e`.
        let sp_nfd = spans("cafe\u{0301}", "caf").unwrap();
        assert_eq!(sp_nfd, vec![(0, 3)]);
        assert_eq!(&"cafe\u{0301}"[0..3], "caf");

        // IVS `葛\u{E0100}` must not match bare `葛` or cut the variation selector.
        let r_ivs = lex
            .search(&Query {
                text: "葛".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r_ivs.total, 0);
        // Query containing combining mark / IVS is explicitly rejected.
        assert!(lex
            .search(&Query {
                text: "cafe\u{0301}".into(),
                limit: 10,
                ..Default::default()
            })
            .is_err());
        assert!(lex
            .search(&Query {
                text: "葛\u{E0100}".into(),
                limit: 10,
                ..Default::default()
            })
            .is_err());

        // Quoted bridged phrase `"A 座 101"` matches doc 4.
        let r_quoted = lex
            .search(&Query {
                text: "\"A 座 101\"".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            r_quoted.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
            vec![4]
        );

        // Full-width quotes must NOT turn into query syntax operators.
        assert!(lex
            .search(&Query {
                text: "＂A座101＂".into(),
                limit: 10,
                ..Default::default()
            })
            .is_err());

        // Unclosed quote, empty quote, unsupported scripts (kana / hangul / cyrillic) rejected.
        for bad in [
            "\"A座101",
            "\"\"",
            "\"A\"B",
            "こんにちは",
            "안녕하세요",
            "привет",
        ] {
            assert!(
                lex.search(&Query {
                    text: bad.into(),
                    limit: 10,
                    ..Default::default()
                })
                .is_err(),
                "expected query {bad:?} to be rejected"
            );
        }

        // Budget enforcement: overlong term, too many units, too many clauses, too many passages.
        let long_word = "a".repeat(MAX_ENCODED_TERM_BYTES + 1);
        assert!(parse_single_clause(&long_word).is_err());

        let too_many_units = "汉".repeat(MAX_UNITS_PER_CLAUSE + 1);
        assert!(parse_single_clause(&too_many_units).is_err());

        let too_many_clauses = (0..=MAX_QUERY_CLAUSES)
            .map(|_| "汉")
            .collect::<Vec<_>>()
            .join(" ");
        assert!(lex
            .search(&Query {
                text: too_many_clauses,
                limit: 10,
                ..Default::default()
            })
            .is_err());

        let oversize_doc = Document {
            key: 999,
            version: 1,
            room: 1,
            sender: 1,
            time: 1,
            order: 1,
            has_image: false,
            passages: (0..=MAX_PASSAGES_PER_DOC)
                .map(|_| Passage {
                    kind: "body".into(),
                    text: "汉".into(),
                })
                .collect(),
        };
        assert!(lex.apply(&[oversize_doc], &[], 2).is_err());
        // Failed apply must not advance seq or corrupt index.
        assert_eq!(lex.seq(), 1);
    }

    // ========================================================================
    // Search contract fixtures (`docs/search-contract-fixtures.json`)
    // ========================================================================

    #[test]
    fn search_contract_fixtures_exact_plans_and_has_image() {
        #[derive(Deserialize)]
        struct Plan {
            all: Vec<String>,
            field: Option<String>,
            has_image: Option<bool>,
            room: Option<String>,
            sender: Option<String>,
            exclude: Option<String>,
        }
        #[derive(Deserialize)]
        struct ContractFixture {
            rows: Vec<(u64, String, String, String, Vec<String>)>,
            exact_cases: Vec<(String, Plan, Vec<u64>)>,
        }

        let json = include_str!("../../../docs/search-contract-fixtures.json");
        let fixture: ContractFixture = serde_json::from_str(json).unwrap();

        let room_id = |r: &str| match r {
            "east" => 1u64,
            "west" => 2u64,
            other => panic!("unexpected room {other}"),
        };
        let sender_id = |s: &str| match s {
            "a" => 10u64,
            "b" => 20u64,
            other => panic!("unexpected sender {other}"),
        };

        let docs: Vec<Document> = fixture
            .rows
            .iter()
            .map(|(root, room, sender, body, ocr_list)| {
                let mut passages = vec![Passage {
                    kind: "body".into(),
                    text: body.clone(),
                }];
                for ocr in ocr_list {
                    passages.push(Passage {
                        kind: "ocr".into(),
                        text: ocr.clone(),
                    });
                }
                Document {
                    key: *root,
                    version: 1,
                    room: room_id(room),
                    sender: sender_id(sender),
                    time: *root as i64,
                    order: 0,
                    has_image: !ocr_list.is_empty(),
                    passages,
                }
            })
            .collect();

        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "contract-v1").unwrap();
        lex.apply(&docs, &[], 1).unwrap();

        for (name, plan, expected) in &fixture.exact_cases {
            let q = Query {
                text: plan.all.join(" "),
                room: plan.room.as_deref().map(room_id),
                sender: plan.sender.as_deref().map(sender_id),
                kind: plan.field.clone(),
                has_image: plan.has_image.unwrap_or(false),
                exclude: plan.exclude.clone(),
                limit: 50,
                ..Default::default()
            };
            let res = lex.search(&q).unwrap();
            let got: Vec<u64> = res.hits.iter().map(|h| h.key).collect();
            assert_eq!(&got, expected, "contract case {name:?} failed");
            assert_eq!(res.total, expected.len(), "total mismatch in {name:?}");
        }

        // Snapshot probe: delete non-page root 4 -> page 1 [9, 8] unchanged, total drops 7 -> 6.
        let before = lex
            .search(&Query {
                text: "报销发票".into(),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(before.total, 7);
        assert_eq!(
            before.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
            vec![9, 8]
        );

        lex.apply(&[], &[4], 2).unwrap();
        let after = lex
            .search(&Query {
                text: "报销发票".into(),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(after.total, 6);
        assert_eq!(
            after.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
            vec![9, 8]
        );

        // Verify `has_image` is distinct from OCR presence (pending OCR image root).
        let pending_ocr_root = Document {
            key: 100,
            version: 1,
            room: 1,
            sender: 10,
            time: 100,
            order: 0,
            has_image: true,
            passages: vec![Passage {
                kind: "body".into(),
                text: "报销发票".into(),
            }],
        };
        lex.apply(&[pending_ocr_root], &[], 3).unwrap();

        // Matches body + has_image: true even with zero OCR passages.
        let body_img = lex
            .search(&Query {
                text: "报销发票".into(),
                kind: Some("body".into()),
                has_image: true,
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            body_img.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
            vec![100, 6, 5]
        );
        // Does NOT match OCR-only query because it has no OCR passage.
        let ocr_only = lex
            .search(&Query {
                text: "报销发票".into(),
                kind: Some("ocr".into()),
                has_image: true,
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        assert!(!ocr_only.hits.iter().any(|h| h.key == 100));
    }

    // ========================================================================
    // T04 & T05: Persistence, epoch check, replay, 31-fragment root, tie-breaks
    // ========================================================================

    #[test]
    fn t04_persistence_epoch_validation_and_idempotent_replay() {
        let dir = TempDir::new().unwrap();

        {
            let mut lex = Lexical::open(dir.path(), "epoch-alpha").unwrap();
            assert_eq!(lex.seq(), 0);
            let doc = Document {
                key: 42,
                version: 1,
                room: 7,
                sender: 3,
                time: 1_700_000_000,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "星巴克咖啡".into(),
                }],
            };
            lex.apply(std::slice::from_ref(&doc), &[], 10).unwrap();
            assert_eq!(lex.seq(), 10);

            // Idempotent replay at same seq with updated version.
            let doc_v2 = Document { version: 2, ..doc };
            lex.apply(&[doc_v2], &[], 10).unwrap();
            assert_eq!(lex.seq(), 10);

            // Regressing seq must fail.
            assert!(lex.apply(&[], &[], 9).is_err());
        }

        // Reopening with wrong epoch must fail closed.
        assert!(Lexical::open(dir.path(), "epoch-beta").is_err());

        // Reopening with matching epoch restores seq and data without new writes.
        let mut lex = Lexical::open(dir.path(), "epoch-alpha").unwrap();
        assert_eq!(lex.seq(), 10);
        let res = lex
            .search(&Query {
                text: "星巴克咖啡".into(),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.total, 1);
        assert_eq!(
            res.hits,
            vec![Hit {
                key: 42,
                version: 2
            }]
        );

        // Invalid passage kind leaves published snapshot untouched.
        let bad_doc = Document {
            key: 43,
            version: 1,
            room: 7,
            sender: 3,
            time: 1_700_000_001,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "unknown_kind".into(),
                text: "星巴克咖啡".into(),
            }],
        };
        assert!(lex.apply(&[bad_doc], &[42], 11).is_err());
        assert_eq!(lex.seq(), 10);
        assert_eq!(lex.num_docs(), 1);
    }

    #[test]
    fn t05_multi_passage_31_fragments_replacement_filters_and_ties() {
        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "t05-epoch").unwrap();

        // 1 root with 31 matching passages + 29 roots with 1 matching passage each = 30 distinct roots.
        let mut docs = Vec::with_capacity(30);
        docs.push(Document {
            key: 1000,
            version: 1,
            room: 1,
            sender: 1,
            time: 500,
            order: 10,
            has_image: false,
            passages: (0..31)
                .map(|i| Passage {
                    kind: if i == 0 { "body" } else { "forward" }.into(),
                    text: format!("星巴克第{i}条"),
                })
                .collect(),
        });
        for i in 1..30u64 {
            docs.push(Document {
                key: i,
                version: 1,
                room: (i % 3) + 1,
                sender: 1,
                time: 400, // intentional same-time ties!
                order: (i % 5) as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "星巴克".into(),
                }],
            });
        }
        lex.apply(&docs, &[], 1).unwrap();

        let q = Query {
            text: "星巴克".into(),
            limit: 30,
            ..Default::default()
        };
        let res_dense = lex.search(&q).unwrap();
        assert_eq!(res_dense.total, 30);
        assert_eq!(res_dense.hits.len(), 30);
        assert_eq!(
            res_dense.hits[0],
            Hit {
                key: 1000,
                version: 1
            }
        );
        // Among time=400 ties, order=4 comes first, then descending key (29, 24, 19, 14, 9, 4).
        let tie_keys: Vec<u64> = res_dense.hits[1..7].iter().map(|h| h.key).collect();
        assert_eq!(tie_keys, vec![29, 24, 19, 14, 9, 4]);

        // Replace root 1000 removing all forward passages -> old children vanish automatically.
        let replaced = Document {
            key: 1000,
            version: 2,
            room: 1,
            sender: 1,
            time: 500,
            order: 10,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "瑞幸咖啡".into(),
            }],
        };
        lex.apply(&[replaced], &[], 2).unwrap();
        let after = lex.search(&q).unwrap();
        assert_eq!(after.total, 29);
        assert!(!after.hits.iter().any(|h| h.key == 1000));

        // Verify half-open [after, before) time bounds and i64::MIN unknown-time exclusion.
        let unknown_time_doc = Document {
            key: 2000,
            version: 1,
            room: 1,
            sender: 1,
            time: i64::MIN,
            order: 0,
            has_image: false,
            passages: vec![Passage {
                kind: "voice".into(),
                text: "星巴克".into(),
            }],
        };
        lex.apply(&[unknown_time_doc], &[], 3).unwrap();

        // Unbounded query includes unknown-time doc last.
        let all = lex
            .search(&Query {
                text: "星巴克".into(),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.total, 30);
        assert_eq!(all.hits.last().unwrap().key, 2000);

        // Bounded `before: Some(401)` excludes i64::MIN and includes time=400.
        let bounded = lex
            .search(&Query {
                text: "星巴克".into(),
                before: Some(401),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bounded.total, 29);
        assert!(!bounded.hits.iter().any(|h| h.key == 2000));

        // Exclusive upper bound `before: Some(400)` excludes time=400.
        let excl = lex
            .search(&Query {
                text: "星巴克".into(),
                before: Some(400),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(excl.total, 0);

        // Inclusive lower bound `after: Some(400)` includes time=400.
        let incl = lex
            .search(&Query {
                text: "星巴克".into(),
                after: Some(400),
                before: Some(401),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(incl.total, 29);

        // Separate passages in same kind block zero-slop phrase but match AND.
        let split_doc = Document {
            key: 3000,
            version: 1,
            room: 9,
            sender: 9,
            time: 900,
            order: 0,
            has_image: false,
            passages: vec![
                Passage {
                    kind: "file".into(),
                    text: "星巴".into(),
                },
                Passage {
                    kind: "file".into(),
                    text: "巴克".into(),
                },
            ],
        };
        lex.apply(&[split_doc], &[], 4).unwrap();
        assert_eq!(
            lex.search(&Query {
                text: "星巴克".into(),
                kind: Some("file".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .total,
            0
        );
        assert_eq!(
            lex.search(&Query {
                text: "星巴 巴克".into(),
                kind: Some("file".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap()
            .total,
            1
        );

        // Relevance mode produces exact same total/facets and valid deterministic hits.
        let rel = lex
            .search(&Query {
                text: "星巴克".into(),
                limit: 10,
                relevance: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rel.total, 30);
        assert_eq!(rel.hits.len(), 10);
        assert_eq!(rel.facets, all.facets);

        // limit == 0 returns empty hits but exact total and facets.
        let count_only = lex
            .search(&Query {
                text: "星巴克".into(),
                limit: 0,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(count_only.total, 30);
        assert_eq!(count_only.facets, all.facets);
        assert!(count_only.hits.is_empty());
    }

    #[test]
    fn t01_t04_t05_edge_cases_spans_all_kinds_and_rebuild_stability() {
        // 1. Spans: `101` must NOT highlight prefix of `1010`; multi-clause & overlapping union.
        let text = "在A座1010室和A座101室";
        let sp = spans(text, "101").unwrap();
        assert_eq!(sp.len(), 1);
        assert_eq!(&text[sp[0].0..sp[0].1], "101");
        assert!(sp[0].0 > text.find("1010").unwrap());

        let text2 = "差旅报销与电子发票";
        let sp2 = spans(text2, "报销 发票").unwrap();
        assert_eq!(sp2.len(), 2);
        assert_eq!(&text2[sp2[0].0..sp2[0].1], "报销");
        assert_eq!(&text2[sp2[1].0..sp2[1].1], "发票");

        let sp3 = spans("星巴克", "星巴 巴克").unwrap();
        assert_eq!(sp3, vec![(0, 9)]);

        // 2. All 5 passage kinds + multi-clause exclude + sparse room IDs + batch coalescing.
        let dir_a = TempDir::new().unwrap();
        let mut lex_a = Lexical::open(dir_a.path(), "edge-epoch").unwrap();
        let kinds = ["body", "ocr", "forward", "voice", "file"];
        let sparse_rooms = [10u64, 1_000_000_000, 2_500_000_000, u64::MAX - 5, 42];

        let mut surviving = Vec::new();
        for (i, (&kind, &room)) in kinds.iter().zip(sparse_rooms.iter()).enumerate() {
            let key = (i as u64) + 1;
            let old_doc = Document {
                key,
                version: 1,
                room,
                sender: 100 + key,
                time: 5000,
                order: (i % 2) as i64,
                has_image: i % 2 == 0,
                passages: vec![Passage {
                    kind: kind.into(),
                    text: "旧文本".into(),
                }],
            };
            let new_doc = Document {
                version: 2,
                passages: vec![Passage {
                    kind: kind.into(),
                    text: format!("发票测试{kind}"),
                }],
                ..old_doc
            };
            // Duplicate key within same batch -> must coalesce to version 2 without duplication.
            lex_a.apply(&[old_doc, new_doc.clone()], &[], key).unwrap();
            surviving.push(new_doc);
        }
        // Add and then delete a root with multi-clause exclude target; replay tombstone idempotently.
        let doomed = Document {
            key: 99,
            version: 1,
            room: 10,
            sender: 1,
            time: 9999,
            order: 9,
            has_image: true,
            passages: vec![Passage {
                kind: "body".into(),
                text: "发票测试 草稿".into(),
            }],
        };
        lex_a.apply(&[doomed], &[], 10).unwrap();
        assert_eq!(
            lex_a
                .search(&Query {
                    text: "发票测试".into(),
                    exclude: Some("作废 草稿".into()),
                    limit: 20,
                    ..Default::default()
                })
                .unwrap()
                .total,
            5
        );
        lex_a.apply(&[], &[99], 11).unwrap();
        lex_a.apply(&[], &[99], 11).unwrap(); // idempotent tombstone replay
        assert_eq!(lex_a.num_docs(), 5);

        // Verify each kind individually and single-room fast path.
        for (i, (&kind, &room)) in kinds.iter().zip(sparse_rooms.iter()).enumerate() {
            let r = lex_a
                .search(&Query {
                    text: "发票测试".into(),
                    kind: Some(kind.into()),
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(r.total, 1);
            assert_eq!(
                r.hits,
                vec![Hit {
                    key: (i as u64) + 1,
                    version: 2
                }]
            );
            assert_eq!(r.facets.get(&room).copied(), Some(1));

            let single_room = lex_a
                .search(&Query {
                    text: "发票测试".into(),
                    room: Some(room),
                    limit: 10,
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(single_room.total, 1);
            assert_eq!(single_room.facets.len(), 1);
            assert_eq!(single_room.facets.get(&room).copied(), Some(1));
        }

        // 3. Rebuild stability: reverse insertion order in a single segment must yield identical
        // exact totals, facets, and chronological hit ordering.
        let dir_b = TempDir::new().unwrap();
        let mut lex_b = Lexical::open(dir_b.path(), "edge-epoch").unwrap();
        surviving.reverse();
        lex_b.apply(&surviving, &[], 11).unwrap();

        let q = Query {
            text: "发票测试".into(),
            limit: 10,
            ..Default::default()
        };
        assert_eq!(lex_a.search(&q).unwrap(), lex_b.search(&q).unwrap());
    }

    #[test]
    fn no_merge_policy_and_small_segment_compaction() {
        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "compact-epoch").unwrap();
        let n = (COMPACT_SEGMENT_THRESHOLD + 3) as u64;
        for i in 1..=n {
            let doc = Document {
                key: i,
                version: 1,
                room: 1,
                sender: 1,
                time: 1_700_000_000 + i as i64,
                order: i as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: format!("测试紧凑段合并文档 {i}"),
                }],
            };
            lex.apply(&[doc], &[], i).unwrap();
        }
        // NoMergePolicy ensures small commits never spawn uncontrolled background merges.
        assert_eq!(lex.num_segments(), n as usize);
        assert_eq!(lex.num_docs(), n);

        // Explicit synchronous compaction collapses all small segments cleanly into one.
        let merged = lex.compact_small_segments().unwrap();
        assert_eq!(merged, n as usize);
        assert_eq!(lex.num_segments(), 1);
        assert_eq!(lex.num_docs(), n);
        assert_eq!(lex.seq(), n);

        // Reopen verifies authoritative CommitMeta payload survived compaction intact.
        drop(lex);
        let reopened = Lexical::open(dir.path(), "compact-epoch").unwrap();
        assert_eq!(reopened.num_segments(), 1);
        assert_eq!(reopened.num_docs(), n);
        assert_eq!(reopened.seq(), n);
        let hits = reopened
            .search(&Query {
                text: "紧凑段合并".into(),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.total, n as usize);
    }

    #[test]
    fn compact_small_segments_does_not_snowball_larger_band_with_tiny_segments() {
        let dir = tempfile::tempdir().unwrap();
        let mut lex = Lexical::open(dir.path(), "no-snowball-epoch").unwrap();

        // Create 1 Band-1 segment (160 docs -> merge initial per-thread segments into a single
        // 160-doc Band-1 segment in [32, 1_024)).
        let batch: Vec<Document> = (1..=160u64)
            .map(|i| Document {
                key: i,
                version: 1,
                room: 1,
                sender: 1,
                time: 1_700_000_000 + i as i64,
                order: i as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: format!("中段批量文档 {i}"),
                }],
            })
            .collect();
        lex.apply(&batch, &[], 160).unwrap();
        let initial_ids: Vec<SegmentId> = lex
            .index
            .searchable_segment_metas()
            .unwrap()
            .into_iter()
            .map(|m| m.id())
            .collect();
        if initial_ids.len() > 1 {
            let w = lex.writer.get_mut().unwrap();
            let _ = w.merge(&initial_ids).wait().unwrap();
            let _ = w.garbage_collect_files().wait().unwrap();
            lex.reader.reload().unwrap();
            lex.published.searcher = lex.reader.searcher();
        }
        assert_eq!(lex.num_segments(), 1);
        let band1_seg_id = lex.index.searchable_segment_metas().unwrap()[0].id();

        // Add 31 tiny 1-doc Band-0 segments (total segments = 32, but Band-0 has only 31 < 32).
        for i in 161..=191u64 {
            let doc = Document {
                key: i,
                version: 1,
                room: 1,
                sender: 1,
                time: 1_700_000_000 + i as i64,
                order: i as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: format!("实时小段 {i}"),
                }],
            };
            lex.apply(&[doc], &[], i).unwrap();
        }
        assert_eq!(lex.num_segments(), 32);

        // Disjoint bands must NOT drag the 160-doc Band-1 segment into a merge with 31 tiny segments.
        let merged = lex.compact_small_segments().unwrap();
        assert_eq!(merged, 0);
        assert_eq!(lex.num_segments(), 32);
        assert!(
            lex.index
                .searchable_segment_metas()
                .unwrap()
                .iter()
                .any(|m| m.id() == band1_seg_id),
            "Band-1 segment must remain untouched"
        );

        // One more tiny commit brings Band-0 to 32 -> merges ONLY the 32 tiny segments, still
        // leaving the 160-doc Band-1 segment completely untouched.
        let doc = Document {
            key: 192,
            version: 1,
            room: 1,
            sender: 1,
            time: 1_700_000_192,
            order: 192,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "实时小段 192".into(),
            }],
        };
        lex.apply(&[doc], &[], 192).unwrap();
        let merged2 = lex.compact_small_segments().unwrap();
        assert_eq!(merged2, 32);
        assert_eq!(lex.num_segments(), 2);
        assert!(
            lex.index
                .searchable_segment_metas()
                .unwrap()
                .iter()
                .any(|m| m.id() == band1_seg_id),
            "Band-1 segment must not be rewritten when Band-0 compacts"
        );
    }

    #[test]
    fn kind_mask_single_pass_faceting_across_segments_and_writer() {
        let dir = TempDir::new().unwrap();
        {
            // Commit across multiple segments via LexicalWriter::apply to exercise both
            // apply_ops_with_writer deduplication and cross-segment kind_mask merging.
            let mut writer = Lexical::open_incremental(dir.path(), "kind-mask-epoch").unwrap();
            let seg1 = vec![
                // Single-kind Body (plus punctuation-only OCR passage that emits zero tokens ->
                // must STILL be counted as single-kind Body only!).
                Document {
                    key: 1,
                    version: 1,
                    room: 1,
                    sender: 1,
                    time: 100,
                    order: 1,
                    has_image: true,
                    passages: vec![
                        Passage {
                            kind: "body".into(),
                            text: "报销发票".into(),
                        },
                        Passage {
                            kind: "ocr".into(),
                            text: "   ...!!!   ".into(),
                        },
                    ],
                },
                // Single-kind OCR
                Document {
                    key: 2,
                    version: 1,
                    room: 1,
                    sender: 2,
                    time: 101,
                    order: 1,
                    has_image: true,
                    passages: vec![Passage {
                        kind: "ocr".into(),
                        text: "电子报销发票".into(),
                    }],
                },
            ];
            writer.apply(&seg1, &[], 1).unwrap();

            let seg2 = vec![
                // Single-kind Voice
                Document {
                    key: 3,
                    version: 1,
                    room: 2,
                    sender: 1,
                    time: 102,
                    order: 1,
                    has_image: false,
                    passages: vec![Passage {
                        kind: "voice".into(),
                        text: "记得提交报销发票".into(),
                    }],
                },
                // Single-kind File
                Document {
                    key: 4,
                    version: 1,
                    room: 2,
                    sender: 2,
                    time: 103,
                    order: 1,
                    has_image: false,
                    passages: vec![Passage {
                        kind: "file".into(),
                        text: "2026报销发票.pdf".into(),
                    }],
                },
            ];
            writer.apply(&seg2, &[], 2).unwrap();

            let seg3 = vec![
                // Multi-kind Body + Forward
                Document {
                    key: 5,
                    version: 1,
                    room: 3,
                    sender: 3,
                    time: 104,
                    order: 1,
                    has_image: false,
                    passages: vec![
                        Passage {
                            kind: "body".into(),
                            text: "转发记录".into(),
                        },
                        Passage {
                            kind: "forward".into(),
                            text: "请查收报销发票".into(),
                        },
                    ],
                },
                // Single-kind Body (second body-only doc)
                Document {
                    key: 6,
                    version: 1,
                    room: 3,
                    sender: 3,
                    time: 105,
                    order: 1,
                    has_image: false,
                    passages: vec![Passage {
                        kind: "body".into(),
                        text: "报销发票已收到".into(),
                    }],
                },
            ];
            writer.apply(&seg3, &[], 3).unwrap();
            assert_eq!(writer.seq(), 3);
        }

        let ro = LexicalReadOnly::open(dir.path(), "kind-mask-epoch").unwrap();
        assert_eq!(ro.seq(), 3);
        assert_eq!(ro.num_docs(), 6);

        let q = Query {
            text: "报销发票".into(),
            limit: 20,
            ..Default::default()
        };
        let res = ro.search(&q).unwrap();
        assert_eq!(res.total, 6);
        // Body=0 (docs 1, 6), Ocr=1 (doc 2), Forward=2 (none single-kind), Voice=3 (doc 3), File=4 (doc 4).
        assert_eq!(res.single_kind_counts, [2, 1, 0, 1, 1]);
        // Only doc 5 is multi-kind (Body bit 0 | Forward bit 2 = 0b00101).
        let expected_multi =
            (1u8 << (SourceKind::Body as u8)) | (1u8 << (SourceKind::Forward as u8));
        assert_eq!(res.multi_kind_mask, expected_multi);

        // Relevance mode produces identical kind facets.
        let rel = ro
            .search(&Query {
                relevance: true,
                ..q.clone()
            })
            .unwrap();
        assert_eq!(rel.single_kind_counts, res.single_kind_counts);
        assert_eq!(rel.multi_kind_mask, res.multi_kind_mask);

        // FACET_NONE skips reading kind_mask and leaves defaults.
        let no_facets = ro.search_with_facets(&q, FACET_NONE).unwrap();
        assert_eq!(no_facets.total, 6);
        assert_eq!(no_facets.single_kind_counts, [0; 5]);
        assert_eq!(no_facets.multi_kind_mask, 0);

        // FACET_KIND alone computes kind facets without room/sender/month facets.
        let kind_only = ro.search_with_facets(&q, FACET_KIND).unwrap();
        assert_eq!(kind_only.total, 6);
        assert!(kind_only.facets.is_empty());
        assert!(kind_only.sender_facets.is_empty());
        assert!(kind_only.month_facets.is_empty());
        assert_eq!(kind_only.single_kind_counts, [2, 1, 0, 1, 1]);
        assert_eq!(kind_only.multi_kind_mask, expected_multi);
    }

    #[test]
    fn fts5_mixed_clause_v1_codec_and_sqlite_matching() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE t USING fts5(body_pair, body_unit, tokenize='ascii');",
        )
        .unwrap();

        let passages = [
            "星巴克咖啡热拿铁",                 // rowid 1: Chinese multi-char phrase
            "喝茶聊天",                         // rowid 2: single-char Han unit `茶`
            "在 A 座 101 室讨论 v2.1 发布草稿", // rowid 3: ASCII/number mixed + exclude target `草稿`
            "在A座1010室讨论v2.1正式发布",      // rowid 4: `1010` must NOT match `101`
            "星巴，巴克分离测试",               // rowid 5: hard boundary between `星巴` and `巴克`
            "星巴克咖啡作废订单",               // rowid 6: exclude target `作废`
        ];
        for (idx, text) in passages.iter().enumerate() {
            let (pair_s, unit_s) = fts5_encode_passage(text);
            // Every encoded token must be pure lowercase ASCII alphanumeric.
            for tok in pair_s.split_whitespace().chain(unit_s.split_whitespace()) {
                assert!(
                    tok.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                    "unexpected non-alnum FTS5 token {tok:?}"
                );
            }
            conn.execute(
                "INSERT INTO t(rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
                rusqlite::params![(idx + 1) as i64, pair_s, unit_s],
            )
            .unwrap();
        }

        let query_ids = |text: &str, exclude: Option<&str>| -> Vec<i64> {
            let expr =
                fts5_compile_match_expr(text, exclude, &["body_pair"], &["body_unit"]).unwrap();
            let mut stmt = conn
                .prepare("SELECT rowid FROM t WHERE t MATCH ?1 ORDER BY rowid")
                .unwrap();
            stmt.query_map([expr], |row| row.get::<_, i64>(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };

        // 1. Multi-char Chinese phrase
        assert_eq!(query_ids("星巴克咖啡", None), vec![1, 6]);
        // 2. Single-char Han unit
        assert_eq!(query_ids("茶", None), vec![2]);
        // 3. Mixed ASCII + Han + digit bridged phrase and connector token `v2.1`
        assert_eq!(query_ids("\"A 座 101\"", None), vec![3]);
        assert_eq!(query_ids("101", None), vec![3]); // must NOT match 1010 in rowid 4!
        assert_eq!(query_ids("v2.1", None), vec![3, 4]);
        // 4. Hard boundary blocks cross-punctuation phrase but allows AND of separate clauses
        assert_eq!(query_ids("星巴克", None), vec![1, 6]); // NOT rowid 5!
        assert_eq!(query_ids("星巴 巴克", None), vec![1, 5, 6]);
        // 5. NOT exclusions (single and multi-clause)
        assert_eq!(query_ids("星巴克咖啡", Some("作废")), vec![1]);
        assert_eq!(query_ids("v2.1", Some("作废 草稿")), vec![4]);
        assert_eq!(query_ids("v2.1", Some("   ")), vec![3, 4]);

        // 6. Multi-column filter `{title_pair body_pair}` / `{title_unit body_unit}`
        conn.execute_batch(
            "CREATE VIRTUAL TABLE tm USING fts5(title_pair, body_pair, title_unit, body_unit, tokenize='ascii');",
        )
        .unwrap();
        let multi_rows = [
            (1i64, "报销指南", "电子发票说明"),
            (2i64, "星巴", "巴克"), // split across columns: must NOT match phrase `星巴克`!
            (3i64, "杂项", "星巴克作废"),
        ];
        for (id, title, body) in multi_rows {
            let (tp, tu) = fts5_encode_passage(title);
            let (bp, bu) = fts5_encode_passage(body);
            conn.execute(
                "INSERT INTO tm(rowid, title_pair, body_pair, title_unit, body_unit) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, tp, bp, tu, bu],
            )
            .unwrap();
        }
        let query_multi = |text: &str, exclude: Option<&str>| -> Vec<i64> {
            let expr = fts5_compile_match_expr(
                text,
                exclude,
                &["title_pair", "body_pair"],
                &["title_unit", "body_unit"],
            )
            .unwrap();
            let mut stmt = conn
                .prepare("SELECT rowid FROM tm WHERE tm MATCH ?1 ORDER BY rowid")
                .unwrap();
            stmt.query_map([expr], |row| row.get::<_, i64>(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(query_multi("报销 发票", None), vec![1]);
        assert_eq!(query_multi("星巴克", None), vec![3]);
        assert_eq!(query_multi("星巴克", Some("作废")), Vec::<i64>::new());
        assert_eq!(query_multi("杂", None), vec![3]);

        // 7. Golden mixed-script fixture parity: every single clause in tantivy-mixed-fixtures.json
        // must match the exact same document IDs in SQLite FTS5 as in Tantivy!
        #[derive(Deserialize)]
        struct MixedFixture {
            passages: Vec<String>,
            clauses: Vec<(String, Vec<usize>)>,
        }
        let fixture_json = include_str!("../../../docs/tantivy-mixed-fixtures.json");
        let fixture: MixedFixture = serde_json::from_str(fixture_json).unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE golden USING fts5(body_pair, body_unit, tokenize='ascii');",
        )
        .unwrap();
        for (idx, p) in fixture.passages.iter().enumerate() {
            let (pair_s, unit_s) = fts5_encode_passage(p);
            conn.execute(
                "INSERT INTO golden(rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
                rusqlite::params![idx as i64, pair_s, unit_s],
            )
            .unwrap();
        }
        for (clause, expected_ids) in &fixture.clauses {
            let expr =
                fts5_compile_match_expr(clause, None, &["body_pair"], &["body_unit"]).unwrap();
            let mut stmt = conn
                .prepare("SELECT rowid FROM golden WHERE golden MATCH ?1 ORDER BY rowid")
                .unwrap();
            let got: Vec<usize> = stmt
                .query_map([expr], |row| row.get::<_, i64>(0))
                .unwrap()
                .map(|r| r.unwrap() as usize)
                .collect();
            assert_eq!(
                &got, expected_ids,
                "SQLite FTS5 mismatch vs golden fixture for clause {clause:?}"
            );
        }

        // 8. Oversized token fallback keeps normal terms searchable.
        let huge = format!(
            "前缀报销 {} 后缀发票",
            "x".repeat(MAX_ENCODED_TERM_BYTES + 200)
        );
        let (hp, hu) = fts5_encode_passage(&huge);
        assert!(!hp.is_empty());
        assert!(!hu.is_empty());
    }

    #[test]
    fn relevance_cursor_parses_hex_bits_and_paginates_without_overlap() {
        // Direct round-trip for float bits with hex letters (0x3fc00000 == 1.5f32)
        // and numeric-only hex digits (0x40000000 == 2.0f32, which differs from decimal 40_000_000).
        let cur_hex = format!("r:{:08x}:100:2:3", 1.5_f32.to_bits());
        assert_eq!(parse_rel_cursor(&cur_hex).unwrap(), (0x3fc0_0000, 100, 2, 3));

        let cur_num = format!("r:{:08x}:200:4:5", 2.0_f32.to_bits());
        assert_eq!(cur_num, "r:40000000:200:4:5");
        assert_eq!(parse_rel_cursor(&cur_num).unwrap(), (0x4000_0000, 200, 4, 5));

        assert!(parse_rel_cursor("r:3fc0:100:2:3").is_err());
        assert!(parse_rel_cursor("r:+0000001:100:2:3").is_err());
        assert!(parse_rel_cursor("r:zzzzzzzz:100:2:3").is_err());

        // End-to-end relevance pagination across multiple pages.
        let dir = TempDir::new().unwrap();
        let mut lex = Lexical::open(dir.path(), "rel-cursor-epoch").unwrap();
        let mut docs = Vec::new();
        for i in 1..=12u64 {
            let reps = ((i - 1) % 4) + 1;
            let filler = "噪声".repeat((i as usize % 5) * 3);
            let text = format!("{}{filler}", "星巴克 ".repeat(reps as usize));
            docs.push(Document {
                key: i,
                version: 1,
                room: 1,
                sender: 10,
                time: 1_700_000_000 + (i as i64) * 10,
                order: i as i64,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text,
                }],
            });
        }
        lex.apply(&docs, &[], 1).unwrap();
        drop(lex);

        let ro = LexicalReadOnly::open(dir.path(), "rel-cursor-epoch").unwrap();
        let all = ro
            .search(&Query {
                text: "星巴克".into(),
                limit: 50,
                relevance: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(all.total, 12);
        assert_eq!(all.hits.len(), 12);

        let page_query = Query {
            text: "星巴克".into(),
            limit: 3,
            relevance: true,
            ..Default::default()
        };
        let mut cursor: Option<String> = None;
        let mut seen_keys = std::collections::HashSet::new();
        let mut paginated_hits = Vec::new();
        let mut saw_hex_letter_cursor = false;
        loop {
            let page = ro.search_cursor(&page_query, cursor.as_deref()).unwrap();
            assert_eq!(page.total, 12);
            for h in &page.hits {
                assert!(
                    seen_keys.insert(h.key),
                    "duplicate key {} returned across relevance pages",
                    h.key
                );
            }
            paginated_hits.extend(page.hits);
            if let Some(ref c) = page.next_cursor {
                let score_hex = c.split(':').nth(1).unwrap();
                assert_eq!(score_hex.len(), 8);
                if score_hex
                    .bytes()
                    .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'))
                {
                    saw_hex_letter_cursor = true;
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert!(
            saw_hex_letter_cursor,
            "expected at least one BM25 score cursor containing hex letters a-f"
        );
        assert_eq!(paginated_hits, all.hits);
    }
}
