# Search, Contacts, Media Playback & Optional Enrichment

**Companion to [ARCHITECTURE.md](../ARCHITECTURE.md)**

---

## 1. Unified Tantivy Full-Text Index

`wx-db` maintains **one disposable Tantivy index** for chat messages under `views/tantivy/`. Articles and Moments use SQLite FTS5. If the Tantivy index is missing or damaged, rebuild it from `archive.db` with `wx-db rebuild` (web service stopped) or the owner's rebuild endpoint (web service running).

### Document Contract
- **One live document per message:** `root_key` is the SQLite `messages.id` used to replace or delete a document.
- **Message fields:**
  - Filter, sort, and facet fields include `room_ord`, `sender_ord`, `event_time`, `timeline_order`, `has_image`, and `kind_mask`.
  - Separate multi-valued text field families (never concatenated across independent passages):
    - `body_{pair,unit}` — message text + owner note/tags
    - `forward_{pair,unit}` — each forwarded child passage as a separate value
    - `ocr_{pair,unit}` — selected OCR text from attached blobs (one value per image)
    - `voice_{pair,unit}` — speech transcript text from attached audio/video blobs

### Chinese & Mixed-Script Analysis (`mixed-clause-v1`)
Uses the `crates/wx-store/src/lexical/{analyzer,collector,schema}.rs` implementation and golden fixtures (`docs/tantivy-mixed-fixtures.json`, `docs/search-contract-fixtures.json`):
- **Units:** single Han scalar, maximal ASCII letter run (lowercased), or maximal ASCII digit run (preserving leading zeros); `.`, `-`, `_` are kept as distinct units only directly between ASCII alphanumerics (`微信4.2.1`, `AB-0012`). Full-width ASCII (`U+FF01..=FF5E`) folds to ASCII without global NFKC or Simplified/Traditional conflation.
- **Soft space bridging:** horizontal spaces bridge only between *different* unit classes (`A 座 101` matches `A座101`), never between two Han characters (`优 惠券` never synthesizes `优惠券`).
- **Dual posting layout:** standalone units indexed with `Basic` (no norms) for single-character/word lookup; adjacent pairs indexed with positions (`zero slop` phrase queries for 3+ contiguous units, preserving repeats like `哈哈哈`).
- **Exact highlighting:** re-scan hydrated original UTF-8 text from `archive.db` with the identical unit scanner so `101` never highlights the prefix of `1010`, and offsets stay grapheme-safe.
- **Query-time `Smart` vs `Exact` modes (zero rebuild / zero write amplification):**
  - Web UI and HTTP search endpoints default to `mode=smart`, which operates purely at query compilation time over the existing `mixed-clause-v1` postings without altering the index schema or writing extra bytes:
    - Quoted `"..."` spans and `-exclude` terms remain strictly literal exact clauses; punctuation and unsupported symbols outside quotes split into valid runs instead of rejecting the query.
    - Unquoted Han units and bigrams expand across Simplified/Traditional equivalence classes (`st_table.rs`); unquoted ASCII letter runs of 4+ chars allow edit-distance-1 fuzzy matching (with transpositions), while digits stay exact.
    - Multi-unit unquoted clauses combine boosted exact phrases with bigram quorum (`MinShouldMatchQuery` in Tantivy, linear even/odd pair splits in FTS5) so insertions, reordering, and single-character typos match while ranking exact hits first. When primary `Smart` returns 0 hits for unquoted input, a bounded typo-rescue fallback tier runs automatically and sets `fallback: true` in the response.
  - Passing `mode=exact` (or `--exact` on CLI, or quoting the entire query) restores strict `mixed-clause-v1` zero-slop matching and chronological default order.
- **Ordering, facets & same-image OCR:**
  - `Exact` mode (and purely quoted queries) defaults to descending chronological `(sent_ts, sort_seq, entity_id)`; `Smart` mode defaults to relevance order so exact hits rank above relaxed matches, with explicit `relevance=false` / `按时间` opt-in back to chronological order.
  - Per-room exact counts (facets) are collected in one pass over matching root documents using bounded dense/sparse `room_ord` counters.
  - `--same-image` (`same_image=true`) verifies that all positive OCR clauses match inside the **same** attachment blob rather than across two unrelated images on the same message, failing explicitly above the bounded candidate limit instead of returning partial counts.

