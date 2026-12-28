//! Append-only flat quantized vector store (`views/vector/`) for low-write-amplification
//! offline semantic search.
//!
//! Design invariants:
//! - Pure safe Rust (`#![forbid(unsafe_code)]`), zero C++ FFI, zero extra containers.
//! - Write amplification ≈ 1.0×: new chunks append sequentially (`O_APPEND`) to fixed-stride
//!   binary files (`vectors.b1`, `vectors.i8`, `meta.bin`) and commit via atomic `manifest.json`
//!   rename; historical bytes are never rewritten on incremental updates.
//! - Low resident RAM: `VectorReader` keeps only `vectors.b1` (1-bit coarse codes, 64 B/chunk
//!   at 512d) + `meta.bin` (48 B/chunk) + a compact tombstone bitset in memory (~77 MiB for 800k
//!   chunks); `vectors.i8` (512 B/chunk) is read on demand via monotonic-offset `pread` only for
//!   the coarse top-K candidates (~1 MiB per query).
//! - Exact pre-filtering before similarity scoring (`entity_kind`, `room_ord`, `sender_ord`,
//!   timestamp range `[after, before)`, `kind_mask`, `has_image`).
//! - True deletion (`purge_entity_if_present`): appends 8-byte slot tombstones and zero-fills
//!   the matching `b1` / `i8` slices in place via `pwrite`.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs4::FileExt as FsLockExt;
use serde::{Deserialize, Serialize};

use crate::db::{now_ms, ArchivePaths};

pub mod chunker;
#[cfg(test)]
mod tests;

pub use chunker::{
    collect_pending_chunks, is_noise_text, PendingChunk, PendingChunkBatch, PendingPlan,
    MAX_WINDOW_CHARS, MAX_WINDOW_MSGS, MIN_CHUNK_CHARS, SEAL_GAP_SECS,
};

pub const VECTOR_FORMAT_VERSION: u32 = 1;
pub const DEFAULT_EMBED_DIMS: usize = 512;
pub const DEFAULT_EMBED_MODEL: &str = "Qwen3-Embedding-0.6B";
pub const CHUNK_META_BYTES: usize = 48;
pub const DEFAULT_COARSE_K: usize = 1_500;
pub const DEFAULT_MIN_COSINE: f32 = 0.28;

const FLAG_HAS_IMAGE: u8 = 1 << 0;

/// Kind bit positions aligned with `lexical::schema::SourceKind`.
pub const KIND_BIT_BODY: u8 = 1 << 0;
pub const KIND_BIT_OCR: u8 = 1 << 1;
pub const KIND_BIT_FORWARD: u8 = 1 << 2;
pub const KIND_BIT_VOICE: u8 = 1 << 3;
pub const KIND_BIT_FILE: u8 = 1 << 4;

pub fn kind_name_to_bit(kind: &str) -> Option<u8> {
    match kind {
        "body" => Some(KIND_BIT_BODY),
        "ocr" => Some(KIND_BIT_OCR),
        "forward" => Some(KIND_BIT_FORWARD),
        "voice" => Some(KIND_BIT_VOICE),
        "file" => Some(KIND_BIT_FILE),
        _ => None,
    }
}

/// Semantic index entity domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum EntityKind {
    MessageWindow = 0,
    Article = 1,
    Moment = 2,
}

impl EntityKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(EntityKind::MessageWindow),
            1 => Some(EntityKind::Article),
            2 => Some(EntityKind::Moment),
            _ => None,
        }
    }

    pub fn from_purge_str(s: &str) -> Option<Self> {
        match s {
            "message" => Some(EntityKind::MessageWindow),
            "article" => Some(EntityKind::Article),
            "moment" => Some(EntityKind::Moment),
            _ => None,
        }
    }
}

/// Per-room sealed-window watermark stored inside `manifest.json` (zero writes to `archive.db`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomCursor {
    pub last_ts: i64,
    pub last_sort_seq: i64,
    pub last_id: i64,
}

/// Authoritative manifest persisted atomically at `views/vector/manifest.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VectorManifest {
    pub format_version: u32,
    pub archive_uid: String,
    pub model: String,
    pub dims: usize,
    pub chunk_count: u64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub room_cursors: BTreeMap<String, RoomCursor>,
    #[serde(default)]
    pub article_cursor_ms: i64,
    #[serde(default)]
    pub article_cursor_id: i64,
    #[serde(default)]
    pub moment_cursor_id: i64,
    #[serde(default)]
    pub updated_ms: i64,
}

