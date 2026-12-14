# wx-db

A local decrypted WeChat message, payment ledger, and full-text search database service built on top of [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli).

## Overview

`wx-db` treats `wx-cli` as a read-only extraction layer over macOS WeChat local databases and organizes the extracted data into a clean, single-file local SQLite database (`wx_local.db`) with:

- **Structured payment & coupon records** parsed from WeChat Pay notifications, P2P transfers, and optional mobile-exported official billing CSVs.
- **Zero-extension CJK full-text search & fast context retrieval** over synced chat messages, linked directly to payment records.
- **Resumable incremental sync & real-time delivery** (`change_log` + REST catch-up + SSE streaming) for both a local Web UI and external tools/agents.

## Documentation

- [Research Findings & Architecture Design](docs/research-and-architecture.md)
