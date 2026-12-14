# Long-running archive contract

**Normative design, 2026-12-14.** This extends the [archive invariants](archive-v2-architecture.md). The [release plan](archive-v2-plan.md) owns ordering and sign-off; [development evidence](v2-progress.md) distinguishes working behavior from targets. LR identifiers are work packages within M0–M7, not new milestones. L identifiers are operational acceptance scenarios. Nothing in this specification authorizes deleting data, changing an installed service or publishing a backup.

## 1. Ownership and readiness

Keep the single Rust binary, one local SQLite writer per store, separate Archive and replaceable Catalog, immutable vault and Tantivy. The producer journal is durable until a retention decision is proven safe. No shared network WAL, distributed commit, broker or mandatory model. Standalone and two-host operation use the same identity, receipt and recovery contracts.

The **archive owner**, not the browser, is the root of the runtime. Acquire the account lock, confirm the format and storage settings, reconcile interrupted publications, then admit durable input. Start projection, search, name lookup, maintenance and optional browser independently. This is a target architecture; the current local service is not yet a standalone daemon.

| Failure | Required behavior |
|---|---|
| Archive unavailable, identity mismatch, unsafe flush or exhausted storage | Refuse unsafe work and receipts. Preserve queue, last good copies and source position. Report why. |
| Projection unavailable | Continue durable capture; mark dependent reads unavailable. Rebuild separately without deleting the active generation. |
| Search, contact or optional worker unavailable | Keep unrelated capabilities available. Retry independently without new input, with bounded backoff and an explicit operator state for persistent failure. |
| Object unavailable or damaged | Keep facts, relationships and unaffected objects readable. Defer only the affected obligation. Never claim verified bytes. |
| Independent backup overdue or failed | Continue primary writes within capacity, freeze dependent reclamation and expose the exact unprotected interval. |
| Browser or notification failure | No impact on fact acknowledgments. Clients reconcile durable state on reconnect; SSE is only a wake-up. |

A supervisor tracks readiness per component and distinguishes idle, progressing, stalled, degraded, retrying and operator intervention. Record last attempt, success, progress, oldest pending time, retry deadline, failure streak, cause code and watermark. An idle queue is not a stall. A live process is not proof of progress. Deduplicate warnings by component and scope; notify on escalation and resolution. Default logs contain no message text, contact labels, file contents, account details or credentials. Detailed diagnostics require an explicit local owner operation.

## 2. Capture, delivery and bounded work

A producer identity denotes one persistent journal lineage. A source namespace denotes one stable source instance, never a transient pathname. The generation token is unique within a producer and permanently bound to namespace and schema. A mismatch cannot update a head, range, cursor or receipt. An intentional schema transition requires a distinct generation; uncertain continuity creates a provisional branch for review. Never infer absence from a partial or excluded scan. A later complete declaration only closes the exact range it supersedes, not arbitrary overlaps. Preserve range history separately from currently unresolved counts.

Use immutable observation UIDs with producer sequence, physical version and predecessor. The destination must validate identity before accepting content. On restore, require a new incarnation and reconcile exact sets or contiguous intervals **plus explicit holes**. Re-offering retained observations is conservative but can be expensive. Do not infer acceptance from a maximum sequence, a send attempt or a disconnected stream.

Keep batch append atomic. A transport failure, short reply, timeout, disk error or loss of ownership is not an item rejection. Only an explicit, correlated permanent item conflict can park a retained observation. Its dependent successors remain blocked; unrelated records must progress. Operator retry preserves the original UID and cannot force acceptance. Destination identity conflicts stop the affected channel. Persist media deferrals per destination, incarnation and obligation. Distinguish local staging faults from diagnosed remote damage. Never replace an existing damaged original in the ordinary upload path.

Use bounded queues and per-producer fairness. Prioritize safe commits and disk protection, capture/receipts, interactive reads and index catch-up, independent backup and repairs, historical checks, then optional models. Reserve progress for maintenance even under continuous traffic. Respect separate CPU, I/O and memory budgets. Release write transactions before network, hashing, long scans and model work. Reuse authenticated channels for bounded rounds, rotate by idle time, duration and bytes, and interleave facts with large uploads. Keep SSH as an owner-configured transport; no new public network listener.

## 3. Progress and protection are different dimensions

| Scope | Durable identity or progress | What it does not prove |
|---|---|---|
| Capture | Source, generation, relation, range, policy, cursor, outstanding gaps | Unobserved history or downstream receipt |
| Archive | Archive UID, running incarnation and committed fact sequence | Object availability, search visibility or backup |
| Vault | Object revision plus exact digest, length, binding and replica records | Other objects, current integrity forever or recovery elsewhere |
| Source declarations | Latest coverage fact sequence and per-range state | Fact or object delivery |
| Reads | Catalog epoch, resolved cut, lexical and name positions, policy and interpretation versions | Client application or independent durability |
| Backup | Unique manifest ID, creation time, source identity, snapshot cuts, database identity, exact object inventory and missing references | Independent storage or a successful restore |
| Recovery | Drill ID, manifest ID, recovery host/failure domain, tested capabilities, differences and time | Data outside that snapshot or untested business rules |