impl VectorManifest {
    pub fn new(archive_uid: String, model: String, dims: usize, generation: u64) -> Result<Self> {
        validate_dims(dims)?;
        Ok(Self {
            format_version: VECTOR_FORMAT_VERSION,
            archive_uid,
            model,
            dims,
            chunk_count: 0,
            generation,
            room_cursors: BTreeMap::new(),
            article_cursor_ms: 0,
            article_cursor_id: 0,
            moment_cursor_id: 0,
            updated_ms: now_ms(),
        })
    }

    pub fn validate(&self, expected_uid: &str) -> Result<()> {
        if self.format_version != VECTOR_FORMAT_VERSION {
            bail!(
                "vector index format version mismatch: got {}, expected {}",
                self.format_version,
                VECTOR_FORMAT_VERSION
            );
        }
        if self.archive_uid != expected_uid {
            bail!(
                "vector index archive_uid mismatch: got {:?}, expected {:?}",
                self.archive_uid,
                expected_uid
            );
        }
        validate_dims(self.dims)?;
        Ok(())
    }

    #[inline]
    pub fn b1_words(&self) -> usize {
        self.dims / 64
    }

    #[inline]
    pub fn b1_bytes(&self) -> usize {
        self.dims / 8
    }
}

pub fn validate_dims(dims: usize) -> Result<()> {
    ensure!(
        (64..=4096).contains(&dims) && dims.is_multiple_of(64),
        "vector dims must be a multiple of 64 in 64..=4096, got {dims}"
    );
    Ok(())
}

/// Fixed 48-byte pre-filter metadata record stored in `meta.bin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkMeta {
    pub entity_kind: EntityKind,
    pub kind_mask: u8,
    pub has_image: bool,
    /// For chat windows: message count in window; for articles: chunk ordinal.
    pub aux: u32,
    /// First / anchor entity ID (`messages.id`, `articles.id`, or `moments.id`).
    pub primary_id: i64,
    /// Inclusive upper entity ID for multi-message chat windows (equals `primary_id` for single docs).
    pub end_id: i64,
    /// `stable_ord(room_id)` for messages, `stable_ord(publisher_id)` for articles, `0` for moments.
    pub room_ord: u64,
    /// `stable_ord(sender)` for single-sender windows or moments; `0` for multi-sender group windows.
    pub sender_ord: u64,
    /// Primary event timestamp (Unix seconds) for `[after, before)` pre-filtering.
    pub ts: i64,
}

impl ChunkMeta {
    pub fn encode(&self) -> [u8; CHUNK_META_BYTES] {
        let mut buf = [0u8; CHUNK_META_BYTES];
        buf[0] = self.entity_kind as u8;
        buf[1] = self.kind_mask;
        buf[2] = if self.has_image { FLAG_HAS_IMAGE } else { 0 };
        buf[3] = 0;
        buf[4..8].copy_from_slice(&self.aux.to_le_bytes());
        buf[8..16].copy_from_slice(&self.primary_id.to_le_bytes());
        buf[16..24].copy_from_slice(&self.end_id.to_le_bytes());
        buf[24..32].copy_from_slice(&self.room_ord.to_le_bytes());
        buf[32..40].copy_from_slice(&self.sender_ord.to_le_bytes());
        buf[40..48].copy_from_slice(&self.ts.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; CHUNK_META_BYTES]) -> Result<Self> {
        let entity_kind = EntityKind::from_u8(buf[0])
            .ok_or_else(|| anyhow!("invalid vector chunk entity_kind byte {}", buf[0]))?;
        Ok(Self {
            entity_kind,
            kind_mask: buf[1],
            has_image: (buf[2] & FLAG_HAS_IMAGE) != 0,
            aux: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            primary_id: i64::from_le_bytes(buf[8..16].try_into().unwrap()),
            end_id: i64::from_le_bytes(buf[16..24].try_into().unwrap()),
            room_ord: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            sender_ord: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            ts: i64::from_le_bytes(buf[40..48].try_into().unwrap()),
        })
    }
}

/// Single sub-query descriptor for `VectorReader::search_multi`.
#[derive(Debug, Clone, Copy)]
pub struct VectorMultiQuery<'a> {
    pub filter: &'a VectorFilter,
    pub limit: usize,
    pub min_score: f32,
}

