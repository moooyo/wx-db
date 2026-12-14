//! One request plan shared by local clients. Search is downstream of both durable stores.
use crate::{
    lexical::{passage_spans, Document, Lexical, LexicalReader, Passage, Query},
    model::Root,
    Archive, Catalog,
};
use anyhow::{ensure, Context, Result};
use rusqlite::params;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

#[derive(Clone, Debug, Default, serde::Deserialize, clap::Args)]
#[serde(default, deny_unknown_fields)]
pub struct Filter {
    pub text: String,
    #[arg(long)]
    pub cursor: Option<String>,
    #[arg(long)]
    pub room: Option<String>,
    #[arg(long)]
    pub sender: Option<String>,
    #[arg(long)]
    pub after: Option<i64>,
    #[arg(long)]
    pub before: Option<i64>,
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub exclude: Option<String>,
    #[arg(long)]
    pub relevance: bool,
    #[arg(long)]
    pub has_image: bool,
    /// Require all positive clauses in the OCR of one image (chronological only).
    #[arg(long)]
    pub same_image: bool,
    #[arg(long, default_value_t = 30)]
    pub limit: usize,
}
/// Exceeding the complete verification budget must never produce partial totals.
#[derive(Debug)]
pub struct ImageQueryTooBroad;
impl std::fmt::Display for ImageQueryTooBroad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Same-image search is too broad. Narrow by conversation, sender or time.")
    }
}
impl std::error::Error for ImageQueryTooBroad {}

#[derive(Debug, Serialize)]
pub struct Evidence {
    pub kind: String,
    pub slot: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_hash: Option<String>,
    pub text: String,
    pub ranges: Vec<(usize, usize)>,
}
#[derive(Debug, Serialize)]
pub struct Match {
    pub root: Root,
    pub evidence: Vec<Evidence>,
}
#[derive(Debug, Serialize)]
pub struct Page {
    pub epoch: String,
    pub reader_cut: u64,
    pub archive_cut: i64,
    pub coverage: &'static str,
    pub total: usize,
    pub facets: BTreeMap<String, usize>,
    pub hits: Vec<Match>,
    pub next_cursor: Option<String>,
}

pub struct Search {
    index: Lexical,
    ords: Arc<HashMap<String, u64>>,
    labels: Arc<Vec<String>>,
    epoch: String,
}
impl Search {
    pub fn open(archive: &Archive, c: &Catalog) -> Result<Self> {
        c.check(archive)?;
        let dir = archive.root.join("indexes/messages").join(&c.epoch);
        std::fs::create_dir_all(&dir)?;
        let mut s = Self {
            ords: Arc::default(),
            labels: Arc::new(vec![String::new()]),
            index: Lexical::open(&dir, &c.epoch)?,
            epoch: c.epoch.clone(),
        };
        s.sync(c)?;
        Ok(s)
    }
    pub(crate) fn document_count(&self) -> u64 {
        self.index.num_docs()
    }
    pub fn seq(&self) -> u64 {
        self.index.seq()
    }
    pub fn sync(&mut self, c: &Catalog) -> Result<()> {
        let (_, cut, _) = c.cut()?;
        ensure!(
            self.epoch == c.epoch && !c.has_dirty_rooms()? && self.seq() <= cut,
            "incompatible or incomplete catalog"
        );
        // Catalog ordinals are dense, append-only and never reassigned within an epoch.
        let mut ord =
            c.db.prepare("SELECT id,value FROM ordinals WHERE id>=? ORDER BY id")?;
        let mut rs = ord.query([self.labels.len() as i64])?;
        while let Some(row) = rs.next()? {
            let id: u64 = row.get(0)?;
            ensure!(id == self.labels.len() as u64, "catalog ordinal gap");
            let value: String = row.get(1)?;
            Arc::make_mut(&mut self.ords).insert(value.clone(), id);
            Arc::make_mut(&mut self.labels).push(value);
        }

        if self.seq() == cut {
            return Ok(());
        }
        // Single-owner catch-up: only serve after the entire catalog cut is visible.
        // Replaying a partially applied window always replaces a root by key.
        let mut stmt = c.db.prepare(
            "SELECT seq,id FROM changes WHERE seq>? AND seq<=? ORDER BY seq LIMIT 16384",
        )?;
        while self.seq() < cut {
            let mut changes = stmt.query(params![self.seq(), cut])?;
            let mut next = self.seq();
            let mut ids = BTreeSet::new();
            while let Some(row) = changes.next()? {
                next = row.get(0)?;
                ids.insert(row.get::<_, i64>(1)?);
            }
            ensure!(next > self.seq(), "missing catalog change window");
            let mut docs = Vec::new();
            let mut deleted = vec![];
            let ids: Vec<_> = ids.into_iter().collect();
            for chunk in ids.chunks(512) {
                let mut batch = load(c, chunk)?;
                for &id in chunk {
                    if let Some((v, r)) = batch.remove(&id) {
                        let m = &r.message;
                        docs.push(Document {
                            key: id as u64,
                            version: v,
                            room: *self.ords.get(&m.room).context("room ordinal missing")?,
                            sender: *self.ords.get(&m.sender).context("sender ordinal missing")?,
                            time: m.time,
                            order: m.order,
                            has_image: r
                                .attachments
                                .iter()
                                .any(|a| a.media_kind.as_deref() == Some("image")),
                            passages: passages(c, &r, None)?.into_iter().map(|(p, _)| p).collect(),
                        });
                    } else {
                        deleted.push(id as u64);
                    }
                }
            }
            // Document validation happens before any writer mutation. Only quarantine
            // reproducible input errors. A writer, disk or reload error must propagate.
            if let Err(error) = self.index.apply(&docs, &deleted, next) {
                let mut rejected = Vec::new();
                docs.retain(|d| match self.index.validate_document(d) {
                    Ok(()) => true,
                    Err(_) => {
                        rejected.push(d.key);
                        false
                    }
                });
                if rejected.is_empty() {
                    return Err(error);
                }
                let tx = c.db.unchecked_transaction()?;
                for id in &rejected {
                    tx.execute(
                        "INSERT OR REPLACE INTO skipped VALUES(?,'unsupported_search_document')",
                        [id],
                    )?;
                }
                tx.commit()?;
                deleted.extend(rejected);
                self.index.apply(&docs, &deleted, next)?;
            }
            ensure!(self.seq() == next, "index commit failed to advance");
        }
        ensure!(self.seq() == cut, "reader not current");
        Ok(())
    }
    pub fn snapshot(&self) -> SearchReader {
        SearchReader {
            index: self.index.snapshot(),
            epoch: self.epoch.clone(),
            ords: self.ords.clone(),
            labels: self.labels.clone(),
        }
    }
    pub fn run(&self, c: &Catalog, f: &Filter) -> Result<Page> {
        self.snapshot().run(c, f)
    }
}

