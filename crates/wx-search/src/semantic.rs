use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use wx_store::StoredMessage;

use crate::engine::SearchHit;
use crate::error::SearchError;
use crate::highlight::HighlightSpan;
use crate::normalize::{is_cjk, normalize_string};

/// Default silence boundary (15 minutes) for splitting conversation chunks.
pub const DEFAULT_MAX_GAP_SECS: i64 = 900;

/// Default maximum character length per conversation chunk.
pub const DEFAULT_MAX_CHARS: usize = 600;

/// Default embedding dimension for the built-in offline character n-gram embedder.
pub const DEFAULT_LOCAL_EMBED_DIM: usize = 256;

/// Model version identifier for `LocalCharNgramEmbedder`.
pub const LOCAL_EMBED_MODEL_VERSION: &str = "local-char-ngram-v1";

/// Default Reciprocal Rank Fusion constant `k`.
pub const DEFAULT_RRF_K: f32 = 60.0;

/// Binary file format magic header for persisted `QuantizedVectorIndex` files.
pub const VECTOR_INDEX_MAGIC: &[u8; 8] = b"WXVEC001";

const MAX_STRING_FIELD_BYTES: usize = 16 * 1024 * 1024;
const MAX_VECTOR_DIM: usize = 65_536;

/// Minimal message projection required for conversation chunking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkMessageInput {
    pub id: i64,
    pub talker: String,
    pub sender: String,
    pub create_time: i64,
    pub display_text: String,
    pub reply_to_message_id: Option<i64>,
    pub is_hidden: bool,
}

impl From<&StoredMessage> for ChunkMessageInput {
    fn from(msg: &StoredMessage) -> Self {
        Self {
            id: msg.id,
            talker: msg.talker.clone(),
            sender: msg.sender.clone(),
            create_time: msg.create_time,
            display_text: msg.display_text.clone(),
            reply_to_message_id: msg.reply_to_message_id,
            is_hidden: msg.is_hidden_privacy,
        }
    }
}

/// Contiguous discussion window grouped per `talker` for semantic indexing and retrieval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationChunk {
    pub chunk_id: u64,
    pub talker: String,
    pub start_msg_id: i64,
    pub end_msg_id: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub is_hidden: bool,
    pub chunk_text: String,
}

/// Configurable conversation chunker grouping consecutive chat turns into semantic windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationChunker {
    pub max_gap_secs: i64,
    pub max_chars: usize,
}

impl Default for ConversationChunker {
    fn default() -> Self {
        Self {
            max_gap_secs: DEFAULT_MAX_GAP_SECS,
            max_chars: DEFAULT_MAX_CHARS,
        }
    }
}

impl ConversationChunker {
    pub fn new(max_gap_secs: i64, max_chars: usize) -> Self {
        Self {
            max_gap_secs: max_gap_secs.max(0),
            max_chars: if max_chars == 0 {
                DEFAULT_MAX_CHARS
            } else {
                max_chars
            },
        }
    }

    pub fn chunk(&self, messages: &[ChunkMessageInput]) -> Vec<ConversationChunk> {
        chunk_messages(messages, self.max_gap_secs, self.max_chars)
    }

    pub fn chunk_messages(
        messages: &[ChunkMessageInput],
        max_gap_secs: i64,
        max_chars: usize,
    ) -> Vec<ConversationChunk> {
        chunk_messages(messages, max_gap_secs, max_chars)
    }
}

struct ActiveChunk {
    talker: String,
    start_msg_id: i64,
    end_msg_id: i64,
    start_time: i64,
    end_time: i64,
    is_hidden: bool,
    chunk_text: String,
    char_len: usize,
}

impl ActiveChunk {
    fn from_first(msg: &ChunkMessageInput, formatted_line: String, line_chars: usize) -> Self {
        Self {
            talker: msg.talker.clone(),
            start_msg_id: msg.id,
            end_msg_id: msg.id,
            start_time: msg.create_time,
            end_time: msg.create_time,
            is_hidden: msg.is_hidden,
            chunk_text: formatted_line,
            char_len: line_chars,
        }
    }

    fn append(&mut self, msg: &ChunkMessageInput, formatted_line: &str, line_chars: usize) {
        self.start_msg_id = self.start_msg_id.min(msg.id);
        self.end_msg_id = self.end_msg_id.max(msg.id);
        self.start_time = self.start_time.min(msg.create_time);
        self.end_time = self.end_time.max(msg.create_time);
        self.chunk_text.push('\n');
        self.chunk_text.push_str(formatted_line);
        self.char_len += 1 + line_chars;
    }

    fn finish(self) -> ConversationChunk {
        let chunk_id = compute_chunk_id(&self.talker, self.start_msg_id, self.end_msg_id);
        ConversationChunk {
            chunk_id,
            talker: self.talker,
            start_msg_id: self.start_msg_id,
            end_msg_id: self.end_msg_id,
            start_time: self.start_time,
            end_time: self.end_time,
            is_hidden: self.is_hidden,
            chunk_text: self.chunk_text,
        }
    }
}