/// Structured pre-filter applied before 1-bit Hamming scan (100% exact recall on filtered subsets).
#[derive(Debug, Clone, Default)]
pub struct VectorFilter {
    pub entity_kind: Option<EntityKind>,
    pub room_ord: Option<u64>,
    pub sender_ord: Option<u64>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub kind_bit: Option<u8>,
    pub has_image: bool,
}

impl VectorFilter {
    #[inline]
    fn matches(&self, m: &ChunkMeta) -> bool {
        if let Some(ek) = self.entity_kind {
            if m.entity_kind != ek {
                return false;
            }
        }
        if let Some(r) = self.room_ord {
            if m.room_ord != r {
                return false;
            }
        }
        if let Some(s) = self.sender_ord {
            // `sender_ord == 0` marks a multi-sender group window; let it pass coarse filter
            // and verify exact sender membership against SQLite during hit hydration.
            if m.sender_ord != 0 && m.sender_ord != s {
                return false;
            }
        }
        if let Some(a) = self.after {
            if m.ts < a {
                return false;
            }
        }
        if let Some(b) = self.before {
            if m.ts >= b {
                return false;
            }
        }
        if let Some(kb) = self.kind_bit {
            if (m.kind_mask & kb) == 0 {
                return false;
            }
        }
        !self.has_image || m.has_image
    }
}

/// One scored semantic candidate returned by `VectorReader::search`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VectorHit {
    pub slot: u64,
    pub entity_kind: EntityKind,
    pub primary_id: i64,
    pub end_id: i64,
    pub room_ord: u64,
    pub sender_ord: u64,
    pub ts: i64,
    pub score: f32,
}

/// Read-only status summary exposed in `/api/status` and maintenance responses.
#[derive(Debug, Clone, Serialize)]
pub struct VectorStatus {
    pub present: bool,
    pub model: Option<String>,
    pub dims: usize,
    pub chunk_count: u64,
    pub active_chunks: u64,
    pub rooms_tracked: usize,
    pub updated_ms: Option<i64>,
}

/// MRL-truncates `raw` to `dims` and L2-normalizes to unit length.
pub fn mrl_l2_normalize(raw: &[f32], dims: usize) -> Result<Vec<f32>> {
    validate_dims(dims)?;
    ensure!(
        raw.len() >= dims,
        "embedding dimension {} is smaller than configured dims {}",
        raw.len(),
        dims
    );
    let slice = &raw[..dims];
    let norm_sq: f64 = slice.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    if norm_sq <= 1e-18 || !norm_sq.is_finite() {
        return Ok(vec![0.0; dims]);
    }
    let inv = (1.0 / norm_sq.sqrt()) as f32;
    Ok(slice.iter().map(|&x| x * inv).collect())
}

/// Packs a unit-normalized `dims`-dim vector into `dims / 64` little-endian `u64` sign-bit words.
pub fn quantize_b1(norm: &[f32]) -> Vec<u64> {
    let words = norm.len() / 64;
    let mut out = vec![0u64; words];
    for (w_idx, chunk) in norm.as_chunks::<64>().0.iter().enumerate() {
        let mut word = 0u64;
        for (bit, &val) in chunk.iter().enumerate() {
            if val >= 0.0 {
                word |= 1u64 << bit;
            }
        }
        out[w_idx] = word;
    }
    out
}

/// Symmetric per-vector full-range int8 quantization (`[-127, 127]`).
///
/// Cosine similarity is scale-invariant, so scaling each vector by `127 / max_abs` preserves full
/// 8-bit dynamic range without storing a per-vector scale factor.
pub fn quantize_i8(norm: &[f32]) -> Vec<u8> {
    let max_abs = norm
        .iter()
        .fold(0.0f32, |acc, &x| acc.max(x.abs()));
    if max_abs <= 1e-12 || !max_abs.is_finite() {
        return vec![0u8; norm.len()];
    }
    let scale = 127.0 / max_abs;
    norm.iter()
        .map(|&x| (x * scale).round().clamp(-127.0, 127.0) as i8 as u8)
        .collect()
}

/// Computes exact cosine similarity between a unit-normalized `f32` query vector and a
/// full-range symmetric `i8` document vector.
#[inline]
pub fn cosine_f32_i8(query_unit: &[f32], doc_i8_raw: &[u8]) -> f32 {
    let mut dot = 0.0f32;
    let mut d_sq = 0.0f32;
    for (&q, &raw) in query_unit.iter().zip(doc_i8_raw.iter()) {
        let d = (raw as i8) as f32;
        dot += q * d;
        d_sq += d * d;
    }
    if d_sq <= 1e-12 {
        return 0.0;
    }
    dot / d_sq.sqrt()
}

fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("manifest.json")
}

fn b1_path(dir: &Path) -> PathBuf {
    dir.join("vectors.b1")
}

fn i8_path(dir: &Path) -> PathBuf {
    dir.join("vectors.i8")
}

fn meta_path(dir: &Path) -> PathBuf {
    dir.join("meta.bin")
}

fn tombstones_path(dir: &Path) -> PathBuf {
    dir.join("tombstones.log")
}

fn acquire_vector_lock(paths: &ArchivePaths) -> Result<File> {
    fs::create_dir_all(paths.views_dir())?;
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(paths.vector_lock_path())
        .with_context(|| format!("open vector lock {}", paths.vector_lock_path().display()))?;
    lock_file
        .lock_exclusive()
        .context("acquire exclusive vector.lock")?;
    Ok(lock_file)
}

fn write_manifest_atomic(dir: &Path, manifest: &VectorManifest) -> Result<()> {
    let tmp = dir.join("manifest.json.tmp");
    let final_p = manifest_path(dir);
    let data = serde_json::to_vec(manifest)?;
    {
        let mut f = File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_data()?;
    }
    fs::rename(&tmp, &final_p)?;
    Ok(())
}

/// Exclusive append-only writer for `views/vector/`, holding `views/vector.lock` (never `write.lock`).
pub struct VectorWriter {
    _lock: File,
    dir: PathBuf,
    manifest: VectorManifest,
    b1_file: File,
    i8_file: File,
    meta_file: File,
}

impl VectorWriter {
    /// Opens an existing `views/vector/` store or initializes a new one bound to `(archive_uid, model, dims)`.
    ///
    /// If `reset` is true (or if `model`/`dims` changed when `reset` is requested), resets the store
    /// cleanly so a new model starts at generation `prev + 1`.
    pub fn open_or_create(
        paths: &ArchivePaths,
        archive_uid: &str,
        model: &str,
        dims: usize,
        reset: bool,
    ) -> Result<Self> {
        validate_dims(dims)?;
        let lock = acquire_vector_lock(paths)?;
        let dir = paths.vector_dir();
        fs::create_dir_all(&dir)?;

        let mp = manifest_path(&dir);
        let manifest = if !reset && mp.is_file() {
            let raw = fs::read(&mp)?;
            let m: VectorManifest =
                serde_json::from_slice(&raw).context("parse views/vector/manifest.json")?;
            m.validate(archive_uid)?;
            if m.model != model || m.dims != dims {
                bail!(
                    "existing vector index uses model={:?} dims={}, requested model={:?} dims={}; run embed with --rebuild to switch models",
                    m.model,
                    m.dims,
                    model,
                    dims
                );
            }
            m
        } else {
            let prev_gen = if mp.is_file() {
                fs::read(&mp)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<VectorManifest>(&b).ok())
                    .map(|m| m.generation)
                    .unwrap_or(0)
            } else {
                0
            };
            // Clean previous files before starting a fresh generation.
            for p in [b1_path(&dir), i8_path(&dir), meta_path(&dir), tombstones_path(&dir)] {
                let _ = fs::remove_file(p);
            }
            let fresh = VectorManifest::new(
                archive_uid.to_string(),
                model.to_string(),
                dims,
                prev_gen.saturating_add(1),
            )?;
            write_manifest_atomic(&dir, &fresh)?;
            fresh
        };

        // Open data files and truncate any uncommitted tail left by an interrupted crash.
        let b1_expected = manifest.chunk_count * (manifest.b1_bytes() as u64);
        let i8_expected = manifest.chunk_count * (manifest.dims as u64);
        let meta_expected = manifest.chunk_count * (CHUNK_META_BYTES as u64);

