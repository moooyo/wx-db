//! OpenAI-compatible HTTP Embedding client, query-vector LRU cache, lock-free incremental
//! semantic indexer (`wx-db embed`), and Reciprocal Rank Fusion (RRF) helpers.
//!
//! No AI model or GPU runtime is compiled into `wx-db`; inference delegates to the local
//! `wx-db-enrich` Vulkan sidecar (`POST /v1/embeddings`) or any OpenAI-compatible endpoint.

use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    db::ArchiveDb,
    vector::{
        chunker::EmbedScope, collect_pending_chunks, ChunkMeta, PendingPlan, VectorWriter,
        DEFAULT_EMBED_DIMS, DEFAULT_EMBED_MODEL,
    },
};

const DEFAULT_QWEN3_QUERY_PREFIX: &str =
    "Instruct: Given a personal archive search query, retrieve relevant messages, articles, or moments\nQuery: ";
const QUERY_EMBED_TIMEOUT: Duration = Duration::from_secs(5);
const BATCH_EMBED_TIMEOUT: Duration = Duration::from_secs(120);
const QUERY_CACHE_CAP: usize = 128;
const RRF_K: f32 = 60.0;

/// Typed error returned when the configured embedding HTTP endpoint is unreachable
/// (HTTP 502/503/504 gateway/service unavailability responses).
#[derive(Debug, Clone)]
pub struct EmbedUnreachableError(pub String);

impl std::fmt::Display for EmbedUnreachableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for EmbedUnreachableError {}

/// Runtime configuration for semantic query & background embedding.
#[derive(Debug, Clone)]
pub struct EmbedConfig {
    pub endpoint: String,
    pub api_key: Option<String>,
    pub model: String,
    pub dims: usize,
    pub query_prefix: Option<String>,
}

impl EmbedConfig {
    /// Normalizes a base URL (`http://host:8788`) or full URL (`http://host:8788/v1/embeddings`)
    /// into a concrete embeddings POST URL.
    pub fn normalize_endpoint(raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches('/');
        if trimmed.ends_with("/v1/embeddings") || trimmed.ends_with("/embed") {
            trimmed.to_string()
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/embeddings")
        } else {
            format!("{trimmed}/v1/embeddings")
        }
    }

    pub fn default_query_prefix(model: &str) -> Option<String> {
        if model.to_ascii_lowercase().contains("qwen3") {
            Some(DEFAULT_QWEN3_QUERY_PREFIX.to_string())
        } else {
            None
        }
    }