/// Group consecutive messages per `talker` into semantic conversation chunks.
///
/// - Splits when silence exceeds `max_gap_secs` (default 900s / 15 minutes) or adding the next
///   line would exceed `max_chars` (default 600 chars) or privacy visibility changes.
/// - Keeps a reply attached to the active chunk if `reply_to_message_id` falls inside the active
///   chunk's `[start_msg_id..=end_msg_id]`, even when the timestamp is past `max_gap_secs`.
/// - Formats each turn as `sender: text`.
pub fn chunk_messages(
    messages: &[ChunkMessageInput],
    max_gap_secs: i64,
    max_chars: usize,
) -> Vec<ConversationChunk> {
    if messages.is_empty() {
        return Vec::new();
    }

    let gap_limit = max_gap_secs.max(0);
    let char_limit = if max_chars == 0 {
        DEFAULT_MAX_CHARS
    } else {
        max_chars
    };

    // Group references per talker so interleaved conversations never fragment each other.
    let mut by_talker: HashMap<&str, Vec<&ChunkMessageInput>> = HashMap::new();
    for msg in messages {
        if msg.display_text.trim().is_empty() {
            continue;
        }
        by_talker.entry(msg.talker.as_str()).or_default().push(msg);
    }

    let mut talkers: Vec<&str> = by_talker.keys().copied().collect();
    talkers.sort_unstable();

    let mut chunks = Vec::new();

    for talker in talkers {
        let mut group = by_talker.remove(talker).unwrap_or_default();
        group.sort_by_key(|m| (m.create_time, m.id));

        let mut active: Option<ActiveChunk> = None;

        for msg in group {
            let trimmed = msg.display_text.trim();
            let sender = msg.sender.trim();
            let formatted = if sender.is_empty() {
                trimmed.to_string()
            } else {
                format!("{sender}: {trimmed}")
            };
            let line_chars = formatted.chars().count();

            match active.as_mut() {
                None => {
                    active = Some(ActiveChunk::from_first(msg, formatted, line_chars));
                }
                Some(cur) => {
                    let gap = msg.create_time.saturating_sub(cur.end_time);
                    let reply_in_active = msg
                        .reply_to_message_id
                        .is_some_and(|rid| rid >= cur.start_msg_id && rid <= cur.end_msg_id);
                    let within_time = gap <= gap_limit || reply_in_active;
                    let within_chars = cur.char_len + 1 + line_chars <= char_limit;
                    let same_visibility = cur.is_hidden == msg.is_hidden;

                    if within_time && within_chars && same_visibility {
                        cur.append(msg, &formatted, line_chars);
                    } else {
                        if let Some(done) = active.take() {
                            chunks.push(done.finish());
                        }
                        active = Some(ActiveChunk::from_first(msg, formatted, line_chars));
                    }
                }
            }
        }

        if let Some(done) = active.take() {
            chunks.push(done.finish());
        }
    }

    chunks.sort_by(|a, b| {
        a.start_time
            .cmp(&b.start_time)
            .then_with(|| a.start_msg_id.cmp(&b.start_msg_id))
            .then_with(|| a.talker.cmp(&b.talker))
    });
    chunks
}

fn compute_chunk_id(talker: &str, start_msg_id: i64, end_msg_id: i64) -> u64 {
    let mut h = FNV1A_64_OFFSET_BASIS;
    h = fnv1a_64_update(h, talker.as_bytes());
    h = fnv1a_64_update(h, &[0xff]);
    h = fnv1a_64_update(h, &start_msg_id.to_le_bytes());
    h = fnv1a_64_update(h, &end_msg_id.to_le_bytes());
    if h == 0 {
        1
    } else {
        h
    }
}

/// Pluggable text-to-vector embedding interface for offline or local-service semantic search.
pub trait EmbeddingProvider {
    fn model_version(&self) -> &str;
    fn dim(&self) -> usize;
    fn embed(&self, text: &str) -> Vec<f32>;
}

/// Built-in deterministic offline embedder using normalized CJK unigrams/bigrams/trigrams
/// and Latin word n-grams projected via signed FNV-1a feature hashing and L2-normalized.
#[derive(Debug, Clone)]
pub struct LocalCharNgramEmbedder {
    dim: usize,
}

impl Default for LocalCharNgramEmbedder {
    fn default() -> Self {
        Self {
            dim: DEFAULT_LOCAL_EMBED_DIM,
        }
    }
}

impl LocalCharNgramEmbedder {
    pub fn new(dim: usize) -> Self {
        Self {
            dim: dim.clamp(1, MAX_VECTOR_DIM),
        }
    }
}

