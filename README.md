<p align="left">
  <img src="assets/logo.svg" alt="wx-db logo" width="72" height="72" />
</p>

# wx-db

A local-first, single-owner personal WeChat archive built in Rust (`#![forbid(unsafe_code)]`).

`wx-db` collects WeChat 4.2.1 chats, media, contacts, group memberships, avatars, stickers, Moments, official-account articles, and WeChat Pay statements into a single directly readable SQLite database (`archive.db`) and content-addressed object store (`objects/`), paired with Tantivy + SQLite FTS5 full-text search, an embedded Web UI + HTTPS/2 sync server, and optional local Whisper + OCR enrichment.

## Highlights

- **Single-file normalized SQLite + immutable `objects/`**: 34 `STRICT` tables + 2 FTS5 virtual tables (36 tables total, schema v12 including `emoticon_fetch_state`), WAL mode, in-process Single-Writer Actor holding a persistent warm `ArchiveDb` and single POSIX `write.lock`.
- **Read-only macOS WeChat 4.2.1 & iOS collector**: Zero-temp-file SQLCipher 4.x decryption via a custom read-only `sqlite3_vfs` (`<= 1 MiB` LRU page cache) & commit-ordered WAL B-tree tailing, V1/V2/XOR `.dat` & WXGF HEVC media decoding, unencrypted iOS Finder backup import, and crash-safe HTTPS/2 sync (`POST /api/sync/ingest-stream` + blob deduplication + resumable 8 MiB chunked uploads).
- **Complete display & social context**: Contact/group avatars, group owners & full member lists (with shared-group lookup), group announcements, friend labels, contact signatures/regions, pinned sessions, transfer/red-envelope status badges, offline emoticon packs/originals, group solitaires, friend requests, and Moments timeline + likes/comments/notifications.
- **Offline official-account reader**: Polite allowlisted article solidification (`chksm`-preserving URLs, zstd-compressed HTML, local `/blob/<sha256>` image rewriting) plus drag-and-drop `.mhtml` import for captcha-blocked posts.
- **Playable media & local AI search**: Built-in `silk-v3-decoder` + `ffmpeg` lazy transcoding (WeChat SILK voice -> Ogg Opus, WXGF HEVC -> WebP) and an internal Docker sidecar (`wx-db-enrich`) providing offline `whisper.cpp` (`whisper-server`) voice transcription and `RapidOCR` (PP-OCRv6) image OCR.
- **First-class deletion & Restic backups**: Reference-checked `purge-blob` / `purge-record` with anti-resurrection blocklist, full SHA-256 `verify` / `repair`, and streaming Restic backup scripting (`ops/backup-restic.sh`).
- **Optional billing ledger**: Multi-currency reconciliation and CSV/Beancount export isolated in `crates/wx-ledger` (enabled by default via `default = ["ledger"]`; omit with `--no-default-features`).

---

## Quick Start

### 1. Deploy Archive Server + Local AI Sidecar (Linux / Docker)

```bash
# Initialize data directory and build images (on a builder or dev host;
# production runtime hosts use prebuilt images with `docker-compose.yml` only)
mkdir -p /data/wx-db/models
docker compose -f docker-compose.yml -f docker-compose.build.yml build
docker compose run --rm wx-db init --account personal

# Optional: download Whisper large-v3-turbo quantized model for local voice transcription
curl -fL -o /data/wx-db/models/ggml-large-v3-turbo-q5_0.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin

# Set required owner API token and optional least-privilege sync token (e.g. in `.env`)
export WX_DB_API_TOKEN="<strong-random-api-token>"
export WX_DB_SYNC_TOKEN="<separate-random-sync-token>"

# Start Web UI + sync API (:8787) and internal AI sidecar (wx-db-enrich:8788)
docker compose up -d
```

Optional host wrapper (`/usr/local/bin/wx-db`) so remote SSH sync can invoke `wx-db` directly:

```sh
#!/bin/sh
exec docker exec -i wx-db wx-db "$@"
```

### 2. Build & Configure macOS Collector

```bash
cargo build --release --locked
install -m 755 target/release/wx-db ~/.local/bin/wx-db

# Store your 64-hex WeChat 4.2.1 database raw key and HTTPS sync token in macOS Keychain
wx-db wechat key-set --account personal
wx-db wechat sync-token-set

# Run read-only diagnostics (verifies DB decryption and V2 media key discovery)
wx-db wechat doctor \
  --wechat-dir "$HOME/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<account_dir>" \
  --account personal \
  --wxid <your_wxid>

# Run an incremental HTTPS/2 sync to your Linux archive server
wx-db wechat sync \
  --wechat-dir "$HOME/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<account_dir>" \
  --account personal \
  --wxid <your_wxid> \
  --spool "$HOME/Library/Application Support/wx-db" \
  --server https://wx.example.com
```

For automatic background sync on login, customize [ops/launchd/com.wx-db.sync.plist](ops/launchd/com.wx-db.sync.plist), copy it to `~/Library/LaunchAgents/com.wx-db.sync.plist`, grant **Full Disk Access** to `~/.local/bin/wx-db` in macOS *System Settings -> Privacy & Security -> Full Disk Access* (required by macOS TCC to read `~/Library/Containers/com.tencent.xinWeChat/`), and load it with:

```bash
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.wx-db.sync.plist
```

---

## CLI Reference

All commands accept `--root <dir>` (default `.`; inside Docker, `ENTRYPOINT` sets `--root /data/wx-db`).

