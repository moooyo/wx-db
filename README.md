# wx-db

A performance-first personal lifetime WeChat archive, financial reconciliation ledger, Tantivy + HNSW multimodal hybrid search engine, and Agent-native data service for macOS (standalone) or Mac-collector → Linux-server (two-stage) deployments, referencing [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli) for WeChat 4.x read-only decryption.

## Overview

`wx-db` runs as a single Rust binary (`standalone`, `collector`, or `server`) that reads live macOS WeChat `4.2.1` databases via lock-free APFS `clonefile` snapshots (using a user-configured WeChat SQLCipher key) and organizes each account into a clean 3+1 storage architecture:

- **3+1 physical separation**: Append-only Zstd-compressed `evidence.db` (single source of truth), compact native SQLite + `mmap` `core.db` (sessions, slim messages, rich cards, recursive forwarded records, multi-variant media metadata, and reconciled ledger), disposable `search/` (Tantivy + `usearch` HNSW), and native SHA-256 deduplicated `media/` CAS files.
- **Two-stage zero-loss sync**: Optional Mac lightweight collector (~10 MB steady-state disk) with a bounded persistent offline spool (`collector_spool.db`), media-before-message SHA-256 handshake deduplication, and strict per-talker ACK watermarks pushing to a Linux host or NAS over Tailscale/HTTPS.
- **Sub-10ms CJK search & exact context**: Zero-dictionary deterministic Bigram/Unigram `WxCjkTokenizer`, `FastField` full-dataset faceting, XSS-safe `aho-corasick` original-text highlighting, `usearch` int8 HNSW semantic RRF fusion, and 2–5 ms ±25 context positioning across text, Vision OCR, Whisper transcripts, and nested forwarded items.
- **Reconciled ledger & open ecosystem**: Versioned payment XML parsers with a Dead-Letter Queue (DLQ), official CSV multi-source reconciliation, native Beancount / CSV / Parquet exports, scoped & redacted MCP Server, and encrypted off-machine backups (`age` / `restic`).

## Quick Start

```bash
# 1. Build the release binary
cargo build --release -p wx-cli

# 2. Discover local macOS WeChat 4.x accounts and configure your 64-char hex DB key
./target/release/wx-db inspect-wechat
./target/release/wx-db key set --account <ACCOUNT_WXID> --hex <64_CHAR_HEX_KEY>

# 3. Verify lock-free snapshot decryption and run an initial sync
./target/release/wx-db sync --account <ACCOUNT_WXID>

# 4. Launch the standalone daemon (FSEvents live sync + embedded Web UI at http://127.0.0.1:8787/)
./target/release/wx-db standalone --account <ACCOUNT_WXID> --bind 127.0.0.1:8787
```

For production macOS `launchd` agents, two-stage Mac Collector -> Linux Server (`systemd` + Tailscale/HTTPS), financial ledger reconciliation, hybrid search, native MCP setup, and encrypted backups, see the [Deployment & Operations Guide](docs/deployment-guide.md).

## Documentation

- [Deployment & Operations Guide](docs/deployment-guide.md)
- [Research Findings & Lifetime Archive Architecture](docs/research-and-architecture.md)