    /// Loads embedding config from environment variables (`WX_DB_EMBED_ENDPOINT` required to enable).
    pub fn from_env() -> Option<Self> {
        let raw_ep = std::env::var("WX_DB_EMBED_ENDPOINT").ok()?;
        let trimmed = raw_ep.trim();
        if trimmed.is_empty() {
            return None;
        }
        let api_key = std::env::var("WX_DB_EMBED_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let model = std::env::var("WX_DB_EMBED_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_EMBED_MODEL.to_string());
        let dims = std::env::var("WX_DB_EMBED_DIMS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&d| (64..=4096).contains(&d) && d.is_multiple_of(64))
            .unwrap_or(DEFAULT_EMBED_DIMS);
        let query_prefix = match std::env::var("WX_DB_EMBED_QUERY_PREFIX") {
            Ok(v) if v.is_empty() => None,
            Ok(v) => Some(v),
            Err(_) => Self::default_query_prefix(&model),
        };
        Some(Self {
            endpoint: Self::normalize_endpoint(trimmed),
            api_key,
            model,
            dims,
            query_prefix,
        })
    }
}

/// Thread-safe bounded LRU cache for query embeddings (eliminates repeat GPU roundtrips across
/// search scope switches, facet clicks, and pagination).
pub struct QueryVectorCache {
    inner: Mutex<QueryCacheInner>,
}

struct QueryCacheInner {
    map: HashMap<String, Arc<Vec<f32>>>,
    order: VecDeque<String>,
}

impl Default for QueryVectorCache {
    fn default() -> Self {
        Self {
            inner: Mutex::new(QueryCacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }
}

impl QueryVectorCache {
    pub fn get(&self, key: &str) -> Option<Arc<Vec<f32>>> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let val = g.map.get(key)?.clone();
        if let Some(pos) = g.order.iter().position(|k| k == key) {
            g.order.remove(pos);
            g.order.push_back(key.to_string());
        }
        Some(val)
    }

    pub fn put(&self, key: String, val: Arc<Vec<f32>>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.map.contains_key(&key) {
            if let Some(pos) = g.order.iter().position(|k| k == &key) {
                g.order.remove(pos);
            }
        } else if g.order.len() >= QUERY_CACHE_CAP {
            if let Some(oldest) = g.order.pop_front() {
                g.map.remove(&oldest);
            }
        }
        g.order.push_back(key.clone());
        g.map.insert(key, val);
    }
}

#[derive(Serialize)]
struct OpenAiEmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedItem>,
}

#[derive(Deserialize)]
struct OpenAiEmbedItem {
    #[serde(default)]
    index: usize,
    embedding: Vec<f32>,
}

/// Reusable async HTTP client speaking standard OpenAI `POST /v1/embeddings`.
#[derive(Clone)]
pub struct EmbedClient {
    config: EmbedConfig,
    http: reqwest::Client,
    query_cache: Arc<QueryVectorCache>,
}

impl EmbedClient {
    pub fn new(config: EmbedConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(3))
            .build()
            .context("build embedding HTTP client")?;
        Ok(Self {
            config,
            http,
            query_cache: Arc::new(QueryVectorCache::default()),
        })
    }

    pub fn config(&self) -> &EmbedConfig {
        &self.config
    }

    /// Encodes a single search query (with instruction prefix if configured) and caches the result.
    pub async fn embed_query(&self, raw_query: &str) -> Result<Arc<Vec<f32>>> {
        let trimmed = raw_query.trim();
        let cache_key = format!("{}|{}|{trimmed}", self.config.model, self.config.dims);
        if let Some(hit) = self.query_cache.get(&cache_key) {
            return Ok(hit);
        }
        let input = match &self.config.query_prefix {
            Some(prefix) => format!("{prefix}{trimmed}"),
            None => trimmed.to_string(),
        };
        let mut vecs = self
            .embed_batch_once(&[input], QUERY_EMBED_TIMEOUT)
            .await?;
        let vec = Arc::new(
            vecs.pop()
                .ok_or_else(|| anyhow::anyhow!("embedding endpoint returned empty data"))?,
        );
        self.query_cache.put(cache_key, Arc::clone(&vec));
        Ok(vec)
    }

    /// Encodes a batch of document texts with brief transient retry (for background indexing).
    pub async fn embed_documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut last_err = None;
        for attempt in 0..3 {
            match self.embed_batch_once(texts, BATCH_EMBED_TIMEOUT).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(500 * (1 << attempt))).await;
                    }
                }
            }
        }
        Err(last_err.unwrap())
    }

    async fn embed_batch_once(
        &self,
        texts: &[String],
        timeout: Duration,
    ) -> Result<Vec<Vec<f32>>> {
        let mut req = self
            .http
            .post(&self.config.endpoint)
            .timeout(timeout)
            .json(&OpenAiEmbedRequest {
                model: &self.config.model,
                input: texts,
            });
        if let Some(ref key) = self.config.api_key {
            req = req.bearer_auth(key);
        }
        let resp = req
            .send()
            .await
            .with_context(|| format!("POST {}", self.config.endpoint))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let msg = format!(
                "embedding endpoint {} returned HTTP {}: {}",
                self.config.endpoint,
                status.as_u16(),
                body.chars().take(240).collect::<String>()
            );
            if matches!(status.as_u16(), 502 | 503 | 504) {
                return Err(anyhow::Error::new(EmbedUnreachableError(msg)));
            }
            bail!("{msg}");
        }
        let mut parsed: OpenAiEmbedResponse = resp
            .json()
            .await
            .context("decode OpenAI embeddings JSON response")?;
        ensure!(
            parsed.data.len() == texts.len(),
            "embedding endpoint returned {} vectors for {} inputs",
            parsed.data.len(),
            texts.len()
        );
        parsed.data.sort_by_key(|item| item.index);
        Ok(parsed.data.into_iter().map(|item| item.embedding).collect())
    }
}

