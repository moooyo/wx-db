# Article Offline Capture, Restic Backups, True Deletion & Operations

**Companion to [ARCHITECTURE.md](../ARCHITECTURE.md)**

---

## 1. Official-Account Article Offline Capture

Official-account articles frequently disappear (author deletion, account ban, or expired image anti-hotlink tokens). Capturing observed links promptly is therefore a core priority, even when the article reader UI is not actively used.

### Discovery Scope
- **Included automatically:** multi-item official-account pushes observed in `biz_message_*.db` **and** official-account article cards shared in private/group chats (`msg_type = 49, sub_type = 5`).
- **Excluded:** no subscription-list mirroring, no historical account crawling, no RSS dependency, and no automated login/session scraping.
- **Lightweight XML extraction (~150 lines):** extract outer `<appmsg>` and nested `<mmreader><category><item>` entries (`title`, `digest`, `url`, `cover`), normalize `mp.weixin.qq.com` URLs to `canonical_key` (`__biz`, `mid`, `idx` stripped of transient tracking parameters), upsert `articles(capture_state = 'pending')`, and link via `article_refs`.

### Polite Linux Fetcher (`wx-db fetch-articles`)
Scheduled by `systemd timer` every 5–10 minutes (or triggered after `ingest` sees new pending articles):
- **Strict safety & rate limits:** 1–2 concurrent requests, 2–5 second randomized delay between fetches, strict host allowlist (`mp.weixin.qq.com`, `mmbiz.qpic.cn`, `mmbiz.qlogo.cn`), reject private/loopback IPs, cap redirects, max 16 MiB HTML and 32 MiB per image.
- **Anti-captcha & deletion classification (reuses `src/article/{body,preflight}.rs`):**
  - Store raw fetched HTML in `objects/` before parsing.
  - Reject verification/captcha challenges (`blocked`, backed off for retry), deletion notices (`deleted`), and login walls — **never** store challenge or error pages as article body text.
  - Extract clean searchable `body_text` and enumerate all illustration URLs (`data-src`, `src`, cover).
- **Per-image partial retry:** download each illustration into `objects/` and record `{"image_url": "sha256"}` in `articles.assets_json`. If all images succeed → `complete`; if any image times out → `partial` (subsequent runs retry only missing image URLs against the already-saved `html_sha256`).
- **Monotonic protection:** once an article is `complete`, later 404s or deletions never overwrite it.
- **Offline rendering:** `wx-db web` renders safely from `html_sha256` + `assets_json` via `body.rs` on demand with **zero external network requests**.

### Manual `.mhtml` Fallback (Reuses `src/mhtml.rs`)
For articles blocked by captchas or login walls, save the page in a browser as `.mhtml` and run:
```sh
wx-db --root "$ARCHIVE_ROOT" import-html --mhtml saved.mhtml
```
(or drag-and-drop it onto the article page in `wx-db web`). The importer matches `Content-Location` to the existing `canonical_key`, stores the MHTML container and embedded PNG/JPEG/WebP images in `objects/`, and upgrades the article to `complete`.

---

## 2. Restic Backups, Verification & Single-File Repair

There is **no custom backup format, no manifest generator, and no standalone Python bundle reader**. `archive.db` is directly readable with any SQLite client, and `objects/<xx>/<sha256>` contains standard files.

### Daily Backup Script (~40 Lines, `systemd timer`)