impl EmbeddingProvider for LocalCharNgramEmbedder {
    fn model_version(&self) -> &str {
        LOCAL_EMBED_MODEL_VERSION
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let mut vec = vec![0.0_f32; self.dim];
        let norm = normalize_string(text);
        if norm.is_empty() {
            return vec;
        }

        let chars: Vec<char> = norm.chars().collect();
        let mut i = 0usize;
        let mut feat_buf = Vec::with_capacity(32);

        while i < chars.len() {
            if is_cjk(chars[i]) {
                let run_start = i;
                while i < chars.len() && is_cjk(chars[i]) {
                    i += 1;
                }
                let run = &chars[run_start..i];

                // CJK unigrams
                for &c in run {
                    feat_buf.clear();
                    feat_buf.extend_from_slice(b"u:");
                    push_char_utf8(&mut feat_buf, c);
                    hash_accumulate(&mut vec, &feat_buf, 1.0);
                }

                // CJK bigrams
                for win in run.windows(2) {
                    feat_buf.clear();
                    feat_buf.extend_from_slice(b"b:");
                    push_char_utf8(&mut feat_buf, win[0]);
                    push_char_utf8(&mut feat_buf, win[1]);
                    hash_accumulate(&mut vec, &feat_buf, 1.5);
                }

                // CJK trigrams
                for win in run.windows(3) {
                    feat_buf.clear();
                    feat_buf.extend_from_slice(b"t:");
                    push_char_utf8(&mut feat_buf, win[0]);
                    push_char_utf8(&mut feat_buf, win[1]);
                    push_char_utf8(&mut feat_buf, win[2]);
                    hash_accumulate(&mut vec, &feat_buf, 1.25);
                }
            } else if chars[i].is_alphanumeric() {
                let run_start = i;
                while i < chars.len() && chars[i].is_alphanumeric() && !is_cjk(chars[i]) {
                    i += 1;
                }
                let run = &chars[run_start..i];

                // Full Latin/alphanumeric word
                feat_buf.clear();
                feat_buf.extend_from_slice(b"w:");
                for &c in run {
                    push_char_utf8(&mut feat_buf, c);
                }
                hash_accumulate(&mut vec, &feat_buf, 1.5);

                // Subword 3-grams for partial prefix/inflection overlap
                if run.len() >= 4 {
                    for win in run.windows(3) {
                        feat_buf.clear();
                        feat_buf.extend_from_slice(b"l:");
                        push_char_utf8(&mut feat_buf, win[0]);
                        push_char_utf8(&mut feat_buf, win[1]);
                        push_char_utf8(&mut feat_buf, win[2]);
                        hash_accumulate(&mut vec, &feat_buf, 0.5);
                    }
                }
            } else {
                i += 1;
            }
        }

        l2_normalize_in_place(&mut vec);
        vec
    }
}

/// Configuration for plugging in a local HTTP embedding service such as Ollama, llama.cpp,
/// or MLX serving `bge-small-zh-v1.5` or `bge-m3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalEmbeddingConfig {
    pub endpoint_url: String,
    pub model_name: String,
    pub dim: usize,
}

impl ExternalEmbeddingConfig {
    pub fn new(
        endpoint_url: impl Into<String>,
        model_name: impl Into<String>,
        dim: usize,
    ) -> Self {
        Self {
            endpoint_url: endpoint_url.into(),
            model_name: model_name.into(),
            dim,
        }
    }

    pub fn ollama_bge_small_zh() -> Self {
        Self {
            endpoint_url: "http://127.0.0.1:11434/api/embeddings".to_string(),
            model_name: "bge-small-zh-v1.5".to_string(),
            dim: 512,
        }
    }

    pub fn ollama_bge_m3() -> Self {
        Self {
            endpoint_url: "http://127.0.0.1:11434/api/embeddings".to_string(),
            model_name: "bge-m3".to_string(),
            dim: 1024,
        }
    }

    pub fn model_version(&self) -> String {
        format!("external:{}:{}", self.model_name, self.dim)
    }
}

/// Single scalar-quantized int8 vector entry paired with its conversation chunk metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuantizedEntry {
    pub chunk: ConversationChunk,
    pub quantized: Vec<i8>,
    pub scale: f32,
}

/// Result returned by `QuantizedVectorIndex::search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticHit {
    pub chunk: ConversationChunk,
    pub score: f32,
}

/// Compact symmetric scalar-quantized int8 vector index with binary persistence (`WXVEC001`).
#[derive(Debug, Clone)]
pub struct QuantizedVectorIndex {
    model_version: String,
    dim: usize,
    entries: Vec<QuantizedEntry>,
}

impl QuantizedVectorIndex {
    pub fn new(model_version: impl Into<String>, dim: usize) -> Self {
        Self {
            model_version: model_version.into(),
            dim,
            entries: Vec::new(),
        }
    }

    /// Embed and index all `chunks` using `provider`.
    pub fn build_from_chunks<P: EmbeddingProvider + ?Sized>(
        chunks: Vec<ConversationChunk>,
        provider: &P,
    ) -> Self {
        let mut index = Self::new(provider.model_version(), provider.dim());
        index.entries.reserve(chunks.len());
        for chunk in chunks {
            let vec = provider.embed(&chunk.chunk_text);
            let _ = index.add(chunk, &vec);
        }
        index
    }