        let open_and_align = |p: PathBuf, expected_len: u64| -> Result<File> {
            let mut f = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&p)
                .with_context(|| format!("open {}", p.display()))?;
            let actual = f.metadata()?.len();
            ensure!(
                actual >= expected_len,
                "vector file {} truncated ({actual} < expected {expected_len}); rebuild required",
                p.display()
            );
            if actual > expected_len {
                f.set_len(expected_len)?;
            }
            f.seek(SeekFrom::End(0))?;
            Ok(f)
        };

        let b1_file = open_and_align(b1_path(&dir), b1_expected)?;
        let i8_file = open_and_align(i8_path(&dir), i8_expected)?;
        let meta_file = open_and_align(meta_path(&dir), meta_expected)?;

        Ok(Self {
            _lock: lock,
            dir,
            manifest,
            b1_file,
            i8_file,
            meta_file,
        })
    }

    pub fn manifest(&self) -> &VectorManifest {
        &self.manifest
    }

    pub fn manifest_mut(&mut self) -> &mut VectorManifest {
        &mut self.manifest
    }

    /// Appends a batch of `(ChunkMeta, raw_f32_embedding)` records sequentially (`O_APPEND`
    /// semantics) and commits data + updated manifest atomically.
    pub fn append_batch_and_commit(
        &mut self,
        items: &[(ChunkMeta, Vec<f32>)],
    ) -> Result<usize> {
        let dims = self.manifest.dims;
        let b1_bytes = self.manifest.b1_bytes();
        if !items.is_empty() {
            let mut b1_buf = Vec::with_capacity(items.len() * b1_bytes);
            let mut i8_buf = Vec::with_capacity(items.len() * dims);
            let mut meta_buf = Vec::with_capacity(items.len() * CHUNK_META_BYTES);

            for (meta, raw_vec) in items {
                let unit = mrl_l2_normalize(raw_vec, dims)?;
                let b1_words = quantize_b1(&unit);
                for w in b1_words {
                    b1_buf.extend_from_slice(&w.to_le_bytes());
                }
                i8_buf.extend_from_slice(&quantize_i8(&unit));
                meta_buf.extend_from_slice(&meta.encode());
            }

            self.b1_file.write_all(&b1_buf)?;
            self.i8_file.write_all(&i8_buf)?;
            self.meta_file.write_all(&meta_buf)?;
            self.b1_file.sync_data()?;
            self.i8_file.sync_data()?;
            self.meta_file.sync_data()?;

            self.manifest.chunk_count = self
                .manifest
                .chunk_count
                .checked_add(items.len() as u64)
                .ok_or_else(|| anyhow!("vector chunk_count overflow"))?;
        }
        self.manifest.updated_ms = now_ms();
        write_manifest_atomic(&self.dir, &self.manifest)?;
        Ok(items.len())
    }

    /// Persists cursor-only advances (e.g. when scanned windows were all noise) without writing vectors.
    pub fn commit_cursors(&mut self) -> Result<()> {
        self.manifest.updated_ms = now_ms();
        write_manifest_atomic(&self.dir, &self.manifest)
    }
}

/// Tombstones and physically zero-fills all vector slots covering `(entity_kind, entity_id)` if
/// `views/vector/` exists. For chat messages, optional `message_room_and_ts` (`(room_ord, sent_ts)`)
/// also matches multi-message sealed windows spanning that `(room_ord, start_ts..=end_ts)` range.
pub fn purge_entity_if_present(
    paths: &ArchivePaths,
    entity_kind_str: &str,
    entity_id: i64,
    message_room_and_ts: Option<(u64, i64)>,
) -> Result<usize> {
    let dir = paths.vector_dir();
    if !manifest_path(&dir).is_file() {
        return Ok(0);
    }
    let Some(target_kind) = EntityKind::from_purge_str(entity_kind_str) else {
        return Ok(0);
    };
    let _lock = acquire_vector_lock(paths)?;
    let raw = fs::read(manifest_path(&dir))?;
    let manifest: VectorManifest = serde_json::from_slice(&raw)?;
    let count = manifest.chunk_count as usize;
    if count == 0 {
        return Ok(0);
    }

    let meta_bytes = fs::read(meta_path(&dir))?;
    let usable = (meta_bytes.len() / CHUNK_META_BYTES).min(count);
    let mut matched_slots = Vec::new();
    for slot in 0..usable {
        let off = slot * CHUNK_META_BYTES;
        let arr: &[u8; CHUNK_META_BYTES] = meta_bytes[off..off + CHUNK_META_BYTES]
            .try_into()
            .unwrap();
        if let Ok(m) = ChunkMeta::decode(arr) {
            if m.entity_kind != target_kind {
                continue;
            }
            let matches = match target_kind {
                EntityKind::MessageWindow => {
                    m.primary_id == entity_id
                        || message_room_and_ts.is_some_and(|(r_ord, ts)| {
                            m.room_ord == r_ord && ts >= m.end_id && ts <= m.ts
                        })
                }
                EntityKind::Article | EntityKind::Moment => m.primary_id == entity_id,
            };
            if matches {
                matched_slots.push(slot as u64);
            }
        }
    }
    if matched_slots.is_empty() {
        return Ok(0);
    }

    // Zero-fill vector bytes in place (1 small pwrite per slot, zero full-file rewrite).
    let b1_zero = vec![0u8; manifest.b1_bytes()];
    let i8_zero = vec![0u8; manifest.dims];
    let b1_f = OpenOptions::new().write(true).open(b1_path(&dir))?;
    let i8_f = OpenOptions::new().write(true).open(i8_path(&dir))?;
    let mut tomb_f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(tombstones_path(&dir))?;

    for &slot in &matched_slots {
        let _ = b1_f.write_all_at(&b1_zero, slot * (manifest.b1_bytes() as u64));
        let _ = i8_f.write_all_at(&i8_zero, slot * (manifest.dims as u64));
        tomb_f.write_all(&slot.to_le_bytes())?;
    }
    b1_f.sync_data()?;
    i8_f.sync_data()?;
    tomb_f.sync_data()?;
    Ok(matched_slots.len())
}

