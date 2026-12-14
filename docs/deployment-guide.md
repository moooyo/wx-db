# Deployment & Operations Guide

This guide covers building, configuring, operating, and backing up `wx-db` in both **Standalone macOS** and **Two-Stage (Mac Collector -> Linux Server)** deployments.

All examples use `<ACCOUNT_WXID>` for your WeChat account ID (e.g., `wxid_xxxxxxxxxxxxxx`) and `<USER>` for your macOS username.

---

## 1. Building `wx-db`

`wx-db` compiles into a single self-contained Rust binary (`wx-db`, package `wx-cli`) with bundled SQLite (`rusqlite` `bundled`) and `rustls` TLS.

### Prerequisites

- Rust toolchain (`rustup`, Rust 1.80+ / edition 2021)
- C compiler (`xcode-select --install` on macOS; `build-essential` / `gcc` on Linux)

### macOS (`aarch64-apple-darwin`)

```bash
cargo build --release -p wx-cli
sudo install -m 0755 target/release/wx-db /usr/local/bin/wx-db
wx-db --version
```

### Linux (`x86_64-unknown-linux-gnu`)

Build directly on your Linux host (recommended so native libc matches):

```bash
cargo build --release -p wx-cli
sudo install -m 0755 target/release/wx-db /usr/local/bin/wx-db
wx-db --version
```

To cross-compile from another machine using `cross` or a Linux toolchain:

```bash
cargo build --release -p wx-cli --target x86_64-unknown-linux-gnu
```

Default data directories (override anytime with global `--data-dir <PATH>`):

- **macOS**: `~/Library/Application Support/wx-db`
- **Linux**: `~/.local/share/wx-db` (recommended `/var/lib/wx-db` for systemd services)

---

## 2. Configuring the WeChat 4.x Database Key

`wx-db` never reads WeChat process memory itself; it uses a user-supplied 32-byte (64-hex-character) SQLCipher key and reads WeChat databases strictly read-only via APFS `clonefile` snapshots.

### 2.1 Discover Local Accounts and Shards

```bash
wx-db inspect-wechat
```

This scans the default macOS WeChat 4.x container (`xwechat_files`) read-only and lists discovered `account_wxid` values along with all `db_storage` shards (`message_0.db`, `contact.db`, `session.db`, etc.) and their WAL sizes. Use `--wechat-root <PATH>` if your WeChat directory is in a custom location.

### 2.2 Save Your Key (`0600` Key File)

```bash
wx-db key set --account <ACCOUNT_WXID> --hex <64_CHAR_HEX_KEY>
wx-db key status --account <ACCOUNT_WXID>
```

`wx-db key set` writes the key to `<data-dir>/keys/<ACCOUNT_WXID>.key` with directory mode `0700` and file mode `0600`. You may alternatively supply the key via the `WX_DB_WECHAT_KEY` environment variable (which takes precedence over the key file). `wx-db key status` verifies validity without printing the secret.

### 2.3 Verify Lock-Free Snapshot & Decryption

Test decryption against a single WeChat shard (e.g., `contact/contact.db` or `message/message_0.db`) while WeChat is running:

```bash
wx-db verify-decrypt \
  --account <ACCOUNT_WXID> \
  --db "/Users/<USER>/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<ACCOUNT_DIR>/db_storage/contact/contact.db"
```

Expected output confirms WAL frame patching and readable SQLite tables without touching or locking WeChat's live files.

### 2.4 Optional Initial One-Shot Sync

```bash
wx-db sync --account <ACCOUNT_WXID>
```

---

## 3. Mode A: Standalone macOS Deployment

Standalone mode runs everything on your Mac in a single daemon: FSEvents live sync (1.5 s debounce + 300 s fallback sweep), the embedded Web UI + HTTP/SSE API on loopback, and a `0600` Unix Domain Socket for local CLI/agent tooling.

### 3.1 Foreground Smoke Test

```bash
wx-db standalone \
  --account <ACCOUNT_WXID> \
  --bind 127.0.0.1:8787 \
  --unix-socket "$HOME/Library/Application Support/wx-db/wx-db.sock"
```

Open `http://127.0.0.1:8787/` in your browser to verify the embedded Web UI (Sessions, Search, Context, Financial Ledger, and Live SSE updates). Pass `--require-auth` if you also want one-time bootstrap cookie authentication on loopback.

### 3.2 Install as a macOS `launchd` LaunchAgent

