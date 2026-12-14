# Research Findings & Architecture Design

This document captures the research findings on [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli) and the target architecture for `wx-db`: a local, incrementally synced SQLite database, full-text search engine, and Web UI for WeChat messages and payment records on macOS.

---

## 1. Research Findings on `pandorafuture/wx-cli`

### 1.1 How `wx-cli` Works

- **Scope**: macOS (Apple Silicon / `arm64`), WeChat `4.1.7+`.
- **Read-only local access**: `wx-cli` does not speak WeChat's network protocol and does not send or receive messages. It captures the SQLCipher database key at login via an LLDB hook on `CCKeyDerivationPBKDF` (which requires macOS SIP to be disabled for initial key extraction, unless a key is already supplied via `key set`), then reads encrypted local SQLite databases under `db_storage/` in read-only mode.
- **Database coverage**:
  - `wx-cli decrypt` recursively discovers and decrypts all `.db` files under `db_storage/`.
  - The query layer (`wx-db` crate inside `wx-cli`) only reads four categories: `contact.db`, `session.db`, numbered message shards (`message_*.db`), and `message_fts.db`.
  - There are no wallet, ledger, card-pack, or coupon-specific tables or query commands in `wx-cli`.

### 1.2 Can It Retrieve Local WeChat Pay Records?

**Partially — only message/notification traces synced to the Mac, not a complete billing ledger.**

- **Available**:
  - **P2P transfers (`msg_type=49, sub_type=2000`)**: First-class structured parsing extracts `<wcpayinfo>` fields (`amount_desc`, `pay_memo`, `pay_sub_type`) and preserves `raw_xml`.
  - **Red envelopes (`msg_type=49, sub_type=2001/2003`)**: Parses `title` and preserves `raw_xml`, but only represents the envelope message itself (not claimed/received amount breakdowns).
  - **WeChat Pay official account (`gh_3dfda90e39d6`) & Service Notifications (`notifymessage`)**: `wx-cli` does not filter out official accounts or notification sessions. Any payment receipts, auto-debit alerts, refund notices, or collection notices synced to this Mac's `message_*.db` can be queried via `wx-cli query` / `wx-cli search`. Even when not specially parsed, `wx-cli` preserves the full `raw_xml` (under `AppGeneric` / `Link`) or `raw` text (under `Unknown`) in JSON output.
- **Unavailable**:
  - **Complete WeChat Pay billing history**: Authoritative transaction history is stored server-side. Transactions that occurred while Mac WeChat was offline/not synced, or that generated no push notification, do not exist in the local database.
  - **Wallet assets & detailed balances**: Wallet balance, LQT/Lingqiantong, linked bank card details, and complete withdrawal/red-envelope settlement details.

### 1.3 Can It Retrieve Cards & Offers (卡包) and Instant Discount Coupons (立减金)?

**Effectively no — only scattered notification or chat-card traces.**

- **Unavailable**:
  - **Card-pack inventory and coupon state**: Active membership cards, available instant discount coupons (立减金), remaining counts, expiration dates, and redemption status are maintained server-side and are not persisted in Mac desktop WeChat's local SQLite databases.
- **Indirect traces only**:
  - **Forwarded card/ticket messages (`msg_type=49, sub_type=16`)**: Labeled as `card_ticket` (`[卡券]`), falling back to `AppGeneric` (`title`, `des`, `url`, `raw_xml`) without dedicated field extraction.
  - **Notification traces**: Coupon issuance alerts, expiration reminders, or discount deduction lines inside WeChat Pay / Service Notifications can be searched and parsed from `raw_xml` if those notifications were synced to the Mac.

---

## 2. Extracting Billing Records from WeChat Pay Notification XML

### 2.1 Locating and Exporting Notifications

1. Locate the WeChat Pay account ID (typically `gh_3dfda90e39d6`):
   ```bash
   wx-cli contacts --search 微信支付 --format json
   ```