/// Read-only in-memory coarse index (`b1` + `meta` + tombstone bitset) paired with an open
/// stateless `pread` handle to `vectors.i8`.
pub struct VectorReader {
    dir: PathBuf,
    archive_uid: String,
    manifest: VectorManifest,
    /// Packed 1-bit codes: `chunk_count * b1_words` elements.
    b1: Vec<u64>,
    metas: Vec<ChunkMeta>,
    /// Bitset of tombstoned slots (`1` = dead).
    dead_bits: Vec<u64>,
    dead_count: u64,
    tombstones_loaded_bytes: u64,
    i8_file: File,
}

impl VectorReader {
    /// Opens `views/vector/` if initialized and valid for `archive_uid`.
    pub fn open_if_present(paths: &ArchivePaths, archive_uid: &str) -> Result<Option<Self>> {
        let dir = paths.vector_dir();
        if !manifest_path(&dir).is_file() {
            return Ok(None);
        }
        Self::open(&dir, archive_uid).map(Some)
    }

    pub fn open(dir: &Path, archive_uid: &str) -> Result<Self> {
        let raw = fs::read(manifest_path(dir))
            .with_context(|| format!("read {}", manifest_path(dir).display()))?;
        let manifest: VectorManifest = serde_json::from_slice(&raw)?;
        manifest.validate(archive_uid)?;

        let i8_file = File::open(i8_path(dir))
            .with_context(|| format!("open {}", i8_path(dir).display()))?;
        let mut reader = Self {
            dir: dir.to_path_buf(),
            archive_uid: archive_uid.to_string(),
            manifest: VectorManifest {
                chunk_count: 0,
                ..manifest.clone()
            },
            b1: Vec::new(),
            metas: Vec::new(),
            dead_bits: Vec::new(),
            dead_count: 0,
            tombstones_loaded_bytes: 0,
            i8_file,
        };
        reader.load_tail(manifest)?;
        reader.load_tombstones_tail()?;
        Ok(reader)
    }

    /// Incrementally loads newly appended chunks and tombstones without reloading historical bytes.
    /// Automatically reloads from scratch if a rebuild incremented `generation`.
    pub fn refresh(&mut self) -> Result<bool> {
        let mp = manifest_path(&self.dir);
        if !mp.is_file() {
            return Ok(false);
        }
        let raw = fs::read(&mp)?;
        let latest: VectorManifest = serde_json::from_slice(&raw)?;
        latest.validate(&self.archive_uid)?;

        if latest.generation != self.manifest.generation
            || latest.dims != self.manifest.dims
            || latest.model != self.manifest.model
            || latest.chunk_count < self.manifest.chunk_count
        {
            *self = Self::open(&self.dir, &self.archive_uid)?;
            return Ok(true);
        }

        let mut changed = false;
        if latest.chunk_count > self.manifest.chunk_count {
            self.load_tail(latest)?;
            changed = true;
        } else {
            self.manifest = latest;
        }
        if self.load_tombstones_tail()? {
            changed = true;
        }
        Ok(changed)
    }

