# wx-db

A local-first, single-owner personal archive for WeChat conversations, original media, received official-account articles, and WeChat Pay statements — designed so that ten years from now every fact and file remains directly readable with standard SQLite and ordinary file viewers.

## Architecture & Specifications

- **[ARCHITECTURE.md](ARCHITECTURE.md)** — Single direct-state `archive.db` (11 tables), monotonic upsert merge, true deletion (`purge`), zero always-on write daemons (`write.lock` + short-lived CLIs), `rsync` + `ssh ingest` sync, unified Tantivy search, and native Restic backups
- **[docs/wechat-source.md](docs/wechat-source.md)** — macOS WeChat 4.2.1 read-only capture, APFS `clonefile` stateless pure-Rust decryption, and media decoding
- **[docs/search-and-media.md](docs/search-and-media.md)** — Unified Tantivy Chinese/mixed-script search, in-memory pinyin contacts, lazy SILK→Opus playback, and decoupled OCR/Whisper enrichment
- **[docs/articles-and-ops.md](docs/articles-and-ops.md)** — Official-account offline solidification, Restic backup & single-file repair, true deletion (`purge`), and `launchd`/`systemd` scheduling

## Build & Verify

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo clippy --workspace --all-features --all-targets --locked --offline -- -D warnings
RUSTFLAGS='-D warnings' cargo test --workspace --locked --offline
RUSTFLAGS='-D warnings' cargo test --workspace --all-features --locked --offline
cargo build --release --locked
```

Optional multi-currency billing reconciliation lives in [crates/wx-ledger](crates/wx-ledger) and is compiled only when enabled with `--features ledger`.

## Quick Start

```sh
bin=target/release/wx-db
root=/data/wx-db

# 1. Initialize archive
"$bin" --root "$root" init --account personal

# 2. Check WeChat 4.2.1 access on Mac (store 64-hex key once in macOS Keychain)
"$bin" wechat key-set --account personal
"$bin" wechat doctor --wechat-dir ~/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<wxid> \
  --account personal --wxid <wxid>

# 3. Collect standalone on Mac, or sync Mac -> Linux via rsync + ssh ingest
"$bin" wechat sync --wechat-dir <dir> --account personal --wxid <wxid> \
  --spool "$HOME/Library/Application Support/wx-db" \
  --ssh-host linux-archive --remote-root /data/wx-db

# 4. Solidify pending official-account articles & optionally import manual .mhtml / billing CSV
"$bin" --root "$root" fetch-articles --limit 20
"$bin" --root "$root" import-html --mhtml saved.mhtml
"$bin" --root "$root" import-csv statement.csv

# 5. Search, inspect status, or open the optional read-only local Web UI
"$bin" --root "$root" search 'iPhone手'
"$bin" --root "$root" contacts zhangming
"$bin" --root "$root" status
"$bin" --root "$root" web --bind 127.0.0.1:8787
```

Operational templates for daily Restic backups, `systemd` timers, and macOS `launchd` live under [ops/](ops).
