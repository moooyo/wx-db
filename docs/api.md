# wx-db HTTP API Reference

This document describes the HTTP JSON & media streaming API exposed by `wx-db web` (default `127.0.0.1:8787`, or `http://<archive-host>:8787` when running in Docker) so external tools, scripts, and sibling projects can query or integrate with the archive.

---

## General Conventions

- **Base URL**: `http://127.0.0.1:8787` (or your LAN host, e.g. `http://<archive-host>:8787`).
- **Format**: JSON (`application/json`) for all `/api/*` endpoints, except `POST /api/articles/import-mhtml` which accepts raw `.mhtml` bytes.
- **Timestamps**: Unix seconds (`sent_ts`, `posted_ts`, `published_ts`, `active_ts`, `pinned_ts`, `begin_ts`) unless suffixed with `_ms` (Unix milliseconds).
- **Error Responses**: Plain-text error message with status code:
  - `400 Bad Request` — invalid parameter, invalid SHA-256, or query error
  - `404 Not Found` — entity or blob not found
  - `416 Range Not Satisfiable` — invalid `Range` header on `/blob/{sha256}`
  - `503 Service Unavailable` — Tantivy search index unavailable (run `wx-db rebuild`)

### Authentication & Transport Security

`wx-db web` supports optional constant-time API token authentication via `--token <TOKEN>` or the `WX_DB_API_TOKEN` environment variable.

When a token is configured, **all `/api/*` and `/blob/*` routes** require one of:
- `Authorization: Bearer <token>`
- `X-API-Token: <token>`
- `Cookie: wx_db_token=<token>` (set via `POST /api/auth/login`)

Missing or invalid credentials return `401 Unauthorized` with `WWW-Authenticate: Bearer realm="wx-db"`.

- **`POST /api/auth/login`** — Body: `{"token": "<token>"}`. Verifies the token and sets an `HttpOnly; SameSite=Strict` `wx_db_token` cookie (30 days).
- **`POST /api/auth/logout`** — Clears the `wx_db_token` cookie.

#### Integrating with Caddy + Tinyauth (Zero-Prompt Web UI + Bearer API)

Place Caddy with TLS in front of `wx-db` so browsers authenticate seamlessly via your existing `tinyauth` `forward_auth` while external projects call the API directly with `Authorization: Bearer <token>`:

```caddyfile
@wxdb host wx.example.com
handle @wxdb {
    @has_token header Authorization Bearer*
    handle @has_token {
        reverse_proxy http://<archive-host>:8787
    }
    handle {
        import tinyauth
        reverse_proxy http://<archive-host>:8787 {
            header_up Authorization "Bearer <WX_DB_API_TOKEN>"
        }
    }
}
```

When `WX_DB_API_TOKEN` is **not** set, the server runs unauthenticated plaintext HTTP intended strictly for `127.0.0.1` loopback use.

---

## 1. Archive Health

### `GET /api/status`

Returns high-level archive counts and integrity/backup timestamps.

```json
{
  "archive_uid": "00000000-0000-4000-8000-000000000001",
  "account": "personal",
  "messages": 12500,
  "contacts": 420,
  "blobs_present": 3200,
  "blobs_missing": 0,
  "blobs_purged": 0,
  "articles_total": 180,
  "articles_pending": 12,
  "moments": 95,
  "statements": 0,
  "index_dirty": 0,
  "last_message_ts": 1700000000,
  "last_verify_ms": 1700003600000,
  "last_backup_ms": null,
  "corrupt_blobs": 0
}
```

---

## 2. Rooms & Contacts

### `GET /api/rooms`

Lists up to 200 active conversations ordered by pinned sessions first (`pinned_ts DESC`), then most recent message (`last_ts DESC`).

Response item fields:
- `room_id`, `title`, `kind` (`person | group | biz | service`)
- `avatar_sha256` (`string | null`) — fetch via `GET /blob/{sha256}`
- `announcement`, `announcement_editor`, `announcement_ts`
- `owner` (group owner handle), `member_count`
- `signature`, `region`, `labels_json` (JSON array string of friend label names)
- `pinned_ts`, `is_hidden`, `draft`
- `message_count`, `last_ts`

### `GET /api/rooms/{room_id}/members`

Returns the complete membership list for a group chat, sorted with the group owner first.

```json
[
  {
    "member_id": "wxid_example",
    "display_name": "Alice",
    "room_nickname": "Team Lead Alice",
    "avatar_sha256": "<64-hex>",
    "is_owner": true
  }
]
```

### `GET /api/contacts`

Searches current and historical contact names using literal text, full pinyin, or pinyin initials.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | yes | Name, remark, alias, full pinyin, or initials |
| `room` | string | no | Restrict/boost room-specific nicknames for this `room_id` |
| `limit` | integer | no | Max hits (default `20`) |

Response items: `handle`, `display_name`, `matched_name`, `is_historical`, `room_id`, `score`.

### `GET /api/contacts/{handle}/profile`

