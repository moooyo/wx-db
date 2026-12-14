# Research Findings & Lifetime Archive Architecture

This document captures the research findings on [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli) and defines the target architecture for `wx-db`: a **personal lifetime encrypted WeChat archive, financial reconciliation ledger, multimodal hybrid search engine, and Agent-native local data service** on macOS.

---

## 1. Research Findings on `pandorafuture/wx-cli`

### 1.1 How `wx-cli` Works

- **Scope**: macOS (Apple Silicon / `arm64`), WeChat `4.1.7+`.
- **Read-only local access**: `wx-cli` does not speak WeChat's network protocol and does not send or receive messages. It captures the SQLCipher database key at login via an LLDB hook on `CCKeyDerivationPBKDF` (which requires macOS SIP to be disabled for initial key extraction, unless a key is already supplied via `key set`), then reads encrypted local SQLite databases under `db_storage/` in read-only mode.
- **Database coverage**:
  - `wx-cli decrypt` recursively discovers and decrypts all `.db` files under `db_storage/`.
  - The query layer (`wx-db` crate inside `wx-cli`) reads four categories: `contact.db`, `session.db`, numbered message shards (`message_*.db`), and `message_fts.db`.
  - There are no wallet, ledger, card-pack, or coupon-specific tables or query commands in `wx-cli`.

### 1.2 Can It Retrieve Local WeChat Pay Records?

**Partially — only message/notification traces synced to the Mac, not a complete billing ledger.**

- **Available**:
  - **P2P transfers (`msg_type=49, sub_type=2000`)**: Structured parsing extracts `<wcpayinfo>` fields (`amount_desc`, `pay_memo`, `pay_sub_type`) and preserves `raw_xml`.
  - **Red envelopes (`msg_type=49, sub_type=2001/2003`)**: Parses `title` and preserves `raw_xml`, representing the envelope message itself (not claimed/received amount breakdowns).
  - **WeChat Pay official account (`gh_3dfda90e39d6`) & Service Notifications (`notifymessage`)**: Payment receipts, auto-debit alerts, refund notices, and collection notices synced to this Mac's `message_*.db` are queryable and preserve full `raw_xml` (under `AppGeneric` / `Link`) or `raw` text (under `Unknown`).
- **Unavailable**:
  - **Complete WeChat Pay billing history**: Authoritative transaction history is server-side. Transactions occurring while Mac WeChat was offline/not synced, or generating no push notification, do not exist in the local database.
  - **Wallet assets & detailed balances**: Wallet balance, LQT/Lingqiantong, linked bank card details, and complete withdrawal/red-envelope settlement breakdowns.

### 1.3 Can It Retrieve Cards & Offers (卡包) and Instant Discount Coupons (立减金)?

**Effectively no — only scattered notification or chat-card traces.**

- **Unavailable**: Active membership cards, available instant discount coupons (立减金), remaining counts, expiration dates, and redemption status are maintained server-side and are not persisted in Mac desktop WeChat's local SQLite databases.
- **Indirect traces only**: Forwarded card/ticket messages (`msg_type=49, sub_type=16`, labeled `card_ticket` / `[卡券]`) and coupon issuance/expiration/discount deduction notifications synced into WeChat Pay or Service Notifications.

### 1.4 Architectural Role of `wx-cli` in `wx-db`

Rather than running `wx-cli server` as a second long-lived daemon and serializing hundreds of thousands of messages over local HTTP JSON, **`wx-db` downgrades `wx-cli` to a bootstrap key-extraction utility (or reusable read-only Rust crate)**. Once the WeChat SQLCipher key is stored in macOS Keychain, `wx-db`'s single Rust engine reads APFS-cloned snapshots of WeChat's databases directly in-process.

---

## 2. WeChat Pay & Coupon Signal Extraction

### 2.1 Primary Upstream Sources

1. **WeChat Pay official account** (`gh_3dfda90e39d6`) and **Service Notifications** (`notifymessage`): payment vouchers, auto-debit notices, refund notices, collection alerts, and coupon/立减金 notices.
2. **Private & group chat financial messages**: P2P transfers (`msg_type=49, sub_type=2000`), red envelopes (`sub_type=2001/2003`), group split-bill / collection cards, and forwarded card/ticket messages (`sub_type=16`).
3. **Mobile-exported official WeChat billing CSVs**: authoritative server-side backfill that closes Mac offline gaps, supplies exact settled amounts, and provides red-envelope claim amounts that are absent from local chat databases.

### 2.2 XML Structure & Parsing Rules

- **Template messages (primary format)**:
  - Title: `<msg><appmsg><title>` (e.g., `微信支付凭证`, `收款到账通知`, `退款通知`, `扣费凭证`).
  - Headline amount: `<line_content><topline><key><word>` and `<value><word>`.
  - Detail key-value pairs: `<line_content><lines><line>` with `<key><word>` and `<value><word>` (e.g., `收款方`, `付款方式`, `优惠信息`, `商品详情`, `当前状态`). Instant discount coupon deductions typically appear under `优惠信息` / `立减优惠` / `已优惠`.
