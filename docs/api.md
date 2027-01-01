# wx-db HTTP API Reference

This document describes the HTTP JSON & media streaming API exposed by `wx-db web` (default `127.0.0.1:8787`, or `http://<archive-host>:8787` when running in Docker) so external tools, scripts, and sibling projects can query or integrate with the archive.

---

## General Conventions

- **Base URL**: `http://127.0.0.1:8787` (or your LAN host, e.g. `http://<archive-host>:8787`).
- **Format**: JSON (`application/json`) for all `/api/*` endpoints, except `POST /api/articles/import-mhtml` which accepts raw `.mhtml` bytes, and `GET /api/ledger/export` which returns Beancount plain text or CSV.
- **Timestamps**: Unix seconds (`sent_ts`, `posted_ts`, `published_ts`, `active_ts`, `pinned_ts`, `begin_ts`, `occurred_at`) unless suffixed with `_ms` (Unix milliseconds).
- **Error Responses**: Plain-text error message with status code:
  - `400 Bad Request` — invalid parameter, invalid SHA-256, invalid thumbnail size, or query error
  - `404 Not Found` — entity or blob not found
  - `416 Range Not Satisfiable` — invalid `Range` header on `/blob/{sha256}`
  - `503 Service Unavailable` — Tantivy search index unavailable (run `wx-db rebuild`)

### Frontend Hosting & Authentication

The Vite + React SPA is embedded directly into the `wx-db` binary at compile time (`web/dist/`), served at `/` (with History API fallback for client routes) and `/ui/assets/*` (`Cache-Control: public, max-age=31536000, immutable`). All fonts and icons are self-hosted with a strict zero-CDN Content Security Policy (`script-src 'self'; font-src 'self'`).

`wx-db web` enforces constant-time token authentication **by default** with strict least-privilege separation:

- **Web UI & Owner API (`/api/*` except `/api/sync/*`, and `/blob/*`)**: protected by `--token <TOKEN>` or `WX_DB_API_TOKEN`. Accepts `Authorization: Bearer <token>`, `X-API-Token: <token>`, or `Cookie: wx_db_token=<token>` (set via `POST /api/auth/login`). Missing/invalid credentials return `401 Unauthorized` with `WWW-Authenticate: Bearer realm="wx-db"`.
- **Sync Ingestion API (`/api/sync/*`)**: exclusively protected by `--sync-token <TOKEN>` or `WX_DB_SYNC_TOKEN` via `Authorization: Bearer <token>` or `X-Sync-Token: <token>` (never accepts browser cookies or `WX_DB_API_TOKEN`; fails closed with `503 Service Unavailable` if `WX_DB_SYNC_TOKEN` is unset). A sync token cannot read chats, export ledger data, or purge records.
- Starting `wx-db web` without `WX_DB_API_TOKEN` fails closed unless `--no-auth` is explicitly passed (intended strictly for `127.0.0.1` loopback debugging).

### Sync Ingestion Endpoints (`/api/sync/*`)

- **`GET /api/sync/status`** — Archive summary counts (same schema as `GET /api/status`) for collector health checks.
- **`POST /api/sync/blobs/missing`** — Body: `{"sha256": ["<64-hex>", ...]}` (up to 10,000 hashes). Returns `{"missing": [...]}` listing digests absent from `objects/`. Confirms durability before reusing files not yet registered in the archive.
- **`POST /api/sync/attachments/upgrade-targets`** — Body: `{"targets": [{"thumb_sha256": "<64-hex>", "role": "image"|"video", "candidate_bytes"?: <u64>}]}` (up to 128 targets). Returns `{"matches": [{"thumb_sha256", "role", "slot", "msg_key", "source_key?", "room_id", "msg_type", "quality?", "blob_sha256?", "blob_bytes?"}]}` listing archived thumbnail-only attachments (and, when `candidate_bytes` is provided for a newly downloaded HD `_h.dat` image, existing `original` image attachments holding a smaller mid-res blob) that collectors can upgrade.
- **`PUT /api/sync/blobs/{sha256}`** — Streaming single-blob upload (up to 256 MiB; clients use it for blobs `<= 16 MiB`). Verifies SHA-256 on the fly (`422` on mismatch) and confirms the immutable object in `objects/<xx>/<sha256>` before replying.
- **`POST /api/sync/uploads`** — Init/resume a chunked upload (`{"sha256": "<64-hex>", "total_bytes": 123456789}`). Returns `{"status": "uploading"|"complete", "offset": <bytes>, "chunk_size": 8388608}`.
- **`PATCH /api/sync/uploads/{sha256}`** — Append the next chunk (`X-Upload-Offset: <u64>`, optional `X-Chunk-Sha256: <64-hex>`). Returns `409 Conflict` with `{"expected_offset": <u64>}` if the offset is stale. Offsets report staging progress, not durable publication.
- **`POST /api/sync/uploads/{sha256}/complete`** — Verifies the reassembled `.part` file and durably installs the object without copying the payload or overwriting another verified object.
- **`POST /api/sync/ingest-stream`** (optional `?no_index=1`) — Framed binary stream (`B <sha256> <len>\n<bytes>\n`, `R <len>\n<json>\n`, mandatory terminator `E\n`). Stages blobs privately until the complete stream is accepted, then syncs the objects before committing records via the Single-Writer Actor.
- **`POST /api/sync/batch`** (optional `?no_index=1`) — Commits JSONL (`application/x-ndjson`, optional `Content-Encoding: zstd`) or JSON (`{"records": [...]}`) records via the Single-Writer Actor after blobs are uploaded.

