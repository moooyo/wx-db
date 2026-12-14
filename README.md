# wx-db

A personal lifetime encrypted WeChat archive, financial reconciliation ledger, multimodal hybrid search engine, and Agent-native local data service for macOS, informed by [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli).

## Overview

`wx-db` runs as a single Rust core binary (paired with a thin macOS Menu Bar shell) that reads live macOS WeChat databases via lock-free APFS `clonefile` snapshots and maintains an isolated, SQLCipher-encrypted archive (`archive.db`) per account:

- **Three-layer immutable archive**: Preserves raw XML/CSV evidence, recalled message originals, identity alias history, and tiered SHA-256 content-addressed encrypted media archival — decoupled from WeChat's local storage lifecycle.
- **Reconciled financial ledger**: Separates versioned raw observations (WeChat Pay notifications, P2P transfers, red envelopes, and mobile-exported official CSVs) from authoritative double-entry transactions, with a Dead-Letter Queue (DLQ) for unknown XML templates and native Beancount / CSV / Parquet exports.
- **Multimodal hybrid search**: External-content CJK Bigram FTS5 with inverted-index metadata pushdown, offline Apple Silicon Vision OCR & local Whisper voice transcription, and conversation-chunk semantic retrieval (RRF).
- **Hardened local & Agent-native interfaces**: Unix Domain Socket + Host-validated authenticated HTTP/SSE with coalesced resumable sync, an embedded Web UI, and a scoped, redaction-protected native MCP Server.

## Documentation

- [Research Findings & Lifetime Archive Architecture](docs/research-and-architecture.md)
