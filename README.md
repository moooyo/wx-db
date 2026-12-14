# wx-db

A local-first, single-owner personal archive for WeChat conversations, original media, received official-account articles, and WeChat Pay statements — designed so that ten years from now every fact and file remains directly readable with standard SQLite and ordinary file viewers.

## Architecture & Specifications

The repository has finalized its target simplified architecture (single direct-state `archive.db`, monotonic upsert merge, true `purge`, zero always-on write daemons, `rsync` + `ssh ingest` sync, unified Tantivy search, and native Restic backups):

- **[ARCHITECTURE.md](ARCHITECTURE.md)** — Complete target architecture, 11-table `archive.db` schema, monotonic merge rules, sync flow, and refactoring roadmap
- **[docs/wechat-source.md](docs/wechat-source.md)** — macOS WeChat 4.2.1 read-only capture, stateless pure-Rust decryption, and media decoding
- **[docs/search-and-media.md](docs/search-and-media.md)** — Unified Tantivy Chinese/mixed-script search, in-memory pinyin contacts, lazy SILK→Opus playback, and optional OCR/Whisper enrichment
- **[docs/articles-and-ops.md](docs/articles-and-ops.md)** — Official-account offline solidification, Restic backup & single-file repair, true deletion (`purge`), and `launchd`/`systemd` scheduling

> **Implementation status:** The Rust code currently under `src/` is the pre-refactor V2 baseline (which includes the reusable Tantivy Chinese analyzer, MHTML parser, HTML article body extractor, HTTP Range media streamer, and optional ledger engine). Refactoring `src/` to match [ARCHITECTURE.md](ARCHITECTURE.md) is the next implementation phase.

## Verifying the Current Baseline

```sh
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
RUSTFLAGS='-D warnings' cargo test --workspace --locked
cargo build --release --locked
```

Try the existing synthetic smoke flow on the current baseline binary:

```sh
bin=target/release/wx-db
work=$(mktemp -d)
"$bin" --root "$work/source" init --account sample
"$bin" --root "$work/source" import tests/fixtures/demo.jsonl
"$bin" --root "$work/source" search 'iPhone手'
"$bin" --root "$work/source" names zhangming
```

Do not use this pre-release development build as the sole copy of personal data.
