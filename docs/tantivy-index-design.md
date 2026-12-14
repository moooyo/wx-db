# Tantivy lexical index: message-first search

**Status:** Design and exploratory measurements, not a production implementation.

**Scope:** [Archive architecture](archive-v2-architecture.md) and [delivery gates](archive-v2-plan.md), M0–M7. Tantivy is the only full-text engine. Archive and the SQLite Catalog must both work without it.

[Contacts, historical names and pinyin](contact-search-design.md) use their own scoped name documents and alignment rules. This document covers the message index only. Selecting a contact produces a structured filter, not a pinyin expansion of message content. [Typo suggestions](fuzzy-search-design.md) can request alternate exact phrases; they never relax pair terms or change exact counts.

## 1. Decide what a hit means before selecting a collector

The default search result, pagination unit and conversation facet unit are **one current root message**, not one occurrence, transcript sentence, forwarded item or attachment. A matching root has exactly one conversation and counts once. `total_messages` is the sum of the untruncated per-conversation counts after all hard filters. Return the number of matching fragments only when actually computed, clearly labeled per message; do not infer a global fragment count from the page.

Use **one live Tantivy document per eligible root per search scope**. Index the body, forwarded items, OCR and transcripts in separate source fields, with each independent passage added as a distinct field value. Never flatten independent passages into one contiguous string. A timestamped transcript can be one continuous passage with offsets into its segments; separate recordings are different values. Transcripts, OCR and forwarded items are not additional top-level documents. Replacing a root removes stale children without maintaining individual deletion lists.

The tempting alternative, retrieving top K fragments then deduplicating, is incorrect for both pagination and counts. In a probe, one message supplied 31 newest matching fragments and 29 others supplied one each. The first 30 fragments yielded **one** distinct message. No fixed overfetch factor guarantees a full page. A root document avoids an unbounded distinct-ID set on the common path. It trades this for rewriting the root when any searchable child changes; measure write amplification on large forwards and repeated enrichment updates.

**Privacy boundary:** all values used for a query must be visible under the selected scope. Resolve root restrictions before collection and allow only eligible source fields in the query. A filter on a root's list of kinds is not evidence that a particular kind matched. Where visibility differs inside a field, build a separately scoped representation or exclude that field for that scope; never index mixed-permission values in an accessible field and try to hide them by filtering highlights. Do not sum results from overlapping scope indexes. A policy tightening takes effect before the next response, including counts, caches and cursors; fail closed if a safe view cannot be established.

**Large roots:** keep the full original in the archive. Define and measure bounds on tokens, positions, bytes, value count and hydration work. Do not silently truncate, split into ordinary hits or omit content while reporting full coverage. Mark exceptional roots as unindexed with a reason until supported. If real workloads require fragment indexing, qualify a separate grouped retrieval design against the same exact counts, ordering and page-fill tests before changing this contract.

## 2. Document contract

Prefer compact projection-local numeric fields for hot paths. Resolve durable handles through a pinned catalog generation. Internal integers, document addresses and segment ordinals are never public cursors or durable identities. An index belongs to exactly one archive, catalog epoch and scope.

| Logical field | Tantivy layout | Purpose |
|---|---|---|
| `root_key` | single `u64`, INDEXED + FAST | Collision-free catalog key within the epoch. Delete/reinsert by this term. Never reuse a retired key in an epoch. |
| `search_version` | single `u64`, FAST | Monotonic catalog change stamp covering selected revision, child bindings, text selection, ordering and filter inputs. A body revision alone is insufficient. |
| `room_ord` | single `u64`, INDEXED + FAST | Compact conversation ordinal shared across all segments of the epoch. Keep an immutable reverse mapping for active snapshots. |
| `sender_ord`, `message_kind`, `audience` | single numeric INDEXED + FAST where needed | Hard exact filters; explicit unknown values. Sender means the outer sender. A quoted sender is not the outer sender. |
| `event_time`, `timeline_order` | single integer FAST; evaluate range index options on the workload | Numerical business-time filtering and order. Preserve original units and unknown-time policy in the catalog. |
| `tie_hi`, `tie_lo` | two `u64` FAST columns for the stable 128-bit handle | Deterministic ties across imports, segment merges and rebuilds. Read lazily on ties or winning candidates. |
| `body_pair`, `body_unit` | indexed text, no stored original | M1 positional adjacent units and compact single-unit terms. |
| `{forward,ocr,voice,file}_{pair,unit}` | same field family, added only when supported | Source-specific query and ranking. Do not index multiple competing derivatives as independent facts. |
| `has_kind` | optional multi-valued numeric INDEXED | Structural predicates such as “has an image”; distinct from searching within OCR text. |

