# wx-db · Personal Archive Architecture

**Target design · 2026-12-15 · Single-owner, no-HA, pre-release**

Ten years from now, the owner should be able to open an old WeChat message in context, play a voice note, view an original photo, read a deleted official-account article, or inspect a billing CSV — even if WeChat, the original Mac, or `wx-db` itself is gone.

This document replaces the earlier event-sourced V2 architecture (`Archive` + `Catalog`, 23-table Journal, custom encrypted repository, and always-on `owner` daemon) with a minimal, direct-state architecture designed strictly for **one trusted owner** with **no high-availability requirement**.

> **Companion specifications:**
> - [WeChat 4.2.1 Read-Only Capture & Decryption](docs/wechat-source.md)
> - [Search, Contacts, Media Transcoding & Optional AI Enrichment](docs/search-and-media.md)
> - [Article Offline Capture, Restic Backups, True Deletion & Operations](docs/articles-and-ops.md)

---

## 1. Core Design Decisions

| Area | Decision | Rationale |
|---|---|---|
| **Scope** | Collect all three domains (**chat + media**, **official-account articles**, **WeChat Pay statements**); enable reader/analytics views on demand. | Article links decay rapidly (404 / deletion), so capture comes first; heavy billing reconciliation stays frozen in an optional `wx-ledger` crate with zero runtime overhead during collection. |
| **Authority** | Single normalized SQLite database (`archive.db`) + immutable content-addressed originals (`objects/<xx>/<sha256>`). | Eliminates dual-database replay (`Archive` + `Catalog`, 4.5× space overhead). Ten years from now, any SQLite browser can read `archive.db` directly without replay code. |
| **Merge Model** | Idempotent **monotonic upsert** — no version chains, no event sourcing, no per-key causal conflict scheduler. | WeChat messages are recalled, not edited. Monotonic rules prevent data loss (e.g., preserving recalled text, upgrading thumbnails to originals, protecting completed articles from later 404s). |
| **Deletion** | First-class true deletion (`purge-blob` and `purge-record`) + optional one-way SHA-256 `purge_blocklist`. | Over a decade, owners need a legitimate way to remove accidentally imported sensitive files or oversized junk videos without triggering false corruption alarms or re-import ("resurrection"). |
| **Process Model** | **Zero always-on write daemons** on Mac or Linux. Single global `write.lock` (`flock`) coordinates short-lived CLIs. | Removes `owner`, three Unix sockets, 6-component supervision, SIGHUP hot rebuilds, and reader quotas. Only an optional read-only `wx-db web` server stays running when desired. |
| **Sync** | Stateless Mac temp decryption + plain file buffer (`state.json` + transient `outbox/` + `staged/`) + **`rsync` + `ssh wx-db ingest`**. | Eliminates Mac-side SQLite, custom binary chunked transfer, bidirectional handshakes, and retention policies. Steady-state Mac buffer is 0 bytes while online. |
| **Search** | One unified **Tantivy** index (reusing the proven Chinese/mixed-script analyzer and collectors) + ~80-line in-memory pinyin contact lookup. | Fast (<30 ms) exact Chinese search and per-room facets at 1M+ messages without maintaining three separate Tantivy indexes. |
| **Backup** | Native **Restic** over a brief `wx-db snapshot` of `archive.db` + immutable `objects/`, orchestrated by a ~40-line shell script. | Retires ~3,000 lines of custom `age` repository code, custom manifests, and standalone Python bundle readers. Known corrupt blobs are recorded and excluded so they never block fresh backups. |

---

## 2. System Topology