### Authentication Endpoints (`/api/auth/*`)

- **`GET /api/auth/status`** — Unauthenticated probe returning `{"authenticated": true|false, "auth_enabled": true|false}` (also used by container `HEALTHCHECK`).
- **`POST /api/auth/login`** — Body: `{"token": "<token>"}`. Verifies the token and sets an `HttpOnly; SameSite=Strict` `wx_db_token` cookie (30 days; rate-limited after 10 failures/min).
- **`POST /api/auth/logout`** — Clears the `wx_db_token` cookie.

---

## 1. Archive Health

### `GET /api/status`

Returns archive counts, integrity/backup/ingest timestamps, honest search index readiness, and local enrichment coverage metrics.

```json
{
  "archive_uid": "00000000-0000-4000-8000-000000000001",
  "account": "personal",
  "self_wxid": "wxid_self",
  "messages": 12500,
  "contacts": 420,
  "blobs_present": 3200,
  "blobs_missing": 0,
  "blobs_purged": 0,
  "articles_total": 180,
  "articles_pending": 12,
  "moments": 95,
  "statements": 2,
  "index_dirty": 0,
  "last_message_ts": 1700000000,
  "last_ingest_ms": 1700003500000,
  "last_verify_ms": 1700003600000,
  "last_backup_ms": null,
  "corrupt_blobs": 0,
  "search_p50_ms": 2.4,
  "index": { "state": "ready", "dirty_count": 0 },
  "enrich": {
    "configured": true,
    "ocr_done": 1400,
    "ocr_total": 2100,
    "voice_done": 320,
    "voice_total": 350,
    "ffmpeg_available": true,
    "silk_decoder_available": true
  }
}
```

---

## 2. Rooms, Directory & Contacts

### `GET /api/rooms`

Lists active conversations with pinned sessions first, ordered by most recent message (`last_ts DESC`) within both pinned and unpinned groups. When `q` is given, direct title/remark/pinyin hits rank ahead of label/signature and group-member hits, with ties broken by pinned status then `last_ts DESC`.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | no | Match room title, remark, labels, signature, full/initial pinyin, or group members |
| `kind` | string | no | Filter by `person`, `group`, `biz`, or `service` |
| `pinned` | `0 \| 1` | no | When `1`, restrict to pinned conversations |
| `cursor` | integer | no | Pagination offset cursor |
| `limit` | integer | no | Page size (default `200`, max `1000`) |

Response: `{ "total": <int>, "items": [...], "next_cursor": <string | null> }`.

Each item includes `room_id`, `title`, `kind`, `avatar_sha256`, `announcement`, `announcement_editor`, `announcement_ts`, `owner`, `member_count`, `signature`, `region`, `labels_json`, `pinned_ts`, `is_hidden`, `draft`, `message_count`, `first_ts`, `last_ts`, `last_preview`, `last_message` (`{ sender_name, preview, msg_type, sent_ts }`), and (when `q` is set) `match` (`{ field, text }`).

### `POST /api/rooms/{room_id}/pin`

Pins or unpins a conversation in the Web UI by updating `contacts.pinned_ts` (Web-managed only; WeChat sync does not modify pinned state). Body: `{ "pinned": true | false }`. Response: `{ "ok": true, "room_id": "...", "pinned_ts": <int | null> }`.