### Archive & Collection
- `wx-db init --account <name>` — initialize a fresh archive root.
- `wx-db ingest [file|-]` — monotonically ingest JSONL records from a file or stdin and sync Tantivy.
- `wx-db status` — print archive health, counts, and verify/backup timestamps as JSON.
- `wx-db wechat key-set --account <name>` — store the 64-hex WeChat DB key in macOS Keychain.
- `wx-db wechat sync-token-set` — store `WX_DB_SYNC_TOKEN` in macOS Keychain for HTTPS sync.
- `wx-db wechat doctor --wechat-dir <dir> --account <name> --wxid <wxid>` — read-only decryption & media-key check.
- `wx-db wechat collect --wechat-dir <dir> --account <name> --wxid <wxid> --state <json> [--since <ts>]` — standalone single-Mac collect directly into `--root`.
- `wx-db wechat sync --wechat-dir <dir> --account <name> --wxid <wxid> --spool <dir> --server <url> [--sync-token <tok>] [--since <ts>]` — pure-RAM HTTPS/2 incremental sync (with disk spillover recovery).
- `wx-db wechat watch --wechat-dir <dir> --account <name> --wxid <wxid> [--spool <dir>] [--server <url>] [--sync-token <tok>]` — sub-second WAL B-tree realtime watcher with memory-first HTTPS/2 delivery.
- `wx-db wechat ios-doctor --backup-dir <dir> --wxid <wxid> [--dict-dir <dir>]` — read-only diagnostic for an unencrypted iOS Finder backup.
- `wx-db wechat ios-collect --backup-dir <dir> --wxid <wxid> --state <json> [--since <ts>] [--force]` — standalone local import from an unencrypted iOS Finder backup into `--root`.
- `wx-db wechat ios-sync --backup-dir <dir> --wxid <wxid> --spool <dir> --server <url> [--sync-token <tok>] [--since <ts>]` — streaming, resumable HTTPS/2 import from an unencrypted iOS Finder backup.

### Articles, Emoticons & Local AI Enrichment
- `wx-db fetch-articles [--limit 20] [--min-delay-ms 2000] [--max-delay-ms 5000]` — politely download pending/partial official-account articles and images.
- `wx-db import-html <file> [--mhtml] [--publisher <id>] [--url <url>] [--force]` — import a browser-saved `.html` or `.mhtml` article offline.
- `wx-db fetch-emoticons [--limit 100] [--delay-ms 150] [--seed-from-messages]` — archive custom and chat-observed emoticon originals into `objects/`.
- `wx-db enrich --kind <ocr|transcript> (--endpoint <url> | --cmd <template>) [--model <name>] [--limit 100] [--min-bytes 10240] [--room <id>] [--since <ts>] [--force]` — run resumable offline OCR or Whisper transcription and re-index referencing messages.
- `wx-db reparse-messages` — re-parse rich XML message text and backfill missing `chksm` signatures on existing article URLs.

### Search, Reading & Annotations
- `wx-db web [--bind 127.0.0.1:8787] [--token <secret>] [--sync-token <secret>] [--no-auth]` — start the HTTP/2 backend server: Web UI, read API (`WX_DB_API_TOKEN`), and `/api/sync/*` ingestion API (`WX_DB_SYNC_TOKEN`) backed by an in-process Single-Writer Actor.
- `wx-db search <query> [--room <id>] [--sender <handle>] [--after <ts>] [--before <ts>] [--kind <body|ocr|voice|forward>] [--has-image] [--same-image] [--exclude <terms>] [--limit 30] [--relevance]` — search messages via Tantivy.
- `wx-db article-search <query> [--publisher <id>] [--limit 20] [--relevance]` — search captured articles.
- `wx-db context <message_id> [--before 20] [--after 20]` — print surrounding conversation rows.
- `wx-db contacts <query> [--room <id>] [--limit 20]` — pinyin / initials / historical alias contact lookup.
- `wx-db annotate --kind <message|article> <id> [--note <text> | --clear-note] [--tag <t>...]` — update owner notes and tags.

### Integrity, Deletion, Backups & Billing
- `wx-db verify` — verify SHA-256 of every present blob in `objects/`.
- `wx-db repair <replacement_file>` — park a corrupt blob and restore a verified copy.
- `wx-db compact-index` — merge eligible existing Tantivy message index segments offline without reindexing.
- `wx-db rebuild` — rebuild `views/tantivy` offline and atomically swap the active symlink.
- `wx-db snapshot <dest_db> [--corrupt-exclude <file>]` — export a consistent SQLite snapshot and Restic exclude list.
- `wx-db purge-blob <sha256> [--reason <text>] [--block-rescan]` — physically remove a blob while retaining message text.
- `wx-db purge-record --kind <message|article> <id> [--block-rescan] [--vacuum]` — permanently erase a record and newly unreferenced blobs.
- `wx-db import-csv <file> [--source wechat_pay_csv] [--period-start <ts>] [--period-end <ts>] [--note <text>]` — archive a billing CSV.
- `wx-db ledger` / `wx-db ledger-export <csv|beancount>` — optional multi-currency billing report (enabled by default via `default = ["ledger"]`; omit with `--no-default-features`).

---

## Documentation

- [ARCHITECTURE.md](ARCHITECTURE.md) — system design, 36-table SQLite schema (34 `STRICT` + 2 FTS5), merge invariants, and security model.
- [docs/api.md](docs/api.md) — complete HTTP JSON API reference for integrating external tools and projects.
- [docs/wechat-source.md](docs/wechat-source.md) — macOS WeChat 4.2.1 encryption and media decoding details.
- [docs/search-and-media.md](docs/search-and-media.md) — Tantivy search contract, derivatives, and enrichment pipeline.
- [docs/articles-and-ops.md](docs/articles-and-ops.md) — article solidification and Restic backup operations.

## Development & Verification

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo test --workspace --locked --offline
```

## License

Licensed under the [MIT License](LICENSE). Intended solely for read-only personal archival of your own local data.