```mermaid
flowchart LR
    subgraph Mac["Mac Collector (launchd every 2-5 min, exit when done)"]
        WX["WeChat Local Files\n(Read-Only)"] -->|"APFS clonefile +\nstateless temp decrypt"| EXT["wx-db wechat collect\n(.dat / WXGF / SILK decode)"]
        EXT --> BUF["Plain File Spool\nstate.json + outbox/*.jsonl\n+ staged/xx/sha256"]
    end

    subgraph Sync["SSH Transport (Idempotent)"]
        BUF -->|"1. rsync --size-only --partial-dir=.rsync-partial\n--compare-dest=../objects/"| INC["Linux: incoming/"]
        BUF -->|"2. ssh linux wx-db ingest < batch.jsonl"| ING["Linux: wx-db ingest"]
    end

    subgraph Linux["Linux Primary (single write.lock, no write daemon)"]
        INC -->|"Verify SHA-256\natomic move"| OBJ["objects/xx/sha256\n(Immutable originals)"]
        ING --> DB["archive.db\n(Direct-readable SQLite WAL)"]
        ING -->|"Incremental index_dirty"| IDX["views/tantivy\n(Unified full-text index)"]
        DB -->|"Pending article URLs"| FET["systemd timer:\nwx-db fetch-articles"]
        FET --> DB & OBJ
        MHTML["Manual .mhtml / CSV\nimport"] --> DB & OBJ
        DB & OBJ -->|"systemd timer:\nwx-db snapshot + restic"| RST["Restic Encrypted Backup\n+ curl webhook alert"]
        WEB["wx-db web\n(Optional read-only loopback UI)"] -.->|"Read-only WAL +\nlazy views/derivatives"| DB & OBJ & IDX
    end
```

**Standalone single-Mac mode:** when no separate Linux host is used, `wx-db wechat collect` writes directly into the local `archive.db` and `objects/` via the exact same monotonic upsert path, skipping `outbox/` and `rsync`/SSH.

---

## 3. On-Disk Layout

### Linux Primary Root (`<archive_root>/`)

```text
<archive_root>/
├── archive.db                 # Portable authoritative SQLite database (backed up via snapshot)
├── objects/                   # Immutable content-addressed originals (backed up by Restic)
│   └── <ab>/<sha256>          # Standard decoded formats (JPG/PNG/WebP/MP4/SILK/HTML/MHTML/CSV)
├── incoming/                  # Transient rsync landing directory (never backed up)
├── views/                     # 100% rebuildable local caches (never backed up)
│   ├── tantivy -> tantivy-<ts>/  # Symlink to active unified Tantivy index (atomic swap)
│   └── derivatives/           # Lazy playable transcodes (<ab>/<sha256>.ogg | .webp)
├── local_state.json           # Tiny host-local state: last verify/backup status, known corrupt list
└── write.lock                 # Single POSIX flock serializing all mutating CLI commands
```

### Mac Collector State (`~/Library/Application Support/wx-db/`)

```text
~/Library/Application Support/wx-db/
├── state.json                 # Per-shard scan cursors + 30-day pending thumb->original upgrade list
├── outbox/                    # Transient *.jsonl batches while Linux is unreachable (0 files when online)
├── staged/                    # Transient decoded blobs awaiting rsync (0 files when online)
└── collect.lock               # Prevents overlapping launchd runs
```

**Zero persistent plaintext WeChat database copies:** Mac decryption writes only into a private temporary directory and deletes it immediately after each scan finishes.

---

## 4. `archive.db` Schema & Monotonic Merge Rules

`archive.db` is 100% portable and contains **8 domain tables** plus **3 minimal housekeeping tables** (`meta`, `purge_blocklist`, `index_dirty`). No host paths, scrub cursors, transfer offsets, or lock state live in `archive.db`.

### 4.1 Schema (SQLite `STRICT`, WAL Mode)