Use fast fields for collection and indexed terms for selective equality and replacement. Do not make every field indexed, stored and fast by default. Do not store message XML, whole transcript copies, paths, actor strings or UI JSON in the document. The catalog keeps a versioned passage directory `(root_key, search_version, kind, ordinal, node_anchor, text_ref, segment_map_ref)`. For selected roots, batch-load just the necessary passage data, recover original spans and map them to stable node, attachment and playback references. An unavailable passage must never silently fall back to an unrelated body snippet.

## 3. Query semantics and text analysis

Parse once into a typed plan: authorized scope, structured filters, positive and negative clauses, source restrictions, sort, page size and snapshot. Bind user input as data, not raw Tantivy query syntax. Keep exact IDs, billing references and known-conversation timeline navigation as typed SQLite lookups. Make text matching explicit:

| Input | Required behavior |
|---|---|
| One Han character, ASCII word or digit run | Exact unit term, including a Han character inside a longer run. `101` excludes `1010` and `0101`. |
| Two contiguous units | One pair term, including `iPhone手` inside `iPhone手机`. `phone手` does not match that text. |
| Three or more contiguous units | Consecutive pair terms in a zero-slop phrase. Preserve repeats such as `哈哈哈`. |
| `iPhone15Pro手`, `A座101` | Match `iPhone １５ Pro 手机壳` and `Ａ 座 １０１室` without allowing `BA座101` or `A座1010`. |
| `微信4.2.1`, `AB-0012` | Connectors are meaningful units. Neither `微信4.2.10` nor `微信421` matches the first clause. `AB_0012` and `AB0012` do not match the second. |
| Multiple unquoted space-separated clauses | AND across eligible passages of the same root. Each contiguous phrase must fit in one passage. Show separate evidence when clauses match different passages. |
| Search limited to OCR | Compile text clauses against OCR fields only. A body hit on a message with an image is not an OCR hit. |
| Unsupported literal or empty text clause | Explicit validation result, never silently drop a character, weaken a constraint or convert to a browse-all query. |

#### Mixed clause profile `mixed-clause-v1`

1. Parse syntax before normalization. Outside quotes, query whitespace separates Boolean clauses; inside a quoted phrase, use the same passage rules as indexed text. A single-clause matcher is not the whole query parser. For instance, `优 惠券` can be two independent clauses, but it is not a contiguous match for `优惠券`. User-supplied full-width punctuation must never turn into a query operator during normalization.
2. Preserve each unit's half-open original UTF-8 byte span. Fold full-width ASCII U+FF01–FF5E to ASCII and lowercase ASCII letters. Do not apply global NFKC, strip accents, map look-alike scripts or fold Traditional Chinese into Simplified Chinese in the default exact profile. An optional variant-search profile needs a separate version, original spans and explicit equivalence tests. Keep original strings intact.
3. Emit one supported Han scalar, a maximal ASCII letter run, or a maximal ASCII digit run. Split on letter/digit transitions, never within a digit run; keep leading zeros. Do not split camel case. `iPhone15Pro` becomes `iphone / 15 / pro`. `15Pro` can match inside this model name; `iPhone1` cannot. Text search is a sequence of whole units, not identity equality. Use typed equality for an entire invoice, order ID or exact version; `4.2` can be a text subphrase of `4.2.1`.
4. Treat `.`, `-` and `_` as distinct searchable units **only** directly between two ASCII alphanumerics after folding. `4.2.1` is five units, not `421`. Reject a connector with missing or doubled neighbors in a single clause. Other punctuation, emoji, line breaks and independent values are hard boundaries. Never join tokens across such a gap. Unsupported input such as `C++` or `C#` must not become a search for `C`.
5. Inside a passage or quoted clause, bridge a run of horizontal spaces (ASCII space, tab, U+00A0, U+3000) only between **different** Han, letter or digit classes. The bridge consumes no position; `A 座 101` and `A座101` agree. A gap between two Han characters, two numbers or two words is hard: never synthesize `优惠券` from `优 惠券`, or `101` from `10 1`. A bridge never crosses a line, attachment or transcript passage.
6. Emit pairs only over adjacent units of the same run. Use consecutive positions, position length one and zero slop; leave at least one unused position at every hard boundary. The proposed encoding uses raw two-Han pairs on the hot path and a disjoint, length-delimited UTF-8 representation for all other pairs. Unit classes must be recoverable unambiguously. Check encoded term length, position range and clause budgets before indexing or querying. Over-limit input is an explicit unsupported case, not a silently shortened hit. Store all adjacent pairs with positions and frequencies and standalone units with `Basic` and no field norms. Prefer deterministic event-time ties for single-unit queries; keep bounded prefix suggestions separate from committed exact searches.
7. Compile each positive phrase entirely within one eligible source field, OR those alternatives, then AND distinct clauses at the root. Negation uses the identical matcher. Never conjoin pair terms as a substitute for positional adjacency. Do not add redundant unit clauses to a pair query or score the same evidence twice.

