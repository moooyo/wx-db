//! Separate Tantivy lexical index over selected owner-assigned article captures.
//! Only the single capture selected by `Archive::article_history` is indexed per
//! `(publisher, publication)` pair; revisions are never mixed and partial, preview,
//! or unattested captures are never promoted.
use crate::{
    archive::{anchor, Archive, ArchiveReader, Fact, Identity},
    article::{Completeness, Document as ArticleDocument},
    lexical::{passage_spans, spans, Document, Lexical, Passage, Query},
};
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::HashMap,
    fs::{self, File},
    io::Write,
    path::Path,
};

const INDEX_FORMAT: &str = "article-search-v2";
const PRODUCER: &str = "owner-html";
const GENERATION: &str = "offline-1";
const BROWSE_TOKEN: &str = "wxarticlebrowse";
const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 200;
const WRITER_BUDGET_BYTES: usize = 16 * 1024 * 1024;
const INDEX_BATCH_SIZE: usize = 128;
const MAX_PASSAGE_BYTES: usize = 64 * 1024;
const SNIPPET_MAX_CHARS: usize = 160;

#[derive(Clone, Debug, serde::Deserialize, clap::Args)]
#[serde(default, deny_unknown_fields)]
pub struct ArticleQuery {
    /// Empty text browses selected articles in reverse observation order.
    #[arg(default_value = "")]
    pub text: String,
    #[arg(long)]
    pub publisher: Option<String>,
    #[arg(long, default_value_t = DEFAULT_LIMIT)]
    pub limit: usize,
    #[arg(long)]
    pub cursor: Option<String>,
}