    pub fn model_version(&self) -> &str {
        &self.model_version
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[QuantizedEntry] {
        &self.entries
    }

    /// Quantize and insert (or replace by `chunk_id`) a vector for `chunk`.
    pub fn add(&mut self, chunk: ConversationChunk, vector: &[f32]) -> Result<(), SearchError> {
        if vector.len() != self.dim {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "vector dimension mismatch: expected {}, got {}",
                    self.dim,
                    vector.len()
                ),
            )
            .into());
        }

        let mut normalized = vector.to_vec();
        l2_normalize_in_place(&mut normalized);
        let (quantized, scale) = Self::quantize_vector(&normalized);

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.chunk.chunk_id == chunk.chunk_id)
        {
            existing.chunk = chunk;
            existing.quantized = quantized;
            existing.scale = scale;
        } else {
            self.entries.push(QuantizedEntry {
                chunk,
                quantized,
                scale,
            });
        }
        Ok(())
    }

    /// Symmetrically quantize a float vector into `[-127, 127]` int8 values plus a per-vector
    /// scale factor such that `vector[i] ~= (quantized[i] as f32) * scale`.
    pub fn quantize_vector(vector: &[f32]) -> (Vec<i8>, f32) {
        let max_abs = vector
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .map(f32::abs)
            .fold(0.0_f32, f32::max);

        if max_abs <= 1e-12 {
            return (vec![0_i8; vector.len()], 0.0);
        }

        let scale = max_abs / 127.0;
        let inv_scale = 127.0 / max_abs;
        let quantized = vector
            .iter()
            .map(|&v| {
                if !v.is_finite() {
                    0_i8
                } else {
                    (v * inv_scale).round().clamp(-127.0, 127.0) as i8
                }
            })
            .collect();
        (quantized, scale)
    }

    /// Reconstruct approximate float values from a quantized int8 vector and its scale.
    pub fn dequantize_vector(quantized: &[i8], scale: f32) -> Vec<f32> {
        quantized.iter().map(|&q| (q as f32) * scale).collect()
    }

    /// Search for the `top_k` most similar chunks using fast int8 dot-product cosine similarity.
    pub fn search(
        &self,
        query_vec: &[f32],
        talker_filter: Option<&str>,
        include_hidden: bool,
        top_k: usize,
    ) -> Vec<SemanticHit> {
        if top_k == 0 || self.entries.is_empty() || query_vec.len() != self.dim {
            return Vec::new();
        }

        let mut norm_q = query_vec.to_vec();
        if !l2_normalize_in_place(&mut norm_q) {
            return Vec::new();
        }
        let (q_i8, q_scale) = Self::quantize_vector(&norm_q);
        if q_scale == 0.0 {
            return Vec::new();
        }

        let mut scored: Vec<SemanticHit> = Vec::new();
        for entry in &self.entries {
            if !include_hidden && entry.chunk.is_hidden {
                continue;
            }
            if let Some(tf) = talker_filter {
                if entry.chunk.talker != tf {
                    continue;
                }
            }
            if entry.scale == 0.0 || entry.quantized.len() != self.dim {
                continue;
            }

            let dot_raw: i32 = q_i8
                .iter()
                .zip(entry.quantized.iter())
                .map(|(&a, &b)| (a as i32) * (b as i32))
                .sum();
            let score = (dot_raw as f32) * q_scale * entry.scale;
            if score.is_finite() {
                scored.push(SemanticHit {
                    chunk: entry.chunk.clone(),
                    score,
                });
            }
        }

        scored.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.chunk.end_time.cmp(&a.chunk.end_time))
                .then_with(|| a.chunk.chunk_id.cmp(&b.chunk.chunk_id))
        });
        scored.truncate(top_k);
        scored
    }

    /// Persist the vector index atomically in compact binary format with magic header `WXVEC001`.
    pub fn save_to_file(&self, path: &Path) -> Result<(), SearchError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let tmp_name = format!(
            ".{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("vectors")
        );
        let tmp_path = path.with_file_name(tmp_name);

        {
            let file = File::create(&tmp_path)?;
            let mut w = BufWriter::new(file);

            w.write_all(VECTOR_INDEX_MAGIC)?;
            write_u32(&mut w, self.dim as u32)?;
            write_str(&mut w, &self.model_version)?;
            write_u64(&mut w, self.entries.len() as u64)?;

            for entry in &self.entries {
                w.write_all(&entry.scale.to_le_bytes())?;
                for &q in &entry.quantized {
                    w.write_all(&[q as u8])?;
                }
                write_u64(&mut w, entry.chunk.chunk_id)?;
                write_i64(&mut w, entry.chunk.start_msg_id)?;
                write_i64(&mut w, entry.chunk.end_msg_id)?;
                write_i64(&mut w, entry.chunk.start_time)?;
                write_i64(&mut w, entry.chunk.end_time)?;
                w.write_all(&[u8::from(entry.chunk.is_hidden)])?;
                write_str(&mut w, &entry.chunk.talker)?;
                write_str(&mut w, &entry.chunk.chunk_text)?;
            }

            w.flush()?;
        }

        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Load a binary `WXVEC001` vector index from disk.
    pub fn load_from_file(path: &Path) -> Result<Self, SearchError> {
        let file = File::open(path)?;
        let mut r = BufReader::new(file);

        let mut magic = [0u8; 8];
        r.read_exact(&mut magic)?;
        if &magic != VECTOR_INDEX_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid vector index magic header (expected WXVEC001)",
            )
            .into());
        }

        let dim = read_u32(&mut r)? as usize;
        if dim == 0 || dim > MAX_VECTOR_DIM {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid vector dimension {dim}"),
            )
            .into());
        }

        let model_version = read_str(&mut r)?;
        let count = read_u64(&mut r)? as usize;

        let mut entries = Vec::with_capacity(count.min(1024));
        let mut raw_vec = vec![0u8; dim];

        for _ in 0..count {
            let mut scale_bytes = [0u8; 4];
            r.read_exact(&mut scale_bytes)?;
            let scale = f32::from_le_bytes(scale_bytes);
            if !scale.is_finite() || scale < 0.0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid quantization scale in vector index",
                )
                .into());
            }

            r.read_exact(&mut raw_vec)?;
            let quantized: Vec<i8> = raw_vec.iter().map(|&b| b as i8).collect();

            let chunk_id = read_u64(&mut r)?;
            let start_msg_id = read_i64(&mut r)?;
            let end_msg_id = read_i64(&mut r)?;
            let start_time = read_i64(&mut r)?;
            let end_time = read_i64(&mut r)?;

            let mut hidden_byte = [0u8; 1];
            r.read_exact(&mut hidden_byte)?;
            let is_hidden = match hidden_byte[0] {
                0 => false,
                1 => true,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid is_hidden flag byte {other}"),
                    )
                    .into());
                }
            };

            let talker = read_str(&mut r)?;
            let chunk_text = read_str(&mut r)?;

            entries.push(QuantizedEntry {
                chunk: ConversationChunk {
                    chunk_id,
                    talker,
                    start_msg_id,
                    end_msg_id,
                    start_time,
                    end_time,
                    is_hidden,
                    chunk_text,
                },
                quantized,
                scale,
            });
        }

        Ok(Self {
            model_version,
            dim,
            entries,
        })
    }
}

