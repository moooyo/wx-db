# What can be removed from the personal archive?

[Architecture](../ARCHITECTURE.md) · [Delivery order](personal-archive.md#delivery-order) · baseline `5d286a2` · 2026-12-15. These are **trial deletions in disposable macOS copies**, not changes to the shipped Rust code or data. The unit of review is a behavior and its callers, not a module's line count. The library is public: no caller in this unpublished project does not rule out a private downstream user.

| Experiment | Net fewer Rust lines vs. baseline | Evidence |
|---|---:|---|
| A. Unused API and private dependencies | 226 | All targets checked; all 232 original tests passed unchanged. No on-disk or protocol change. |
| B. A plus batch leases and isolated range entry | 458 **including A** | 450 implementation lines and 8 net test lines. All targets checked, 232 tests passed after adapting three cases, then the delivery probe passed. Experimental Journal 7, not a drop-in replacement. |

### Follow-up results and recommended order

**Start with C and D.** They keep Journal 6, the wire format, CLI behavior and the original tests. E is a separate library simplification before considering a lease schema break. F deliberately retires features and is not part of the default cleanup.

| Trial vs. `5d286a2` | Net implementation lines removed | macOS results |
|---|---:|---|
| C. [Expanded API cut](#further-no-caller-candidates) | 411 including A and the isolated writer from B | 232 original tests passed on rerun; delivery passed. |
| D. C plus [unused search data](#remove-write-only-search-data-not-search-modes) | **440 including C** | 232 original tests and delivery passed in an independent build. |
| E. [Single-target reads](#single-target-cleanup-without-a-format-break) alone | 268 | 232 adapted tests and delivery passed in an independent build. |
| F. [Forecast and periodic watcher](#replace-before-removing) alone | 361 | 232 adapted tests, remaining supervision checks and continuity passed. |

Counts include comments and whitespace. Do not sum rows: some overlap and no all-in-one patch was tested. C–F passed strict all-target Clippy. All experiments used locked, offline Rust builds; none qualifies Linux, live inputs, release builds or deployment.

**Reproduction notes:** C initially reported `archive is busy` in `full_checks_withhold_damaged_bytes_across_reopens_until_verified`. With no code change, three consecutive serial vault runs (5/5 each) and the normal full rerun passed. Cause unconfirmed; keep the reopen test and exclusive lock. An initial F probe found `recheck` still present because a concurrent build had replaced the shared binary. Use separate `CARGO_TARGET_DIR` values for concurrent trials. The isolated F rerun checked the binary flags before the probe. For the continuity probe, `age-keygen` was unavailable; the fixture instead used the project's Rust `age` dependency in a temporary Cargo example. No original backup or user data was used.

## First cut: no schema change

Remove these seven public methods together with the listed imports, re-exports and dedicated helpers. No behavior needs a replacement inside this repository.

| Location and method | Why it can go | What stays |
|---|---|---|
| [Journal](../src/journal.rs#L369) `release_lease` | No explicit release caller. This alone does not remove lease storage. | Sender file lock, exact receipts, test-only claims until the second cut. |
| [Journal](../src/journal.rs#L739) `register_generation` | Unused manual entry point; remove `GenerationSpec` too. | Inventory creates and checks generations transactionally. |
| [Journal](../src/journal.rs#L831) `check_continuity` | Unused alternate scan; remove `AnchorSample`, `ContinuityCheck` and `load_heads_map`. | Bounded head sampling, replacement detection, lineage and cursor checks in [inventory](../src/journal.rs#L905). |
| [Journal](../src/journal.rs#L1161) `record_coverage` | Unused default-namespace wrapper. | Actual range writes, exports and delivery. The now-orphaned writer is addressed below. |
| [Outbound](../src/journal/outbound.rs#L98) `has_outbound_work` | Redundant boolean wrapper. | The sender inspects its outbound plan, including delayed work. |
| [Lexical](../src/lexical.rs#L311) `wait_merging_threads` | Unused commit/reload helper, not a merge completion barrier. | Real index publication and matched snapshots. |
| [Money](../src/ledger/money.rs#L141) `with_scale` | No caller needs this explicit-scale constructor. | Currency-specific parsing, validation and checked arithmetic. |

The three dedicated source types live in [Journal types](../src/journal/types.rs). Keep this commit independently revertible.

### Further no-caller candidates

A second pass temporarily made library modules private to the CLI in a discovery copy. This exposed unused methods with common names that text searches had missed. Compiler reachability alone is not enough: check tests, examples, SQL, serialization and tools, then test deletions with the real public-library layout. Do not merge the discovery layout.

| Candidate | Removed in the trial | Still required |
|---|---|---|
| [Archive reader](../src/archive.rs#L131) and [inbox](../src/inbox.rs#L43) | `ArchiveReader::store_available` and `Inbox::scan` | The [actual store check](../src/scrub.rs#L231) on `Archive` and bounded `scan_batches`. |
| [Receipt parser](../src/journal/types.rs#L57) and [object enums](../src/journal/types.rs#L456) | `ReceiptClass::from_str_checked`, `ObjectState::as_str`, `ObjectObligationEventKind::as_str` | Serde, subject validation, event history and the two object decoders. Other enums use their own similarly named methods. |
| [Scoped identifiers](../src/ledger/ids.rs#L103) | `ScopedId::transfer_id` and `ScopedId::refund_id` | Both identifier kinds, their scopes, references and matching rules. |
| [Money helpers](../src/ledger/money.rs#L229) | `Money::checked_add`, `checked_sub`, `checked_neg` and their unused `MoneyError::CurrencyMismatch` branch | [Integer overflow checks](../src/ledger/reconcile.rs#L2991), `is_compatible`, scale validation and mismatched-refund reporting. Removing the public error variant also narrows its Serde input; keep it if an external consumer persists such errors. |
| [Reading profile](../src/contacts/readings.rs#L5) | Unreferenced `PROFILE` string | Pinned dictionary dependency, phrase exceptions and actual reading generation. |

These ten methods and associated symbols removed **121 lines** with the original 232 tests unchanged. Move `record_source_coverage` and `CoverageRangeInput` out of experiment B into the same no-schema phase: the wrapper above is their only internal caller. This reclassifies existing work; it does not add another copy of that saving. The combined API trial removed **411 lines** (226 + 121 + 64) while retaining all lease tables and Journal 6.

### Remove write-only search data, not search modes

The [in-memory contact index](../src/contacts.rs#L127) writes `lit_exact` and `initials`, but no query reads either field. Literal candidates use characters or adjacent pairs. Initials and mixed spellings use [phonetic pairs](../src/contacts/fold.rs#L609) followed by [path verification](../src/contacts/verify.rs#L305). Keep `full_reading` for suggestions. The [collector](../src/contacts.rs#L552) reads `alias_id` as a fast field, not as a stored document. Drop only its `STORED` option. This does not change the persistent chat schema.

Also test removing the extra `Names::_index` and [Lexical index handle](../src/lexical.rs#L109), retaining the actual readers, writer, published searcher and commit checks. The combined search simplification is 29 net lines beyond the API trial. It avoids unused indexing work; no latency or memory improvement was measured.

## Second cut: remove a competing delivery model

The actual [push loop](../src/relay.rs#L64) holds the [sender lock](../src/journal/outbound.rs#L75). Its [batch builder](../src/delivery.rs#L62) reads [bounded pending rows](../src/journal.rs#L264) without excluding leased items. A lease timeout neither prevents a second real sender nor proves delivery. Exact receipts make retry safe after a lost response. Remove the alternative claim model, not the working sender.

1. Remove `claim_batch`, `claim_batch_at`, `expire_leases`, `DeliveryLease`, lease diagnostics and cleanup on acknowledgment, rejection, reoffer and compaction. Remove the [required table, DDL and two indexes](../src/journal/schema.rs), `observations.attempts` and its corresponding fields, inserts and row decoders. Do not remove retry timing for uploads.
2. Remove the lease predicate and its arguments from `query_pending_items`. Update limit bindings and observation offsets only. Preserve retained/rejected filters, destination matching, predecessor blocking and sequence order. Keep both active and explicit-destination reads while they have callers.
3. Remove `record_source_coverage` and `CoverageRangeInput` after the wrapper disappears. This part needs no format break on its own. Keep inventory's atomic coverage writes, `coverage_ranges`, pending declarations, exact outcomes and export. In particular, do not shift the separate [range decoder](../src/journal.rs#L3022).
4. Bump only the Journal format. The experiment used 7 and rejected 6 before mutation. Preserve the matching older binary and queue; settle outstanding work with that pair before starting a fresh queue. If unique inputs remain, stop the switch. Never reset a queue in place or ship a silent conversion.
5. In [Journal tests](../src/journal/tests.rs) use pending rows instead of claim expiry in lost-reply and local/remote convergence scenarios. Keep reopen, same-ID retransmission, partial acknowledgment and final convergence. Update the [format refusal test](../tests/journal_proofs.rs) and retain the unchanged-file assertion. No test case was dropped.

**What the trial caught:** the first edit also shifted the unrelated range decoder. Compilation passed but eight cases in `coverage`, `coverage_delivery` and `long_running` failed with `Invalid column type Integer at index: 11, name: recorded_at_ms`. Restoring the namespace/schema offsets to 12/13 for ranges (11/12 for pending observations in the trial) fixed it. This was a trial edit error, not a defect in the baseline.

**Repeat before merging real code:** run these in each changed tree on macOS and Linux. The trial used a debug binary for the second delivery probe; repeat with release builds and a small Mac-to-Linux round trip for the actual change.

```sh
cargo fmt --all -- --check
RUSTFLAGS='-D warnings' cargo check --workspace --all-targets --locked --offline
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked --offline --no-fail-fast
cargo build --release --locked
python3 -I -B tools/verify_delivery.py target/release/wx-db
```

The local probe exercised sender exclusion, pinning, interrupted transfer, shared bytes, follow mode, live reads, restore repair, media isolation, fact conflict and remote corruption. The original A/B trials did not run Clippy or release builds.

## Single-target cleanup without a format break

**Independent trial, not part of A or B.** The sender already uses `live_pending`. The following changes retire library-only reporting options but leave the CLI, schema, receipts and active destination intact. They do change tests, so do not classify them as unused API.

| Remove or narrow | Replacement and regression coverage |
|---|---|
| [Destination summary](../src/journal.rs#L1806), `DestinationStatus`, `GapItem` | Drop the alternate history scan that computes a contiguous watermark, all gaps below the largest receipt and a trailing count. [Three unit cases](../src/journal/tests.rs#L169) can inspect committed sequences, rejected IDs and persisted recovery gaps directly. Receipt sets `[1,2,4]` and `[1,2,3,4,5]` must differ by exactly the requested items. The summary was not a sender input. |
| [Arbitrary-target pending query](../src/journal.rs#L280) and alternate SQL in [pending selection](../src/journal.rs#L2571) | Keep only the indexed active queue. In [rebinding tests](../tests/long_running.rs#L158), switch to an empty instance, the restored instance and the original instance, then reopen. Check pending IDs, old receipt rejection and the queue audit. This deliberately removes hypothetical queries without switching; it does not discard prior receipts. |
| [Observation metadata](../src/journal.rs#L1310) and `ObservationMeta` | Its three callers read just `retained`. Read that bit by exact UID and keep absence an error. Check rejected and conflicting inputs remain retained. |
| `observation_count` and [missing-object listing](../src/journal.rs#L1497) | Use the existing diagnostics count plus a direct slot lookup in the missing-object case. Keep declaration, contradiction checks, event history and retry. |

The trial removed **268 implementation lines** and added a net eight test lines (260 net overall). Unlike the original lease experiment this still uses Journal 6. If the lease format change is later chosen, redo the shared SQL bindings and row offsets once; do not apply both diffs mechanically or add their line counts.

### One index to investigate, not yet a deletion

The old [retry-time index](../src/journal/schema.rs#L520) orders historical delivery state by destination, instance and retry time. Scheduling now uses `live_uploads`. On empty in-memory copies of the actual DDL (Python SQLite 3.54.0), the four [upload query plans](../tests/upload_queue.rs#L325) and a point lookup by destination, incarnation and obligation were identical with and without `idx_object_delivery_state_due`. This is not a workload benchmark. Check the bundled SQLite version, real cardinalities, rebind and audit costs before omitting the index from a fresh schema. Do not drop `object_delivery_state` or the live retry indexes.

## Similar code worth keeping

- [Name search](../src/contacts.rs#L308) and [spelling suggestions](../src/contacts.rs#L392) both group by handle but rank different evidence and return different highlight spans. The CLI already computes exact results before invoking `suggest`, which searches again. Pass the existing result to a private suggestion path if optimizing this; keep suppression for standalone calls.
- [Time order](../src/lexical/collector.rs#L282) and [relevance order](../src/lexical/collector.rs#L560) have similar collectors but different scoring and tie-breaking. Do not drop one as a duplicate. Benchmark-only dense-budget controls and the exhaustive name oracle guard real search behavior.
- `stage_object` and `stage_attachment` are fixture conveniences, not evidence that [typed staging](../src/journal/staging.rs#L157) can be removed. Test-only readers can expose exact data that a status counter cannot prove. Do not make an entire integration-test API conditional on `cfg(test)`; integration tests link a normal library build.

## Replace before removing

**Full backup retirement trial:** the [repository removal and Restic experiment](backup-retirement.md) removed 3,082 Rust implementation lines from an isolated copy, including the watcher below. Both full and single-file restores passed on synthetic data. Quarantined publications and existing recovery points need separate transition decisions. Do not add the watcher estimate twice.

These are active features or test-backed behaviors, not dead code. Freeze new development on them first. Retire each independently only when its replacement works; otherwise leave it optional.

**Optional operations trial:** these two features can be isolated from the rest of the backup implementation. Together they reduce implementation by **361 lines**. Do not count the reduced test and probe code as implementation savings.

- **81 lines:** remove `producer status --forecast`, `Growth`, the 7/30-day [history scans](../src/journal/space.rs#L231) and their JSON output. Keep current limits, low-space flags, retained bytes, pending reservations, physical admission and rollback. The scan runs only when requested, so this simplifies the product, not normal sync latency. Update scripts first; an old request should fail rather than silently return no estimate.
- **280 lines:** remove the [scheduled watcher](../src/owner/recheck.rs), its five CLI flags, `drill_recheck` report, sixth monitor slot and the in-process permit shared exclusively with that watcher. Keep the serial protection listener, repository locks, ownership and repair fences, manual drill verification, historical evidence, revocation and private writer/projection status. The remaining monitor is still useful for distinguishing a blocked process from an idle one. Before retirement, check host startup arguments and provide an explicit manual check; automatic detection of damage or expiry between checks would be lost.

The capacity trial substitutes an unsupported-option test for forecast arithmetic. The supervision probe retains idle, lock, catch-up and privacy checks but omits the scheduled drill scenario. Passing those modified tests does **not** demonstrate feature equivalence or qualify a replacement backup method.

| Candidate, in retirement order | Required replacement or evidence |
|---|---|
| Manual batch/confirm/receive CLI surfaces | Document one `producer push` workflow and move manual-path scenarios to the stream. Keep shared [receive and confirm logic](../src/delivery.rs); local `sync` updates a view, not a remote archive. |
| Forecasting and detailed component supervision | Show pending age, disk refusal, last progress and actionable failures. Test a blocked writer and stalled projection before simplifying [monitoring](../src/owner/monitor.rs). OS restart alone cannot diagnose a live but stuck writer. Keep the private status path until an alternative works. |
| [Periodic drill rechecks](../src/owner/recheck.rs), watch flags, drill recording and revocation | Demonstrate scheduled backup reporting, manual verification and an actual restore. Separate the lock and outage checks in [supervision tests](../tools/verify_supervision.py) from retired watch behavior. Preserve export of historical facts and never turn a historic drill into deletion permission. |
| Live protection scheduler, status history and duplicate encrypted writers | Select a single tested daily method using the [restore procedure](../ARCHITECTURE.md#8-backup-and-restore). Check strict and incomplete cases, shared objects and repair. Remove scheduling before format writers. Decouple the progress callback in [custody](../src/custody.rs) before retiring [repository code](../src/protection.rs). Check remaining consumers before dropping dependencies. |
| Custom repository and encrypted bundle tools | Inventory retained points and demonstrate recovery for every retained format. Keep [repository reader](../tools/read_repository.py), [portable reader](../tools/read_bundle.py), decryption instructions and matching tools for as long as needed. Do not remove the last working restore path to save lines. |

## Other whole-feature candidates

These are product choices, not dead code. The experiments used separate macOS source copies of `5d286a2`, with the original backup subsystem present. No deployed configuration, private archive, downstream accounting workflow or unattended input directory was inspected.

### Prefer small, independent retirements

- **Beancount export only:** remove [the writer](../src/ledger/export.rs#L193), its formatting, account checks and format selection, not the CSV writer or statement parser. The isolated trial removes 342 net implementation lines including comments. This removes a real output format. Verify that no personal accounting workflow consumes it. It need not change the ledger JSON, CSV columns, adjustment handling or storage.
- **Watched JSONL directory:** remove [the scanner](../src/inbox.rs), [worker](../src/owner.rs#L399), writer commands and monitoring fields if there is no drop-directory producer. Use explicit offline `import` for raw envelopes and `producer push` for the Journal. They are not interchangeable file formats. Account for unprocessed drops first, including rejected inputs. Transfer probe fixtures that only needed a Web reader can omit `--inbox`; tests that actually feed files need replacement live-delivery fixtures. Do not delete files from an old inbox.
- **Online full rebuild:** replace [SIGHUP handling](../src/owner.rs#L459) and the [background build and publication loop](../src/web.rs#L692) with a maintenance window. Stop the owner, use the existing bounded CLI `rebuild`, restart and verify the view. Keep incremental refresh, reader snapshots, retry, old-view preservation, stale-cursor rejection and [generation limits](../src/publication.rs#L20). Remove startup-only flags and update Web and SSE consumers together. The trial handled SIGHUP explicitly without rebuilding or terminating; simply removing the handler can terminate a Unix process.

The last two together removed **305 net implementation lines**. A modified reader probe exercised 15 live deliveries, concurrent search and coverage, no live generation switch, stale cursor refusal, a refused offline rebuild retaining the old view, a successful offline switch and identical hits after restart. The delivery probe passed with its Web fixture no longer requesting an inbox. These are not drop-file or live-rebuild equivalence tests. Migrate affected service examples, view, continuity, supervision and soak probes before retiring either feature.

### Reduce accounting only after checking for real use

The [accounting projection](../src/ledger/reconcile.rs#L1323) builds balanced postings, manual journal adjustments, account labels and per-currency balance reports even for `ledger`. Personal statement lookup need not do this. Removing it also drops `journal_entry_id` from CSV, balance fields and entries from JSON, and the Beancount path. Keep original statements, explicit source IDs, category decisions, amount validation, disputes, refunds, FX evidence, currency-specific totals and [statement controls](../src/ledger/reconcile.rs#L2780).

Two counterexamples passed the initial reduced suite but changed behavior:

1. The [posting builder](../src/ledger/reconcile.rs#L2528) was the only place checking several monetary combinations. At `i64::MAX` minor units plus one unit of fee, the baseline rejected the expense; the first cut accepted it. Keep checked amount-plus-fee and gross-before-discount calculations independently of posting generation. Exercise both boundaries.
2. A valid `post_adjustment` can supersede a prior category. Filtering it out before resolving supersession reactivated the old category. The guarded trial refuses both report and CSV when adjustments are present, including a superseding one. That avoids a misleading result, but losing access to a user's ledger is not an acceptable rollout. Inventory these decisions first; keep accounting where needed. Do not discard or reinterpret the original facts.

### Remove speculative matching, not transaction identity

The [all-pairs report](../src/ledger/reconcile.rs#L798) compares every pair of settlements to report shared raw order conflicts and suggest matches. At 10,000 settlements this is 49,995,000 pairs. [Heuristic refund guesses](../src/ledger/reconcile.rs#L2409) are also advisory. In the trial, group by nonempty raw merchant order, retain distinct payment ID conflicts and explicit owner splits, and omit the two guess types. Keep unresolved observations visible, ambiguous exact targets, [hard purchase links](../src/ledger/reconcile.rs#L2345), manual allocation and cumulative refund limits. The input, output and user value differ from contact or message typo suggestions, which stay.

Grouping and removing suggestions are separate choices. The all-pairs loop can be avoided without dropping the hints by indexing their actual eligibility keys if they matter. Large shared-order groups and exact refund scans can still be expensive. Do not claim globally linear reconciliation.

### Whole-feature trial results

- **Export-only cut:** strict Clippy, 12 ledger unit tests and the finance restore integration test passed. On a fixture with shared raw order numbers, a refund, JPY and an applied balanced manual entry, `ledger` JSON and settlement CSV were byte-for-byte equal to baseline. Beancount succeeded only on the baseline.
- **Broader cut:** the guarded variant removed 1,332 net Rust implementation lines (1,027 ledger and CLI including the export-only cut, 305 input and live rebuild). Counts include comments and exclude test modules. Strict all-target Clippy and 230 tests passed: 232 baseline minus two Beancount tests and one inbox test, plus a new overflow test. Mixed tests were adapted; this is not feature equivalence. The unmodified reader probe failed with `no epoch switch`, as expected without live rebuild. The replacement offline-rebuild probe and delivery probe passed against the same binary. No release, Linux or actual SSH run was performed.
- **Differential check:** an eight-row fixture included CNY, JPY, USD, failed payment, invalid precision, raw order collision, linked and unlinked refunds, duplicate file submission and owner categorization. Rows, amounts, exact links, conflicts, decisions and CSV values agreed after excluding retired fields and optional hints. A valid manual adjustment that formerly succeeded now stops both outputs. Do not roll out this variant if adjustments are needed.
- **Diagnostic timing only:** in one macOS debug run, median of three CLI `ledger` invocations for 1,500 distinct orders was 951 ms at baseline, 849 ms without postings but with all-pairs matching, and 69 ms in the grouped guarded trial. At 500 orders the medians were 110, 103 and 29 ms. These synthetic results favor changing candidate enumeration, not removing accounting for speed. They do not predict production performance or shared-order worst cases.

**Recommended order:** verify external consumers, then consider the export-only and inbox cuts. Switch to offline rebuild only after adapting the operating procedure. Treat grouping as a separate improvement. Defer full posting removal until its two counterexamples and the handling of real owner decisions are settled. Keep room replay audit, WAL progress, original custody, offline article imports, contact readings, exact search and recognition evidence; they are not alternate copies of these features.

## Consolidating delivery and maintenance

This separate macOS experiment starts at `5d286a2` **without** the earlier changes. It removes 216 net Rust source lines including comments and formatting, excluding test edits. Only **104** belong to the recommended delivery cuts; keep the remaining 112 lines of optional integrity scheduling for now. No live account, host scheduler, actual SSH deployment or user scripts were inspected.

### Three delivery cuts worth making

- **33 lines: manual batch exchange.** Retire `producer batch`, `receive`, `producer confirm` and [the line writer](../src/delivery.rs#L93) after checking scripts. This drops manual interchange, not the protocol. The [stream receiver](../src/transfer.rs#L214) and [sender](../src/transfer.rs#L633) still call `delivery::receive` and `delivery::confirm`; `batch` validates exact receipt prefixes. Preserve `receive-stream` for exclusive offline use and `receive-stream --live` for the running owner. They differ in who holds the archive lock.
- **4 lines: `serve --delivery`.** Use `owner --web-port` for combined intake and reading. Keep `serve` for reading without enabling the delivery socket, especially [single-room use](../src/main.rs#L338). The routes already share one implementation. The practical saving is one supported configuration, not a second server. Scripts must discover the Web port via `owner-status`, not assume the interactive startup line. Do not convert scoped reading into an unrestricted owner.
- **67 lines: [continuous sender](../src/relay.rs#L64).** If launchd is adopted, run a normal `push` per tick, not `--once`. A normal invocation drains multiple bounded rounds, while `--once` handles just one. Retire `--follow`, the idle poll, capture-version helper and in-process reconnect loop only once scheduled retries, visible failures and restart after sleep work. Preserve the sender lock, timeout, pinned identity, rejection handling, causal blocking, durable media backoff and due retries. A scheduled tick may wait minutes rather than seconds. It still starts a transport on an empty queue; it is not an idle-network optimization.

**Counterexample:** an initial variant skipped connecting when no work appeared ready. All 232 adapted Rust tests passed, but the delivery probe failed at the stale-instance check (`expected failure`): the archive had been restored with a new incarnation and the sender reported success without checking it. Always perform the [initial identity exchange](../src/transfer.rs#L604) before using the local plan to stop. In the corrected trial an offline owner left all 513 synthetic messages queued. The next drain sent 256 + 256 + 1, all 513 became searchable and the next run sent zero facts. A separate coverage-only test delivered two declarations on successive invocations with no messages.

### Keep the optional scrub loop for now

Removing [the periodic worker](../src/owner.rs#L690), `--scrub-interval`, its writer messages and status fields worked mechanically. It does **not** follow that a timer invoking `scrub` is equivalent. A live owner holds the exclusive archive lock; the command failed with `archive is busy`. When an original was changed to different bytes of the same length, the media endpoint served the changed bytes before detection. After stopping the owner, an offline scrub detected and quarantined the object; the restarted endpoint returned 404. This is a detection window, not a regression introduced by deleting a hash check: [normal reads](../src/recovery.rs#L469) already rely on known health and length. Periodic scrub narrows the window but cannot guarantee verification before every read.

Leave the existing worker opt-in. If later removed, establish a real maintenance window that stops the owner, runs enough bounded batches to finish a cycle, reports quarantine or inconclusive checks, and restores the prior service state even on failure. One command checks at most one batch, not the entire store. Do not delete the scrub state, marker, quarantine, repair or media invalidation logic.

### What was tested

The final 104-line subset, with the original scrub loop restored, passed strict all-target Clippy, all 232 adapted tests (68 library, 17 binary, 147 integration) and the modified delivery probe. A one-second scrub interval in the synthetic trial automatically quarantined the same-size mutation while serving, and HTTP 404 persisted across restart. The modified delivery probe exercised startup failure and the next run, idle handshake, sender exclusion, live reads, 4 MiB resume, shared originals, recovery reoffer, blocked successors, retry deadlines and repaired corruption. The unmodified release, view and reader probes passed, including scoped privacy, media, SSE and startup recovery. Four Rust test files were adapted: manual CLI cases now check the shared receipt functions and stream, and the follower case uses repeated drains. These tests cannot establish launchd behavior, Linux compatibility or parity for the retired options. Check the owner, article and supervision probe expectations before changing any maintenance flags. Re-run the exact chosen subset before merging; other trials touch the same owner and CLI code.

## Journal storage redesign

The [single-target Journal review](journal-simplification.md) distinguishes the tested three-to-one scan table merge from a nine-table SQL prototype. Queue tables are replaceable only together with their indexed selection, atomic transitions and audits. The existing lease experiment and the new scan experiment used different disposable layouts; do not ship either as a shared format number or sum their results as a combined test.

## Archive and Catalog boundary

**Keep both the logical separation and the two SQLite files.** Simplify operation instead: one root, one owner, one rebuild command, one portable recovery path. This is not a requirement for separate processes. [Archive](../src/archive.rs#L339) owns durable evidence and receipts. [Catalog](../src/catalog.rs#L189) consumes a committed prefix in order and records the projection cursor with the work. A [matched reader](../src/catalog/reader.rs#L52) still needs the right [Tantivy generation and change sequence](../src/search.rs#L103) even if the SQL tables share a file. A fresh search index still needs resolved messages, aliases, attachment positions and a stable way to account for edits and deletions.

### Single-file trial

Disposable macOS debug builds from `5d286a2` used the same Rust projection and Tantivy logic. The experimental layout moved the 15 derived tables into the 13-table Archive, kept separate connections, used FULL synchronization for both writers, and reset derived tables on restore and rebuild. It used in-place rebuilds, **not** a second set of shadow tables. It is not a production alternative. Fresh data: 20,000 short messages in 80 rooms plus 1,000 edits, then one extra append. No media bytes. Both layouts returned identical raw exports, search hits, counts, conversation context and timelines after the extra append, restore and offline rebuild. Both independently readable backups restored the same archive UID under a fresh incarnation.

| Observation | Separate files | Shared file in the trial |
|---|---:|---:|
| Active SQLite page footprint just before the extra append, excluding WAL and Tantivy | 8,482,816 + 38,055,936 bytes | 46,534,656 bytes |
| SQLite member of the portable bundle after append | 8,482,816 bytes | 46,538,752 bytes |
| Append while holding a projection write transaction | Committed in 20 ms | `database is locked` after 5.5 s; retry after release succeeded |
| Abandon a built candidate before publishing it | Old generation and handle still valid | Old generation replaced; old handle failed validation |
| Inject a broken foreign key only in the handle map | Archive backup succeeded | Backup failed with `invalid archive foreign key` |

The 5.49× difference concerns **the SQLite snapshot only**, not total disk space, a media-heavy backup, Restic growth or network transfer. The current [backup](../src/recovery.rs#L507) copies the entire SQLite database. Dropping the projection tables from a separate copy left its size unchanged, with 9,291 free pages. Vacuuming reduced that copy to 8,343,552 bytes with 21,001 facts. A selective exporter could avoid copying caches but would add another schema-sensitive recovery step. Both files on one disk still share disk loss and space exhaustion.

A separate live-owner probe received two messages while projection was locked and caught up from zero after release. With the active Catalog file unavailable, intake, raw export and backup still worked, search failed visibly and offline `rebuild` restored both hits. Blocking the index directory before candidate creation left the old generation intact in both variants. To exercise a later failure, a separate test abandoned a built candidate without calling [publish](../src/publication.rs#L38). Only isolated builds asserting their own file layout were counted.

The single-file prototype passed 15 of 16 selected tests. The incremental-versus-rebuild comparison failed with `catalog mismatch; run rebuild` when an older Catalog handle was reused. This is a limitation of the in-place prototype, not a proof that single-file designs cannot work. A shared writer could serialize all mutations, and shadow tables or one large transaction could protect rebuilds. These choices trade a file for coordination, long writes or extra space. Committing receipt and projection together would additionally make intake depend on successful interpretation. None makes Tantivy part of the SQL commit.

### Simpler alternatives inside Catalog

- **Keep small updates incremental.** A separate two-file variant forced the existing full-room path for every change. For one edited message, median CLI `status` including catch-up over five warm samples was 11 vs. 33 ms at 1,000 messages in one room and 14 vs. 289 ms at 10,000. Final hits and room audits agreed on this fixture. Of 17 selected tests, [two failed](../tests/delta.rs#L196): a failed room rewrite left `consumed` at 3 rather than 2, and an OCR update triggered `unexpected rewrite`. A dirty mark still permits later recovery; this is changed transactional behavior, not evidence of lost Archive facts. Keep [bounded graph updates](../src/catalog/delta.rs#L107) and the large-change fallback.
- **Optimize stored representations before changing file layout.** In the rebuilt 20,001-message view, the `messages` and `claims` tables alone used about 15.9 MB and 6.9 MB, respectively. An experimental Catalog-only encoding omitted default and empty fields, without changing external output. Catalog size dropped from 38,060,032 to 31,657,984 bytes (16.8%). Raw facts, hits, counts, context, timeline, coverage and room audit matched the baseline fixture. All 232 unchanged Rust tests passed in the compact two-file variant. This adds encoding work and a new derived format. Do not ship it for a synthetic saving alone; check realistic data, build cost and missing-field validation first.
- **Simplify lifecycle, not recovery.** Keep the current view and build an isolated candidate during maintenance. Validate archive identity, incarnation, cut, dirty rooms, search sequence and document counts before switching. The old view survives failure. Do not implement hot failover, a new consistency service or automatic cleanup as part of this decision. Never insert unique user annotations into the disposable store.

## Do not delete on the strength of a caller count

- `live_pending`, `live_coverage`, `live_uploads`, generation metadata and binding outcomes support retry and explicit reoffer after restore. `object_obligation_events` also participates in audit and triggers. SQL and startup checks are callers even when Rust symbol searches are quiet.
- **A fact receipt is not a cleanup decision.** [Compaction](../src/journal.rs#L664) can remove the payload required by [late staging](../src/journal/staging.rs#L201). An [existing test](../src/journal/tests.rs#L1113) demonstrates this sequence. Keep compaction and [staged reclamation](../src/journal.rs#L1714) out of automatic operation. A preview must report blocked slots, shared references, pending work and uncertain backup coverage, not merely ages.
- Keep verified installation, store identity, interruption recovery, quarantine, explicit repair, disk-space refusal and independent restore. One bad original must not silently become a valid one or block unrelated messages.
- Keep matching search snapshots, room privacy, bounded media checks, replay equivalence and exact money handling. A simpler interface does not require removing working correctness checks or entire business modules.
