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
Ingest discovers articles but does not start a fetch. Ordinary scheduled capture is off by default. Set `WX_DB_AUTO_FETCH_ARTICLES_SECS=60` to enable one round per minute; larger intervals are allowed, and a delayed or skipped round is never replayed. Do not run the legacy batch timer alongside this scheduler.

- **Scheduled capture:** Up to two articles per round from the last 30 days (`published_ts`), prioritizing fresh `pending` rows newest-first and then retrying due `failed`/`blocked` signed or short URLs according to `article_fetch_state` exponential backoff (excluding permanently unsupported templates such as video or paywall pages and unsigned long `/s?...` URLs). The network budget is 50 seconds per round; a captured page with unfinished images moves to the independent refill queue. Fetched HTML is stored zstd-compressed in `objects/` (transparently decoded on render and image refill alongside existing plain HTML and `.mhtml` containers). This is at most 20 attempts per ten minutes, not a completion target. No new archive indexes are required.
- **Request pacing:** The Web capture and refill lanes share a three-second minimum gap between page requests and a two-second minimum gap between image requests, one in flight per lane. Redirect hops count as requests. On HTTP 429 the process pauses requests to that host for `Retry-After` (one hour if unspecified). An explicit DOM verification challenge stops the round and pauses the source for 24 hours; an isolated JS-rendered `secitptpage/verify.html` challenge on a signed/short URL pauses briefly (5 minutes) and escalates to the 24-hour pause after two consecutive hits. Host pauses are shared in the running process, not persisted across restarts. Round logs contain aggregate counts, downloaded body bytes, and elapsed time, not URLs.
- **Network allowlists:** Article pages keep the existing allowlist (`mp.weixin.qq.com`, `mmbiz.qpic.cn`, `mmbiz.qlogo.cn`). Image requests also allow proper `qq.com` subdomains and both `qpic.cn` and its subdomains, including `res.wx.qq.com` and `mmecoa.qpic.cn`. Both validate redirect destinations, reject non-public IPs, and keep the existing timeout and size limits (16 MiB HTML, 32 MiB per image).
- **Verification and deletion classification:** Classify fetched HTML before storing it. Static extraction supports standard rich-text/gallery DOM containers, embedded raster media inside interactive `<svg>` layouts (`background-image`, `<image href>`, and `<foreignObject>` HTML without ever rendering raw `<svg>`), and bounded static parsing of WeChat's `window.cgiDataNew` payloads for `item_show_type = 8` (picture galleries) and `item_show_type = 10` (text-only posts), with zero JS execution. A verification form, verification image, prompt in verification markup, or `secitptpage/verify.html` script shell (when no article body is present) classifies a response as `blocked`; an empty verification container or keywords in raw HTML alone cannot. Do not store verification, deletion, or other unsupported responses as article content. `[article-classify]` diagnostics contain a fixed evidence label and response size, without URLs or response text.
- **Per-image partial retry:** download each raster illustration into `objects/` (losslessly re-encoding PNG and animated GIF images to WebP when strictly smaller via `ffmpeg`, keeping originals unchanged otherwise) and record `(article_id, url, blob_sha256)` in the normalized `article_assets` table. Decorative SVG URLs (`mmbiz_svg` / `mmecoa_svg` / `wx_fmt=svg` / `.svg`) and raw SVG responses are skipped rather than stored or served inline from `/blob/`, preventing infinite partial refill loops. If all raster images succeed → `complete`; if any image times out → `partial` (subsequent runs retry only missing image URLs against the already-saved `html_sha256`).
- **Existing blob lossless compaction:** `wx-db --root "$ARCHIVE_ROOT" compact-article-blobs [--html-only|--images-only] [--limit N] [--dry-run]` (or online `POST /api/admin/maintenance/compact-article-blobs?async=1`) losslessly recompresses archived HTML at zstd level 15 and re-encodes existing PNG/GIF article assets to lossless WebP in crash-safe batches, deleting old blobs only when zero references remain across all eight reference sites.
- **Scheduled image refill:** Set `WX_DB_AUTO_REFILL_ARTICLE_IMAGES_SECS` to a positive interval (for example `60` or `600`) to enable a separate queue for partial articles with archived HTML. Image refill runs under its own maintenance job lock (`refill-article-images`) while sharing `ArticleRequestGate` so long scheduled capture rounds do not starve refills. Each round handles at most one eligible article and downloads one image at a time, waiting two seconds between image requests. It honors the existing retry cap and backoff, never fetches the page again, and waits the full interval between rounds. Unset or `0` disables it.
- **Targeted image refill / single-article fetch:** `POST /api/admin/maintenance/fetch-articles?partial_id=<article-id>` retries only missing image URLs for one partial article using its archived HTML under the `refill-article-images` job lock. `POST /api/admin/maintenance/fetch-articles?article_id=<article-id>` fetches a single non-complete article by ID under the `fetch-articles` job lock, bypassing the 30-day window and retry backoff. Both require the owner token.
- **Monotonic protection:** once an article is `complete`, later 404s or deletions never overwrite it.
- **Offline rendering:** `wx-db web` renders safely from `html_sha256` + `article_assets` via `crates/wx-server/src/articles/extract/body.rs` on demand with **zero external network requests**.