### `GET /api/directory`

Unified people and group/official-account lookup across contacts, aliases, labels, signatures, and group memberships (literal, full pinyin, and initials).

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | no | Search string (required unless `room` is supplied) |
| `kind` | string | no | `person`, `group`, `biz`, `service`, or `room` |
| `room` | string | no | Restrict lookup to members of a single group `room_id` |
| `limit` | integer | no | Max hits per section (default `20`, max `200`) |

Response:

```json
{
  "people": [
    {
      "handle": "wxid_example",
      "display_name": "Alice",
      "avatar_sha256": "<64-hex>",
      "dm_room_id": "wxid_example",
      "matched": { "field": "room_nickname", "text": "Team Lead", "room_id": "123@chatroom", "room_title": "Engineering" }
    }
  ],
  "rooms": [
    {
      "room_id": "123@chatroom",
      "title": "Engineering",
      "kind": "group",
      "avatar_sha256": null,
      "member_count": 12,
      "matched": { "field": "title", "text": "Engineering" }
    }
  ]
}
```

### `GET /api/rooms/{room_id}/calendar`

Returns per-month and per-day message counts for a conversation grouped in the caller's timezone offset (`tz` in minutes, e.g. `480` for UTC+8; optional `year` selects which year's `days` map to return, defaulting to the latest year with messages):

```json
{ "years": [2025, 2026], "months": { "2026-12": 387 }, "days": { "2026-12-24": 12 } }
```

### `GET /api/rooms/{room_id}/members`

Returns the membership list for a group chat (sorted with the group owner first) or the two participants (peer and self) for a direct chat (`member_id`, `display_name`, `room_nickname`, `avatar_sha256`, `is_owner`).

### `GET /api/rooms/{room_id}/media`

Paginated conversation media/files/links for the chat info pane.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `kind` | string | no | `image` (default), `video`, `file`, or `link` |
| `cursor` | string | no | Keyset cursor returned in `next_cursor` |
| `limit` | integer | no | Page size (default `60`, max `200`) |

Response: `{ "total": <int>, "items": [{ "message_id", "sent_ts", "sender_name", "sender_avatar?", "blob_sha256", "thumb_sha256", "live_video_sha256?", "filename", "size_bytes", "duration_ms", "width", "height", "link_title", "link_url", "article_id?", "capture_state?" }], "next_cursor": <string | null> }`.

### `GET /api/rooms/{room_id}/media/senders`

Returns sender counts for a conversation's media/files/links tab (`kind`: `image` default, `video`, `file`, or `link`).

Response: `{ "total": <int>, "senders": [{ "handle", "display_name", "room_nickname?", "avatar_sha256?", "is_self", "count" }] }`.

### `GET /api/contacts`

Legacy pinyin contact lookup (`q`, optional `room`, `limit`).

### `GET /api/contacts/{handle}/profile`

Returns a contact's profile (`handle`, `kind`, `alias_id`, `nickname`, `remark`, `avatar_sha256`, `signature`, `region`, `labels_json`, `extra_json`, `dm_room_id`, `first_ts`, `last_ts`, `shared_rooms`).

---

## 3. Chat Messages, Unified Search & Saved Searches

### `GET /api/rooms/{room_id}/messages`

Fetches chronological messages for a room using bidirectional keyset pagination or centered around an anchor message.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `sender` | string | no | Restrict to messages sent by a single `handle` |
| `limit` | integer | no | Page size (default `50`, max `200`) |
| `before_ts`, `before_seq`, `before_id` | integer | no | Load older messages strictly before cursor |
| `after_ts`, `after_seq`, `after_id` | integer | no | Load newer messages strictly after cursor |
| `around` | integer | no | Center window on `messages.id` |

Response items include message fields, `sender_name`, `sender_avatar`, optional `transfer_status`, `sticker_sha256`, `reply_preview`, optional `articles[]` (ordered by `item_index` for single or multi-article subscription feed pushes), and `attachments[]` (with `bytes`, `mime`, `width`, `height`, `ocr_text`, `transcript_text`, `transcript_segments_json`; Live Photo messages pair `slot = "main"` `role = "image"` with `slot = "main_live_video"` `role = "live_video"`).

### `GET /api/messages/{id}`

Returns a single enriched message object with the same schema as `GET /api/rooms/{room_id}/messages`.