/// Fuse lexical and semantic search results using Reciprocal Rank Fusion (RRF):
/// `w_lex / (k + rank_lex) + w_sem / (k + rank_sem)`.
///
/// - When a lexical hit's `message_id` falls inside a semantic chunk's
///   `[start_msg_id..=end_msg_id]` (for the same talker), the semantic chunk boosts the
///   best-ranked overlapping lexical hit and is deduplicated instead of emitted separately.
/// - Standalone semantic-only hits emit as `SearchHit` with `hit_kind = "chunk"`,
///   `message_id = chunk.start_msg_id`, and `target_ref = chunk.end_msg_id`.
pub fn fuse_rrf(
    lexical_hits: &[SearchHit],
    semantic_hits: &[SemanticHit],
    k: f32,
    w_lex: f32,
    w_sem: f32,
    limit: usize,
) -> Vec<SearchHit> {
    if limit == 0 {
        return Vec::new();
    }

    let rrf_k = if k.is_finite() && k > 0.0 {
        k
    } else {
        DEFAULT_RRF_K
    };

    let mut fused: Vec<SearchHit> = lexical_hits
        .iter()
        .enumerate()
        .map(|(idx, hit)| {
            let mut h = hit.clone();
            let rank_lex = (idx + 1) as f32;
            h.score = w_lex / (rrf_k + rank_lex);
            h
        })
        .collect();

    for (sem_idx, sem) in semantic_hits.iter().enumerate() {
        let rank_sem = (sem_idx + 1) as f32;
        let sem_contribution = w_sem / (rrf_k + rank_sem);

        // Find the highest-ranked lexical hit whose message_id falls within this chunk range.
        let matching_lex = fused.iter_mut().find(|lex| {
            let talker_matches = lex.talker == sem.chunk.talker
                || lex.talker.is_empty()
                || sem.chunk.talker.is_empty();
            talker_matches
                && lex.message_id >= sem.chunk.start_msg_id
                && lex.message_id <= sem.chunk.end_msg_id
        });

        if let Some(lex_hit) = matching_lex {
            lex_hit.score += sem_contribution;
        } else {
            fused.push(SearchHit {
                message_id: sem.chunk.start_msg_id,
                hit_kind: "chunk".to_string(),
                target_ref: sem.chunk.end_msg_id,
                talker: sem.chunk.talker.clone(),
                sender: extract_first_sender(&sem.chunk.chunk_text),
                create_time: sem.chunk.start_time,
                msg_type: 1,
                score: sem_contribution,
                revoked_at: None,
                snippet: vec![HighlightSpan {
                    text: truncate_chars(&sem.chunk.chunk_text, 160),
                    hit: false,
                }],
            });
        }
    }

    fused.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.create_time.cmp(&a.create_time))
            .then_with(|| a.message_id.cmp(&b.message_id))
    });
    fused.truncate(limit);
    fused
}