2. Query or export messages as JSON (use `--since`/`--until` ranges or `wx-cli export` if exceeding the 20,000-row query limit):
   ```bash
   wx-cli query gh_3dfda90e39d6 --all --format json > wxpay.json
   ```
3. Repeat for `notifymessage` if Service Notifications contain auto-debit or coupon events.

### 2.2 XML Structure & Parsing Rules

In `wx-cli` JSON output, raw XML resides in `item.content.<Variant>.raw_xml` (or `item.content.Unknown.raw`).

- **Template messages (primary format)**:
  - Title: `<msg><appmsg><title>` (e.g., `微信支付凭证`, `收款到账通知`, `退款通知`, `扣费凭证`).
  - Headline amount: `<line_content><topline><key><word>` and `<value><word>`.
  - Detail key-value pairs: `<line_content><lines><line>` with `<key><word>` and `<value><word>` (e.g., `收款方`, `付款方式`, `优惠信息`, `商品详情`, `当前状态`). Instant discount coupon deductions typically appear under `优惠信息` / `立减优惠` / `已优惠`.
- **Plain summary fallback**:
  - When `<line_content>` is absent, parse `Key：Value` lines from `<appmsg><des>`.
- **Practical parsing safeguards**:
  - Sanitize stray unescaped `&` characters in merchant names before XML parsing.
  - Normalize field-name aliases across transaction types (scan pay, auto-debit, refund, receipt, withdrawal) and keep the full `all_fields` JSON map for auditing.
  - Derive transaction direction (`expense` / `income` / `refund`) from `title` rather than relying on the raw amount string.
  - For P2P transfers from private chats (`content.Transfer`), deduplicate initiation (`pay_sub_type=1`) and acceptance (`pay_sub_type=3`) using `<transferid>` from `raw_xml`.
  - Support importing mobile-exported official WeChat billing CSVs to backfill transactions missed while the Mac was offline.

---

## 3. Unified Local Database Architecture (`wx_local.db`)

Rather than exposing WeChat's raw sharded SQLite files (`message_*.db`, `Msg_<md5>`, zstd blobs, nested XML) directly to downstream tools, `wx-db` acts as a single-writer local sync and API service that maintains one clean, self-contained SQLite database (`wx_local.db`).

```mermaid
flowchart LR
    wx["WeChat Encrypted DBs"] -->|"Read-only / Incremental"| wxcli["wx-cli server"]
    wxcli -->|"SSE Events + REST Pull"| sync["Local Sync & Web Service (Single Writer)"]
    csv["Official Billing CSV (Optional)"] -->|"Reconcile / Backfill"| sync
    sync -->|"Single-Transaction Commit"| db[("wx_local.db (SQLite WAL + FTS5)")]
    db -->|"Read-only SQL / REST + SSE"| web["Local Web UI"]
    db -->|"Read-only SQL / REST + SSE"| apps["External Tools / Accounting / Agents"]
```

### 3.1 Core Tables

- **`db_meta`**: Stores `db_epoch` (UUID generated when the database is initialized) so clients can detect database resets or rebuilds.
- **`messages`**: Unified message store flattening all shards and talker tables:
  ```sql
  CREATE TABLE messages (
      id           INTEGER PRIMARY KEY AUTOINCREMENT,
      talker       TEXT NOT NULL,
      sort_seq     INTEGER NOT NULL,
      create_time  INTEGER NOT NULL,
      server_id    INTEGER NOT NULL,
      sender       TEXT NOT NULL,
      direction    TEXT NOT NULL,          -- 'in' | 'out'
      msg_type     INTEGER NOT NULL,
      sub_type     INTEGER NOT NULL DEFAULT 0,
      display_text TEXT NOT NULL,
      search_text  TEXT NOT NULL,
      content_json TEXT,
      change_seq   INTEGER NOT NULL,
      UNIQUE (talker, sort_seq, server_id)
  );

  CREATE INDEX idx_messages_context
      ON messages (talker, sort_seq, create_time, server_id);

  CREATE INDEX idx_messages_change_seq
      ON messages (change_seq);
  ```
