# wx-db

A local-first personal WeChat archive for standalone macOS or a Mac collector with a Linux archive host.

## V2 design and delivery

- [Final architecture](docs/archive-v2-architecture.md) — what must survive, what can be rebuilt, and how the two deployment modes work.
- [Implementation and release plan](docs/archive-v2-plan.md) — start at M0, with reproducible tests and explicit release gates.
- [Search contract](docs/search-architecture.md) — how exact messages, contacts, suggestions and related discussions fit together.

V2 is a fresh implementation for empty archives. The current executable is a **prototype**, not the V2 release. Its behavior, historical performance targets and prior test results are not guarantees of complete capture, correct accounting or recovery. Do not use it as the sole copy of irreplaceable data.

## Prototype quick start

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

## Historical prototype references

The following documents describe earlier research and prototype operations, not the V2 design or release checklist. The prototype referenced [`pandorafuture/wx-cli`](https://github.com/pandorafuture/wx-cli) for WeChat 4.x research.

- [Deployment & Operations Guide](docs/deployment-guide.md)
- [Research Findings & Lifetime Archive Architecture](docs/research-and-architecture.md)