**Highlighting:** re-scan selected original passages with the same unit equality, positions and hard gaps. Map a matched window from the first unit's start to the last unit's end, including internal soft spaces and preserving original case, width and connectors. Do not search normalized substrings independently: `101` must not highlight the prefix of `1010` elsewhere in a winning root. Union strictly overlapping windows (`哈哈哈` in `哈哈哈哈`), keep merely touching occurrences distinct, and never merge across passages. Snap display truncation to grapheme boundaries. Record offsets in UTF-8; do not pass them directly to UTF-16 UI slicing. Return original text segments or explicitly convert coordinates.

**Conformance:** [mixed-script golden cases](tantivy-mixed-fixtures.json) use zero-based passage IDs. Each `clauses` row is `[input, exhaustive_matching_ids]`, each `spans` row is `[passage_id, input, [start_byte, end_byte], original_slice]`, and `reject_as_single_clause` applies only after syntax parsing. Test an independent sliding-window oracle against the expected IDs, not a second copy of the postings generator. Extend T01 before release to pin a Unicode property version, cover all supported Han extensions, avoid cutting variation/combining sequences, and test unsupported scripts, grapheme-safe excerpts, quotes, negative clauses and mixed-source roots. The exploratory scanner covers common Han, Extension A and B only; it is not production Unicode support.

A phrase hit is a claim about a single contiguous passage. A Boolean conjunction is a claim about a root. Do not substitute a Boolean AND of pair terms for a phrase. In Tantivy 0.22.1 the probe confirmed that separate values block a zero-slop phrase but **not** an AND query. Keep this as an executable contract on any dependency or tokenizer change.

## 4. Query execution, ordering and facets

1. Acquire one published reader snapshot and its catalog epoch, scope and policy stamp. Resolve eligible conversation ordinals and compose hard filters before ranking. Reject a stale or incompatible snapshot rather than returning an unchecked approximation.
2. For chronological requests, disable scoring throughout the collector. Order descending by `(known_time, event_time, timeline_order, stable_handle)`, with unknown times last. Never substitute local row ID, `DocAddress` or ingestion time. For relevance, score text clauses only, use neutral structural filters, and break score ties by the same chronological tuple. Evaluate field boosts and length normalization on long forwarded roots; do not automatically reward repeated low-value OCR text.
3. For each segment, visit all eligible matches once when exact facets are requested. Use a bounded top-K heap and independent local counts. Prefer an ordinal counter array when its checked cost fits a per-query budget; otherwise use sparse counters. A dense map uses compact `room_ord`, **not** a raw external identifier or a segment-local string ordinal. For example, 1,000 64-bit counters cost 8,000 bytes per working array before overhead; budget across active segments, merges and concurrent requests. Avoid materializing a dense array per retained segment under an unbounded cardinality. Merge sparse touched pairs or bounded arrays into checked 64-bit totals. Switch strategy by measured cardinality and memory, never by dropping low-frequency rooms.
4. Merge segment winners with exactly the same total comparator. This is exact because one root has one live document in the entire snapshot. No early termination based on a full heap where exact counts are needed. In a no-facets query, do not charge for a full histogram or present a top-K count as an exact total.
5. Read only final winners in a short catalog read transaction; restore rank order explicitly. Verify `search_version`, scope, current policy and root identity. Highlight normalized matches using original byte spans and return structured segments and anchors, not raw markup. On a mismatch retry the initial page once against a newer published reader or report a stale/unavailable response. Expire a continuation rather than switching readers. Never silently shorten the page or mix stale totals with newer hits. Follow the [cross-component contract](search-architecture.md) for passage correlation, unknown coverage and optional result sets.