### Incremental Updates & Rebuild
- New messages share a durable `index_append` cursor; searchable changes to existing messages and deletions use `index_dirty`. Both are recorded in the archive transaction and acknowledged after Tantivy commits.
- Routine publishing, including CLI ingest and enrichment, combines only tiny segments (fewer than 32 documents). To run a full compaction pass independently of pending writes, use `wx-db compact-index` with the web service stopped, or call the authenticated `POST /api/admin/maintenance/flush-index` while it runs. The admin endpoint publishes pending messages and then compacts, even if the queue was empty. Existing large base segments are excluded from the merge policy.
- Full rebuild (`wx-db rebuild` or owner `POST /api/admin/maintenance/rebuild`) first reclaims inactive Tantivy generations left by an interrupted rebuild, without removing the current symlink target. It then scans SQLite in bounded read-only batches without pinning a WAL snapshot for the duration. During the scan, live index flushes retain the IDs of acknowledged changes that affect the scanned range, including deletions. Under the archive writer, the rebuild reconciles those IDs, pending changes, and new messages against current SQLite state before atomically replacing `views/tantivy` via `rename()` and removing the previous generation. `wx-db web` checks the symlink target on queries and periodically reloads the reader so retired Tantivy segments release disk space even while idle.

---

## 2. In-Memory Pinyin Contact Lookup (~80 Lines)

Personal WeChat accounts typically contain 1,000–5,000 contacts and aliases — far too small to justify a dedicated Tantivy index.

- Load `contacts` + `contact_aliases` into a compact in-memory vector (refreshing when `contacts` `MAX(updated_ms)` changes).
- Precompute per alias: lowercased literal string, full pinyin (`zhangming`, normalizing `ü`/`v`/`u:`), and pinyin initials (`zm`) via the `pinyin` crate.
- Rank matches deterministically: current profile before historical alias → literal exact → literal substring → full pinyin → initials; collapse multiple matched aliases per `handle` while displaying the matched historical/group alias as explanation.
- Selecting a contact in CLI or Web binds an exact `handle` filter; phonetic queries never silently expand message text queries.

---

## 3. Lazy Playable Media Derivatives (`views/derivatives/`)

Originals in `objects/<xx>/<sha256>` are immutable and backed up; browser playback adapters live under disposable `views/derivatives/<xx>/<sha256>.<ext>` and are **excluded from backups**:

| Original Media | Derivative | Transcode Pipeline |
|---|---|---|
| WeChat voice (`SILK v3`, `0x02` prefix) | Ogg Opus (`24 kbps` mono `.ogg`) | `silk-v3-decoder` (or equivalent PCM decoder) piped to `ffmpeg -c:a libopus` |
| `WXGF` raw HEVC / `HEIC` photo | Standard `.webp` | `ffmpeg` single-frame encode to WebP |
| Standard JPG / PNG / WebP / GIF / MP4 | None | Served directly from `objects/` via `crates/wx-server/src/media_http.rs` (`Range` + MIME allowlist + `nosniff`) |

- **Lazy with singleflight:** no transcoding runs during capture. On first Web playback request, `wx-db web` deduplicates concurrent requests per `sha256`, writes to a temp file, atomically renames into `views/derivatives/`, and streams with HTTP `Range` support.
- **Graceful fallback:** if `ffmpeg` or the SILK decoder is unavailable, the UI offers a direct download of the original file instead of failing with HTTP 500.

---

## 4. Decoupled Optional OCR & Whisper Enrichment (`wx-db enrich`)

No AI model, Python runtime, or GPU library is compiled into `wx-db`. Enrichment is an optional, resumable CLI (`wx-db enrich`) invoking user-configured external commands or local HTTP endpoints:

- **Voice transcription (`--kind transcript`):** invokes either the internal Docker sidecar (`ops/enrich-sidecar/`, running a persistent `whisper-server` child with `ggml-large-v3-turbo-q5_0.bin` and `whisper-cli` fallback) or a local CLI (`whisper-cli --output-json`) over decoded audio, storing plain text in `blobs.transcript_text` and millisecond-aligned segments in `blobs.transcript_segments_json` (enabling click-to-seek playback in `wx-db web`).
- **Image OCR (`--kind ocr`):** invokes either the internal Docker sidecar (`ops/enrich-sidecar/`, running `RapidOCR` PP-OCRv6 on ONNX Runtime) or an external OCR CLI/HTTP service, writing results into `blobs.ocr_text`.
- **Smart filtering & resumability:** processes only `blobs` with `status = 'present'`, skips tiny icons/stickers (< 10 KB), supports `--since`, `--room`, `--limit`, `--retry-errors` (retrying only `err:...` blobs), `--retry-stale-empty` (retrying `empty` blobs recorded under an older or `NULL` model when upgrading `--model`), and `--force --model <name>` for full model upgrades; records failed/empty attempts and their `model` in SQLite `enrich_attempts` so non-text photos are not retried endlessly and `empty` results count toward coverage.
- **Instant searchability:** writing `ocr_text` or `transcript_text` automatically marks every message referencing that `blob_sha256` in `index_dirty` and commits Tantivy incrementally.

---

## 5. Low-Write-Amplification Offline Semantic Search (`views/vector/`, `wx-db embed`)

Semantic search is an optional derived layer that preserves single-SQLite simplicity, zero AI dependencies in the Rust binary, and ~1.0× write amplification:

- **Decoupled OpenAI-compatible inference (`WX_DB_EMBED_ENDPOINT`):** `ops/enrich-sidecar/` bundles `llama-server --embedding` (Vulkan GPU in `Dockerfile.vulkan`, CPU in `Dockerfile`) exposing standard `POST /v1/embeddings` with lazy start and automatic idle unloading (`EMBED_IDLE_UNLOAD_SECS=300` by default, releasing RAM/VRAM back to 0 when idle without waking on `/health`). Any external OpenAI-compatible endpoint is also supported via `WX_DB_EMBED_ENDPOINT` + optional `WX_DB_EMBED_API_KEY`.
- **Sealed conversation windows & full-domain coverage:**
  - Chat messages are grouped per room into immutable conversation windows once silent for ≥ 15 minutes or reaching ~450 chars / 16 turns, folding body text, notes, forwarded passages, OCR text, and voice transcripts while skipping filler/placeholder noise (`"好"`, `"哈哈"`, `[动画表情]`). Active conversations remain unsealed until quiet so each chunk is embedded and written once.
  - Complete articles (`capture_state = 'complete'`) are chunked into bounded paragraphs, and Moments combine text, link title, location, comments, and owner notes.
- **Append-only flat quantized storage (`views/vector/`):**
  - Pure safe Rust (`#![forbid(unsafe_code)]`) stores fixed-stride sequential files: `vectors.b1` (MRL 512d 1-bit sign codes, 64 B/chunk), `vectors.i8` (per-vector full-range symmetric int8 codes, 512 B/chunk), `meta.bin` (48 B pre-filter metadata), `tombstones.log` (8 B deleted slot IDs), and atomically renamed `manifest.json` holding per-room/article/moment cursors (zero writes to `archive.db`, excluded from backups).
  - `VectorReader` keeps only `vectors.b1` + `meta.bin` + tombstone bitset in memory (~100 B/chunk), pre-filters exact `room`, `sender`, timestamp range, `kind`, and `has_image` before 1-bit XOR+POPCNT coarse top-K selection, and `pread`s only the top candidates from `vectors.i8` for full-precision `f32 × i8` cosine rescoring.
  - `purge-record` appends slot tombstones and zero-fills matching `b1`/`i8` slices in place.
- **Hybrid RRF fusion & graceful degradation:** in `mode=smart` (relevance order with unquoted terms), `wx-db web` caches query embeddings in an in-memory LRU and fuses Tantivy/FTS5 results with `views/vector/` hits via Reciprocal Rank Fusion (tagging semantic-only hits with `semantic: true`). Quoted `"..."` queries, `mode=exact`, or an unavailable embedding endpoint fall back cleanly to Phase 1 lexical search.