// --- Internal helpers ---

const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv1a_64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
    }
    hash
}

#[inline]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_update(FNV1A_64_OFFSET_BASIS, bytes)
}

#[inline]
fn hash_accumulate(vec: &mut [f32], feature: &[u8], weight: f32) {
    let h = fnv1a_64(feature);
    let idx = (h as usize) % vec.len();
    let sign = if (h >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
    vec[idx] += sign * weight;
}

#[inline]
fn push_char_utf8(buf: &mut Vec<u8>, c: char) {
    let mut tmp = [0u8; 4];
    let s = c.encode_utf8(&mut tmp);
    buf.extend_from_slice(s.as_bytes());
}

fn l2_normalize_in_place(vec: &mut [f32]) -> bool {
    let norm_sq: f32 = vec.iter().map(|&v| v * v).sum();
    let norm = norm_sq.sqrt();
    if !norm.is_finite() || norm <= 1e-12 {
        return false;
    }
    let inv = 1.0 / norm;
    for v in vec.iter_mut() {
        *v *= inv;
    }
    true
}

fn extract_first_sender(chunk_text: &str) -> String {
    let first_line = chunk_text.lines().next().unwrap_or("");
    if let Some((sender, _)) = first_line.split_once(": ") {
        sender.trim().to_string()
    } else {
        String::new()
    }
}

fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut chars = raw.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_u64<W: Write>(w: &mut W, v: u64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_i64<W: Write>(w: &mut W, v: i64) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    if bytes.len() > MAX_STRING_FIELD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "string field exceeds binary limit",
        ));
    }
    write_u32(w, bytes.len() as u32)?;
    w.write_all(bytes)
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn read_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_i64<R: Read>(r: &mut R) -> io::Result<i64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(i64::from_le_bytes(buf))
}