/// Immutable lexical cut with matching ordinal translations. A reader cannot
/// reload the writer's segments or observe a newly allocated room ordinal.
#[derive(Clone)]
pub struct SearchReader {
    index: LexicalReader,
    ords: Arc<HashMap<String, u64>>,
    labels: Arc<Vec<String>>,
    epoch: String,
}
impl SearchReader {
    pub fn seq(&self) -> u64 {
        self.index.seq()
    }
    pub fn run(&self, c: &Catalog, f: &Filter) -> Result<Page> {
        c.check_limit()?;
        let (archive_cut, seq, partial) = c.cut()?;
        ensure!(
            self.epoch == c.epoch && self.seq() == seq && (!partial || !c.has_dirty_rooms()?),
            "search snapshot expired"
        );
        // Zero is reserved; an unknown filter must not turn into an unfiltered query.
        let resolve = |s: &String| self.ords.get(s).copied().unwrap_or(0);
        ensure!(
            !f.same_image || (!f.relevance && f.kind.as_deref().is_none_or(|k| k == "ocr")),
            "same-image requires chronological OCR search"
        );
        let q = Query {
            text: f.text.clone(),
            room: f.room.as_ref().map(resolve),
            sender: f.sender.as_ref().map(resolve),
            after: f.after,
            before: f.before,
            kind: if f.same_image {
                Some("ocr".to_owned())
            } else {
                f.kind.clone()
            },
            exclude: f.exclude.clone(),
            relevance: f.relevance,
            has_image: f.has_image || f.same_image,
            limit: if f.limit == 0 { 30 } else { f.limit.min(200) },
        };
        let binding = crate::archive::anchor(&[
            if f.same_image {
                "same-image-page"
            } else {
                "search-page"
            },
            &self.epoch,
            &seq.to_string(),
            &serde_json::to_string(&q)?,
        ]);
        let boundary = if let Some(cursor) = &f.cursor {
            let (tag, ts, order, key): (String, i64, i64, u64) =
                serde_json::from_slice(&hex::decode(cursor)?)?;
            ensure!(
                tag == binding,
                "stale page or changed query; restart search"
            );
            Some((ts, order, key))
        } else {
            None
        };
        let (total, facets, hits, more) = if f.same_image {
            self.same_image(c, &q, boundary)?
        } else {
            let mut fetch = q.clone();
            if !q.relevance {
                fetch.limit += 1;
            }
            let mut result = self.index.chronological_page(&fetch, boundary)?;
            c.check_limit()?;
            let more = result.hits.len() > q.limit;
            result.hits.truncate(q.limit);
            let mut facets = BTreeMap::new();
            for (id, n) in result.facets {
                let name = self.labels.get(id as usize).context("stale room ordinal")?;
                facets.insert(name.clone(), n);
            }
            let ids = result.hits.iter().map(|h| h.key as i64).collect::<Vec<_>>();
            let mut rows = load(c, &ids)?;
            let mut hits = vec![];
            for hit in result.hits {
                c.check_limit()?;
                let (version, root) = rows
                    .remove(&(hit.key as i64))
                    .context("stale search result")?;
                ensure!(hit.version == version, "stale evidence");
                let evidence = evidence(c, &root, &q, None)?;
                hits.push(Match { root, evidence });
            }
            (result.total, facets, hits, more)
        };
        let next_cursor = if more {
            let last = hits.last().context("missing boundary")?;
            let msg = &last.root.message;
            Some(hex::encode(serde_json::to_vec(&(
                binding,
                msg.time,
                msg.order,
                crate::model::key(&last.root.handle) as u64,
            ))?))
        } else {
            None
        };
        Ok(Page {
            next_cursor,
            epoch: c.epoch.clone(),
            archive_cut,
            reader_cut: self.seq(),
            coverage: if partial {
                "partial"
            } else {
                "imported_facts_only"
            },
            total,
            facets,
            hits,
        })
    }

