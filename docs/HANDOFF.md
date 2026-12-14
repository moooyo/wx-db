# Session Handoff — `wx-db`

**Date**: 2026-12-14  
**Base commit**: `de43a89` on `main` (pushed to `origin/main`)

## 1. Completed Work

The entire performance-first 3+1 architecture has been finalized, implemented across a 6-crate Rust workspace, and verified on both macOS (`aarch64-apple-darwin`) and Linux (`test-env`, `x86_64-unknown-linux-gnu`):

- **Architecture & Documentation**:
  - Finalized `docs/research-and-architecture.md` with observed macOS WeChat `4.2.1` disk layout (`biz_message_*.db`, `media_*.db`, `hardlink.db`, `Rec/` extensionless nested media) and pure-Rust decryption specifications referenced from `pandorafuture/wx-cli`.
  - Added production `deploy/launchd/` (standalone + two-stage collector) and `deploy/systemd/wx-db-server.service` templates, plus `docs/deployment-guide.md` and `README.md` Quick Start.
- **Pure-Rust WeChat 4.x Collector & Daemons (`wx-collector`)**:
  - Pure-Rust page-level AES-256-CBC + HMAC-SHA512 decryption, two-phase WAL commit-boundary patching, `SaltKeyCache`, user-supplied key store (`wx-db key set`), and lock-free macOS APFS `clonefile(2)` snapshots.
  - Three-phase sync (`local_id` append watermark + hot-window recall/`server_id`-backfill detection + shrink-safe count reconciliation).
  - Decoupled persistent offline `CollectorSpool` (`collector_spool.db`, bounded 512 MiB default, `incremental_vacuum` + `WAL TRUNCATE`) and serial `HttpPusher` (SHA-256 media handshake deduplication + ACK-after-COMMIT retry).
  - Debounced FSEvents/inotify background daemons (`wx-db standalone`, `wx-db collector`).
  - Media CAS archiver (`.dat` XOR/V1/V2 + automatic `last_uin` lookup + `wxgf` unpack + `hardlink.db` v3/v4 + `VoiceInfo` + `ArchivePolicy`) and offline macOS Vision OCR / external CLI OCR / `whisper-cli` ASR adapters.
- **3+1 Storage & Financial Reconciliation (`wx-core`, `wx-store`)**:
  - Append-only Zstd-compressed `evidence.db`, native SQLite + `mmap` `core.db`, native SHA-256 `media/` CAS, and disposable `search/`.
  - Rich message cards, recursive `<recorditem>` merged-forward expansion, quote references, identity/group alias history, and `StoredEnrichment` hydration (OCR & Whisper `segments_json`).
  - Versioned payment XML parsers + Golden Fixtures + `unparsed_notifications` DLQ, official WeChat billing CSV importer, 4-stage multi-source reconciler (zero double-counting, red-envelope back-linking, refund linking, `user_override` replay), and double-entry Beancount / normalized CSV exports.
- **Tantivy + Quantized Semantic RRF Search (`wx-search`)**:
  - Deterministic zero-dictionary `WxCjkBigramTokenizer` + positionless `WxCjkUnigramTokenizer` fallback, 1:1 full-width/case/Traditional→Simplified normalization, `FastField` single-pass `facets_by_talker`, XSS-safe `aho-corasick` original-text highlighting, and atomic `search.next/` rebuilds.
  - 15-minute + reply-chain `ConversationChunker`, `WXVEC001` int8 scalar-quantized vector index (`chunks.vec`), and RRF hybrid search (`mode=lexical|semantic|hybrid`).
- **Hardened Server, Embedded Web UI, Native MCP & Backup (`wx-server`, `web/index.html`, `wx-cli`)**:
  - `axum` HTTP/SSE server with `Host`/`Origin` DNS Rebinding & CSRF protection, Bearer token & one-time bootstrap cookie auth, `0600` Unix Domain Socket (`--unix-socket`), RFC-7233 HTTP `Range` (`206 Partial Content`) media streaming, and two-stage `/api/ingest/*` endpoints.
  - Zero-XSS single-file embedded Web UI (`web/index.html`) with 3-pane Search & Context Workbench, Lexical/Hybrid/Semantic mode toggle, chunk range bracket highlighting, OCR drawer, Whisper `<audio>` clickable timestamp seeking, Ledger/CSV/DLQ view, and resumable SSE status pill.
  - Read-only stdio MCP server (`wx-db mcp`) with talker allowlist, token budget truncation, and regex redaction (SMS codes, IDs, bank cards, API keys), plus `VACUUM INTO` online backup (`wx-db backup`).