- **Plain summary fallback**: When `<line_content>` is absent, parse `Key：Value` lines from `<appmsg><des>`.
- **Mandatory parsing safeguards**:
  - Sanitize stray unescaped `&` characters in merchant names before XML parsing.
  - Normalize field-name aliases across transaction variants while keeping the complete `raw_fields_json` map for auditing.
  - Derive transaction kind (`expense`, `income`, `refund`, `internal_transfer`, `investment`) from title and counterparty semantics rather than raw amount sign alone.
  - Deduplicate P2P transfer initiation (`pay_sub_type=1`), acceptance (`pay_sub_type=3`), and refund/expiration events via `<transferid>` inside `raw_xml`.
  - **Versioned pure-function parsers + Dead-Letter Queue (DLQ)**: Every parser carries a `parser_version`. Any payment/notification XML that fails parsing or contains unrecognized structural keys is recorded in `unparsed_notifications` instead of being silently dropped, guaranteeing zero silent ledger loss and full offline replayability when parsers improve.

---

## 3. System Architecture & Runtime Model

### 3.1 Design Positioning: Lifetime Archive vs. Ephemeral Cache

`wx-db` is designed as a **personal lifetime encrypted archive**, not a disposable read cache over the current Mac's WeChat folder:

- **Decoupled from WeChat's storage lifecycle**: Clearing WeChat storage on macOS, migrating to a new Mac, or switching accounts must never erase previously archived messages, recalled message originals, or archived media.
- **Evidence-first & replayable**: Immutable raw payloads (XML, revisions, CSV rows) are stored permanently so that domain views, financial reconciliations, and search indexes can be deterministically rebuilt as parsers evolve.
- **Zero-downtime, zero-lock ingestion**: Ingestion never competes for SQLite file locks with the live WeChat process.
- **Defense in depth**: The archive is encrypted at rest with SQLCipher and protected against OS indexing, cloud backup leakage, and local browser DNS rebinding.

```mermaid
flowchart LR
    wx["WeChat db_storage"] -->|"APFS clonefile snapshot<br/>Read-only SQLCipher"| core["wx-db Rust Core<br/>(Ingest + Reconcile)"]
    csv["Official Billing CSV"] --> core
    core --> raw[("Layer 1: Immutable Evidence<br/>Raw XML / Revisions / CSV / DLQ")]
    raw -->|"Versioned Replay"| canon[("Layer 2: Canonical SQLCipher DB<br/>Messages / Ledger / Contacts / Media CAS")]
    raw -->|"Idle Background Queue"| multi["Multimodal Pipeline<br/>Vision OCR + Whisper + Embeddings"]
    multi --> idx[("Hybrid Index<br/>External FTS5 + Vector Index")]
    canon --> api["Secured Local Service<br/>Unix Socket / Auth HTTP+SSE / MCP"]
    idx --> api
    api --> ui["Embedded Web UI +<br/>macOS Menu Bar App"]
    api --> eco["AI Agents (MCP) /<br/>Beancount / Parquet"]
```

### 3.2 Single Rust Core + Thin macOS Menu Bar Shell

To eliminate multi-runtime maintenance (Python virtualenvs, Node daemons, separate `wx-cli server` processes):

- **Core engine (`wx-db`, single Rust binary)**:
  - Embedded SQLCipher (`rusqlite` / `libsqlcipher`) for both reading WeChat snapshots and writing `archive.db`.
  - Embedded HTTP/SSE server (`axum`) + Unix Domain Socket listener + stdio/socket MCP server.
  - Compiled React + TypeScript + Tailwind Web UI bundled directly into the binary as static assets.
  - Objective-C/Swift FFI shim for macOS-native Vision OCR and Keychain/Touch ID APIs; Metal/CoreML backend for local Whisper and embedding inference.
- **Thin macOS Menu Bar App (SwiftUI)**:
  - Manages `launchd` user agent lifecycle, Keychain key retrieval / Touch ID unlock, macOS sleep/wake notifications (`NSWorkspace.didWakeNotification`), sync health icon, and one-click authenticated launch of the local Web UI.

### 3.3 Lock-Free APFS `clonefile` Snapshot Ingestion

Reading live WeChat SQLCipher databases directly risks WAL lock contention or busy errors while WeChat checkpoints. On macOS APFS:

1. For each target database group (`message_*.db`, `contact.db`, `session.db`), clone the file triple into a private temporary directory on the same APFS volume using `clonefile(2)` (microsecond copy-on-write, zero extra disk blocks).
2. Clone in safe order (`-wal` → `.db` → `-shm` if present), open the cloned snapshot in strict read-only mode, and validate WAL frame checksums / `PRAGMA quick_check(1)` before scanning.
3. If an active WeChat checkpoint caused an inconsistent mid-flight triple, discard the clone and retry with short jittered backoff (typically <50 ms). The live WeChat process is never blocked or locked.

### 3.4 Multi-Account Hard Isolation

Each WeChat account gets an isolated directory tree and its own encryption key in macOS Keychain:

```text
~/Library/Application Support/wx-db/
├── config.toml
├── wx-db.sock                         # chmod 0600, local CLI / MCP socket
└── accounts/
    └── <account_wxid>/
        ├── archive.db                 # SQLCipher encrypted main database
        ├── vectors.db                 # SQLCipher encrypted vector index (or sqlite-vec inside archive.db)
        ├── media/                     # SHA-256 content-addressed media vault
        └── backups/                   # Encrypted online snapshots
```

---

## 4. Three-Layer Data Model (`archive.db`)