Returns a contact's profile along with all shared group chats.

```json
{
  "handle": "wxid_example",
  "kind": "person",
  "alias_id": "alice_wx",
  "nickname": "Alice",
  "remark": "Alice (Work)",
  "avatar_sha256": "<64-hex>",
  "signature": "Stay curious",
  "region": "CN Zhejiang Hangzhou",
  "labels_json": "[\"Colleagues\"]",
  "extra_json": "{\"remark_desc\":\"...\"}",
  "shared_rooms": [
    ["12345@chatroom", "Engineering Group"]
  ]
}
```

---

## 3. Chat Messages & Unified Search

### `GET /api/rooms/{room_id}/messages`

Fetches chronological messages for a room using keyset pagination.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `limit` | integer | no | Page size (default `50`) |
| `before_ts` | integer | no | Cursor `sent_ts` of the earliest loaded message |
| `before_seq` | integer | no | Cursor `sort_seq` (must supply all three `before_*` params together) |
| `before_id` | integer | no | Cursor `id` |

Response item fields:
- Core message fields: `id`, `msg_key`, `room_id`, `sender`, `server_id`, `msg_type`, `sub_type`, `sent_ts`, `sort_seq`, `outgoing`, `recalled`, `text`, `reply_to_key`, `forwarded_json`, `note`, `tags_json`
- Resolved display fields: `sender_name`, `sender_avatar`
- Optional enrichments: `transfer_status` (e.g. `"已收款"`, `"已领完"`), `sticker_sha256` (local blob hash for archived stickers)
- `attachments[]`: `slot`, `role`, `quality` (`none | thumb | original`), `blob_sha256`, `thumb_sha256`, `filename`, `duration_ms`, `width`, `height`, `blob_status`, `ocr_text`, `transcript_text`, `transcript_segments_json`

### `GET /api/messages/{id}/context`

Returns the conversation window surrounding a specific `messages.id` (same response schema as `GET /api/rooms/{room_id}/messages`).

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `before` | integer | no | Rows before target (default `20`) |
| `after` | integer | no | Rows after target (default `20`) |

### `GET /api/search`

Full-text search over chat bodies, image OCR, voice transcripts, and forwarded records via Tantivy.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | yes | Search query (Chinese/English mixed script supported) |
| `room` | string | no | Filter to a single `room_id` |
| `sender` | string | no | Filter to a single sender `handle` |
| `after` | integer | no | Lower bound `sent_ts` (inclusive) |
| `before` | integer | no | Upper bound `sent_ts` (inclusive) |
| `kind` | string | no | One of `body`, `ocr`, `voice`, `forward` |
| `has_image` | boolean | no | Restrict to messages with an image attachment |
| `same_image` | boolean | no | Require all query terms to match inside the same image's OCR (chronological order only) |
| `exclude` | string | no | Space-separated terms to exclude |
| `limit` | integer | no | Max hits (default `30`) |
| `relevance` | boolean | no | Sort by BM25 relevance instead of reverse chronological (default `false`) |

Response:

```json
{
  "total": 12,
  "facets": { "room_1@chatroom": 9, "wxid_bob": 3 },
  "facet_titles": { "room_1@chatroom": "Engineering Group", "wxid_bob": "Bob" },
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
      "snippets": [
        { "kind": "ocr", "text": "Invoice total 520", "spans": [[0, 7]] }
      ]
    }
  ]
}
```

Note: `spans` are UTF-8 byte offsets `[start, end)` within `snippet.text`.

---

## 4. Moments (SNS)

### `GET /api/moments`

Lists Moments in reverse chronological order.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `before_ts` | integer | no | Return posts strictly older than `posted_ts` |
| `limit` | integer | no | Page size (default `40`) |

Response item fields: `id`, `tid`, `author`, `author_name`, `author_avatar`, `posted_ts`, `text`, `location`, `link_title`, `link_url`, `media_json` (array of `{kind, blob_sha256?, url?, thumb_url?, md5?}`), `likes_json`, `like_names` (resolved display names), `comments_json`, `comments_resolved` (`[{user, name, avatar, content, reply_to_name, ts}]`), `note`, `tags_json`.

### `GET /api/moments/search`

Searches Moments (post text, location, link title, and comment text) via Tantivy.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | yes | Search query |
| `limit` | integer | no | Max hits (default `30`) |

Response: `{ "total": <int>, "hits": [ <same enriched moment objects as /api/moments> ] }`.

### `GET /api/moment-notifications`

Lists up to 100 recent Moments like/comment interaction notifications (`id`, `local_id`, `feed_id`, `notif_type`, `ts`, `from_user`, `from_nick`, `to_user`, `to_nick`, `content`).

---

## 5. Official-Account Articles

### `GET /api/articles/search`

Searches captured articles via Tantivy, or browses newest articles directly from SQLite when `q` is omitted or empty.

