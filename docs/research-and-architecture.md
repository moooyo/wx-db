# Research Findings & Lifetime Archive Architecture

This document captures the research findings on [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli), the observed on-disk structure of macOS WeChat `4.2.1`, and the final performance-first architecture for `wx-db`: a **personal lifetime WeChat archive, financial reconciliation ledger, Tantivy + HNSW multimodal hybrid search engine, and Agent-native data service** supporting both standalone macOS and two-stage Mac-collector → Linux-server deployment.

---

## 1. Research Findings on `pandorafuture/wx-cli` & WeChat 4.2.1 Layout

### 1.1 How `wx-cli` Accesses WeChat Data

- **Scope**: macOS (Apple Silicon / `arm64`), WeChat `4.1.7+` (verified on `4.2.1`).
- **Read-only local access**: `wx-cli` does not speak WeChat's network protocol and does not send or receive messages. It decrypts local SQLCipher databases under `db_storage/` in read-only mode using the account's SQLCipher key (extracted via LLDB or supplied directly by the user via `key set`).
- **Payment & coupon boundaries**:
  - **Available locally**: P2P transfers (`msg_type=49, sub_type=2000` with `<wcpayinfo>`), red-envelope messages (`sub_type=2001/2003`, message shell only without claimed amount breakdowns), and synced payment/coupon notification traces in WeChat Pay (`gh_3dfda90e39d6`) and Service Notifications (`notifymessage`).
  - **Unavailable locally**: Authoritative complete WeChat Pay billing history (transactions occurring while Mac WeChat was offline), wallet/LQT balances, and server-side Cards & Offers (卡包) / active instant discount coupon (立减金) inventory. Mobile-exported official WeChat billing CSVs are used to backfill offline gaps and settled red-envelope amounts.

### 1.2 Observed macOS WeChat `4.2.1` On-Disk Structure

Verified on a live macOS WeChat `4.2.1` installation under `~/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<wxid>_<suffix>/`:

- **Encrypted WAL databases under `db_storage/`** (every database below is encrypted and runs in SQLite WAL mode, accompanied by WCDB `.kvdb` and `*.material` recovery files):
  - `message/message_*.db` — primary chat message shards (e.g., `message_0.db`).
  - `message/biz_message_*.db` — **separate official/service account message shards**. Collectors must scan `biz_message_*.db` alongside `message_*.db` so service-account notifications and payment vouchers are never missed.
  - `message/media_*.db` — embedded small media blobs (such as SILK voice messages).
  - `message/message_resource.db` — message resource metadata and mappings.
  - `contact/contact.db`, `session/session.db`, `head_image/head_image.db` — contacts, chatrooms, recent sessions, and avatar blobs.
  - `hardlink/hardlink.db`, `emoticon/emoticon.db` — physical file hardlink index and custom stickers.
  - Optional future-extensible stores: `sns/sns.db` (Moments), `favorite/favorite.db`, `solitaire/solitaire.db`.
- **Media directories under `msg/`**:
  - **Images (`msg/attach/<talker_md5>/<YYYY-MM>/Img/`)**: Encrypted `.dat` pairs — `<hash>_t.dat` (thumbnail) and `<hash>.dat` (preview/original).
  - **Forwarded-record nested media (`msg/attach/<talker_md5>/<YYYY-MM>/Rec/<rec_hash>/`)**: Stored under `Img/<n>_t`, `Img/<n>`, and `Dat/<n>` (**without a `.dat` extension**), directly motivating first-class recursive forwarded-item modeling and variant tracking.
  - **Videos (`msg/video/<YYYY-MM>/`)**: Plaintext `<hash>_thumb.jpg` posters paired with `.mp4` payloads.
  - **Files (`msg/file/`)**: Downloaded chat attachments.

### 1.3 Key Management Boundary & Reuse of `wx-cli`

- **User-supplied key only**: `wx-db` does **not** embed SIP-disabling or LLDB key-extraction flows. Users configure their already-obtained 32-byte WeChat database key (64 hex chars) via `wx-db key set`.
- **Pure-Rust decryption (zero `libsqlcipher` C dependency)**: Following `pandorafuture/wx-cli`'s `wx-decrypt` and `wx-media` crates, `wx-db` implements page-level database decryption, WAL patching, and media decoding directly in pure Rust (`aes`, `cbc`, `hmac`, `sha2`, `pbkdf2`) so no second `wx-cli server` daemon or C SQLCipher build is required.

### 1.4 Pure-Rust WeChat 4.x Decryption & Schema Specification

Verified directly against `pandorafuture/wx-cli`:

- **Database Page & WAL Cryptography (macOS WeChat 4.1.7+ / 4.2.1)**:
  - Fixed parameters: `page_size = 4096`, `salt_size = 16` (first 16 bytes of page 0, unique per `.db` file), `iv_size = 16`, `hmac_size = 64` (SHA-512), `reserve = 80` (`IV || HMAC` at end of every page), `kdf_iter = 256_000`.
  - Key derivation (cached per 16-byte `salt` to skip repeated 256k-round PBKDF2):
    - `enc_key = PBKDF2-HMAC-SHA512(raw_key_32B, salt_16B, 256_000)` (32 bytes).
    - `mac_key = PBKDF2-HMAC-SHA512(enc_key, salt XOR 0x3a, 2)` (32 bytes).
  - Page verification & decryption: `HMAC-SHA512(mac_key, page[offset..4096-80+16] || (page_num_0 + 1).to_le_bytes())` (`offset = 16` on page 0, `0` otherwise); decrypt `page[offset..4096-80]` with `AES-256-CBC (NoPadding)`; prepend `b"SQLite format 3\0"` on page 0 and preserve the trailing 80-byte reserve.
  - **Two-phase WAL patching**: WAL header is 32 bytes (magic `0x377f0682/83`, `salt1`, `salt2`), followed by `24B frame header + 4096B encrypted page` frames. Phase 1 locates the last valid frame (`salt1/salt2` match and `commit_size > 0`) to exclude uncommitted partial transactions; Phase 2 decrypts frames `0..=last_commit` and patches target pages into the decrypted database file.
