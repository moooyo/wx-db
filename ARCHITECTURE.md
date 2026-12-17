# wx-db Architecture

`wx-db` is a local-first, single-owner personal WeChat archive designed for decades-long durability, offline readability, and operational simplicity.

It archives three personal domains under a single normalized SQLite database (`archive.db`) and content-addressed blob store (`objects/`):

1. **WeChat Chats, Media, Social Graph & Moments** — collected read-only from macOS WeChat 4.2.1 (`message_*.db`, `biz_message_*.db`, `media_*.db`, `contact.db`, `head_image.db`, `session.db`, `emoticon.db`, `general.db`, `sns.db`, `solitaire.db`, `hardlink.db`, and decoded `msg/` + `cache/` media).
2. **Official-Account Articles** — discovered from pushes, chat shares, and Moments; solidified into fully offline HTML + local image blobs, with manual `.mhtml` fallback for captcha-gated posts.
3. **WeChat Pay Statements** — archived as immutable original CSV blobs in `objects/` and `statements`, with multi-currency settlement and Beancount/CSV export isolated in the optional workspace crate `crates/wx-ledger` (`--features ledger`).

---

## 1. Design Principles & Invariants

- **Single authoritative SQLite database**: `archive.db` runs in `WAL` mode with `PRAGMA foreign_keys = ON`, `PRAGMA synchronous = FULL`, `PRAGMA wal_autocheckpoint = 4000` (coalescing WAL checkpoints to curb write amplification), and `STRICT` tables. Sync commits verify object durability first, then sync the WAL for the existing batch transaction before returning success. This relies on the filesystem and storage honoring sync requests. There is no event log, version-chain table, or dual-database catalog.
- **Single-Writer Actor, read pool & global `write.lock`**: `wx-db web` runs an in-process Single-Writer Actor thread that serializes all HTTPS sync commits and Web UI mutations on a warm `ArchiveDb` connection across bursts, releasing POSIX `write.lock` after brief idleness (200 ms). All read endpoints share a bounded SQLite read connection pool (`READ_POOL_SIZE = 6`, `SQLITE_OPEN_READ_ONLY` + `PRAGMA query_only = ON`) so connections stay warm without open/close churn or forcing premature WAL checkpoints. Offline maintenance CLIs (`verify`, `fetch-articles`, `fetch-emoticons`, `enrich`) use a lock-free three-phase pattern (short read-only snapshot -> lock-free I/O & batched object sync -> brief `write.lock` commit) so background jobs never stall live sync or Web reads.
- **Monotonic idempotent merge**: Re-running collection or re-delivering an outbox batch never duplicates records, never erases recalled message text, never downgrades an original attachment to a thumbnail, and never overwrites a `complete` article with a later 404/deleted/captcha page.
- **First-class true deletion**: `purge-blob` and `purge-record` physically erase bytes and search entries, verify all reference sites before unlinking shared blobs, and optionally record one-way SHA-256 hashes in `purge_blocklist` so deleted items cannot resurrect on future scans.
- **Strictly offline reading**: `wx-db web` serves every image, avatar, sticker, voice clip, video, and article illustration from local `/blob/<sha256>` with MIME allowlisting and `X-Content-Type-Options: nosniff`. No external image hotlinking is performed during reading.
- **Zero AI runtime inside the core binary**: OCR and speech transcription are decoupled via `wx-db enrich` calling either a local CLI (`--cmd`) or an internal HTTP sidecar (`wx-db-enrich`).

---

## 2. Deployment Topology