**Cursor:** bind a bounded-lived reader lease, query/filter fingerprint, scope and policy generation, sort and last complete sort tuple. Apply the page boundary to top-K eligibility, not the global facet population. Expired readers, changed policy or replaced generations require an explicit restart. In relevance order, preserve the exact score representation within the same pinned snapshot. Do not assume scores are identical across rebuilds with different deleted-document histories. Compare exact hit sets, counts and chronological order across rebuilds; evaluate relevance separately and test tie stability within a snapshot.

## 5. Incremental publication and repair

- In the same SQLite transaction as the catalog change, append upserts or tombstones for every affected root, including retired merge members. Changes to selected OCR, transcript, scope and child removal all count. Coalesce by root within a bounded batch. Use a consistent catalog snapshot for both the declared cut and its replacement inputs; do not label newer state with an earlier cut. For a large backlog, read versioned changes or pin a controlled rebuild snapshot rather than holding a read transaction across indexing.
- One long-lived writer per generation. Apply delete-by-root **before** adding its replacement, omit the add for a tombstone. Bound work by elapsed time, root count and analyzed bytes; tune with measured commit latency, segment count and write amplification. A clean bulk build into an empty generation does not require per-root deletes.
- Put `(archive_uid, catalog_epoch, scope, policy_generation, change_seq, schema_version, analyzer_version)` in the same Tantivy commit via `prepare_commit` and `set_payload`. The index commit is the authority for the consumed sequence, not an independently updated SQLite row or sidecar. A crash before commit replays from the previous cut. A crash after commit reloads the committed cut, even if no new input arrives.
- Publish one immutable pair of `Searcher` and validated cut after successful reload. Serialize commit/reload/publication in the writer owner; do not label an old reader with the latest `load_metas()` value. Track catalog head, committed cut and reader-visible cut separately. Keep the previous valid reader on failure unless a policy change makes it unsafe. Counts describe the advertised indexed cut, not a promise that the current catalog is caught up.
- Missing retained changes, incompatible epoch or schema, or a damaged index triggers rebuild, never a fabricated empty result. Build a fresh sibling generation from a consistent cut, catch up retained changes, verify counts and representative queries, then atomically publish. Retire old readers only after leases drain. Do not replace semantic files during a lexical rebuild. A search outage cannot block archive acceptance.

## 6. Exploratory measurements and acceptance

Local isolated release probe, 2026-12-14, macOS arm64 `Mac17,12`, 48 GiB, Tantivy 0.22.1. Synthetic short Han-only text, seven randomly chosen short words plus controlled suffixes, 1,000 rooms, shuffled event times with ties, numeric fields, positional bigrams and positionless unigrams. Two indexing threads, 128 MB total writer budget, four segments at 1M. One document per root. A bounded top-30 heap plus exact per-room counts used `u64` map keys or 1,000 dense counters. The time comparator in this microbenchmark used `(time, synthetic key)`; it did not model full production tie fields. Each run rotated collector order, discarded three warmups per variant and retained 30 measurements per variant. Ordered chronological IDs and counts were checked against independent text scans; scoring runs checked counts, not relevance quality.

**1M documents: observed P95 ranges in milliseconds over four builds, including the first noisy run.** Each cell is the minimum and maximum run P95, not a pooled percentile or confidence interval.

| Query | Matching roots | Time + hash counts | Time + dense counts | Score + dense counts |
|---|---:|---:|---:|---:|
| 星巴克咖啡 | 1,000 | 0.212–0.491 | 0.184–0.335 | 0.199–0.422 |
| 星巴克 | 100,000 | 3.861–11.242 | 3.268–19.833 | 4.055–10.656 |
| 星巴 | 100,000 | 1.160–6.459 | 0.612–1.526 | 1.192–2.582 |
| 会 | 438,080 | 4.342–6.206 | 2.439–3.217 | 4.698–6.815 |

The dense path reduced median time in this low-cardinality fixture, **not** every tail latency. Three repeat builds gave 3.268–3.346 ms for the 100k-match phrase with chronological dense collection; the first gave 19.833 ms. Investigate variance rather than treating warm repeats as a guarantee. The 100k-document smoke run gave 0.341 ms P95 on the same phrase with 10k matches. Timing excludes parsing the user query, SQLite hydration, highlights, real visibility checks, concurrent updates, IPC and cold starts. Vocabulary size, content complexity and the production schema are not represented. This is not an end-to-end budget pass or a comparison against another engine.