- **Media Decoding Pipelines**:
  - **`.dat` images**:
    - Plain XOR: derive single-byte key from image magic (`wxgf`/`PNG`/`GIF`/`TIFF`/`WEBP`/`JPG`).
    - V1 (`07 08 V1 08 07`, 15B header: `6B magic + 4B le aes_size + 4B le xor_size + 1B pad`): AES-128-ECB (PKCS7) head using fixed key `cfcd208495d565ef` (`md5("0")[:16]`) + raw middle + single-byte XOR tail (auto-detected via JPEG `FF D9` majority voting across `_t.dat` thumbnails).
    - V2 (`07 08 V2 08 07`): same layout as V1 with per-account AES-128-ECB key `MD5(format!("{uin}{wxid}")).hex()[..16]` (16 lowercase ASCII hex bytes), where `uin` is read automatically from `Documents/app_data/radium/ilink/<hash>/kvcomm/config.ini` (`last_uin=<base64>`).
  - **WXGF (`wxgf`)**: Extract embedded JPG/PNG within the first 4 KB, or extract raw HEVC bitstream (`00 00 00 01` / `00 00 01`) for `ffmpeg` transcoding.
  - **Channels encrypted video**: XOR only the first `128 KB` with an `ISAAC64(seed)` keystream; remainder is plaintext MP4 (`ftyp`).
  - **Voice (`media_*.db`)**: Table `VoiceInfo(chat_name_id, svr_id, voice_data)` storing SILK audio blobs.
  - **Path resolution**: Extract 32-char media MD5 from message `packed_info_data` protobuf (`image`: tag `3 -> 4`; `video`: tag `4 -> 8`) or `message_resource.db` (`MessageResourceInfo.packed_info`, marker `\x12\x22\x0a\x20`), then resolve physical paths via `hardlink.db` (`{image|video|file}_hardlink_info_v3/v4` joined with `dir2id`, preferring `_h.dat`).
- **Core Upstream Tables**:
  - `message_*.db` & `biz_message_*.db`: per-talker table `Msg_<md5(talker)>` with `local_id`, `sort_seq`, `server_id`, `local_type` (low 32 bits = `msg_type`, high 32 bits = `sub_type`), `create_time`, `message_content`, `packed_info_data`, `status`, optional `WCDB_CT_message_content` (`4` = Zstd) and `compress_content` (also detect Zstd magic `28 B5 2F FD`).
  - `contact.db`: `contact(username, alias, remark, nick_name, description, extra_buffer)` and `chat_room(username, owner, ext_buffer)` (protobuf `RoomDataProto`: repeated `tag 1 { tag 1: user_name, tag 2: display_name }`).
  - `session.db`: `SessionTable(username, sort_timestamp, summary, last_msg_type, last_msg_sender, last_sender_display_name)` (`summary` may be Zstd-compressed BLOB).

---

## 2. WeChat Pay & Coupon Signal Extraction

- **Sources**: WeChat Pay (`gh_3dfda90e39d6`), Service Notifications (`notifymessage`), private/group P2P transfers (`sub_type=2000`), red envelopes (`sub_type=2001/2003`), forwarded cards (`sub_type=16`), and mobile-exported official billing CSVs.
- **Template XML parsing**:
  - Title at `<msg><appmsg><title>` (`微信支付凭证`, `收款到账通知`, `退款通知`, `扣费凭证`).
  - Headline amount at `<line_content><topline><key|value><word>` and detail rows at `<line_content><lines><line>`, with plain `Key：Value` fallback on `<appmsg><des>`.
  - Instant discount coupons (立减金) appear under `优惠信息` / `立减优惠` / `已优惠`.
- **Mandatory parsing safeguards**:
  - Sanitize stray unescaped `&` characters in merchant names before XML parsing.
  - Normalize field aliases across template variants while preserving the full parsed field map.
  - Derive transaction kind (`expense`, `income`, `refund`, `internal_transfer`, `investment`) from title and counterparty semantics rather than raw amount sign.
  - Deduplicate P2P transfer initiation (`pay_sub_type=1`), acceptance (`pay_sub_type=3`), and expiry/refund via `<transferid>`.
  - **Versioned pure-function parsers + Dead-Letter Queue (DLQ)**: Every parser is versioned (`parser_version`). Any payment/notification XML that fails parsing or exposes unknown template keys lands in `unparsed_notifications` instead of being silently dropped, guaranteeing zero silent ledger loss and clean offline replay when parsers improve.

---

## 3. System Architecture & Dual Deployment Model

### 3.1 Four First Principles

1. **Single Authoritative Source, Unidirectional Idempotent Projection**: All irreplaceable facts (raw WeChat payloads, official CSV rows, user manual overrides, OCR/Whisper enrichments) append into `evidence.db`. Canonical state (`core.db`) and search indexes (`search/`) are strictly unidirectional, replayable projections — **zero cross-DB two-phase commit (2PC) transactions**.
2. **Decoupled Collection & Archival (One Codebase, Two Topologies)**: A unified `IngestSink` abstraction lets the same Rust engine run either **standalone on macOS** (`wx-db standalone`) or **two-stage** (`wx-db collector` on Mac with ~10 MB steady-state disk usage → `wx-db server` on a Linux host / NAS with large storage, 24/7 Web UI/MCP availability, and multi-Mac merge support).
3. **Performance-First Storage (No Local Pseudo-Encryption)**: Working local/private-server databases (`evidence.db`, `core.db`), search indexes (`search/`), and archived media (`media/`) are stored as native plaintext formats — standard SQLite with `PRAGMA mmap_size`, `mmap`-backed Tantivy + `usearch` HNSW, and native files for OS `sendfile` / HTTP `Range` streaming. Physical disk protection relies on OS full-disk encryption (macOS FileVault / Linux LUKS / ZFS). Encryption is applied strictly at real trust boundaries: **in-transit network pushes (Tailscale/WireGuard + HTTPS)** and **off-machine cloud backups (`age` / `restic`)**.
4. **Decoupled from WeChat's Storage Lifecycle**: Clearing Mac WeChat storage, message recalls, Mac replacements, or WeChat re-sharding never delete archived originals, archived media, or manual ledger categorizations.

### 3.2 Isomorphic Deployment Topology

```mermaid
flowchart LR
    subgraph mac["macOS Collector (~10 MB steady-state disk)"]
        wx["WeChat APFS Snapshot<br/>(Only place using SQLCipher)"] --> col["wx-db collector<br/>3-Phase Extract + Local Spool<br/>+ Optional --edge-ocr (Vision)"]
    end

    col -->|"Mode A: Local In-Process<br/>Mode B: Tailscale + HTTPS Push"| srv

    subgraph arch["Archive & Query Server (Local Mac or Linux / NAS)"]
        srv["wx-db server (Single Rust Binary)"] --> ev[("evidence.db<br/>Cold · Append-Only · Zstd Dict")]
        ev -->|"Idempotent Projection"| core[("core.db<br/>Warm · Native SQLite + mmap")]
        core -->|"Consumes change_log"| idx[("search/<br/>Hot · Tantivy + usearch HNSW<br/>Disposable · Atomic Swap")]
        srv --> cas[("media/ CAS<br/>Native SHA-256 Files · Range")]
        core --> out["Embedded Web UI / Native MCP /<br/>Beancount & Parquet Exports"]
        idx --> out
    end
```