```sql
-- Housekeeping: archive identity
CREATE TABLE meta (
    singleton   INTEGER PRIMARY KEY CHECK (singleton = 1),
    archive_uid TEXT NOT NULL,
    account     TEXT NOT NULL,
    schema_ver  INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL
) STRICT;

-- 1. Content-addressed original files + optional inline AI enrichments
CREATE TABLE blobs (
    sha256                  TEXT PRIMARY KEY,       -- 64-char lowercase hex
    bytes                   INTEGER NOT NULL CHECK (bytes >= 0),
    mime                    TEXT,
    media_kind              TEXT,                   -- image | video | audio | file | html | mhtml | csv
    status                  TEXT NOT NULL DEFAULT 'missing'
                            CHECK (status IN ('missing', 'present', 'purged')),
    ocr_text                TEXT,                   -- Latest OCR text (optional)
    transcript_text         TEXT,                   -- Latest speech transcript (optional)
    transcript_segments_json TEXT,                  -- Timed segments [{start_ms, end_ms, text}]
    enrich_model            TEXT,
    first_seen_ms           INTEGER NOT NULL,
    purged_ms               INTEGER,
    purge_reason            TEXT
) STRICT;

-- 2. Unified contacts & conversations (people, groups, official/service accounts)
CREATE TABLE contacts (
    handle        TEXT PRIMARY KEY,                 -- WeChat username / chatroom ID / gh_xxx
    kind          TEXT NOT NULL DEFAULT 'person'
                  CHECK (kind IN ('person', 'group', 'biz', 'service')),
    alias_id      TEXT,                             -- Human-readable WeChat ID
    nickname      TEXT,
    remark        TEXT,
    avatar_sha256 TEXT REFERENCES blobs(sha256),
    raw_json      TEXT,
    updated_ms    INTEGER NOT NULL
) STRICT;

-- 3. Append-only historical aliases & group nicknames for 10-year name search
CREATE TABLE contact_aliases (
    handle        TEXT NOT NULL,
    room_id       TEXT NOT NULL DEFAULT '',         -- '' = global alias/remark, non-empty = room nickname
    name          TEXT NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    PRIMARY KEY (handle, room_id, name)
) STRICT, WITHOUT ROWID;

-- 4. Logical WeChat messages (direct-readable; raw_json retains original capture)
CREATE TABLE messages (
    id             INTEGER PRIMARY KEY,             -- Compact surrogate ID for Tantivy & relations
    msg_key        TEXT NOT NULL UNIQUE,            -- 'srv:<room>:<server_id>' or 'loc:<batch>:<room>:<local_id>'
    source_key     TEXT,                            -- Optional '<batch>:<room>:<local_id>' for late server_id backfill
    room_id        TEXT NOT NULL,
    sender         TEXT NOT NULL,
    server_id      INTEGER,
    msg_type       INTEGER NOT NULL,
    sub_type       INTEGER NOT NULL DEFAULT 0,
    sent_ts        INTEGER NOT NULL,                -- Unix seconds
    sort_seq       INTEGER NOT NULL,                -- Conversation sort order
    outgoing       INTEGER NOT NULL DEFAULT 0,
    recalled       INTEGER NOT NULL DEFAULT 0,
    text           TEXT NOT NULL DEFAULT '',
    reply_to_key   TEXT,
    forwarded_json TEXT,                            -- Recursive forwarded-record tree if present
    note           TEXT,                            -- Owner annotation
    tags_json      TEXT,                            -- Owner tags JSON array
    raw_json       TEXT NOT NULL,                   -- Original payload/XML for future re-parsing
    updated_ms     INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_messages_timeline ON messages (room_id, sent_ts, sort_seq, id);
CREATE INDEX idx_messages_server   ON messages (room_id, server_id) WHERE server_id IS NOT NULL;
CREATE UNIQUE INDEX idx_messages_source ON messages (source_key) WHERE source_key IS NOT NULL;

-- 5. Per-slot message attachments (supports thumb -> original upgrade & forwarded slots)
CREATE TABLE message_attachments (
    message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    slot         TEXT NOT NULL,                     -- 'main' | 'fwd:0:img:1' | ...
    role         TEXT NOT NULL,                     -- image | video | voice | file | sticker | cover
    quality      TEXT NOT NULL DEFAULT 'none'
                 CHECK (quality IN ('none', 'thumb', 'original')),
    blob_sha256  TEXT REFERENCES blobs(sha256),
    thumb_sha256 TEXT REFERENCES blobs(sha256),
    filename     TEXT,
    duration_ms  INTEGER,
    width        INTEGER,
    height       INTEGER,
    PRIMARY KEY (message_id, slot)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_att_blob ON message_attachments (blob_sha256) WHERE blob_sha256 IS NOT NULL;

-- 6. Deduplicated official-account articles & offline capture state
CREATE TABLE articles (
    id             INTEGER PRIMARY KEY,
    canonical_key  TEXT NOT NULL UNIQUE,            -- Normalized (__biz, mid, idx) or URL hash
    publisher_id   TEXT NOT NULL,
    publisher_name TEXT,
    title          TEXT,
    author         TEXT,
    published_ts   INTEGER,
    canonical_url  TEXT NOT NULL,
    capture_state  TEXT NOT NULL DEFAULT 'pending'
                   CHECK (capture_state IN ('pending', 'partial', 'complete', 'blocked', 'deleted', 'failed')),
    html_sha256    TEXT REFERENCES blobs(sha256),   -- Raw HTML or MHTML container in objects/
    body_text      TEXT NOT NULL DEFAULT '',        -- Clean extracted text for search
    assets_json    TEXT,                            -- {"image_url": "sha256", ...}
    note           TEXT,
    tags_json      TEXT,
    captured_ms    INTEGER,
    updated_ms     INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_articles_state ON articles (capture_state, updated_ms);

-- 7. Links between observed pushes/chat shares (messages) and canonical articles
CREATE TABLE article_refs (
    article_id INTEGER NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    item_index INTEGER NOT NULL DEFAULT 0,          -- Position inside a multi-item push card
    PRIMARY KEY (article_id, message_id, item_index)
) STRICT, WITHOUT ROWID;

-- 8. Raw billing CSV archives (consumed on demand by optional wx-ledger)
CREATE TABLE statements (
    id           INTEGER PRIMARY KEY,
    blob_sha256  TEXT NOT NULL UNIQUE REFERENCES blobs(sha256),
    source       TEXT NOT NULL,                     -- wechat_pay_csv | alipay_csv | ...
    period_start INTEGER,
    period_end   INTEGER,
    filename     TEXT,
    imported_ms  INTEGER NOT NULL,
    note         TEXT
) STRICT;

-- Housekeeping: optional one-way hash blocklist so purged items never re-import on rescan
CREATE TABLE purge_blocklist (
    entity_kind TEXT NOT NULL,                      -- message | article | blob
    key_hash    TEXT NOT NULL,                      -- SHA-256 of msg_key / canonical_key / sha256
    purged_ms   INTEGER NOT NULL,
    PRIMARY KEY (entity_kind, key_hash)
) STRICT, WITHOUT ROWID;

-- Housekeeping: incremental Tantivy update queue (drained after index commit)
CREATE TABLE index_dirty (
    entity_kind TEXT NOT NULL,                      -- message | article
    entity_id   INTEGER NOT NULL,
    op          TEXT NOT NULL CHECK (op IN ('upsert', 'delete')),
    PRIMARY KEY (entity_kind, entity_id)
) STRICT, WITHOUT ROWID;
```