fn read_str<R: Read>(r: &mut R) -> io::Result<String> {
    let len = read_u32(r)? as usize;
    if len > MAX_STRING_FIELD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("string field length {len} exceeds maximum allowed"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        id: i64,
        talker: &str,
        sender: &str,
        create_time: i64,
        text: &str,
        reply_to: Option<i64>,
        is_hidden: bool,
    ) -> ChunkMessageInput {
        ChunkMessageInput {
            id,
            talker: talker.to_string(),
            sender: sender.to_string(),
            create_time,
            display_text: text.to_string(),
            reply_to_message_id: reply_to,
            is_hidden,
        }
    }

    fn cosine_f32(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum();
        let na = a.iter().map(|&x| x * x).sum::<f32>().sqrt();
        let nb = b.iter().map(|&x| x * x).sum::<f32>().sqrt();
        if na <= 1e-12 || nb <= 1e-12 {
            0.0
        } else {
            dot / (na * nb)
        }
    }

    #[test]
    fn silence_boundary_splits_chunks_while_reply_chain_stays_grouped() {
        let base = 1_700_000_000_i64;
        let messages = vec![
            // First discussion turns (within 15 min)
            msg(1, "wxid_team", "alice", base, "明天上午十点评审新架构方案", None, false),
            msg(2, "wxid_team", "bob", base + 120, "收到，我把压测数据整理一下", None, false),
            // Reply arriving 25 minutes later (> 900s silence), referencing msg 1 in active chunk
            msg(
                3,
                "wxid_team",
                "carol",
                base + 120 + 1500,
                "我也会带上数据库延迟图表",
                Some(1),
                false,
            ),
            // Unrelated message arriving 16 minutes later (> 900s silence), no reply -> splits
            msg(
                4,
                "wxid_team",
                "alice",
                base + 120 + 1500 + 960,
                "中午一起去楼下吃拉面吗",
                None,
                false,
            ),
            msg(
                5,
                "wxid_team",
                "bob",
                base + 120 + 1500 + 1020,
                "好呀，十二点出发",
                None,
                false,
            ),
        ];

        let chunks = ConversationChunker::chunk_messages(
            &messages,
            DEFAULT_MAX_GAP_SECS,
            DEFAULT_MAX_CHARS,
        );
        assert_eq!(chunks.len(), 2);

        // Chunk 0 includes msgs 1..=3 despite the 25-minute gap on msg 3 due to reply attachment.
        assert_eq!(chunks[0].start_msg_id, 1);
        assert_eq!(chunks[0].end_msg_id, 3);
        assert!(chunks[0].chunk_text.contains("alice: 明天上午十点评审新架构方案"));
        assert!(chunks[0].chunk_text.contains("bob: 收到，我把压测数据整理一下"));
        assert!(chunks[0].chunk_text.contains("carol: 我也会带上数据库延迟图表"));

        // Chunk 1 starts cleanly after the 16-minute silence boundary.
        assert_eq!(chunks[1].start_msg_id, 4);
        assert_eq!(chunks[1].end_msg_id, 5);
        assert!(chunks[1].chunk_text.contains("alice: 中午一起去楼下吃拉面吗"));
        assert!(chunks[1].chunk_text.contains("bob: 好呀，十二点出发"));
    }

    #[test]
    fn int8_quantization_save_load_roundtrip_preserves_top1_and_cosine_accuracy() {
        let embedder = LocalCharNgramEmbedder::default();
        let base = 1_700_010_000_i64;

        let messages = vec![
            msg(
                10,
                "wxid_finance",
                "alice",
                base,
                "星巴克买咖啡的电子发票已经开好，记得走差旅报销流程",
                None,
                false,
            ),
            msg(
                20,
                "wxid_ops",
                "bob",
                base + 3000,
                "生产环境 docker 容器内存飙升，准备扩容 kubernetes 节点",
                None,
                false,
            ),
            msg(
                30,
                "wxid_life",
                "carol",
                base + 6000,
                "家里橘猫今天去宠物医院打疫苗，顺便买了猫粮和猫砂",
                None,
                false,
            ),
        ];

        let chunks = chunk_messages(&messages, DEFAULT_MAX_GAP_SECS, DEFAULT_MAX_CHARS);
        let orig_vecs: Vec<Vec<f32>> = chunks
            .iter()
            .map(|c| embedder.embed(&c.chunk_text))
            .collect();

        let index = QuantizedVectorIndex::build_from_chunks(chunks.clone(), &embedder);

        // Verify per-vector quantization preserves > 0.98 cosine agreement with original float32.
        for (orig, entry) in orig_vecs.iter().zip(index.entries().iter()) {
            let deq = QuantizedVectorIndex::dequantize_vector(&entry.quantized, entry.scale);
            let agreement = cosine_f32(orig, &deq);
            assert!(
                agreement > 0.98,
                "expected cosine agreement > 0.98, got {agreement}"
            );
        }

        // Save to disk, verify WXVEC001 magic header, and reload.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("semantic.wxvec");
        index.save_to_file(&path).unwrap();

        let raw_bytes = fs::read(&path).unwrap();
        assert_eq!(&raw_bytes[..8], VECTOR_INDEX_MAGIC);

        let loaded = QuantizedVectorIndex::load_from_file(&path).unwrap();
        assert_eq!(loaded.dim(), embedder.dim());
        assert_eq!(loaded.model_version(), embedder.model_version());
        assert_eq!(loaded.len(), index.len());

        // Compare exact float32 retrieval vs persisted int8 retrieval across queries.
        for query in [
            "星巴克咖啡发票报销",
            "docker 容器扩容 kubernetes",
            "宠物医院橘猫打疫苗买猫粮",
        ] {
            let qvec = embedder.embed(query);

            let (expected_top_id, expected_top_score) = chunks
                .iter()
                .zip(orig_vecs.iter())
                .map(|(c, v)| (c.chunk_id, cosine_f32(&qvec, v)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap();

            let hits = loaded.search(&qvec, None, false, 3);
            assert!(!hits.is_empty());
            assert_eq!(hits[0].chunk.chunk_id, expected_top_id);
            let score_diff = (hits[0].score - expected_top_score).abs();
            assert!(
                score_diff < 0.02,
                "expected int8 score {} within 0.02 of f32 score {} for query '{}'",
                hits[0].score,
                expected_top_score,
                query
            );
        }

        // Corrupt magic header must fail cleanly.
        let bad_path = dir.path().join("bad.wxvec");
        fs::write(&bad_path, b"BADMAGIC0000").unwrap();
        assert!(QuantizedVectorIndex::load_from_file(&bad_path).is_err());
    }

    #[test]
    fn semantic_query_recalls_chinese_partial_overlap_and_excludes_hidden_chunks() {
        let embedder = LocalCharNgramEmbedder::default();
        let base = 1_700_020_000_i64;

        let messages = vec![
            msg(
                100,
                "wxid_work",
                "alice",
                base,
                "昨天在星巴克买了拿铁咖啡，财务让提交电子发票做报销",
                None,
                false,
            ),
            msg(
                101,
                "wxid_work",
                "bob",
                base + 60,
                "报销单附上咖啡小票就可以了",
                None,
                false,
            ),
            msg(
                200,
                "wxid_secret",
                "secret_peer",
                base + 200,
                "咖啡报销发票星巴克隐私记录绝对不能被默认搜出来",
                None,
                true,
            ),
            msg(
                300,
                "wxid_sports",
                "dave",
                base + 400,
                "周末去奥森公园跑十公里马拉松训练",
                None,
                false,
            ),
        ];

        let chunks = chunk_messages(&messages, DEFAULT_MAX_GAP_SECS, DEFAULT_MAX_CHARS);
        let index = QuantizedVectorIndex::build_from_chunks(chunks, &embedder);

        // Partial vocabulary overlap + Traditional Chinese characters ("報銷").
        let qvec = embedder.embed("星巴克咖啡報銷單");

        // Hidden chunks must be excluded when include_hidden = false.
        let visible_hits = index.search(&qvec, None, false, 5);
        assert!(!visible_hits.is_empty());
        assert_eq!(visible_hits[0].chunk.talker, "wxid_work");
        assert_eq!(visible_hits[0].chunk.start_msg_id, 100);
        assert_eq!(visible_hits[0].chunk.end_msg_id, 101);
        assert!(visible_hits.iter().all(|h| !h.chunk.is_hidden));

        // When include_hidden = true, the hidden chunk becomes retrievable.
        let all_hits = index.search(&qvec, None, true, 5);
        assert!(all_hits.iter().any(|h| h.chunk.talker == "wxid_secret"));

        // talker_filter restricts results to the requested talker only.
        let filtered = index.search(&qvec, Some("wxid_sports"), false, 5);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].chunk.talker, "wxid_sports");
    }

    #[test]
    fn fuse_rrf_boosts_overlapping_lexical_hits_and_emits_chunk_for_semantic_only() {
        let lex_hits = vec![
            SearchHit {
                message_id: 10,
                hit_kind: "message".to_string(),
                target_ref: 0,
                talker: "wxid_alice".to_string(),
                sender: "alice".to_string(),
                create_time: 1_700_000_010,
                msg_type: 1,
                score: 12.5,
                revoked_at: None,
                snippet: vec![HighlightSpan {
                    text: "普通关键词命中".to_string(),
                    hit: true,
                }],
            },
            SearchHit {
                message_id: 20,
                hit_kind: "message".to_string(),
                target_ref: 0,
                talker: "wxid_alice".to_string(),
                sender: "bob".to_string(),
                create_time: 1_700_000_020,
                msg_type: 1,
                score: 9.0,
                revoked_at: None,
                snippet: vec![HighlightSpan {
                    text: "同时被语义召回的讨论消息".to_string(),
                    hit: true,
                }],
            },
        ];

        let sem_hits = vec![
            // Rank 1 semantic chunk covers lexical message_id 20 -> boosts msg 20, no duplicate!
            SemanticHit {
                chunk: ConversationChunk {
                    chunk_id: 1001,
                    talker: "wxid_alice".to_string(),
                    start_msg_id: 19,
                    end_msg_id: 22,
                    start_time: 1_700_000_019,
                    end_time: 1_700_000_022,
                    is_hidden: false,
                    chunk_text: "alice: 讨论报销\nbob: 同时被语义召回的讨论消息".to_string(),
                },
                score: 0.91,
            },
            // Rank 2 semantic chunk has no lexical overlap -> emitted as hit_kind = "chunk"
            SemanticHit {
                chunk: ConversationChunk {
                    chunk_id: 1002,
                    talker: "wxid_bob".to_string(),
                    start_msg_id: 50,
                    end_msg_id: 55,
                    start_time: 1_700_000_050,
                    end_time: 1_700_000_055,
                    is_hidden: false,
                    chunk_text: "bob: 单独语义召回的上下文讨论".to_string(),
                },
                score: 0.78,
            },
        ];

        let k = 60.0;
        let w_lex = 1.0;
        let w_sem = 1.0;
        let fused = fuse_rrf(&lex_hits, &sem_hits, k, w_lex, w_sem, 10);

        // Exactly 3 hits (msg 20 boosted + msg 10 + standalone chunk 50..=55); chunk 19..=22 deduplicated.
        assert_eq!(fused.len(), 3);

        // Msg 20 overtakes msg 10 because it gets both rank-2 lexical + rank-1 semantic RRF score.
        assert_eq!(fused[0].message_id, 20);
        assert_eq!(fused[0].hit_kind, "message");
        let expected_msg20 = w_lex / (k + 2.0) + w_sem / (k + 1.0);
        assert!((fused[0].score - expected_msg20).abs() < 1e-6);

        // Msg 10 keeps rank-1 lexical score.
        assert_eq!(fused[1].message_id, 10);
        assert_eq!(fused[1].hit_kind, "message");
        let expected_msg10 = w_lex / (k + 1.0);
        assert!((fused[1].score - expected_msg10).abs() < 1e-6);

        // Standalone semantic-only chunk emitted with hit_kind = "chunk" and [start_msg_id..=end_msg_id].
        assert_eq!(fused[2].hit_kind, "chunk");
        assert_eq!(fused[2].message_id, 50);
        assert_eq!(fused[2].target_ref, 55);
        assert_eq!(fused[2].talker, "wxid_bob");
        assert_eq!(fused[2].sender, "bob");
        let expected_chunk = w_sem / (k + 2.0);
        assert!((fused[2].score - expected_chunk).abs() < 1e-6);
        assert!(!fused[2].snippet.is_empty());
    }
}