1. Create the log directory:
   ```bash
   mkdir -p ~/Library/Logs/wx-db
   ```
2. Copy the template from `deploy/launchd/com.wxdb.standalone.plist` and replace `<USER>` and `<ACCOUNT_WXID>`:
   ```bash
   cp deploy/launchd/com.wxdb.standalone.plist ~/Library/LaunchAgents/com.wxdb.standalone.plist
   chmod 0600 ~/Library/LaunchAgents/com.wxdb.standalone.plist
   ```
3. Load and verify the agent:
   ```bash
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.wxdb.standalone.plist
   launchctl print "gui/$(id -u)/com.wxdb.standalone"
   tail -f ~/Library/Logs/wx-db/standalone.out.log ~/Library/Logs/wx-db/standalone.err.log
   ```
4. To stop or reload after edits:
   ```bash
   launchctl bootout "gui/$(id -u)/com.wxdb.standalone"
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.wxdb.standalone.plist
   ```

> **macOS Privacy Permission**: If macOS blocks reading `~/Library/Containers/com.tencent.xinWeChat/...` from a background LaunchAgent, grant **Full Disk Access** to `/usr/local/bin/wx-db` in *System Settings -> Privacy & Security -> Full Disk Access*.

---

## 4. Mode B: Two-Stage Deployment (Mac Collector -> Linux Server)

In two-stage mode, your Mac runs a lightweight collector that watches WeChat WAL changes, stages encrypted/compressed events into a bounded local spool, and pushes them over HTTPS/Tailscale to a Linux host (or NAS) running `wx-db serve`. The Linux server holds the full 3+1 archive (`evidence.db`, `core.db`, `search/`, `media/`), Web UI, and backups.

### 4.1 Set Up the Linux Server (`systemd`)

1. Create a dedicated system user and data directory:
   ```bash
   sudo useradd --system --home-dir /var/lib/wx-db --shell /usr/sbin/nologin wxdb
   sudo install -d -o wxdb -g wxdb -m 0700 /var/lib/wx-db
   ```
2. Generate a shared high-entropy bearer token and store it in `/etc/wx-db/server.env`:
   ```bash
   sudo install -d -o root -g wxdb -m 0750 /etc/wx-db
   sudo sh -c 'umask 077; printf "WX_DB_BEARER_TOKEN=%s\n" "$(openssl rand -hex 32)" > /etc/wx-db/server.env'
   sudo chown root:wxdb /etc/wx-db/server.env
   sudo chmod 0640 /etc/wx-db/server.env
   ```
   > `wx-db serve` refuses to bind any non-loopback address (`0.0.0.0:8787`) unless `WX_DB_BEARER_TOKEN` (or `--bearer-token`) is configured.
3. Install the hardened systemd unit from `deploy/systemd/wx-db-server.service` and replace `<ACCOUNT_WXID>`:
   ```bash
   sudo cp deploy/systemd/wx-db-server.service /etc/systemd/system/wx-db-server.service
   sudo systemctl daemon-reload
   sudo systemctl enable --now wx-db-server.service
   sudo systemctl status wx-db-server.service
   ```
4. Retrieve the one-time Web UI bootstrap sign-in URL from the journal if signing in remotely:
   ```bash
   sudo journalctl -u wx-db-server.service -n 50 --no-pager
   ```

### 4.2 Expose Over Tailscale / HTTPS

Always encrypt traffic between your Mac collector and Linux server. Two recommended options:

- **Tailscale Serve (simplest HTTPS on your tailnet)**:
  Bind `wx-db serve` to `127.0.0.1:8787 --require-auth` (or keep `0.0.0.0:8787` restricted by firewall to `tailscale0`), then run:
  ```bash
  sudo tailscale serve --bg --https=8787 http://127.0.0.1:8787
  ```
  Your target URL becomes `https://<node>.<tailnet>.ts.net:8787`.
- **Reverse Proxy (Caddy / Nginx with TLS)**:
  Proxy `https://<LINUX_HOST>:8787` to `http://127.0.0.1:8787`, preserving the `Authorization` header (required for collector ingest and non-loopback `Host` header validation) and disabling buffering on `/api/events` for Server-Sent Events (SSE).

Verify connectivity from your Mac:

```bash
curl -fsS -H "Authorization: Bearer <TOKEN>" https://<LINUX_HOST>:8787/api/health
```

### 4.3 Install the macOS Collector (`launchd`)

