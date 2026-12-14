# wx-db V2 — Archive architecture

**Status:** Normative design baseline · 2026-12-15 · implementation in progress, release qualification pending.

**Long-running operation:** The [long-running archive contract](long-running-architecture.md) is part of this design. It governs readiness, workload isolation, multi-dimensional recovery points, protection evidence, storage pressure, safe reclamation and upgrades. It takes precedence over any interpretation of a receipt rank or single high-water mark as permission to delete data.

**Scope:** Greenfield implementation, fresh archives only.

**Next:** [Integrated delivery order and release gates](archive-v2-plan.md#9-integrated-delivery-order). For what runs today use the [format guide](current-format.md) and [evidence report](v2-progress.md), not the target contracts below.

## One archive, three responsibilities

WeChat manages subscriptions. Capture preserves pushes actually observed. The vault preserves content independently of every feature that references it. The archive owner keeps intake, queries, repair and protection progressing independently. None requires a second article database or a new network service.

| Contract | Owns | Does not decide |
|---|---|---|
| [Object vault](object-vault-architecture.md) | Resource declarations, content identity, physical custody, typed proofs, repair and snapshot membership | Which editorial version a reader should see |
| [Received publications](publication-archive.md) | Push occurrences, article identity, permitted capture, version selection, offline reading and annotations | Whether a file receipt permits cleanup or a publisher's history is complete |
| [Long-running operation](long-running-architecture.md) | Owner readiness, bounded work, pressure, recovery objectives, supervision and reclamation | Article interpretation or the byte identity of an object |

**Trace one push.** A Mac records a head article and two further items. Linux commits the push and confirms only that observation. One article is a preview, another has an illustration already known from chat, and the third has an unresolved image URL. The owner records the preview without replacing a good body, confirms the shared illustration's new binding without duplicating bytes, and keeps the unknown image as an outstanding requirement. Article text can be searchable while the illustrated profile is incomplete. A backup made now retains those gaps. A later successful acquisition cannot retroactively change the earlier manifest. An empty restore must reproduce the same three positions, decisions and gaps, without contacting WeChat.

## Decision summary

Build a local-first personal archive that remains intelligible without the original client or this binary. One modular Rust program supports standalone macOS and a Mac collector delivering to a Linux archive host. The two modes share fact, receipt and recovery semantics, not necessarily identical physical writes.

| Decision | Commitment | Deliberately excluded |
|---|---|---|
| Authority | Archive SQLite stores observations, owner decisions and retained outcomes; the object vault holds referenced bytes. | Recording every internal operation as an eternal event; a custom database format. |
| Interpretation | One coordinated Catalog builder maintains replaceable SQLite views. Full replay defines correctness; incremental updates optimize it. | A database or independently scheduled consumer for every domain. |
| Search | Tantivy is the only full-text engine, benchmarked in M0 and searchable in M1. Separate message, scoped name and enabled article indexes; SQLite for typed navigation. | FTS5 fallback, search in the receipt path, automatic identity selection, required vector services. |
| Applications | Web and CLI use one query service. Received publications, ledger, optional read-only MCP, model workers and related discussions have separate eligibility gates. | A dependency from Archive to any client, model, accounting rule or ranking engine. |
| Operation | The base release requires proven capture, replay, exact reads, original media, coverage reporting, portable export and an independent restore drill. | Promoting a benchmark, prototype test or feature checklist into a durability guarantee. |

**End-to-end example:** Capture observes a message referencing a voice recording. Archive commits the observation and attachment declaration, then issues a fact receipt. Catalog can display the message as missing its recording. After the vault publishes verified bytes and Archive records the binding, the object can receive a distinct receipt. A later transcript is linked by its input object and selected version; Catalog invalidates every affected message. Tantivy replaces each root and publishes the new visible cut. Without a model the original remains readable; without a search reader the timeline still works. A restore must reproduce the placements, retained transcript and any outstanding obligations, not just the total message count.

**Document authority:** this document defines storage, scope and invariants. The [plan](archive-v2-plan.md) is the only milestone numbering and release checklist. The [search contract](search-architecture.md) governs composition; its [Tantivy](tantivy-index-design.md), [contact](contact-search-design.md) and [suggestion](fuzzy-search-design.md) specifications govern individual paths. Prototype notes and timings are historical evidence only.

**V2 is a design name, not an upgrade path.** There is one implementation and one current format. The previous prototype imposes no schema, ID, crate, API, CLI, configuration, storage-layout or deployment constraints. No migration, legacy readers, compatibility shims, dual writes or parallel runtimes. Historical experiments supply test cases, not expected behavior. Reuse an isolated component only if it meets the new contract.

Initialize only an empty destination. Normal startup opens only a complete, recognized archive of the current format. Refuse an unknown, partial or mismatched root without modifying it. Fresh initialization, importing supported original sources, rebuilding disposable projections and restoring a current-format backup are distinct operations. None converts a previous wx-db archive.

## 1. Product contract

A personal archive should outlive its source applications, machines, parsers, models and UI. It must preserve what was observed and what the owner decided, and distinguish both from what the software inferred. Priorities, in order: preserve accepted facts, prove recovery, represent uncertainty correctly, make exact retrieval dependable, reconcile money, then improve convenience and relevance.

### Guarantees and limits

| Promise | Scope and evidence |
|---|---|
| Durable receipt | An acknowledged observation or object survives a process restart and the declared storage failure model. A receipt names the destination archive and exactly what it covers. A primary receipt is not an independent backup. |
| Replayability | A fixed archive cut, recorded decisions and pinned interpretation versions reproduce equivalent business results from empty projections. A different parser is a new interpretation, not a rewrite of history. |
| Convergence | Delivery order and retries of independent observations do not decide relationships. Causal order, explicit decisions and real source versions still matter. Unknown order can yield a conflict. |
| Explainability | A displayed message, attachment, payment, user correction or search hit can be followed to its supporting observations and interpretation versions. |
| Honest coverage | Coverage is scoped to a supported source, generation, interval, content class and policy. Partial input, unreadable ranges and missing objects are visible. Never equate a caught-up cursor with completeness. |
| Portability | A documented export can be read without running wx-db. The disaster recovery bundle additionally preserves all inputs needed to rebuild. |

No absolute guarantee is possible for unobserved content, unbounded offline time on bounded storage, unverified independent replicas, or changes occurring entirely between observations. A source disappearing is not an owner instruction to erase archived data. This design does not authorize live account access, a distributed database, multi-writer ledger editing, a graph server, or a mandatory model service.

## 2. Deployment and ownership

Keep a modular Rust monolith, one binary and one authoritative archive writer per account. Use account-local SQLite on a local filesystem with documented locking and flush semantics. A NAS may host the process on its own local volume or receive backup objects; clients do not share a live WAL database over a network filesystem.

| Role | Owns | Must not depend on |
|---|---|---|
| Source adapter | Supported, owner-authorized read-only inputs, source inventory, coverage declarations | Projection IDs, search, network availability |
| Capture | Durable observation identities, last observed state, extraction cursors, pending deliveries and local object staging | Remote projections or model availability |
| Archive writer | Validated immutable facts, object manifests, decision log, durable receipts | Catalog, search, OCR, ASR or Web availability |
| Acquisition worker | Permitted article fetch or owner-supplied input, bounded temporary output, versioned extraction | Direct writes to Archive, Catalog or the final vault namespace |
| Catalog builder | Typed interpretations, identity and relation resolution, current views and change feed | Live sources, network calls or unrecorded wall-clock choices |
| Workers | Reconstructible jobs, object verification, derived artifacts and retries | Keeping a database transaction open during external work |
| Query service | Consistent account-scoped reads, explainability, exact search and optional ranking | Direct modification of projections by clients |
| Recovery | Archive cuts, replica inventory, restore verification, portable exports | Availability of the original machine or disposable indexes |

These are responsibility boundaries, not services. Four execution owners are sufficient: Capture (including source adapters and delivery), Archive Writer, Catalog Builder and bounded background workers. The query service reads published snapshots; recovery is a coordinated maintenance operation. Start with a Rust library and thin binary, Tokio for I/O coordination, SQLite for local transactions, and an in-process Tantivy adapter. Keep platform and client dependencies outside the domain. Add crates only for demonstrated boundaries.

**Standalone macOS:** persist source heads, coverage, progress and new facts in the same local Archive transaction. A local receipt does not require a second queue copy or network hop. Outstanding object obligations still survive restart.

**Mac collector → Linux archive host:** persist observations and delivery obligations in a separate producer journal. Send to the same Archive append contract over a private, authenticated, encrypted channel. Compaction requires explicit policy and current independent protection evidence for each item, not receipt rank alone. Retain source heads, continuity evidence and pending object obligations. Both modes use the same input model and must converge on the same facts and decisions.

Use one local writer owner for each store, short write transactions, bounded command queues and read-only query connections. Run blocking SQLite and file work off async request executors. A request never holds a journal/database mutex across network I/O, model work or a whole source scan. CLI maintenance goes through the owning service or acquires exclusive offline ownership. Index generation changes belong to that same coordinator.

### Physical layout per account

| Store | Durability class | Rebuild source |
|---|---|---|
| Collector journal (two-stage only) and any staged bytes | Irreplaceable until delivered according to policy | None for unacknowledged items |
| Archive SQLite and referenced immutable payloads | Authoritative | Verified backup only |
| Object vault (content-addressed bytes) | Authoritative originals and retained artifacts | Verified replicas only; some derivatives can be regenerated |
| Catalog SQLite, including ledger and resolution state | Replaceable **after** replay and restore acceptance | Archive, decisions, retained artifacts and pinned rules |
| Derived scheduling hints in Catalog or memory | Disposable; custody intents, pins, obligations and active leases stay with their owner | Reconcile against durable state in Archive or Journal |
| Message, name, article and optional semantic index generations | Independently replaceable | Compatible Catalog generation and versioned build inputs |
| Backup bundles and manifests | Recovery points; independent only with verified separate custody | Restore drills, not a live query path |

Default to **two SQLite stores per archive host**, `archive.db` and `catalog.db`, plus the immutable object vault. Keep row payloads in SQLite initially; use standard, documented encodings and optional Zstd compression. Use SHA-256 content addresses for objects. External cold segments and a dedicated runtime database require evidence of a size or contention problem. Ledger is an independent application projection with its own table group in Catalog; disabling it must not stop capture or ordinary reads.

Example account layout (logical paths, not a compatibility promise):

```text
archive.db                         authoritative structured facts
objects/sha256/                    immutable originals and retained artifacts
catalog/<epoch>/catalog.db         rebuildable published views
indexes/messages/<generation>/     exact text
indexes/names/<generation>/        scoped aliases
indexes/articles/<generation>/     selected article revisions when enabled
indexes/discussions/<generation>/  optional related discussions
recovery/                          local manifests and drill reports, not a backup copy
```

The remote producer separately owns `journal.db` and staged bytes. Backups live in an independent failure domain. Keep each mutable store and its WAL together on supported local storage. Publish only validated generations, not directories under construction.

There is no cross-database two-phase commit. Atomicity lives inside a store; durable IDs, independent cursors and reconciliation connect stores. For non-reproducible writes use WAL with `synchronous=FULL` and platform-appropriate flush guarantees, verify settings at open and test on supported storage. `NORMAL` is an option for replaceable state only. Process-kill testing does not prove power-loss durability.

## 3. Facts, identities and time

### Fact store, not an application event log

Persist original observations, explicit decisions and retained outcomes. Do not permanently record every parser run, index commit, model attempt or UI action. A stable **anchor** points to a physical record, a particular observation, a file and locator, a content slot or an explicit owner decision. The identity vocabulary below defines semantics, not a demand for a separate UUID and table per concept. Use a reproducible composite locator where it suffices; persist an allocation only where it cannot be derived safely.

### Four interpretation levels and one independent decision log

| Level | Examples | Preservation rule |
|---|---|---|
| L0: observation | Original typed source fields and bytes, original CSV, original media, source schema and scope | Immutable within declared retention; never substitute decoded display text for raw input |
| L1: interpretation | Parsed message, normalized CSV row, OCR text, timed transcript, parse issue | Versioned; retain expensive or unreproducible outputs and their provenance |
| L2: resolved state | Message, membership, canonical transaction, attachment binding | Rebuild from cited facts and decisions |
| L3: retrieval | Snippets, facets, chunks, vectors, summaries | Disposable, versioned and scoped |
| Owner and archive decisions | Identity assignments, manual corrections, negative matches, retention choices | Durable commands with immutable IDs, stable targets and explicit supersession |

An observation is a claim about a source, not a claim that a payment settled or two people are identical. Record the source representation before lossy decoding or business parsing. For an authorized structured import, retain the original file once and cite a stable locator, row coordinates and schema. For a supported row source, preserve the scoped raw values, types, nulls, encoding and schema descriptor needed to reinterpret the record. Do not capture unrelated source data merely to gain replayability. Unknown record types are retained within policy and reported as unsupported.

### Identity contract

Use SQLite integer keys inside a projection, compact persistent UIDs at boundaries, and full content digests for byte identity. Never expose a rebuild-local integer as the only durable target. Scope every identifier and receipt to an account/archive, enforce the binding on open and ingest, and never deduplicate identities across accounts.

| Identity | Creation and uniqueness | What it is not |
|---|---|---|
| `archive_uid`, `account_uid` | Created once and backed up; distinguish logical ownership from a running instance | Directory name or display name |
| `source_uid`, `generation_uid` | Persistent source instance and continuity interval per source namespace | Device label, path or a row count |
| `record_uid` | Stable mapping of `(generation, physical relation, typed local key, incarnation)` | Resolved talker or message content |
| `observation_uid` | Minted once in the capture transaction for a state transition; unique producer sequence and prior observation retained | Payload digest or second-resolution timestamp |
| `payload_id`, `blob_key` | Digest of exact logical bytes; a vault key includes the algorithm. `blob_id` is a store-local integer only | Message, attachment position or event ID |
| `entity_uid` | Stable source anchor or durable identity assignment; one anchor can acquire external aliases | Current `server_id`, arrival order or Catalog row ID |
| `revision_uid`, `node_uid` | Stable reference to the supporting observation and a typed source locator; persist mappings where a locator cannot survive reinterpretation | Parser array offset alone |
| `action_uid` | Minted by the command origin once, retained across retries | Hash of command text plus current second |

For a provisional message, use a versioned, domain-separated deterministic UID derived from its stable physical anchor or record an immutable allocation. Never mint a random public UID inside replay. If more than one provisional identity becomes equivalent, keep every handle resolvable. A recorded owner decision wins; otherwise select a representative by a total ordering of stable anchors, not local IDs. A later merge may change the representative, never silently invalidate an existing handle. A split re-resolves references through their supporting observation, revision or node; references without a unique destination become conflicts. Do not manufacture a successful redirect to an arbitrary child.

### Time and order

Keep source business time, effective time or interval, producer observation time, and archive receipt time separate. Preserve raw timestamp, precision, offset and provenance when available. The archive sequence orders consumption only. Use producer lineage and trustworthy source versions to order revisions; device wall clocks are not a global version counter. A delayed older observation must not automatically overwrite newer supported state. Where order cannot be proved, retain alternatives and mark the conflict. Use deterministic tie-breakers for presentation only.

For names, membership, message status and financial lifecycle, support both “effective at T” and “known by archive cut S”. Boundaries inferred between observations are uncertain intervals, not invented exact dates. Collection `A → B → A` yields three observations, two reusable payloads; ten unchanged scans only advance coverage. An incomplete member list is not evidence that missing members left.

## 4. Logical schema and constraints

This is a table contract, not final DDL. Keep sparse source-specific fields in versioned payloads, but normalize identity, order, timestamps, money, state, ownership and high-frequency joins. Use typed Rust IDs, SQLite `STRICT` tables where practical, foreign keys within a store, explicit domain checks, and audited logical references across stores. Create the authoritative schema in one initialization transaction and stamp the current format. Validate the format before opening for writes. Do not infer the schema from missing tables or silently upgrade an archive. Recreate disposable stores from their inputs when their build version changes.

### Capture and Archive

| Relation or group | Key facts and constraints |
|---|---|
| `archive_metadata`, `sources`, `source_generations`, `source_schemas` | Stable account binding, producer identity, typed namespace, generation predecessor, continuity reason, field names/types and encoding version |
| `capture_batches`, `coverage_ranges` | Source cut, membership scope, complete/partial/failed/excluded state, range boundaries, adapter and policy versions, counts and diagnostics |
| `source_records`, `record_heads` | Physical identity unique within a generation and incarnation; mutable head is a rebuildable acceleration structure, not history |
| `observations`, `payloads` | Immutable UID, producer sequence, prior UID, batch, raw schema/codec, exact payload reference, all time coordinates and completeness; index by record/version and archive sequence |
| Delivery | Exact fact, object and binding receipts scoped to destination archive/incarnation; independent protection and verification evidence, never an ordered rank |
| [Vault custody](object-vault-architecture.md#2-authority-and-keys) | Typed declarations, candidates and decisions; separate known keys, first publications, encodings, stores, replica generations, health, intents and pins. Operational state is mutable, not an edit to evidence. |
| Publication and derivation evidence | Permitted raw pushes and captures, stable item and node coordinates, retained representations, exact inputs, processor, parameters, owner intent and annotations |
| `identity_decisions`, `user_actions`, `policy_decisions` | Stable subject, intent, evidence anchors, preconditions, ordered predecessor, actor, supersession or revocation; distinct flags for clearing vs. omitting a field |

Capture-only state stays at the collector; replay-relevant generation descriptors, coverage and source mappings travel with the facts. An evidence envelope has its own format version independent of the SQLite schema, source schema and parser. Persist a specification for canonical typed serialization, including null vs. absent, text encoding, byte order and unambiguous length boundaries. Never reuse a field's meaning under the same format version.

### Catalog projections

| Group | Tables and obligations |
|---|---|
| Interpretation | `parse_results`, `parse_issues`: input UID/locator, parser and rule version, status, diagnostics and typed result. An issue is anchored to evidence, not a transient queue number. |
| Identity | `entity_handles`, `identifier_claims`, `entity_memberships`, `entity_redirects`, `identity_conflicts`: scoped candidate sets, decision provenance, no redirect cycles, distinctness constraints checked before merge. |
| People | `principals`, `contacts`, `conversations`, `membership_intervals`, `name_intervals`: account, person, group and display name are not interchangeable. A real-world person grouping is optional and owner-curated. |
| Messages | `messages`, `message_observations`, `message_revisions`, `message_state_facts`: immutable support for each version and status; compact current text, flags, timeline key and selected revision in the hot row. |
| Content | `content_nodes`, `message_relation_claims`, `message_relation_resolutions`: typed revision-scoped tree, parent, sibling order, original locator, raw target and current resolution. Keep a flat fast path for plain text. |
| Media | `attachments`, `representations`, `object_bindings`, `derivations`, `selected_derivations` and projected availability (authoritative replica health stays in Archive): never treat media type as a slot or a file path as identity. |
| Publications | Publisher aliases, pushes and items, article handles, revision candidates, selected documents, nodes, scoped references, reading state and coverage |
| Ledger | `financial_observations`, `external_identifiers`, `payment_orders`, `financial_events`, `settlements`, `match_candidates`, `decisions`, `allocations`, `journal_entries`, `postings`, `accounts`: separate observation, inference, settlement and accounting. |
| Coordination | `projection_state`, `pending_dependencies`, `action_results`, `change_log`: independent consumer versions/cursors, durable unresolved outcomes and typed invalidations including deletion. |

Key indexes: physical record lookup by generation and typed locator; observation history by record and producer sequence; scoped identifiers by `(namespace, scope, value)`; reverse dependencies by target key; timeline by `(conversation, timeline_order, event_time, stable_tie_key)`; attachments by `(revision, node, slot)`; object links by blob; ledger matches by scoped ID or `(currency, kind, occurred_at)`; change consumption by generation and sequence. Measure index write cost before adding more. Use integer keys for hot joins and compact UIDs for durable crossings.

## 5. Ingest, confirmation and reconciliation

1. Inventory supported sources and apply capture policy **before** persisting payloads. A blocked scope is excluded from raw and derived stores, including contact snapshots and staged objects. Unknown ownership under a restrictive policy is held out of capture until resolved, not silently allowed.
2. Resolve generation continuity using source identity, schema and bounded historical comparisons; path, maximum key and count are hints only. If continuity is uncertain, start a provisional generation, rescan the affected scope and reconcile with historical anchors. Never delete historical facts because a source shrank.
3. Compare each observed record to its **previous state**, including status, sender, direction, time, order, metadata and content with null/absent distinctions. Separate raw changes from new interpretations. Keep record heads after a delivery queue drains. Run a fast incremental pass, rotating range reconciliation and scheduled full coverage audits. A failed range does not advance its completeness boundary.
4. In one capture transaction, persist changed observations, prior links, delivery items, record heads, covered ranges and cursor updates. Stage required local bytes durably before claiming them as staged. Reclaim unreferenced files only after reconciliation and a grace period.
5. Claim a bounded batch in a short transaction, release the journal, deliver and apply receipts in a second short transaction. Retry the same immutable IDs. Preserve producer order or explicit predecessors per stream; keep out-of-order gaps. An unavailable large object must not block unrelated messages.
6. The archive validates account, source, envelope, identity and payload. Same UID and same bytes is a retry; same UID and different bytes is a conflict, never silent success. For an atomic batch, reject invalid items explicitly without implying the rest were accepted. Split and surface persistent errors; never delete an unaccepted item. Return a receipt only after durable commit. A lost response is safe to retry.
7. Apply [subject-specific proofs](object-vault-architecture.md#4-work-proof-and-repair). A fact can declare a position without delivering bytes. One successful byte transfer does not acknowledge other bindings. A missing resource remains explicit. Releasing staged content requires independent evidence and the [reclamation gate](long-running-architecture.md#4-resources-and-reclamation).
8. Declare separate space budgets and a reserve for metadata. Under pressure pause optional derivatives and bulk media, warn about uncovered items, then stop advancing affected cursors before disk exhaustion. A source pointer is not an archived copy. No fixed disk cap promises indefinite offline capture.

A restored or replaced destination gets a fresh delivery incarnation. Compare the restored archive cut with retained producer receipts before resuming; re-offer available items, audit gaps and report unrecoverable intervals. A restore cannot recover changes newer than all independent copies. If zero acknowledged loss on primary-host failure is required, require an independent durable receipt **before** releasing the last producer copy; account for the resulting space/backpressure cost.

## 6. Projection and convergence rules

Define semantic replay as `resolve(facts at cut S, decisions at S, pinned rules)`. Join availability and protection separately at their own measured positions; a restored host must reassess its local copies. No replay performs a fresh network fetch. Incremental maintenance must agree with this result, not reproduce incidental processing order. Compare business identities, relationships, unresolved cases and values, not local integers or file bytes.

Use **one coordinated Catalog builder**, not one asynchronous stream per table. In a bounded transaction, interpret changed observations, recompute affected identity sets and reverse dependencies, refresh messages, sessions and supported domain views, persist pending work and decisions, emit invalidations and advance the Catalog checkpoint. A late target re-evaluates its dependent claims. A changed selection invalidates its affected roots. Domain errors become typed issues; a failed transaction advances nothing. Heavy optional tasks consume published inputs, not an open write transaction. A failed optional ledger build retains its own last valid cut and pending obligations without blocking the main view.

Maintain independent checkpoints only for independently published outputs (Catalog, name and message indexes, optional views and workers). Record the input epoch, cut and interpretation versions with each publication. Do not compare sequence numbers from different streams. A derived view is published only with its input cut and compatible versions.

On startup, periodically and on wake-up, advance from the durable cursor even when no new observations were inserted. Separate a malformed transport envelope from a valid but unsupported business payload. Reject the former before receipt; preserve the latter with a durable issue and replay path. An unexpected storage error rolls back output and cursor. No discarded errors or fictitious successes.

### Identity and relationship resolution

- Bind by a known physical anchor or a confirmed external identifier within its namespace and scope. A matching timestamp, `sort_seq`, sender or text is candidate evidence only. An unknown conversation label is not part of physical identity.
- Persist the relation claim whether or not the target exists. On a claim, target, alias, split, revocation or decision change, recompute affected candidate sets using reverse indexes. Zero credible candidates means pending, one sufficiently supported candidate means resolved, and incompatible or multiple candidates mean conflict or ambiguity. Resolution can become unresolved again.
- Represent quoting, recall, attachment binding and refund allocation with typed domain tables. Share the resolver pattern, not one generic triples table. A recall notice is evidence of a state change, not a command to destroy prior content. A quoted excerpt does not establish the existence of a complete original.
- Keep content and state independent. Select current values from ordered source versions and explicit decisions, not latest arrival. Recompute projections of links, forwarded nodes, sessions, summaries and search documents when a selected revision changes. Remove obsolete **derived** children and invalidate every affected entity, including prior merge members.
- Store user intent as commands: `recorded → pending | applied | conflict`, with explicit supersession/revocation. A merge requiring three anchors does not partially apply to two. A split records a durable negative assertion. Reject contradictory decisions for review rather than guessing by timestamp. Automatic interpretations never rewrite owner intent or source evidence.

**Completion has three dimensions:** consumption of accepted events, resolution of relationships and actions, and coverage of source ranges and objects. Report these separately with age, reason and a repair path. A watermark of 3/3 says nothing about unresolved references.

## 7. Domain contracts

### Media and derivations

An attachment is a **position** inside a versioned content node. Multiple slots may have the same type and role; each representation has a stable identity and may acquire multiple observed objects over time. One object may support many placements. Preserve original declarations even when the object is not yet available. Bindings must be reproducible from Archive, never only through an imperative write to Catalog.

Follow the [vault publication protocol](object-vault-architecture.md#publication-and-restart-protocol) for all original and retained bytes, including standalone imports. One content key can have multiple lossless encodings and physical copies. Availability, enrichment and backup are separate dimensions, not one linear status.

Derivation identity includes exact input, task, processor, model, parameters and output version. Retain alternative results, timed segments and manual corrections. Store an explicit selected output and provenance. Completion of either side of a binding must trigger the same downstream update. A missing model cannot block capture or exact text search.

### Received publications

Use the [received-push contract](publication-archive.md). A push is a message occurrence, not an article body. Preserve every declared position, resolve article and publisher identity independently, and bind retained page and media evidence to exact revisions. Never combine a preview with an older full body, or count an article once per share. The host can acquire allowed content after durable intake; failing a page or an image never blocks other deliveries. Archive scope is observed pushes, not all historical posts.

### Finance

Ledger consumes scoped facts and decisions. No archive rule depends on ledger availability. Persist irreplaceable adjustments or finalized journal artifacts via the Archive writer before acknowledging them; ordinary calculated balances remain disposable.

Preserve original statements once. A row locator identifies an observation within a file, not the economic transaction across overlapping statements. A parsed observation may yield multiple lifecycle events. Identifiers are typed and scoped by provider, issuer and account as appropriate. Distinct authoritative payment IDs are a negative match unless stronger explicit evidence explains the relationship. Never search arbitrary JSON substrings to establish identity.

Prefer confirmed settlement evidence for the actual amount; keep discounts, status, purchase intent and contextual messages separate. Fuzzy matches generate review candidates, not automatic postings. Contradictions are visible. A settlement is counted exactly once per accounting basis. Model partial refunds and split settlements as typed allocations with nonnegative magnitudes, explicit direction, compatible currencies and cumulative limits. A refund may be settled while its purchase allocation is pending. Do not rewrite historical evidence to fix a posting.

Represent money by checked integer minor units, currency and scale. Reject unsupported precision rather than silently truncate; retain the original value. Balance postings per currency, handle explicit exchange legs and roundings, and group reports by currency unless a versioned rate, date, source and rounding policy are supplied. Separate confirmed totals, unconfirmed observations and unresolved differences. Export with stable IDs and provenance, and preserve any finalized journal or manual adjustment that cannot be derived again.

### Search, UI and data access

The [cross-component search contract](search-architecture.md) governs query planning, scope, passage correlation, freshness, coverage and navigation. Exact messages, articles, publisher results, contact suggestions, spelling alternatives, typed catalog results and related discussions remain separate result sets. Do not rank unlike units together or add their totals. No optional work is on the exact response path.

One typed query plan resolves scope, date semantics, sender, conversation, content kinds and visibility before scoring. Intersect client filters with the owner's permitted scope. Apply equivalent constraints to lexical, vector, hydration, context, aggregate, media, export and assistant results. Restrictive policy changes take effect immediately even when an index is stale. Do not count or return out-of-scope results. Expose exact lexical counts separately from ranked top-K semantic estimates.

**Tantivy is the sole full-text engine from the first searchable text slice (M1).** Design and benchmark its document contract in M0. SQLite owns authoritative records, structured lookups, timeline navigation and batch hydration, not a parallel FTS5 index or fallback. Tantivy is required for full-text search, not for archive acceptance, replay or browsing a known conversation.

- Follow the [message-first Tantivy contract](tantivy-index-design.md). Index one live document per root message within a scope, starting with plain text in M1. Keep this granularity when adding forwarded nodes, OCR and transcripts: use source-specific multi-valued fields, and resolve precise passage anchors in the catalog. Replace by root key; validate the complete searchable version, not only the body revision. Top-K, pagination and exact conversation counts operate on messages, not fragments.
- Use the [mixed-clause profile](tantivy-index-design.md#3-query-semantics-and-text-analysis) for both indexing and original-text highlighting. Keep whole ASCII letter and digit runs distinct, Han characters individually searchable and meaningful separators intact. Use positional adjacent-unit pairs for contiguous phrases and a compact unit field for single-unit clauses. Verify boundaries and byte spans against independent fixtures. Keep compact, filterable fast fields for conversation, sender, event time, kind and visibility; use a stable tie-breaker, never ingestion ID as a proxy for time.
- Collect top hits and exact conversation counts over the same filtered snapshot, then batch-read only the winning records from the matching Catalog generation. Measure event-time and relevance order separately. Report or retry stale results rather than hydrating a different revision or mixing incompatible counts with current hits.
- Consume committed Catalog changes in bounded batches. Persist the Catalog epoch, consumed sequence and schema/tokenizer versions in the corresponding Tantivy commit metadata. Replay replacements and deletions idempotently, including after restart without new input. Expose reader-visible progress separately from committed progress. Index failure cannot delay a durable receipt; show lag or unavailability instead of reporting zero matches.
- Rebuild lexical and semantic indexes in separate generation directories. Catch up from a declared Catalog cut, validate and atomically publish the new generation pointer, retaining the previous reader until leases drain. One rebuild cannot delete the other index.

[Contact and pinyin lookup](contact-search-design.md) uses a separate Tantivy name index over scoped name assertions. Resolve a selected candidate to a stable typed handle before compiling message filters. Never expand pinyin into every message, merge people by pronunciation or automatically select the first ambiguous match. Name-only changes invalidate name entries, not message text. [Typo recovery](fuzzy-search-design.md) is a separately labeled, optional suggestion channel. It cannot replace a query, modify a hard filter, change exact totals or resolve a person automatically.

Optional semantic retrieval presents related discussions separately, with explicit ordered chunk members, not ID ranges. Never fuse chunk and message ranks directly. Require a shared evaluation unit and demonstrated benefit before offering a separate hybrid mode. Stream all pages; track per-conversation invalidation, version inputs and coverage. Compare local trained embeddings, exact vector scanning and optional ANN on the same relevance set before choosing. An incomplete vector index must surface explicit degradation without disabling lexical search. No external inference by default.

Use a shared read service for Web, CLI and MCP. Default to local/private access and least privilege, with distinct ingest, read, export and maintenance roles. Assistant access is optional, scoped, read-only and evidence-citing. Separate “never capture”, “archive but hide”, “exclude from assistance” and “erase”. Minimize sensitive diagnostics. Raw archive, staging, derivatives, indexes and backups all inherit retention and access policy.

Treat SSE as a wake-up mechanism. Consumers advance their **applied** cursor only after reading and applying the durable change feed or replacing their snapshot. Server high-water marks are not client acknowledgments. Epoch mismatch or expired retention requires a snapshot; short disconnects require catch-up too. Provide stable keyset pagination and a defined refresh strategy for sessions, context, search and ledger views.

## 8. Recovery, retention and portability

- Create an immutable Archive snapshot and derive the [full recovery point](object-vault-architecture.md#5-frozen-cuts-and-recovery) from it, not just fact cut `S`. Pin referenced replica generations and decoder dependencies across the copy. Include decisions, source schemas, archive metadata and retained derivatives. Record unresolved items at the cut, not as successful copies. Include undelivered capture state in an independent policy if required. A Catalog snapshot is an optional acceleration only when paired to its exact cut and version.
- Publish a strict manifest only after verifying its full declared closure. A salvage manifest must state exact exceptions and cannot replace a verified point. Encrypt independent backup copies with owner-controlled recovery material. Keep a local working copy, an independent copy and an off-site copy, including an offline or immutable generation. Never overwrite the last known restorable backup. Report the actual recovery point, duration and remaining exposure.
- Restore into an empty location without upstream data or network services. Verify the manifest and SQLite integrity, rebuild all projections, check business equivalence and representative object reads, rebuild exact retrieval and separately verify optional derived coverage. Switch the active archive only after validation and issue a new runtime epoch. Preserve the former archive for rollback under policy.
- Append-only is not a promise of eternal retention against an owner's wishes. An explicit owner-approved erasure requires a scoped plan for raw data, shared blobs, derivatives, indexes, replicas and backup expiry. A tombstone alone is not physical removal. Rebuild a sanitized generation when needed, retain minimal suppression decisions and reapply them before restored data becomes visible. Never remove a shared object still required by an allowed reference. State any immutable-backup retention delay.
- Deliver an open export with a versioned schema, typed JSONL, original files and object mappings, UTC/offset semantics, readable messages and accounting exports. Separate a policy-filtered human export from a full recovery bundle. Document the current format and exercise a standalone reader against exported fixtures. The format marker identifies inputs for validation, not a requirement to support older binaries or formats.

## 9. Operational criteria

Expose per-account source freshness and gaps, pending journal bytes and oldest item, durable destination receipts, projection input positions, unresolved dependencies and decisions, missing originals, verified copies, exact/semantic coverage, finance discrepancies by currency, and latest independent backup and restore drill. Cheap liveness/readiness checks must not run full integrity scans. Schedule deep checks separately. All diagnostics are scoped and content-free by default.

The implementation plan defines the staged gates and workloads. None of the latency, zero-loss, full-coverage or restore claims should be advertised before those gates have evidence.