### 3.3 Directory Layouts

- **Archive Server (Mac Standalone or Linux / NAS)**:
  ```text
  <data_dir>/
  ├── config.toml
  ├── wx-db.sock                              # chmod 0600, local CLI / MCP control socket
  └── accounts/<account_wxid>/
      ├── evidence.db                         # Native SQLite, Append-Only source of truth
      ├── core.db                             # Native SQLite + mmap (~250-500 MB / 1M msgs)
      ├── search/                             # Tantivy + usearch HNSW (excluded from cloud backup)
      ├── media/sha256/<aa>/<bb>/<hash>.<ext> # Native deduplicated CAS files
      └── backups/                            # Online SQLite snapshots + encrypted off-machine exports
  ```
- **Mac Lightweight Collector (Two-Stage Mode)**:
  ```text
  ~/Library/Application Support/wx-db-collector/
  ├── config.toml
  ├── collector_spool.db                      # ACK watermarks + bounded offline Zstd spool
  └── spool_media/                            # Transient thumbnails/voice/receipts; deleted on ACK
  ```

---

## 4. 3+1 Physical Storage & Schema Design

Separating **cold immutable facts**, **warm queryable state**, **hot disposable indexes**, and **immutable media blobs** eliminates lock contention between background indexing and live sync, keeps daily backups tiny (~1s for `core.db`), and enables zero-downtime side-by-side index rebuilds.

### 4.1 Unit 1: `evidence.db` (Cold Append-Only Source of Truth)

All irreplaceable inputs converge into a single causally ordered event log (`seq`), compressed with trained Zstd dictionaries (85%–95% reduction on repetitive WeChat XML):

```sql
CREATE TABLE compression_dicts (
    dict_id     INTEGER PRIMARY KEY,
    created_at  INTEGER NOT NULL,
    dict_bytes  BLOB NOT NULL
);

CREATE TABLE evidence_events (
    seq            INTEGER PRIMARY KEY AUTOINCREMENT,
    event_kind     TEXT NOT NULL,     -- 'wx_msg' | 'csv_row' | 'user_override' | 'media_enrichment' | 'contact_snapshot'
    natural_key    TEXT NOT NULL,     -- Idempotent key (includes physical coords for wx_msg so nothing is ever false-deduped)
    source_device  TEXT,              -- Collector machine UUID (never leaks into core.db identity)
    observed_at    INTEGER NOT NULL,
    dict_id        INTEGER REFERENCES compression_dicts(dict_id),
    payload_blob   BLOB NOT NULL,     -- Zstd-compressed raw XML / CSV JSON / override action / OCR & ASR output
    UNIQUE (event_kind, natural_key)
);

-- Used in standalone mode; in two-stage mode this lives inside collector_spool.db on Mac
CREATE TABLE ingest_cursors (
    device_id          TEXT NOT NULL,
    source_shard       TEXT NOT NULL, -- e.g. 'message_0.db' | 'biz_message_0.db'
    talker             TEXT NOT NULL,
    last_local_id      INTEGER NOT NULL DEFAULT 0,
    hot_window_checked INTEGER NOT NULL DEFAULT 0,
    known_row_count    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (device_id, source_shard, talker)
);
```

Key guarantees:
- **Rebuilds never lose manual work**: UI category edits, manual transaction merges/splits, notes, and privacy toggles append as `event_kind = 'user_override'` referencing **stable natural anchors** (e.g., `obs:msg:<talker>:<server_id>` or `obs:csv:<file_sha256>:<row_no>`) rather than ephemeral autoincrement IDs.
- **Expensive multimodal work is preserved forever**: OCR and Whisper results append as `media_enrichment` keyed by `enrich:<blob_sha256>:<kind>:<model_version>`, surviving full rebuilds and machine migrations.

### 4.2 Unit 2: `core.db` (Warm Canonical State, Native SQLite + `mmap`)

#### Projection State, Contacts & Identity History

```sql
CREATE TABLE projection_state (
    singleton         INTEGER PRIMARY KEY CHECK (singleton = 1),
    db_epoch          TEXT NOT NULL,
    account_wxid      TEXT NOT NULL,
    parser_version    TEXT NOT NULL,
    last_evidence_seq INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE contacts (
    wxid               TEXT PRIMARY KEY,
    alias              TEXT,
    remark             TEXT,
    nick_name          TEXT,
    labels_json        TEXT,
    avatar_blob_sha256 TEXT,
    privacy_level      TEXT NOT NULL DEFAULT 'normal' -- 'normal' | 'hidden' | 'blocked'
);

CREATE TABLE chatroom_members (
    chatroom_id       TEXT NOT NULL,
    member_wxid       TEXT NOT NULL,
    room_display_name TEXT,
    first_seen_at     INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL,
    PRIMARY KEY (chatroom_id, member_wxid)
);

CREATE TABLE contact_alias_history (
    wxid          TEXT NOT NULL,
    scope_talker  TEXT NOT NULL DEFAULT '', -- '' for global alias/remark, chatroom ID for room nickname
    name_kind     TEXT NOT NULL,            -- 'nick' | 'remark' | 'room_nick'
    name_value    TEXT NOT NULL,
    first_seen_at INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    PRIMARY KEY (wxid, scope_talker, name_kind, name_value)
);
```

#### Materialized Sessions, Slim Messages, Rich Cards & Recursive Forwarded Records