1. Store the same bearer token in a `0600` environment file on your Mac (keeps secrets out of plist files and process argument lists):
   ```bash
   mkdir -p "$HOME/Library/Application Support/wx-db" ~/Library/Logs/wx-db
   umask 077
   printf 'WX_DB_BEARER_TOKEN=%s\n' '<SAME_TOKEN_AS_SERVER>' \
     > "$HOME/Library/Application Support/wx-db/collector.env"
   chmod 0600 "$HOME/Library/Application Support/wx-db/collector.env"
   ```
2. Copy `deploy/launchd/com.wxdb.collector.plist` to `~/Library/LaunchAgents/`, replace `<USER>`, `<ACCOUNT_WXID>`, and `<LINUX_HOST>`, restrict permissions, and load:
   ```bash
   cp deploy/launchd/com.wxdb.collector.plist ~/Library/LaunchAgents/com.wxdb.collector.plist
   chmod 0600 ~/Library/LaunchAgents/com.wxdb.collector.plist
   launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.wxdb.collector.plist
   ```
   (If you instead place `WX_DB_BEARER_TOKEN` directly inside `<key>EnvironmentVariables</key>` in the plist, ensure the plist remains `chmod 0600` and is excluded from unencrypted backups.)

### 4.4 Offline Spool & Recovery Behavior

- **Bounded persistent spool**: Events extracted while your Mac is offline (or the Linux host is down) are Zstd-compressed and persisted in `<data-dir>/collector_spool/collector_spool.db` (default cap: **512 MiB**).
- **Zero-loss retry & deduplication**: The background pusher polls every 30 s with exponential backoff. Media blobs are reconciled via SHA-256 handshake (`/api/ingest/media/missing` -> `/api/ingest/media/{sha256}`) before message events (`/api/ingest/events`) are pushed in batches of 200. Spool entries are deleted only after server ACK.
- **Manual one-shot drain**: If you need to force an immediate flush of a queued spool:
  ```bash
  WX_DB_BEARER_TOKEN='<TOKEN>' wx-db collector-push \
    --account <ACCOUNT_WXID> \
    --target-url https://<LINUX_HOST>:8787
  ```

---

## 5. Financial Ledger Workflow

`wx-db` parses WeChat Pay XML notifications during sync, tracks unparseable XML in a Dead-Letter Queue (DLQ), and reconciles against official mobile-exported WeChat billing CSVs.

### 5.1 Import Official WeChat Billing CSV

Export your billing CSV from WeChat mobile (*Me -> Services -> Wallet -> Bill -> FAQ -> Download Bill*), then import it (idempotent by file SHA-256 and transaction natural keys):

```bash
wx-db import-csv \
  --account <ACCOUNT_WXID> \
  --file ~/Downloads/wechat_bill_2026.csv
```

In two-stage mode, either run `wx-db --data-dir /var/lib/wx-db import-csv ...` on the Linux server or upload the CSV through the Web UI (`/api/import/official-csv`).

### 5.2 Export Reconciled Ledger

Export to **Beancount** or normalized **CSV** (omit `--output` to write to stdout):

```bash
# Beancount ledger
wx-db export \
  --account <ACCOUNT_WXID> \
  --format beancount \
  --output ~/finance/wechat-2026.beancount

# Normalized CSV
wx-db export \
  --account <ACCOUNT_WXID> \
  --format csv \
  --output ~/finance/wechat-2026.csv
```

---

## 6. Media Archival & Hybrid Search

### 6.1 Archive Media into SHA-256 CAS (+ Optional macOS Vision OCR)

Decrypt WeChat `.dat` images, voice recordings (`Rec/`), and videos into deduplicated `media/` CAS storage. On macOS, pass `--ocr` to run offline Vision OCR on newly archived images and store the recognized text as `media_enrichment` events:

```bash
# Default selective policy (up to 500 variants per run) with Vision OCR
wx-db archive-media \
  --account <ACCOUNT_WXID> \
  --policy selective \
  --limit 500 \
  --ocr

# Full media archival policy
wx-db archive-media \
  --account <ACCOUNT_WXID> \
  --policy full \
  --limit 2000 \
  --ocr
```

### 6.2 Build the Quantized Semantic Index

Generate or refresh the int8 quantized conversation-chunk vector index (`search/chunks.vec`):

```bash
wx-db build-semantic --account <ACCOUNT_WXID>
```

### 6.3 Search (`lexical`, `semantic`, or `hybrid`) & Fetch Exact Context