    fn load_tail(&mut self, latest: VectorManifest) -> Result<()> {
        let old_count = self.manifest.chunk_count as usize;
        let new_count = latest.chunk_count as usize;
        let delta = new_count.saturating_sub(old_count);
        if delta > 0 {
            let b1_bytes_per = latest.b1_bytes();
            let b1_words_per = latest.b1_words();
            let mut b1_raw = vec![0u8; delta * b1_bytes_per];
            {
                let mut f = File::open(b1_path(&self.dir))?;
                f.seek(SeekFrom::Start((old_count * b1_bytes_per) as u64))?;
                f.read_exact(&mut b1_raw)?;
            }
            self.b1.reserve(delta * b1_words_per);
            for w_bytes in b1_raw.as_chunks::<8>().0 {
                self.b1.push(u64::from_le_bytes(*w_bytes));
            }

            let mut meta_raw = vec![0u8; delta * CHUNK_META_BYTES];
            {
                let mut f = File::open(meta_path(&self.dir))?;
                f.seek(SeekFrom::Start((old_count * CHUNK_META_BYTES) as u64))?;
                f.read_exact(&mut meta_raw)?;
            }
            self.metas.reserve(delta);
            for chunk in meta_raw.as_chunks::<CHUNK_META_BYTES>().0 {
                self.metas.push(ChunkMeta::decode(chunk)?);
            }

            let needed_dead_words = new_count.div_ceil(64);
            if self.dead_bits.len() < needed_dead_words {
                self.dead_bits.resize(needed_dead_words, 0);
            }
        }
        self.manifest = latest;
        Ok(())
    }

    fn load_tombstones_tail(&mut self) -> Result<bool> {
        let tp = tombstones_path(&self.dir);
        if !tp.is_file() {
            return Ok(false);
        }
        let mut f = File::open(&tp)?;
        let len = f.metadata()?.len();
        let aligned_len = len - (len % 8);
        if aligned_len <= self.tombstones_loaded_bytes {
            return Ok(false);
        }
        let delta = (aligned_len - self.tombstones_loaded_bytes) as usize;
        let mut buf = vec![0u8; delta];
        f.seek(SeekFrom::Start(self.tombstones_loaded_bytes))?;
        f.read_exact(&mut buf)?;
        for entry in buf.as_chunks::<8>().0 {
            let slot = u64::from_le_bytes(*entry) as usize;
            if slot < self.metas.len() {
                let w = slot / 64;
                let mask = 1u64 << (slot % 64);
                if (self.dead_bits[w] & mask) == 0 {
                    self.dead_bits[w] |= mask;
                    self.dead_count += 1;
                }
            }
        }
        self.tombstones_loaded_bytes = aligned_len;
        Ok(true)
    }

    #[inline]
    fn is_dead(&self, slot: usize) -> bool {
        let w = slot / 64;
        w < self.dead_bits.len() && (self.dead_bits[w] & (1u64 << (slot % 64))) != 0
    }

    pub fn dims(&self) -> usize {
        self.manifest.dims
    }

    pub fn model(&self) -> &str {
        &self.manifest.model
    }

    pub fn chunk_count(&self) -> u64 {
        self.manifest.chunk_count
    }

    pub fn status(&self) -> VectorStatus {
        VectorStatus {
            present: true,
            model: Some(self.manifest.model.clone()),
            dims: self.manifest.dims,
            chunk_count: self.manifest.chunk_count,
            active_chunks: self.manifest.chunk_count.saturating_sub(self.dead_count),
            rooms_tracked: self.manifest.room_cursors.len(),
            updated_ms: Some(self.manifest.updated_ms),
        }
    }

    /// Two-stage exact-prefilter search:
    /// 1. In-memory pre-filter + 1-bit XOR+POPCNT coarse top-K selection.
    /// 2. Monotonic-offset `pread` of `vectors.i8` + full-precision `f32 × i8` cosine rescore.
    pub fn search(
        &self,
        raw_query_vec: &[f32],
        filter: &VectorFilter,
        limit: usize,
        min_score: f32,
    ) -> Result<Vec<VectorHit>> {
        let mut results = self.search_multi(
            raw_query_vec,
            &[VectorMultiQuery {
                filter,
                limit,
                min_score,
            }],
        )?;
        Ok(results.pop().unwrap_or_default())
    }