### Fetcher Decisions: `chksm=` Signatures & `User-Agent`
- **Preserve `chksm=` on long `/s?...` URLs:** `normalize_article_url` strips transient tracking parameters from `canonical_key`/`canonical_url` but **must keep `chksm=` in `fetch_url`** whenever present. Without `chksm=`, unauthenticated requests to long `mp.weixin.qq.com/s?__biz=...&mid=...&idx=...&sn=...` URLs receive `HTTP 302` redirects to `/mp/wappoc_appmsgcaptcha`. Short `/s/<slug>` URLs do not require `chksm=`.
- **Unsigned long `/s?...` URLs are skipped, not paused host-wide:** Certain WeChat share formats (such as masonry/gallery cards with `t=pages/image_detail&from_masonry=1`, some plain group shares, and some Moments shares) are generated by WeChat without `chksm=`, and even preserving every original query parameter still redirects unauthenticated requests to `wappoc_appmsgcaptcha`.
  - Scheduled capture skips unsigned long `mp.weixin.qq.com/s?...` URLs (leaving them `pending` rather than sending doomed captcha-triggering requests or bulk-rewriting them to `blocked`).
  - If a manual fetch hits a verification challenge on an unsigned long URL, only that article is marked `blocked` (logged with `scope=unsigned_url`); it does **not** trigger the 24-hour host cooldown on `mp.weixin.qq.com`. Challenges on signed `/s?...&chksm=...` or short `/s/<slug>` URLs still trigger the 24-hour host pause.
  - To backfill any recoverable `chksm=` signatures from archived message XML without reparsing all chat messages, run `wx-db --root "$ARCHIVE_ROOT" reparse-messages --only-article-urls`.
  - Do not add automated captcha/login workarounds; use the manual `.mhtml` fallback below for any individual unsigned article worth keeping.
- **Keep a standard desktop browser `User-Agent`:** `ArticleHttp` intentionally sends a standard desktop browser `User-Agent`. Replacing it with a custom non-browser identifier triggers immediate verification challenges even on signed `chksm=` URLs.

### Manual `.mhtml` Fallback (`crates/wx-server/src/articles/mhtml/mod.rs`)
For articles blocked by captchas or login walls, save the page in a browser as `.mhtml` and run:
```sh
wx-db --root "$ARCHIVE_ROOT" import-html --mhtml saved.mhtml
```
(or drag-and-drop it onto the article page in `wx-db web`). The importer matches `Content-Location` to the existing `canonical_key`, stores the MHTML container and embedded PNG/JPEG/WebP images in `objects/`, and upgrades the article to `complete`.

---

## 2. Restic Backups, Verification & Single-File Repair

There is **no custom backup format, no manifest generator, and no standalone Python bundle reader**. `archive.db` is directly readable with any SQLite client, and `objects/<xx>/<sha256>` contains standard files.

### Daily Backup

The [backup runner](../ops/backup-restic.sh), invoked by the systemd timer, creates **two Restic snapshots per successful run**: `wx-db,db` contains the streamed `/archive.db`; `wx-db,objects` contains the object tree at its absolute source path. The runner prefers the web snapshot API and falls back to the CLI when the daemon is unreachable. Known corrupt objects are excluded from the object backup, which is tagged `degraded`.

### Full Restore Drill

1. Run `restic snapshots --tag wx-db`. From the backup log, select the two snapshot IDs from **one successful run**. Do not select `latest` independently for each tag: an interrupted run can leave only a database snapshot. For a healthy drill, use an object snapshot without the `degraded` tag. Use `restic ls "$OBJECT_SNAPSHOT"` to confirm `OBJECT_PATH`, the absolute `objects` directory in that snapshot.
2. Restore to a new scratch directory on a volume with room for the database, objects, and a rebuilt search index. Never point the drill at a live archive. With `DB_SNAPSHOT`, `OBJECT_SNAPSHOT`, `OBJECT_PATH`, and an existing `RESTORE_PARENT` set, run:

   ```sh
   RESTORE_DIR=$(mktemp -d "$RESTORE_PARENT/wx-db.XXXXXX")
   restic restore "$DB_SNAPSHOT" --target "$RESTORE_DIR"
   restic restore "$OBJECT_SNAPSHOT:$OBJECT_PATH" --target "$RESTORE_DIR/objects"
   ```