    /// Candidate totals are never exposed as correlated totals. Narrow the query
    /// rather than silently truncating or post-filtering only the visible page.
    fn same_image(
        &self,
        c: &Catalog,
        fetch: &Query,
        boundary: Option<(i64, i64, u64)>,
    ) -> Result<Selection> {
        const MAX_CANDIDATES: usize = 2048;
        let mut all = fetch.clone();
        all.limit = MAX_CANDIDATES;
        let candidates = self.index.chronological_page(&all, None)?;
        ensure!(candidates.total <= MAX_CANDIDATES, ImageQueryTooBroad);
        ensure!(
            candidates.total == candidates.hits.len(),
            "incomplete candidate set"
        );
        let mut hits = Vec::new();
        let mut facets = BTreeMap::new();
        let mut total = 0;
        let mut more = false;
        let mut remaining = 32 * 1024 * 1024usize;
        for hit in candidates.hits {
            c.check_limit()?;
            let (version, raw): (u64, String) =
                c.db.prepare_cached("SELECT version,json FROM messages WHERE id=?")?
                    .query_row([hit.key as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
            ensure!(version == hit.version, "stale evidence");
            remaining = remaining.checked_sub(raw.len()).ok_or(ImageQueryTooBroad)?;
            let root: Root = serde_json::from_str(&raw)?;
            let evidence = evidence(c, &root, fetch, Some(&mut remaining))?;
            if evidence.is_empty() {
                continue;
            }
            total += 1;
            *facets.entry(root.message.room.clone()).or_insert(0) += 1;
            if boundary.is_some_and(|b| (root.message.time, root.message.order, hit.key) >= b) {
                continue;
            }
            if hits.len() < fetch.limit {
                hits.push(Match { root, evidence });
            } else {
                more = true;
            }
        }
        Ok((total, facets, hits, more))
    }
}
type Selection = (usize, BTreeMap<String, usize>, Vec<Match>, bool);
fn evidence(
    c: &Catalog,
    root: &Root,
    q: &Query,
    image_budget: Option<&mut usize>,
) -> Result<Vec<Evidence>> {
    let same_image = image_budget.is_some();
    let mut evidence = Vec::new();
    let images = if same_image {
        root.attachments
            .iter()
            .filter(|a| a.media_kind.as_deref() == Some("image"))
            .map(|a| a.hash.as_str())
            .collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    for (slot, (p, hash)) in passages(c, root, image_budget)?.into_iter().enumerate() {
        if q.kind.as_ref().is_some_and(|k| k != &p.kind)
            || (same_image && !hash.is_some_and(|h| images.contains(h)))
        {
            continue;
        }
        let ranges = passage_spans(&p.text, &q.text, same_image)?;
        if !ranges.is_empty() {
            evidence.push(Evidence {
                kind: p.kind,
                slot,
                object_hash: hash.map(str::to_owned),
                text: p.text,
                ranges,
            });
        }
    }
    Ok(evidence)
}
fn passages<'a>(
    c: &Catalog,
    r: &'a Root,
    budget: Option<&mut usize>,
) -> Result<Vec<(Passage, Option<&'a str>)>> {
    let mut unlimited = usize::MAX;
    let budget = budget.unwrap_or(&mut unlimited);
    let mut out = vec![(
        Passage {
            kind: "body".into(),
            text: r.message.text.clone(),
        },
        None,
    )];
    out.extend(r.message.forwarded.iter().map(|v| {
        (
            Passage {
                kind: "forward".into(),
                text: v.clone(),
            },
            None,
        )
    }));
    let mut seen = BTreeSet::new();
    for a in &r.attachments {
        if seen.insert(&a.hash) {
            for d in c.choices_bounded(&a.hash, budget)?.selected {
                out.push((
                    Passage {
                        kind: d.kind,
                        text: d.text,
                    },
                    Some(a.hash.as_str()),
                ));
            }
        }
    }
    Ok(out)
}
fn load(c: &Catalog, ids: &[i64]) -> Result<HashMap<i64, (u64, Root)>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let mut s = c.db.prepare_cached(&format!(
        "SELECT id,version,json FROM messages WHERE id IN ({placeholders})"
    ))?;
    let mut rs = s.query(rusqlite::params_from_iter(ids))?;
    let mut out = HashMap::new();
    while let Some(r) = rs.next()? {
        out.insert(
            r.get(0)?,
            (r.get(1)?, serde_json::from_str(r.get_ref(2)?.as_str()?)?),
        );
    }
    Ok(out)
}