```mermaid
flowchart LR
    subgraph Mac["macOS Workstation (WeChat 4.2.1)"]
        WX["WeChat db_storage/ + msg/ + cache/"]
        KC["macOS Keychain (DB key + WX_DB_SYNC_TOKEN)"]
        WATCH["wx-db wechat watch (FSEvents WAL + merged catch-up sync)"]
        SYNC["wx-db wechat sync (on-demand / fallback)"]
        MEM["MemorySpool (64 MiB RAM, dedup before spillover)"]
        DISK["Disk Spool (outbox/*.jsonl + staged/, outage/overflow only)"]
        WX -->|Pure-RAM WalDbReader decrypt| WATCH
        WX -->|Pure-RAM incremental scan| SYNC
        KC --> WATCH
        KC --> SYNC
        WATCH --> MEM
        MEM -.->|>=64MiB / 60s outage / offline recall / SIGTERM| DISK
        SYNC -.->|>64MiB backfill or offline| DISK
    end

    subgraph Linux["Linux Archive Host (Docker)"]
        API["wx-db web (:8787, HTTP/2 Axum)<br/>/api/sync/* (WX_DB_SYNC_TOKEN)<br/>/api/* & /blob/* (WX_DB_API_TOKEN)<br/>SQLite ReadPool (6 RO conns)"]
        UP["incoming/uploads/*.part<br/>(Resumable 8 MiB chunks)"]
        WA["Single-Writer Actor<br/>(warm write.lock, 200ms idle release)<br/>Coalesced Tantivy flush (45s / 200 dirty)"]
        DB["archive.db (SQLite STRICT WAL<br/>wal_autocheckpoint=4000)"]
        OBJ["objects/<xx>/<sha256><br/>(Batched syncfs durability)"]
        IDX["views/tantivy -> tantivy-<generation>/"]
        DER["views/derivatives/ (Opus, WebP)"]
        AI["wx-db-enrich sidecar (:8788, internal)<br/>HTTP/1.1 keep-alive · whisper.cpp + RapidOCR"]
        BAK["Restic Encrypted Backup<br/>(stdin DB stream + stable objects/)"]

        API -->|missing check / PUT / chunked| UP
        UP -->|SHA-256 verified batch install| OBJ
        API -->|atomic batch commit| WA
        WA --> DB
        WA -.->|coalesced 1-thread 15MiB writer| IDX
        DB --> API
        OBJ --> API
        IDX --> API
        DER --> API
        OBJ -->|silk-v3-decoder / ffmpeg| DER
        DB -.->|lock-free 3-phase wx-db enrich| AI
        DB -->|wx-db snapshot - --stdin| BAK
        OBJ -->|stable path stat() parent match| BAK
    end

    MEM -->|"HTTPS/2: /blobs/missing + /ingest-stream"| API
    SYNC -->|"HTTPS/2: /blobs/missing + /ingest-stream"| API
    DISK -->|"HTTPS/2: /blobs/missing + PUT / chunked + /batch"| API
```

Mac-to-Linux HTTPS/2 delivery keeps the online message queue in RAM and retries batches that are not acknowledged:

1. **Deduplication-Before-Spillover & Blob Upload**: Clients query `POST /api/sync/blobs/missing` with candidate SHA-256 digests before uploading or spilling to disk so already-archived blobs are dropped in RAM and never retransmitted or written locally. Small missing blobs (`<= 16 MiB` total) inline directly into `POST /api/sync/ingest-stream`; larger blobs (`> 16 MiB`) automatically switch to resumable 8 MiB chunked uploads (`POST /api/sync/uploads` -> `PATCH` with `X-Upload-Offset` & `X-Chunk-Sha256` -> `POST .../complete`).
2. **Batched Object Persistence & Atomic Record Commit**: `POST /api/sync/ingest-stream` (framed `B / R / E` binary stream) stages verified blobs privately outside `write.lock` and does not install their final paths until the complete `E\n` terminator is accepted. `BatchSyncTracker` confirms these objects before handing the records to the Single-Writer Actor, using a single `syncfs(2)` durability barrier on Linux when the batch spans multiple shards or has at least four files. `POST /api/sync/batch` (JSONL with optional Zstd compression) may reuse previously uploaded objects; an unregistered object is synced before its path is treated as present. The actor commits SQLite, records the pending append range and individual mutations for coalesced Tantivy flushing, and refreshes Web read caches. Local disk spool batches are deleted only after HTTP `200 OK`.