```sh
#!/usr/bin/env bash
set -euo pipefail

ROOT="/data/wx-db"
SNAP="/tmp/wx-db-snapshot/archive.db"
EXCL="/tmp/wx-db-snapshot/corrupt.exclude"
mkdir -p "$(dirname "$SNAP")"

notify_fail() {
  [ -n "${ALERT_WEBHOOK:-}" ] && curl -fsS -d "wx-db backup failed on $(hostname)" "$ALERT_WEBHOOK" || true
}
trap notify_fail ERR

# 1. Acquire write.lock for a few seconds to create a consistent SQLite snapshot
#    (wx-db snapshot writes a sibling temp file and atomically replaces $SNAP so
#    stale files from an interrupted run never break VACUUM INTO) and export any
#    known corrupt object paths from local_state.json
wx-db --root "$ROOT" snapshot "$SNAP" --corrupt-exclude "$EXCL"

# 2. Incremental encrypted Restic backup (degraded tag if any corrupt blob was excluded)
ARGS=(--tag wx-db)
if [ -s "$EXCL" ]; then
  ARGS+=(--tag degraded --exclude-file="$EXCL")
  [ -n "${ALERT_WEBHOOK:-}" ] && curl -fsS -d "wx-db backup DEGRADED: corrupt blobs excluded; run repair" "$ALERT_WEBHOOK" || true
fi

restic backup "${ARGS[@]}" "$SNAP" "$ROOT/objects"
rm -f "$SNAP" "$EXCL"
```

- **Why a single bad blob never blocks new data:** if monthly integrity checks find one bit-rotted file, `local_state.json` records it; `snapshot` emits its path to `--corrupt-exclude` so Restic keeps backing up today's fresh `archive.db` and all healthy files while tagging the snapshot `degraded` and alerting the owner.
- **Periodic remote verification:** run `restic check --read-data-subset=5%` weekly via `systemd timer`, and rehearse a full restore into an empty scratch directory roughly once a year.

### Simple Integrity Check & Repair (No Tickets)
- **Monthly scrub:** `ionice -c3 wx-db --root "$ROOT" verify` walks `objects/` and compares each file's SHA-256 against its filename and `blobs` table. Any missing/corrupt hash is written to `local_state.json` and exits non-zero (triggering the webhook alert).
- **One-command repair:** extract the good copy from an earlier healthy Restic snapshot, then run:
  ```sh
  restic restore <healthy_snapshot_id> --include "objects/ab/<sha256>" --target /tmp/repair
  wx-db --root "$ROOT" repair /tmp/repair/objects/ab/<sha256>
  ```
  `repair` verifies the replacement's SHA-256 matches the filename, parks the bad copy aside, atomically installs the verified file, and clears the corrupt entry from `local_state.json`.

---

## 3. True Deletion (`purge`) & Anti-Resurrection

Because `wx-db` supports genuine owner deletion across both primary storage and backups:

- **Delete oversized media while keeping message text:**
  ```sh
  wx-db --root "$ROOT" purge-blob <sha256> --reason "large group video"
  ```
  1. Removes `objects/<xx>/<sha256>` and any derivative in `views/derivatives/`.
  2. Sets `blobs.status = 'purged'` (so `verify` never flags it as disk corruption) and optionally inserts `sha256` into `purge_blocklist`.
  3. Prints the exact Restic command to reclaim historical backup space:
     `restic rewrite --exclude "objects/<xx>/<sha256>" && restic forget --tag rewrite --prune`

- **Completely erase a sensitive message or article:**
  ```sh
  wx-db --root "$ROOT" purge-record --message <id> [--block-rescan]
  ```
  1. Deletes the row from `messages` (or `articles`), removes the document from Tantivy via `index_dirty`, and deletes a blob from `objects/` **only** when zero references remain across all six reference sites (`message_attachments.blob_sha256`, `message_attachments.thumb_sha256`, `contacts.avatar_sha256`, `articles.html_sha256`, `json_each(articles.assets_json)`, and `statements.blob_sha256`), then runs `VACUUM` if requested.
  2. With `--block-rescan`, inserts `SHA-256(msg_key)` (never plaintext) into `purge_blocklist` so future `--since` rescans skip it.
  3. To erase historical traces inside earlier `archive.db` snapshots in Restic, take a fresh clean snapshot and drop pre-purge snapshots explicitly (`restic forget --keep-last 1 --prune`, confirmed manually by the owner).

---

## 4. Host Scheduling & Alerting Checklist

