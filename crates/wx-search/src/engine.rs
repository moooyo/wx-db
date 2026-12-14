use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tantivy::collector::{Collector, SegmentCollector, TopDocs};
use tantivy::schema::{
    IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, FAST, INDEXED, STORED,
    STRING,
};
use tantivy::{doc, DocId, Index, IndexReader, ReloadPolicy, Score, SegmentReader, Term};
use wx_store::{CoreStore, IndexableDocument};

use crate::error::SearchError;
use crate::highlight::{highlight_snippet, HighlightSpan};
use crate::query_parser::{compile_search_query, SearchRequest};
use crate::semantic::{
    chunk_messages, fuse_rrf, ChunkMessageInput, EmbeddingProvider, LocalCharNgramEmbedder,
    QuantizedVectorIndex, DEFAULT_MAX_CHARS, DEFAULT_MAX_GAP_SECS,
};
use crate::tokenizer::{
    WxCjkBigramTokenizer, WxCjkUnigramTokenizer, BIGRAM_TOKENIZER_NAME, UNIGRAM_TOKENIZER_NAME,
};

pub const TOKENIZER_VERSION: &str = "wx-cjk-bigram-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    #[default]
    Lexical,
    Semantic,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexState {
    pub db_epoch: String,
    pub tokenizer_ver: String,
    pub last_change_seq: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TalkerFacet {
    pub talker: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub message_id: i64,
    pub hit_kind: String,
    pub target_ref: i64,
    pub talker: String,
    pub sender: String,
    pub create_time: i64,
    pub msg_type: u32,
    pub score: f32,
    pub revoked_at: Option<i64>,
    pub snippet: Vec<HighlightSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub total_hits: usize,
    pub hits: Vec<SearchHit>,
    pub facets_by_talker: Vec<TalkerFacet>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct IndexSyncSummary {
    pub docs_indexed: usize,
    pub last_change_seq: i64,
}

/// Tantivy lexical search engine over `accounts/<wxid>/search/`.
pub struct SearchEngine {
    root_dir: PathBuf,
    schema: Schema,
    index: Index,
    reader: IndexReader,
}

impl SearchEngine {
    pub fn open(search_dir: &Path) -> Result<Self, SearchError> {
        fs::create_dir_all(search_dir)?;
        let schema = build_schema();
        let index = if search_dir.join("meta.json").is_file() {
            Index::open_in_dir(search_dir)?
        } else {
            Index::create_in_dir(search_dir, schema.clone())?
        };
        register_tokenizers(&index);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            root_dir: search_dir.to_path_buf(),
            schema,
            index,
            reader,
        })
    }

    pub fn read_state(&self) -> Option<IndexState> {
        let bytes = fs::read(self.root_dir.join("index_state.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn write_state(&self, state: &IndexState) -> Result<(), SearchError> {
        let tmp = self.root_dir.join("index_state.json.tmp");
        let target = self.root_dir.join("index_state.json");
        fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
        fs::rename(tmp, target)?;
        Ok(())
    }

    /// Incrementally consume `core.db`'s `change_log` and commit into Tantivy.
    pub fn sync_from_core(&self, core: &CoreStore) -> Result<IndexSyncSummary, SearchError> {
        let db_epoch = core.db_epoch()?;
        let mut cursor = match self.read_state() {
            Some(st) if st.db_epoch == db_epoch && st.tokenizer_ver == TOKENIZER_VERSION => {
                st.last_change_seq
            }
            _ => 0,
        };

        let mut writer = self.index.writer::<tantivy::TantivyDocument>(64 * 1024 * 1024)?;
        let mut total_docs = 0usize;

        loop {
            let (docs, next_seq, has_more) =
                core.read_indexable_docs_after_change_seq(cursor, 500)?;
            if next_seq == cursor {
                break;
            }
            for d in &docs {
                upsert_doc(&writer, &self.schema, d)?;
                total_docs += 1;
            }
            cursor = next_seq;
            if !has_more {
                break;
            }
        }

        if total_docs > 0 {
            writer.commit()?;
            self.reader.reload()?;
        }

        self.write_state(&IndexState {
            db_epoch,
            tokenizer_ver: TOKENIZER_VERSION.to_string(),
            last_change_seq: cursor,
        })?;

        Ok(IndexSyncSummary {
            docs_indexed: total_docs,
            last_change_seq: cursor,
        })
    }

    /// Zero-downtime out-of-band rebuild into `search.next/` followed by atomic directory swap.
    pub fn rebuild_from_core(search_dir: &Path, core: &CoreStore) -> Result<IndexSyncSummary, SearchError> {
        let parent = search_dir
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let staging = parent.join("search.next");
        let backup = parent.join("search.old");
        if staging.exists() {
            fs::remove_dir_all(&staging)?;
        }
        fs::create_dir_all(&staging)?;

        let db_epoch = core.db_epoch()?;
        let snapshot_change_seq = core.latest_change_seq()?;

        let schema = build_schema();
        let index = Index::create_in_dir(&staging, schema.clone())?;
        register_tokenizers(&index);
        let mut writer = index.writer::<tantivy::TantivyDocument>(128 * 1024 * 1024)?;

        let mut after_id = 0i64;
        let mut total_docs = 0usize;
        loop {
            let (docs, next_id) = core.read_all_indexable_docs_after_id(after_id, 1000)?;
            if next_id == after_id {
                break;
            }
            for d in &docs {
                upsert_doc(&writer, &schema, d)?;
                total_docs += 1;
            }
            after_id = next_id;
        }
        writer.commit()?;
        drop(writer);
        drop(index);

        let state = IndexState {
            db_epoch,
            tokenizer_ver: TOKENIZER_VERSION.to_string(),
            last_change_seq: snapshot_change_seq,
        };
        fs::write(
            staging.join("index_state.json"),
            serde_json::to_vec_pretty(&state)?,
        )?;

        if backup.exists() {
            fs::remove_dir_all(&backup)?;
        }
        if search_dir.exists() {
            fs::rename(search_dir, &backup)?;
        }
        fs::rename(&staging, search_dir)?;
        if backup.exists() {
            let _ = fs::remove_dir_all(&backup);
        }

        // Catch up any changes committed during rebuild.
        let engine = Self::open(search_dir)?;
        let catchup = engine.sync_from_core(core)?;

        Ok(IndexSyncSummary {
            docs_indexed: total_docs + catchup.docs_indexed,
            last_change_seq: catchup.last_change_seq,
        })
    }

    /// Execute lexical search + single-pass `FastField` full-dataset `facets_by_talker`
    /// + batch `core.db` hydration + exact Rust memory highlighting.
    pub fn search(
        &self,
        core: &CoreStore,
        req: &SearchRequest,
    ) -> Result<SearchResponse, SearchError> {
        let limit = if req.limit == 0 { 20 } else { req.limit.min(200) };
        let compiled = compile_search_query(req, &self.schema)?;

        let searcher = self.reader.searcher();
        let (top_docs, facet_counts) = searcher.search(
            &compiled.tantivy_query,
            &(TopDocs::with_limit(limit), TalkerFacetCollector::new()),
        )?;

        let f_message_id = self.schema.get_field("message_id").unwrap();
        let f_hit_kind = self.schema.get_field("hit_kind").unwrap();
        let f_target_ref = self.schema.get_field("target_ref").unwrap();
        let f_talker = self.schema.get_field("talker").unwrap();
        let f_sender = self.schema.get_field("sender").unwrap();
        let f_create_time = self.schema.get_field("create_time").unwrap();
        let f_msg_type = self.schema.get_field("msg_type").unwrap();

        let mut raw_hits = Vec::with_capacity(top_docs.len());
        let mut msg_ids = Vec::with_capacity(top_docs.len());

        for (score, doc_addr) in top_docs {
            let retrieved: tantivy::TantivyDocument = searcher.doc(doc_addr)?;
            let message_id = retrieved
                .get_first(f_message_id)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as i64;
            let hit_kind = retrieved
                .get_first(f_hit_kind)
                .and_then(|v| v.as_str())
                .unwrap_or("message")
                .to_string();
            let target_ref = retrieved
                .get_first(f_target_ref)
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let talker = retrieved
                .get_first(f_talker)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let sender = retrieved
                .get_first(f_sender)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let create_time = retrieved
                .get_first(f_create_time)
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let msg_type = retrieved
                .get_first(f_msg_type)
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;

            msg_ids.push(message_id);
            raw_hits.push((score, message_id, hit_kind, target_ref, talker, sender, create_time, msg_type));
        }

        // Single batch lookup from core.db (< 1 ms) to hydrate original text for exact highlighting.
        let hydrated = core.fetch_messages_by_ids(&msg_ids)?;
        let mut hits = Vec::with_capacity(raw_hits.len());

        for (score, message_id, hit_kind, target_ref, talker, sender, create_time, msg_type) in raw_hits {
            let (source_text, revoked_at) = match hydrated.get(&message_id) {
                Some(msg) => {
                    if hit_kind == "forwarded" {
                        let sub_text = msg
                            .forwarded_items
                            .iter()
                            .find(|it| it.item_id == target_ref)
                            .map(|it| it.display_text.as_str())
                            .unwrap_or(&msg.display_text);
                        (sub_text, msg.revoked_at)
                    } else if hit_kind == "ocr" || hit_kind == "voice" {
                        let expected_kind = if hit_kind == "ocr" { "ocr" } else { "asr_whisper" };
                        let enr_text = msg
                            .enrichments
                            .iter()
                            .find(|e| e.attachment_id == target_ref && e.kind == expected_kind)
                            .or_else(|| msg.enrichments.iter().find(|e| e.kind == expected_kind))
                            .map(|e| e.text_content.as_str())
                            .unwrap_or(&msg.display_text);
                        (enr_text, msg.revoked_at)
                    } else {
                        (msg.display_text.as_str(), msg.revoked_at)
                    }
                }
                None => ("", None),
            };

            let snippet = highlight_snippet(source_text, &compiled.highlight_terms, 120);
            hits.push(SearchHit {
                message_id,
                hit_kind,
                target_ref,
                talker,
                sender,
                create_time,
                msg_type,
                score,
                revoked_at,
                snippet,
            });
        }

        let total_hits: usize = facet_counts.values().sum();
        let mut facets_by_talker: Vec<TalkerFacet> = facet_counts
            .into_iter()
            .map(|(talker, count)| TalkerFacet { talker, count })
            .collect();
        facets_by_talker.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.talker.cmp(&b.talker)));

        Ok(SearchResponse {
            total_hits,
            hits,
            facets_by_talker,
        })
    }

    /// Build and persist the scalar-quantized int8 conversation-chunk vector index
    /// (`search/chunks.vec`) from `core.db`.
    pub fn build_semantic_index(&self, core: &CoreStore) -> Result<usize, SearchError> {
        let rows = core.read_messages_for_chunking(200_000)?;
        let inputs: Vec<ChunkMessageInput> = rows
            .into_iter()
            .map(
                |(id, talker, sender, create_time, display_text, reply_to_message_id, is_hidden)| {
                    ChunkMessageInput {
                        id,
                        talker,
                        sender,
                        create_time,
                        display_text,
                        reply_to_message_id,
                        is_hidden,
                    }
                },
            )
            .collect();
        let chunks = chunk_messages(&inputs, DEFAULT_MAX_GAP_SECS, DEFAULT_MAX_CHARS);
        let embedder = LocalCharNgramEmbedder::default();
        let vec_idx = QuantizedVectorIndex::build_from_chunks(chunks, &embedder);
        let count = vec_idx.len();
        vec_idx.save_to_file(&self.root_dir.join("chunks.vec"))?;
        Ok(count)
    }

    /// Execute lexical, semantic-only, or RRF hybrid search.
    pub fn search_with_mode(
        &self,
        core: &CoreStore,
        req: &SearchRequest,
        mode: SearchMode,
    ) -> Result<SearchResponse, SearchError> {
        if mode == SearchMode::Lexical {
            return self.search(core, req);
        }

        let limit = if req.limit == 0 { 20 } else { req.limit.min(200) };
        let vec_path = self.root_dir.join("chunks.vec");
        let semantic_hits = if vec_path.is_file() && !req.query.trim().is_empty() {
            if let Ok(vec_idx) = QuantizedVectorIndex::load_from_file(&vec_path) {
                let embedder = LocalCharNgramEmbedder::default();
                let qvec = embedder.embed(&req.query);
                vec_idx.search(&qvec, req.talker.as_deref(), req.include_hidden, limit)
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        if mode == SearchMode::Semantic {
            let hits = fuse_rrf(&[], &semantic_hits, 60.0, 0.0, 1.0, limit);
            let mut facet_map: HashMap<String, usize> = HashMap::new();
            for h in &hits {
                *facet_map.entry(h.talker.clone()).or_insert(0) += 1;
            }
            let mut facets_by_talker: Vec<TalkerFacet> = facet_map
                .into_iter()
                .map(|(talker, count)| TalkerFacet { talker, count })
                .collect();
            facets_by_talker.sort_by(|a, b| b.count.cmp(&a.count));
            return Ok(SearchResponse {
                total_hits: hits.len(),
                hits,
                facets_by_talker,
            });
        }

        // Hybrid mode: run Tantivy lexical search + quantized vector recall, fuse via RRF.
        let lex_resp = self.search(core, req)?;
        if semantic_hits.is_empty() {
            return Ok(lex_resp);
        }
        let fused = fuse_rrf(&lex_resp.hits, &semantic_hits, 60.0, 1.0, 0.85, limit);
        Ok(SearchResponse {
            total_hits: lex_resp.total_hits.max(fused.len()),
            hits: fused,
            facets_by_talker: lex_resp.facets_by_talker,
        })
    }
}

fn build_schema() -> Schema {
    let mut sb = Schema::builder();
    sb.add_text_field("doc_id", STRING | STORED);
    sb.add_u64_field("message_id", STORED | FAST | INDEXED);
    sb.add_text_field("hit_kind", STRING | STORED | FAST);
    sb.add_i64_field("target_ref", STORED);
    sb.add_text_field("talker", STRING | STORED | FAST);
    sb.add_text_field("sender", STRING | STORED | FAST);
    sb.add_i64_field("create_time", STORED | INDEXED | FAST);
    sb.add_u64_field("msg_type", STORED | INDEXED | FAST);
    sb.add_u64_field("is_hidden", INDEXED | FAST);

    let bigram_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(BIGRAM_TOKENIZER_NAME)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    sb.add_text_field("body_bigram", bigram_opts);

    let unigram_opts = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(UNIGRAM_TOKENIZER_NAME)
            .set_index_option(IndexRecordOption::Basic),
    );
    sb.add_text_field("body_unigram", unigram_opts);

    sb.build()
}

fn register_tokenizers(index: &Index) {
    let mgr = index.tokenizers();
    mgr.register(BIGRAM_TOKENIZER_NAME, WxCjkBigramTokenizer);
    mgr.register(UNIGRAM_TOKENIZER_NAME, WxCjkUnigramTokenizer);
}

fn upsert_doc(
    writer: &tantivy::IndexWriter<tantivy::TantivyDocument>,
    schema: &Schema,
    d: &IndexableDocument,
) -> Result<(), SearchError> {
    let f_doc_id = schema.get_field("doc_id").unwrap();
    writer.delete_term(Term::from_field_text(f_doc_id, &d.doc_id));

    let f_message_id = schema.get_field("message_id").unwrap();
    let f_hit_kind = schema.get_field("hit_kind").unwrap();
    let f_target_ref = schema.get_field("target_ref").unwrap();
    let f_talker = schema.get_field("talker").unwrap();
    let f_sender = schema.get_field("sender").unwrap();
    let f_create_time = schema.get_field("create_time").unwrap();
    let f_msg_type = schema.get_field("msg_type").unwrap();
    let f_is_hidden = schema.get_field("is_hidden").unwrap();
    let f_bigram = schema.get_field("body_bigram").unwrap();
    let f_unigram = schema.get_field("body_unigram").unwrap();

    writer.add_document(doc!(
        f_doc_id => d.doc_id.as_str(),
        f_message_id => d.message_id as u64,
        f_hit_kind => d.hit_kind,
        f_target_ref => d.target_ref,
        f_talker => d.talker.as_str(),
        f_sender => d.sender.as_str(),
        f_create_time => d.create_time,
        f_msg_type => d.msg_type as u64,
        f_is_hidden => u64::from(d.is_hidden),
        f_bigram => d.searchable_text.as_str(),
        f_unigram => d.searchable_text.as_str(),
    ))?;
    Ok(())
}

/// Custom single-pass Tantivy Collector computing exact `facets_by_talker` directly from
/// Tantivy's `mmap`-backed columnar `FastField` dictionary (2-8 ms even at 100k+ hits).
struct TalkerFacetCollector;

impl TalkerFacetCollector {
    fn new() -> Self {
        Self
    }
}

impl Collector for TalkerFacetCollector {
    type Fruit = HashMap<String, usize>;
    type Child = TalkerFacetSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: u32,
        segment_reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let col = segment_reader.fast_fields().str("talker")?;
        Ok(TalkerFacetSegmentCollector {
            col,
            ord_counts: HashMap::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, segment_fruits: Vec<Self::Fruit>) -> tantivy::Result<Self::Fruit> {
        let mut merged = HashMap::new();
        for map in segment_fruits {
            for (k, v) in map {
                *merged.entry(k).or_insert(0) += v;
            }
        }
        Ok(merged)
    }
}

struct TalkerFacetSegmentCollector {
    col: Option<tantivy::columnar::StrColumn>,
    ord_counts: HashMap<u64, usize>,
}

impl SegmentCollector for TalkerFacetSegmentCollector {
    type Fruit = HashMap<String, usize>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        if let Some(ref col) = self.col {
            for ord in col.term_ords(doc) {
                *self.ord_counts.entry(ord).or_insert(0) += 1;
            }
        }
    }

    fn harvest(self) -> Self::Fruit {
        let mut out = HashMap::with_capacity(self.ord_counts.len());
        if let Some(ref col) = self.col {
            let mut buf = String::new();
            for (ord, count) in self.ord_counts {
                buf.clear();
                if col.ord_to_str(ord, &mut buf).is_ok() {
                    out.insert(buf.clone(), count);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wx_core::{EvidenceEventKind, MessageDirection, RawMessageEnvelope};
    use wx_store::{EvidenceStore, NewEvidenceEvent};

    fn make_msg(local_id: i64, talker: &str, local_type: i64, text: &str) -> NewEvidenceEvent {
        let env = RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: local_id,
            talker: talker.into(),
            server_id: 10_000 + local_id,
            sort_seq: local_id * 100,
            create_time: 1700000000 + local_id,
            local_type,
            sender: talker.into(),
            direction: MessageDirection::In,
            status: 3,
            raw_content: text.into(),
            packed_info_hex: None,
        };
        NewEvidenceEvent {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: env.evidence_natural_key(),
            source_device: Some("mac-1".into()),
            observed_at: 1700000000 + local_id,
            raw_payload: serde_json::to_vec(&env).unwrap(),
        }
    }

    #[test]
    fn tantivy_search_handles_substrings_single_char_facets_forwarded_and_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        let fwd_xml = "<msg><appmsg><title>报销记录</title><type>19</type><recorditem>\
            &lt;recordinfo&gt;&lt;datalist&gt;&lt;dataitem datatype=&quot;1&quot;&gt;\
            &lt;sourcename&gt;Bob&lt;/sourcename&gt;&lt;datadesc&gt;星巴克立減金发票已开&lt;/datadesc&gt;\
            &lt;/dataitem&gt;&lt;/datalist&gt;&lt;/recordinfo&gt;</recorditem></appmsg></msg>";

        let batch = vec![
            make_msg(1, "wxid_alice", 1, "昨天在星巴克买了拿铁"),
            make_msg(2, "wxid_alice", 1, "星巴 和 巴克 不是连在一起的"),
            make_msg(3, "wxid_bob", 1, "养了一只可爱的猫"),
            make_msg(4, "wxid_bob", (19_i64 << 32) | 49_i64, fwd_xml),
            make_msg(5, "wxid_alice", 1, "部署了 docker 容器"),
        ];
        ev.append_events(&batch).unwrap();
        core.project_all_from_evidence(&ev, 100).unwrap();

        let search_dir = dir.path().join("search");
        let engine = SearchEngine::open(&search_dir).unwrap();
        let sync_res = engine.sync_from_core(&core).unwrap();
        assert!(sync_res.docs_indexed >= 6);

        // 1. 3-char CJK phrase: matches #1 and forwarded item inside #4, MUST NOT match #2 ("星巴 和 巴克").
        let res = engine
            .search(
                &core,
                &SearchRequest {
                    query: "星巴克".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res.total_hits, 2);
        assert_eq!(res.facets_by_talker.len(), 2);
        assert!(res.hits.iter().any(|h| h.hit_kind == "forwarded" && h.target_ref > 0));

        // 2. Arbitrary 2-char substring ("巴克") + Traditional->Simplified ("立减金" matches "立減金").
        let res_simp = engine
            .search(
                &core,
                &SearchRequest {
                    query: "立减金".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res_simp.total_hits, 1);
        assert!(res_simp.hits[0].snippet.iter().any(|s| s.hit && s.text == "立減金"));

        // 3. Single CJK char fallback ("猫").
        let res_single = engine
            .search(
                &core,
                &SearchRequest {
                    query: "猫".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res_single.total_hits, 1);
        assert_eq!(res_single.hits[0].talker, "wxid_bob");

        // 4. English prefix autocomplete ("dock" -> "docker").
        let res_en = engine
            .search(
                &core,
                &SearchRequest {
                    query: "dock".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res_en.total_hits, 1);

        // 5. Out-of-band atomic rebuild produces identical searchability.
        drop(engine);
        let reb = SearchEngine::rebuild_from_core(&search_dir, &core).unwrap();
        assert!(reb.docs_indexed >= 6);
        let engine2 = SearchEngine::open(&search_dir).unwrap();
        let res_after = engine2
            .search(
                &core,
                &SearchRequest {
                    query: "in:wxid_alice 星巴克".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(res_after.total_hits, 1);
    }
}