An isolated multi-value probe also confirmed 60 matching fragments → 30 messages, fragment top-30 → 1 message, and packed root phrase search → 30 messages. A deliberately split pair matched AND but not the phrase. Replacing one root twice left 29 matching roots each time; after commit but before manual reload the reader still returned 60 fragment hits, and a pinned old reader remained unchanged after reload.

### Mixed-clause layout selection (separate exploratory experiment)

Tantivy 0.22.1, same host, release, one million short synthetic messages from ten repeating templates with varying digit strings, model names, room numbers and IDs. One writer thread, 460 MB budget, one segment per layout. Only one FAST ID and pretokenized text, not the complete root schema. All four alternatives matched the same 35 expected hit sets over 40 passages (1,400 decisions per layout). An independent regex scanner with sliding unit windows agreed on those IDs. The shared prototype also checked 11 rejected single clauses and nine expected original byte slices. These checks are not a complete Unicode implementation or an integration test of the application.

| Layout | Unit postings | Positional pairs | Index bytes |
|---|---|---|---:|
| A (preferred) | Basic | All eligible adjacent units | 37,152,805 |
| B | Positional | None | 24,049,384 |
| C | Positional | Han/Han only | 32,154,082 |
| D | Positional | Han and letter units only, no digits or connectors | 33,081,525 |

C and D route a whole clause to positional units when any required pair is absent. Never combine offsets from different fields in one phrase. Separate build-by-build timing was noisy (including a 92 ms P95 in one run); to reduce time-of-run bias, the second set of four finished indexes was reopened together, rotating query order for each iteration. **Warm count-only P95, milliseconds**, eight warmups and 100 measurements per query per layout:

| Clause | Hits | A | B | C | D |
|---|---:|---:|---:|---:|---:|
| 微信 | 200,000 | 0.270 | 6.416 | 0.235 | 0.223 |
| 微信支付 | 100,000 | 5.709 | 14.497 | 6.659 | 6.431 |
| 微信4.2.1 | 100,000 | 10.327 | 12.506 | 12.674 | 12.214 |
| iPhone手 | 100,000 | 0.129 | 6.181 | 6.237 | 0.122 |
| iPhone15Pro手 | 100,000 | 5.235 | 6.618 | 6.348 | 6.296 |
| A座101 | 100,055 | 2.642 | 4.525 | 4.518 | 4.553 |
| 哈哈哈 | 100,000 | 3.231 | 6.080 | 3.234 | 3.288 |

**Decision:** start with A. Against D, the extra 4.07 MB per million in this fixture buys faster numeric mixed phrases and one consistent query path. D is a measurement control, not a second production backend. A is not universally faster and the gap may change with high-cardinality identifiers. Before freezing the encoding, repeat with long-tail text, ID-heavy logs, Unicode, multiple segments, updates and concurrent readers. Measure query compilation, top-K, facets, hydration and highlighting in the full pipeline; count-only timings exclude all of these. The two experiments in this section are not directly comparable.

### Required repeatable tests (not fulfilled by the disposable probes)

| Gate | Required evidence |
|---|---|
| T01 / M0 | Independent Unicode and mixed-script matcher, repeated-pair and boundary cases, normalized byte spans, valid query rejection. |
| T02 / M0 | Reproducible 100k/1M release benchmark with rare/broad matches, skewed rooms, sparse IDs, same-time ties, representative vocabulary, 1/10/100 segments and deletions. Compare dense/sparse strategies, budget exhaustion and cold/warm tails. |
| T03 / M1 | Full pipeline top 30, exact counts, hydration and highlighting. Check all pages for skips/duplicates, chronological stability after rebuild, no stale policy results, R21/R22. Target warm local P95 <30 ms for the agreed common query set, not index-only timing. |
| T04 / M1–M3 | Fail before/after commit and reload, restart with no new writes, replay identical replacement and tombstone, recover from a feed gap, and prove independent archive progress. |
| T05 / M2–M6 | Repeat the 31-fragment case, change or remove one nested node, restrict content kinds and access, verify exact selected anchors and counts. Measure large-root rewrite bytes, memory and latency. |
| T06 / M6–M7 | Concurrent reads, merges, online rebuild, policy tightening and reader expiry. Report query P50/P95/P99, indexing rate, disk, memory, commit-to-visible lag, slowest stages and independent semantic-index survival. |