| Host | Scheduler | Job | Cadence | Alert Condition |
|---|---|---|---|---|
| **Mac** | `WxDbSync.app` / `launchd` | `wx-db wechat watch` (250ms WAL) + `wx-db wechat sync` (HTTPS/2) | Realtime + every 30 min | Consecutive failures > 24 h, or WeChat schema change |
| **Linux** | `systemd timer` | `wx-db fetch-articles` | Every 5–10 min | Sustained captcha block or disk headroom low |
| **Linux** | `systemd timer` | Restic daily backup script | Daily | Backup exit != 0 or `degraded` tag (corrupt blob) |
| **Linux** | `systemd timer` | `ionice -c3 wx-db verify` | Monthly | Any missing or corrupt original detected |
| **Linux** | `systemd timer` | `restic check --read-data-subset=5%` | Weekly | Restic repository integrity error |
| **Linux** | `systemd service` (optional) | `wx-db web --bind 127.0.0.1:8787` | On demand / loopback | None (read-only UI; never blocks intake or backup) |

---

## 5. Cold Year Candidates

Export one UTC year from an existing, standalone SQLite archive snapshot at the current schema version. Use a restored backup or a snapshot you already have; do not point this command at a live WAL database. The source is opened read-only, and the command does not create another full archive snapshot.

```sh
wx-db export-cold-year --year 2024 --snapshot /path/to/snapshot.db --output /private/staging/year-2024.db
```

The command writes only the selected year's messages and their dependent rows (compressed originals, attachments, referenced blob metadata, tags, and article links). Nonpositive timestamps are omitted. Blob bytes remain in `objects/`. The command builds the timeline index once, publishes the completed candidate read-only without replacing an existing file, and prints row counts and file size as JSON. Leave disk space for the candidate and SQLite's temporary work.

Preview a room using explicit candidates from the same snapshot. The command returns a JSON array in chronological order. Repeat `--cold` to include additional years; use `--before` with the first row's `sent_ts:sort_seq:id` for an older page or `--after` with the last row's key for a newer page. Existing live rows take precedence by message ID, including when a live edit changes a row's position or sender.

```sh
wx-db --root /path/to/archive cold-timeline ROOM --cold /private/staging/year-2024.db --limit 50
```

A candidate is an independent private copy, not an active shard. Keep it outside the managed archive: the service, Restic job, and purge commands do not track it. The preview can show an old copy of a message that was subsequently purged; discard or regenerate candidates after purges or ID reuse. No data is moved out of the hot database. Production activation still requires a cutover that preserves stable identities, late updates, blob reference checks, and permanent deletion.

---

## 6. Offloaded Production Docker Builds & Deployment

Production runtime hosts should **never** run `cargo build --release` or `docker compose build` directly: Rust release builds cause sharp RAM/CPU spikes and heavy Docker layer/build-cache churn on production disks.

- **`docker-compose.yml` is runtime-only:** It references prebuilt image tags (`${WX_DB_IMAGE:-wx-db:latest}`, `${WX_DB_ENRICH_IMAGE:-wx-db-enrich:latest}`) and omits `build:` directives so production `docker compose up -d` can never trigger local compilation.
- **`docker-compose.build.yml` is builder-only:** Use `-f docker-compose.yml -f docker-compose.build.yml build` only on a dedicated Linux builder host or local dev machine.
- **Standard release command (`ops/deploy-remote.sh`):** Builds from a clean `git archive` on `BUILD_HOST`, streams the image via `docker save | gzip -1` → `gunzip | docker load` directly to `DEPLOY_HOST`, and recreates the service with `docker compose up -d --no-build`:
  ```sh
  BUILD_HOST=<builder-ssh-alias> \
  DEPLOY_HOST=<runtime-ssh-alias> \
  DEPLOY_DIR=/path/to/compose \
    ops/deploy-remote.sh --ref HEAD
  ```
  Pass `--with-enrich` to also rebuild and ship the `wx-db-enrich` sidecar image, or `--dry-run` to inspect the release steps without executing remote changes.