| Query Param | Type | Required | Description |
| --- | --- | --- | --- |
| `q` | string | no | Search text (empty = list latest articles) |
| `publisher` | string | no | Filter by `publisher_id` |
| `limit` | integer | no | Max hits (default `50` when browsing, `20` when searching) |
| `relevance` | boolean | no | Relevance ranking (default `false`) |

Response: `{ "total": <int>, "hits": [{ "id", "canonical_key", "publisher_id", "publisher_name", "title", "published_ts", "capture_state", "snippets" }] }`.

### `GET /api/articles/{id}`

Returns a sanitized, completely offline-safe HTML rendering of an archived article with all captured image URLs rewritten to `/blob/<sha256>`.

```json
{
  "id": 1,
  "canonical_key": "mp:s:ExampleArticleSlug0001",
  "publisher_id": "gh_example",
  "publisher_name": "Signal Desk",
  "title": "Offline Archiving Guide",
  "author": "Lin",
  "published_ts": 1700000000,
  "capture_state": "complete",
  "safe_html": "<article>...<img src=\"/blob/<sha256>\">...</article>"
}
```

### `POST /api/articles/import-mhtml`

Imports a raw Chromium/Edge `.mhtml` snapshot sent directly as the HTTP request body (`Content-Type: application/octet-stream` or `multipart/related`), archiving HTML and embedded images into `objects/` and upgrading any matching `blocked` / `pending` article to `complete`.

```bash
curl -X POST --data-binary @saved-article.mhtml \
  http://127.0.0.1:8787/api/articles/import-mhtml
```

---

## 6. Transfers, Emoticons, Solitaires & Friend Requests

- `GET /api/transfers?limit=100` — transfer & red-envelope settlement rows (`transfer_id`, `kind`, `room_id`, `payer`, `receiver`, `server_id`, `status_code`, `begin_ts`, `modified_ts`).
- `GET /api/emoticons/packages` — installed store emoticon package metadata (`package_id`, `name`, `author`, `introduction`, `copyright`, `icon_url`, `install_ts`, `item_count`).
- `GET /api/emoticons?package_id=<id>&limit=200` — emoticon rows (`md5`, `package_id`, `caption`, `emoticon_type`, `blob_sha256`, `cdn_url`, `thumb_url`), ordered with locally archived originals first.
- `GET /api/solitaires` — group solitaire records (`sid`, `room_id`, `room_title`, `title`, `header`, `footer`, `content`, `active_ts`).
- `GET /api/friend-requests` — friend verification history (`id`, `username`, `display_name`, `avatar_sha256`, `req_type`, `ts`, `content`, `is_sender`, `scene`, `remark`, `labels_json`).

---

## 7. Blob & Media Streaming

### `GET /blob/{sha256}`

Streams a content-addressed file from `objects/<xx>/<sha256>` with full single-range HTTP `Range` support (`200 OK`, `206 Partial Content`, `416 Range Not Satisfiable`) and `X-Content-Type-Options: nosniff`.

| Query Param | Type | Default | Description |
| --- | --- | --- | --- |
| `raw` | `0 \| 1` | `0` | When `0`, lazily transcodes WeChat SILK v3 to `audio/ogg` (Opus) and raw HEVC/HEIC to `image/webp`. When `1`, always serves original untouched bytes. |

MIME safety: Only allowlisted raster images, audio, and video formats are served `inline`; HTML, SVG, scripts, and arbitrary binaries are forced to `Content-Disposition: attachment` with `application/octet-stream`.

---

## 8. Owner Mutations

These endpoints briefly acquire `write.lock` and sync Tantivy before returning.

### `POST /api/annotate`

Sets or clears an owner note and/or tags on a message or article.

```json
{
  "kind": "message",
  "id": 1024,
  "note": "Tax receipt",
  "tags": ["finance", "2026"]
}
```

### `POST /api/purge-blob`

Physically deletes a blob from `objects/` while retaining message text (`blobs.status = 'purged'`) and returns the matching `restic rewrite --exclude` command.

```json
{
  "sha256": "<64-hex>",
  "reason": "owner purge",
  "block_rescan": true
}
```

### `POST /api/purge-record`

Permanently deletes a `message` or `article`, removes it from Tantivy, deletes any newly unreferenced blobs, and optionally adds its key hash to `purge_blocklist`.

```json
{
  "kind": "message",
  "id": 1024,
  "block_rescan": true
}
```

---

## 9. Internal AI Enrichment Sidecar Contract (`wx-db-enrich`)

External projects can also supply any compatible local HTTP server to `wx-db enrich --endpoint <url>`:

- `GET /health` -> `{"ok": true, "whisper_model_ready": true, "whisper_model": "..."}`
- `POST /ocr` (raw PNG/JPEG/WebP image bytes) -> `{"text": "recognized text..."}`
- `POST /transcribe` (raw 16 kHz mono WAV bytes) -> `{"text": "full transcript", "segments": [{"start_ms": 0, "end_ms": 2400, "text": "..."}]}`
