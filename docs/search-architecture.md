# Search architecture: one request contract, distinct result sets

**Status:** Cross-component contract for the [final architecture](archive-v2-architecture.md) and [release gates](archive-v2-plan.md). See [delivery evidence](v2-progress.md) for the implemented subset. The [article reading and retrieval contract](publication-archive.md#5-revision-selection-reading-and-search) applies only when that independently gated domain is enabled. Companion specs cover [message retrieval](tantivy-index-design.md), [name resolution](contact-search-design.md), [optional typo suggestions](fuzzy-search-design.md) and the [release plan](archive-v2-plan.md). This document governs how those components compose. It does not replace their analyzers or introduce a second full-text backend.

## 1. Ownership and scope

Use one in-process search application service called by CLI, Web and MCP. Keep it a thin planner over the catalog and independent read adapters. No separate search daemon, generic plug-in framework, global transaction across indexes, or persistent session per keystroke. The archive writer never waits for search. SQLite owns typed identity, timeline, coverage, attachment and settlement queries. Tantivy owns full-text matches from M1 and a separate name index from M2. No full-text SQL fallback. An optional conversation-vector index serves related discussions, not evidence of literal matches.

| Result set | Unit and contract | Failure behavior |
|---|---|---|
| Exact messages | One current logical root, exact lexical membership at one published cut. Default order: business time. Relevance is an explicit separate order. | Degraded coverage is labeled. No valid reader means unavailable, not zero. |
| Received articles | One selected article revision per article. An explicit history query counts revisions. A push or share remains a message occurrence, not another article hit. | Independent article reader, coverage and cursor. Profiles lacking full paragraph, section or image correlation must reject that mode. |
| Publishers | Distinct permitted publisher handles with name history and provenance. | Do not infer a current subscription or merge with people by display name. |
| People and conversations | Distinct permitted typed handles with matched name evidence. A room member and a global person have different scope. | An unresolved required handle blocks that query, never silently removes its filter. Known handles remain usable through the catalog. |
| Structured views | Conversation timeline, media inventory, direct identifiers and confirmed ledger entries have their own units. | Catalog-only navigation remains available without Tantivy. Do not equate a payment mention with a settlement. |
| Spelling alternatives | Optional extra roots or contact candidates; exact page, count and order remain unchanged. | Never required for exact response. Suppress on an unknown or incomplete zero. |
| Related discussions | Optional ranked windows with explicit members, matched evidence and their own cut. No exact total. | Disable if eligible text cannot be isolated or coverage is unavailable. Never change the exact page. |

A global box can dispatch independent names and exact messages requests concurrently. Never sum totals across result sets, rank a person against a message, or delay the exact page for a spelling or vector job. Optional sections carry their own status and snapshot. A typed sender selection, unlike free-text suggestions, is a prerequisite to executing a constrained query. The first release needs no universal search across finances, people, messages and objects.

## 2. Compile once, never infer a broader query

1. Parse syntax before normalization. Preserve the original input and distinguish text, quotes, structured predicates, exclusions and UI constraints. Invalid or unsupported syntax returns a specific error; filter-only browsing is explicit. Resolve relative dates once using a declared zone and a half-open instant interval. Missing timestamps do not satisfy a date range.
2. Resolve selected stable handles in the current account; require an explicit choice for ambiguous or approximate names. A room-scoped alias carries the room restriction. `from` means the outer sender, not the author of a quote or a forwarded child. Conflicting scopes produce an empty intersection or validation error, not last-value-wins. A name-only update must not rewrite messages. A merge/split that changes resolved membership invalidates affected plans and postings.
3. Construct an immutable plan: account, effective scope and policy generation, resolved handles, time window, root predicates, allowed passage kinds, positive and negative clauses, match unit, sort and requested count mode. Resolve ordinals only in the compatible catalog epoch. Bind cursors, caches and async results to this plan. The planner owns the meaning of predicates; adapters reject any predicate they cannot honor.
4. Intersect all hard constraints before collecting, ranking or counting. Recheck policy and handle validity before returning evidence or opening context. Restricted results may not contribute to facets, spelling examples, history labels or visible result counts. For a shared index with broader corpus statistics, do not promise scope-local BM25; use chronological results for restricted clients unless scoring is scope-isolated. Do not expose global term statistics.
5. Exact search is primary. Offer optional work after input composition settles. A newer request supersedes the previous one. Reject late sections with a different request ID, plan, permissions or required publication. Do not restart an exact query because the optional name or vector index refreshed.

## 3. Correlation: message, passage, object and time are different units

Within exact message search, a message is the unit for default counts, facets, top-K and pagination. A passage is a versioned piece of content inside it. A physical object may be shared across messages. A discussion spans explicit message members. Do not assume these units are interchangeable.

| User intent | Required semantics |
|---|---|
| `报销 发票` | Both clauses in the same root; they may be in different permitted passages. |
| `报销发票` | One continuous unit sequence inside one passage. Never concatenate separate passages. |
| OCR only, `报销 发票` | Both clauses in allowed OCR values of the same root, possibly different images. Label this as searching image text in a message. |
| Both terms in one image | Both clauses in one actual attachment. Not equivalent to the preceding row, nor to a contiguous phrase. |
| Has an image, body contains `报销发票` | Structural image presence plus a body match. OCR availability is irrelevant. |
| OCR only, exclude `作废` | Exclude roots with that match in eligible OCR passages. A body-only occurrence is irrelevant. An explicit root-wide exclusion is a distinct predicate. |

Compile default positive clauses as AND of per-clause ORs over eligible source fields. Negatives exclude roots in the declared field scope. Test this same scope when highlighting or expanding a spelling. If different clauses match different passages, return separate labeled anchors; never present stitched text as a quotation.

**Do not implement same-image, same-forwarded-author or same-voice-segment predicates by checking only the returned page.** M1–M6 support root predicates and contiguous passage phrases. A stricter structural predicate must either be rejected explicitly or use a proven path that binds all conditions to the same node before root reduction, counts, scoring and pagination. For small eligible sets a complete catalog verification of every candidate may suffice. For larger sets measure that cost against a secondary node index; do not build one speculatively. If media browsing returns objects instead of messages, use a separate endpoint with explicit object deduplication and authorized placements.

## 4. Publication, consistency and honest empty states

**Do not use one global sequence for independent components.** A request acquires an immutable message publication `(archive, catalog_epoch, lexical_generation, reader_cut, analyzer, scope, policy_generation)`. The reader is paired with its own committed metadata, not the newest metadata on disk. Map the catalog cut to declared source and enrichment coverage through projection progress; never subtract different streams' cursors. Names, decisions and optional vectors have separate watermarks. A selected handle must be valid in the bound catalog epoch; independent suggestions need not share the message cursor.

Expose four independent facts for the requested scope:

- `availability`: ready, unavailable, invalid or needs-selection. A failed request does not return a plausible empty page.
- `freshness`: caught up at the measured head, lagging or unknown. A valid older snapshot can be useful without being current. Provide the indexed cut and age where permitted.
- `coverage`: complete for declared inputs, partial or unknown, by requested source class. Reasons include pending OCR, missing originals, unsupported format, excluded oversize root or incomplete inventory. Only report information within the caller's scope. Irrelevant missing media must not block a body-only search.
- `count`: exact at cut, not requested or unavailable. An exact count of indexed roots does not imply complete historical coverage. Optional suggestions and related discussions never change it.

Only a valid, current, scope-complete exact search with **zero total matches** can trigger automatic spelling suggestions. A last page with no items, a limited preview without a total, or a zero among partially indexed images is not evidence of absence. When coverage is incomplete, say what was searched and what remains unknown, not “nothing exists.” Even complete coverage applies only to the declared source range.

For an initial local query, retrieve top-K and exact facets together by default. Allow an explicitly labeled preview without totals. If preview and counts arrive separately they must share the exact reader and plan, or replace the whole response. The visible roots on page one cannot establish consistency of the global count.

**Catalog hydration:** M1 may use current rows with strict search-version validation, not a long SQLite read transaction spanning pages. Bind each winner to `(root, search_version, passage_kind, stable_node, original_span)`. On mismatch, retry a first page once with a fresh publication; on a continuation, expire the cursor instead of silently changing readers. Keep one short in-process reader lease for active navigation, bounded by time and memory. If no validating catalog row exists, do not substitute newer text or drop a hit and keep old counts. Do not introduce full catalog time travel solely for paging. A change of visibility, deletion requiring immediate suppression or identity ambiguity invalidates unsafe readers and in-flight pages before serving them.

**Click-through:** recheck scope for the anchor and each neighboring message. If a cited revision changed, label it and offer an authorized revision or refreshed result; never claim the current text was the historical match. If a forwarded child, image or audio segment is no longer available, show its actual state. Context is a separate authorized read, not a license to see the entire conversation.

## 5. Optional ranking and cost boundaries

- Suggestions use the exact snapshot and subtract the **complete** original predicate, not just returned IDs. Ignore expired or ineligible queries. Run them only after their quality gates, never as a fallback for a broken index.
- Related discussions use a different unit; raw chunk ranks and message ranks cannot be fused directly. Start with a separate panel. For a future explicit hybrid view, first map candidates to a shared stable unit, deduplicate and apply membership and scope rules, then evaluate fusion on a labeled corpus. Never publish a fused exact count. If a chunk crosses a hard sender, date, policy or source boundary, reject it or recompute its eligible representation; hiding sentences after ranking does not remove their contribution.
- Keep a single interactive work budget with bounded concurrent requests and low-priority enrichment, indexing and maintenance. Prefer exact reads over optional work. Limit retained snapshots, field expansions, spelling verification and passage hydration explicitly. A timeout or missing dependency returns a typed state. Measure first exact page separately from optional completion, including while merges and OCR rewrites run. Do not add caching until measurements justify it; cache only immutable results keyed by the full plan and publication, with fresh authorization checks.

## 6. Cross-component gates

[Contract examples](search-contract-fixtures.json) use synthetic roots; their descending integer keys are a fixture-only order, not production business time. Each `exact_cases` row gives a name, plan and ordered roots. `all` means separate required clauses. Each string is a contiguous phrase. `field` restricts both positive and negative text. All sample images have an OCR value; production image presence must also work before recognition. `coverage_probes` specify eligibility at the zero-result gate only, not whether a spelling alternative exists.

A disposable Tantivy 0.22.1 Release probe and an independent original-text scan agreed on all ten exact plans (2026-12-14). Requiring both terms in OCR yielded six roots versus five when correlated to one image in the scan. Removing a non-page root changed the total from seven to six with identical first two hits. Seven simple empty-state decisions were also checked. These are contract counterexamples, not tests of the running application, end-to-end performance or live policy enforcement.

| Gate | Milestone | Test in the actual application |
|---|---|---|
| S01 | M0–M1 | Bind plan, sort and snapshot; compare exact sets, totals, pages and facets with an independent oracle. Delete a non-page root between reads. Test stale continuations. |
| S02 | M2 | Name ambiguity, alias history, room restrictions, split and stale handles. Prove no dropped filter and no message reindex for display-only renames. |
| S03 | M3–M4 | Simulate lag, unknown coverage, missing media, unsupported roots, restart and expiry. Verify honest zero states, count modes and suppression of automatic suggestions. |
| S04 | M4–M6 | Reproduce root vs. image correlation, pending OCR, exclusions, restricted passages, negative clauses, exact anchors and stale context. Reject unsupported correlation. |
| S05 | M6–M7 | Compare CLI/Web/MCP results at fixed cuts and scopes. Interleave optional work, filters, cancellation, paging, policy tightening and index publication. Measure end-to-end tails and resource bounds. |
| S06 | M8 | Verify discussion membership, boundary filters, deduplication and no exact drift under optional ranking. Require relevance evidence before hybrid promotion. |