### `GET /api/messages/{id}/context`

Returns the conversation window surrounding `messages.id` (`before`, `after`, default `20` each).

### `GET /api/search`

Full-text search over chat bodies, image OCR, voice transcripts, forwarded records, and filenames via Tantivy (Schema v2; existing v1 indexes require a one-time `wx-db rebuild`). Also supports filter-only queries when `q` is omitted or empty.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | no | Search query (optional when at least one filter is active) |
| `room` | string | no | Filter to a single `room_id` |
| `sender` | string | no | Filter to a single sender `handle` |
| `after` | integer | no | Lower bound `sent_ts` (inclusive) |
| `before` | integer | no | Upper bound `sent_ts` (exclusive) |
| `tz` | integer | no | Caller timezone offset in minutes from UTC (clamped to `[-840, 840]`, default `0`; e.g. `480` for UTC+8) used to bucket `facets.month` and `facets.day` |
| `kind` | string | no | One of `body`, `ocr`, `voice`, `forward`, `file` |
| `tag` | string | no | Restrict to entities carrying the exact user tag in `entity_tags` |
| `has_image` | boolean | no | Restrict to messages with an image attachment |
| `same_image` | boolean | no | Require all query terms inside the same image's OCR |
| `exclude` | string | no | Space-separated terms to exclude |
| `limit` | integer | no | Page size (default `30`) |
| `relevance` | boolean | no | Sort by BM25 relevance instead of reverse chronological |
| `facets` | boolean | no | Set `false` to skip facet computation (returns empty facet maps) |
| `cursor` | string | no | Continuation cursor from `next_cursor` |