### 4.2 Monotonic Upsert Rules

Every `ingest` and import executes idempotent upserts inside a single SQLite transaction. Good data is never overwritten by degraded data:

| Table | Identity Key | Monotonic Protection |
|---|---|---|
| `messages` | `msg_key` (`srv:<room>:<server_id>` when `server_id > 0`; else `loc:<source_batch>:<room>:<local_id>`), with `source_key` fallback | If `msg_key` misses but `source_key` matches an earlier `loc:` row, upgrade that row's `msg_key` and `server_id` in place instead of inserting a duplicate. `recalled = MAX(old.recalled, new.recalled)`; when an independent recall notice (`msg_type = 10002` with `<revokemsg><newmsgid>`) arrives, also set `recalled = 1` on `(room_id, server_id = newmsgid)` and enqueue `index_dirty`. If existing `text` is non-empty and incoming row is a recall notice or empty, **keep the existing `text`**. Never overwrite owner-authored `note` or `tags_json`. |
| `message_attachments` | `(message_id, slot)` | Strict quality order: `none < thumb < original`. Only replace `blob_sha256` when incoming quality $\ge$ existing quality; a late thumbnail never downgrades an archived original. |
| `contacts` & `contact_aliases` | `handle` / `(handle, room_id, name)` | Overwrite latest non-empty `nickname`, `remark`, `avatar_sha256` in `contacts`; always accumulate every observed non-empty name into `contact_aliases` so old names remain searchable forever. |
| `blobs` | `sha256` | If `status = 'purged'`, refuse re-publication. Otherwise allow only `missing -> present`. |
| `articles` | `canonical_key` | Capture state priority: `pending < failed < blocked/deleted < partial < complete`. Once `complete`, later 404/deleted/captcha fetches **never** overwrite `html_sha256`, `body_text`, or `assets_json`. Manual `.mhtml` import may explicitly force-replace. |
| `purge_blocklist` | `(entity_kind, key_hash)` | Checked before inserting messages, articles, or blobs; matched records are silently skipped so purged data never resurrects during `--since` rescans. |

