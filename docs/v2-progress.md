# V2 development checkpoint — 2026-12-14

**Decision: usable for isolated trials with owner-supplied inputs; not qualified as a sole archive or production service.** The [architecture](archive-v2-architecture.md) and [plan](archive-v2-plan.md) describe the target. The `ae167d4` prototype is not part of this workspace. There is no migration or compatibility path. See the [implemented format](current-format.md) and [quick start](../README.md).

## What ran

- Local macOS arm64 and Linux x86_64 (`test-env`), Rust 1.100.1: `RUSTFLAGS='-D warnings' cargo test --workspace --locked --offline --quiet` passed 51 tests per platform, comprising 36 library and 15 integration tests. `cargo build --release --locked --offline` and `python3 -I tools/verify_release.py target/release/wx-db` passed on both. Local `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked --offline -- -D warnings` and JavaScript syntax check passed. The HTTP check exercises the real server and API, not a visual browser test.
- The full path check uses synthetic facts, removes access to the original directory, compares an independent Python SQLite reader with the source JSONL and compares restored CLI and HTTP hits and context. It also checks name lookup and replacement of indexed text via the inbox in the presence of a malformed file. Nonempty and damaged targets, unknown inputs, failed batches, oversized terms and restore without previous indexes have their own regression coverage.
- A Mac producer sent three synthetic facts to `test-env` through an existing SSH transport. Discarding the first receipt and retrying inserted zero duplicates. Confirmation followed by unchanged observation yielded an empty batch. A Linux query found the expected mixed-script message. This is not an autonomous network daemon or a live source trial.
- A synthetic ledger fixture preserved two transactions with distinct payment IDs and a shared merchant order string (CNY 33 + 67), a repeated import and an owner category revision through a fresh restore. An early R17 test incorrectly assumed the order of two reported precision errors. Its assertion was corrected and the suite rerun.
- Local `age` 1.2.1 and a temporary synthetic identity: encrypted a bundle with three facts and one object, verified, restored, checked inventory and searched successfully. A truncated ciphertext failed before a target was created. No third-party upload, production credential, source account, real media or personal statement was used. The Rust `backup` operation alone is **plaintext**.
- Short restart/restore loop: `python3 -I -B tools/soak.py target/release/wx-db --seconds 16 --interval 1 --restart-every 4` completed four drills on each platform. This is a smoke test, not the M7 soak.

## Operational qualification in progress

The first Linux launch failed before running the workload (the private temporary namespace hid the executable). The corrected transient job `wx-v2-soak-92jfpcbe.service` started on `test-env` at 2026-12-14 21:47:53 CST. It uses synthetic JSONL only, an ephemeral loopback port, a 1 GiB memory ceiling and half a CPU. It attempts one batch every 30 seconds and a restart/restore comparison every 30 batches for at least 259,200 seconds. It is not a boot service or production deployment. The test directory is set for removal when the job exits. Check the journal for the final `reached_72h: true` record **and** a successful exit; do not infer a pass from elapsed wall time or a missing unit. Review failures and repeat after material changes to this path.

```sh
ssh test-env 'systemctl status wx-v2-soak-92jfpcbe --no-pager; journalctl -u wx-v2-soak-92jfpcbe --no-pager -n 12'
```

## Measurements, not guarantees

`cargo run --release --locked --example archive_bench -- 1000000` on macOS arm64, synthetic short text, 1,000 rooms, shuffled times with ties, 100,000 hits, 30 measured warm requests following three warmups. The optimized development run measured 15.36 s to generate and append, 140.35 s for the initial Catalog projection, 16.41 s to build search, 4.40/5.79 ms query P50/P95 and 0.38 ms context P95. An earlier run measured 36.67 ms query P95 before removing full-table counts from the hot path, using dense ordinals and batching. These are two observations under different loads, not an isolated speedup claim. Timings include top 30, room facets, hydration and hit spans, not HTTP or command startup. The initial Catalog build remains the largest cost. The separate `lexical_bench` measures only the index, not this pipeline. The measurements predate subsequent paging and error-isolation changes; remeasure a release candidate before sign-off.

## Gate status and next work

| Milestone | Working subset | Not yet qualified |
|---|---|---|
| M0 | Locked build, goldens, differential analyzers, workload generators, targeted failure tests | Broad randomized schedules, full fault matrix and agreed reference hardware |
| M1 | Durable JSONL archive, text projection, real Tantivy, CLI context, independent text restore, chronological keyset pages | Full representative latency distribution, concurrent reader leases, bounded memory under extreme documents |
| M2 | Revisions, names, phonetic matching, scoped picker, six quote/recall permutations with 18 prefix rebuilds, decisions and conflicts | Historical validity intervals and roster coverage, deeply nested content, held-out pronunciation quality, complex split/merge conflicts. Name index currently rebuilt in memory. |
| M3 | Source-row journal, CLI receipt pipeline, generation and gap APIs, scheduled local JSONL inbox | Continuous supervised two-host delivery, policy propagation, live approved source coverage, fault-injected power/storage loss. CLI snapshot input uses explicit generations. |
| M4 | Content-addressed vault, explicit slots and retained transcripts, local snapshot, independent reader, encrypted wrapper | Independent off-host replica schedule, interrupted object recovery, media transport and playback, full node-level binding and alternate model selection |
| M5 | Original CSVs, typed settlements, decisions, balanced postings, scope and precision tests, restored JSON report | Real statement reconciliation, owner-facing review tools and complete accounting exports |
| M6 | Local CLI and browser, structured filters, message-first facets, context, name picker, explicit spelling suggestions, inbox catch-up | Restricted multi-client policy, erasure, online rebuild switching, SSE, streaming media and stale-context UX. Do not expose this local owner-only interface to a network. |
| M7 | Local and Linux smoke tests, synthetic transfer, repeated restore harness | 72-hour result pending, mixed-load qualification, clean-install operations and documented deployment approval |
| M8 | Imported OCR and transcript passages are searchable without a model | Live OCR/ASR, optional MCP, semantic discussion retrieval, quality evaluation and native UX are not enabled |

Next, run the checks above on a clean checkout. Prioritize source-policy and coverage reporting, safe live generation publication and bounded catalog recomputation. One room is currently the unit of relationship recomputation; only changed roots emit search updates. Start from `src/catalog.rs`, `src/search.rs`, `src/inbox.rs` and `tests/failures.rs`. Add admission and visibility tests before expanding readership. Keep unsupported product surfaces disabled; this checkpoint does not claim Gate C.