All tables live inside a single SQLCipher-encrypted WAL database per account (`PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, `PRAGMA busy_timeout = 5000`), written exclusively by the single-writer `wx-db` core.

### 4.1 Layer 1: Immutable Evidence Layer

Raw inputs are append-only and never overwritten by parser upgrades or upstream revocations.

- **`raw_message_events`**:
  - Captures every distinct version of an upstream message (`raw_id`, `talker`, `source_shard`, `source_local_id`, `server_id`, `sort_seq`, `content_hash`, `raw_payload_blob` / `raw_xml`, `observed_at`).
- **`message_revisions`**:
  - Tracks lifecycle mutations on an existing canonical message (`revision_id`, `message_id`, `raw_id`, `revision_kind`: `initial | server_id_backfill | edited | revoked`, `observed_at`).
  - When a sender recalls a message, WeChat overwrites the local row in place; `wx-db` preserves the original message text in `message_revisions` (and keeps it searchable/viewable with a "Recalled" badge) instead of destroying it.
- **`import_batches` & `raw_csv_rows`**:
  - Stores uploaded official billing CSV metadata (`batch_id`, `filename`, `file_sha256`, `imported_at`, `row_count`) and every raw CSV row as verbatim JSON, enabling idempotent re-imports, auditing, and rollback.
- **`unparsed_notifications` (Dead-Letter Queue)**:
  - Stores any payment, transfer, red-envelope, or coupon notification that failed parsing or exposed unknown XML keys (`dlq_id`, `message_id`, `raw_id`, `parser_version`, `failure_reason`, `unknown_keys_json`, `status`: `pending | resolved | ignored`).

### 4.2 Layer 2: Canonical Domain Layer

#### Metadata & Messaging

- **`db_meta`**: Single-row metadata storing `db_epoch` (UUID regenerated only on destructive rebuild), `schema_version`, `account_wxid`, `active_parser_version`, and `created_at`.
- **`messages`**:
  ```sql
  CREATE TABLE messages (
      id                INTEGER PRIMARY KEY AUTOINCREMENT,
      talker            TEXT NOT NULL,
      source_shard      TEXT NOT NULL,
      source_local_id   INTEGER NOT NULL,
      server_id         INTEGER NOT NULL DEFAULT 0,
      sort_seq          INTEGER NOT NULL,
      create_time       INTEGER NOT NULL,
      sender            TEXT NOT NULL,
      direction         TEXT NOT NULL,              -- 'in' | 'out' | 'system'
      msg_type          INTEGER NOT NULL,
      sub_type          INTEGER NOT NULL DEFAULT 0,
      display_text      TEXT NOT NULL,
      content_json      TEXT,
      latest_raw_id     INTEGER NOT NULL REFERENCES raw_message_events(raw_id),
      content_hash      TEXT NOT NULL,
      revoked_at        INTEGER,                    -- Non-NULL if recalled; original text preserved
      revision_count    INTEGER NOT NULL DEFAULT 1,
      is_hidden_privacy INTEGER NOT NULL DEFAULT 0,
      change_seq        INTEGER NOT NULL,
      UNIQUE (talker, source_shard, source_local_id)
  );

  -- Prevent duplicates when server_id is backfilled from 0 -> real ID, or across Mac migrations
  CREATE UNIQUE INDEX idx_messages_server_id
      ON messages (talker, server_id)
      WHERE server_id > 0;

  CREATE INDEX idx_messages_context
      ON messages (talker, sort_seq, create_time, id);

  CREATE INDEX idx_messages_change_seq
      ON messages (change_seq);
  ```

#### Contacts, Chatrooms & Identity History

- **`contacts`**: Current profile (`user_name`, `alias`, `remark`, `nick_name`, `labels_json`, `avatar_media_id`, `privacy_level`: `normal | hidden | blocked`).
- **`chatroom_members`**: Per-group membership and group-specific display name (`chatroom_id`, `member_wxid`, `room_display_name`, `joined_at`, `left_at`).
- **`contact_alias_history`**: Records historical nicknames, remarks, and group display names (`wxid`, `scope_talker`, `name_kind`, `name_value`, `first_seen_at`, `last_seen_at`) so users can find people by old names they remember.

#### Content-Addressed Media Vault

- **`media_assets`**:
  - `media_id`, `message_id`, `media_kind` (`image | voice | video | file | emoji`), `sha256`, `mime_type`, `byte_size`, `wechat_rel_path`, `cas_rel_path`, `storage_state` (`remote_wechat | cached | archived_cas | missing`), `policy_tier`.
- **`media_enrichments`**:
  - Stores offline multimodal outputs per `sha256` (deduplicated across forwarded media): `enrichment_kind` (`ocr | asr_whisper | doc_text`), `model_version`, `text_content`, `segments_json` (word/sentence timestamps or bounding boxes), `confidence`, `status` (`pending | done | failed`), `updated_at`.

#### Multi-Source Financial Ledger & Reconciliation

To prevent double-counting when notifications, P2P transfer messages, and official CSVs describe the same transaction, raw parsed signals (`financial_observations`) are strictly separated from authoritative transactions (`ledger_transactions`).

- **`financial_observations`**:
  ```sql
  CREATE TABLE financial_observations (
      obs_id             INTEGER PRIMARY KEY AUTOINCREMENT,
      source_type        TEXT NOT NULL,     -- 'wxpay_notify' | 'transfer_msg' | 'red_envelope_msg' | 'official_csv'
      source_ref_id      TEXT NOT NULL,     -- e.g. 'msg:<id>' or 'csv:<batch_id>:<row_no>'
      message_id         INTEGER REFERENCES messages(id),
      csv_row_id         INTEGER REFERENCES raw_csv_rows(row_id),
      parser_version     TEXT NOT NULL,
      external_tx_id     TEXT,              -- Official order ID / <transferid> / merchant order ID
      occurred_at        INTEGER NOT NULL,
      tx_kind            TEXT NOT NULL,     -- 'expense' | 'income' | 'refund' | 'internal_transfer' | 'investment'
      currency           TEXT NOT NULL DEFAULT 'CNY',
      gross_amount_cents INTEGER NOT NULL,  -- Pre-discount amount when known
      net_amount_cents   INTEGER NOT NULL,  -- Actual settled amount
      discount_cents     INTEGER NOT NULL DEFAULT 0,
      counterparty       TEXT,
      counterparty_wxid  TEXT,
      pay_method         TEXT,
      title              TEXT,
      item_desc          TEXT,
      raw_fields_json    TEXT NOT NULL,
      UNIQUE (source_type, source_ref_id)
  );
  ```
- **`ledger_transactions`** (Authoritative Logical Transactions):
  ```sql
  CREATE TABLE ledger_transactions (
      tx_id                  INTEGER PRIMARY KEY AUTOINCREMENT,
      occurred_at            INTEGER NOT NULL,
      tx_kind                TEXT NOT NULL, -- 'expense' | 'income' | 'refund' | 'internal_transfer' | 'investment'
      currency               TEXT NOT NULL DEFAULT 'CNY',
      gross_amount_cents     INTEGER NOT NULL,
      net_amount_cents       INTEGER NOT NULL,
      discount_cents         INTEGER NOT NULL DEFAULT 0,
      base_currency_cents    INTEGER,       -- Optional CNY equivalent for FX transactions
      merchant_normalized    TEXT,
      counterparty_wxid      TEXT,
      pay_method             TEXT,
      title                  TEXT,
      item_desc              TEXT,
      primary_message_id     INTEGER REFERENCES messages(id),
      linked_original_tx_id  INTEGER REFERENCES ledger_transactions(tx_id), -- Refunds link to original expense
      category_id            TEXT,
      tags_json              TEXT,
      reconciliation_status  TEXT NOT NULL, -- 'auto_matched' | 'single_source' | 'needs_review' | 'manual_verified'
      change_seq             INTEGER NOT NULL
  );
  ```
- **`ledger_postings`**:
  - Optional split-leg funding breakdown per transaction (`tx_id`, `account_name` such as `Assets:Bank:CMB`, `Income:Coupons:WeChatInstantDiscount`, `Assets:WeChat:Wallet`, `amount_cents`, `currency`), allowing exact double-entry export to Beancount and clean accounting for combined bank + coupon + wallet payments.
- **`transaction_evidence_links`**:
  - Many-to-many join (`tx_id`, `obs_id`, `match_rule`: `exact_external_id | transfer_id | fuzzy_window | red_envelope_backlink | manual`, `confidence`, `linked_at`), guaranteeing full provenance and zero double-counting.
- **`coupon_events`**:
  - Tracks coupon/立减金 issuance, discount redemption, and expiration (`coupon_event_id`, `event_kind`, `coupon_name`, `issuer`, `discount_cents`, `min_spend_cents`, `expires_at`, `tx_id`, `message_id`, `inference_confidence`).

### 4.3 Layer 3: Ingestion State & Lightweight Change Log

- **`ingest_cursors`**:
  - Per-shard / per-talker state: `source_shard`, `talker`, `last_local_id` (primary watermark), `last_sort_seq`, `hot_window_checked_at`, `last_full_reconcile_at`, `known_row_count`.
- **`change_log`**:
  - Stores **lightweight pointers only** (no full entity JSON duplication, reducing database bloat by 2–3×):
  ```sql
  CREATE TABLE change_log (
      seq         INTEGER PRIMARY KEY AUTOINCREMENT,
      entity_type TEXT NOT NULL,    -- 'message' | 'transaction' | 'coupon' | 'contact' | 'media_enrichment'
      entity_id   TEXT NOT NULL,
      op          TEXT NOT NULL,    -- 'upsert' | 'delete'
      batch_id    TEXT,             -- Groups bulk imports / initial syncs
      created_at  INTEGER NOT NULL
  );

  CREATE INDEX idx_change_log_type_seq
      ON change_log (entity_type, seq);
  ```
  - Readers hydrate full entity payloads via batched `JOIN`s on demand and coalesce consecutive updates to the same `(entity_type, entity_id)` within a page.

---

## 5. Ingestion, Financial Reconciliation & Media Archival

### 5.1 Three-Phase Upstream Ingestion (Zero Missed History, Zero Lost Recalls)

Relying solely on `sort_seq > last_sort_seq` silently misses backfilled mobile chat migrations (whose `sort_seq` is in the past), misses in-place recalls, and duplicates rows when `server_id` transitions from `0` to a server-assigned ID. `wx-db` uses a three-phase sync loop triggered by `FSEvents` (with a 5-minute periodic fallback and immediate wake-from-sleep probe):

1. **Primary Append Scan (`local_id > last_local_id`)**:
   - Captures every newly inserted row in WeChat's local table regardless of whether its `sort_seq` is from today or five years ago (mobile-to-Mac history migration or newly expanded old chatrooms).
   - If an incoming row matches an existing `(talker, server_id)` from an earlier Mac/shard, it merges cleanly rather than duplicating.
2. **Hot-Window Mutation Scan**:
   - After each incremental pass, re-hashes rows within a rolling window (e.g., last 7 days or last 200 rows per active talker) to detect:
     - **`server_id` backfill** (`0` → real ID): updates `messages.server_id` in place and appends a `server_id_backfill` revision.
     - **Message recall / in-place edit**: detects `content_hash` change, marks `messages.revoked_at`, preserves the pre-recall `display_text` and original payload in `message_revisions`, and emits an `upsert` change event.
3. **Low-Frequency Integrity Sweep**:
   - Periodically compares per-table row counts and min/max `local_id` against `ingest_cursors`. If WeChat's local count drops (user cleared WeChat storage), `wx-db` records the event in sync telemetry and **never deletes** archived rows from `archive.db`.

All writes for a sync batch commit inside a single SQLite transaction (`raw_message_events` → `messages` → `search_docs`/`messages_fts` → `financial_observations`/`ledger_transactions` → `change_log` → `ingest_cursors`). Downstream SSE broadcasts fire only after `COMMIT`.

### 5.2 Deterministic Multi-Source Financial Reconciliation

1. **Exact Match**: Link observations sharing an official transaction ID, merchant order ID, or P2P `<transferid>`.
2. **Fuzzy Window Merge**: For observations without shared external IDs (common between WeChat Pay notification XML and official CSV rows), match candidates within:
   - Timestamp delta ≤ ±5 minutes,
   - Same direction/kind (`expense`, `income`, `refund`),
   - Settled `net_amount_cents` matches CSV amount OR `gross_amount_cents - discount_cents` matches CSV amount,
   - Normalized merchant/counterparty similarity above threshold.
   - High-confidence pairs auto-merge (`auto_matched`); ambiguous pairs enter the UI review queue (`needs_review`).
3. **Red-Envelope Back-Linking**: Match official CSV red-envelope income/expense rows against private/group chat red-envelope messages (`sub_type=2001/2003`) by timestamp window and counterparty/chatroom, finally surfacing actual red-envelope amounts right next to the chat context.
4. **Refund Linking & Categorization Rules**: Link refund observations back to their original expense via `linked_original_tx_id` for accurate net-spend reporting, and apply declarative user-editable rules (`rules.toml`) to assign categories and tags while separating `internal_transfer` / `investment` flows from real spending.

### 5.3 Tiered Content-Addressed Media Archival (CAS)

Users select their archive policy per account (overridable per contact/chatroom):

- **`index_only`**: Keep media in WeChat's original storage and decrypt on demand with a bounded LRU cache.
- **`selective_archive` (Default)**: Automatically copy, decrypt/re-encrypt, and SHA-256 deduplicate high-value media into `media/sha256/<aa>/<bb>/<hash>.enc`:
  - All images/files in payment-related contexts or flagged as receipts/invoices,
  - All voice messages (small footprint, high personal value),
  - All documents/PDFs under a configurable size cap (e.g., 50 MB),
  - All media from starred/pinned contacts.
- **`full_archive`**: Archive every synced image, voice note, file, and video into the local CAS vault for complete independence from WeChat storage cleanup.

---

## 6. Multimodal Processing & Hybrid Search Engine

### 6.1 External Content FTS5 (Fixing Contentless Limitations)

Instead of a `content=''` FTS5 table (where `UNINDEXED` columns return `NULL`, `snippet()`/`highlight()` fail, and any tokenizer tweak breaks delete/update consistency), `wx-db` uses an **External Content FTS5** architecture backed by a dedicated `search_docs` table:

```sql
CREATE TABLE search_docs (
    doc_id            INTEGER PRIMARY KEY,   -- 1:1 with messages.id
    fts_tokens        TEXT NOT NULL,         -- Normalized CJK bigrams + unigrams + Latin tokens
    meta_tokens       TEXT NOT NULL,         -- Prefixed filter tokens: '__t_<hash> __m_<type> __ym_<YYYYMM>'
    snippet_text      TEXT NOT NULL,         -- Clean human-readable text (body + OCR + ASR + payment fields)
    talker            TEXT NOT NULL,
    sender            TEXT NOT NULL,
    msg_type          INTEGER NOT NULL,
    create_time       INTEGER NOT NULL,
    is_hidden_privacy INTEGER NOT NULL DEFAULT 0
);

CREATE VIRTUAL TABLE messages_fts USING fts5(
    fts_tokens,
    meta_tokens,
    content='search_docs',
    content_rowid='doc_id',
    tokenize='unicode61 remove_diacritics 2'
);
```

Key improvements:

- **Safe, lossless updates & rebuilds**: Because `fts_tokens` is persisted in `search_docs`, updating a row (e.g., when OCR or Whisper finishes asynchronously) cleanly removes the exact prior tokens via standard FTS5 delete-then-insert triggers or transactional updates.
- **CJK Bigram + Unigram Fallback**:
  - Normalize Traditional ↔ Simplified Chinese, full-width ↔ half-width characters, and case.
  - Index overlapping CJK **bigrams** for multi-character queries (`星巴克` → `星巴 巴克`) to avoid high-frequency single-character positional intersection cliffs at 1M+ messages and restore meaningful BM25 ranking; index single characters only as a fallback column/mode for 1-character queries.
  - Index contact names and historical aliases with Pinyin initials (e.g., `张三` → `zs zhangsan`).
- **Inverted-Index Filter Pushdown**:
  - Encoding talker, message type, privacy flag, and year-month as prefixed tokens in `meta_tokens` (e.g., `meta_tokens:__t_a1b2c3 __m_49`) lets FTS5 intersect keyword postings with talker/type filters directly inside the inverted index before touching row storage.
- **Zero-extension portability**: Still uses only standard built-in `unicode61` so any SQLCipher-capable client can query `archive.db` without custom tokenizer binaries.

### 6.2 Offline Apple Silicon Multimodal Pipeline

A battery- and idle-aware background worker enriches media assets without blocking sync or UI responsiveness:

- **Image OCR (macOS Vision Framework)**: Runs `VNRecognizeTextRequest` (Accurate mode, `zh-Hans`, `zh-Hant`, `en-US`) offline on screenshots, receipts, invoices, delivery slips, and posters.
- **Voice Transcription (Local Whisper via Metal/CoreML)**: Transcribes WeChat SILK/AMR voice notes into timestamped text displayed inline in the context reader and indexed in `search_docs`.
- **Document Extraction**: Extracts text from PDFs, Markdown, plain text, and Office attachments into `media_enrichments`.

Enrichments are keyed by media `sha256`, so forwarded screenshots or repeated files are processed only once.

### 6.3 Conversation Chunking & Hybrid Semantic Retrieval

Individual WeChat messages are often too short ("好", "明天7点", "就去那家") for standalone embeddings:

- **Conversation Chunks (`conversation_chunks`)**: Group adjacent messages within the same `talker` using time-gap boundaries (e.g., 15 minutes of silence), reply/quote chains, and max token windows (with overlap), enriching each chunk with resolved speaker names and OCR/ASR text.
- **Local Vector Index**: Generate embeddings offline using a lightweight multilingual/Chinese model running on Metal/CoreML and store vectors in `sqlite-vec` (inside an encrypted DB).
- **Hybrid Ranking (RRF)**: Execute FTS5 lexical search and vector similarity search in parallel, fuse results using **Reciprocal Rank Fusion (RRF)**, and return source badges (`text`, `ocr`, `voice`, `semantic`, `payment`) alongside highlighted snippets.

### 6.4 Index-Backed Context Window Query

Given an anchor message `(talker, sort_seq, create_time, id)`, retrieve ±N surrounding messages in milliseconds using two index scans over `idx_messages_context (talker, sort_seq, create_time, id)`:

```sql
WITH
before_ctx AS (
    SELECT * FROM messages
    WHERE talker = :talker
      AND (sort_seq, create_time, id) < (:sort_seq, :create_time, :id)
    ORDER BY sort_seq DESC, create_time DESC, id DESC
    LIMIT :before_n
),
after_ctx AS (
    SELECT * FROM messages
    WHERE talker = :talker
      AND (sort_seq, create_time, id) >= (:sort_seq, :create_time, :id)
    ORDER BY sort_seq ASC, create_time ASC, id ASC
    LIMIT :after_n + 1
)
SELECT * FROM (
    SELECT * FROM before_ctx
    UNION ALL
    SELECT * FROM after_ctx
)
ORDER BY sort_seq ASC, create_time ASC, id ASC;
```

Supports optional time-window guards, inline quote-message jump resolution, recalled-original toggle, and inline Whisper transcripts.

---

## 7. Resumable Sync Protocol & Real-Time Delivery

### 7.1 Fixing Filter-Induced Gap Storms & Long-Snapshot WAL Locks

Two subtle bugs in naive `change_log` protocols are explicitly eliminated:

1. **No `seq == last_seq + 1` gap assumption**: When a client subscribes with `types=transaction,coupon`, intervening `message` rows naturally create non-contiguous `seq` numbers. Clients **never** treat `event.seq > last_seq + 1` as a missed event. Instead:
   - The server owns gap detection via a bounded in-memory ring buffer; if a slow subscriber lags behind the buffer, the server emits an explicit `resync_required` control event.
   - Periodic `watermark` SSE heartbeats (every 15 seconds) carry `{ latest_seq }`, allowing filtered clients to safely advance `last_seq` even during long stretches of non-matching activity.
2. **Safe Multi-Page Snapshot Bootstrap**: Clients bootstrapping hundreds of thousands of rows do **not** hold a long-lived SQLite read transaction across HTTP requests (which would block WAL checkpointing):
   - Step 1: Call `GET /api/snapshot/start` → returns `{ db_epoch, start_seq }`.
   - Step 2: Page through entity tables (`GET /api/messages?after_id=...`, `GET /api/transactions?after_id=...`) using short read transactions ordered by monotonic primary key `id`.
   - Step 3: Run `GET /api/changes?after_seq=start_seq` with idempotent upserts to apply everything committed while the snapshot was streaming.
   - Step 4: Switch to live SSE `GET /api/events?after_seq=last_seq`.

```mermaid
flowchart LR
    start["Start / Reconnect"] --> check{"Local cursor<br/>(db_epoch, last_seq)?"}
    check -->|"None / 410 Gone"| snap["1. Multi-Page Snapshot<br/>Record start_seq -> Page by id"]
    check -->|"Present"| catchup["2. REST Coalesced Catch-up<br/>GET /api/changes?after_seq=last_seq"]
    snap -->|"Catch up from start_seq"| catchup
    catchup -->|"has_more = true"| catchup
    catchup -->|"has_more = false"| live["3. Live SSE Stream<br/>GET /api/events?after_seq=last_seq"]
    live -->|"Timeout / Disconnect /<br/>resync_required"| backoff["4. Exponential Backoff<br/>1s -> 2s -> 4s (max 30s)"]
    backoff --> catchup
```

### 7.2 Protocol Contracts

- **`GET /api/changes`**:
  - Params: `after_seq`, `epoch`, `limit` (default 200, max 1000), optional `types`.
  - Coalesces repeated updates to the same entity within the returned window and hydrates entity JSON via batch `JOIN`s.
  - Returns `200` with `{ db_epoch, items, next_seq, latest_seq, has_more }`, or `410 Gone` (`cursor_expired`) if `epoch` mismatches or `after_seq` was pruned.
- **Bulk Import Throttling**: Initial full syncs and large CSV imports group rows under a `batch_id` and emit a single `batch_committed` / `resync_required` signal to live SSE clients rather than flooding the broadcast channel with tens of thousands of individual frames.
- **Retention**: Retain 30–90 days of `change_log` pointers; clients offline longer recover cleanly via `410 Gone` → snapshot bootstrap.

---

## 8. Security, Privacy & Backup Architecture

Because `archive.db` consolidates years of private conversations and financial history, it must match or exceed the security posture of WeChat's original encrypted storage.

- **Encryption at Rest (Default On)**:
  - `archive.db` (and `vectors.db`) are encrypted with **SQLCipher** (AES-256-CBC + HMAC-SHA512).
  - The 256-bit archive master key is generated on first run and stored in **macOS Keychain** with optional Touch ID / Biometry access control (`kSecAccessControlBiometryCurrentSet`).
  - Archived CAS media files under `media/sha256/` are encrypted with per-file AEAD keys derived from the master key (HKDF + ChaCha20-Poly1305) so no plaintext images or voice notes sit on disk.
- **OS-Level Leak Prevention**:
  - Automatically tag `~/Library/Application Support/wx-db/` with `NSURLIsExcludedFromBackupKey` (preventing unencrypted/accidental Time Machine duplication) and write `.metadata_never_index` (blocking macOS Spotlight indexing).
  - Enforce `0700` on directories and `0600` on databases and sockets.
- **Transport & Local API Hardening**:
  - **Unix Domain Socket (`wx-db.sock`, `0600`)** is the primary transport for CLI tools, local scripts, and MCP clients — zero TCP exposure.
  - **Local HTTP (`127.0.0.1` only)** enforces strict `Host` and `Origin` allowlist validation (defeating **DNS Rebinding** and CSRF) and requires authentication: launching the UI from the Menu Bar App or CLI opens a short-lived one-time bootstrap token URL that exchanges for an `HttpOnly; SameSite=Strict` session cookie.
  - **Optional Remote Access**: Disabled by default; requires explicit opt-in with a high-entropy Bearer token and binds only to an encrypted overlay interface (e.g., Tailscale).
- **Two-Tier Privacy Isolation**:
  - **Ingest Blocklist (`blocked`)**: Listed talkers are never ingested into `raw_message_events`, `messages`, or `media_assets`.
  - **Query-Hidden Scope (`hidden`)**: Archived for completeness, but excluded by default at the SQL predicate layer across search hits, total counts, `facets_by_talker`, financial summaries, and MCP tools — eliminating count/facet side-channel leaks unless explicitly unlocked in a privileged UI session.
- **Encrypted Online Backups (`wx-db backup`)**:
  - Uses SQLite's online backup API to produce consistent, already-encrypted SQLCipher snapshots + manifest SHA-256 checksums that can be safely copied to external drives or cloud object storage without exposing plaintext.

---

## 9. Interfaces, Web UI & External Ecosystem

### 9.1 Local Web UI (Embedded Static Assets)

1. **Search & Context Workbench (Default View)**:
   - Unified search bar with mode toggle (`Hybrid`, `Exact Lexical`, `Semantic`), talker/sender filters (with Pinyin & historical alias autocomplete), date presets, message type, and enrichment source filters (`OCR`, `Voice`, `Recalled`).
   - Left facet panel (`facets_by_talker`), center hit list with highlighted snippets and source badges, right bidirectional context reader with inline Whisper transcripts, OCR text drawer, quote-jump links, and recalled-message original viewer.
2. **Ledger, Reconciliation & Coupons View**:
   - Net-spend summary cards (gross expense, refunds, net expense, income, coupon/立减金 savings, with `internal_transfer`/`investment` isolated by default).
   - Filterable transaction table with source provenance badges (`Notify + CSV`, `Transfer`, `CSV Only`), split-posting details, category editor, and one-click **"View Context"** jumping to `primary_message_id`.
   - **Reconciliation & DLQ Inbox**: Surfaces low-confidence fuzzy match candidates (`needs_review`) for one-click merge/split and alerts when `unparsed_notifications` has pending unknown XML templates.
   - Drag-and-drop uploader for official billing CSVs with dry-run preview and reconciliation diff report.
3. **Media Vault, Enrichments & Health View**:
   - Per-account/per-contact CAS archive policy controls, background OCR/Whisper/embedding queue progress, storage breakdown, and sync status indicator.

### 9.2 Native MCP Server (Agent-First)

Exposes a local Model Context Protocol server over stdio or `wx-db.sock` for Claude and other local AI agents:

- **Tools**:
  - `search_messages`: Hybrid lexical + semantic search with talker/date/type filters and strict token-budget truncation.
  - `get_conversation_context`: Fetch bounded context windows around a `message_id` with resolved group display names and OCR/ASR text.
  - `query_ledger`: Aggregate spending, refunds, coupon savings, or list matching transactions over a date/merchant/category filter.
  - `resolve_contact`: Look up current and historical nicknames/remarks/aliases.
- **Agent Safety Guardrails**:
  - Per-client scope config (allowed talker whitelist/blacklist, max lookback window, read-only guarantee).
  - Built-in redaction middleware masking SMS verification codes, bank card numbers, national ID numbers, and secret-like patterns before returning tool output to an LLM.

### 9.3 Open Financial & Analytics Exports

- **Beancount (`.beancount`)**: Double-entry export leveraging `ledger_postings` (bank/wallet funding + coupon discount income + categorized expense + linked refunds).
- **Firefly III / Generic CSV**: Normalized single-row transaction exports.
- **Apache Parquet**: Columnar export of `messages`, `ledger_transactions`, and `contacts` for DuckDB / Polars / Jupyter personal analytics.

### 9.4 Shared Local API Summary

| Endpoint | Purpose |
|----------|---------|
| `GET /api/search` | Hybrid / lexical / semantic search with facets and source badges |
| `GET /api/messages/context` | Anchor-based bidirectional context window with revisions & enrichments |
| `GET /api/transactions` | Reconciled ledger query + net-spend & coupon summaries |
| `POST /api/transactions/reconcile` | Confirm, merge, or split `needs_review` reconciliation candidates |
| `GET /api/dlq` | Inspect and resolve `unparsed_notifications` |
| `GET /api/coupons` | Parsed coupon / 立减金 events & inferred lifecycle |
| `POST /api/import/official-csv` | Upload, preview, and reconcile official WeChat billing CSV |
| `GET /api/export/{format}` | Export ledger/messages (`beancount`, `csv`, `parquet`) |
| `GET /api/snapshot/start` | Issue `(db_epoch, start_seq)` for safe multi-page bootstrap |
| `GET /api/changes` | Coalesced incremental change feed (`after_seq`, `epoch`, `types`) |
| `GET /api/events` | Real-time SSE stream with watermark heartbeats and `resync_required` |
| `GET /api/media/{media_id}` | Authenticated on-demand media stream (CAS vault or WeChat fallback) |
| `GET /api/health` | Sync status, WAL size, background queue progress, DLQ count |

---

## 10. Reliability Engineering & Phased Delivery Roadmap

### 10.1 Engineering Verification & Self-Healing

- **Anonymized Golden Fixture Suite**: A permanent regression corpus of sanitized real-world XML samples (scan pay, auto-debit, refunds, combined coupon discounts, P2P transfer initiation/acceptance/expiry, red envelopes, group collections, recalled messages, quoted replies, and official CSV edge cases). Every parser update must pass 100% of fixtures before shipping.
- **`wx-db doctor` Diagnostics & Repair**:
  - Verifies SQLCipher page integrity (`PRAGMA integrity_check`) and FTS5 index consistency (`INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')`).
  - Reconciles per-talker message counts against WeChat snapshots and reports anomalies.
  - Monitors WAL size and runs controlled `PASSIVE` / `TRUNCATE` checkpoints.
  - Spot-checks CAS media file SHA-256 hashes and reports pending DLQ items.
- **Deterministic Replay (`wx-db rebuild`)**: Rebuilds `financial_observations`, `ledger_transactions`, or `search_docs`/`messages_fts` cleanly from Layer 1 (`raw_message_events` + `raw_csv_rows`) without re-reading WeChat.

### 10.2 Phased Delivery Roadmap

| Phase | Scope | Exit Criteria |
|-------|-------|---------------|
| **Phase 0: Foundation** | Rust workspace, APFS `clonefile` snapshot reader, Keychain + SQLCipher `archive.db`, 3-layer schema migrations, Golden Fixture test harness | Safely clones & reads live Mac WeChat DBs into encrypted `archive.db` with zero lock contention |
| **Phase 1: Core Archive & Search** | Three-phase sync (`local_id` + recall preservation + `server_id` backfill), External Content FTS5 (Bigram + prefixed meta tokens), secured local API (Unix socket + Host-checked auth HTTP/SSE), Web UI Search & Context Workbench | Sub-50ms Chinese/English search & context loading across 500k+ messages; recalled messages preserved |
| **Phase 2: Financial Ledger & Reconciliation** | Versioned XML parsers + DLQ, official CSV importer, multi-source reconciliation engine, red-envelope back-linking, categorization rules, Ledger UI & Beancount/CSV export | Zero double-counting across notify + transfer + CSV; 0 silent parse drops; reconciled net-spend matches official statements |
| **Phase 3: Media Vault & Multimodal Hybrid Search** | Tiered encrypted CAS media archival, macOS Vision OCR worker, local Whisper voice transcription, conversation chunking + `sqlite-vec` hybrid RRF search | Screenshots and voice notes searchable offline; archive remains intact after clearing WeChat Mac storage |
| **Phase 4: Ecosystem & Native Polish** | Native MCP Server (scoped + redaction middleware), `wx-db backup` & `wx-db doctor`, SwiftUI macOS Menu Bar App with Touch ID & sleep/wake hooks | Zero-CLI daily usage via Menu Bar App; Claude/Agents safely query messages and expenses over MCP |