---

## 5. Sync, Concurrency & Recovery Flow

### 5.1 Two-Step SSH Sync (`rsync` + `ssh wx-db ingest`)

1. **Collect on Mac (`launchd`, every 2–5 min):** snapshot changed WeChat `.db`/`.db-wal` files with APFS `clonefile`, decrypt into a temp directory, extract incremental rows (plus a 10-minute lookback window to catch recalls and `server_id` backfills), decode media into `staged/<xx>/<sha256>`, write a JSONL batch to `outbox/`, and delete the temp plaintext DBs immediately.
2. **Transfer blobs (`rsync`):**
   ```sh
   rsync -a --size-only --partial-dir=.rsync-partial --compare-dest=../objects/ \
     "$STAGED/" "$LINUX_HOST:$ARCHIVE_ROOT/incoming/"
   ```
   Existing blobs in `objects/` are skipped automatically with zero transfer; incomplete uploads stay isolated under `.rsync-partial/` and resume cleanly on reconnect without blocking later transfers or confusing `ingest`.
3. **Ingest records (`ssh wx-db ingest`):**
   ```sh
   ssh -T -o BatchMode=yes "$LINUX_HOST" wx-db --root "$ARCHIVE_ROOT" ingest < "$BATCH"
   ```
   Under `write.lock` (with `PRAGMA foreign_keys = ON`), Linux:
   - Verifies SHA-256 of files referenced in `incoming/` and atomically moves valid blobs into `objects/<xx>/<sha256>` (deleting any `incoming/` files for `purged`/blocklisted hashes and sweeping unreferenced `incoming/` orphans older than 7 days).
   - Runs a single SQLite transaction that upserts all referenced `blobs` placeholders **first** (satisfying foreign keys), then applies monotonic upserts to `contacts`, `messages`, `message_attachments`, `articles`, `article_refs`, and `statements`.
   - Drains `index_dirty` into Tantivy before returning exit code `0`.
4. **Cleanup on Mac:** on exit code `0`, Mac deletes the transmitted `outbox/*.jsonl` and `staged/` files and advances `state.json`. On any non-zero exit (offline, timeout, disk full), Mac keeps the files untouched and retries cleanly on the next tick.
5. **Disaster catch-up after restoring an old Linux backup:** run `wx-db wechat sync --since <last_backup_date>` on Mac; monotonic upsert cleanly replays any missing messages and media without duplicate state machines.

### 5.2 Concurrency & Web UI

- **Single `write.lock`:** every mutating CLI (`ingest`, `fetch-articles`, `import-html`, `import-csv`, `enrich`, `purge-*`, `rebuild`, `repair`, `snapshot`) acquires `write.lock` via blocking `flock`.
- **Optional `wx-db web`:** opens `archive.db` read-only in SQLite WAL mode and reads Tantivy searchers (reloading on demand). Adding a note/tag or confirming a purge in the UI briefly takes `write.lock` for milliseconds.
- **No frontend build chain:** `wx-db web` serves embedded HTML templates and minimal vanilla JS from the single Rust binary (unified global search, room facets, infinite-scroll context view, recalled badges, collapsible forwarded records, lazy SILK→Opus voice playback with clickable timed transcripts, offline article reader with drag-and-drop `.mhtml` completion, and a minimal 4-item health badge).

