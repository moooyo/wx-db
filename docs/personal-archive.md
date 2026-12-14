# Personal archive delivery plan

**Companion to the [architecture review](../ARCHITECTURE.md) · 2026-12-15 · baseline `5d286a2`.** Use the architecture for design decisions and this plan for sequencing. The [previous release matrix](archive-v2-plan.md) is a regression reference, not a second backlog. The [format guide](current-format.md) describes the binary as shipped.

## First useful release

Demonstrate one approved input through Mac capture, Linux receipt, search, exact context, opening a late original, restart and empty-directory recovery. The owner must see what is missing and distinguish a queued item from a verified backup. No reliance on the original client, old search index or a model service during recovery.

Use the current delivery path and any independently verified recovery method until a replacement passes. Do not block the reader on the Journal rewrite, professional accounting decisions, network article acquisition, OCR, speech recognition or retirement of existing tools.

## Delivery order

The numbered steps identify work, not sequential release gates. Each change must leave the default build usable. The [review decisions](../ARCHITECTURE.md#9-decisions-still-open) apply only to the affected transitions.

| Step | Deliverable | Acceptance evidence |
|---|---|---|
| 1. Remove unused code | Start with the [no-schema cuts](removal-audit.md#first-cut-no-schema-change). Separate API deletion from removal of unused search fields. | Unchanged tests, exact search and delivery probes pass; no change to stored input, commands or wire data. |
| 2. Establish daily capture | One documented Mac capture and drain job, one Linux owner setup, short status and uninstalled launchd/systemd examples. Qualify an authorized source independently from fixtures. | Disconnect, restart and resume; retry a lost reply; refuse stale receivers even when idle. No manual receipt handling. Do not claim live source coverage from synthetic input. |
| 3. Prove recovery | Repeat the [Restic trials](backup-retirement.md) with representative data on independent storage. Measure reading cost, scratch space and downtime. | Restore without the source, verify raw facts independently, rebuild views, repair one original and reconcile the sender. Check failed jobs and both types of missing content. Resolve R1 and R2 before replacing the previous method. |
| 4. Simplify the producer and operations | Implement the [single-target Journal](journal-simplification.md#how-to-implement-without-another-rewrite) in isolated steps. Retire redundant entry points only after checking users and replacements. Provide a read-only cache preview. | Indexed pending work, independent receipts, fair retries, rejected predecessors, late staging, low space and interrupted rebind behave correctly. No unattended reclamation. Resolve R3 before any removal policy and R4 before retiring workflows. |
| 5. Finish the reader | Conversations, historical names, pinyin, Chinese mixed search, filtering, exact highlights, context, playback and offline rebuild. | Desktop and narrow views distinguish delayed, unavailable and missing data. Verify scoped privacy and replay equivalence after edits, rebuild failure and restart. |
| 6. Complete optional domains | Connect received push items to saved versions and illustrations. Add permitted URL acquisition only after offline reading works. Improve transaction lookup, period and merchant totals, refunds and optional recognition independently. | No network access on replay. No preview substituted for a full page, guessed identity, mixed-currency totals or silently changed manual decision. |
| 7. Run a private trial | After explicit approval, test on the chosen hosts with a second copy and written recovery instructions. | Confirm expected coverage, oldest backlog, available disk, actual backup age and a successful independent restore. Failed recovery blocks reliance on that copy, not reader development. |

**Parallel work:** steps 2, 3 and 5 can run independently after the first cut. Source and saved-page trials can proceed alongside them. A private chat trial needs the chat portions of those steps and recovery, not every optional feature. Step 4 must not force an early format switch.

## Transition rules

- Keep the older queue, staged bytes and matching binary intact. An empty backlog alone does not preserve source identity, record heads or version continuity. Resolve unique input and source continuity before switching. No silent reset, migration shim or unapproved deletion.
- Combine related Journal layout changes into one deliberate development format break after testing them together. The disposable experiments were not one integrated release. Keep Archive and transport versions independent unless their own contracts change.
- Preserve the optional online scrub and private writer/projection diagnostics. Replace continuous sending only after scheduled retries, wake from sleep and error reporting are proven. Move manual batch and inbox consumers before dropping commands. Keep the last working recovery tools for every retained backup format.
- Preserve JSON and CSV reporting. Do not remove the full accounting projection merely because the Beancount export can be isolated. Check for historical adjustments, supersession and per-transaction overflow behavior first. See [whole-feature trials](removal-audit.md#other-whole-feature-candidates).

## Verification

For code changes run formatting, strict Clippy, locked tests and the affected probes. Verify platform behavior on macOS and Linux. For transport changes include a real small SSH round trip, duplicate delivery, wrong target and low space. For storage changes require an empty restore with shared and missing originals. For retrieval changes check literal Chinese, pinyin, highlights, scope and stale cursors. Repeat scale tests for changed hot paths. Longer soak runs are diagnostic options, not prerequisites for personal use.

See the [current checkpoint](v2-progress.md) for historical results. Neither this plan nor an isolated experiment authorizes deployment, backup publication, pruning or deletion of private data.
