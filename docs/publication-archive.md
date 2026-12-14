# Received WeChat publications

**Target contract · 2026-12-15.** An independently qualified application of the [archive](archive-v2-architecture.md), [shared vault](object-vault-architecture.md), [search contract](search-architecture.md) and [operating contract](long-running-architecture.md). See the [delivery order](archive-v2-plan.md#9-integrated-delivery-order) and [actual capability report](v2-progress.md). Not a live connector or a deployed service.

## 1. Product boundary

**WeChat manages subscriptions. Archive the pushes actually observed for the owner.** Assume an authorized source supplies the received push and article URLs. That assumption unblocks modeling and synthetic tests; it is not evidence of unread delivery, device history or coverage on any particular client version. No version-specific workaround, second subscription list, publisher polling, account discovery, RSS dependency or automatic enumeration of historical posts. A publisher becoming quiet or unfollowed does not erase anything.

In two-host mode the Mac preserves the permitted push and its item coordinates in Journal and delivers evidence to Linux. The host owns permitted page acquisition, objects, extraction, search and recovery. Standalone mode uses the same contracts locally. Chat shares are separate reference occurrences, not proof of a subscription or a new publication. A share alone does not trigger automatic acquisition under the received-push policy. Owner-supplied snapshots may fill known gaps. No mandatory browser, model service or external parser.

## 2. Observe a push before acquiring a page

1. Apply scope and capture policy first. Commit the immutable raw push, producer lineage, source range and discovery work with the cursor. A wake-up is not durable input. Reconcile missed ranges after restarts; never advance a complete boundary past unreadable input.
2. For a supported graph of items, parse the outer card and **all** nested items independently, including `appmsg/mmreader/category/item` and `mmreader/category/item`. Handle bounded encoding/compression, XML entities and CDATA. Do not expand external entities. Preserve unknown shapes, counts, source order, original field locators, card text, cover, author and timestamps where present. Never treat every link or service notice as an article.
3. A top-level URL may repeat the first item, be a distinct head article or identify only a wrapper. Reconcile with evidence, not a blanket precedence rule. Keep both source paths when the same article is reported twice. Preserve genuine repeated positions. Record an unresolved candidate when uncertain. Compare counts in the scope that declared them; a missing URL, count discrepancy or unsupported node is visible, never silently dropped. Preserve non-link text and media pushes as supported message facts or explicit unsupported content.
4. The Archive receipt acknowledges the push facts, not page retrieval. Commit observed item evidence or reproducible discovery inputs before creating network work. Reconcile unfinished work on startup from durable evidence and policy. Each confirmed article can progress independently of other items, missing images and search publication.

Report detected pushes, declared positions, URL-bearing positions, ambiguous candidates, distinct publications, selected bodies, offline-ready documents and protected versions separately by publisher, time, source and policy. State the denominator. A perfect result for observed items cannot certify a publisher's output or all followed accounts. For approved live acceptance compare unread and opened examples, multi-item cards, offline catch-up and ordinary shares against the source. Record unsupported periods instead of inferring absence.

## 3. Identity and time

| Entity | Stable meaning and non-equivalence |
|---|---|
| Publisher | Internal handle with scoped external identifier claims, name history and optional migration evidence. Display name and author are not identity. |
| Work | Optional relationship across originals, reprints, translations and commentary. Identical content can be evidence, not authority to merge. |
| Article | One publisher-scoped publication identity with stable aliases and reversible merge/distinct decisions. Never key solely by URL, title, text, ordinal or first receipt. |
| Publication and item | One push occurrence and each position, including raw fields as received. A group identifier is not necessarily one article. A later push can reference the same article. |
| Reference occurrence | An authorized link from a versioned message, push, bookmark or import. Preserve who shared what and when independently of the current article. |
| Capture | Evidence of content actually obtained, acquisition time, source type, allowed URL provenance, declared completeness and exact input object. A browser snapshot is not the server response. |
| Revision | A supported editorial state or observed transition with evidence and order confidence. Neither retrieval order nor a new parser establishes an edit. |
| Representation and node | Exact representation, stable node locator, ordered structure and typed resource roles. Images bind to a **revision and position**, not just the article. |
| Owner state | Reading progress, bookmarks, corrections and annotations. Preserve user intent and supersession independently of both the source and Catalog. |

Keep publication, push, receipt, capture, claimed modification and archive times distinct with precision and uncertainty. Preserve original, requested, effective and page-declared URLs separately within policy. Differentiate the article link from the external “read original” destination. Keep sensitive provenance out of normal diagnostics and exports. Scope aliases to a platform and publisher; a trusted publication identifier plus item evidence can connect short and long forms. Do not strip unknown parameters or assume positional stability. Ambiguous identity remains unresolved; do not place article B under A after a conflicting redirect.

The same article pushed twice and shared in two chats has four occurrences. A different publisher reprinting the same text normally has a separate article. Reuse only equal bytes in the shared vault. A split reattaches evidence-based references and flags ambiguous annotations rather than picking a child arbitrarily.

## 4. Acquisition and extraction

The default policy for an enabled, permitted source is prompt capture of the page and required illustrations; large audio/video and optional recognition require separate policy. Recheck on explicit update evidence, incomplete capture, new occurrence under policy or owner request. No standing re-fetch of all historical documents. Record allowed inputs before lossy parsing. Do not turn every unchanged response or transient network error into a permanent article version.

- **Transport:** Use a bounded Rust HTTP client for permitted articles. Check source, destination, scheme and each redirect against policy, limit time, decompressed size, redirects, concurrent jobs, media bytes and disk reservations. Do not follow arbitrary outbound links, contact local/private services, execute page scripts, copy account sessions or bypass access conditions. Stop when authorization is required. An owner-supplied HTML/resource set, MHTML, PDF, Markdown bundle or authorized structured export is a separate input with its own provenance.
- **Classification:** Distinguish ordinary rich text, short text, galleries, long images, media-first pages, previews, unrelated responses, deletion notices and unsupported templates. HTTP success, a closing tag, title, word count or a single keyword does not prove completeness. Check transport, identity, truncation indicators and structural coverage separately. Preserve meaningful unsupported content for offline reinterpretation; a transient error or login page is not a body.
- **Extraction:** Prefer versioned source-specific static HTML5 parsing. Check conventional body regions, typed text and gallery structures, including bounded data literals without executing JavaScript. A generic reader supplies a candidate, not proof. Preserve original input and alternative interpretations. Model ordered headings, paragraphs, links, quotes, lists, tables, code, figures, captions, media, footnotes, embeds and unknown nodes. Use a document object plus indexed locators, not an eternal fact per paragraph.
- **Resources:** Enumerate in-scope positions before deduplication. Account for `data-src`, `src`, responsive alternatives, galleries, meaningful backgrounds, inline media, posters and file references. Distinguish alternatives from separate required slots and decoration from content. Match packaged parts by container-local references; an MHTML file is not evidence that every lazy image loaded. Do not silently fall back to the network during import or reading. Check actual bytes and decodability; a thumbnail cannot satisfy an original.
- **Publication:** Commit accepted capture evidence, typed declarations and retained outcomes through the vault contract. A resource URL can remain unresolved without a digest. Missing media is retried per position or shared content job, not by replacing the whole page. Later bytes from a mutable URL without a matching digest or corroboration are a dated candidate, not proof of the earlier illustration. Unsupported, missing, damaged, policy-excluded and unverified are distinct.

**Initial measurement profile, not release guarantees:** try 1–2 concurrent pages, 4 resource transfers, deadlines of 30 seconds per page and 20 seconds per image, a 16 MiB decoded page cap, 32 MiB per image, 200 automatic image positions and 256 MiB of ordinary images per article. Apply the shared capacity reserve and source limits first. On overflow retain the permitted evidence already accepted, report the precise gap and require a bounded retry or policy review. Never label truncated text or a partial resource set complete.

Page data, source XML and user-provided containers are evidence within policy. Structured documents selected for preservation are versioned outcomes. Rendered pages, thumbnails and export formats are normally replaceable. Preserve original owner-supplied files; do not generate and permanently store every possible format. Use the same object identity, encoding, health, repair and manifest rules as chat and finance.

## 5. Revision selection, reading and search

Resolve on pinned inputs without network calls or local clock choices. An eligible explicit owner selection wins. Otherwise prefer a supported complete candidate in trustworthy source order. When order is unknown, show the last unambiguous supported state if established by evidence, label the uncertainty and retain competing candidates. If none is defensible, show conflict, not a fabricated latest body. Persist irreversible selection evidence. A late historical import, preview, unsupported template, deletion notice or transient failure cannot demote a good body. Track remote availability separately, including its evidence time.

Compare versioned structural content, text and resource bindings, not volatile page chrome, counters or raw HTML identity alone. A → B → A has three evidenced states and two reusable content values. A parser upgrade, late fulfillment of a known slot or physical re-encoding is not by itself an author edit. A changed substantive illustration can support a new revision even with unchanged text. Never combine fields, OCR or resources from incompatible versions.

**Read offline.** Render a safe local view from typed nodes and authorized verified resources. No active source markup, remote fallback, tracking requests or ambient access to unrelated blobs. Show gaps in place. Distinguish metadata, preview, partial text, extracted but unverified, verified for the declared type, illustrated offline and full media profiles. State the tested profile and exclusions; a policy excluding video does not mean video is archived. Keep unsupported portions visible. Export portable HTML or Markdown with local resources and a mapping to source, revision, gaps and provenance. EPUB or print layout is a generated view, not the only evidence.

Anchor a highlight to article, revision, representation, stable node, half-open original UTF-8 byte span, exact quote, prefix/suffix and normalization version. Convert explicitly to client offsets. Retain the old target after edits. A unique validated mapping can add a new target; repeated or missing matches require review. No silent relocation by paragraph number.

**Search independently.** Use a separate Tantivy article publication, one current document per selected article, not one per share or paragraph. No full duplicate paragraph index by default. Keep publisher handles distinct from people. Search title, byline, summary, body, captions, table/code and eligible OCR as separate fields or passages. Label metadata-only hits. Bind each hit to its revision, document version, policy, coverage and original node spans. Article failures do not change message counts. Historical search explicitly counts versions; a single result cannot satisfy terms from different revisions. Same-paragraph, section or image filters require full correlation before counts and paging or explicit rejection. Oversize input needs bounded lossless treatment or an explicit coverage issue, never silent truncation. See [result-set rules](search-architecture.md#1-ownership-and-scope).

## 6. Article acceptance

Use fixture oracles and then approved samples. Compare ingestion permutations, duplicate retries, empty replay, actual offline reading and independent restore. The [plan](archive-v2-plan.md#10-publication-delivery) assigns the work. These cases are not claims of implemented support.

| ID | Fixture and expected outcome |
|---|---|
| AF01 | Long article: beginning, middle, end, title and exact hit spans survive extraction and rebuild. |
| AF02 | A complete short post is not rejected for low character count. |
| AF03 | Gallery without conventional body: retain ordered images and captions; empty text is not failure. |
| AF04 | Lazy and responsive images: enumerate required positions and verify saved bytes, not page load. |
| AF05 | Nested quotes, tables, code and unusual Unicode retain boundaries and round-trip annotations. |
| AF06 | A legitimate article discussing access prompts is not classified by keyword alone. |
| AF07 | A successful HTTP response containing a challenge never becomes article text. |
| AF08 | A preview stays labeled and cannot supersede complete evidence. |
| AF09 | One failed illustration leaves text readable and the exact historical slot retryable. |
| AF10 | Shared images across articles and chats reuse bytes but preserve access boundaries. |
| AF11 | Repeated image positions survive within one article; OCR does not inflate article counts. |
| AF12 | Same URL, changed bytes: no silent replacement of historical media. |
| AF13 | Template-only differences and parser upgrades do not fabricate an author revision. |
| AF14 | Ordered A → B → A, equal-order conflicts and replays converge without erasing history. |
| AF15 | Outer-only, nested-only, distinct head, duplicate head, missing item URL and wrapper cases reconcile counts. Repeat pushes, reprints, late imports and shares preserve occurrence and identity. |
| AF16 | Remote deletion preserves local versions, references and owner notes. |
| AF17 | Restart at fetch, publish and binding boundaries resumes eligible work without a new push. |
| AF18 | Reinterpret a retained unknown template offline; previous evidence and anchors remain resolvable. |
| AF19 | Backup with unknown digest or missing original preserves explicit obligations, not false closure. |
| AF20 | On an empty host without upstream, old projections or network, compare restored text, ordered resources, versions, references, annotations, search and export. Verify zero external reader requests. |