---

## 3. On-Disk Directory Layout

```text
/data/wx-db/
├── archive.db                 # Single authoritative SQLite database (STRICT, WAL)
├── local_state.json           # Host-local verify/backup timestamps, corrupt_blobs, enrich_attempts
├── write.lock                 # Single POSIX exclusive lock for all write CLIs
├── objects/<xx>/<sha256>      # Immutable content-addressed original blobs (mode 0444)
├── incoming/uploads/<sha256>.part # Transient resumable chunked uploads (orphans > 7d swept automatically)
├── models/                    # Persisted local AI weights (e.g. ggml-small-q5_1.bin)
└── views/
    ├── tantivy -> tantivy-<generation>/  # Active symlink swapped atomically on rebuild
    │   └── messages/                    # Chat + OCR + transcript + forwarded text
    ├── rebuild.lock                     # Exclusive lease for a staged generation
    └── derivatives/<xx>/<sha256>.{ogg,webp}  # Lazy singleflight playable cache (disposable)
```

---

## 4. `archive.db` Schema

All tables use SQLite `STRICT` typing and foreign keys referencing `blobs(sha256)`. Existing archives are upgraded non-destructively in place via `ensure_extensions()` on read-write open.

### Core, Blobs & Housekeeping
- `meta` — singleton archive identity (`archive_uid`, `account`, `schema_ver`, `created_ms`).
- `blobs` — content-addressed object inventory (`sha256`, `bytes`, `mime`, `media_kind`, `status` in `missing | present | purged`, `ocr_text`, `transcript_text`, `transcript_segments_json`, `enrich_model`, `first_seen_ms`, `purged_ms`, `purge_reason`).
- `purge_blocklist` — one-way SHA-256 anti-resurrection hashes keyed by `(entity_kind, key_hash)`.
- `index_append` — one transactional cursor for newly appended messages, acknowledged only after Tantivy commits.
- `index_dirty` — transactional queue for individual message updates and deletes.
- `entity_tags` — the sole tag store for messages, articles, and Moments. Reads and search indexing use these rows; `tags_json` in API responses is generated on read. Schema v9 leaves obsolete inline tag columns untouched in existing archives to avoid rewriting the message table.

### Contacts, Groups & Sessions
- `contacts` — people, groups, official accounts, and services (`handle`, `kind`, `alias_id`, `nickname`, `remark`, `avatar_sha256`, `announcement`, `announcement_editor`, `announcement_ts`, `owner`, `signature`, `region`, `labels_json`, `extra_json`, `pinned_ts`, `is_hidden`, `draft`, `raw_json`, `updated_ms`).
- `contact_aliases` — append-only historical names and per-room nicknames `(handle, room_id, name, first_seen_ms, last_seen_ms)`.
- `room_members` — full group membership graph `(room_id, member_id, display_name, updated_ms)` indexed by `member_id` for reverse shared-group lookups.
- `friend_requests` — friend verification history from `FMessageTable` (`username`, `req_type`, `ts`, `content`, `is_sender`, `scene`, `remark`, `labels_json`).

### Chat Messages, Media & Structured Records
- `messages` — unified timeline (`id`, `msg_key` unique, `source_key` unique partial, `room_id`, `sender`, `server_id`, `msg_type`, `sub_type`, `sent_ts`, `sort_seq`, `outgoing`, `recalled`, `text`, `reply_to_key`, `forwarded_json`, `note`, `raw_json`, `updated_ms`).
- `message_attachments` — per-message media slots (`message_id`, `slot`, `role`, `quality` in `none | thumb | original`, `blob_sha256`, `thumb_sha256`, `filename`, `duration_ms`, `width`, `height`).
- `transfers` — transfer and red-envelope settlement state from `general.db` (`transfer_id`, `kind`, `room_id`, `payer`, `receiver`, `server_id`, `status_code`, `begin_ts`, `modified_ts`).
- `solitaires` — group solitaire records from `solitaire.db` (`sid`, `room_id`, `title`, `header`, `footer`, `content`, `active_ts`).

