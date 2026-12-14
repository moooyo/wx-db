# Object vault: identity, custody and recovery

**Target contract · 2026-12-15.** Part of the [archive architecture](archive-v2-architecture.md). The [plan](archive-v2-plan.md#9-integrated-delivery-order) owns delivery and sign-off. This is a logical schema, not the [implemented format](current-format.md#recovery). It applies to messages, [articles](publication-archive.md), statements, owner imports and retained derivatives. The [operating contract](long-running-architecture.md) governs supervision, capacity and removal.

## 1. What the vault promises

A resource names a position in immutable evidence. A blob names bytes. A replica names one physical copy. A receipt records what was accepted at a particular destination, not what is healthy now. Deduplicate bytes within one account, confirm each position, verify each replica and protect exact snapshot members. A digest is not a read permission.

**Example.** Two article illustrations and one chat attachment use identical bytes. Preserve three positions with distinct evidence, one content identity and one first publication. Transfer one payload to a target needing it, not three. Acknowledging two positions leaves the third outstanding. If a later article version drops an illustration, remove that placement from current article search, not from historical coverage or the chat. If the shared copy fails, withhold it everywhere, preserve the three bindings and request one repair for that copy. Neither event changes the identity of the bytes.

## 2. Authority and keys

One Archive writer per account owns logical metadata and local vault transitions. Journal owns producer-side obligations; its integers have no meaning on the host. Catalog is a rebuildable view, never a prerequisite for audit, backup, repair or reclamation. A backup repository may cache a member index but must be readable without that index. No new required service or runtime database.

Use typed, bounded, non-null coordinates for identity, SQLite `STRICT` tables, checked foreign keys within each store, explicit cross-store reconciliation and integer keys on hot joins. Preserve full stable keys on the wire, in exported mappings, decisions and manifests. Never infer order from a row ID or reuse a local ID as a portable key. Each relation below states a constraint; a group may be embedded in an existing fact rather than duplicated as another permanent log.

| Archive relation | Identity and required constraint |
|---|---|
| `blob_identities` | Local `blob_id INTEGER PRIMARY KEY`; unique `blob_key = (algorithm, digest)` within the account. Initially SHA-256, exactly 32 binary bytes, over the unencoded bytes. A known key is not proof of possession. |
| `blob_publications` | Unique `blob_id`, nonnegative measured logical length, first publication revision and time. Allocate the revision **only** in the successful registration transaction. Preserve the source incarnation and revision when citing an event across restores. A failed publication consumes no revision. |
| `resource_declarations` | Stable `resource_uid`; unique `(observation, node_locator, slot, role, representation)` with non-null typed coordinates. Include source locator, schema and revision evidence. Expected key and length are separately optional assertions. Unknown length is not zero. |
| `resource_candidates` | A candidate belongs to exactly one declaration and cites its evidence observation, acquisition time, source version and content key. Unique `(resource, candidate)` for scoped references. Multiple observations may support the same bytes. Retain a contradictory observation as a conflict, never as satisfaction. |
| `binding_decisions` | Stable UID, evidence, subject, superseded decision and explicit choice or revocation. A composite reference `(resource, candidate)` prevents cross-slot selection. Validate digest, size, representation and provenance before accepting a binding as satisfied. Preserve irreplaceable decisions; automatic resolution belongs in Catalog. |
| `blob_encodings` | One reversible encoding of one published blob: codec/version, stored length, encoded identity, required decoding metadata and dependency keys. Raw reuses the logical digest. Codec and compression level alone do not identify encoded bytes. |
| `stores` | Stable store and volume UIDs, role, layout, failure domain, current access mode. Machine-local mount paths are configuration. Two directories on one device are not independent protection. |
| `replicas` | Immutable replica UID, encoding, store, generation, store-relative locator and publication intent. Enforce uniqueness of the physical locator and generation within its placement. A current pointer must reference the same store, blob and chosen generation. Moving, repairing or re-encoding publishes a **new** copy. |
| `replica_health` | Per replica: state and compare-and-set version, last cheap check, full verification time/method/policy, next scrub and failure code. Mutable operational state; retain significant damage and repair evidence separately. |
| `publication_intents`, `pins`, `repair_requests` | Durable work identity, owner incarnation, expected subject, generation, phase, reservation, retry or lease details. Never discard active custody state when replacing Catalog. |

**Portable identifiers.** Use `observation_uid`, `resource_uid` and `binding_uid` (or a reproducible evidence coordinate) for durable claims; `blob_key` for content; `encoding_uid`, `replica_uid` and `store_uid` for custody; `manifest_id` for a recovery point. Jobs and receipts must include the applicable archive and incarnation. Catalog and Journal resolve these keys into their own integer dictionaries. A storage migration may change the preferred replica, never the source observation, article revision, content key or first-publication revision.

**Unknown before acquisition.** A URL alone creates a declaration with no blob key. A trusted digest can create a dictionary row before any bytes arrive. A measured empty file is valid. Conflicting expected lengths remain claims attached to their own declarations; neither sets the authoritative length. Arrival of a declaration, byte publication or binding evidence must independently wake reconciliation. For out-of-order facts, preserve the unresolved reference before enforcing local foreign keys on resolved rows. Never invent placeholder bytes.

**Typed envelope.** Every input that can own bytes declares its resources in the versioned envelope, independent of business parsing. A reference includes a typed owner and locator, representation, role, source evidence and optional expected key/length. Record policy separately from source truth. Preserve an explicit closed list, known-empty list or incomplete inventory; unknown is not empty. Discoveries from later extraction append evidence against the frozen capture. Invalid envelope coordinates fail the batch; unknown business interpretations remain replayable with an issue. An unreadable resource contract blocks a strict closure claim. Both independent reader and writer must use this contract, not stream-specific JSON paths.

Catalog projects selected resources, current and historical coverage, and reverse edges from blobs to placements. One root-to-blob edge suffices for invalidation, **not** for counting repeated placements. Use `(revision, node, slot, role, representation)` for placement and a reverse index beginning with `blob_id`. Slot identity is not filename, MIME, URL, digest or parser array offset alone. Replaying a new extractor cannot silently move an annotation or decision.

## 3. Storage and publication

Start with a shared account-local CAS, two levels of lazily created digest-prefix directories (two hexadecimal digits each), and immutable generation-specific locators. A locator must distinguish different encodings and replacement generations of the same blob. Centralize layout resolution; neither a receiver, a reader nor a backup tool constructs a path from a chat or article field. Preserve standalone owner imports even when they have no current placement.

Use raw, seekable media and independent lossless Zstd frames for suitable HTML, XML and structured documents (initial target level 6; keep raw when compression is not worthwhile). Deliver original logical bytes and validate both stored representation and decoded identity. Separate sequential, verified and range reads. Seek against logical bytes only where supported; never return compressed offsets as media ranges. A thumbnail, transcoding, OCR or normalized document is a separate representation, not an encoding of the source. Key reusable derivations by exact input, preprocessing, task, processor/model, parameters and output version. A user correction is durable evidence.

No default packfiles, cross-document dictionaries, delta chains, perceptual deletion or content-defined chunk storage. A transport chunk is not a storage unit. Revisit inlining, packing, cold tiers or single-hop reference compression only after representative measurements, independent decoding and failure drills. Any decoder dependency must itself be pinned, verified and included transitively in recovery; no cycles or dependency on another account. Supply a documented raw or independently decodable portable export.

### Publication and restart protocol

1. Reserve space and persist an intent in the responsible store (Journal for staging, Archive for destination publication). Bind it to the exact volume, source, expected candidate and owned temporary location. An input awaiting bytes remains visible even if this step fails.
2. Stream into a unique temporary file on the destination volume outside the write transaction. Verify logical digest and measured length, validate encoding, flush file and directory entries. Never overwrite a damaged original. Reuse an existing copy only after verifying identity; quarantine conflicting evidence.
3. Publish without clobbering, sync affected directories and commit registration, placement, health, binding evidence where established and intent completion atomically in SQLite. Physical installation precedes acknowledgment. A cross-volume move is a verified copy and pointer switch, not a rename.
4. Reply only after durable commit. Lost replies replay by immutable operation and subject. On restart, reconcile intents with temporary bytes, final files, database rows and obligations in both directions. Resume a valid prefix; isolate oversized, wrong or unowned partials. A verified installed file plus a matching intent may finish registration. An unknown orphan must be accounted for and reviewed, not blindly adopted or deleted.

Repeat fault injection at intent, write, flush, physical publication, registration, reply and cleanup boundaries. Protect affected paths from competing publishers and reclamation throughout. Ordinary reads never depend on directory enumeration.

## 4. Work, proof and repair

A declaration is a fact. A requirement is the policy's demand on it. A job is one attempt to satisfy work; retries do not mint new resources. Journal keeps staged content separately from per-position obligations. Initial states include unknown content, waiting for source or fact, ready, leased, deferred, conflict, satisfied and policy excluded. Track actual missing bytes vs. a failed attempt. A successful matched acquisition closes the current gap once, retaining prior evidence. Re-evaluate on policy changes.

Use one active byte job per `(target archive and incarnation, blob key, operation kind)` with links to exact eligible requirements. Before a key is known, schedule by resource, not a shared null key. A receipt for the authorizing declaration is required for remote transfer. Keep binding failures local to a position and byte faults local to the affected copy or job. Feed ready and due work from active indexes such as `(target, lane, due_at, ticket)`, not retained history. Rotate after a byte budget; age waiting jobs and reserve service for repairs and bulk work. A shared job must not grant access across scopes.

| Evidence | Correlation required | Effect |
|---|---|---|
| Fact receipt | Target archive, incarnation, accepted observation UID and exact retry identity | Closes only that fact. |
| Object receipt | Same target, logical key, length, successful durable publication or verified reuse | Confirms bytes then, not health now. |
| Binding receipt | Target, declaration, selected content and supporting accepted evidence | Closes one position only. A single response may carry both object and binding proofs. |
| Integrity verification | Physical replica, generation, state version, method and time | Updates only that copy. |
| Backup membership | Verified manifest, independent domain, exact subject and required dependencies | Protects only covered members under current policy. |
| Restore evidence | Manifest, drill, host/domain, tested capabilities, discrepancies, time and expiry | Proves only what was tested. |

Use subject-specific APIs and database constraints, not a rank. Validate the response against the outstanding operation and local state before changing queues in one transaction. Reject a wrong subject, missing-only obligation, stale target or unproven class even through low-level calls. An ambiguous disconnect is not evidence. After a restore reconcile exact sets or intervals plus holes under the new incarnation. A confirmed object subsequently lost on the **same** instance needs a durable repair request, not canceled history or ordinary reoffer. Deduplicate transfer, not repair targets.

### Health and ownership

Keep volume access, replica integrity, selected availability and protection independent. Verify the mounted volume identity before writing. An offline volume stops its operations, not millions of per-file loss declarations. Stream full checks at publication, repair, backup verification and scheduled scrub. Normal opens may use cheap checks only for eligible replicas; show last verification separately. Withhold suspect, damaged and known missing copies across CLI, Web, Range, export and workers. A healthy alternative for the exact blob can serve after policy checks. Keep unaffected text and other resources available.

A check commits against `(replica_uid, generation, state_version)` read at start. A stale result cannot bless a newer generation. A stale success never clears damage; contradictory failure on the **same** still-selected generation forces a guarded suspect transition and fresh verification. Isolate evidence and open one repair per affected generation. Verify a replacement from a trusted producer or independent copy, publish under a new identity, switch the pointer under ownership and recheck all bindings. A preview cannot repair an original. A failed attempt is not proof of permanent loss.

Readers, migrations, backups and repairs acquire pins before releasing the selection fence. Pin exact replica generations and encoding dependencies, or an equivalent immutable segment plus exceptions. Never hold a SQLite transaction across a download or copy. A lost lease requires owner reconciliation, not an assumption that a slow reader has finished. Coordinate with the [reclamation protocol](long-running-architecture.md#4-resources-and-reclamation); zero references in current Catalog never authorize deletion.

## 5. Frozen cuts and recovery

Freeze the account, archive UID, incarnation, fact cut, first-publication revision, coverage revision, policy and interpretation versions from one consistent snapshot. Include decisions, retained outputs, binding evidence, unresolved declarations and the exact byte set. Pin eligible inputs while establishing the cut; later arrivals and switches belong to another point. Sequence numbers are local evidence, not set equality. A repair or re-encoding changes placement/health, not an article revision or first publication. Use separate observable changes for these dimensions without requiring a global counter for every successful check.

A logically full manifest root identifies the snapshot, its checked database, immutable membership segments, decoding dependencies, gaps and capability report. Use bounded, independently checked segments in publication order (trial size 8,192 entries), with explicit exceptions and an immutable snapshot of the open tail. Reuse sealed segments only by verified contents and lineage, never by sequence range alone. Backup repositories transfer and encrypt missing objects independently. Stream verification, revision continuity and set differences with bounded buffers or an on-disk index; do not expand every snapshot times every object in RAM or in the primary database.

Report **expected**, **present** and **verified** members separately, plus unresolved resources with no key. Strict protection requires exact closure of the requested scope, a readable snapshot and independent verified copies. A separately labeled salvage point may preserve healthy facts and bytes while recording every missing or corrupt member. It must never replace the last verified point, close a gap or authorize reclamation. Source discovery, content completeness, offline readability, stored-byte integrity and independent recovery remain separate claims. Check both current and historical views.

Restore without Catalog, old host, network or backup cache. Validate the root, segments, dependencies, logical bytes and facts before activation. Assign a new incarnation, rebind local stores and reverify local replicas; do not inherit live pins, health, paths or active target receipts. Rebuild projections and compare business results and gaps, not local row numbers. A lost repository cache must be rebuildable from the protected material alone.

## 6. Object invariants

These are acceptance obligations, not a list of passing tests. Pair them with the [existing system regressions](archive-v2-plan.md#4-regression-register) and [operational scenarios](archive-v2-plan.md#8-operational-acceptance).

| ID | Observable assertion |
|---|---|
| OI01 | Equal bytes in one account reuse one logical key across filenames, domains and retries. |
| OI02 | Re-encoding restores identical bytes and changes neither logical identity nor business version. |
| OI03 | A declared digest with no publication is not counted as obtained. |
| OI04 | Unknown size, asserted zero and a measured empty file remain distinct. |
| OI05 | Two positions sharing one blob survive replay as two positions. |
| OI06 | Repeating a declaration at one immutable coordinate creates no duplicate gap. |
| OI07 | A valid late acquisition closes that gap exactly once; an unrelated file does not. |
| OI08 | A selection from another slot is rejected; unresolved alternatives survive replay. |
| OI09 | Contradictory digest or length cannot satisfy a declaration. |
| OI10 | Shared transfer never acknowledges an unconfirmed binding. |
| OI11 | Wrong-class proofs and verification of missing-only obligations fail without queue mutation. |
| OI12 | An old instance cannot acknowledge a new instance's obligations. |
| OI13 | Duplicate, interrupted and repair writes never advance first publication twice. |
| OI14 | Replacement uses a new generation without clobbering the damaged copy. |
| OI15 | Reordered checks cannot overwrite a replacement or silently clear contradictory damage. |
| OI16 | A known damaged copy is withheld on every path, including reopened and ranged reads. |
| OI17 | An offline or mismounted store causes no false per-object losses or writes. |
| OI18 | Active readers, transfers, migrations, backups and repairs survive concurrent switching and cleanup. |
| OI19 | A zero live reference count cannot remove historical, standalone or otherwise protected content. |
| OI20 | Branches with equal cuts but different members fail equivalence; salvage never passes strict verification. |