## 2. Verification Results

- **macOS (`aarch64-apple-darwin`, `rustc 1.100.1`)**:
  - `RUSTFLAGS="-D warnings" cargo test --workspace` — **0 warnings, 63/63 tests passed**.
  - `plutil -lint deploy/launchd/*.plist` — **OK**.
  - `web/index.html` — `<script>` passed `node --check`; **0** occurrences of `innerHTML` / `eval` / unsafe DOM APIs.
  - Local WeChat `4.2.1` read-only discovery (`wx-db inspect-wechat`) verified against the live account directory (20 encrypted DBs classified accurately).
- **Linux (`test-env`, `x86_64-unknown-linux-gnu`)**:
  - `cargo test --workspace` — **62/62 tests passed** (pre-enrichment test; full Linux suite including `inotify` watcher green); `RUSTFLAGS="-D warnings" cargo build --bin wx-db` — **0 warnings**; release binary `21 MB`.
  - Live cross-machine two-stage E2E test verified: macOS `wx-db collector` → SSH tunnel → Linux `wx-db serve` (TCP + `0600` Unix socket + Bearer auth + DNS Rebinding `403` check + Tantivy CJK search & highlight). All temporary files on `test-env` cleaned (`test-env 100% clean`).

## 3. Remaining Items & Blockers

No blocking bugs exist; `main` is green and usable today. Optional follow-up enhancements for future sessions:

1. **Live Real-Key Verification on Personal WeChat `4.2.1` Data** (user action required — key kept private by user):
   - Run `wx-db key set`, `wx-db verify-decrypt`, and `wx-db sync` against the real `message_0.db` and `biz_message_0.db` to confirm all real-world XML templates and `Msg_<md5>` columns on WeChat `4.2.1`; collect any DLQ hits into new anonymized Golden Fixtures.
2. **External Local Embedding HTTP Client**:
   - `ExternalEmbeddingConfig` (`ollama_bge_small_zh` / `ollama_bge_m3`) is defined in `crates/wx-search/src/semantic.rs`; wire an optional HTTP client implementation of `EmbeddingProvider` so users can upgrade from the built-in `LocalCharNgramEmbedder` to `bge-small-zh-v1.5` / `bge-m3` via Ollama or llama.cpp.
3. **Apache Parquet Export**:
   - Beancount and CSV exports are complete; Parquet columnar export (`GET /api/export/parquet` and `wx-db export --format parquet`) remains to be implemented if DuckDB/Polars analytics export is needed.
4. **Thin SwiftUI macOS Menu Bar App (Phase 4 Polish)**:
   - Optional native menu bar wrapper around `wx-db standalone` / `wx-db collector` (currently served cleanly via `launchd` + Web UI).

## 4. How to Continue in the Next Session

```bash
export PATH="$HOME/.cargo/bin:$PATH"
git pull --ff-only

# Verify clean build & test suite
RUSTFLAGS="-D warnings" cargo test --workspace

# Build release binary for real-key personal trial
cargo build --release --bin wx-db

# Configure your private 64-hex WeChat key and run initial sync
./target/release/wx-db inspect-wechat
./target/release/wx-db key set --account <ACCOUNT_WXID> --hex <64_HEX_KEY>
./target/release/wx-db verify-decrypt --account <ACCOUNT_WXID> \
  --db ~/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<DIR>/db_storage/session/session.db
./target/release/wx-db sync --account <ACCOUNT_WXID>
./target/release/wx-db build-semantic --account <ACCOUNT_WXID>
./target/release/wx-db standalone --account <ACCOUNT_WXID> --bind 127.0.0.1:8787
```