### Moments (SNS)
- `moments` — Moments timeline (`id`, `tid` unique, `author`, `posted_ts`, `text`, `location`, `link_title`, `link_url`, `media_json`, `likes_json`, `comments_json`, `note`, `raw_xml`, `updated_ms`).
- `moment_notifications` — likes and comment notifications from `SnsMessage_*` (`local_id` unique, `feed_id`, `notif_type`, `ts`, `from_user`, `from_nick`, `to_user`, `to_nick`, `content`).

### Official-Account Articles
- `articles` — captured and queued articles (`id`, `canonical_key` unique, `publisher_id`, `publisher_name`, `title`, `author`, `published_ts`, `canonical_url`, `capture_state` in `pending | partial | complete | blocked | deleted | failed`, `html_sha256`, `body_text`, `note`, `captured_ms`, `updated_ms`).
- `article_assets` — maps each captured article's asset URLs to content-addressed blobs.
- `article_refs` — many-to-many links between `articles(id)` and the `messages(id)` that pushed or shared them.

### Emoticons & Billing
- `emoticon_packages` — store sticker pack metadata (`package_id`, `name`, `author`, `introduction`, `copyright`, `icon_url`, `panel_url`, `install_ts`).
- `emoticons` — custom favorite, store, and chat-seeded stickers (`md5`, `package_id`, `caption`, `emoticon_type`, `blob_sha256`, `cdn_url`, `thumb_url`, `encrypt_url`, `aes_key`).
- `statements` — archived billing CSV references (`id`, `blob_sha256` unique, `source`, `period_start`, `period_end`, `filename`, `imported_ms`, `note`).

---

## 5. Monotonic Merge & Integrity Rules

- **Late `server_id` backfill**: Messages initially captured without a server ID use `loc:<batch>:<room>:<local_id>` and carry `source_key`. When the server ID arrives on a later tick, the row upgrades in place to `srv:<room>:<server_id>` while preserving its `id`, annotations, and attachments.
- **Recall preservation**: Both in-place recall flags and `msg_type = 10002` `<revokemsg><newmsgid>` notices set `recalled = 1` without overwriting existing non-empty `text`.
- **Attachment quality lattice**: `none < thumb < original`. A thumbnail never downgrades an archived original; pending upgrades on Mac are tracked for 30 days and skip re-decoding unless a higher-quality file appears on disk.
- **Article state protection**: Once `capture_state = 'complete'`, later `deleted`, `blocked`, or `failed` observations cannot overwrite archived HTML or `body_text` unless explicitly forced (`import-html --force`).
- **Article URL deduplication vs. signature preservation**: `canonical_key` normalizes to `mp:<__biz>:<mid>:<idx>` (or `mp:s:<slug>`) for deduplication, while `canonical_url` preserves `sn` and `chksm` query parameters required by `mp.weixin.qq.com` to serve full HTML without `wappoc_appmsgcaptcha` redirects.
- **8-site blob reference counting**: Before physically deleting any blob during `purge-record`, `archive.db` counts references across `message_attachments.blob_sha256`, `message_attachments.thumb_sha256`, `contacts.avatar_sha256`, `emoticons.blob_sha256`, `articles.html_sha256`, `json_each(articles.assets_json)`, `json_each(moments.media_json)`, and `statements.blob_sha256`.

---

## 6. macOS WeChat 4.2.1 Read-Only Collector

The collector never modifies WeChat files, never requires disabling SIP, and never injects into the WeChat process:

1. **Key management**: The user-supplied 64-hex SQLCipher raw key is stored in macOS Keychain (`wx-db.wechat-key`) or `WX_DB_WECHAT_KEY`. The per-account V2 image AES key is auto-discovered from WeChat's `config.ini` (overrideable via `WX_DB_WECHAT_V2_KEY`), and the V2 XOR tail byte is detected by majority vote on JPEG `FF D9` endings in `msg/attach/`.
2. **Pure-RAM SQLCipher decryption**: Production collection performs 100% in-memory SQLCipher 4.x decryption (`PBKDF2-HMAC-SHA512` 256,000 rounds cached per salt in `DerivedKeyCache`, `HMAC-SHA512` page verification, `AES-256-CBC` 4096-byte pages with 80-byte reserve, and in-memory WAL frame overlay) via `WalDbReader` directly or hydrated into a transient in-memory SQLite connection (`Connection::open_in_memory()`). There are zero APFS clones and zero temporary plaintext decryption files written to disk; transient concurrent WAL checkpoint tears are retried automatically.
3. **Event-driven `wechat watch` & merged catch-up sync**: On macOS, `wechat watch` uses FSEvents via `notify` (with `inotify` on Linux and polling fallback) to wake on `-wal` and media writes instead of busy-polling. When `--sync-interval-secs > 0` (default `1800`, configured by `WxDbSync`), the long-lived `watch` daemon executes periodic catch-up sync in-process — reusing its warm `DerivedKeyCache` without spawning redundant `wechat sync` subprocesses — and reports `watch_mode`, `last_catchup_sync_ms`, `catchup_syncs`, and `catchup_error` in JSON status lines. `WxDbSync` schedules fallback syncs via a single sleep directly to `nextSyncDate` (no 1-second background wakeups, preserving macOS App Nap) and deduplicates `@Observable` writes on heartbeats.
4. **Zero steady-state Mac disk writes**: `MemorySpool` holds live records and decoded media blobs in bounded RAM (default 64 MiB) and deduplicates blobs against `/api/sync/blobs/missing` before spillover so steady-state collection performs zero local disk writes; local `outbox/` and `staged/` files are created only on outage timeout, memory cap, offline recall capture, or `SIGTERM`.
5. **Fail-closed schema guard**: Every `Msg_<md5>` table is verified for required columns before scanning; unexpected schema changes abort without advancing cursors.
6. **Media & rich extraction**: Decodes legacy XOR, V1, and V2 `.dat` images, unwraps WXGF containers to HEVC VPS/SPS NAL bitstreams (or embedded JPG/PNG), indexes `msg/{attach,video,file}` + `cache/*/Message/{Bubble,Thumb}` + `hardlink.db` + `media_*.db` SILK voices, and parses rich XML message types (stickers, video channels, mini-programs, links, transfers, red envelopes, locations, contact cards, VoIP, system/pat notices) into readable display text.

---

## 7. Search, Playable Derivatives & Lock-Free Maintenance

### Unified Tantivy Search, Coalesced Flushing & Contacts
- `views/tantivy` is a symlink to `tantivy-<timestamp>/`, containing `messages/`, `articles/`, and `moments/` sub-indexes built on the `mixed-clause-v1` Chinese/mixed-script analyzer (`src/lexical.rs`).
- Supports chronological or relevance ranking, room/sender/date/kind filters, room facets, `--same-image` OCR matching, and exclusion clauses. Search result hydration batches SQLite lookups (`SQL_IN_CHUNK_SIZE = 500`) over the bounded read connection pool.
- **Coalesced incremental flushing**: The web writer publishes pending appends and edits on the `WX_DB_SEARCH_FLUSH_SECS` interval (default 45 seconds), at the 200-record flush threshold, or on shutdown. Routine publishing (`sync_dirty`) uses a single-thread 15 MiB writer and merges only segments with fewer than 32 documents. Larger eligible segments are merged only by explicit maintenance (`compact-index` or the admin flush endpoint), independent of whether new records are pending.
- `wx-db web` holds a read-only `SearchReader` that refreshes periodically and transparently detects atomic symlink swaps after `wx-db rebuild`.
- Contact lookup (`src/contacts.rs`) loads current and historical aliases into an in-memory index supporting literal, full pinyin, and pinyin-initial queries.