A late file may close a gap without a new fact. Take all backup coordinates from the frozen database snapshot, never from a live head sampled after copying. Two manifests at the same fact cut are distinct. Object revision tracks publication, not subsequent bit rot. An incomplete salvage copy must remain visibly incomplete, never displace a verified point, and never authorize cleanup. A new restore incarnation does not inherit the source's receipts.

`fact_received`, `object_verified`, `backup_covered` and `restore_verified` are **typed evidence**, not a single numerical authorization. Require exact membership, not just an equal or larger cut. A fact receipt does not cover media. A file receipt does not cover its message or manual decisions. A backup attestation must name an independent failure domain and the verified manifest. A drill attests only to the capabilities it checked. Revoke eligibility when a copy becomes suspect, expires or loses its last independent replica.

## 4. Resources and reclamation

Account for unique retained payload bytes and staged bytes transactionally on insert, deduplication, rollback, compaction and last-reference removal. Pending counts and bytes are separate from retained capacity. Periodically audit counters against independent scans. Track actual filesystem free bytes, allocated pages and freelist, WAL size, oldest reader, checkpoint lag, temporary work, committed transfers and 7/30-day growth. A logical delete need not free filesystem space. Never run an unconditional periodic full VACUUM.

Admission headroom is usable filesystem space less durable-write reserve, WAL reserve, committed uploads and reserved maintenance work. Combine absolute headroom with projected time to exhaustion. Move through **normal → elevated → pressure → critical → exhausted → recovering** with hysteresis. Warn first, pause optional recognition and speculative rebuilds, then limit large transfers while protecting metadata. At exhaustion, refuse work before advancing its cursor. Reconcile gaps and counters before resuming. Reserve space for safe completion or cancellation before staging a rebuild or backup.

| Class | Default rule |
|---|---|
| Authority, original objects and manual decisions | Never automatic deletion. Erasure is a separately authorized operation covering shared references, derivatives, replicas and backup expiry. |
| Unconfirmed or insufficiently protected producer content | Retain, including failed obligations and interrupted sends. Keep source heads, lineage, gaps, policy and coverage after eligible payload compaction. |
| Protected producer payload or staging | Only after explicit policy, verified independent coverage of every affected fact, binding and object, any required restore proof, grace period and fresh reference check. |
| Catalog, indexes and caches | Rebuildable does not mean free to remove while in use. Protect active, candidate, rollback, pinned and leased generations. |
| Temporary and orphan bytes | Reconcile in both directions, verify ownership, exclude in-progress publication, observe grace, quarantine unknowns. Never unlink from an old directory listing alone. |

Reclamation is a crash-recoverable protocol: enumerate a bounded candidate set, record why each is eligible, coordinate with staging and snapshot pins, revalidate references and proofs under the same ownership fence, quarantine, persist the transition, then remove and audit. Interrupted work must be replayable. A stale reference set followed by an unlocked directory sweep is forbidden. The library's low-level compact/reclaim primitives are not a production scheduler. **No automatic reclamation until LR09–LR12 and L09 are qualified and policy is approved.**

A generation moves through building, validating, ready, active, retired, reclaimable and removed. Failure preserves diagnostics, not an implicit new active pointer. Publish only a compatible Catalog and readers. Keep a verified rollback generation through the grace period. Acquire short SQLite read snapshots paired to the correct reader; swapping a pointer alone is insufficient. Do not pin WAL readers while a user reads a page, follows SSE or downloads a file. Expire invalid continuations explicitly.

## 5. Online backup, repair and upgrades

The owner coordinates an online snapshot and pins its referenced object set. Release the foreground writer before long copy or encryption work. Each manifest is logically full; transfer only missing immutable content to independent storage. Validate all referenced data before publishing the manifest atomically. Separate primary storage, an independent encrypted copy, and an off-site or offline copy. Local snapshots and RAID do not create an independent failure domain. No remote destination is assumed or configured by this contract.

Integrity is not file existence. Track declared, present, readable, last verified, due, damaged, repairing, missing and unrecoverable per replica. Check new originals and replicas fully, schedule bounded scrubs over a target 90-day window and prioritize suspicious changes. Ordinary seeks use cheap availability checks. Withhold known damaged originals, preserve damaged evidence, fetch a verified independent copy into a separate staging location, verify, publish under ownership, recheck references and record the repair. A falling free-space estimate must not bypass these steps.

Recovery reports separate bytes, readable facts, projections, exact retrieval, media/selected derivatives, ledger and policy/coverage. Restore into a fresh root; allow early text availability only with explicit remaining gaps. Rehearse on another machine without the original client or old projections. Initial objectives, not guarantees: no lost durable receipts under the declared process-crash model; local independent recovery point within one hour, off-site within 24 hours, ordinary intake restart within one minute, 1M-message searchable text restore within 30 minutes, monthly independent drills. Budget media restore separately from measured throughput. A successful process restart does not prove power-loss safety.

Before any operational upgrade record binary, Archive, Journal, bundle, transport, Catalog, analyzer, reading and interpretation versions. Refuse unsupported durable formats without mutation. Preserve pending journal data and the matching reader. Rebuild replaceable state separately and validate before cutover. An older binary must not write an incompatible format. This greenfield project ships no legacy migration path. Any future durable conversion requires an explicit design, independent backup and rollback rehearsal.
