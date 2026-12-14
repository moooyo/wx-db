# wx-db V2 — Implementation and release plan

**Status:** Implementation in progress · 2026-12-15. No release gate has been signed off. Start with [integrated delivery order](#9-integrated-delivery-order), [publication delivery](#10-publication-delivery) and the [evidence report](v2-progress.md).

**Scope:** Greenfield implementation. `ae167d4` is historical context for the counterexamples only.

**Design:** [Archive architecture and invariants](archive-v2-architecture.md).

## Start here

Use **M0–M8** as the only milestone IDs. They describe deliverables, not nine sequential sprints. The first runnable product is a searchable, independently restorable text archive, not a framework with empty adapters. The first operational release adds continuous capture, names, original media, coverage, Web and CLI. Accounting, received publications and intelligent retrieval are separately qualified capabilities.

| Release decision | Required evidence | No-go examples |
|---|---|---|
| A · Text archive (M0–M2) | From synthetic input to a CLI hit and exact context, then rebuild from a text-only backup in an empty root. Permutations and retries preserve identities, claims and decisions. | Silent overwrite, unresolved action discarded, incorrect count, unstable anchor. |
| B · Independent archive (A + M3–M4) | Standalone and collector/server converge. Independent restore reproduces retained objects, placements and declared gaps without the source. | Missing acknowledged item, false receipt, unexplained object or coverage gap. |
| C · Base release (B + core M6 + M7) | Exact Web/CLI reads, independent export, operational checks, two-platform qualification, soak and recovery report. | Stale permissions, incomplete results labeled complete, unverified restore or a failed required gate. |
| Received publications (M2–M7) | Gate B plus [PA delivery and acceptance](#10-publication-delivery), applicable shared retrieval, policy and operational tests. | Lost head article, preview promoted to full text, stale image evidence, mixed revisions, unexpected reader network access or unreported gaps. |
| Ledger add-on (M5) | R15–R18 plus R20 extended to finance; client, export and restore checks for the enabled surface. | Unexplained amount, currency mix, lost override or unbalanced posting. |
| Optional features | Explicitly qualify automated suggestions, MCP, OCR/ASR execution, related discussions or native UI before enabling each. Rerun applicable recovery, scope and client gates. | Any change to exact membership, unapproved scope expansion or a dependency on models for primary archive reads. |

A failed optional gate keeps that capability disabled; it never excuses failure of a shared archive invariant. Evidence of a defect in a shared path blocks every affected release.

## 1. Delivery strategy

Build one new system for empty archives. Do not port the prototype feature by feature, migrate its data, preserve its interfaces, or keep it running alongside the new implementation. Git history is sufficient reference. The first working program can be much smaller than the prototype. Replace code on a task branch, keep each delivered milestone buildable and expose only capabilities that pass their gates. Never delete user data as part of initialization.

Use synthetic fixtures first. Restrict subsequent source acceptance work to explicitly approved inputs and policies. A release gate is passed by repeatable evidence, not by an earlier implementation's behavior or an unrelated test suite.

**Delivery order:** M0 → M1 → M2 establishes Gate A. Start M3, the M4 object design and M6 read service after M1; complete M3 after M2 and finish M4 after M3. M5 runs independently after M2 and needs M4 for its final recovery drill. M6 base clients need M2 and M4, not M5. M7 qualifies the base after M3, M4 and core M6. M8 may be developed after the relevant interfaces stabilize but ships independently after Gate C.

| Milestone | Depends on | Parallel work unlocked | Exit deliverable |
|---|---|---|---|
| M0: specify | None | Tantivy schema and benchmark harness, golden inputs, terminology and retention decisions | Executable fixtures, expected outcomes and first scale measurements |
| M1: searchable text archive | M0 | Archive kernel, text projection, Tantivy indexing and CLI search | Durable record → observation → message → searchable hit → original context |
| M2: relationship convergence | M1 | Names/membership, content tree, decisions, change feed | Empty rebuild and incremental reads agree under permutations |
| M3: capture and delivery | M1; M2 for end-to-end sign-off | Shared adapter, local append, remote journal and receipts | Same accepted facts in local and two-stage modes |
| M4: objects and recovery | Start object schema and cut manifests after M1; finish after M2–M3 | Media slots, streaming, backup, offline restoration | Restored archive independent of upstream and cached views |
| M5: ledger | Start after M2; final recovery check after M4 | Statement parser, matching, journal, owner review | Reproducible accounting with no unexplained differences |
| M6: extended retrieval and clients | M1 search; M2 identities and M4 objects for base sign-off | Web/CLI, status, export; ledger and MCP only when enabled | Scoped, traceable results and reliable catch-up |
| M7: release | Gate B + core M6 | Soak, capacity, clean install, restore drill, runbook | First deployment qualified or documented no-go |
| M8: optional intelligence | M4 and M6 contracts; independent release | OCR/ASR versions, semantic evaluation, native polish | Measured improvement without weakening M0–M7 |

## 2. Build from the archive outward

Start with a Rust library and a thin binary. These are logical modules, not a required crate count. Introduce separate crates only for demonstrated dependency, platform or build boundaries. The kernel must be testable without a live source, HTTP, search engine, UI or model dependency.

| Boundary | First needed | Responsibility and dependency rule |
|---|---|---|
| Domain | M0–M1 | Typed identities, observations, time and deterministic rules; no I/O, clocks or random ID allocation inside reducers |
| Archive | M1 | Own the canonical SQLite schema, append transactions, immutable facts, decisions and read-by-cut contract; depend only on domain contracts and storage libraries |
| Projection | M1–M2 | Read facts, resolve typed relationships and publish replaceable views; never write back to the authoritative archive |
| Lexical retrieval | M0–M1 | Tantivy is the only full-text engine. Consume the Catalog change feed; keep the archive kernel independent of index availability. |
| Capture and delivery | M3 | One source pipeline and receipt contract. Local append is transactional; remote capture needs a durable producer journal and staging |
| Object vault and recovery | M4 | Immutable bytes, manifest closure, replica checks and empty-target restoration; never require existing projections |
| Ledger | M5 | Typed money, settlement, matching and postings using observation and decision contracts |
| Client integration | M6 | Extend the M1 query contract and generation handling to all clients and enabled content kinds; no independent business rules per client |
| Composition root | M1 onward | Wire only implemented modules, manage service ownership and provide diagnostics, offline rebuild and restore |

Do not scaffold unused service layers. The first executable includes fresh initialization, synthetic input, append, replay, inspection and Tantivy text search. Do not prototype a second production full-text backend.

### First implementation batch

| Work item | Deliverable | Ready when |
|---|---|---|
| 0A · Scaffold | Minimal compilable workspace, library, thin binary, locked dependencies and offline synthetic test entry point | Clean checkout builds with no archive or source present. |
| 0B · Fact contract | Typed record and observation examples, null/absent distinction, stable anchor encoding, retry and conflict outcomes, semantic comparison format | Fixture oracle describes R01–R07 and distinguishes state recurrence from a retry. |
| 0C · Retrieval contract | Check the four linked fixture sets with independent oracles; implement the mixed analyzer and Tantivy scale harness | Expected matches, spans, facets and failures are machine-checkable; reports identify configuration and limits. |
| 0D · Failure harness | Deterministic seeds and fault boundaries for journal, Archive, Catalog, object and index publication | Each interruption has a specified restart outcome. Exercise each boundary when the owning store lands, not as a mock release pass. |

Start 0B–0D in parallel after 0A. In M1, implement the append/retry transaction first, then the Catalog text builder and Tantivy consumer; the text backup and offline reader can proceed in parallel once the fact format is pinned. Finish with a single automated fresh-root → append → search → context → backup → empty restore → search comparison. No external server, model or personal account is required.

## 3. Milestones and gates

### M0 — Define contracts and fixtures

- Define glossary, ownership and namespace rules, stable serialization, declared source coverage, independent storage policy and supported failure model. Choose conservative defaults: local-only, no automatic ambiguous merges, optional models disabled, no source deletion.
- Commit synthetic fixture builders and a semantic comparison tool. Compare stable handles, facts, relationships, intervals, supported decisions, problems and amounts, not binary database bytes, internal integers or rebuild-local timestamps.
- Turn historical counterexamples into independent acceptance fixtures with explicit expected outcomes. No test requires building the prototype or matching its outputs.
- Create a minimal buildable workspace and publish the fixture format, benchmark environment and workload generator. Label measured, designed and unverified capabilities separately.
- Freeze the [cross-component search fixtures](search-contract-fixtures.json). Apply [S01–S06](search-architecture.md) alongside T/P/F: publication consistency in M1, handle binding in M2, incomplete coverage in M3–M4, passage correlation in M4–M6, client parity in M6–M7 and optional discussion ranking in M8.
- Freeze the [contact search cases](contact-search-fixtures.json) and [P01–P05 gates](contact-search-design.md). P01 defines the matching oracle in M0; implement scoped name search and reading generation in M2 (P02–P03), then qualify picker behavior and realistic latency in M6–M7 (P04–P05).
- Freeze [typo recovery fixtures](fuzzy-search-fixtures.json) in F01. Follow the [separate suggestion gates](fuzzy-search-design.md) for F02 contact matching in M2 and F03–F04 scoped phrase suggestions and qualification in M6–M7. Automatic suggestions stay off until qualified.
- For T01, run the [mixed-clause fixtures](tantivy-mixed-fixtures.json) through the production analyzer, query compiler and highlighter. Check all expected and excluded passage IDs, rejected single clauses and original UTF-8 spans. Extend coverage to quoted phrases, Boolean clauses, grapheme boundaries, overlong inputs and independent source values.
- In parallel with archive fixtures, implement [Tantivy design gates T01–T02](tantivy-index-design.md) in a reproducible benchmark. Generate shuffled business timestamps, timestamp ties, mixed scripts, 1,000 conversations and rare and broad queries (1,000 and 100,000 known matches at 1M messages). Compare ordered chronological IDs and exact message facets with an independent matcher. The exploratory timings are not a substitute for this harness.

**Gate:** Record the first release-build Tantivy results at 100k and 1M before freezing the schema. A clean checkout can reproduce the named cases with no personal data. Preserve a test report with fixture versions and exact commands. No production writes.

### M1 — Deliver the first searchable text archive

- Introduce typed IDs, immutable input envelope and raw payload preservation. Initialize the current schema transactionally in an empty root. Check scope, uniqueness and format; test that an occupied or unrecognized destination remains untouched. Persist archive identity, generations, observations, source heads, stable allocations, versions and decisions.
- Implement append semantics for new, duplicate and conflicting IDs. Include a scoped source sequence and predecessor. Separate content deduplication from transition identity. Never silently accept a changed payload under an existing ID.
- Implement the first coordinated Catalog builder with text messages, a versioned checkpoint, issue recording and an offline rebuild to a **new** target. Pin the cut and interpretation version. Make a failed run restartable without touching the active generation.
- Commit a minimal change feed with each text projection update. Implement incremental Tantivy replacement and removal, crash-safe checkpoints, startup catch-up and an offline full rebuild. Expose CLI text search with hard filters, both event-time and relevance order, exact conversation facets, batched snippets and context landing.
- Exercise R21–R22 and T03–T04 for plain text now. Add shuffled late arrivals, same-time ties, edited text, interrupted index commits and reader restart. Check chronological pages and counts against the reference matcher and compare incremental vs. fresh indexes at the same cut. Extend T04 through M3, run T05 as rich content arrives in M2–M6, and qualify T06 under concurrent load in M6–M7.
- Produce a minimal text-only backup with its cut, source descriptors, stable allocations, decisions, retained inputs and version metadata. Restore offline into a fresh root without copying Catalog or indexes. Include a portable text export and sample reader. M4 expands the recovery contract to objects and independent copies.

**Gate:** R01–R03, T03, S01 and the text scope of R20–R22 pass. Record 1M end-to-end latency against the budget below, identify any slow stage and address or explicitly disposition misses before expanding the schema. Removing the index and rebuilding it recovers the same hits; a stopped indexer never blocks archive receipts. Duplicate delivery and restart preserve the business state. A fresh interpreter can read the documented fixture format; unknown payloads remain inspectable without being treated as ordinary empty messages.

### M2 — Make relationships and decisions converge

- Materialize scoped alias claims, positive and negative identity decisions, durable handles, redirects, revision/state selection and conflicts. Preserve source-specific uncertainty rather than guessing a global latest value.
- Implement reverse-indexed typed claims and resolution for quotes and recalls. Add names and membership intervals, revision-scoped content nodes, nested forwards and links. Recompute derived children, sessions and downstream invalidations on changes.
- Extend the coordinated Catalog transaction with durable unresolved actions and dependency-triggered re-evaluation. Track consumption, resolution and coverage independently. Add an audit that rebuilds one partition and compares it to the incremental view.
- Build the separate Tantivy name index and room-aware picker using pinned offline pronunciations. Exercise R02 with real name intervals, P02–P03 and S02. Evaluate F02 behind a disabled-by-default option. Re-run the text restore drill with late targets, scoped names and owner decisions.

**Gate:** R04–R07 pass, including all six permutations, earlier incomplete prefixes, second-candidate invalidation and a full rebuild. Replaying an explicit split never remerges the same evidence silently. Tests must exercise Rust production paths, not only the exploratory SQL prototype.

### M3 — Unify capture and acknowledgments

- Implement a single supported input pipeline. Persist accepted observations, extraction cursor, last observed state, obligations and coverage in one transaction: directly in Archive for standalone, in the producer journal for remote delivery. Retain source heads after queue compaction. Detect continuity changes and reconcile old ranges even when counts match.
- Add bounded batch leases, destination-bound durable receipts, idempotent retry, capacity reserves, stalled-delivery diagnostics and explicit coverage gaps. Release write transactions before external I/O; keep the single-writer ownership fence. Separate fact, byte and binding acknowledgments and give independent records fair progress.
- Resume the Catalog builder and independent indexes on startup, periodically, and on notification. Inject failure at journal commit, archive commit, lost response, consumer commit, worker restart and destination replacement. Exercise an offline collector against the identical synthetic source used in local mode.

**Gate:** R08–R11 and R19 pass. A long network stall does not prevent a capture transaction. No additional source change is needed to repair lag. Compare local and two-stage business results, not their archive ingestion sequences.

### M4 — Close the object and recovery loop

- Add versioned attachment slots, object declarations, binding observations, representation history, replica inventory and retained derivatives. Handle delayed and missing objects independently of messages. Implement bounded upload/download and seek operations, staged publication, orphan checks and quota handling.
- Implement owner-coordinated snapshot, manifest, encrypted independent backup and empty-directory restore. Pin a consistent evidence cut and object closure. A partial manifest must never be promoted as complete. Distinguish verified originals from previews.
- Provide proposed maintenance operations `audit`, `rebuild`, `backup`, `restore --into <empty-root>`, `verify-restore` and `export-archive`. These names describe the target interface, not commands available on the baseline. Define versioned machine-readable results and actionable nonzero exits.

**Gate:** R12–R14, the base archive scope of R20 and the applicable [object invariants](object-vault-architecture.md#6-object-invariants) pass. Use a supplied transcript fixture here; invoking a live model is not a prerequisite. With no source, cached projections, indexes or network, restore the fixture and verify object reads, message placement, selected transcript, decisions and documented gaps. A missing required object or incompatible format yields a precise non-success result.

### M5 — Qualify the ledger independently

- Preserve original statements, raw identifiers, source locators and typed status history. Keep unparseable rows and file control totals visible. Distinguish hard identity, candidate evidence and negative matches; make explicit decisions durable.
- Add settlement and allocation rules for partial/multiple refunds, unsupported currency precision, discounts, fees, internal transfers, reversals and manual adjustments. Use checked integer arithmetic. Separate confirmed, pending and disputed amounts and group by currency.
- Project balanced journal entries and export with stable provenance. Verify confirmed totals against the accepted statement set for each defined period and currency. Expose unresolved differences; do not hide them with auto-balancing edits.

**Gate:** R15–R18 pass. R20 and R21–R24 apply to every enabled financial surface. A second restore drill includes all ledger facts, manual edits and finalized journal references. Do not label a ledger suitable for formal use until the agreed reconciliation corpus passes.

### M6 — Ship the shared query service, Web and CLI

- Extend the M1 typed query plan and evidence links to richer content. Add online generation publication, safe reader handoff, child-document invalidation and cut-aware backfill. Preserve batch hydration and keyset timeline reads.
- Support typed range, scope, visibility and date filters across every enabled client. Handle multi-source snippets, time alignment, forwarded nodes, exact totals and stable context landing. Do not claim full semantic coverage when disabled.
- Deliver timeline, exact context, contact selection, media availability, coverage, repair status, owner decisions, portable export, resumable change reads and explicit snapshot reset. Add ledger review and read-only MCP only behind their own gates. Complete policy handling from capture through derived caches and restored data. Add versioned offline format documentation and a sample reader.

**Gate:** R21–R24 pass for enabled paths. Require the exact, name and cross-component tests in the acceptance map. Treat pending OCR and missing objects as coverage states, not zero matches. Policy changes take effect consistently during rebuilds. Index publication failure leaves the prior compatible generation readable. A disconnected client catches up without another new event.

### M7 — First-install and recovery qualification

- Run full and incremental workloads, mixed read/write tests, the [continuous-owner and mixed-workload scenarios](#8-operational-acceptance) and separate repeated restore drills on supported systems. Record exact versions, environment, latency distribution, memory, disk usage, backlog recovery and outliers. Qualify actual source formats separately with owner-approved data; record unsupported scopes.
- Rehearse first installation in an empty root. Compare the resulting archive with an independent restore of the same cut, including unresolved items, named identities, attachment roles, object availability, currency totals and manual actions. Require a disposition for every discrepancy.
- Refresh the operational runbook, deploy templates, backup schedule, stale-coverage alerts, restore report and release capability matrix. A release must not depend on experimental semantic features.

**Gate:** R01–R14 and R19–R24 pass for the base scope. Require R15–R18 when ledger is enabled. All applicable specialist gates must pass; exact recovery, policy and financial invariants cannot be traded for speed. A named owner accepts any known coverage exceptions before activation. No automatic data cleanup.

### M8 — Improve relevance only after correctness

- Version OCR and timed transcription outputs, make processing resumable and preserve manual edits. Separate chunk membership, chunk content version and embedding configuration. Rebuild only affected conversations and preserve exact search throughout.
- Establish a consented or synthetic labeled query set covering exact identifiers, colloquial Chinese, context, time filters, OCR and voice. Show related discussions separately. Compare lexical-only, character similarity, trained local embeddings with exact scan and optional ANN. Evaluate rank fusion only on a shared unit after eligibility checks; never merge raw message and chunk ranks. Record Recall@K, nDCG@10, latency, memory, build time and hard-filter violations.
- Ship a provider only if it adds measured relevance on a held-out set with zero hard-filter violations and acceptable operating costs. Keep a visible offline fallback. Native menu-bar polish comes after health and recovery controls work.

**Gate:** R21–R24 rerun with each optional mode enabled. Model removal, replacement and partial rebuild must not corrupt authoritative data or suppress exact search.

### Acceptance map

Each gate belongs to one specification. These ranges assign work, not completed checks. A multi-stage gate begins on the first supported slice and is repeated at final qualification. CLI/Web parity is mandatory; include MCP only when enabled. Test retained OCR/voice fixtures without requiring model execution.

| Register | Fixture / specification | First required | Completion |
|---|---|---|---|
| OV01–OV22 / OI01–OI20 | [Shared vault](object-vault-architecture.md#6-object-invariants) · [work and dependencies](#9-integrated-delivery-order) | M0 fault cases, M3 delivery, M4 recovery | Gate B for custody and recovery; Gate C for operational safety and lifecycle |
| PA01–PA22 / AF01–AF20 | [Received publications](publication-archive.md#6-article-acceptance) · [release conditions](#10-publication-delivery) | M2 identity, M3 push fixtures | Separate publication gate; shared invariants remain mandatory without articles |
| LR01–LR20 / L01–L10 | [Long-running operation](long-running-architecture.md) · [qualification scenarios](#8-operational-acceptance) | M0 fault harness; implement by owning milestone | Gate B for applicable integrity invariants; Gate C for all applicable operations |
| R01–R24 | [System regressions](#4-regression-register) | M0 oracle; M1 executable checks | Gate C for the base subset, M5 for finance, repeat for enabled extensions |
| T01–T06 | [Tantivy](tantivy-index-design.md) · [mixed clauses](tantivy-mixed-fixtures.json) | T01–T02 M0, T03 M1 | T04 by M3, T05 by M6, T06 by M7 |
| P01–P05 | [Contact search](contact-search-design.md) · [names](contact-search-fixtures.json) | P01 M0, P02–P03 M2 | P04 M6, P05 M7 |
| F01–F04 | [Typo recovery](fuzzy-search-design.md) · [suggestions](fuzzy-search-fixtures.json) | F01 M0, F02 M2 | F03 M6; F04 before automatic enablement, not a base requirement |
| S01–S06 | [Search composition](search-architecture.md) · [combined plans](search-contract-fixtures.json) | S01 M1, S02 M2 | S03 by M4, S04 by M6, S05 by M7; S06 only for M8 |

Record a report per milestone: commit, host and build, enabled surfaces, inputs and seeds, exact commands, pass/fail/blocked/not-applicable per gate, timings, gaps and the next action. An unexecuted test is not a pass. During outages preserve the last valid publication and all accepted facts; do not clear a populated root or advance a failed cursor.

## 4. Regression register

The earlier experiments were disposable, not committed tests. “Observed” means a synthetic baseline counterexample was previously reproduced, not that a V2 implementation exists. Additional scenarios are required acceptance tests.

| ID | Fixture | Required result |
|---|---|---|
| R01 | Same UID retry; same UID with changed bytes; identical text sent three times | One delivery effect, explicit conflict, three distinct sends |
| R02 | Name `A → B → A`; unchanged scans (observed) | Three transitions, two reusable values, current A, unchanged scans produce no new transition |
| R03 | Same body, corrected sender/status/order (observed); unsupported raw field | Preserve changed observation and raw types, correct supported projection, report unknowns |
| R04 | Two pending messages at identical order, second gains server ID (observed) | No overwrite; both original texts and stable handles retained |
| R05 | Original, quote, recall in all six orders (observed: only 2/6 correct) | 6/6 converge; 18 prefixes replay and retry; scope isolation; conflict on incompatible second target |
| R06 | Late older version (observed); unresolved concurrent versions; changed forward tree | No arrival-based regression; report ambiguity; replace stale derived children |
| R07 | Owner command before target (observed); merge, split, replay, explicit clear | Pending until applicable; no partial merge, lost correction or silent remerge |
| R08 | Same-name 500-row replacement (observed: 700 total) | 1,000 observations of distinct messages, generation transition, no silent missing range |
| R09 | Drain then scan unchanged source twice (observed: 200 rows requeued per scan) | No repeated uploads or false mutation counts |
| R10 | Stop after evidence commit, before projection (observed); restart with duplicate retry | Catch up without new input; no double application |
| R11 | Lost ACK, disk full, invalid batch item, long disconnect, slow media | Exact accepted IDs only; pending facts retained; bounded work, surfaced gaps, independent progress |
| R12 | Same-type originals in two slots (observed); same file in 100 messages | Independent placements; one account-local logical key per byte identity, shared transfer and intentional replica/encoding generations only |
| R13 | Message, binding, object and transcript in varied order; fresh rebuild (observed lost link) | Same placement, version, timed text and original object availability |
| R14 | Interrupted object publish, backup during ingest, missing replica, corrupt required object | No false verified status; prior backup remains valid; explicit recovery failure where applicable |
| R15 | Different merchants and payment IDs, same merchant order, CNY 33 and 67 (observed) | Two settlements, CNY 100; no fuzzy merge |
| R16 | Purchase/refund in either order (observed), split refunds, excess allocations | Same confirmed result and links or same explicit ambiguity; enforce cumulative limits |
| R17 | CNY 120, USD 10, JPY 1,000 (observed) | Three separate totals; no dimensionless sum; balanced postings per currency |
| R18 | Repeated and overlapping statements, failed payments, anonymous candidates, manual revisions | No duplicate confirmed settlement; unknowns visible; decisions survive parser upgrades |
| R19 | Restore destination to an older cut and reconnect producer | Detect incarnation change, reconcile available copies, report unrecoverable gap |
| R20 | Empty restore without source or prior projections | Equivalent archive semantics including actions, relationships, media and ledger; verify portable reader |
| R21 | Message before date lower bound (observed); scope and sender filters | No forbidden hits, snippets or counts in any enabled retrieval mode or client |
| R22 | 200,001 messages, unique tail conversation (observed); interrupted lexical rebuild | Every eligible page covered; rebuilding one index never destroys the other |
| R23 | Short and long client disconnect, epoch reset, filtered change pages | Applied cursor never advances past unapplied work; refresh does not require a future write |
| R24 | Owner retention changes, hidden scope, shared objects and backups | Consistent policy application, no unintended deletion of shared allowed content, documented expiry |

## 5. Verification and performance budget

Proposed checks from the new workspace root: `RUSTFLAGS="-D warnings" cargo test --workspace --locked` and `cargo build --locked --bin wx-db`. Add `cargo fmt --all -- --check` and an agreed lint gate. Run Linux qualification on `test-env` under the project's SSH workflow; local macOS checks do not substitute for that run. No machine connection or rollout is part of this proposal.

Run quick fixtures on each change, randomized event schedules and interrupted replays in CI, scale tests in release builds, and restore/soak qualification before release. Start index-only measurements in M0 and end-to-end measurements in M1. Repeat the 100k workload on retrieval changes and the 1M workload on schema, tokenizer and ranking changes. Separate top-K collection, exact facets, hydration and highlighting from total latency. Track index size, peak memory, build rate, commit-to-visible lag and query latency during merges. For randomized tests retain seeds and minimized counterexamples. Compare business keys, membership sets and amounts at the same input cut. Record the selected interpretation versions and distinguish actual protocol ordering from arbitrary reordering of independent observations.

| Workload | Proposed acceptance measurement, not a benchmark result |
|---|---|
| 10k / 100k / 1M / 10M messages | 10k smoke, 100k regression, 1M release target, 10M exploratory capacity curve. Include large groups, short texts, long forwards, repeated media and historical corrections. |
| Warm local exact query and context | At 1M, proposed P95 under 30 ms for top 30 including facets and hydration; under 20 ms for ±25 context. Separate cold-start and broad single-character queries. |
| Optional related discussions | Proposed P95 under 200 ms on the named reference hardware, including filter enforcement, embedding and ranking; record cold model load separately. |
| Live capture | Under healthy online conditions, proposed P95 under 3 s to visible and 5 s to searchable from a controlled source change, **including** debounce. Break out capture, queue, receipt, projection, indexing and refresh. |
| Large objects and idle sources | Memory scales with configured buffers and concurrency, not total object size. Zero payload re-enqueue for unchanged records. Record idle CPU, writes, backlog age and remaining disk. |
| Recovery | Record latest independently verified cut and elapsed time to usable exact reads. Agree on RPO/RTO after the first measured restore; zero loss within a declared complete cut, no silent gaps outside it. |

Publish hardware, storage, OS, build, dataset mix, warm-up, concurrency, sample count and P50/P95/P99. Do not conflate a target or a component timing with end-to-end results. A release may revise advisory latency targets based on evidence, never silently relax correctness requirements.

## 6. First deployment from an empty root

1. **Initialize.** Verify the destination is empty and acquire exclusive ownership. Create an archive identity, bind one account and record capture, retention and independent-copy policies. Refuse an occupied or unknown root without writing to it.
2. **Populate.** Start with an approved source inventory. Establish coverage from the source itself. Record unsupported content and missing objects; do not infer success from message counts alone.
3. **Prove recovery.** Take a complete backup at a declared cut. Restore offline into another empty directory, rebuild the views and compare identities, relationships, actions, object reads and currency totals with the original at that cut.
4. **Enable unattended operation.** Verify restart, catch-up, backup scheduling and alerts before relying on the service. If qualification fails, stop the affected work, preserve accepted facts and diagnose the failure. Do not reinitialize a populated archive.

## 7. Long-running work packages

The [long-running contract](long-running-architecture.md) is normative. LR01–LR20 refine M0–M7, not a replacement for the existing regression and search gates. Prioritize the safety wave, then the protection and lifecycle wave, then operational qualification. Runtime scaffolding needed for an earlier wave may land early. Gate B requires the applicable source, delivery and recovery invariants. Gate C requires every applicable LR outcome and the [operational scenarios](#8-operational-acceptance) on the actual release candidate. Record any optional disabled surface separately; a blocked shared invariant is a no-go. No deployment, data deletion or new storage destination is authorized by this plan.

| ID | Milestone | Deliverable and exit evidence |
|---|---|---|
| LR01 | M2–M3 | Bind producer, source namespace, schema and generation on both sides. A reused generation cannot conflate sources or advance a cursor. Export version lineage and separate current coverage from history. |
| LR02 | M3 | Transactional distinct byte counters, independently auditable after duplicates, limits, rollback, compaction and restart. Measure ingestion with growing retained history and zero backlog. |
| LR03 | M3 | Correlated, permanent fact rejection with independent progress, causal holds, inspectable retry and no acknowledgment on ambiguity or disconnection. |
| LR04 | M3–M4 | Classify remote object damage separately from transport errors. Retain the good producer copy, continue other uploads, and test recovery without ordinary overwrite. |
| LR05 | M4 | Identify snapshots by manifest, source instance, fact cut, object and coverage revisions and exact closure. Same cut with a late original must have distinct recovery outcomes. |
| LR06 | M6–M7 | Independent component retry and readiness. Restore a temporarily unavailable index without new messages, manual rebuild or service restart. |
| LR07 | M4, M7 | Owner-coordinated online snapshot and pins. Concurrent intake continues; an interrupted job cannot replace the last verified point. |
| LR08 | M4 | Physically incremental encrypted object repository with logically full manifests. Repeated backup transfers only missing data. |
| LR09 | M4, M7 | Bind independent-copy and drill attestations to exact items, failure domains, capabilities and expiry. Require LR05, LR07 and LR08 before authorizing protection decisions. |
| LR10 | M3 | Compact eligible journal payloads only after LR09 and retention approval. Retain heads, lineage and holes. Reconcile a restored target by exact ranges and exceptions. |
| LR11 | M3–M4 | Fence staging against recovery and cleanup. Prove last-reference checks, grace, quarantine and crash-safe restart before enabling reclamation. |
| LR12 | M1, M6 | Track active, building, retired, failed, rollback and leased generations; coordinate with LR15. Bound repeated rebuild space without deleting live readers. |
| LR13 | M4 | Periodic bounded integrity scrub, replica tracking and verified staged repair. Detect same-size corruption; never serve known damaged bytes as healthy. |
| LR14 | M6 | Separate archive-owner readiness and administration from Web startup. Disable Web or break a replaceable view without stopping durable reception. |
| LR15 | M6 | Short, cut-matched reads, bounded reader leases, cancellation, expiry and WAL checkpoint monitoring. No transaction spanning a client session. |
| LR16 | M3, M6 | Fair bounded scheduling by CPU, disk and network. Reuse finite transport sessions; supervise durable jobs and deadlines. Keep Inbox a bounded import surface, not a permanent queue. |
| LR17 | M3, M7 | Forecast physical headroom and reserved work. Test pressure transitions, admission refusal, no false receipts and safe resumption. |
| LR18 | M6–M7 | Content-free per-component status, actionable stalled-work alerts, deduplication and recovery notification. Distinguish idle, rejected, waiting and falling behind. |
| LR19 | M7 | Reviewed launchd/systemd configurations and runbook for start, stop, restart, upgrade, refusal and rollback. Preserve pending input across machine replacement. |
| LR20 | M7 | Execute L01–L10 on named builds; record a release decision, remaining gaps and measured recovery objectives. Repeat affected tests after material changes. |

## 8. Operational acceptance

The unit of qualification is a build, host, filesystem, policy and enabled workload, not a branch name. Use synthetic data and isolated directories. Record target and actual duration, process lifetimes and restart counts, workload seed, input and recovered cuts, pending age/bytes, gaps, RSS and descriptor trends, CPU, disk/WAL/checkpoints, query tails, commit-to-visible latency and backup/recovery timings. Retain final exit status and discrepancy reports. A smoke run is not a soak pass. Check existing R/T/P/F/S gates separately.

| Test | Workload | Pass criteria |
|---|---|---|
| L01 | 72 h with one continuous owner process | No owner restart, unexplained stalls, unbounded RSS/descriptor growth or lost accepted input. Track the owner PID, not only a test wrapper. |
| L02 | Seven days of mixed reads, capture, media, backup and indexing | Independent progress, no starvation, explainable memory and latency tails. Include two-host delivery. |
| L03 | Restart, transient unavailable components, interrupted commits and lost receipts | Catch up without fresh inputs; duplicate retries converge; unrelated tasks continue. |
| L04 | One million initial messages plus incremental writes, distinct new payloads, repeated edits, skew and dense rooms | Compare with full replay, track throughput at increasing history, bound work or explicitly measure fallback. |
| L05 | Extended offline period, reconnect, permanent conflict, incomplete restore | Preserve unconfirmed content, explain every gap, check capacity, fairness and drain time. |
| L06 | Constrained test volume and simulated failed writes | No cursor or receipt past durable data, no destructive cleanup, progress resumes after headroom returns. Never fill a shared host volume. |
| L07 | Missing and equal-length corrupt originals on either side | Identify the damaged location, prevent false verification, isolate unrelated work and repair from a verified independent replica. |
| L08 | Concurrent writes, snapshot, generation switch and cancellation | An independently readable snapshot matches its frozen cuts and closure. Verify no mixed readers or false complete copies. |
| L09 | Repeated rebuilds, shared references, active uploads, leases, pins and interrupted cleanup | Enforce grace and proof requirements, no loss of protected bytes and bounded retired storage. |
| L10 | Empty replacement machine, no source, old projections or original host | Verify bytes, business equivalence, policies and named capabilities; reconcile the new incarnation and measure actual recovery loss and time. |

Existing restart-and-restore loops contribute to L03, not L01. Isolated view probes are not L02 or L08. A manifest written beside the archive is not independent-copy evidence. See the [recovery objectives](long-running-architecture.md#5-online-backup-repair-and-upgrades) before first activation.

## 9. Integrated delivery order

One backlog, not three products. M0–M8 remain the only milestones. LR packages specify operating outcomes, OV packages implement the shared vault, and PA packages consume it. Where LR and OV overlap, ship **one** implementation and cite the same evidence against both obligations. The earlier article storage proposals are absorbed here, not a second storage track. OI, AF and L are test registers, not estimates of completion. [Current evidence and open defects](v2-progress.md#design-review-and-open-defects) take precedence over plans when describing availability.

| Sequence | Required work | Parallel work and stop condition |
|---|---|---|
| 1. Shared identity and proof | OV01–OV02 and OV11. Freeze portable envelope, typed receipts, the binding oracle and independent reader together. | PA01–PA07 on synthetic pushes; prepare failure fixtures for LR13 and LR16. Do not enable article capture against a backup reader that cannot enumerate its references. |
| 2. Safe publication and delivery | OV03–OV07, OV12–OV13. Separate logical content, local custody and repair work. | Test PA08–PA10 offline. Bring forward owner, pin and monitoring primitives from LR14–LR18 as needed. No new bulk writer until restart, quarantine and fair-progress cases pass. |
| 3. Layout and recovery | OV08–OV10, OV14–OV17 with LR07–LR09. Qualify raw and compressed round trips, online pins, streaming inventory and exact independent copies. | PA11–PA18 may use isolated fixtures after their dependencies. No live acquisition or new encoding in a relied-on archive before its recovery path passes. |
| 4. Operate and qualify | OV18–OV22 and LR10–LR20. Verify independent repair, pressure handling, lifecycle fencing, owner isolation and candidate operation. | PA19–PA22 qualify the enabled article profile. No automatic reclamation without LR09–LR12, L09 and explicit policy approval. No deployment implied. |

Sequence is a dependency order for sign-off, not a requirement to block independent development. At each step repeat affected R/T/P/F/S checks. Gate B needs the implemented custody path, including all applicable OI cases for storage, presentation, restore and concurrent ownership. Gate C additionally needs all OI01–OI20, applicable LR outcomes and L01–L10. A disabled optional feature never exempts its shared storage path. Record exceptions, not a blanket pass for an entire range.

### Shared vault packages

| ID | Owner | Deliverable and exit evidence |
|---|---|---|
| OV01 | M4 | Separate binary key dictionary, first publication, encoding, store and replica identity. Unknown size differs from zero. OI01–OI04, OI13. |
| OV02 | M2–M4 | Common envelope, per-position declaration, candidate and decision constraints, typed proofs and idempotent gap closure. OI05–OI12. |
| OV03 | M3–M4 | Intent-driven staging and publication. Fail at each file/metadata boundary; replay exactly once and never acknowledge early. |
| OV04 | M3–M4 | Bidirectional reconciliation including orphan files, unregistered bytes, partials and standalone imports. Demonstrate restart without guessing a binding. |
| OV05 | M4, M6 | Persist health and fence old checks. Withhold known damage in every reader, including after restart. OI14–OI17, LR13. |
| OV06 | M3–M4 | Repair a lost confirmed copy on the same instance without deleting receipts or claiming another slot. L07. |
| OV07 | M3–M4 | Isolate a broken or oversized partial without stopping an unrelated healthy transfer. Distinguish transient I/O. LR04, L05. |
| OV08 | M4 | Centralized two-level layout and generation locators; bounded enumeration, no direct business paths. |
| OV09 | M4, M6 | Encoding-independent logical and verified reads. Correct media ranges and explicit unsupported operations. |
| OV10 | M4 | Lossless standalone Zstd for suitable documents, raw media, declared independent decoder and portable export. OI02. |
| OV11 | M1–M4 | Indexed compact local keys, reverse bindings and stable exported identities. Measure full dictionary and relationship cost under sharing. |
| OV12 | M3 | Indexed active byte work with separate waiting, deferred, leased and repair work. Measure idle and one-ready cost against growing retained history. |
| OV13 | M3 | Coalesce bytes per target, confirm each position, rotate large objects and reserve service for maintenance. LR16, OI10. |
| OV14 | M4 | Stream checked membership segments, revision continuity and differences. Bound memory in the writer, independent reader and encrypted wrapper. |
| OV15 | M4, M7 | LR07: freeze snapshot and pin replicas and decoder dependencies; race with switch, interrupted copy and cleanup. OI18, L08. |
| OV16 | M4 | LR08: encrypted incremental repository, immutable full roots and salvage exceptions. Prove cache-free recovery and no redundant transfer. OI20. |
| OV17 | M4, M7 | LR09: exact independent membership, expiry and tested capabilities. Revoke protection eligibility when a trusted copy is lost. |
| OV18 | M4, M7 | LR13: schedule bounded scrubs and verified replacement; test simultaneous damage, stale success and healthy alternatives. L07. |
| OV19 | M4, M7 | Verify volume identity, offline aggregation and copy-before-switch migration. Preserve rollback, no writes to an absent mount. OI17–OI18. |
| OV20 | M3, M7 | LR17–LR18: report logical, allocated, temporary, orphan and reserved bytes; stop unsafe admission and resume. L06. |
| OV21 | M3–M4, M7 | LR10–LR12: fence staged and temporary reclamation against current, historical and pinned use. Rehearse without deleting authority. OI18–OI19, L09. |
| OV22 | M4, M7 | Independent portable reader, replacement-host restore, new instance reconciliation and exact recovery differences. OI20, L10. |

## 10. Publication delivery

Only pushes actually observed for the owner are the automatic discovery source. No subscription manager, polling publishers, enumeration of unobserved history or client-version workaround. A client supplying full push URLs is a design assumption, not a gate pass. Start with synthetic input, not a live account. [Article acceptance](publication-archive.md#6-article-acceptance) is independent of the base release.

| ID | Owner | Deliverable and exit evidence |
|---|---|---|
| PA01 | M2 | Publisher aliases, optional work links, article, push, item and share identities; reversible merge and split. |
| PA02 | M2 | Separate capture, editorial state, representation and owner decision. Preserve A → B → A and uncertainty. AF13–AF16. |
| PA03 | M3–M4 | Use OV02 declarations for raw input and every item, including unknown keys and repeated positions. No article-only manifest. |
| PA04 | M4 | Exercise shared publication, delivery, audit and independent reader with typed article references. AF19. |
| PA05 | M2–M4 | Reorder, duplicate, conflict and rebuild the same evidence; compare identities, positions, revisions and outstanding work. |
| PA06 | M3 | Parse single and multi-item pushes, preserving non-article notices and separate chat references. AF15. |
| PA07 | M2–M3 | Reconcile head, nested articles, wrapper and URL aliases. Preserve distinct items, declared counts and missing links. |
| PA08 | M3–M4 | Import supported owner-saved HTML, packaged pages and structured inputs with provenance. State the supported formats. |
| PA09 | M4 | Versioned static extraction and honest completeness for rich text, short posts, galleries and notices. AF01–AF08, AF18. |
| PA10 | M4 | Bind and repair required illustrations by exact capture; label unsupported, excluded and late candidates. AF04, AF09–AF12. |
| PA11 | M3–M4 | Policy-limited host acquisition from observed eligible links. Validate identity and stop on access conditions. No session dependency. |
| PA12 | M3, M7 | Reconcile discovery and bounded retries for known gaps, not historical publisher crawling. Resume without new pushes. AF17, LR16. |
| PA13 | M2, M6 | Ordered nodes, stable locators, content comparison and version-aware rendering. AF05, AF12–AF14. |
| PA14 | M6 | Separate Tantivy article documents, scoped publisher resolution, coverage and cut-bound navigation. No drift in message counts. |
| PA15 | M6 | Correlated and historical filters verified before aggregation and pagination, or rejected explicitly. No cross-version hits. |
| PA16 | M2, M6 | Navigate authorized message references in both directions; shares do not create duplicate publications or grant wider access. |
| PA17 | M6 | Offline reader, reading progress, bookmarks and anchored annotations; ambiguous relocation never moves the original. AF05, AF16. |
| PA18 | M4, M6 | Portable export with local resources, provenance, omissions and supported independent reading paths. |
| PA19 | M3, M7 | Report scope from observed positions through protected revisions. Verify live assumptions separately on approved data. |
| PA20 | M6–M7 | Measure skew, long documents, high sharing, media pressure and latency while chat, backups and search progress. L02, L04. |
| PA21 | M4, M7 | Rehearse unavailable source, deletion, edits, reprints, registration failure, delayed resources and restart. AF12–AF19. |
| PA22 | M4, M7 | Empty-host offline drill without client or old projections. AF20 and publication scope of L10. |

**Release rule.** Report AF01–AF20 for the declared profile, applicable R12–R14/R20–R24, S01–S05 and L scenarios. Verify zero external requests during offline read and restore. Separate offline import, received-push capture and automatic page acquisition in the capability report. No claim of live capture without approved source comparisons; no automatic fetch without explicit source policy and recovery qualification. A disabled path must be unavailable, not a silent partial success.