impl Default for ArticleQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            publisher: None,
            limit: DEFAULT_LIMIT,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArticleHit {
    pub uid: String,
    pub article: String,
    pub publisher: String,
    pub publication: String,
    pub title: String,
    pub snippet: String,
    pub observed_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArticlePage {
    pub total: usize,
    pub hits: Vec<ArticleHit>,
    pub next_cursor: Option<String>,
    pub excluded: usize,
    pub archive_cut: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cut {
    identity: Identity,
    article_cut: i64,
    article_binding_cut: i64,
    article_object_revision: i64,
    health_revision: i64,
}

impl Cut {
    fn of_archive(a: &Archive) -> Result<Self> {
        let article_cut: i64 = a
            .db
            .prepare_cached("SELECT COALESCE(MAX(seq),0) FROM facts WHERE stream='article_capture' AND producer=?1 AND generation=?2")?
            .query_row(params![PRODUCER, GENERATION], |r| r.get(0))?;
        let article_binding_cut: i64 =
            a.db.prepare_cached(
                "SELECT COALESCE(MAX(e.evidence_seq),0) FROM facts f
                 JOIN resource_bindings e ON e.owner_uid=f.uid
                 WHERE f.stream='article_capture' AND f.producer=?1 AND f.generation=?2",
            )?
            .query_row(params![PRODUCER, GENERATION], |r| r.get(0))?;
        let article_object_revision: i64 =
            a.db.prepare_cached(
                "SELECT COALESCE(MAX(p.revision),0) FROM facts f
                 JOIN resource_declarations d ON d.owner_seq=f.seq AND d.slot IN ('html','document')
                 JOIN blob_publications p ON p.blob_id=d.expected_blob
                 WHERE f.stream='article_capture' AND f.producer=?1 AND f.generation=?2",
            )?
            .query_row(params![PRODUCER, GENERATION], |r| r.get(0))?;
        Ok(Self {
            identity: a.identity().clone(),
            article_cut,
            article_binding_cut,
            article_object_revision,
            health_revision: a.health_revision()?,
        })
    }

    fn generation(&self) -> String {
        anchor(&[
            INDEX_FORMAT,
            &self.identity.uid,
            &self.identity.incarnation,
            &self.article_cut.to_string(),
            &self.article_binding_cut.to_string(),
            &self.article_object_revision.to_string(),
            &self.health_revision.to_string(),
        ])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: u64,
    uid: String,
    article: String,
    publisher: String,
    publication: String,
    observed_ms: i64,
    raw_hash: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IndexMeta {
    format: String,
    generation: String,
    cut: Cut,
    seq: u64,
    excluded: usize,
    publishers: Vec<String>,
    entries: Vec<Entry>,
}

pub struct ArticleSearch {
    index: Lexical,
    checked_publication: Cell<i64>,
    checked_binding: Cell<i64>,
    cut: Cut,
    generation: String,
    excluded: usize,
    pub_ords: HashMap<String, u64>,
    entries: Vec<Entry>,
}

impl ArticleSearch {
    /// Opens an existing persistent article index for the archive's current article cut,
    /// or builds a fresh cut-scoped index atomically when the generation or cut changed.
    pub fn open(a: &Archive) -> Result<Self> {
        a.require_store()?;
        // Read before the cut: any concurrent late original or binding must be rechecked.
        let through = a.object_revision()?;
        let binding_through: i64 =
            a.db.prepare_cached("SELECT COALESCE(MAX(evidence_seq),0) FROM resource_bindings")?
                .query_row([], |r| r.get(0))?;
        let cut = Cut::of_archive(a)?;
        let generation = cut.generation();
        let indexes_dir = a.root.join("indexes");
        ensure!(!indexes_dir.is_symlink(), "unexpected index root symlink");
        let base = indexes_dir.join("articles");
        ensure!(!base.is_symlink(), "unexpected article index symlink");
        fs::create_dir_all(&base)?;

        let target = base.join(&generation);
        if !target.try_exists()? {
            build_generation(a, &base, &target, &cut, &generation)?;
            cleanup_stale_generations(&base, &generation, &cut.identity);
        }
        open_existing(&target, &cut, &generation, through, binding_through)
    }

    /// Returns `true` when this index still matches the archive's article capture cut,
    /// late article resource bindings, declared article object publications, and local
    /// health revision.
    pub fn is_current(&self, a: &Archive) -> Result<bool> {
        if a.identity() != &self.cut.identity {
            return Ok(false);
        }
        // Do not scan historical declarations or bindings on every page request.
        // A new capture invalidates directly; declarations and bindings are
        // immutable, so only rows appended since the last check can alter
        // selection or close an old body gap.
        let (capture, health, through, binding_through): (i64, i64, i64, i64) = a
            .db
            .prepare_cached(
                "SELECT (SELECT COALESCE(MAX(seq),0) FROM facts WHERE stream='article_capture' AND producer=? AND generation=?),
                        health_revision,
                        (SELECT revision FROM object_revisions WHERE singleton=1),
                        (SELECT COALESCE(MAX(evidence_seq),0) FROM resource_bindings)
                 FROM maintenance WHERE singleton=1",
            )?
            .query_row(params![PRODUCER, GENERATION], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
        let last = self.checked_publication.get();
        let last_binding = self.checked_binding.get();
        if capture != self.cut.article_cut
            || health != self.cut.health_revision
            || through < last
            || binding_through < last_binding
        {
            return Ok(false);
        }
        if binding_through > last_binding {
            let changed = a
                .db
                .prepare_cached(
                    "SELECT 1 FROM resource_bindings e
                     JOIN facts f ON f.uid=e.owner_uid
                     WHERE e.evidence_seq>? AND e.evidence_seq<=?
                       AND f.stream='article_capture' AND f.producer=? AND f.generation=?
                     LIMIT 1",
                )?
                .exists(params![last_binding, binding_through, PRODUCER, GENERATION])?;
            if changed {
                return Ok(false);
            }
            self.checked_binding.set(binding_through);
        }
        if through > last {
            let changed =
                a.db.prepare_cached(
                    "SELECT 1 FROM blob_publications p WHERE p.revision>? AND p.revision<=?
                 AND EXISTS(SELECT 1 FROM resource_declarations d JOIN facts f ON f.seq=d.owner_seq
                    WHERE d.expected_blob=p.blob_id AND d.slot IN ('html','document')
                    AND f.stream='article_capture' AND f.producer=? AND f.generation=?) LIMIT 1",
                )?
                .exists(params![last, through, PRODUCER, GENERATION])?;
            if changed {
                return Ok(false);
            }
            self.checked_publication.set(through);
        }
        Ok(true)
    }

    /// Reader equivalent of [`ArticleSearch::is_current`].
    pub fn is_current_reader(&self, reader: &ArchiveReader) -> Result<bool> {
        self.is_current(&reader.0)
    }

    pub fn run(&self, reader: &ArchiveReader, q: &ArticleQuery) -> Result<ArticlePage> {
        reader.0.require_store()?;
        ensure!(
            self.is_current_reader(reader)?,
            "article search snapshot expired"
        );
        let archive_cut = reader.head()?;
        let limit = if q.limit == 0 {
            DEFAULT_LIMIT
        } else {
            q.limit.min(MAX_LIMIT)
        };
        // Zero is reserved; an unknown publisher must never widen to an unfiltered scan.
        let publisher_ord = q
            .publisher
            .as_ref()
            .map(|p| self.pub_ords.get(p).copied().unwrap_or(0));
        let query_key = serde_json::to_string(&(&q.text, &q.publisher, limit))?;
        let binding = anchor(&["article-search-page:1", &self.generation, &query_key]);

        let boundary = if let Some(cursor) = &q.cursor {
            let decoded = hex::decode(cursor).context("invalid article search cursor")?;
            let (tag, ts, order, key): (String, i64, i64, u64) =
                serde_json::from_slice(&decoded).context("invalid article search cursor")?;
            ensure!(
                tag == binding,
                "stale page or changed query; restart search"
            );
            Some((ts, order, key))
        } else {
            None
        };

        let browse = q.text.trim().is_empty();
        let fetch = Query {
            text: if browse {
                BROWSE_TOKEN.to_owned()
            } else {
                q.text.clone()
            },
            room: publisher_ord,
            kind: Some(if browse { "file" } else { "body" }.to_owned()),
            limit: limit + 1,
            ..Default::default()
        };

        let mut result = self.index.chronological_page(&fetch, boundary)?;
        let more = result.hits.len() > limit;
        result.hits.truncate(limit);

        let query_for_snippet = (!browse).then_some(q.text.as_str());
        let mut hits = Vec::with_capacity(result.hits.len());
        let mut last_boundary = None;
        for hit in result.hits {
            let entry = self.entry(hit.key)?;
            // Fail closed if raw HTML or document representation vanished or was damaged.
            let _ = reader.object(&entry.raw_hash)?;
            let doc = reader.0.read_capture(&entry.uid)?;
            ensure!(
                doc.completeness == Completeness::Extracted,
                "selected article capture is no longer extracted"
            );
            last_boundary = Some((entry.observed_ms, 0i64, entry.key));
            hits.push(ArticleHit {
                uid: entry.uid.clone(),
                article: entry.article.clone(),
                publisher: entry.publisher.clone(),
                publication: entry.publication.clone(),
                title: doc.title.as_deref().map(plain_text).unwrap_or_default(),
                snippet: build_snippet(&doc, query_for_snippet)?,
                observed_ms: entry.observed_ms,
            });
        }

        let next_cursor = if more {
            let (ts, order, key) = last_boundary.context("missing pagination boundary")?;
            Some(hex::encode(serde_json::to_vec(&(binding, ts, order, key))?))
        } else {
            None
        };

        ensure!(
            self.is_current_reader(reader)?,
            "article search changed during query"
        );
        Ok(ArticlePage {
            total: result.total,
            hits,
            next_cursor,
            excluded: self.excluded,
            archive_cut,
        })
    }

    fn entry(&self, key: u64) -> Result<&Entry> {
        let idx = usize::try_from(key.checked_sub(1).context("invalid article key")?)
            .context("article key out of range")?;
        let entry = self.entries.get(idx).context("stale article index key")?;
        ensure!(entry.key == key, "article index key mismatch");
        Ok(entry)
    }
}

fn build_generation(
    a: &Archive,
    base: &Path,
    target: &Path,
    cut: &Cut,
    generation: &str,
) -> Result<()> {
    let staging = tempfile::Builder::new()
        .prefix(".build-")
        .tempdir_in(base)?;
    let meta = {
        let mut index = Lexical::open_with_writer_config(
            &staging.path().join("lexical"),
            generation,
            1,
            WRITER_BUDGET_BYTES,
        )?;
        let mut stmt = a.db.prepare(
            "SELECT f.record, f.raw FROM facts f
             JOIN (SELECT record, MIN(seq) AS first_seq FROM facts
                   WHERE stream='article_capture' AND producer=?1 AND generation=?2 GROUP BY record) g
             ON f.seq=g.first_seq ORDER BY f.record",
        )?;
        let mut rows = stmt.query(params![PRODUCER, GENERATION])?;
        let (mut publishers, mut pub_ords, mut entries) = (Vec::new(), HashMap::new(), Vec::new());
        let mut batch = Vec::with_capacity(INDEX_BATCH_SIZE);
        let (mut seq, mut excluded) = (0u64, 0usize);

        while let Some(row) = rows.next()? {
            let record = row.get_ref(0)?.as_str()?.to_owned();
            let fact = Fact::parse(row.get_ref(1)?.as_blob()?)?;
            let publisher = fact.payload["capture"]["origin"]["publisher"]
                .as_str()
                .context("missing capture publisher")?;
            let publication = fact.payload["capture"]["origin"]["publication"]
                .as_str()
                .context("missing capture publication")?;
            let history = a.article_history(publisher, publication)?;
            ensure!(history.article == record, "article history record mismatch");
            let Some(selected_uid) = history.selected else {
                excluded += 1;
                continue;
            };
            let cap = history
                .captures
                .iter()
                .find(|c| c.uid == selected_uid)
                .context("selected capture missing from history")?;
            ensure!(
                cap.completeness == Completeness::Extracted
                    && cap.origin.attested_full
                    && cap.origin.editorial_order.is_some(),
                "unselectable capture returned by history"
            );
            let doc = a.read_capture(&cap.uid)?;
            ensure!(
                doc.completeness == Completeness::Extracted,
                "capture document completeness mismatch"
            );

            let key = (entries.len() + 1) as u64;
            let mut candidate = Document {
                key,
                version: 1,
                room: 1,
                sender: 1,
                time: cap.origin.observed_ms,
                order: 0,
                has_image: !doc.images.is_empty(),
                passages: build_passages(&doc),
            };
            if index.validate_document(&candidate).is_err() {
                excluded += 1;
                continue;
            }
            candidate.room = match pub_ords.get(&cap.origin.publisher) {
                Some(&ord) => ord,
                None => {
                    publishers.push(cap.origin.publisher.clone());
                    let ord = publishers.len() as u64;
                    pub_ords.insert(cap.origin.publisher.clone(), ord);
                    ord
                }
            };
            entries.push(Entry {
                key,
                uid: cap.uid.clone(),
                article: cap.article.clone(),
                publisher: cap.origin.publisher.clone(),
                publication: cap.origin.publication.clone(),
                observed_ms: cap.origin.observed_ms,
                raw_hash: cap.raw_hash.clone(),
            });
            batch.push(candidate);
            if batch.len() >= INDEX_BATCH_SIZE {
                seq += 1;
                index.apply(&batch, &[], seq)?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            seq += 1;
            index.apply(&batch, &[], seq)?;
        }
        ensure!(
            index.num_docs() == entries.len() as u64,
            "article index document count mismatch"
        );
        IndexMeta {
            format: INDEX_FORMAT.to_owned(),
            generation: generation.to_owned(),
            cut: cut.clone(),
            seq,
            excluded,
            publishers,
            entries,
        }
    };

    a.require_store()?;
    ensure!(
        Cut::of_archive(a)? == *cut,
        "article cut changed during rebuild"
    );
    let mut file = File::create(staging.path().join("meta.json"))?;
    file.write_all(&serde_json::to_vec(&meta)?)?;
    file.sync_all()?;
    drop(file);

    let staging_path = staging.keep();
    if let Err(err) = fs::rename(&staging_path, target) {
        let _ = fs::remove_dir_all(&staging_path);
        return Err(err.into());
    }
    let _ = File::open(base).and_then(|d| d.sync_all());
    Ok(())
}

fn open_existing(
    target: &Path,
    cut: &Cut,
    generation: &str,
    through: i64,
    binding_through: i64,
) -> Result<ArticleSearch> {
    ensure!(
        !target.is_symlink() && target.is_dir(),
        "invalid article index directory"
    );
    let meta_path = target.join("meta.json");
    ensure!(
        !meta_path.is_symlink() && meta_path.is_file(),
        "missing article index metadata"
    );
    let meta: IndexMeta = serde_json::from_reader(File::open(&meta_path)?)
        .context("corrupt article index metadata")?;
    ensure!(
        meta.format == INDEX_FORMAT && meta.generation == generation && meta.cut == *cut,
        "incompatible article index metadata"
    );
    let mut pub_ords = HashMap::with_capacity(meta.publishers.len());
    for (idx, name) in meta.publishers.iter().enumerate() {
        ensure!(
            pub_ords.insert(name.clone(), (idx + 1) as u64).is_none(),
            "duplicate publisher in article index metadata"
        );
    }
    for (idx, entry) in meta.entries.iter().enumerate() {
        ensure!(
            entry.key == (idx + 1) as u64 && pub_ords.contains_key(&entry.publisher),
            "corrupt article index entries"
        );
    }

    let index = Lexical::open_with_writer_config(
        &target.join("lexical"),
        generation,
        1,
        WRITER_BUDGET_BYTES,
    )?;
    ensure!(
        index.seq() == meta.seq && index.num_docs() == meta.entries.len() as u64,
        "article index state does not match metadata"
    );
    Ok(ArticleSearch {
        index,
        checked_publication: Cell::new(through),
        checked_binding: Cell::new(binding_through),
        cut: meta.cut,
        generation: meta.generation,
        excluded: meta.excluded,
        pub_ords,
        entries: meta.entries,
    })
}

fn cleanup_stale_generations(base: &Path, active: &str, identity: &Identity) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name == active || name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        if path.is_symlink() || !path.is_dir() {
            continue;
        }
        let meta_path = path.join("meta.json");
        if meta_path.is_symlink() || !meta_path.is_file() {
            continue;
        }
        let Ok(file) = File::open(&meta_path) else {
            continue;
        };
        let Ok(meta) = serde_json::from_reader::<_, IndexMeta>(file) else {
            continue;
        };
        if meta.format == INDEX_FORMAT && meta.generation == name && meta.cut.identity == *identity
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn build_passages(doc: &ArticleDocument) -> Vec<Passage> {
    let mut passages = vec![Passage {
        kind: "file".to_owned(),
        text: BROWSE_TOKEN.to_owned(),
    }];
    if let Some(title) = doc.title.as_deref().filter(|t| !t.trim().is_empty()) {
        passages.push(Passage {
            kind: "body".to_owned(),
            text: title.to_owned(),
        });
    }
    let mut chunk = String::new();
    for node in &doc.nodes {
        let text = node.text.trim();
        if text.is_empty() {
            continue;
        }
        if !chunk.is_empty() && chunk.len() + 1 + text.len() > MAX_PASSAGE_BYTES {
            passages.push(Passage {
                kind: "body".to_owned(),
                text: std::mem::take(&mut chunk),
            });
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(text);
    }
    if !chunk.is_empty() {
        passages.push(Passage {
            kind: "body".to_owned(),
            text: chunk,
        });
    }
    passages
}

fn build_snippet(doc: &ArticleDocument, query: Option<&str>) -> Result<String> {
    if let Some(q) = query {
        let mut fallback: Option<(&str, usize)> = None;
        for node in &doc.nodes {
            if node.text.trim().is_empty() {
                continue;
            }
            if let Some(&(start, _)) = passage_spans(&node.text, q, true)?.first() {
                return Ok(window_snippet(&node.text, start, SNIPPET_MAX_CHARS));
            }
            if fallback.is_none() {
                if let Some(&(start, _)) = spans(&node.text, q)?.first() {
                    fallback = Some((node.text.as_str(), start));
                }
            }
        }
        if let Some((text, start)) = fallback {
            return Ok(window_snippet(text, start, SNIPPET_MAX_CHARS));
        }
    }
    Ok(browse_snippet(doc))
}

fn window_snippet(text: &str, start: usize, max_chars: usize) -> String {
    let start = start.min(text.len());
    let mut byte_start = start;
    for (idx, _) in text[..start].char_indices().rev().take(max_chars / 3) {
        byte_start = idx;
    }
    let (byte_end, truncated_end) = match text[byte_start..].char_indices().nth(max_chars) {
        Some((rel, _)) => (byte_start + rel, true),
        None => (text.len(), false),
    };
    let mut out = plain_text(&text[byte_start..byte_end]);
    if byte_start > 0 && !out.is_empty() {
        out = format!("...{out}");
    }
    if truncated_end && !out.is_empty() {
        out.push_str("...");
    }
    out
}

fn browse_snippet(doc: &ArticleDocument) -> String {
    let (mut out, mut count, mut truncated) = (String::new(), 0usize, false);
    for node in &doc.nodes {
        if push_plain_bounded(&mut out, &mut count, &node.text, SNIPPET_MAX_CHARS) {
            truncated = true;
            break;
        }
    }
    if out.is_empty() {
        if let Some(title) = &doc.title {
            truncated = push_plain_bounded(&mut out, &mut count, title, SNIPPET_MAX_CHARS);
        }
    }
    if truncated && !out.is_empty() {
        out.push_str("...");
    }
    out
}

fn plain_text(input: &str) -> String {
    let (mut out, mut count) = (String::with_capacity(input.len().min(512)), 0usize);
    let _ = push_plain_bounded(&mut out, &mut count, input, usize::MAX);
    out
}

fn push_plain_bounded(out: &mut String, count: &mut usize, input: &str, max_chars: usize) -> bool {
    let mut pending_space = !out.is_empty();
    for ch in input.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if *count >= max_chars {
                return true;
            }
            out.push(' ');
            *count += 1;
            pending_space = false;
        }
        if *count >= max_chars {
            return true;
        }
        out.push(ch);
        *count += 1;
    }
    false
}
