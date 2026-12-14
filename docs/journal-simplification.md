# A smaller single-target Journal

**Design review, 2026-12-15, baseline `5d286a2`.** Keep SQLite on the Mac for data that has not reached Linux. Remove the model of many independent destination histories, not the ability to identify the receiver or replay exactly. A local-only import into an Archive needs no Journal. No shipped format or queue was changed by this review.

## Decision

Use one active `(account, archive UID, incarnation)` per producer root. A destination change is a deliberate recovery operation, not routine routing. Keep one durable delivery state per observation, scan or media position. Use partial indexes to find outstanding work instead of maintaining a second copy of each queue. Three independent receipt subjects remain mandatory. Do not move search or Catalog state to the Mac queue.

The current [schema](../src/journal/schema.rs#L17) plus [staging intent](../src/journal/staging.rs#L19) has **23 application tables, 30 triggers and 21 explicit indexes**. The smaller SQL experiment used **9 tables, 10 triggers and 16 explicit indexes** before adding a blocked-successor optimization. These counts exclude SQLite internals. Nine is a design target, not a condition of success. Retain an extra small queue if a simpler implementation cannot meet the correctness or workload tests below.

| Proposed table | Responsibility and consolidation |
|---|---|
| `journal_metadata` | Account, producer, format, next sequence, policy, budgets and one active destination pair. No destination directory, predecessor graph or batch leases. |
| `source_generations` | Namespace, source format, replacement reason and predecessor. A restored receiver is not a new source generation. |
| `record_heads` | Latest UID, sequence and digest per source key, even after acknowledgment. Detect unchanged scans, A → B → A and replacement without scanning historical payloads. |
| `payloads` | Deduplicated, retained payload bytes; charge each distinct content once. Not a substitute for observation identity. |
| `observations` | Immutable observation identity and lineage plus mutable current-target receipt, refusal, eligibility and unavailable-replay state. Replaces `receipts`, `delivery_rejections`, `live_pending` and the fact part of `unrecoverable_gaps`. |
| `coverage_ranges` | One scan row including exclusions, optional committed cursor and independent delivery outcome. Replaces `capture_batches`, `extraction_cursors`, `live_coverage` and `coverage_outcomes`. |
| `object_obligations` | One row per `(observation UID, slot)` with expected vs. measured bytes, current-target receipt, eligibility, turn, failure and retry deadline. Replaces `object_receipts`, `object_delivery_state` and `live_uploads`. Same digest does not settle another slot. |
| `object_obligation_events` | Preserve the existing history of missing, staged and reclaimed evidence and [audit cross-check](../src/journal.rs#L2252). Do not append an event for every network retry. |
| `stage_intents` | Crash-safe boundary between SQLite and file installation, with reserved space. No long database write transaction while streaming. |

### Changes in behavior

- The [current binding logic](../src/journal.rs#L2616) can remember old receipts and retry state for several targets. In the smaller design, explicitly returning to a previous instance replays retained items instead of reviving those receipts. This costs bandwidth and time. It is acceptable for occasional recovery, not for alternating destinations. Do not offer it as multi-receiver sync.
- Capture and update source progress in one transaction. Use the most recent **complete scan with a non-null committed cursor**, by increasing range ID, not the newest scan, largest cursor value or wall clock. Keep range IDs and timestamps stable: [delivery identity](../src/journal/outbound/coverage.rs#L33) and [wire version](../src/delivery.rs#L191) depend on them. Do not send private cursor values or diagnostics. Do not prune the only row holding the last committed cursor.
- Keep the sender lock and initial receiver handshake, even on an empty queue. Validate exact sent IDs, receipt type and destination in the update transaction. Unknown IDs roll back the whole reply. A duplicate acknowledgment must not reset media backoff. A fact may precede staging or follow it: both orders must enable exactly the matching positions. Keep bounded transfer, independent failures and fair chunk rotation. Explicitly test equal-time ties before changing the current [ordering](../src/journal/outbound.rs#L198).
- Keep refusal reasons and originating instance visible. A permanently rejected observation still blocks its later revisions, including new arrivals, not unrelated keys. A new instance does not silently clear a conflict. Require explicit review/requeue. Scope range refusals separately. An interrupted send never advances state; an interrupted scan never publishes a complete cursor.
- For a verified instance change, stop sending, exclude concurrent staging and use a single atomic switch with space checked first. Bind the new instance, invalidate old acknowledgments and retry schedules, reoffer retained eligible facts and ranges, and hold media until its fact is confirmed again. Keep unavailable facts **and** released media positions explicit until verified present or supplied again. Lack of local bytes does not prove remote loss. Reject stale responses. Return counts and paged gap details rather than constructing [every reoffered UID](../src/journal.rs#L479) in memory. An identical active target must not trigger a reset.
- Keep the sender lock, filesystem admission, stage recovery, explicit provenance, content checks and subject validation even if the number of triggers changes. No automatic purge. Receipts do not recover cache space. A bounded queue still needs an owner-approved retention policy or an explicit stop at its budget. Never discard a payload needed to validate a late slot. Never treat an empty queue as a backup.

## What was actually tested

### Rust trial: 23 to 21 tables

A disposable macOS source copy combined [scan batches](../src/journal/schema.rs#L280), ranges and cursor storage in `coverage_ranges`. It stored `excluded_count` and the committed cursor on the same row, indexed `(generation, relation, range_id DESC)` for non-null cursors and removed the public local `batch_id`. All other tables, including leases and target history, were left intact. Net reduction: 93 Rust source lines. This is not wire or Archive migration. The experimental Journal 7 refused Journal 6; the version number is local to this experiment, **not** the layout of the earlier lease trial.

Removing one selected column initially broke four coverage-delivery tests (`Invalid column index: 14`). Reading the receipt UID by name fixed the trial. Strict all-target Clippy, formatting, 232 Rust tests (68 library, 17 binary, 147 integration) and the delivery probe passed. Only the version refusal case was adapted. An additional six-scan CLI sequence reopened the Journal each time: complete, partial, excluded, failed, complete without cursor, complete with new cursor. It preserved the original cursor until the final update and yielded one observation and six range declarations. Private diagnostics did not appear in the exported facts.

### SQL feasibility only: 23 to 9 tables

Python SQLite 3.54.0, local disposable databases, WAL with FULL synchronization. The baseline used the project's DDL, not the real Rust capture pipeline. The prototype used the table responsibilities above, a single target and partial indexes. Synthetic rows used placeholder identities and content, no media files or network. At each size there were five pending facts, one pending range and one ready upload. The fact query selected IDs, not full envelopes. VM instructions from a progress handler are **not** milliseconds or production throughput.

| Candidate selection | 10,000 observations | 100,000 observations |
|---|---:|---:|
| Current indexed fact queue | 175 | 133 |
| Naive history minus receipts, without a predecessor check | 180,042 | 1,800,016 |
| Partial index on outstanding observations, including predecessor check | 141 | 95 |
| Partial index on pending ranges | 19 | 15 |
| Partial index on eligible uploads | 24 | 16 |

The full fixture had 100,000 distinct 128-byte payloads, 10,000 staged position rows and 1,000 ranges. Main database page footprints after checkpoint were 113,864,704 vs. 97,177,600 bytes (about 15% smaller). The prototype did **not** maintain all present diagnostics, audit checks and scheduling keys; these numbers are directional. The point is to reduce duplicate state, not to promise a 61% disk saving from 61% fewer tables.

- **Blocked histories:** if 10,000 successors are behind one rejected key, excluding acknowledged rows alone still took 190,141 instructions to return five unrelated facts. An explicit blocked flag excluded from the ready index took 55. A separate reject/requeue test returned the same IDs as the correlated predicate. The final code must recompute eligibility on rejection, requeue, new versions and rebind, including multiple blockers. Count blocked work separately and audit it against source lineage.
- **Rebind cost:** resetting the active target in place increased observed WAL size from 13,233,472 bytes (existing DDL rebuilding queues) to 22,927,832 bytes (prototype rewriting state). Both ended with 100,000 pending facts, 1,000 ranges, 10,000 staged slots and zero eligible media. Size the maintenance window and free-space reserve against actual retained history. Do not replace this with an unguarded chunk-by-chunk switch.
- **State exercises:** SQL transactions covered repeated A → B → A, two payload charges, duplicate and out-of-order receipts, unknown UID rollback, shared slots before and after fact acknowledgment, deferred retry, independent range progress, rejected predecessors, rollback of a target change, stale instance refusal and replay after switching back. Missing local replay data was surfaced separately for facts and slots. The fixture did not exercise the real protocol, file installation, crash recovery or malformed inputs for the nine-table version.

## How to implement without another rewrite

1. Land the previously tested [API cuts](removal-audit.md#first-cut-no-schema-change) independently. Combine the scan-row simplification and [lease retirement](removal-audit.md#second-cut-remove-a-competing-delivery-model) in a fresh development schema. These independent trials imply 20 tables together, not a tested combined layout.
2. Behind the existing Rust methods, replace active-target state one subject at a time: ranges, then observations, then media. Keep only one source of truth at each step. Simulate real input/output sequences against the baseline, including partial replies, lost acknowledgments, multiple rejections, mixed range-only traffic, crash during staging, interrupted rebind, full disk and repair after restore. Keep the compact and reclaimed paths disabled for unattended use.
3. Before switching, test the combined schema with bundled SQLite on macOS and Linux, real cross-host delivery and an empty-root restore. Check exact output and eligibility, not just counts. Require indexed selection at large history sizes and bounded failure reporting. If the in-row media state complicates transitions or fairness, keep a dedicated active upload queue rather than forcing nine tables.
4. Use one deliberate format break for the chosen release. Keep older queues and matching binaries intact. An empty backlog alone does not make a fresh producer safe: losing record heads and restarting versions under the same source identity can conflict with archived facts. Resolve all unique input, plan explicit source continuity or a new producer/generation with duplicate-history review, and refuse cutover if those decisions are unresolved. No silent reset, migration shim or deletion is authorized.