```bash
# Hybrid Tantivy CJK + int8 semantic RRF search
wx-db search \
  --account <ACCOUNT_WXID> \
  --mode hybrid \
  --limit 20 \
  "invoice reimbursement"

# Filter to a specific conversation
wx-db search \
  --account <ACCOUNT_WXID> \
  --mode hybrid \
  --talker wxid_colleague \
  "deployment checklist"

# Fetch +-15 surrounding messages around a hit message_id
wx-db context \
  --account <ACCOUNT_WXID> \
  --message-id 42195 \
  --before 15 \
  --after 15
```

---

## 7. Connecting Claude / AI Agents via Native MCP

`wx-db mcp` runs a read-only Model Context Protocol (MCP) JSON-RPC 2.0 server over `stdio` exposing five tools: `search_messages`, `get_conversation_context`, `query_ledger`, `resolve_contact`, and `list_sessions`.

Privacy guardrails are **enabled by default**:

- Sensitive PII (phone numbers, IDs, card numbers, etc.) is automatically redacted unless `--no-redact` is passed.
- Responses are truncated to a safe character budget.
- Repeat `--allow-talker <WXID>` to restrict an agent to an explicit allowlist of conversations.

### Claude Desktop / Claude Code MCP Configuration

Add to your MCP client config (e.g., `~/Library/Application Support/Claude/claude_desktop_config.json` or `.mcp.json`):

```json
{
  "mcpServers": {
    "wx-db": {
      "command": "/usr/local/bin/wx-db",
      "args": [
        "mcp",
        "--account",
        "<ACCOUNT_WXID>",
        "--allow-talker",
        "wxid_work_partner",
        "--allow-talker",
        "12345678@chatroom"
      ]
    }
  }
}
```

Omit `--allow-talker` only if you want the agent to query all non-hidden conversations. Pass `--data-dir /path/to/wx-db` before `mcp` if your archive is in a non-default location.

---

## 8. Encrypted Off-Machine Backup & Health Checks

### 8.1 Consistent Online SQLite Backup

`wx-db backup` runs WAL-consistent `VACUUM INTO` snapshots of `evidence.db` and `core.db` and writes a SHA-256 `manifest.json`. It intentionally skips the disposable `search/` index (which can always be rebuilt from `core.db`).

```bash
STAMP=$(date +%Y%m%d-%H%M%S)
BACKUP_DIR="/tmp/wx-db-backup-${STAMP}"

wx-db backup \
  --account <ACCOUNT_WXID> \
  --out-dir "$BACKUP_DIR"
```

### 8.2 Encrypt & Ship Off-Machine (`age` or `restic`)

**Option A — Single encrypted archive with `age`** (include `media/` if you want media blobs in the same snapshot):

```bash
tar -C "$BACKUP_DIR" -cf - evidence.db core.db manifest.json \
  | age -r "age1yourpublickeyhere..." \
  > "wx-db-${STAMP}.tar.age"

# Upload to remote object storage / NAS, then remove temporary staging dir
rm -rf "$BACKUP_DIR"
```

**Option B — Deduplicated incremental snapshots with `restic`** (ideal for `evidence.db`, `core.db`, `manifest.json`, and `media/` CAS):

```bash
restic -r s3:https://s3.example.com/wx-db-backups backup \
  "$BACKUP_DIR" \
  "$HOME/Library/Application Support/wx-db/accounts/<ACCOUNT_WXID>/media"

rm -rf "$BACKUP_DIR"
```

> Never store your `age` private key or `restic` repository password on the same machine as the backup target.

### 8.3 Routine Health Checks & Index Rebuild

Run `wx-db doctor` to verify SQLite integrity, projection lag (`evidence.db -> core.db`), search index lag (`core.db -> search/`), and pending financial DLQ count:

```bash
wx-db doctor --account <ACCOUNT_WXID>
```

On the Linux server, run as the `wxdb` service user with `--data-dir`:

```bash
sudo -u wxdb /usr/local/bin/wx-db --data-dir /var/lib/wx-db doctor --account <ACCOUNT_WXID>
```

If `search/` ever becomes corrupted, out of sync, or was skipped during a restore from backup, rebuild it atomically out-of-band from `core.db`:

```bash
wx-db rebuild-search --account <ACCOUNT_WXID>
# Optionally refresh the quantized semantic vectors afterward:
wx-db build-semantic --account <ACCOUNT_WXID>
```