```sql
CREATE TABLE sessions (
    talker          TEXT PRIMARY KEY,
    last_message_id INTEGER,
    last_message_at INTEGER NOT NULL DEFAULT 0,
    message_count   INTEGER NOT NULL DEFAULT 0,
    is_pinned       INTEGER NOT NULL DEFAULT 0,
    privacy_level   TEXT NOT NULL DEFAULT 'normal'
);

CREATE TABLE messages (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    talker              TEXT NOT NULL,
    canonical_key       TEXT NOT NULL UNIQUE,   -- server_id>0: 'srv:<talker>:<server_id>'
                                                -- server_id=0: 'fp:<blake3(talker,sort_seq,ts,type,sender,hash)>'
    server_id           INTEGER NOT NULL DEFAULT 0,
    sort_seq            INTEGER NOT NULL,
    create_time         INTEGER NOT NULL,
    sender              TEXT NOT NULL,
    direction           TEXT NOT NULL,          -- 'in' | 'out' | 'system'
    msg_type            INTEGER NOT NULL,
    sub_type            INTEGER NOT NULL DEFAULT 0,
    display_text        TEXT NOT NULL,          -- Preserves original text if recalled
    rich_payload        TEXT,                   -- Normalized lightweight JSON for links/miniapps/finder/location (NULL for plain text)
    reply_to_server_id  INTEGER,                -- First-class quote reference
    reply_to_message_id INTEGER REFERENCES messages(id),
    latest_evidence_seq INTEGER NOT NULL,
    revoked_at          INTEGER,
    revision_count      INTEGER NOT NULL DEFAULT 1,
    is_hidden_privacy   INTEGER NOT NULL DEFAULT 0,
    change_seq          INTEGER NOT NULL
);

CREATE INDEX idx_messages_context ON messages (talker, sort_seq, create_time, id);
CREATE INDEX idx_messages_reply   ON messages (talker, reply_to_server_id) WHERE reply_to_server_id IS NOT NULL;
CREATE INDEX idx_messages_change  ON messages (change_seq);

CREATE TABLE message_revisions (
    revision_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id    INTEGER NOT NULL REFERENCES messages(id),
    evidence_seq  INTEGER NOT NULL,
    revision_kind TEXT NOT NULL,                -- 'initial' | 'server_id_backfill' | 'edited' | 'revoked'
    snapshot_text TEXT,
    observed_at   INTEGER NOT NULL
);

-- Recursive expansion of merged-forward chat records (msg_type=49, sub_type=19, <recorditem>)
CREATE TABLE forwarded_items (
    item_id            INTEGER PRIMARY KEY AUTOINCREMENT,
    root_message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    parent_item_id     INTEGER REFERENCES forwarded_items(item_id),
    seq_in_parent      INTEGER NOT NULL,
    original_sender    TEXT,
    original_time_text TEXT,
    original_time_ts   INTEGER,
    item_type          INTEGER NOT NULL,
    display_text       TEXT NOT NULL,
    rich_payload       TEXT,
    attachment_id      INTEGER REFERENCES message_attachments(attachment_id)
);

CREATE INDEX idx_forwarded_root ON forwarded_items (root_message_id, seq_in_parent);

-- Optional lightweight URL index for instant domain/link lookup
CREATE TABLE message_links (
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    domain     TEXT NOT NULL,
    title      TEXT
);

CREATE INDEX idx_message_links_domain ON message_links (domain, message_id);
```

#### Three-Tier Media Model (Physical Blobs, Logical Attachments & Multi-Variants)

```sql
CREATE TABLE media_blobs (
    sha256        TEXT PRIMARY KEY,
    mime_type     TEXT NOT NULL,
    byte_size     INTEGER NOT NULL,
    storage_state TEXT NOT NULL,                -- 'archived_cas' | 'wechat_only' | 'missing'
    cas_rel_path  TEXT,                         -- 'sha256/ab/cd/<hash>.<ext>'
    archived_at   INTEGER
);

CREATE TABLE message_attachments (
    attachment_id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    media_kind    TEXT NOT NULL,                -- 'image' | 'voice' | 'video' | 'file' | 'emoji'
    file_name     TEXT,
    duration_ms   INTEGER,
    width         INTEGER,
    height        INTEGER,
    emoji_md5     TEXT,
    inline_thumb  BLOB                          -- Optional 2-4 KB WebP/AVIF micro-thumb for zero-I/O gallery scroll
);

CREATE TABLE attachment_variants (
    attachment_id   INTEGER NOT NULL REFERENCES message_attachments(attachment_id) ON DELETE CASCADE,
    variant_role    TEXT NOT NULL,              -- 'thumb' | 'preview' | 'original' | 'poster' | 'live_video'
    wechat_rel_path TEXT,
    availability    TEXT NOT NULL,              -- 'archived_cas' | 'wechat_only' | 'missing'
    blob_sha256     TEXT REFERENCES media_blobs(sha256),
    PRIMARY KEY (attachment_id, variant_role)
);

CREATE TABLE media_enrichments (
    blob_sha256   TEXT NOT NULL REFERENCES media_blobs(sha256),
    kind          TEXT NOT NULL,                -- 'ocr' | 'asr_whisper' | 'doc_text'
    model_version TEXT NOT NULL,
    text_content  TEXT NOT NULL,
    segments_json TEXT,                         -- Word/sentence timestamps or OCR bounding boxes
    confidence    REAL,
    evidence_seq  INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    PRIMARY KEY (blob_sha256, kind)
);
```

#### Multi-Source Financial Ledger, DLQ & Lightweight `change_log`