3. Before opening the restored archive with wx-db, check the detached database file. The snapshot can retain SQLite's WAL-mode header even though no WAL or SHM files are needed to restore it. Use `immutable=1` only for this untouched, detached file, never for a live database. `integrity_check` must return `ok`, and `foreign_key_check` must return no rows.

   ```sh
   sqlite3 "file:$RESTORE_DIR/archive.db?mode=ro&immutable=1" \
     'PRAGMA integrity_check;' 'PRAGMA foreign_key_check;'
   wx-db --root "$RESTORE_DIR" verify
   wx-db --root "$RESTORE_DIR" rebuild
   ```

4. Confirm the expected message count, search for known messages and (if present) articles or Moments, and open sample attachments from a loopback-only web instance on the restored root. `verify` must report no missing or corrupt objects for a healthy drill. Stop the test instance before removing the scratch directory. Keep an actual repository restore separate from synthetic drills; a synthetic run does not verify production data or recovery time.

### Simple Integrity Check & Repair (No Tickets)
- **Monthly scrub:** `POST /api/admin/maintenance/verify` (or offline `ionice -c3 wx-db --root "$ROOT" verify` with the daemon stopped) walks `objects/` and compares each file's SHA-256 against its filename and `blobs` table. Any missing/corrupt hash is recorded in SQLite `local_ops` (and offline CLI exits non-zero to trigger alerts).
- **One-command repair:** extract the good copy from an earlier healthy Restic snapshot, then run (with the daemon stopped):
  ```sh
  restic restore <healthy_snapshot_id> --include "objects/ab/<sha256>" --target /tmp/repair
  wx-db --root "$ROOT" repair /tmp/repair/objects/ab/<sha256>
  ```
  `repair` verifies the replacement's SHA-256 matches the filename, parks the bad copy aside, atomically installs the verified file, and clears the corrupt entry from SQLite `local_ops`.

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
  wx-db --root "$ROOT" purge-record --kind message <id> [--block-rescan] [--vacuum]
  ```
  1. Deletes the row from `messages` (or `articles`), removes the document from Tantivy via `index_dirty`, and deletes a blob from `objects/` **only** when zero references remain across all eight indexed reference sites (`message_attachments.blob_sha256`, `message_attachments.thumb_sha256`, `contacts.avatar_sha256`, `emoticons.blob_sha256`, `articles.html_sha256`, `article_assets.blob_sha256`, `moment_media.blob_sha256`, and `statements.blob_sha256`), then runs `VACUUM` if requested.
  2. With `--block-rescan`, inserts `SHA-256(msg_key)` (never plaintext) into `purge_blocklist` so future `--since` rescans skip it.
  3. To erase historical traces inside earlier `archive.db` snapshots in Restic, take a fresh clean snapshot and drop pre-purge snapshots explicitly (`restic forget --keep-last 1 --prune`, confirmed manually by the owner).

---

## 4. Host Scheduling & Alerting Checklist

`wx-db web` runs a built-in single-writer background maintenance scheduler controlled via `WX_DB_AUTO_*_SECS` environment variables (in `docker-compose.yml` or `/etc/wx-db/env`). The optional `systemd` timers (`wx-db-fetch-articles.timer`, `wx-db-verify.timer`) trigger `/api/admin/maintenance/*` over loopback and should **not** be enabled concurrently with the corresponding built-in `WX_DB_AUTO_*` scheduler for routine operation.

| Host | Scheduler | Job | Cadence | Alert Condition |
|---|---|---|---|---|
| **Mac** | `WxDbSync.app` / `launchd` | `wx-db wechat watch` (FSEvents WAL + merged catch-up sync) or `wx-db wechat sync` (HTTPS/2) | Realtime + every 30 min | Consecutive failures > 24 h, or WeChat schema change |
| **Linux** | `wx-db web` (always-on daemon) | HTTP/2 Web UI + `/api/sync/*` + `WriteActor` + built-in `WX_DB_AUTO_*` schedulers (articles, image refill, emoticons, enrich, verify) | Continuous (per-job interval) | Daemon healthcheck failing or job `last_error` non-null |
| **Linux** | `systemd timer` (optional, manual catch-up only) | `POST /api/admin/maintenance/fetch-articles?async=1` (`wx-db-fetch-articles.service`) | Only when `WX_DB_AUTO_FETCH_ARTICLES_SECS=0` or for backlog catch-up | Sustained captcha block or disk headroom low |
| **Linux** | `systemd timer` | `ops/backup-restic.sh` (`wx-db-backup.service`) | Daily | Backup exit != 0 or `degraded` tag (corrupt blob) |
| **Linux** | `systemd timer` (optional if `WX_DB_AUTO_VERIFY_SECS=0`) | `POST /api/admin/maintenance/verify?async=1` (`wx-db-verify.service`) | Monthly | Any missing or corrupt original detected |
| **Linux** | `systemd timer` | `restic check --read-data-subset=5%` | Weekly | Restic repository integrity error |

---

## 5. Offloaded Production Docker Builds & Deployment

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