### Lazy Media Derivatives
- `GET /blob/<sha256>` inspects file magic bytes and lazily transcodes into `views/derivatives/<xx>/<sha256>.{ogg,webp}` using per-hash singleflight locking:
  - WeChat SILK v3 (`\x02#!SILK_V3` or `#!SILK_V3`) -> strips optional `0x02`, decodes via `silk-v3-decoder -Fs_API 24000`, encodes Ogg Opus via `ffmpeg`.
  - Raw Annex-B HEVC (from WXGF) or HEIC -> decodes via `ffmpeg` (with `-f hevc` for raw HEVC) to WebP.
- `?raw=1` always streams the untouched original blob with full HTTP `Range` (`206 Partial Content`) support.

### Lock-Free Three-Phase Maintenance CLIs & Local AI Enrichment
- `wx-db enrich`, `wx-db fetch-articles`, `wx-db fetch-emoticons`, and `wx-db verify` follow a **lock-free three-phase** execution model so long-running network, hashing, or AI inference jobs never hold `write.lock`:
  1. **Snapshot**: Open `archive.db` read-only (`SQLITE_OPEN_READ_ONLY`) to collect eligible work items and release immediately.
  2. **Lock-free I/O & batched object persistence**: Perform HTTP fetches, SHA-256 verification, or AI sidecar inference without holding `write.lock`. New blobs are staged via `BatchSyncTracker` and made durable in one batch barrier (`syncfs(2)` on Linux for multi-file batches). In `wx-db enrich`, SILK/Ogg audio and raw HEVC/HEIC images are decoded in-memory through `ffmpeg` stdin/stdout pipes (zero temp files) and sent over HTTP/1.1 persistent keep-alive connections.
  3. **Brief commit**: Acquire `write.lock` solely for the final SQLite upsert and `index_dirty` marking.
- The companion Docker sidecar (`ops/enrich-sidecar/`) speaks HTTP/1.1 keep-alive and provides `POST /ocr` via `rapidocr-onnxruntime` (PP-OCRv4 ONNX on CPU, using `cv2.imdecode` to tolerate padded image tails) and `POST /transcribe` via `whisper.cpp` (`whisper-cli` + persisted `ggml-small-q5_1.bin`), exposed only on the internal Docker network.

---

## 8. Integrity, Backups & Security Model

- **Integrity**: `wx-db verify` hashes every `status = 'present'` blob against its SHA-256 filename lock-free (read-only DB scan, no `write.lock` held during hashing) and records any corrupt hash in `local_state.json`. `wx-db repair <file>` parks damaged bytes under `objects/.suspect/` and restores the verified copy.
- **Streaming Restic backups**: `ops/backup-restic.sh` pipes `wx-db snapshot - --corrupt-exclude <file>` directly into `restic backup --stdin --stdin-filename archive.db`. `snapshot_to_writer` briefly truncates/pins the WAL to isolate concurrent writes and streams a consistent SQLite copy directly to stdout with **zero temporary DB disk writes** while writing any known corrupt object paths to the exclude file. It then backs up immutable `$ROOT/objects` at its stable path (tagging `degraded` if exclusions are non-empty) so Restic matches its parent snapshot and skips unchanged blobs via `stat()` instead of re-hashing the entire object store daily.
- **Security model**:
  - `wx-db` is designed for a single owner on loopback (`127.0.0.1:8787`) or behind an authenticating TLS reverse proxy (e.g., Caddy + Tinyauth).
  - `wx-db web` enforces constant-time token authentication **by default** with strict least-privilege separation: `WX_DB_API_TOKEN` (`--token`) protects Web UI `/api/*` and `/blob/*` routes (via `Authorization: Bearer`, `X-API-Token`, or `HttpOnly` cookie), while an independent `WX_DB_SYNC_TOKEN` (`--sync-token`) exclusively authorizes `/api/sync/*` ingestion endpoints (failing closed with `503` when unset). `--no-auth` is reserved for local loopback debugging only; TLS termination is delegated to a reverse proxy such as Caddy.
