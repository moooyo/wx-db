# Long-running archive contract

**Normative design, 2026-12-15.** This extends the [archive invariants](archive-v2-architecture.md). The [release plan](archive-v2-plan.md) owns ordering and sign-off; [development evidence](v2-progress.md) distinguishes working behavior from targets. LR identifiers are work packages within M0–M7, not new milestones. L identifiers are operational acceptance scenarios. Nothing in this specification authorizes deleting data, changing an installed service or publishing a backup.

The [vault contract](object-vault-architecture.md) defines exact subjects, publication, health and proof transitions. The [received-push contract](publication-archive.md) defines article eligibility and offline completeness. Apply the [integrated delivery order](archive-v2-plan.md#9-integrated-delivery-order) to both. The operating rules here apply even if articles are disabled.

## 1. Ownership and readiness

Keep the single Rust binary, one local SQLite writer per store, separate Archive and replaceable Catalog, immutable vault and Tantivy. The producer journal is durable until a retention decision is proven safe. No shared network WAL, distributed commit, broker or mandatory model. Standalone and two-host operation use the same identity, receipt and recovery contracts.

The **archive owner**, not the browser, is the root of the runtime. Acquire the account lock, confirm the format and storage settings, reconcile interrupted publications, then admit durable input. Start projection, search, name lookup, maintenance and optional browser independently. The [foreground owner](current-format.md#independent-archive-owner) implements the independent intake path. [Process-local supervision](current-format.md#owner-supervision) covers observed component progress and stall warnings; OS lifecycle supervision, per-volume forecasting and release qualification remain targets.

| Failure | Required behavior |
|---|---|
| Archive unavailable, identity mismatch, unsafe flush or exhausted storage | Refuse unsafe work and receipts. Preserve queue, last good copies and source position. Report why. |
| Projection unavailable | Continue durable capture; mark dependent reads unavailable. Rebuild separately without deleting the active generation. |
| Search, contact or optional worker unavailable | Keep unrelated capabilities available. Retry independently without new input, with bounded backoff and an explicit operator state for persistent failure. |
| Object unavailable or damaged | Keep facts, relationships and unaffected objects readable. Defer only the affected obligation. Never claim verified bytes. |
| Article source unavailable or format changes | Retain push evidence and last good body. Defer only permitted retryable work; stop on access restrictions. No network calls in replay, reading or restore. |
| Wrong volume or store offline | Stop writes to that store, suppress per-file loss storms and revalidate before resuming. Other eligible stores can progress. |
| Independent backup overdue or failed | Continue primary writes within capacity, freeze dependent reclamation and expose the exact unprotected interval. |
| Browser or notification failure | No impact on fact acknowledgments. Clients reconcile durable state on reconnect; SSE is only a wake-up. |

A supervisor tracks readiness per component and distinguishes idle, progressing, stalled, degraded, retrying and operator intervention. Record last attempt, success, progress, oldest pending time, retry deadline, failure streak, cause code and watermark. An idle queue is not a stall. A live process is not proof of progress. Deduplicate warnings by component and scope; notify on escalation and resolution. Default logs contain no message text, contact labels, file contents, account details or credentials. Detailed diagnostics require an explicit local owner operation.

## 2. Capture, delivery and bounded work

A producer identity denotes one persistent journal lineage. A source namespace denotes one stable source instance, never a transient pathname. The generation token is unique within a producer and permanently bound to namespace and schema. A mismatch cannot update a head, range, cursor or receipt. An intentional schema transition requires a distinct generation; uncertain continuity creates a provisional branch for review. Never infer absence from a partial or excluded scan. A later complete declaration only closes the exact range it supersedes, not arbitrary overlaps. Preserve range history separately from currently unresolved counts.

Use immutable observation UIDs with producer sequence, physical version and predecessor. The destination must validate identity before accepting content. On restore, require a new incarnation and reconcile exact sets or contiguous intervals **plus explicit holes**. Re-offering retained observations is conservative but can be expensive. Do not infer acceptance from a maximum sequence, a send attempt or a disconnected stream.

Keep batch append atomic. A transport failure, short reply, timeout, disk error or loss of ownership is not an item rejection. Only an explicit, correlated permanent item conflict can park a retained observation. Its dependent successors remain blocked; unrelated records must progress. Operator retry preserves the original UID and cannot force acceptance. Destination identity conflicts stop the affected channel. Persist media deferrals per destination, incarnation and affected subject. A shared byte job may serve several obligations, each with independent binding confirmation. Isolate malformed partials as well as damaged originals. Distinguish local staging faults from diagnosed remote damage. Never replace an existing damaged original in the ordinary upload path.

Use bounded queues and per-producer fairness. Prioritize safe commits and disk protection, capture/receipts, interactive reads and index catch-up, independent backup and repairs, historical checks, then optional models. Reserve progress for maintenance even under continuous traffic. Respect separate CPU, I/O and memory budgets. Release write transactions before network, hashing, long scans and model work. Reuse authenticated channels for bounded rounds, rotate by idle time, duration and bytes, and interleave facts with large uploads. Keep SSH as an owner-configured transport; no new public network listener.

Admit push facts independently of article work. Schedule interactive recovery and new required content ahead of bulk backfill; reserve progress for scrubs, backups and large files. Rotate byte budgets and use indexed active work, not a scan of every prior upload. A page retry cannot overwrite a prior capture or cause a re-download of healthy media. Record useful state changes, not every idle poll. A queue is recoverable only if evidence, current policy and custody state can reconstruct its outstanding work.

## 3. Progress and protection are different dimensions

| Scope | Durable identity or progress | What it does not prove |
|---|---|---|
| Capture | Source, generation, relation, range, policy, cursor, outstanding gaps | Unobserved history or downstream receipt |
| Archive | Archive UID, running incarnation and committed fact sequence | Object availability, search visibility or backup |
| Vault | First-publication revision and exact content key/length | Binding acceptance, current replica health or protection |
| Placement and integrity | Selected replica generation, store identity, state version, last verification and evidence time | A new logical object, editorial revision or fresh business cut |
| Article | Push and item evidence, selected revision and representation, resource profile, policy and reader cut | All publisher output, future access or complete illustrations |
| Source declarations | Latest coverage fact sequence and per-range state | Fact or object delivery |
| Reads | Catalog epoch, resolved cut, message, article and name positions, policy and interpretation versions | Client application or independent durability |
| Backup | Unique manifest ID, creation time, source identity, snapshot cuts, database identity, exact object inventory and missing references | Independent storage or a successful restore |
| Recovery | Drill ID, manifest ID, recovery host/failure domain, tested capabilities, differences and time | Data outside that snapshot or untested business rules |

A late file may close a gap without a new fact. Take all backup coordinates from the frozen database snapshot, never from a live head sampled after copying. Two manifests at the same fact cut are distinct. Object revision tracks publication, not subsequent bit rot. An incomplete salvage copy must remain visibly incomplete, never displace a verified point, and never authorize cleanup. A new restore incarnation does not inherit the source's receipts.

Use the [typed proof matrix](object-vault-architecture.md#4-work-proof-and-repair), **never a numeric hierarchy**. Fact, object and binding receipts cover different subjects. Verification names a replica generation, backup coverage names an independently verified member and failure domain, and a drill attests only to the capabilities tested. Losing a copy does not delete the original receipt. Invalidate current protection eligibility when evidence expires or a copy becomes suspect, and schedule explicit repair even on the same instance. Track only meaningful watermarks; do not generate an archive event per healthy poll.

## 4. Resources and reclamation

Account for unique retained payload bytes and staged bytes transactionally on insert, deduplication, rollback, compaction and last-reference removal. Pending counts and bytes are separate from retained capacity. Periodically audit counters against independent scans. Separately measure registered encoded bytes, unregistered and quarantined bytes, uploads, temporary files, reservations, actual filesystem free bytes, allocated pages and freelist, WAL size, oldest reader, checkpoint lag, temporary work, committed transfers and 7/30-day growth. A logical delete need not free filesystem space. Never run an unconditional periodic full VACUUM.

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

The owner coordinates an online snapshot and pins its referenced object set. Release the foreground writer before long copy or encryption work. Each manifest is logically full; transfer only missing immutable content to independent storage. Use [frozen cuts and bounded membership segments](object-vault-architecture.md#5-frozen-cuts-and-recovery). Validate all required data before atomically publishing a strict manifest. Continue protecting unaffected facts when old bytes are lost; a separate salvage point reports missing and damaged members and cannot authorize cleanup. Separate primary storage, an independent encrypted copy, and an off-site or offline copy. Local snapshots and RAID do not create an independent failure domain. No remote destination is assumed or configured by this contract.

Integrity is not file existence. Track outstanding declarations per resource, access per store, health and verification deadlines per replica, repairs per affected generation and recoverability across copies. Check new originals and replicas fully, schedule bounded scrubs over a target 90-day window and prioritize suspicious changes. Ordinary seeks use cheap availability checks. Withhold known damaged originals, preserve damaged evidence, fetch a verified independent copy into a separate staging location, verify, publish under ownership, recheck references and record the repair. A falling free-space estimate must not bypass these steps.

Recovery reports separate bytes, readable facts, projections, exact retrieval, media/selected derivatives, received articles and annotations when enabled, ledger and policy/coverage. Restore into a fresh root; allow early text availability only with explicit remaining gaps. Rehearse on another machine without the original client or old projections. Initial objectives, not guarantees: no lost durable receipts under the declared process-crash model; local independent recovery point within one hour, off-site within 24 hours, ordinary intake restart within one minute, 1M-message searchable text restore within 30 minutes, monthly independent drills. Budget media restore separately from measured throughput. A successful process restart does not prove power-loss safety.

Before any operational upgrade record binary, Archive, Journal, bundle, transport, Catalog, analyzer, reading and interpretation versions. Refuse unsupported durable formats without mutation. Preserve pending journal data and the matching reader. Rebuild replaceable state separately and validate before cutover. An older binary must not write an incompatible format. This greenfield project ships no legacy migration path. Any future durable conversion requires an explicit design, independent backup and rollback rehearsal.