Response includes **disjunctive** structured facets (each facet dimension drops its own active filter; `month` and `day` drop both `after` and `before` and bucket timestamps in the caller's `tz` offset):

```json
{
  "total": 12,
  "facets": {
    "room": { "room_1@chatroom": 9 },
    "sender": { "wxid_bob": 3 },
    "kind": { "body": 8, "ocr": 2, "voice": 1, "file": 1 },
    "month": { "2026-12": 7, "2026-11": 5 },
    "day": { "2026-12-24": 4, "2026-12-18": 3, "2026-11-29": 5 }
  },
  "facet_titles": { "room_1@chatroom": "Engineering Group", "wxid_bob": "Bob" },
  "next_cursor": "c:1700000000:12:1024",
  "hits": [
    {
      "id": 1024,
      "msg_key": "srv:room_1@chatroom:9001",
      "room_id": "room_1@chatroom",
      "room_title": "Engineering Group",
      "room_avatar": "<64-hex>",
      "sender": "wxid_bob",
      "sender_name": "Bob",
      "sender_avatar": "<64-hex>",
      "sent_ts": 1700000000,
      "recalled": false,
      "forward_title": null,
      "attachment": { "blob_sha256": "<64-hex>", "thumb_sha256": null, "filename": "receipt.png", "size_bytes": 18234, "mime": "image/png", "width": 800, "height": 600 },
      "snippets": [
        { "kind": "ocr", "text": "Invoice total 520", "spans": [[0, 7]], "offset_ms": null }
      ]
    }
  ]
}
```

Note: `spans` are UTF-8 byte offsets `[start, end)` within `snippet.text`. Voice hits include `offset_ms` pointing to the matching transcript segment when segment timings are available.

### `GET /api/search/counts`

Accepts the same filter parameters as `GET /api/search` and returns cross-domain hit counts for the search scope tabs:

```json
{ "messages": 11, "contacts": 3, "images": 2, "files": 2, "moments": 2, "articles": 3, "ledger": 2 }
```

### `GET /api/search/overview`

Aggregated overview endpoint for the "All" search tab. Accepts the same filter parameters as `GET /api/search` (including `tz` for timezone-aligned `month_facets`, and `facets=true` to populate disjunctive `messages.facets` — including `facets.day` — and `messages.facet_titles`) and returns `counts` plus top previews across `messages`, `directory`, `images`, `files`, `moments`, `articles`, `transfers`, and `ledger` in a single HTTP round-trip and single `ReadPool` lease.

### `GET /api/admin/search-metrics`

Uses the web API authentication policy, not the sync token. Returns the published message index's `segments` (`null` if no reader is available): `total_segments`, `base_segments` (at least 200,000 live documents per segment), `mergeable_segments` (below that size, regardless of whether a merge is currently due), `tiny_segments` (fewer than 32 live documents, included in `mergeable_segments`), and `documents` (total live documents).

`latency.with_facets` and `latency.without_facets` each contain `samples`, `p50_ms`, and `p95_ms` from the last `window_size` successful, nonempty `GET /api/search` queries in that group. The timing includes Tantivy, facets when enabled, and SQLite hit hydration; it excludes reader refresh, request queueing, response serialization, and network time. Percentiles are `null` until there are samples. The windows are in memory, reset on restart, and do not store query text. Reading this endpoint does not open the database or trigger compaction.

### Saved Searches & Tags

- `GET /api/saved-searches` — Lists saved searches stored in `archive.db` (`saved_searches`), computing scope-aware `new_count` (new matches strictly after `last_seen_ts` within `filters.scope`; `"contacts"` returns `0`).
- `POST /api/saved-searches` — Body: `{ "name", "q", "filters": { "scope", "kind", "tag", "room", "sender", "after", "before", "has_image", "exclude" } }`. Optional `filters.scope` accepts `"all"` (default), `"messages"`, `"contacts"`, `"images"`, `"files"`, `"moments"`, `"articles"`, or `"ledger"` (unknown non-empty values return `400 Bad Request`).
- `PATCH /api/saved-searches/{id}` — Updates `name` and/or `last_seen_ts` (preserving persisted `filters`, including `scope`).
- `DELETE /api/saved-searches/{id}` — Deletes a saved search.
- `GET /api/tags` — Returns `[{ "tag", "count" }]` aggregated across messages, articles, and moments.

---

## 4. Moments (SNS)

- `GET /api/moments?author=&before_ts=&limit=40` — Reverse chronological Moments feed with resolved `like_names` and `comments_resolved`. `author` accepts a handle or `self`. Each `MomentRow` includes optional `article_id` and `cover_sha256` when `link_url` matches an archived article (via normalized `canonical_key` or `canonical_url` fallback; `cover_sha256` is populated only when a `present` article asset blob exists and both fields are omitted when absent).
- `GET /api/moments/stats?author=&tz=480` — Returns `{ "years", "months", "authors" }` for the Moments month bar chart and author list (`author=self` resolves to the archive owner).
- `GET /api/moments/search?q=&author=&tag=&after=&before=&cursor=&limit=30` — Full-text (SQLite FTS5) or filter-only Moments search returning `{ "total", "hits", "month_facets", "next_cursor" }`, with each hit hydrated with optional `article_id` and `cover_sha256`.
- `GET /api/moment-notifications?cursor=&limit=50` — Paginated like/comment notifications returning `{ "total", "items", "next_cursor" }`. Use `limit=0` to fetch only the total, without reading or sorting the notification list.

---

## 5. Official-Account Articles

- `GET /api/articles/search?q=&publisher=&state=&tag=&after=&before=&cursor=&limit=&relevance=&count=` — Searches article text or browses from SQLite when `q` is empty. `state` accepts `all`, `complete`, `todo` (`pending|partial|blocked|failed`), or an exact `capture_state`. Returns `{ "total", "hits", "next_cursor", "state_counts", "month_facets" }`, where each hit includes optional `cover_sha256`. For browsing, `count=false` skips both totals and returns `total: 0` and `state_counts: {}`; pagination is unchanged.
- `GET /api/articles/{id}` — Returns sanitized offline `safe_html`, `missing_images` count, `asset_count`, `refs` (messages where the article was shared, including `room_avatar`), `note`, and `tags_json`.
- `POST /api/articles/{id}/refetch` — Resets a non-deleted article's `capture_state` to `pending` so the scheduled/CLI `wx-db fetch-articles` runner retries it (`{ "queued": true }`).
- `POST /api/articles/import-mhtml` — Imports raw Chromium/Edge `.mhtml` bytes directly in the request body.

---

## 6. Read-Only Ledger, Transfers & Archive Extras

Web ledger endpoints are strictly **read-only** (billing CSV statements are imported via CLI `wx-db import-csv`) and backed by an in-memory `Report` cache invalidated automatically whenever the `statements` table changes.

- `GET /api/ledger` — Full cached `wx_ledger::Report` plus `statements` metadata (`{ "enabled", "report", "statements" }`).
- `GET /api/ledger/summary?month=YYYY-MM&currency=CNY` — Monthly/currency totals (`expense_minor`, `income_minor`, `refund_minor`, `net_expense_minor`), `by_month` breakdown, available `months`/`currencies`, `balance_verified`, and tab counts (`entries`, `transfers`, `red_packets`, `issues`).
- `GET /api/ledger/entries?month=&currency=&q=&cursor=&limit=100` — Paginated confirmed settlements (`{ "total", "items", "month_facets", "next_cursor" }`).
- `GET /api/ledger/issues` — Read-only reconciliation diagnostics (`issues`, `pending_refunds`, `match_candidates`, `parse_issues`), enriched with optional `entry_ref` (`{ entry_id, occurred_at, month, counterparty, amount_formatted, currency }`) when linked to a confirmed settlement.
- `GET /api/ledger/statements` — Imported statement files paired with per-file `statement_controls` verification status.
- `GET /api/ledger/export?format=beancount|csv&from=&to=` — Downloads Beancount or CSV ledger export, optionally filtered by Unix seconds `[from, to)`.
- `GET /api/transfers?kind=&direction=&after=&before=&tz=&q=&cursor=&limit=100` — Transfer and red-envelope records (`kind`: `transfer` or `red_envelope` / `red_packet`; `direction`: `in` or `out`) returning `{ "total", "items", "summary": { "in_count", "in_sum_cents", "out_count", "out_sum_cents", "settled_in_sum_cents", "settled_out_sum_cents", "unsettled_count", "expired_count", "by_currency", "by_month" }, "next_cursor" }`. Each item includes `amount`, `amount_cents`, `currency`, `memo`, `direction`, `is_mine`, `counterpart_name`, `room_title`, `message_id`, and `status_text`.
- `GET /api/emoticons/packages` & `GET /api/emoticons?package_id=&limit=200` — Archived store emoticon packages and items.
- `GET /api/solitaires?room=&limit=100` — Group solitaire records, optionally filtered by `room`. Each `SolitaireRow` includes an optional `message_id` pointing to the best matching `#接龙` / `#Group Note` chat message in that room (omitted when no matching message exists).
- `GET /api/friend-requests?limit=500&direction=&q=` — Friend verification history (`limit` default `500`, max `2000`; `direction`: `in` or `out`; `q` filters by display name, `remark`, username, or greeting text). `display_name` prioritizes contact remark/nickname, then `friend_requests.remark` (captured `fromnickname` for stranger IDs), then `username`.

---

## 7. Blob Streaming & Thumbnails

- `GET /blob/{sha256}` — Streams a content-addressed file from `objects/<xx>/<sha256>` with HTTP `Range` support (`200`, `206`, `416`) and `X-Content-Type-Options: nosniff`.
  - `raw=0|1` (default `0`): lazily transcodes SILK v3 to `audio/ogg` (Opus) and raw HEVC/HEIC to `image/webp`.
  - `thumb=240|480|800` (optional): lazily generates and caches a longest-edge WebP thumbnail in `views/derivatives/`. Non-allowlisted pixel sizes return `400 Bad Request`.
- `GET /api/blobs/{sha256}/refs` — Lists every message (`original` / `forward`), moment (`moment`), article, contact, emoticon, or statement referencing `sha256`.
- `POST /api/blobs/refs-batch` — Body: `{"shas": ["<64-hex>", ...]}` (max 64 digests). Batch-resolves references for multiple blobs, returning `{"refs": {"<sha256>": [...]}}`.

---

## 8. Owner Mutations & Admin Maintenance

All endpoints below require the owner web API token (`WX_DB_API_TOKEN`, never `WX_DB_SYNC_TOKEN`) and serialize writes through the in-process Single-Writer Actor (`WriteActor`).

### Owner Mutations

- `POST /api/annotate` — Sets or clears `note` and/or `tags` on a `message` or `article`.
- `POST /api/purge-blob` — Physically deletes a blob from `objects/` while retaining message text.
- `POST /api/purge-record` — Permanently deletes a `message` or `article`, removes it from Tantivy, deletes unreferenced blobs, and optionally adds its key hash to `purge_blocklist`.

### Admin Maintenance Endpoints (`/api/admin/maintenance/*`)

Long-running maintenance jobs execute heavy I/O lock-free outside `WriteActor` and return `409 Conflict` if the same job is already running. Passing `?async=1` starts the job in the background and immediately returns `202 Accepted` with `{"accepted": true, "job": "<name>"}` (recommended behind reverse proxies).

- **`GET /api/admin/maintenance/status`** — Returns persisted and live execution state for all maintenance jobs (`{"jobs": {"<name>": {"running", "last_run_ms", "last_error", "last_error_code", "run_count", "progress"}}}`).
  - `progress`: ephemeral live progress `{ "done": <int>, "total": <int> }` while `running` is `true` and the job has a known non-zero denominator (`null` while initializing, indeterminate, or finished).
  - `last_error_code`: persisted structured `MaintenanceErrorCode` (`"service_unreachable" | "source_blocked" | "rate_limited" | "busy" | "cancelled" | "io_error" | "internal" | null`) paired with `last_error` and cleared on the next successful run.
- **`GET /api/admin/maintenance/snapshot`** — Streams a consistent `application/vnd.sqlite3` snapshot of `archive.db` directly over HTTP via `WriteActor` (`Cache-Control: no-store`). Sets `X-Wx-Db-Corrupt-Blobs` (comma-separated SHA-256 hex list) when corrupt blobs are recorded so `ops/backup-restic.sh` can build its exclude file atomically.
- **`POST /api/admin/maintenance/flush-index`** — Publishes all pending Tantivy message changes (`sync_dirty`) and compacts eligible message segments, returning `{"indexed_dirty": <int>, "merged_segments": <int>}`.
- **`POST /api/admin/maintenance/verify`** (optional `?async=1`) — Verifies SHA-256 integrity of every `status = 'present'` blob in `objects/` and updates `local_ops`.
- **`POST /api/admin/maintenance/rebuild`** (optional `?async=1`) — Builds a fresh Tantivy message index generation offline, reconciles concurrent mutations under `WriteActor`, and atomically swaps `views/tantivy`.
- **`POST /api/admin/maintenance/fetch-articles`** (optional `?async=1`, `?partial_id=<article_id>`) — Runs a polite official-account article capture round for pending articles, or (when `partial_id` is supplied) retries only missing image URLs for that partial article under the `refill-article-images` job lock.
- **`POST /api/admin/maintenance/fetch-emoticons`** (optional `?async=1`) — Downloads up to 100 pending emoticon originals from allowlisted WeChat CDN hosts into `objects/`.
- **`POST /api/admin/maintenance/enrich?kind=ocr|transcript`** (required `kind`, optional `?async=1`) — Runs resumable image OCR (`kind=ocr`, job key `enrich-ocr`) or voice transcription (`kind=transcript`, job key `enrich-transcript`) independently against `WX_DB_ENRICH_ENDPOINT`. Returns `400 Bad Request` if `kind` is missing or invalid, `503 Service Unavailable` if `WX_DB_ENRICH_ENDPOINT` is not configured, and `409 Conflict` if that specific job key is already running (OCR and voice can run concurrently). With `?async=1`, responds `202 Accepted` with `{"accepted": true, "job": "enrich-ocr" | "enrich-transcript"}`.
- **`POST /api/admin/maintenance/repair-image-originals`** (optional `?async=1`) — Upgrades existing `thumb` (and smaller mid-res `original`) image attachments in place by reusing the largest already-archived `original` blob sharing the exact same `thumb_sha256` (skipping `< 1 KiB` thumbnails and purged blobs), returning `{"thumbs_upgraded", "hd_upgraded", "messages_dirtied", "indexed_dirty"}`.
- **`POST /api/admin/maintenance/prune-orphan-blobs`** (optional `?async=1`, `?min_age_secs=86400`, `?limit=0`, `?dry_run=1`) — Removes unreferenced non-`purged` blobs across all 8 schema reference sites (along with their physical files in `objects/`, cached derivatives, and `enrich_attempts` rows) once older than `min_age_secs`, returning `{"candidates", "candidate_bytes", "removed_blobs", "removed_files", "bytes_reclaimed", "skipped_recent", "dry_run"}`.

---

## 9. Internal AI Enrichment Sidecar Contract (`wx-db-enrich`)

External projects can supply any compatible local HTTP server to `wx-db enrich --endpoint <url>`:

- `GET /health` -> `{"ok": true, "whisper_model_ready": true, "whisper_model": "..."}`
- `POST /ocr` (raw PNG/JPEG/WebP image bytes) -> `{"text": "recognized text..."}`
- `POST /transcribe` (raw 16 kHz mono WAV bytes) -> `{"text": "full transcript", "segments": [{"start_ms": 0, "end_ms": 2400, "text": "..."}]}`