```sql
CREATE TABLE financial_observations (
    obs_id             INTEGER PRIMARY KEY AUTOINCREMENT,
    obs_key            TEXT NOT NULL UNIQUE,    -- Stable natural anchor referenced by user_override
    source_type        TEXT NOT NULL,           -- 'wxpay_notify' | 'transfer_msg' | 'red_envelope_msg' | 'official_csv'
    evidence_seq       INTEGER NOT NULL,
    message_id         INTEGER REFERENCES messages(id),
    parser_version     TEXT NOT NULL,
    external_tx_id     TEXT,
    occurred_at        INTEGER NOT NULL,        -- UTC Unix seconds
    source_tz_offset   INTEGER NOT NULL DEFAULT 28800, -- +08:00 for deterministic monthly boundary reconciliation
    tx_kind            TEXT NOT NULL,           -- 'expense' | 'income' | 'refund' | 'internal_transfer' | 'investment'
    currency           TEXT NOT NULL DEFAULT 'CNY',    -- ISO-4217
    gross_amount_minor INTEGER NOT NULL,        -- Minor currency unit (supports zero-decimal currencies like JPY/KRW)
    net_amount_minor   INTEGER NOT NULL,
    discount_minor     INTEGER NOT NULL DEFAULT 0,
    counterparty       TEXT,
    counterparty_wxid  TEXT,
    pay_method         TEXT,
    title              TEXT,
    item_desc          TEXT,
    summary_fields     TEXT NOT NULL
);

CREATE TABLE ledger_transactions (
    tx_id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at           INTEGER NOT NULL,
    source_tz_offset      INTEGER NOT NULL DEFAULT 28800,
    tx_kind               TEXT NOT NULL,
    currency              TEXT NOT NULL DEFAULT 'CNY',
    gross_amount_minor    INTEGER NOT NULL,
    net_amount_minor      INTEGER NOT NULL,
    discount_minor        INTEGER NOT NULL DEFAULT 0,
    base_cny_minor        INTEGER,
    merchant_normalized   TEXT,
    counterparty_wxid     TEXT,
    pay_method            TEXT,
    title                 TEXT,
    item_desc             TEXT,
    primary_message_id    INTEGER REFERENCES messages(id),
    linked_original_tx_id INTEGER REFERENCES ledger_transactions(tx_id),
    category_id           TEXT,
    tags_json             TEXT,
    reconciliation_status TEXT NOT NULL,        -- 'auto_matched' | 'single_source' | 'needs_review' | 'manual_verified'
    change_seq            INTEGER NOT NULL
);

-- Sparse split-leg postings (written only for combined bank + coupon + wallet payments or split refunds)
CREATE TABLE ledger_postings (
    posting_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    tx_id        INTEGER NOT NULL REFERENCES ledger_transactions(tx_id) ON DELETE CASCADE,
    account_name TEXT NOT NULL,
    amount_minor INTEGER NOT NULL,
    currency     TEXT NOT NULL DEFAULT 'CNY'
);

CREATE TABLE transaction_evidence_links (
    tx_id      INTEGER NOT NULL REFERENCES ledger_transactions(tx_id) ON DELETE CASCADE,
    obs_id     INTEGER NOT NULL REFERENCES financial_observations(obs_id) ON DELETE CASCADE,
    match_rule TEXT NOT NULL,                   -- 'exact_id' | 'transfer_id' | 'fuzzy_window' | 'red_envelope_backlink' | 'manual'
    confidence REAL NOT NULL,
    PRIMARY KEY (tx_id, obs_id)
);

CREATE TABLE coupon_events (
    coupon_event_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    event_kind           TEXT NOT NULL,         -- 'issued' | 'redeemed' | 'expired'
    coupon_name          TEXT,
    issuer               TEXT,
    discount_minor       INTEGER,
    min_spend_minor      INTEGER,
    expires_at           INTEGER,
    tx_id                INTEGER REFERENCES ledger_transactions(tx_id),
    message_id           INTEGER REFERENCES messages(id),
    inference_confidence REAL NOT NULL DEFAULT 1.0,
    change_seq           INTEGER NOT NULL
);

CREATE TABLE unparsed_notifications (
    dlq_id         INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id     INTEGER NOT NULL REFERENCES messages(id),
    evidence_seq   INTEGER NOT NULL,
    parser_version TEXT NOT NULL,
    failure_reason TEXT NOT NULL,
    unknown_keys   TEXT,
    status         TEXT NOT NULL DEFAULT 'pending' -- 'pending' | 'resolved' | 'ignored'
);

-- Lightweight pointer-only change feed (no duplicated entity JSON; hydrated & coalesced on read)
CREATE TABLE change_log (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    op          TEXT NOT NULL,                  -- 'upsert' | 'delete'
    batch_id    TEXT,
    created_at  INTEGER NOT NULL
);

CREATE INDEX idx_change_log_type_seq ON change_log (entity_type, seq);
```

### 4.3 Unit 3 & Unit 4: `search/` and `media/`

- **`search/`**: Disposable directory containing the `mmap`-backed **Tantivy** lexical index, the `mmap`-backed **`usearch` int8 HNSW** vector index, and a small `index_state` metadata file (`db_epoch`, `tokenizer_ver`, `embedding_model`, `last_change_seq`). Excluded from cloud backups; rebuilt out-of-band into `search.next/` and atomically swapped via `rename`.
- **`media/`**: Native SHA-256 CAS file tree (`media/sha256/<aa>/<bb>/<hash>.<ext>`). Decrypted `.dat` images, decoded voice files, and attachments are written once per content hash, served directly with OS `sendfile` + HTTP `Range` seeking, and read directly by Vision OCR / Whisper without intermediate temp files.

---

## 5. Zero-Loss Ingestion, Local Spooling & Multi-Source Reconciliation

### 5.1 Lock-Free APFS `clonefile` Snapshots & Three-Phase Extraction

1. **Snapshot**: Before scanning, clone each target WeChat DB triple (`-wal` → `.db` → `-shm`) into a same-volume temporary directory using `clonefile(2)` (< 2 ms, zero extra disk blocks), open read-only with the configured SQLCipher key, and validate WAL consistency / `PRAGMA quick_check(1)`. On a transient WeChat checkpoint race, discard and retry with short jittered backoff.
2. **Shard coverage**: Scan `message_*.db`, `biz_message_*.db`, `media_*.db`, `message_resource.db`, `contact.db`, `session.db`, `head_image.db`, `hardlink.db`, and `emoticon.db`.
3. **Three-phase extraction** (triggered by `FSEvents`, 5-minute periodic sweep, and `NSWorkspace.didWakeNotification`):
   - **Phase A — Primary Append (`local_id > last_local_id`)**: Captures every newly inserted row regardless of historical `sort_seq` (mobile-to-Mac history migrations or newly expanded old chatrooms).
   - **Phase B — Hot-Window Mutation Scan**: Re-hashes the rolling recent window (last 7 days or 200 rows per active talker) to detect `server_id` `0 → real_id` backfills and in-place message recalls (preserving pre-recall text in `message_revisions`).
   - **Phase C — Low-Frequency Count Reconciliation**: Compares per-table row counts against `ingest_cursors`; if WeChat local counts drop after user storage cleanup, `wx-db` logs telemetry and **never deletes** archived records.

### 5.2 Decoupled Two-Stage Collector with Persistent Local Spool (Zero Loss on Disconnect)

In two-stage mode (`Mac collector → Linux server`), extraction and network delivery run as two independent coroutines connected by a bounded persistent local spool so offline periods never drop messages or lose recalled originals:

```mermaid
flowchart LR
    wx["WeChat APFS Snapshot"] --> ext["Extractor Coroutine<br/>(Runs offline 24/7)"]
    ext -->|"Zstd compressed write"| sp[("collector_spool.db +<br/>spool_media/ (Bounded)")]
    sp -->|"Strict serial read per talker"| push["Pusher Coroutine<br/>(Backoff + Auto-Resume)"]
    push -->|"Tailscale + HTTPS"| srv["Linux wx-db server"]
    srv -->|"200 OK after evidence.db COMMIT"| push
    push -.->|"Delete & reclaim disk on ACK"| sp
```

Five hard invariants guarantee **zero message loss and zero false deduplication** across retries, disconnects, and restarts:

1. **At-least-once + server idempotency**: Linux returns `200 OK` only after `evidence.db` `COMMIT` succeeds; Mac deletes spool rows and advances `last_local_id` only after receiving `200 OK`. Retries after lost ACKs are absorbed silently by `UNIQUE (event_kind, natural_key)`.
2. **Per-talker strict serial ordering**: Different talkers/shards may push concurrently, but batches for the same `(source_shard, talker)` are strictly serialized in ascending `local_id` order — preventing out-of-order ACK watermark gaps.
3. **Media-before-message + handshake deduplication**: Before committing a message batch, the Pusher sends `POST /api/ingest/media/missing` with candidate SHA-256 hashes and uploads only blobs absent from the server. Thumbnails, voice notes, and small receipt images are pre-staged in `spool_media/` while offline and purged immediately upon ACK; large original photos/videos stay as metadata pointers in `pending_media` and stream directly from WeChat's folder once reconnected.
4. **No false dedup on `server_id = 0` messages**: `evidence_events.natural_key` retains physical collector coordinates `(device_id, source_shard, source_local_id, content_hash)` so raw capture never drops same-second local events; `core.db` merges cross-device duplicates via `(talker, server_id)` when `server_id > 0` and `(talker, sort_seq, create_time, msg_type, sender, content_hash)` when `server_id = 0`.
5. **Bounded disk & automatic reclamation**: `spool_max_bytes` defaults to `512 MB` with `PRAGMA auto_vacuum = INCREMENTAL` and `WAL TRUNCATE` when drained. If the server is unreachable for weeks and the cap nears, large-media pre-staging pauses while tiny Zstd-compressed message events continue locking in originals.

**Flexible OCR / Whisper Placement**:
- `--edge-ocr=true` (optional on Mac collector): Runs free, ultra-fast native macOS Vision OCR before pushing an image and sends the tiny text result alongside as a `media_enrichment` event. When disabled, Linux runs offline ONNX OCR (e.g., RapidOCR).
- Whisper voice transcription and conversation-chunk embeddings run asynchronously on the archive server (Linux CPU/GPU or Apple Silicon Metal/CoreML in standalone mode).

### 5.3 Four-Step Financial Reconciliation Engine

1. **Exact Match**: Merge observations sharing an official transaction ID, merchant order ID, or P2P `<transferid>`.
2. **Fuzzy Window Merge**: Match observations lacking shared IDs (typical between notification XML and official CSV) within ±5 minutes, matching `tx_kind`, matching `net_amount_minor` or `gross - discount`, and normalized merchant similarity. High-confidence pairs auto-merge (`auto_matched`); ambiguous pairs surface in the UI review inbox (`needs_review`).
3. **Red-Envelope Back-Linking**: Match official CSV red-envelope income/expense rows to chat red-envelope messages (`sub_type=2001/2003`) by timestamp and counterparty/chatroom, surfacing settled amounts directly in chat context.
4. **Refund Linking & Categorization Rules**: Link refunds to original expenses via `linked_original_tx_id` for true net-spend analytics, isolate `internal_transfer` / `investment` flows, and apply user-editable declarative rules (`rules.toml`).

---

## 6. High-Performance Hybrid Search, Highlighting & Context Retrieval

### 6.1 Lexical Engine: Tantivy + Zero-Dictionary `WxCjkTokenizer`

Because local databases are plaintext native files, `wx-db` uses **Tantivy** (`mmap`-backed Rust search engine) rather than SQLite FTS5, unlocking 5–15s full indexing for 1M messages and 2–8 ms full-dataset faceting.

```mermaid
flowchart LR
    raw["Raw Text<br/>'昨在Ａ座星巴克用了立减金'"] --> norm["1. Deterministic Normalization<br/>Full-width->Half / Lower / 1:1 Trad->Simp"]
    norm --> split["2. Script-Boundary Split<br/>Latin/Digit vs CJK vs Punctuation Gaps"]
    split --> bi["body_bigram (Positions)<br/>'昨在'(0) 'a'(1) '座'(2) '星巴'(3) '巴克'(4)..."]
    split --> uni["body_unigram (No Positions)<br/>Single-CJK fallback only"]
```

- **Why deterministic Bigram + Unigram fallback beats dictionary segmentation (Jieba)**: Chat search requires zero-miss matching for any substring (searching `巴克` must match `星巴克`, searching `减金` must match `立减金`), custom nicknames, and slang without dictionary drift.
- **Tokenizer rules**:
  - Normalize full-width → half-width, ASCII lowercase, and a built-in **1:1 Traditional → Simplified** character map.
  - **`body_bigram` (with positions)**: Overlapping 2-character CJK windows with strictly consecutive positions (`pos + 1`); isolated single CJK characters between Latin/punctuation emit as-is; contiguous Latin/numeric tokens stay intact. Punctuation inserts a `+2` position gap (preventing cross-sentence false phrases), and cross-source text (body vs. OCR vs. Whisper) inserts a `+100` gap.
  - **`body_unigram` (doc-IDs only, no positions)**: Compact fallback column queried **only** when the user enters a 1-character CJK term.
- **Query compiler**:
  - 2-char CJK term → single `TermQuery` (1–2 ms).
  - $\ge 3$-char CJK term → `PhraseQuery(slop = 0)` over consecutive bigrams, mathematically equivalent to an exact contiguous substring match with zero false positives.
  - 1-char CJK term → routed to `body_unigram`.
  - Mixed Latin + CJK (e.g., `iPhone手机`) → script-split `PhraseQuery`; trailing Latin words support prefix autocomplete.
  - Power filters (`in:家庭群`, `from:张三`, `has:image`, `has:voice`, `type:pay`, `after:2026-01`) compile directly into native Tantivy numeric/bitmap filters.
- **Columnar `FastField` faceting**: `talker_id`, `sender_id`, `create_time`, `msg_type`, `hit_kind`, and `is_hidden` are stored as `mmap` `FastField` columns. A single custom Collector pass returns both Top 30 ranked hits and exact `facets_by_talker` counts across 100k+ hits in **2–8 ms**. A tiny dedicated contact micro-index indexes remarks, nicknames, historical aliases, full Pinyin, and Pinyin initials with edit-distance-1 fuzziness.
- **Write hygiene**: `search/` consumes `core.db`'s `change_log` using a **1-second debounce micro-batch** (or 200 docs) per `writer.commit()`, avoiding tiny segment proliferation.

### 6.2 Top-K Exact Original Highlighting (Zero XSS, Zero Offset Drift)

Instead of Tantivy's `SnippetGenerator` (which breaks on overlapping CJK bigrams and UTF-8 byte-length changes during full-width normalization), `wx-db` fetches the Top 30 original texts from `core.db` in one `WHERE id IN (...)` batch (< 0.5 ms) and highlights them in Rust memory (< 0.3 ms):