---

## 6. Codebase Structure & Refactoring Plan

The project remains **one main Rust binary crate** organized into clean modules, with the existing billing analytics frozen in an optional workspace member (`crates/wx-ledger/`) so it compiles and runs only when explicitly needed.

### Target Module Map

```text
src/
├── main.rs            # Thin CLI: ingest, snapshot, verify, repair, purge-*, search, rebuild, web, wechat, fetch-articles, enrich
├── db.rs              # 11-table archive.db, write.lock, monotonic upserts, purge & blocklist
├── objects.rs         # Content-addressed objects/, incoming/ SHA-256 verification, verify & repair
├── search.rs          # Thin Tantivy wrapper draining index_dirty (unified messages + articles)
├── lexical/           # REUSED: mixed-clause-v1 Chinese analyzer, collectors, highlighting
├── contacts.rs        # ~80-line in-memory pinyin + alias lookup (replaces 2,544-line Tantivy contacts)
├── wechat/            # NEW: macOS 4.2.1 APFS clonefile, stateless pure-Rust decrypt, 4-way extract, .dat/WXGF/SILK decode
├── articles/          # REUSED + NEW: ~150-line push XML extractor, polite HTTP fetcher, body.rs, mhtml.rs
├── media.rs           # REUSED + NEW: media_http.rs Range streaming + lazy SILK->Opus / WXGF->WebP derivatives
├── enrich.rs          # NEW: decoupled external CLI/HTTP runner for OCR (Vision/PaddleOCR) and whisper.cpp
└── web.rs             # Embedded HTML/JS local reader (read-only WAL + notes/tags/purge)
crates/
└── wx-ledger/         # FROZEN OPTIONAL: existing CSV/money/reconcile/export finance engine
```

### Existing 41.7k-Line Codebase Disposition

- **Reuse directly (~6,200 lines):** `src/lexical/{analyzer,collector,schema}.rs`, `src/article/{body,preflight}.rs`, `src/mhtml.rs`, `src/media_http.rs`, plus `src/ledger/*` frozen inside `crates/wx-ledger/`.
- **Retire (~19,500 lines):** 23-table `src/journal*`, custom backup `src/protection*` & `src/protected*`, dual-DB `src/catalog*` & `src/model.rs` & `src/publication*`, daemon `src/owner*` & `src/relay.rs` & `src/inbox.rs` & `src/web/readers.rs`, Tantivy `src/contacts*`, `src/snapshots*`, `src/push/*` (replaced by ~150-line extractor), and `age`/`hmac` dependencies.
- **Rewrite slim + add missing core (~5,500–6,500 lines):** `db.rs`, `objects.rs`, `search.rs`, `contacts.rs`, `web.rs`, `main.rs`, plus the three previously missing production capabilities: `wechat/`, `articles/fetch.rs`, and `enrich.rs` + ~40-line Restic backup/alert shell script.

### Delivery Sequence

1. **Phase 1 — Minimal Core & Search:** implement the new `archive.db` schema, monotonic `ingest`, `objects/` verification/repair, `purge-*`, unified Tantivy wrapper (reusing `src/lexical/*`), ~80-line in-memory contact search, and `snapshot`. Move `src/ledger/*` into `crates/wx-ledger/`.
2. **Phase 2 — WeChat 4.2.1 Mac Collector & Sync:** implement `src/wechat/*` (`wx-db wechat doctor`, stateless temp decryption, 4-way extraction, media decoding, `thumb -> original` upgrade tracking, and `rsync` + `ssh ingest` sync).
3. **Phase 3 — Official-Account Offline Solidification:** implement `wx-db fetch-articles` (allowlisted polite fetcher + `body.rs` anti-captcha filtering + partial image retry) and wire up `mhtml.rs` manual completion.
4. **Phase 4 — Reader, Media Playback, Restic Ops & Optional Enrichment:** deliver the lean `wx-db web` reader, lazy SILK→Opus / WXGF→WebP transcoding, ~40-line Restic backup + webhook alert script, and `wx-db enrich` for OCR/Whisper.