/// Options for incremental/full semantic embedding runs (`wx-db embed` or background maintenance).
#[derive(Debug, Clone)]
pub struct EmbedRunOptions {
    pub config: EmbedConfig,
    pub scope: EmbedScope,
    /// Maximum chunks to embed in this run (`0` = unlimited until caught up).
    pub limit: usize,
    /// Number of texts sent per `/v1/embeddings` HTTP call.
    pub batch_size: usize,
    /// Number of chunks accumulated before one `O_APPEND` flush + `manifest.json` checkpoint.
    pub flush_size: usize,
    /// Reset `views/vector/` and rebuild from scratch (required when switching model or dims).
    pub rebuild: bool,
}

impl EmbedRunOptions {
    pub fn new(config: EmbedConfig) -> Self {
        Self {
            config,
            scope: EmbedScope::All,
            limit: 0,
            batch_size: 32,
            flush_size: 1024,
            rebuild: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EmbedReport {
    pub model: String,
    pub dims: usize,
    pub embedded_chunks: usize,
    pub total_chunks: u64,
    pub batches_flushed: usize,
    pub has_more: bool,
}

/// Runs lock-free (wrt `write.lock`) incremental semantic embedding into `views/vector/`.
pub async fn run_embed_incremental(root: &Path, opts: &EmbedRunOptions) -> Result<EmbedReport> {
    run_embed_incremental_with_progress(root, opts, |_, _| {}).await
}

/// Runs lock-free incremental semantic embedding while reporting `(done, total)` chunk progress
/// whenever `opts.limit > 0`. When `opts.limit == 0` (unlimited), progress is left indeterminate.
pub async fn run_embed_incremental_with_progress<P: FnMut(u64, u64)>(
    root: &Path,
    opts: &EmbedRunOptions,
    mut on_progress: P,
) -> Result<EmbedReport> {
    let client = EmbedClient::new(opts.config.clone())?;
    let db = ArchiveDb::open_readonly(root)?;
    let archive_uid = db.meta().archive_uid.clone();
    let paths = db.paths().clone();

    let mut writer = VectorWriter::open_or_create(
        &paths,
        &archive_uid,
        &opts.config.model,
        opts.config.dims,
        opts.rebuild,
    )?;

    let batch_size = opts.batch_size.clamp(1, 256);
    let flush_size = opts.flush_size.clamp(16, 2048);
    let mut embedded_chunks = 0usize;
    let mut batches_flushed = 0usize;
    let has_more;

    loop {
        let remaining = if opts.limit == 0 {
            flush_size
        } else {
            let rem = opts.limit.saturating_sub(embedded_chunks);
            if rem == 0 {
                has_more = true;
                break;
            }
            rem.min(flush_size)
        };

        let pending = collect_pending_chunks(
            &db,
            writer.manifest(),
            PendingPlan {
                scope: opts.scope,
                max_chunks: remaining,
                ..PendingPlan::default()
            },
        )?;

        if pending.chunks.is_empty() {
            if pending.has_cursor_progress() {
                pending.apply_cursors(writer.manifest_mut());
                writer.commit_cursors()?;
                if pending.has_more {
                    continue;
                }
            }
            has_more = pending.has_more;
            break;
        }

        if opts.limit > 0 && batches_flushed == 0 {
            on_progress(0, opts.limit as u64);
        }

        let mut pairs: Vec<(ChunkMeta, Vec<f32>)> = Vec::with_capacity(pending.chunks.len());
        for slice in pending.chunks.chunks(batch_size) {
            let texts: Vec<String> = slice.iter().map(|c| c.text.clone()).collect();
            let vecs = client.embed_documents(&texts).await?;
            for (chunk, vec) in slice.iter().zip(vecs) {
                pairs.push((chunk.meta, vec));
            }
        }

        pending.apply_cursors(writer.manifest_mut());
        let written = writer.append_batch_and_commit(&pairs)?;
        embedded_chunks += written;
        batches_flushed += 1;
        if opts.limit > 0 {
            on_progress(embedded_chunks as u64, opts.limit as u64);
        }

        if !pending.has_more {
            has_more = false;
            break;
        }
    }

    Ok(EmbedReport {
        model: opts.config.model.clone(),
        dims: opts.config.dims,
        embedded_chunks,
        total_chunks: writer.manifest().chunk_count,
        batches_flushed,
        has_more,
    })
}

/// One fused result entry produced by Reciprocal Rank Fusion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FusedHit {
    pub id: i64,
    /// True when this hit was recalled solely by vector similarity (no lexical hit).
    pub semantic_only: bool,
    pub score: f32,
}

/// Fuses ordered lexical hit IDs and semantic hit IDs using Reciprocal Rank Fusion (RRF).
///
/// Deduplicates duplicate IDs across both lists (e.g., multiple chunks of the same article or
/// overlapping chat hits), keeping each ID's highest rank in each modality.
pub fn rrf_fuse(lexical_ids: &[i64], vector_ids: &[i64], w_lex: f32, w_vec: f32) -> Vec<FusedHit> {
    let mut scores: HashMap<i64, (f32, bool)> =
        HashMap::with_capacity(lexical_ids.len() + vector_ids.len());

    let mut lex_rank = 0usize;
    for &id in lexical_ids {
        if let std::collections::hash_map::Entry::Vacant(e) = scores.entry(id) {
            lex_rank += 1;
            e.insert((w_lex / (RRF_K + lex_rank as f32), false));
        }
    }

    let mut seen_vec = std::collections::HashSet::with_capacity(vector_ids.len());
    let mut vec_rank = 0usize;
    for &id in vector_ids {
        if !seen_vec.insert(id) {
            continue;
        }
        vec_rank += 1;
        let contrib = w_vec / (RRF_K + vec_rank as f32);
        scores
            .entry(id)
            .and_modify(|(s, _)| *s += contrib)
            .or_insert((contrib, true));
    }

    let mut out: Vec<FusedHit> = scores
        .into_iter()
        .map(|(id, (score, semantic_only))| FusedHit {
            id,
            semantic_only,
            score,
        })
        .collect();
    out.sort_unstable_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.semantic_only.cmp(&b.semantic_only))
            .then_with(|| b.id.cmp(&a.id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_normalization_handles_base_v1_and_full_paths() {
        assert_eq!(
            EmbedConfig::normalize_endpoint("http://127.0.0.1:8788"),
            "http://127.0.0.1:8788/v1/embeddings"
        );
        assert_eq!(
            EmbedConfig::normalize_endpoint("http://127.0.0.1:8788/v1/"),
            "http://127.0.0.1:8788/v1/embeddings"
        );
        assert_eq!(
            EmbedConfig::normalize_endpoint("http://127.0.0.1:8788/v1/embeddings"),
            "http://127.0.0.1:8788/v1/embeddings"
        );
    }

    #[test]
    fn rrf_fusion_boosts_overlap_keeps_exact_lead_and_tags_semantic_only() {
        let lex = [10, 20, 30];
        let vec = [20, 99, 10, 99]; // duplicate 99 should be deduped
        let fused = rrf_fuse(&lex, &vec, 1.25, 1.0);
        // 10 (lex#1 + vec#3) and 20 (lex#2 + vec#1) both hit both modalities and take top 2.
        assert!(matches!(fused[0].id, 10 | 20));
        assert!(matches!(fused[1].id, 10 | 20));
        assert!(!fused[0].semantic_only && !fused[1].semantic_only);
        // 99 is semantic-only and deduplicated.
        let hit99 = fused.iter().find(|h| h.id == 99).expect("hit 99");
        assert!(hit99.semantic_only);
        assert_eq!(fused.iter().filter(|h| h.id == 99).count(), 1);
    }
}