1. Run single-pass normalization while recording an exact `norm_char_idx → (orig_byte_start, orig_byte_end)` span table.
2. Match all normalized query terms linearly via `aho-corasick`.
3. Merge overlapping/adjacent spans back into original UTF-8 byte intervals.
4. Select the highest term-coverage ~120-character window snapped to natural punctuation/newline boundaries.
5. Emit structured JSON segments `[{ "text": "在", "hit": false }, { "text": "星巴克", "hit": true }]` — completely XSS-safe and reusable across result snippets, context bubbles, OCR drawers, Whisper transcripts, and forwarded sub-panels.

### 6.3 Semantic Hybrid Search (`usearch` HNSW + RRF)

- **Conversation Chunks**: Group adjacent messages per `talker` using 15-minute silence boundaries and reply/quote chains into ~80k–150k semantically coherent chunks.
- **Quantized HNSW (`usearch`)**: Embed chunks offline with a lightweight multilingual/Chinese model (`bge-small-zh-v1.5` or quantized `bge-m3`), store int8-quantized vectors in an `mmap`-loaded `usearch` index (~50 MB RAM for 100k chunks, **1–2 ms** ANN lookup).
- **Progressive RRF UX**: Fuse lexical and semantic ranks via Reciprocal Rank Fusion ($\frac{w_{\text{lex}}}{k + r_{\text{lex}}} + \frac{w_{\text{sem}}}{k + r_{\text{sem}}}$). The UI returns exact lexical hits immediately while typing (< 25 ms), then smoothly merges semantic recalls after a 200 ms pause.

### 6.4 Five-Dimensional Context Positioning (2–5 ms)

Every indexed document carries `(message_id, hit_kind, target_ref)` and lands directly in the conversation context via two range scans over `core.db`'s covering index `idx_messages_context (talker, sort_seq, create_time, id)` using keyset pagination (never `OFFSET`):

| `hit_kind` | Landing Behavior in Context Reader |
|------------|------------------------------------|
| `message` | Load ±25 surrounding messages, scroll-center and highlight anchor bubble; infinite bidirectional scroll while preserving left-pane search state |
| `ocr` | Jump to image message, auto-expand OCR text drawer, highlight matched line |
| `voice` | Jump to voice bubble, highlight matched Whisper sentence, click-to-seek audio playback timestamp |
| `forwarded` | Jump to forwarded card, auto-open nested forwarded panel scrolled to exact `forwarded_item_id` |
| `chunk` | Jump to conversation and bracket-highlight the full discussion range (`start_msg_id..end_msg_id`) |

Ledger rows reuse the same context endpoint via `primary_message_id` for one-click **"View Context"**.

---

## 7. Resumable Sync Protocol & Real-Time Delivery

- **No `seq == last_seq + 1` gap assumption**: Filtered subscribers (`types=transaction,coupon`) naturally see non-contiguous `seq` numbers. Gap detection is server-owned via a bounded ring buffer + explicit `resync_required` SSE control events, plus 15-second `watermark` heartbeats carrying `{ latest_seq }` so idle/filtered clients safely advance their cursor.
- **WAL-safe multi-page snapshot bootstrap**:
  1. `GET /api/snapshot/start` → `{ db_epoch, start_seq }`.
  2. Page entity tables by monotonic `id` using short read transactions (never holding long transactions that block WAL checkpoints).
  3. Catch up via `GET /api/changes?after_seq=start_seq` with idempotent upserts (server coalesces repeated updates to the same entity and hydrates payloads via batched `JOIN`s).
  4. Attach to live SSE `GET /api/events?after_seq=last_seq`.
- **Bulk import folding**: Large initial syncs or CSV imports tag rows with `batch_id` and emit a single `batch_committed` / `resync_required` signal instead of flooding SSE channels.
- **Retention**: Retain 30–90 days of `change_log` pointers; clients offline longer recover cleanly via `410 Gone` → snapshot bootstrap.

---

## 8. Security, Privacy & Off-Machine Encrypted Backup

- **Local & private-server posture**: Relies on OS full-disk encryption (FileVault on macOS; LUKS / ZFS encryption on Linux), `0700` directories, `0600` files/sockets, `.metadata_never_index` (blocking Spotlight), and `NSURLIsExcludedFromBackupKey` (preventing accidental unencrypted Time Machine duplication).
- **Hardened local & remote transports**:
  - Local CLI & MCP communicate over `wx-db.sock` (`0600` Unix Domain Socket) with zero TCP exposure.
  - Web UI HTTP (`127.0.0.1` by default) enforces strict `Host` and `Origin` allowlists (blocking **DNS Rebinding** and CSRF) and exchanges a short-lived launch token for an `HttpOnly; SameSite=Strict` session cookie.
  - Two-stage collector pushes and remote UI access require **Tailscale / WireGuard + HTTPS + high-entropy Bearer Token**.
- **Two-tier privacy isolation**:
  - `blocked`: Dropped inside the collector before entering `collector_spool.db` or `evidence.db`.
  - `hidden`: Stored for archival completeness, but excluded at both SQL and Tantivy filter layers across search hits, total counts, `facets_by_talker`, ledger summaries, and MCP tools — eliminating count/facet side-channel leaks.
- **Encrypted off-machine backups (`wx-db backup`)**: Uses SQLite's Online Backup API to snapshot `evidence.db` and `core.db` cleanly, then streams encrypted archives (`age` or `restic`) along with incremental `media/` files to NAS or cloud object storage — skipping disposable `search/` to cut backup bandwidth by >70%.

---

## 9. Interfaces, Web UI, Native MCP & Exports

- **Embedded Web UI** (React + TypeScript + Tailwind bundled in `wx-server`):
  - **Search & Context Workbench**: Hybrid/lexical/semantic toggle, power syntax + filter bar, millisecond `facets_by_talker`, source-badged snippet list, bidirectional context reader with inline Whisper transcripts, OCR drawers, forwarded-record sub-viewer, quote jumps, and recalled-message original toggle.
  - **Ledger, Reconciliation & DLQ View**: Net-spend & coupon savings summary (isolating internal transfers/investments), provenance badges, `needs_review` merge/split inbox, `unparsed_notifications` template alert banner, drag-and-drop CSV reconciliation, and one-click **"View Context"**.
  - **Media Vault, Collector Spool & Sync Health**: CAS policy controls, Mac collector spool queue visibility, OCR/Whisper/embedding background progress, and WAL/index health.