- **`contacts`**: Cached contact and chatroom metadata (`user_name`, `alias`, `remark`, `nick_name`, `labels`, `avatar_url`) for name resolution and filtering.
- **`transactions`**: Normalized financial ledger linked back to chat history via `message_id REFERENCES messages(id)`:
  - `dedup_key` (unique: `talker:server_id` for notifications, `transfer:<transferid>` for P2P transfers, or official CSV transaction ID).
  - `source` (`wxpay_notify` | `transfer` | `red_envelope` | `official_csv`).
  - `occurred_at`, `direction` (`expense` | `income` | `refund`), `amount_cents` (integer cents), `discount_cents`, `merchant`, `pay_method`, `title`, `item_desc`, `counterparty_wxid`, `raw_fields_json`.
- **`coupon_events`**: Parsed coupon/立减金 issuance, redemption, and expiration events, optionally linked via `transaction_id` and `message_id`.
- **`sync_state`**: Per-talker ingestion watermark (`last_sort_seq`, `updated_at`) for idempotent restarts.
- **`change_log`**: Global monotonic event log driving downstream incremental consumers:
  ```sql
  CREATE TABLE change_log (
      seq         INTEGER PRIMARY KEY AUTOINCREMENT,
      entity_type TEXT NOT NULL,    -- 'message' | 'transaction' | 'coupon' | 'contact' | 'session'
      entity_id   TEXT NOT NULL,
      op          TEXT NOT NULL,    -- 'upsert' | 'delete'
      payload     TEXT,             -- Full entity JSON for upsert; NULL for delete
      created_at  INTEGER NOT NULL
  );
  ```

### 3.2 Concurrency & Storage Hygiene

- **Strict single-writer, multi-reader**: Only the sync service writes to `wx_local.db`. External tools open it read-only (`mode=ro`) with `PRAGMA journal_mode = WAL` and `PRAGMA busy_timeout = 5000`.
- **No media duplication**: Multi-GB images, voice notes, and videos remain in WeChat's original storage and are decrypted on demand via `wx-cli`'s `/api/v1/media` endpoint with a small local cache.
- **Privacy & permissions**: Store `wx_local.db` under `~/Library/Application Support/wx-db/` with `chmod 600`; do not place it in unencrypted cloud-sync folders.

---

## 4. Full-Text Search & Context Retrieval

### 4.1 Zero-Extension CJK-Friendly FTS5

To allow any SQLite client (Python, Swift, Go, Node, Datasette, Agents) to search Chinese and English messages without compiling or loading custom SQLite tokenizer extensions:

- **Composite `search_text`**: Concatenate message body text, link titles/descriptions, file names, quoted message text, transfer amounts/memos, and extracted payment/coupon fields.
- **Write-time pre-tokenization (`fts_tokens`)**: Insert spaces between CJK characters (matching WeChat's character-level Chinese search semantics) while preserving contiguous Latin/numeric words.
- **Standard contentless FTS5 table**:
  ```sql
  CREATE VIRTUAL TABLE messages_fts USING fts5(
      fts_tokens,
      talker UNINDEXED,
      sender UNINDEXED,
      create_time UNINDEXED,
      content='',
      tokenize='unicode61'
  );
  ```
- **Query rewriting**: Transform user keywords with the same CJK spacing and wrap multi-character CJK terms as FTS5 phrase queries (e.g., `星巴克 立减` → `'"星 巴 克" AND "立 减"'`), supporting 1-character, 2-character, and arbitrary substring Chinese matches alongside English word/prefix search.

### 4.2 Index-Backed Context Window Query

Given an anchor message `(talker, sort_seq, create_time, server_id)`, fetch surrounding context in milliseconds using two range scans over `idx_messages_context`:

```sql
WITH
before_ctx AS (
    SELECT * FROM messages
    WHERE talker = :talker
      AND (sort_seq, create_time, server_id) < (:sort_seq, :create_time, :server_id)
    ORDER BY sort_seq DESC, create_time DESC, server_id DESC
    LIMIT :before_n
),
after_ctx AS (
    SELECT * FROM messages
    WHERE talker = :talker
      AND (sort_seq, create_time, server_id) >= (:sort_seq, :create_time, :server_id)
    ORDER BY sort_seq ASC, create_time ASC, server_id ASC
    LIMIT :after_n + 1
)
SELECT * FROM (
    SELECT * FROM before_ctx
    UNION ALL
    SELECT * FROM after_ctx
)
ORDER BY sort_seq ASC, create_time ASC, server_id ASC;
```

Optional enhancements:
- **Time-window guard** (`create_time BETWEEN :ts - :window AND :ts + :window`) to prevent pulling unrelated messages from days earlier.
- **Quote resolution**: Display embedded quoted summaries inline and allow jumping to the referenced message when present.

---

## 5. Incremental Sync, Real-Time Delivery & Reconnect/Resume Protocol

### 5.1 Upstream Ingestion (WeChat → `wx_local.db`)

- **Primary (event-driven)**: Subscribe to `wx-cli server` SSE `/api/v1/events` (or `wx-cli watch --fsnotify --format json`), then incrementally pull new messages with `--after-sort-seq`.
- **Fallback (reconciliation)**: Run a low-frequency periodic `--after-sort-seq` sweep (e.g., every 5 minutes) to recover from macOS sleep/wake cycles, process restarts, or missed file events.
- **Atomic write**: Within a single SQLite transaction, insert/update `messages`, `messages_fts`, `transactions`/`coupon_events`, `change_log`, and `sync_state`. Emit downstream notifications only after `COMMIT` succeeds.

### 5.2 Downstream Resumable Sync State Machine

Because the sync service is a single writer, `change_log.seq` is strictly monotonic with no out-of-order commit visibility gaps. Backfilled historical messages and imported official CSV rows receive fresh `seq` values and are naturally delivered to incremental consumers.

```mermaid
flowchart LR
    start["Start / Reconnect"] --> check{"Local cursor<br/>(db_epoch, last_seq)?"}
    check -->|"None / 410 Gone"| snap["1. Snapshot Init<br/>Fetch initial view + snapshot_seq"]
    check -->|"Present"| catchup["2. REST Paginated Catch-up<br/>GET /api/changes?after_seq=last_seq"]
    snap --> live
    catchup -->|"has_more = true<br/>Apply page & advance last_seq"| catchup
    catchup -->|"has_more = false"| live["3. Live SSE Stream<br/>GET /api/events?after_seq=last_seq"]
    live -->|"Heartbeat timeout / Disconnect / Gap"| backoff["4. Exponential Backoff<br/>1s -> 2s -> 4s (max 30s)"]
    backoff --> catchup
```

### 5.3 Protocol Guarantees & Contracts

- **Consistent snapshot handoff**: Initial snapshot queries return data and `MAX(seq)` as `snapshot_seq` from the same read transaction so no events are missed between snapshot and incremental catch-up.
- **Batch catch-up (`GET /api/changes`)**:
  - Params: `after_seq`, `epoch`, `limit` (default 200, max 1000), optional `types` filter (e.g., `types=transaction,coupon`).
  - Returns `200` with `{ db_epoch, items, next_seq, latest_seq, has_more }`.
  - Returns `410 Gone` with `{ error: "cursor_expired", db_epoch, min_seq }` if `epoch` mismatches or `after_seq` was pruned, instructing the client to re-initialize from a fresh snapshot.
- **Live stream (`GET /api/events`)**:
  - Accepts `after_seq` + `epoch` (and standard `Last-Event-ID`).
  - If `latest_seq - after_seq <= 200`, the server subscribes to the in-memory broadcast channel first, replays missed rows from `change_log`, then streams deduplicated live events.
  - If `latest_seq - after_seq > 200`, the server emits a `resync_required` control event directing the client back to paginated REST catch-up.
  - Emits `: ping` heartbeats every 15 seconds; clients treat >45 seconds of silence as a dead connection (handling half-open sockets after macOS sleep) and reconnect.
- **Client-side idempotency & gap detection**:
  - `event.seq <= last_seq`: ignore duplicate.
  - `event.seq > last_seq + 1`: close SSE and fall back to `GET /api/changes?after_seq=last_seq`.
- **Change-log retention**: Retain 30–90 days of `change_log` entries via periodic pruning; offline clients beyond retention cleanly recover via the `410 Gone` snapshot path.
- **Client persistence patterns**:
  - **Web UI**: Persist `(db_epoch, last_seq)` and active view state in `IndexedDB` / `localStorage`, upsert incoming changes without full-page reloads or scroll jumps, and trigger immediate health probes on browser `online` and `visibilitychange` events.
  - **External apps / Agents**: Filter by `types`, apply entity updates and persist `last_seq` atomically in their own local transaction (at-least-once delivery + idempotent upsert = effectively-once sync).

---

## 6. Local Web UI & API Design

### 6.1 Deployment & Stack

- **Single-process local server**: Bound strictly to `127.0.0.1` by default (remote access must require bearer token authentication and an encrypted tunnel such as Tailscale). Managed as a background `launchd` user agent.
- **Suggested stack**:
  - **Backend**: Python + FastAPI (standard `sqlite3`, XML/CSV parsing, SSE streaming, media proxy).
  - **Frontend**: React + TypeScript + Tailwind CSS with virtualized list rendering, built into static assets served directly by FastAPI.

### 6.2 Core Views

1. **Search & Context Workbench (Default View)**:
   - Combined filter bar: keyword query, talker/group selector, sender filter, date range presets, message type filter.
   - Left facet panel: hit counts grouped by talker (`facets_by_talker`) for rapid drill-down.
   - Center hit list: highlighted snippets with talker, sender, and timestamp.
   - Right context reader: opens ±20–30 surrounding messages, highlights the anchor message, and supports bidirectional continuous scrolling without losing search state.
2. **Ledger & Coupons View**:
   - Summary bar: total expense, income/refunds, and identified coupon/立减金 savings over the selected filter window.
   - Filterable transaction table showing source (`wxpay_notify`, `transfer`, `official_csv`), merchant, payment method, and discount badges.
   - One-click **"View Context"** button jumping straight into the context reader at `message_id`.
   - Drag-and-drop uploader for mobile-exported official WeChat billing CSVs with automatic deduplication and reconciliation report.
3. **Session Browser & Sync Status**:
   - Recent sessions list for non-search browsing.
   - Persistent top-bar status indicator (live SSE connected / catching up / WeChat offline, last synced timestamp, total indexed count).

### 6.3 Message Rendering & Security

- **Typed card rendering**: Receipt-style cards for WeChat Pay notifications (with collapsible raw field inspector), dedicated bubbles for transfers and red envelopes, inline quote headers, and lazy-loaded thumbnails/players for images and voice via `/api/media` (respecting `X-Wechat-Media-Quality`).
- **XSS prevention**: Treat all chat content, nicknames, merchant names, and link titles as untrusted plain text; never inject raw XML/HTML into the DOM.
- **Privacy filtering**: Honor configured hidden contacts/chatrooms by default across UI views and search facets unless explicitly overridden.

### 6.4 Shared Local HTTP API

| Endpoint | Purpose |
|----------|---------|
| `GET /api/search` | Full-text search with filters and `facets_by_talker` |
| `GET /api/messages/context` | Anchor-based context window with bidirectional pagination |
| `GET /api/transactions` | Filtered billing ledger + summary totals |
| `GET /api/coupons` | Parsed coupon / 立减金 events |
| `POST /api/import/official-csv` | Import and reconcile mobile-exported official billing CSV |
| `GET /api/changes` | Paginated incremental change feed (`after_seq`, `epoch`, `types`) |
| `GET /api/events` | Real-time SSE stream with replay, heartbeats, and `resync_required` |
| `GET /api/media` | On-demand media proxy & cache backed by `wx-cli` |
