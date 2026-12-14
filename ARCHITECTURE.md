# wx-db · Personal archive architecture

**For review · 2026-12-15 · implementation baseline `5d286a2`**

Ten years from now, the owner should be able to find an old message, understand its context, open the original attachment and recover the collection without WeChat or the original computer. If wx-db itself is unavailable, the owner should still be able to inspect the facts and files.

**Recommendation:** keep one Rust application and one primary archive per account. Simplify how data gets there and how it is backed up. Keep original evidence separate from the interpretation used for reading. Accept downtime and manual recovery rather than maintain a second server, a custom backup product or a permanent replica on the Mac.

This is the target design, not a description of an installed service. It replaces the extended V2 architecture as the starting point for review. The [delivery plan](docs/personal-archive.md#delivery-order) defines sequencing; the [format guide](docs/current-format.md) describes the current binary. No retirement, migration, installation or deletion is authorized by this document.

## 1. Review first

The design assumes one trusted owner, one or a few accounts in separate private directories, low concurrency, millions of messages and potentially terabytes of files. Low concurrency lets us stop a service. It does not make a full history scan on every sync affordable.

| Decision | Recommended default | Cost we accept |
|---|---|---|
| D1 · Capture | One durable Mac queue and one pinned Linux destination per account | Switching receivers is an explicit recovery operation and may replay substantial history. |
| D2 · Storage | Separate Archive and Catalog SQLite files under one application | Some facts have a second, derived representation. The view may trail intake. |
| D3 · Reading | Incremental updates, Tantivy for full text, offline full rebuild | Full rebuilds may interrupt reading. Recovery requires rebuilding indexes. |
| D4 · Originals | One content-addressed store per account, with distinct references and optional periodic verification | Damage can go undetected between checks. Repair is deliberate. |
| D5 · Backup | Portable application snapshot, encrypted externally with Restic on independent storage | Maintenance windows and manual restores. The simpler path cannot skip a damaged published file. |
| D6 · Product | Prioritize conversations, media, received publications and personal statements | No second subscription service or requirement for professional accounting, models or continuous availability. |

**Review in this order:** [system boundary](#2-system-boundary) → [one message from capture to recovery](#3-one-message-from-capture-to-recovery) → [failure behavior](#7-operation-and-failure-behavior) → [decisions still open](#9-decisions-still-open). The rest explains why those choices work.

## 2. System boundary

```mermaid
flowchart TD
    J["Mac: Journal and staged files"] -->|SSH| W["Archive writer"]
    L["Approved local imports"] --> W
    W --> P["Archive SQLite and originals"]
    P -->|Replay| C["Catalog SQLite"]
    C --> T["Chat and name indexes"]
    T --> R["Local Web and CLI"]
    C -->|Context| R
    P -->|Originals| R
    P -->|Saved pages| A["Article index"]
    A --> R
    P -->|Consistent snapshot| B["Restic: encrypted backup"]
    B -->|Verified restore| N["Fresh archive root"]
```

The boxes are responsibilities, not services. Solid arrows show data flow. Receipts travel back over the same SSH session. The writer, projection and reader live in the same program. A restored root takes the role of the primary only after verification and explicit selection.

**Two hosts:** the Mac observes authorized inputs, stores pending work and sends it. Linux owns the Archive and files on local storage. A headless receiver does not need a Web listener, Catalog, search engine process or model service to acknowledge data. The optional browser listens only on loopback; remote reading should use a private tunnel, not a publicly exposed listener.

**One host:** import directly into a local Archive and use the same projection, search, backup and restore paths. No loopback SSH, Linux host or Journal is necessary unless a source needs offline buffering. Never share a running SQLite WAL database over a network filesystem.

### What survives a rebuild?

| State | What it owns | If lost |
|---|---|---|
| Mac Journal and staging | Source identity, record heads, scan progress, receipts and unique unsent content | Not reconstructible from Linux alone. Preserve separately while unique content or continuity state matters. |
| Archive SQLite | Immutable observations and owner decisions, source bindings, published object inventory, missing positions and local health | Restore from a verified application snapshot. Do not reconstruct it from search results. |
| Original files | The exact published bytes, including retained articles, statement files and selected derivative assets | Recover from an independent copy or a verified retained source. A digest alone is not the file. |
| Catalog SQLite | Current interpretation, relationships, aliases, timeline, issues and index changes | Rebuild from Archive. No unique edits or annotations belong here. |
| Tantivy and name lookup | Replaceable retrieval structures, not the record of what was said | Rebuild from their inputs. Chat and article results are independent. |
| Recovery materials | Snapshot IDs, format instructions, compatible readers and access material | Keep separately from the primary machine. An unreadable encrypted copy is not recovery. |

The recovery set for **accepted data** is the portable Archive database, its manifest and all published originals at that snapshot. It excludes Catalog and indexes. This does not cover an observation still unique to the Mac.

## 3. One message from capture to recovery

Suppose a message arrives with two image positions that eventually resolve to the same file. Linux is offline, and only the message text is available at first.

1. **Capture.** The Mac commits the message, its source coordinates and the scan result locally. It records the two positions without inventing bytes. An incomplete scan does not advance the last complete cursor.
2. **Deliver.** When Linux returns, the sender checks the account, archive UID and instance. Linux commits the observation and replies with its exact ID. If the reply is lost, the Mac retries the same ID. There is still one observation on Linux.
3. **Read.** The Catalog resolves the message and Tantivy indexes the text. The reader can find the message and see two unavailable images. A failed index update cannot undo the receipt.
4. **Complete the media.** The Mac stages the original against the declared positions. Linux verifies and publishes the bytes once, then confirms each position separately. If only the first position is confirmed, the second remains outstanding. No duplicate message is needed.
5. **Recover.** A snapshot taken before the file arrived reports the gap. A later snapshot can contain the same message sequence but a newer object revision. Restoring the earlier copy creates a new instance. The Mac must reconcile and reoffer what it still holds; it must not reuse the old instance's receipts.

This example distinguishes **captured**, **received**, **searchable**, **available** and **backed up**. None implies all the others. A complete backup of observed data also cannot establish that every source message was observed.

## 4. Capture and delivery contract

### Identity before deduplication

| Question | Identity or evidence |
|---|---|
| Is this the same source record? | Account, producer, source generation, stream and record key. A generation binds the source namespace and schema. |
| Is this a retry or a new observation? | Stable observation UID, record version and predecessor. A retry preserves the envelope; conflicting reuse is not an overwrite. |
| Which message should the owner see? | The Catalog resolves source anchors, relationships and explicit decisions to a logical message. Text and timestamp alone never merge two sends. |
| Which file belongs here? | Observation and typed position identify the reference. SHA-256 and length identify the bytes within an account. A file can have many references. |
| Who confirmed it? | The configured account, archive UID and current incarnation, plus the exact subject of the receipt. |

For an observed A → B → A edit, retain three observations and allow two payloads. An unchanged rescan mints no new message. A source replacement may require a new generation; restoring the receiving archive does **not** create a new source generation.

### The Mac is a durable queue, not a mirror

Use one local SQLite Journal, a staging area and an OS sender lock. Save changed observations before network I/O. For an inventory scan, commit source changes, the range declaration and eligible cursor together. Only a complete scan with a cursor advances progress. Partial, failed, excluded and cursorless scans do not erase the previous cursor. Keep private diagnostics local.

Target one current delivery state on each observation, range and media position. Use partial indexes to select ready work, including due retries. Do not walk acknowledged history on every send. Keep separate state for missing files, blocked revisions and interrupted staging. The [nine-table proposal](docs/journal-simplification.md) is a design experiment, not a table-count requirement. Keep a dedicated upload queue if that makes retry ordering or audit materially simpler.

### Three receipts, one transport

| Subject | Required before confirmation | Does not prove |
|---|---|---|
| Observation | Exact UID accepted by the primary writer after durable commit | That every attachment exists or the message is searchable |
| Scan range | The receiver accepted this exact declaration, including its stated coverage | That a partial range is complete or its messages were all received |
| Original position | Verified published bytes and the exact declared binding | That another position sharing the bytes is settled, or that an independent backup exists |

Run bounded rounds over SSH. A normal `producer push` drains eligible work; `--once` is a single round. Check receiver identity before declaring success, even when idle. Use original IDs on retry. A disconnect, timeout or low-space refusal leaves work unconfirmed. Isolate a proven permanent conflict and dependent revisions of the same key; allow unrelated work through. Persist media retry deadlines so a bad file cannot monopolize delivery.

An explicit receiver change invalidates old confirmations for the new instance. Exclude concurrent send and staging, check free space, and switch atomically. Reoffer retained observations and ranges; wait for the corresponding fact confirmation before sending media. Report positions that cannot be replayed locally as **unresolved**, not necessarily lost remotely. Never infer successful delivery from a maximum sequence number.

## 5. Archive, files and reading views

**One owner writes the Archive.** Append facts and corrections; never edit old input to match a new interpretation. SQLite WAL with full synchronization protects authoritative commits. The Catalog uses its own WAL and can be rebuilt. There is no distributed commit across the Journal, Archive, object files and search index.

**Publish bytes before acknowledging a position.** Record installation intent, stream to a private temporary file, verify length and digest, flush and install, then record publication. Recover interrupted work from its intent. Do not adopt unknown files. Check the store identity before treating absent bytes as loss. Quarantine a damaged original, withhold it from readers and require a current repair ticket plus verified replacement bytes. Preserve the suspect copy. A hash is not permission to read content.

**Keep Archive and Catalog physically separate.** In a [local comparison](docs/removal-audit.md#archive-and-catalog-boundary), merging the tables saved almost no active SQLite space. A projection write lock blocked intake and an invalid derived foreign key blocked backup. The ordinary SQLite snapshot also included all derived pages. A selective exporter or shadow tables could work, but would make backup or rebuild more complicated. Two files on one disk do not protect against disk loss.

**Project a consistent prefix.** Small edits update the affected message relationships, including both sides of a removed link. Large changes can mark rooms for replay. Full replay defines the correct result. Track the last consumed fact, unfinished rooms and the search change sequence separately. Do not publish an unfinished room as current. An old reading snapshot must not make a newly quarantined original available again.

**Keep normal updates incremental; let full rebuilds interrupt service.** Stop or drain readers, build a fresh Catalog and indexes, validate identity, generation, progress and document counts, then switch. On failure keep the previous view. If the view is unavailable, report that condition rather than returning a false zero-result search. A rebuild must not modify authoritative data or require the original client.

## 6. Product behavior

- **Conversations and search.** Use SQLite for timeline, context, filters and exact relationships. Tantivy is the only full-text engine. Search a logical message once, with separate evidence for body, quotation, OCR, transcript and file text. Preserve Chinese character and adjacent-pair matching, mixed scripts, original-text highlights and stable context. Use the same query rules in Web and CLI. A stale cursor requires a fresh search; a bounded check that cannot establish same-image evidence must report the limit.
- **People.** Search current and historical aliases, pinyin, initials and mixed readings within the allowed scope. Keep name candidates and spelling suggestions separate from literal message results. Never choose a person just because a spelling matches. Keep the in-memory name index until measured scale justifies a persistent one.
- **Media and recognition.** Open the original through a permitted message or article position. Show pending, missing, offline and damaged states distinctly. Stream ranges for playback. Preserve any accepted recognition result with its source and model information. OCR and speech workers are optional; reading and restore do not run models.
- **Received publications.** WeChat manages subscriptions. The Mac supplies observed pushes, item order, actual URLs and available assets. Linux may later acquire permitted pages from those URLs. No publisher polling, history enumeration, RSS dependency or duplicate subscription list. Keep the push, article identity, capture versions and illustration positions distinct. A URL is not a saved body; a preview cannot replace a complete capture. Support saved HTML and restricted MHTML. Read and search offline without fetching resources. Repeated pushes can point to one article without losing their individual occurrences.
- **Statements.** Keep the original CSV once, retain row provenance, identify transactions by scoped evidence and distinguish overlapping statements from duplicate charges. Use exact minor units, separate totals by currency, validate fees, discounts and cumulative refunds, and surface conflicts. Preserve owner categorization and corrections. Keep JSON and CSV useful without a professional accounting dependency. Never silently ignore a journal adjustment that superseded an earlier decision.

## 7. Operation and failure behavior

Use launchd on the Mac for one non-overlapping capture and send job. On Linux use systemd for process restart, a timer for backup and host logs for failures. Proposed cadence: every 1–5 minutes when awake and connected, one encrypted backup per day and a manual restore before reliance, after material changes and roughly annually. These are operating preferences, not guarantees. Recovery may take hours or a day.

`owner` receives private delivery; `owner --web-port` adds local browsing. `serve` is for interactive reading, including a single-room view. `receive-stream --live` relays to the owner; the exclusive offline receiver opens the archive directly. `sync` advances local views, not network delivery. These are roles of the same binary, not separate products.

| Failure | Expected behavior | Owner action |
|---|---|---|
| Mac asleep or Linux unavailable | No claim of continuous coverage. Already captured work stays queued. | Resume and inspect oldest unconfirmed work and source gaps. |
| Journal or archive near capacity | Warn, defer bulk work and refuse unsafe writes. No false receipt or cursor advance. | Free unrelated space or review the budget. Never purge to make a failed write succeed. |
| Wrong receiver or restored instance | Stop delivery, including on an empty run. | Verify identity and explicitly reconcile retained work. |
| Search damaged or behind | Continue accepting observations. Mark affected views delayed or unavailable. | Inspect progress, then rebuild offline if needed. |
| Store offline or original damaged | Distinguish unavailable storage from confirmed corruption. Do not overwrite suspect bytes. | Reconnect the correct store or recover a verified member using a fresh ticket. |
| Backup failed or incomplete | Preserve the previous good snapshot and expose its age. | Repair the cause; do not report a newer partial export as a complete backup. |

Expose a short status summary: last receipt, backlog and oldest wait, conflicts, view lag, media gaps, space and last successful backup. Keep detailed diagnostics on a private path. Preserve a way to inspect progress when the writer is blocked. Keep optional bounded online scrub: a separate offline `scrub` command cannot share the owner's exclusive lock. Regular reads do not rehash every file.

**Privacy:** assume one trusted local user, not multi-user authentication. Keep per-account storage on private local filesystems. Do not log message bodies, article URLs, identifiers or access material in operational summaries. Restrict room-scoped search, names, counts, status, events and media together. Hide global articles and maintenance details in that mode. A local view restriction does not authorize public exposure.

## 8. Backup and restore

wx-db defines **what belongs together**. Restic should store that set, encrypt it and reuse unchanged content. Keep a documented portable layout and an independent reader. Do not copy an active database or its WAL as separate ordinary files.

1. Pause all mutators. Use SQLite backup to create a portable database, omit local in-flight work, and produce a manifest for the same observation sequence, object revision, coverage revision and declared gaps. Include every published original, not just files visible in the current chat view.
2. For a small collection, seal a private bundle before resuming intake. At larger scale, avoid a second full media tree. Use a consistent read-only filesystem snapshot or keep exclusive access until Restic finishes reading exact membership. Measure the pause, input reads, scratch space and restore space before choosing this route.
3. Record the exact external snapshot ID, manifest ID, completeness and outcome independently of the primary machine. A daily timer does not limit loss to 24 hours. If the primary disk fails, content since the last recoverable copy can be lost unless it is still available elsewhere.
4. Restore by explicit snapshot ID into private scratch. Verify the external data, manifest and original files. Read the facts independently. Restore to an empty root with the same archive UID and a **new incarnation**, rebuild derived views and check representative messages, media, article gaps, decisions and per-currency totals. Only then select the new root and reconcile the sender.

**Two different gaps:** a declared file never received can be recorded in an explicitly incomplete bundle. A previously published file now quarantined blocks the tested portable path. Preserve the last good backup and repair first. A separate facts-only export may preserve recent messages, but cannot recover new media or replace a database snapshot. Keep the existing salvage capability until the trade-off in R1 is resolved.

**No automatic reclamation.** Acknowledged data still occupies Mac space. An observation may be needed to validate a late original. Any future cleanup starts with a read-only preview and must account for active work, the current receiver, all shared positions and independent recovery coverage. No receipt, age, forecast or drill by itself authorizes deletion. This is separate from retirement of known rebuildable caches.

## 9. Decisions still open

The architecture above can guide implementation without approving these irreversible or user-visible changes. Resolve each before its own transition, not before starting unrelated reader work.

| Review item | Recommendation | What would change the decision? |
|---|---|---|
| R1 · One bad published original blocks the next complete backup | Accept a repair-first pause and keep the last complete snapshot. Do not retire salvage yet. | If healthy new media must keep entering backups during a prolonged fault, retain a tested omission-aware path. |
| R2 · Backup destination and retention | Prove a restore and one-file repair from independently selected storage. Leave pruning off. | Size, cost, off-site needs and the actual recovery window determine destination and retention. |
| R3 · Mac storage limit | Warn and stop safely at the limit. Build a preview only. | An explicit policy for replay horizon, late files, shared references and recovery evidence is needed before any removal. |
| R4 · Existing user workflows | Prefer one scheduled sender, explicit imports, offline full rebuild and JSON/CSV. Check consumers before removing alternatives. | Active drop folders, manual exchange scripts, Beancount consumers or posted adjustments require a replacement or continued support. |

## 10. Current state and review evidence

| State at the baseline | Scope |
|---|---|
| Implemented | Explicit inputs, Journal 6, SSH delivery, Archive 6, Catalog 2, original-file store, Tantivy, local reader, offline pages, ledger, portable recovery and custom encrypted repositories. |
| Tested in isolation | Three scan tables combined in a Rust copy; nine-table Journal in SQL only; one-file vs. two-file layouts; compact derived JSON; Restic snapshots and single-file repair on local synthetic data; selected feature removals. These variants were not one integrated release. |
| Still to deliver or qualify | An authorized ongoing source, host job setup, a production single-target Journal, independent Linux backup and recovery, permitted URL acquisition and the everyday reader experience. |

**First acceptance story:** queue a message and a late attachment, disconnect, resend after losing a reply, find exactly one message in context, open the original, restart, and restore independently without the old client or indexes. Confirm the old sender cannot silently acknowledge against the restored instance. A synthetic pass is not evidence of live source coverage.

For deeper review: [implementation sequence](docs/personal-archive.md#delivery-order) · [Journal design and SQL trials](docs/journal-simplification.md) · [backup transition](docs/backup-retirement.md) · [removal audit and counterexamples](docs/removal-audit.md) · [implemented formats](docs/current-format.md) · [verification history](docs/v2-progress.md).