- **Native MCP Server (Agent-First)**: Tools (`search_messages`, `get_conversation_context`, `query_ledger`, `resolve_contact`) with per-client talker whitelists, lookback limits, token-budget truncation, and regex redaction masking SMS verification codes, bank card numbers, national IDs, and secrets.
- **Open Exports**: Double-entry **Beancount** (leveraging `ledger_postings`), **Firefly III CSV**, standard **CSV**, and **Apache Parquet** for DuckDB/Polars analytics.

### Shared HTTP & Ingest API Summary

| Endpoint | Purpose |
|----------|---------|
| `POST /api/ingest/events` | Two-stage collector batch push into `evidence.db` (idempotent, ACK on `COMMIT`) |
| `POST /api/ingest/media/missing` | Batch SHA-256 handshake returning only blobs missing from server CAS |
| `PUT /api/ingest/media/{sha256}` | Stream/chunk-upload missing media blob with SHA-256 verification |
| `GET /api/search` | Tantivy + `usearch` hybrid search, `facets_by_talker`, structured highlight slices |
| `GET /api/messages/context` | Keyset-paginated anchor context window with revisions, forwarded items & enrichments |
| `GET /api/transactions` | Reconciled ledger query + net-spend & coupon summaries |
| `POST /api/transactions/reconcile` | Confirm, merge, or split `needs_review` candidates (appends `user_override`) |
| `GET /api/dlq` | Inspect and resolve `unparsed_notifications` |
| `GET /api/coupons` | Parsed coupon / 立减金 events & inferred lifecycle |
| `POST /api/import/official-csv` | Upload, preview, and reconcile official WeChat billing CSV |
| `GET /api/export/{format}` | Export `beancount`, `csv`, or `parquet` |
| `GET /api/snapshot/start` | Issue `(db_epoch, start_seq)` for WAL-safe multi-page bootstrap |
| `GET /api/changes` | Coalesced incremental change feed (`after_seq`, `epoch`, `types`) |
| `GET /api/events` | Live SSE stream with `watermark` heartbeats and `resync_required` |
| `GET /api/media/{sha256}` | Authenticated native media stream with OS `sendfile` and HTTP `Range` |
| `GET /api/health` | Sync watermarks, spool depth, WAL size, background queues, DLQ count |

---

## 10. Performance Budget, Workspace Layout & Phased Delivery Roadmap

### 10.1 Performance & Storage Budget (1,000,000 Messages Benchmark)

| Operation / Asset | Target |
|-------------------|--------|
| Initial full ingest + Tantivy indexing | **10–25 s** (OCR/Whisper/embeddings fill asynchronously) |
| Incremental sync (APFS clone → commit → SSE) | **5–20 ms** |
| Lexical search + full `facets_by_talker` (100k+ hits) | **2–10 ms** |
| Hybrid search (Tantivy + `usearch` int8 HNSW + RRF) | **30–70 ms** |
| Context lookup (±25 msgs) & bidirectional scroll | **1–3 ms** |
| Disk footprint (1M messages) | `evidence.db` ~400 MB · `core.db` ~300 MB · `search/` ~350 MB (no cloud backup) · Mac two-stage collector ~10 MB |

### 10.2 Rust Workspace Layout

```text
wx-db/
├── crates/
│   ├── wx-core/       # Domain types, projection engine, XML/CSV parsers, financial reconciler + Golden Fixtures
│   ├── wx-collector/  # macOS APFS clonefile, pure-Rust page/WAL decryptor, .dat/wxgf decoder, 3-phase sync, spool, Vision OCR
│   ├── wx-store/      # evidence.db & core.db migrations/queries, Zstd dicts, CAS vault, online backup
│   ├── wx-search/     # WxCjkTokenizer, Tantivy index/FastField facets/aho-corasick highlighter, usearch HNSW, RRF
│   ├── wx-server/     # axum HTTP/SSE/Range, Unix socket, Ingest API, MCP Server, Beancount/Parquet exports
│   └── wx-cli/        # Single binary: standalone | server | collector | key | doctor | backup | rebuild
└── web/               # React + TypeScript + Tailwind (embedded static assets)
```

### 10.3 Verification & Phased Delivery Roadmap

- **Quality gates**: Anonymized **Golden Fixture** regression corpus covering payment XML variants, P2P transfers, red envelopes, nested `<recorditem>` forwards, recalls, and CSV edge cases; `wx-db doctor` checking SQLite integrity, Tantivy segment health, CAS SHA-256 spot-checks, WAL size, and DLQ backlog; `wx-db rebuild` proving deterministic replay from `evidence.db`.

| Phase | Scope | Exit Criteria |
|-------|-------|---------------|
| **Phase 0: Foundation** | Rust workspace, user-configured SQLCipher key reader (`wx-db key set`), APFS `clonefile` snapshot reader covering WeChat 4.2.1 shards (`message_*`, `biz_message_*`, `media_*`, `contact`, `session`, `hardlink`, `head_image`), `evidence.db` + `core.db` migrations, Golden Fixture harness | Safely reads live WeChat 4.2.1 snapshots into `evidence.db` → `core.db` with zero lock contention |
| **Phase 1: Core Archive & Tantivy Search** | Three-phase sync (recall preservation, `rich_payload`, recursive `forwarded_items`), Tantivy `WxCjkTokenizer` + `FastField` facets + exact memory highlighter, secured HTTP/SSE + Unix socket, Web UI Search & Context Workbench | Sub-10ms lexical search + full facets and sub-5ms ±25 context positioning across 500k+ messages |
| **Phase 2: Financial Ledger & Two-Stage Deployment** | Versioned XML parsers + DLQ, official CSV importer, 4-step reconciler + review UI, Beancount/CSV export, decoupled `wx-db collector` (with persistent local spool) → Linux `wx-db server` | Zero double-counting, 0 silent parse drops, verified zero-loss disconnect/retry push from Mac to Linux (`test-env`) |
| **Phase 3: Media CAS & Multimodal Hybrid Search** | `.dat` + `Rec/` media decoding, multi-variant CAS archival + `Range` playback, Vision OCR (`--edge-ocr` + Linux ONNX fallback), local Whisper transcription, `conversation_chunks` + `usearch` int8 HNSW + RRF | Screenshots, voice notes, and nested forwarded attachments searchable offline; archive intact after clearing Mac WeChat storage |
| **Phase 4: Ecosystem & Native Polish** | Native MCP Server (scoped + redaction), `wx-db doctor`, `wx-db backup` (`age`/`restic` off-machine encryption), thin SwiftUI macOS Menu Bar App | Zero-CLI daily operation; Claude/Agents safely query chat history and spending via MCP |