    /// Execute multiple filtered vector queries against the same query embedding in ONE sequential
    /// pass over `meta.bin` + `vectors.b1` and ONE deduplicated monotonic `pread` pass over
    /// `vectors.i8` (used by `/api/search/overview` to avoid scanning 1M+ chunks four times).
    pub fn search_multi(
        &self,
        raw_query_vec: &[f32],
        queries: &[VectorMultiQuery<'_>],
    ) -> Result<Vec<Vec<VectorHit>>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        if self.metas.is_empty() || queries.iter().all(|q| q.limit == 0) {
            return Ok(vec![Vec::new(); queries.len()]);
        }

        let dims = self.manifest.dims;
        let b1_words = self.manifest.b1_words();
        let q_unit = mrl_l2_normalize(raw_query_vec, dims)?;
        let q_b1 = quantize_b1(&q_unit);

        let mut states: Vec<(usize, BinaryHeap<(u32, usize)>, u32)> = queries
            .iter()
            .map(|q| {
                if q.limit == 0 {
                    (0, BinaryHeap::new(), u32::MAX)
                } else {
                    let ck = (q.limit.saturating_mul(20)).clamp(400, DEFAULT_COARSE_K);
                    (ck, BinaryHeap::with_capacity(ck + 1), u32::MAX)
                }
            })
            .collect();

        for (slot, meta) in self.metas.iter().enumerate() {
            if self.is_dead(slot) {
                continue;
            }
            let mut dist_opt: Option<u32> = None;
            for (qi, q) in queries.iter().enumerate() {
                let (coarse_k, heap, worst_dist) = &mut states[qi];
                if *coarse_k == 0 || !q.filter.matches(meta) {
                    continue;
                }
                let dist = *dist_opt.get_or_insert_with(|| {
                    let base = slot * b1_words;
                    let doc_words = &self.b1[base..base + b1_words];
                    let mut d = 0u32;
                    for (&qw, &dw) in q_b1.iter().zip(doc_words.iter()) {
                        d += (qw ^ dw).count_ones();
                    }
                    d
                });
                if heap.len() < *coarse_k {
                    heap.push((dist, slot));
                    if heap.len() == *coarse_k {
                        *worst_dist = heap.peek().map(|&(d, _)| d).unwrap_or(u32::MAX);
                    }
                } else if dist < *worst_dist {
                    heap.pop();
                    heap.push((dist, slot));
                    *worst_dist = heap.peek().map(|&(d, _)| d).unwrap_or(u32::MAX);
                }
            }
        }

        // Merge and sort all coarse candidate `(slot, query_idx)` pairs ascending by `slot` so
        // `vectors.i8` is read monotonically and shared slots are `pread` + rescored only once.
        let total_candidates: usize = states.iter().map(|(_, h, _)| h.len()).sum();
        if total_candidates == 0 {
            return Ok(vec![Vec::new(); queries.len()]);
        }
        let mut slot_queries: Vec<(usize, usize)> = Vec::with_capacity(total_candidates);
        for (qi, (_, heap, _)) in states.into_iter().enumerate() {
            for (_, slot) in heap {
                slot_queries.push((slot, qi));
            }
        }
        slot_queries.sort_unstable();

        let mut i8_buf = vec![0u8; dims];
        let mut out: Vec<Vec<VectorHit>> = queries
            .iter()
            .map(|q| Vec::with_capacity(q.limit.min(256)))
            .collect();

        let mut idx = 0usize;
        while idx < slot_queries.len() {
            let slot = slot_queries[idx].0;
            let offset = (slot as u64) * (dims as u64);
            self.i8_file.read_exact_at(&mut i8_buf, offset)?;
            let score = cosine_f32_i8(&q_unit, &i8_buf);
            let m = self.metas[slot];
            while idx < slot_queries.len() && slot_queries[idx].0 == slot {
                let qi = slot_queries[idx].1;
                if score >= queries[qi].min_score {
                    out[qi].push(VectorHit {
                        slot: slot as u64,
                        entity_kind: m.entity_kind,
                        primary_id: m.primary_id,
                        end_id: m.end_id,
                        room_ord: m.room_ord,
                        sender_ord: m.sender_ord,
                        ts: m.ts,
                        score,
                    });
                }
                idx += 1;
            }
        }

        for (qi, scored) in out.iter_mut().enumerate() {
            scored.sort_unstable_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| b.ts.cmp(&a.ts))
                    .then_with(|| b.primary_id.cmp(&a.primary_id))
            });
            scored.truncate(queries[qi].limit);
        }
        Ok(out)
    }
}
