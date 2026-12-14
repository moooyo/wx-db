# Current development format and recovery

This is the implemented subset, not a promise of backward compatibility. Use a private local filesystem. Treat archives, exports, queues, web content, search indexes and backups as sensitive. All command examples assume the release binary is on `PATH` or use the explicit binary path. Do not import untrusted commands, assertions or archives. The CLI and its local view assume a single trusted owner.

## Observations

A direct import is UTF-8 JSONL with one object per line. The exact line bytes excluding LF or CRLF are preserved. Blank lines are ignored. At most 16 MiB per fact; the CLI commits up to 512 rows or 32 MiB at a time. A failed batch rolls back, not earlier successful batches. Repeat the same bytes for a retry. A duplicate UID with different bytes or a conflicting version at a physical coordinate fails the batch. The sample is [demo.jsonl](../tests/fixtures/demo.jsonl).

| Field | Meaning |
|---|---|
| `uid` | Globally unique observation ID within the account, retained across retries |
| `account` | Account label exactly as passed to `init` |
| `producer`, `generation`, `stream`, `record` | Producer identity, data generation, record class and stable producer-local record key. Include the table namespace in the key if needed. Never recycle these coordinates. |
| `source_namespace`, `source_schema_version` | Supply both or neither (default `default` / `v1`). Each producer generation has one binding across all streams, including coverage. A mismatch aborts the batch. |
| `producer_seq`, `prior_uid` | Journal observations carry a positive sequence and, from version 2 of a physical record, the previous observation UID. They are evidence, not an acknowledgment or proof that predecessors arrived. Direct imports can omit lineage. |
| `version` | Positive, monotonically increasing integer for this physical record. Highest supported version wins, not receipt order. |
| `observed` | Producer observation time as an integer, not used to sort revisions. Journal timestamps are Unix milliseconds. CSV imports use 0 for unknown. |
| `payload` | Original typed JSON object with domain fields; unsupported interpretations remain available as raw facts. |

`fact UID` returns the observation and its stable physical anchor. To reproduce the anchor independently, compute the lowercase SHA-256 hex digest of the literal UTF-8 bytes `wx-db:anchor:1`, followed by `account`, `producer`, `generation`, `stream`, `record` in order. Prefix each UTF-8 value with its byte length as an unsigned 64-bit big-endian integer. This anchor does not change on server-ID backfill. Never identify a record by text or a local catalog row number.

| Stream | Payload |
|---|---|
| `message` | Required `room`, `sender`, `time` (Unix seconds), `order` (conversation order), `text`. Optional positive `server_id`, `reply` and `recall` in the same room, cross-source `revision`, `status`, `outgoing`, `forwarded` (array of independent text passages). Missing or zero `server_id` is not a cross-source identity. |
| `name` | `handle`, `kind` (`nick`, `remark`, `group`, `member`), `scope` (`global` or a member's specific room), `name`, optional `readings` (ordered array of aligned space-delimited readings). Empty readings use a pinned local dictionary and small phrase/surname profile. Use separate record keys for separate alias slots. |
| `decision` | `room` and `op`: `note` with `target` anchor and nullable `value`, `merge` with `targets`, or `distinct` with `left` and `right`. Targets are physical message anchors. A later version of the same note can explicitly clear it. |
| `attachment` | `room`, `target` message anchor, `slot`, `role`, optional `media_kind` (e.g. `image`), `hash` from `put`. Give distinct positions and representations distinct source record keys. |
| `derivation` | `hash`, `model`, `kind` (`ocr`, `voice` or `file`), `text`, optional `segments` with `start_ms`, `end_ms`, `text`. Use separate record keys for competing outputs. No live model invocation. |
| `selection` | `hash`, `kind`, `observation` (the immutable UID of a current derivation for that object and kind). To switch, use a higher version on the same selection record. |
| `coverage` | `relation`, `start`, `end`, `policy`, `state` and `scanned`. Normally emitted by the producer. Only the latest declaration per physical range is projected. |
| `statement` | `hash` of the original object, normally created by `import-csv`. The ledger reads each distinct file once, with a 64 MiB per-file interpretation budget. |
| `received_push` | An inline `xml` string, captured with a closed, empty byte list for **this push**, not retrieved article bodies. See [offline push intake](#offline-push-intake). |
| `resource_binding` | Explicit content evidence for an immutable owner UID and exact slot. See [resource inventory](#resource-inventory). |
| `ledger_decision` | A revision command with optional `supersedes` and an `op` object. Use a fresh UID for each operation. See the [round-trip test](../tests/finance.rs) and [typed decision schema](../src/ledger/model.rs). |

Unsupported record types are not discarded. `issues` reports unrecognized or invalid interpretations; originals remain in `export`. Never equate the consumed sequence with coverage. The present accepted input contract is caller-supplied facts, not arbitrary application databases.

## Resource inventory

Archive 6 separates a content address from proof that bytes have been published. A 32-byte SHA-256 in `blob_identities` may have no `blob_publications` row yet. A first publication registers the measured length and advances `object_revision` once. Reusing bytes under another filename or slot does not. Catalog uses its own integer references: never exchange local IDs between databases. CLI and wire digests are 64 lowercase hexadecimal characters.

For a custom input stream, declare the complete list of required byte positions in `payload.resources`. Example payload:

```json
{"resources":{"version":1,"complete":true,"items":[{"node":"body","slot":"figure-1","role":"illustration","representation":"source","bytes":0},{"node":"body","slot":"figure-2","role":"illustration","representation":"source"}]}}
```

`complete` here means enumeration is complete, not that any bytes have arrived. Set it to false for an incomplete enumeration; use a true flag and an empty list for known-empty input. Each item requires `node`, `slot`, `role` and `representation`; allocate a distinct slot **within the immutable observation**, including when nodes or roles differ. Optional `hash` and `bytes` are expectations. Missing or null means unknown; zero means an empty file. Up to 4,096 slots per observation within the normal fact/producer limits. Invalid list shape, version, identifiers, digest, negative length or duplicate slots abort the batch. Attachments and statements already declare a single position and cannot override it with a list. An opaque stream without a list or an unreadable native resource declaration leaves an `incomplete_inventory` gap even when raw facts are intact.

Use `put` to supply original bytes. A known key resolves against its verified publication. For a position without a key, append a separate `resource_binding` fact with a new UID and payload `{"owner":"OBSERVATION_UID","slot":"figure-2","hash":"LOWERCASE_SHA256"}`. This is an explicit trusted assertion, not a guess based on URL or filename. It may arrive before its owner or bytes. Multiple different candidates remain `binding_conflict`; a mismatched length is `length_conflict`. Unknown content and absent targets are `unknown_content` and `unresolved_target`. This slice has no manual conflict resolver. The `missing` array lists distinct known keys without publications; `resource_gaps` names other unresolved positions or inventories by owner/slot/reason. `resource_positions` counts all historical positions, not unique files. Audit and both readers independently check normalized rows against raw evidence. A closed resource inventory does not certify business interpretation or source completeness.

Local verification can change health state. `audit` reads the bytes of every registered original, persistently quarantines copies found missing or damaged and clears the flag after successful full verification. A backup or delivery check can also detect damage. Archive `status` reports `quarantined_objects`. New CLI and browser opens refuse known bad copies, including after restart; running reads are not revoked. Ordinary opens do not rehash content, so a zero count does not prove integrity. Preserve damaged files for investigation. After restoring exact bytes, run `audit` again. Successful verification does not advance `object_revision`. These checks cover a single local copy, not a replica set. A backup cannot include quarantined copies.

## Custody and explicit repair

Use one private, local, hard-link capable filesystem per root. Archive 6 records a pending intent before streaming a local input. A complete synced temporary file is sealed against the measured digest and length before installation. The receiver tracks a resumable prefix separately in `incoming_claims`; the prefix is not an original. Only verified transfers enter the installation protocol. SQLite completes first publication, local copy state and intent removal together after directory sync. Reopening the sole owner rechecks sealed intents before retrying registration. An unsealed file is never published. For an interrupted `put` or repair, replay requires the still-recorded unsealed intent and its exact regular scratch file. It preserves that inode under `suspect/unsealed-TOKEN`, syncs before retiring the temporary name and removes the intent last. An interrupted preservation can itself be replayed. A link, conflicting target, or unexplained file is not adopted. `custody` includes preserved interrupted files in `preserved_suspects` and reports `interrupted_inputs` and `interrupted_bytes` separately. These bytes remain local evidence, not originals or backup members; keep the source and retry the input explicitly. Unknown entries are retained for investigation, not automatically swept. A transport replay still requires the accepted fact and exact position.

Stop the archive service for exclusive maintenance. `custody` verifies registered copies and scans the object, incoming, pending and suspect directories in reverse. It counts unknown entries and their regular-file bytes, samples paths, and separates resumable partials from preserved damage. It exits nonzero on unresolved installation, unknown entries or unavailable registered objects. `status` includes `pending_installs`. Unknown entries block a new backup; retain the last good bundle and investigate rather than deleting or renaming evidence blindly. Valid partials stay outside snapshots. Use `audit` as well for fact and resource closure.

A missing or damaged registered original can be repaired **on the same incarnation** without invalidating receipts. The archive creates a persistent ticket on detection. Obtain the request at the archive, transfer it privately to the producer, and independently pin the two destination identifiers. Stop the sender before exporting repair bytes. Example with both roots accessible:

```sh
wx-db --root ARCHIVE repair-request HASH > REQUEST.json
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE repair-source REQUEST.json --destination ARCHIVE_UID --incarnation INSTANCE_UID > REPLACEMENT
wx-db --root ARCHIVE repair REQUEST.json REPLACEMENT
wx-db --root ARCHIVE custody
wx-db --root ARCHIVE audit
```

`repair-source` requires exact prior fact and object receipts and rehashes retained staging before output. `repair` also accepts `-` for stdin or a verified file from an independent copy. Only the active ticket, archive, incarnation, digest, size, generation and state version may repair the target. A replacement is fully checked before parking damaged bytes under `suspect`; they are not purged or added to backups. A successful replacement changes the local generation, not the logical publication revision. These are explicit operations, not automatic repair, multi-volume fencing or proof of independent backup. All inputs and temporary outputs are private. Do not assume a successful producer export proves installation; check the archive.

### Selective point recovery

Use the trusted point digest retained separately from the repository. Stop the archive owner before requesting or installing a repair. Keep the identity and scratch storage private and outside both roots. This requires space for the decrypted SQLite snapshot, streamed segment directory, any compressed input, a verified replacement and retained suspect bytes.

```sh
# No live archive required. A successful check is about HASH only.
wx-db verify-member REPOSITORY POINT HASH --identity IDENTITY_FILE
# On the destination, after scrub or audit has detected the damaged copy:
wx-db --root ARCHIVE repair-request HASH > CURRENT_REQUEST.json
wx-db --root ARCHIVE repair-from-point CURRENT_REQUEST.json REPOSITORY POINT --identity IDENTITY_FILE
wx-db --root ARCHIVE audit
```

Both commands authenticate the supplied root, database and index, verify the frozen database's source, coordinates, publication continuity and historical closure, then read the one manifest segment named by the database's publication revision. The selected entry must have the identical digest, length and revision. Raw and independent Zstd members are authenticated to EOF and checked against logical content. This still reads and validates a full database and segment directory; it does **not** download or decode every other original. `verify-member` emits a report, not the original or a reusable permission. `repair-from-point` repeats the checks itself and does not accept a report as authority.

The source must be from the same account and archive UID. Its incarnation may differ after a restore; the request must name the **current destination** incarnation, generation, state version and quarantine ticket. Use a new request after any further damage. Decoding goes to the normal installer's private unsealed file. The installer checks the staged bytes before sealing, retains a damaged predecessor, and advances local generation without issuing a new first publication. A failed source check cannot seal an install. On interruption after sealing, reopen the owner to finish the normal recovery protocol before retrying. Preserve the JSON repair report separately if a record of the source point is needed.

An unrelated missing member need not block this operation. That does **not** make a damaged repository whole. Run `verify-point` and `drill-point` separately and investigate failures. Neither selective verification nor repair proves independent storage, grants a backup receipt, changes retention policy or enables deletion. There is no automatic repository selection or repair scheduler.

## Resumable verification

`objects/.store` contains the local incarnation UUID. Do not copy this marker between stores or invent a new one. A missing, linked or mismatched store blocks new object reads, installs, maintenance and backup; text queries can continue. Check the original filesystem and path, then reopen the owner to replay pending installs. This is a single-store identity check, not protection against a clone with the same marker, hostile filesystem changes or physical loss. There is no automatic failover.

```sh
wx-db --root ARCHIVE scrub --limit 32 --max-bytes 67108864
wx-db --root ARCHIVE status
# Alternative: run batches inside the local owner, waiting 300 seconds before each.
wx-db --root ARCHIVE serve --scrub-interval 300
```

One CLI invocation checks one batch, not a whole cycle. The defaults above are also the service batch size. Use 1–256 objects and a positive soft byte budget; the first object can exceed the budget to avoid starvation. The service timer is opt-in, incompatible with `--room`, and never queues a second batch while one is pending. It runs only while the service is up. A new nonempty cycle freezes the latest publication revision as `through`. Work resumes after `cursor` in revision order, including after restart; new publications wait for the next cycle. An empty store does not complete a cycle.

`status.scrub` reports `store_available`, `quarantined`, `health_revision` and `progress` (cycle, through, cursor, faults, errors, checked_ms). The service exposes this field on unrestricted `/status`. Hashing runs outside the owner write transaction. The owner rechecks the store, cursor, publication, copy generation and version, and file metadata before accepting definitive results. Stale evidence rolls back the batch. Confirmed missing or damaged bytes are quarantined atomically with cursor advancement. Other I/O failures count as inconclusive, not loss. CLI `scrub` returns nonzero for outstanding quarantine or inconclusive checks in this cycle. `cycle_finished` describes traversal only. A later background pass cannot clear quarantine. Use an explicit full recheck (`audit` or `custody`) after restoring bytes, or use the fenced repair procedure. Scrubbing does not find orphans or certify fact coverage, resource closure or independent backups.

## Offline push intake

Use only authorized, owner-supplied UTF-8 XML (1 byte to 1 MiB, uncompressed). `parse-push` is an offline inspection: it does not open an archive or visit a URL. Use a stable physical push key, not the first article's title or link. For example:

```sh
wx-db parse-push PUSH.xml
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE capture-push PUSH.xml --namespace SOURCE --schema xml1 --generation one --record PUSH_ID
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE head one received_push PUSH_ID
```

Capture commits the supplied XML as a JSON string under `received_push` before interpretation (4 MiB maximum serialized payload). `captured: false` indicates an unchanged scan. `policy --exclude received_push` blocks this intake. Use normal delivery below, then run `wx-db --root ARCHIVE push-items OBSERVATION_UID` for the archived observation. Re-parsing uses the current parser; original XML, including line endings, remains in `fact` and `export`. Treat input, archive, backup and output as private, including URLs. Do not supply credentials or session data.

Inspect the outer head and nested positions together. The parser accepts up to 64 levels, 32,768 XML events, 64 categories and 512 items. Links are limited to 8 KiB. Diagnostic samples are bounded (128 gaps, 64 unknown paths); use the preserved input for complete evidence. Parsed URLs filter selected sensitive parameters; neither this filter nor output masking changes the stored XML. Results are scoped candidates, not publisher identity decisions, proof of all unread pushes or proof of article availability. Catalog reports `invalid_push` for failed parsing and `push_gaps` for reported discrepancies. Capturing a push does not create an article index, fetch pages or mark linked pages offline-ready. An intact XML observation can be backed up even if parsing fails.

## Offline HTML captures

Import only permitted owner-saved UTF-8 HTML (up to 4 MiB). No fetching, embedded script execution, account access or external rendering occurs. The source and structured JSON document are separate vault objects. Use stable owner-assigned publisher and publication keys. They scope the article, not a URL, title, ordinal or content digest. `--capture` names an acquisition under that identity. Use a distinct value for a later acquisition, even if the bytes are unchanged. Reusing the key with altered evidence fails. The optional pair `--push-uid UID --item N` links the original push and the zero-based candidate order from `push-items`. Supply it only after checking the association. It is not an automatic publisher or URL identity assertion by the parser.

```sh
wx-db --root ARCHIVE import-html PAGE.html --publisher PUBLISHER --publication POST --capture COPY --observed-ms 1797292800000 --push-uid UID --item 0
wx-db --root ARCHIVE read-capture CAPTURE_UID
wx-db --root ARCHIVE bind-illustration CAPTURE_UID SLOT IMAGE.png --observed-ms 1797292801000
wx-db --root ARCHIVE article-history PUBLISHER POST
```

The parser identifies supported static text, short posts and galleries. It reports preview, challenge, notice, unsupported input, missing resources and limit conditions separately. `extracted` means a supported structural interpretation, **not** a claim of full source coverage. Only add `--attested-full --editorial-order N` if the owner has confirmed a full body and its positive source order. History preserves all captures, including A → B → A; only eligible, ordered, attested bodies can be selected. Equal-order competing bodies are a conflict. Unknown order, late older imports and previews cannot replace the selected revision. The document is read from retained bytes, not reconstructed by contacting the publisher.

`read-capture` returns JSON and independent per-position availability; do not render untrusted URLs as active content. `bind-illustration` explicitly asserts that the given original matches this capture and slot. It decodes bounded PNG, JPEG or WebP input (32 MiB file limit) before preserving the original bytes. Decodability is not proof of provenance. Equal URLs do not fill other positions. Competing originals are recorded as conflicts, not overwritten. `resources_available` refers to enumerated local resources only; it does not certify an article as complete.

### Saved MHTML pages

```sh
wx-db --root ARCHIVE import-html PAGE.mhtml --mhtml --publisher PRESS --publication POST --capture SAVE_1 --observed-ms 1700000000000 --editorial-order 1 --attested-full
```

Use only authorized snapshots. `--attested-full` is an explicit owner assertion about the text, never inferred from the container. Omit it when uncertain. The same optional push coordinates and capture identity rules apply as for bare HTML. Never change the container under an existing capture ID. At equal editorial order the reader compares the structured body, displayed metadata and ordered illustration bindings, not container bytes alone. Two saves with different MIME boundaries can be equivalent. Different substantive images or unresolved competing positions prevent automatic equivalence. The reader selects a single capture, never a synthetic mixture. The original containers remain separately addressable. A new `--capture` is needed for another snapshot.

The `mhtml-1` input profile accepts a Chromium-style `multipart/related` envelope (64 MiB maximum) with `type="text/html"`, an explicit closing boundary and a single UTF-8 HTML first part (4 MiB maximum) with an absolute HTTP(S) Content-Location. MIME header blocks are limited to 64 KiB and 128 fields each. Up to 512 subsequent parts of at most 32 MiB decoded each are supported. Encodings: base64, quoted-printable, 7bit or 8bit. Nested messages, extra HTML documents, conflicting root selectors, Content-Base and malformed envelopes are rejected. This is not a general mail importer. Saved pages can contain sensitive URLs and additional private content. The entire original container is preserved, including parts not used by the reader.

One immutable capture declares the `mhtml` container, decoded `html`, structured `document` and every illustration position. `container_hash` identifies the original envelope. `parts` excludes the HTML; `positions` report the original slot, a one-based resource part number when unique, and the import outcome. Match only an exact, unique, absolute HTTP(S) Content-Location for the primary reference. Preserve query strings. Never substitute a fallback thumbnail or automatically resolve a relative path, CID, fragment or srcset-only reference. Only supported PNG, JPEG and WebP parts matching their declared type after bounded decoding supply original bytes. No network or external file is consulted. Repeated occurrences may share one verified object. Missing, ambiguous, unsupported or invalid parts leave visible unbound slots; the archived import outcome is not rewritten by later bindings. A different explicit binding conflicts with an existing direct declaration. An interrupted publication can be retried with the identical container and arguments; a strict backup still requires closure.

### Offline article search and reading

```sh
wx-db --root ARCHIVE article-search
wx-db --root ARCHIVE article-search '离线 Rustnotes' --publisher PRESS --limit 20
wx-db --root ARCHIVE serve
```

Use **Articles** on the unrestricted loopback view (`/articles`). Empty text browses newest observations first. `--publisher` filters by the exact owner key, not display name. Pass `--cursor TOKEN` with the same query, publisher and limit to continue. The separate disposable Tantivy index contains one selected body per eligible publisher/publication pair, not every capture or a chat document. The count `excluded` is the number of article identities without a selection or outside the lexical document limits, not a count of matching previews. Missing illustrations do not disqualify an otherwise selected text. A known missing or quarantined selected original does not cause promotion of an older revision. `archive_cut` reports the observed fact head; cursors bind to the article generation, not unrelated chat appends. Rebuilds are lazy, at generation granularity, not per-document updates. After a restore, run `article-search` to recreate this index. If the disposable article index is damaged, stop the owner, move `indexes/articles` aside for inspection, then retry. Do not move the archive database or originals.

The reader uses `/article-search`, `/article-read/{uid}` and `/article-image/{uid}/{slot}/{hash}`. It can open an explicit historical capture (`/articles?uid=UID`), including a preview. Link targets and remote image URLs are not used for rendering. The image route verifies the exact capture position, unique binding, bytes and supported decoder before returning a local PNG, JPEG or WebP. Unavailable and conflicting positions stay visible as gaps. These routes are absent in room mode. Search terms and capture identifiers can appear in browser history. This is a trusted single-owner interface, not access control. Network acquisition, reading-progress storage, bookmarks and annotations are not implemented.

## Independent archive owner

Use `owner` on a trusted host with a private, initialized archive. It stays in the foreground, owns the directory lock and provides the existing `receive-stream --live` protocol via `delivery.sock`. No TCP listener, Catalog, search generation or name index is required by default. To browse while receiving, configure `--web-port PORT` at startup (`0` selects an ephemeral port). This is still a private single-user loopback view. Never forward it to a network. These are alternatives, not multiple owners:

```sh
wx-db --root ARCHIVE owner
wx-db --root ARCHIVE owner --web-port 8787 --inbox DROP_DIRECTORY --scrub-interval 300
wx-db --root ARCHIVE owner --protection-repo REPOSITORY --protection-identity IDENTITY_FILE
# In another terminal on the same machine:
wx-db --root ARCHIVE owner-status
```

Use `owner-status` with a running `owner`, **not** `status` (an exclusive offline command that advances Catalog). The private `owner.sock` returns one bounded, content-free response. Like the delivery and optional protection sockets it uses mode 0600. The writer must answer the request. Check `pid`, `head`, `object_revision`, `pending_installs`, `last_receipt_ms`, `last_commit_ms`, `transient_errors`, `inbox_failed`, `rejected_inputs`, `scrub_failed`, `scrub`, `protection`, `space` and `web`. Last receipt means a successful receiver result, not proof of receipt delivery to a remote peer. Last commit here tracks newly inserted facts during this process. Counters and failure flags are process-local unless part of durable archive or scrub state. `delivery_ready` describes a running listener, not admission of any particular request. Treat a timed-out status request as unknown, never as proof of failure or acceptance.

`web.state` starts as `disabled` or `starting`. Startup port and Catalog errors retry from 500 ms up to 30 seconds without reopening the writer or requiring another message. A running projection can report `degraded`; a stopped browser can report `unavailable`. Inspect `web.port`, `web.consumed`, `web.search_ready` and `web.names_ready` separately. Compare the **durable** owner head with the projected `web.consumed`, not a search change ordinal. A lagging but internally consistent view can serve its last cut. An unsuccessful Catalog advance blocks dependent data queries until recovery. The Web `/status` field `archive_head` is its projected cut. `serve` remains an interactive command that expects the browser to start, and `serve --room` does not enable delivery, inbox, maintenance or the owner status socket.

The writer serializes bounded commands from at most four simultaneous delivery sessions (one pending frame per session, 300-second session deadline), administrator reads, scrub results and a single inbox worker. It does not acquire the browser view mutex, wait for HTTP, or wait for a search refresh before returning a receipt. View updates are coalesced. A full original verification can still occupy the writer. `--inbox` is for immutable, atomically renamed drops only. Use a separate directory outside the archive, with at most 4,096 directory entries. Each scan rotates through up to 16 candidate files including rejections. Large files yield to the writer queue between batches of up to 512 observations / 32 MiB; earlier commits survive a later failure. No file is removed. Keep this directory bounded; use the journal for a durable queue. An unavailable drop directory is retried with backoff. Never treat a scan or a notification as a producer receipt.

Stop with SIGINT or SIGTERM. The service stops accepting work, releases its sockets and waits for the writer; in-flight blocking operations can delay exit. Do not start another owner until the lock is released. Retry unconfirmed input with the original identity. SIGHUP requests a new projection generation only when a view is enabled. Neither command installs boot services or schedules backups. Configure explicit live protection and external monitoring separately.

### Owner supervision

Use `owner-status` for a writer-confirmed sample. If it times out, run `wx-db --root ARCHIVE owner-status --supervision`. This variant reads process memory through the private socket without opening SQLite, waiting for the writer or acquiring a view lock. It reports the PID, `supervision_only: true`, `supervision` and `drill_recheck`. It deliberately does **not** report a fresh Archive head, free space, delivery readiness or receipts. It still needs a responsive process and local socket. At most eight admin sessions run concurrently, of which at most four can wait on the writer. If neither query responds, investigate the process and host; do not infer a failed commit or launch another writer.

Both variants expose six process-local components: `writer`, `projection`, `inbox`, `scrub`, `protection` and `recheck`. No HTTP route exposes this report. Check `state`, `cause`, `pending_ms`, `last_attempt_ms`, `last_progress_ms`, `last_success_ms`, `consecutive_failures` and `retry_in_ms`. Unix timestamps are milliseconds; pending durations and stall deadlines use monotonic time. A missing value is not evidence of success. These samples are not a transactional snapshot across components.

- `disabled` means not configured; `idle` means no work currently observed. Silence during an idle period does not trigger a stall. `running` or `waiting` indicates outstanding work. `retrying` retains its original pending age across attempts. `degraded` signals a refused or failed intake operation. A later successful operation does not resolve individual producer conflicts. `blocked` requires inspection, for example invalid evidence or rejected inputs; unrelated intake can still progress.
- `owner --stall-after SECONDS` (default 300) changes an outstanding component to `stalled` after that long without observable advancement, including through retry backoff. This **warns**, never kills a transaction or grants a receipt. Increase the threshold for slow storage, long scheduled retry intervals or expensive uninstrumented steps. Component alert transitions and recovery go to stderr without message details. No idle heartbeat facts or external notifications are generated.
- For `projection`, `target` is the writer's last observed fact head and `watermark` is the last published Catalog cut. New arrivals cannot hide an old backlog. Inspect `web.search_ready` and `web.names_ready` separately. A stopped projection worker in `owner` drains the old browser before reopening with backoff. Watch `web.restarts` and rediscover `web.port` when using port zero. Old streams, storage calls and outstanding blocking work can delay recovery. Interactive `serve` does not automatically restart a stopped worker.
- Backup and verification progress uses actual work such as snapshot page batches, checks of facts and members, and large file transfers. Progress is sampled, not a byte-accurate counter or integrity result. Scrub traversal does not imply healthy bytes; always inspect the separate quarantine and inconclusive counts. The writer reports intake outcomes, not peer receipt delivery. Status queries and passive checkpoint samples cannot clear a failed intake.

### Online protection health

The private `owner-status` response separates the protection listener from the last job. `live_protection.listening` means a trigger can be accepted, **not** that the key, repository or previous point is healthy. A blocked socket path in standalone `owner` retries from 500 ms to 30 seconds without blocking delivery. Inspect `listener_failures` and the current backoff `retry_in_ms`. A failed bind does not run or schedule a backup. Interactive `serve` requires the requested listener at startup.

`live_protection.history` records the last online attempt, requested profile, start and finish time, failure class and consecutive failures, with separate last successful strict and salvage coordinates. A recorded start without a finish becomes `interrupted` on reopen. A failed attempt remains visible even if the socket is listening again. `custody` as a failure code requires checking unresolved inventory; never remove unrecognized files blindly. A salvage success is not a strict success. `since_live_strict` reports fact and first-publication differences plus milliseconds since the strict job finished, or null without a known strict job. Clock rollback can make age unknown. These are local historical differences, not an assertion about losses, off-site protection or current repository membership.

This bounded status file (`live-protection.json`) belongs only to this archive incarnation. It contains no repository path, content, key or trusted point pin. It is not restored, does not include offline commands and is not bound to the current repository configuration. `history_error` means persistence is uncertain (for example, exhausted space or a damaged file). Do not rely on stale telemetry; separately retain and verify the returned point. Missing telemetry does not prevent an otherwise safe backup. There is no automatic protection schedule.

### Bounded reads and WAL progress

An interactive request pins the published Catalog generation and fact cut on a private read-only SQLite connection. The first read checks the archive identity, incarnation, epoch, consumed sequence, name revision and absence of dirty rooms under the publication lock. It takes the matching published Tantivy searcher, ordinal dictionaries and available name index under the same lock. Search checks the index change sequence against that Catalog, not the Archive head. Query execution and result hydration then run outside the lock. A new request can still wait behind projection work. A room-scoped response is refused if the cut or epoch changes before its final check.

| HTTP work | Concurrent capacity | Request deadline |
|---|---|---|
| Search, names, timeline, context and media lookup | 3 shared | 15 s |
| `/coverage` | 1 separate | 45 s |
| `/status` | 2 separate | 5 s |
| Article search, reading and images | 1 executing, at most 16 outstanding including waiters | 45 s including queue time |

Retry HTTP 429 after capacity frees up. HTTP 503 can mean the projection is unavailable or a scoped read crossed a publication. A deadline can return HTTP 504; narrow the request instead of treating it as an empty or partial result. Dropping an interactive or coverage handler signals cancellation. SQLite progress callbacks and checks between processing steps stop cooperative work. A synchronous search, image decode or filesystem call can outlive the response deadline. Its worker retains its slot until it exits. Media authorization and file opening precede streaming; neither slow downloads nor `/events` subscriptions hold a Catalog transaction.

Web coverage reports its projected `archive_cut`, which can lag intake. SQLite groups placements by content and the report still checks each distinct referenced object. File availability and quarantine are checked live, not frozen with the Catalog. This is not an atomic snapshot of physical health. Offline `coverage` still requires a caught-up Catalog.

Inspect `owner-status` → `web.readers` or unrestricted HTTP `/status` → `readers` for the four interactive and coverage slots: `active`, `limit`, `coverage_active`, `oldest_ms` (null when idle), `refused`, `expired`, `cancelled` and `completed`. Completed counts returned worker outcomes, not successful searches. The separate status and article limits are not part of these counters. Room views omit global telemetry. HTTP `/status` omits Catalog health when `catalog_ready` is false.

Only `owner-status` reports `archive_wal` and `web.catalog_wal`. These are cached `PASSIVE` checkpoint results, not requests to run a checkpoint. Compare `sampled_ms`, `busy` and `pending_frames` (`log_frames` minus `checkpointed_frames`). A reader can leave frames pending even when `busy` is false. A null sample is unknown, not zero; check `archive_wal_failed` and `web.catalog_wal_failed`. A checkpoint can copy pages but does not force truncation. The WAL file length in `space` can stay high after all frames have been checkpointed.

The writer samples after write activity; the projector samples each new ready Catalog generation and follows changes to its cut. Subsequent samples are normally at least 30 seconds apart. Backlog, busy results and sampling errors trigger follow-up even without new input while the corresponding database is available. Idle, clean samples need not advance. For persistent lag, check reader age, projection health and free space before retrying large reports. Do not remove WAL files.

### Space admission

`owner` and `serve` take `--reserve-bytes N` (default 268435456). The running owner samples user-available filesystem bytes and subtracts the reserve and outstanding process-local estimates per filesystem device. The archive-volume `space` report includes available, reserved, in-flight and remaining bytes, archive WAL length, refusal count and class readiness. Pressure states are based on remaining headroom: `normal` above 512 MiB, `elevated` through 512 MiB, `pressure` through 256 MiB, `critical` through 128 MiB and `exhausted` at zero. A paused class needs 32 MiB above its threshold to reopen; `recovering` marks the hysteresis band. An individual request must also fit its estimated write budget.

- Fact batches reserve four times input size plus 1 MiB for database and WAL work. Media needs 128 MiB extra headroom and reserves one block plus 1 MiB. Existing prefixes are already charged to free space. Refusal is transient; do not quarantine a producer item, delete a prefix, or treat the request as a receipt.
- Optional maintenance needs 256 MiB extra headroom. Checks cover projection startup, catch-up and rebuilding, article index creation, periodic scrub and live encrypted backup. Backup checks include the scratch database estimate and new encrypted members on the corresponding filesystems. Existing ciphertext reuse does not reserve another complete copy. If space is unavailable, keep the last verified point and retry explicitly.
- This is admission control, **not** a filesystem quota or guaranteed allocation. Estimates do not predict external writers, COW growth, all SQLite/Tantivy write amplification or the cost of a complete future upload. Durability still requires successful writes, sync and commit. Separate volumes with shared physical pools may report overlapping free space. Offline commands and producer staging do not share the receiver's policy. Plan independent free space for them. Never deliberately fill the host to test a threshold; raise `--reserve-bytes` on an isolated synthetic owner instead.

## Journal transport

The optional producer journal consumes snapshot rows containing `generation`, `stream`, `record` and object `payload`, optionally with the source binding pair above. It compares the serialized JSON value, not file formatting. In contrast, direct `import` preserves envelope bytes. Do not alternate the two methods for the same physical records. Use one producer and a single ordered sender per journal directory, separate from the archive. A sender can use an existing trusted encrypted transport (such as an owner-managed SSH channel) for stdin/stdout. No background network service or credentials are required.

1. `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE observe SNAPSHOT.jsonl` records changed states; it does not infer the generation from a filename. A snapshot is a set of individually committed rows. A disappearance is not a deletion.
2. `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE batch` writes one ordered batch. Stop when output is empty. Do not edit the batch. Feed it to `wx-db --root ARCHIVE receive` on the destination. The receiver must own the archive exclusively; stop its local browser first.
3. Feed the receiver's intact JSON response to `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE confirm --destination ARCHIVE_UID --incarnation INSTANCE_UID`. Pin the two values separately from the destination's initialization or status output. Never accept a receipt from an untrusted party. Repeat from the batch step on a lost response. Confirm only after successful receipt, not after writing to a pipe.
4. Use `producer ... status` for backlog and gaps. After a verified restore the archive UID survives but the runtime incarnation changes. Before resuming use `producer ... reoffer --destination ARCHIVE_UID --incarnation NEW_INSTANCE_UID` to resend retained items; the receiver deduplicates. Review missing ranges separately. CLI confirmation does not purge source data or compact journal payloads. Media bytes are not transported by `batch`; use `stage` and `push` below or separately supply originals via `put` and verify them with `audit`.

`producer ... status` separates `retained_payload_bytes` (distinct payload content, including acknowledged history), `staged_object_bytes` (distinct staged content) and `pending_payload_bytes` (per unconfirmed observation). These logical counters are not filesystem usage or free space. The active queue is maintained in the same transaction as capture, rejection, requeue and receipts; switching receivers reevaluates retained history against that receiver's exact receipts. `pending_items` excludes parked observations but includes blocked successors. Check `rejected_items` too. `producer ... audit` independently scans membership, counters, SQLite integrity, retained payload digests and staged files; it exits unsuccessfully on discrepancies. It is not an automatic repair.

### Producer capacity

Journal 6 rejects earlier development queues. Do not discard an older queue or its staged bytes; use its matching binary to finish pending work. The new range queue and its receipts are part of the journal, not Archive or the wire format.

`producer ... status` reports `pending_staged_bytes` once per distinct object with outstanding positions, not remaining network bytes. Acknowledged contents still count against retained limits, even at zero backlog. Check `capacity.facts` and `capacity.objects` for `remaining_bytes` and `low` (at most 10% left). Defaults are 512 MiB of fact allowance including an 8 MiB metadata reserve, and 2 GiB of distinct staged objects. The object allowance also accounts for pending reservations. At exhaustion a new distinct payload can be refused until the owner increases its budget. Receipts never automatically release these bytes.

```sh
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE status --forecast
# Example only: set a 1 GiB fact allowance and 8 GiB total staging budget.
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE budget --max-fact-bytes 1073741824 --max-object-bytes 8589934592
```

`budget` persists only supplied fields, including optional `--metadata-reserve-bytes`. It cannot undercut retained data and outstanding reservations. Raising an allowance does not allocate storage or raise the 2 GiB per-original limit. Check both physical volumes first. `status --forecast` explicitly scans retained history and reports distinct additions for full 7/30-day windows and whole estimated days to the **logical** limits. Missing windows, invalid timestamps and zero growth are not a forecast of unlimited capacity. These estimates do not predict filesystem exhaustion.

Capture and inventory check physical space under the journal write fence. The minimum physical reserve is the larger of 256 MiB and the metadata reserve. Allow for write amplification and same-volume outstanding staging. New staged bytes require an additional 128 MiB margin; file streaming runs outside the transaction. `journal_available_bytes` and `staging_available_bytes` can describe the same volume; do not add them. The corresponding `*_headroom_bytes` are estimates, not guaranteed allocations. On refusal restore space and retry the same input. Never advance a source cursor by hand. Actual write and sync failures still matter.

## Resumable delivery

Both ends must speak `wx-delivery-4`. Use a private journal directory and an owner-controlled destination. Initialize the receiver first and pin its `uid` and `incarnation` from trusted `init` or `status` output. For the same-host variant, replace the SSH command after `--` with the local receiver binary and its arguments. Use only a trusted transport command: it receives private content and its replies authorize receipts. The protocol does not provide its own authentication or encryption. Never derive command arguments from archive contents. Use absolute, shell-safe paths for the remote command, no PTY, and reserve stdout for the protocol.

```sh
# Producer: capture message and attachment rows with the declared original hash.
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE observe SNAPSHOT.jsonl
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE head GENERATION attachment RECORD
# Use last_observation_uid from the preceding output, not a message anchor.
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE stage ATTACHMENT_UID ORIGINAL_FILE
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE push \
  --destination ARCHIVE_UID --incarnation INSTANCE_UID -- \
  ssh -T -o BatchMode=yes HOST /absolute/path/wx-db --root /absolute/archive receive-stream
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE status
```

`producer ... stage OBSERVATION_UID FILE --slot SLOT` stages a position with a declared digest and checks any expected length. Only a native attachment may omit `--slot`. Unknown digests cannot be guessed during staging. The `unstaged_attachments` counter covers the native attachment stream only; check archive resource closure separately. `stage` validates the retained observation, capture policy, slot and content address before recording a delivery obligation. Staging can follow the fact receipt. A changed attachment needs its own observation and staging operation. `status` separates `unstaged_attachments`, `pending_objects` and `missing_objects`; a drained queue is not evidence that all attachments were staged. Originals are retained locally after acknowledgment. The default staged content budget is 2 GiB, counting distinct objects; this protocol also limits each original to 2 GiB. Keep sufficient free space on both machines. Never discard a source based on a fact receipt.

Journal 6 has one obligation per observation and slot. Repeating an unchanged missing declaration adds neither an obligation nor a history entry. Refinements and staging are recorded separately from current gaps. Expected and measured lengths are nullable and independent. Matching staged bytes close only that slot. Identical content may be sent once but each position needs a separate confirmation. `fact_received` acknowledges a fact, `object_verified` a staged obligation, both for the exact destination and incarnation. Neither proves backup or restore. Once bound, changing the receiver requires explicit reconciliation. No automatic reclamation is enabled.

`live_uploads` is the active destination's pending position set. Exact fact receipts activate positions. Indexed ready work and due retries compete in time order, rotating after a confirmed partial chunk, including across restarts. Changing destination reconstructs the set from retained obligations and exact receipts. `producer ... status` exposes `staging_intents` and `reserved_object_bytes` separately from registered staged bytes. Staging, replay and explicit low-level reclamation share a local directory lock. Unrecognized staged files are retained and reported by `producer ... audit`. No expiry or deletion policy is enabled.

`push` drains eligible work. `--once` limits it to a single round; `--follow` runs in the foreground, checks the local journal every two seconds while idle and retries failed rounds with a delay of 1 to 60 seconds. Set `--timeout SECONDS` for the transport round (default 120). Place these options **before** `--`. Each round opens the specified transport, checks the receiver identity before sending content, sends at most 256 observations and range declarations combined / 16 MiB, then at most one 4 MiB media chunk. Up to 64 pending declarations (1 MiB maximum) share the round budget but use a separate atomic frame after ordinary observations. No shell is invoked by the local sender. Only one sender may run per journal. Stop it before manual delivery, changing destinations or reconciling a restore. Monitor exit status, stderr and `status`; this is not an installed system service.

A proven observation UID or physical-version conflict rolls back the entire transmitted batch. The sender parks only that UID, blocks later versions of that key and continues unrelated deliveries in subsequent rounds. A normal drain exits nonzero if conflicts remain. Examine `producer ... rejections` and verify source and destination identity. Stop the sender before `producer ... requeue UID`; this retries the original bytes, not a force-write. Changing targets does not implicitly release a parked item. Timeouts, storage errors, wrong identities and source-binding mismatches do not authorize item rejection. Manual `receive` remains all-or-nothing without automatic isolation.

For continuous reception, start `wx-db --root ARCHIVE owner` (or interactive `serve --delivery`) on the destination and append `--live` to the receiver's `receive-stream` command. This opt-in mode relays through a private Unix socket under the archive directory to the single archive writer, not through HTTP. Use a short archive path that fits the OS socket path limit. It cannot be combined with `serve --room`. Without `--live`, the receiver requires exclusive ownership. The query projection may lag a durable fact receipt.

The receiver records only complete frames and resumes at the length of its partial file. Partials under `incoming` are not objects and never count toward backup coverage. Only a full length and digest check, durable publication and an exact binding receipt close an obligation. An unclaimed or oversized partial is left for inspection and defers just that obligation. A corrupt partial resets on failed final verification and defers only that obligation; missing or damaged local staging needs operator repair. A missing or corrupt staged original is deferred without a receipt. Its retry state belongs to the exact destination, incarnation and obligation. Local staging failures and verified remote existing-object damage back off from 2 seconds to 5 minutes, independently of transport retries. The latter appears as `remote existing object corrupt` in the failure detail. Ordinary delivery neither overwrites damaged bytes nor acknowledges them. Preserve both copies and investigate the affected replica; transient receiver I/O errors are not proof of damage. Other eligible originals and message batches can proceed. `status` reports `failed_objects`, the subset `waiting_objects` and `next_object_retry_at_ms` (Unix milliseconds). A normal drain exits unsuccessfully if failures remain; `--follow` wakes for scheduled retries even without new captures. Use `producer ... failures --limit 50` to identify affected observation UIDs and slots. Continue with `--after LAST_OBLIGATION_ID`. The list is live, not a retained snapshot; recheck it after repairs. Treat error details as sensitive local diagnostics. Stop the sender and restore the exact staged bytes from an independent copy if local data is damaged. A remote or transport failure is different: if local verification succeeds, investigate the destination and channel rather than assuming local corruption. A restored archive has a new incarnation: review its identity, stop the sender, run `reoffer` as described above and restart with the new pin. Retained content can repair an incomplete restored cut; run `audit` again. The new incarnation also receives unconfirmed range declarations. No automatic staging, compaction, orphan deletion or off-site replication is performed by `push`.

## Inventory and capture policy

Use `producer ... policy --exclude name --exclude STREAM` to replace the list of streams excluded from future capture. `policy --clear` removes the exclusions. The policy applies to the journal, not direct archive imports, and does not erase previous records or withdraw pending deliveries. Keep source data out of range labels and diagnostics.

`producer ... inventory INPUT` takes a single JSON object (16 MiB maximum; each serialized record payload at most 4 MiB). Keys must be unique within the scan. Unlike `observe`, it commits records, coverage and any cursor advance together. For example:

```json
{
  "source_namespace":"fixture", "generation":"one", "schema_version":"v1",
  "relation":"message", "range_start":"1", "range_end":"1", "cursor_value":"1",
  "coverage_state":"complete", "policy_version":"owner-1", "detect_replacement":false,
  "records":[{"local_key":"1", "payload":{"room":"east", "sender":"peer", "time":10, "order":1, "text":"meeting"}}]
}
```

Only `complete` with a cursor advances progress. `partial` may record observations; `failed` and `excluded` do not record their payloads. Use a distinct generation per source instance. Namespace reuse with a different source under the same generation is refused even for identical payloads. Inventory uses `schema_version` for the envelope schema binding. A schema change requires a new generation or explicit `detect_replacement` on a scan that can capture records. Continuity samples up to 16 early heads and compares complete range sizes by lexical key order; use comparable fixed-width keys. If continuity detection branches, inspect `effective_generation` before the next scan. Do not use overlapping windows as evidence of replacement. Review local history with `producer ... coverage`.

`push`, `push --once` and `push --follow` send range declarations even without changed messages. The producer commits each range with its queue entry. A declaration describes a source scan only: its receipt cannot acknowledge any captured observation, guarantee all those observations arrived or settle a media position. Check `pending_coverage` and `rejected_coverage` separately from `incomplete_coverage_ranges` and `pending_items`. Round output reports `coverage` and `rejected_coverage` apart from ordinary facts. On a lost response retry; identical declarations are idempotent. Inspect `producer ... coverage --rejections` and use `producer ... requeue UID` only after reviewing a permanent conflict. Audit checks membership and historical outcome identities. Local diagnostic strings and cursor values do not travel with the declaration.

Manual `batch` and `confirm` still cover ordinary observations only. For a separate, non-acknowledging export of the same declarations:

```sh
wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE coverage --facts | wx-db --root ARCHIVE import -
wx-db --root ARCHIVE coverage
```

This is replayable JSONL, not a message delivery or acknowledgment. Use `push` or the batch/receive/confirm sequence for messages. Both journal `incomplete_coverage_ranges` and archive coverage use the latest declaration for each producer, generation, relation and exact range. It neither merges overlapping ranges nor asserts that all source data was seen. Archive `coverage` catches up the catalog and index, counts placements separately from unique objects, and opens referenced files. This can be expensive. Use `audit` for byte integrity and `issues` for other rejected interpretations.

## Incremental projection and room verification

A nonempty catalog applies up to 512 new facts as a local update when possible. Message IDs, quotes, recalls, notes, attachments and merge/distinct decisions connect related records within a room. Updating an edge revisits its former and new neighbors. Initial imports, larger backlogs, moves between rooms, interrupted replays and components exceeding 2,048 keys or 32 MiB of claim JSON use full affected-room replay instead of dropping dependencies. A room replay may use memory proportional to that room. Changes to selected media text can invalidate search versions directly through the object bindings.

After stopping the browser, `wx-db --root ARCHIVE audit-room ROOM` catches up the catalog, scans the relevant archive streams across **all rooms** to account for moved records, and independently replays the chosen room using the same resolution rules. It compares current claims and versions, dependencies, resolved messages, handles, issues and object bindings. Success returns JSON counts at the checked cut. An empty room is valid; a nonzero issue count may reflect genuine pending relationships. A mismatch exits with an error. This command does not validate object bytes, the complete Tantivy index, names or statements. Use `audit` separately for originals. If the disposable catalog format changed or its projection diverges, save diagnostics and run `rebuild` before repeating the check. This build uses disposable catalog format 2 and producer journal format 6. It does not migrate older development archives, catalogs or journals. Keep older queues and staged files intact; use their matching binary to finish any outstanding deliveries before starting an independent new producer identity.

## Media and live views

`media HANDLE` lists placements, availability, current candidate UIDs and selected text. A unique candidate per object and kind is used automatically unless an explicit selection exists. For multiple candidates, submit a `selection` fact, for example a payload of `{"hash":"OBJECT_DIGEST","kind":"voice","observation":"TRANSCRIPT_UID"}`. If choices disagree, or a pinned UID is absent or superseded, no substitute is indexed. `fact UID` reads an individual observation. Search evidence includes `object_hash` for derived text; one object used in multiple slots contributes its text once per root. With `search '报销 发票' --kind ocr`, the two words may occur on different images in a message. Use `search '报销 发票' --same-image` (HTTP `same_image=true`, browser **OCR · one image**) to require both in the selected OCR of one image. They need not be adjacent. Only matching images contribute evidence, and a message with several matching images still counts once. `--exclude` continues to exclude the entire message if any OCR value matches. This mode requires chronological order; other content kinds and relevance sorting are rejected. It checks every eligible candidate before counting or paging. Above 2,048 candidate messages or 32 MiB of serialized message and media claims, the request fails rather than returning incomplete totals. Narrow the time range, conversation or sender and retry. Recognition results remain searchable even if originals are offline.

The loopback server exposes `GET /media/{handle}` and `GET /media/{handle}/{hash}` only for objects bound to that message. The latter supports single byte ranges. Browser decoding depends on the format and available codecs. `/events` sends a current `view` notification on connection and coalesces later updates. Refresh from the query endpoints rather than treating notifications as a durable event stream. `serve --room ROOM` disables the inbox, relevance ranking and global coverage, and restricts names to room members. It is a local reading aid, not user isolation.

`/status` reports independent `indexes.search` and `indexes.names` states. Temporary path, lock or resource errors back off from 500 ms to 30 seconds, including at startup with no new input. Structural damage raises an `alert` and stops automatic attempts. Unaffected views continue; `/events` announces recovery. Investigate storage before requesting a rebuild. Use `owner` for intake independent of browser startup. View queries may still pause during a large index catch-up.

On Unix, send `SIGHUP` to the running server PID to rebuild, or stop the server and run `rebuild`. A new catalog, lexical index and names are built together. The candidate catches up to a consistent Archive prefix and is checked before publication. Any later commits are picked up from the coalesced notifications. Watch `/status` for `rebuilding`, `rebuild_failed` and a changed `epoch`; restart old searches after a switch. Reserve space for the additional generation. Previous and abandoned generations are not automatically removed. When trying a newer development build with a different catalog schema, use `rebuild` before browsing. Never edit the authoritative database.

### Chat generation space

With the owner stopped, `generations` reports the number of distinct chat generation directories (pairing Catalog and message search by epoch), incomplete pairs, unknown entries, the pointer epoch and file sizes for `active` and `other`. Logical lengths and allocated file blocks are different; shared blocks need not be exclusive. This is a layout survey, not verification. It skips links and unknown subtrees, does not open a view or delete anything, and does not include article indexes. Normal Archive open may still replay interrupted installations.

Use `rebuild --max-generations N` or start `owner` / `serve` with `--max-generations N` to refuse another explicit chat rebuild (including SIGHUP) when the count is already at N. This optional cap includes incomplete generations. It is not a cleanup command and does not limit initial view creation. A refused rebuild leaves the previous pointer intact. Rebuild space admission estimates the larger of 64 MiB and 1.5 times the active logical size. Reserve more for growth, large replays and index merges. Non-current generations are not necessarily safe to remove.

## Ledger exports

Review `ledger` before exporting. `ledger-export csv` writes confirmed settlements only, with exact amounts, identifiers, refund links and observation references. Import free text as text, not spreadsheet formulas. `ledger-export beancount` writes account openings and checked journal entries; it is not a price or cost-lot history. Both write sensitive plaintext to stdout and validate in memory before output. Use a new destination, check the exit status and retain the original archive separately.

## Recovery

`backup DEST` creates a plaintext snapshot in an empty directory with `facts.sqlite`, `objects/<first-two-hex>/<digest>` and a final `manifest.json`. Stop the local owner before taking this offline copy. Bundle format `wx-archive-bundle-6` includes a unique `manifest_id`, `created_at_ms`, `source_incarnation`, database size and digest, `complete` and a snapshot `inventory`. `backup` prints these coordinates with the inventory fields at top level. `cut` is the last fact sequence, `coverage_revision` the latest coverage fact sequence (zero if absent), and `object_revision` the count of distinct published originals. A late original advances only the latter. It does not track subsequent damage.

SQLite application ID is `0x57584442`, schema version 6. Read `identity`, `facts` (ascending `seq`, original line in `raw`), `source_bindings`, `object_revisions`, `blob_identities`, `blob_publications`, `local_copies`, `maintenance`, `resource_declarations` and `resource_bindings`; no derived views are needed. [The independent reader](../tools/read_bundle.py) requires only Python and SQLite with STRICT table support. It checks the snapshot and original bytes before emitting JSONL. Use `--require-complete` to refuse salvage bundles. A digest verifies content, not who made a bundle.

Both snapshot profiles omit the local store marker and reset all copy generations and versions to 1 and all maintenance counters and timestamps to 0. Both Rust and Python reject nonportable state. Restore binds a fresh marker to the new incarnation. Keep the original archive or recovery point intact: earlier development formats are not accepted.

`backup` may successfully save a salvage copy with `complete: false` and either `missing` or `resource_gaps` populated. A previously published but damaged or missing file still fails backup rather than publishing a new manifest. `verify-bundle BUNDLE` checks the manifest, database, facts and objects without rebuilding views, prints the checked coordinates and exits nonzero for missing references or unresolved resource gaps. The encrypted wrapper also requires a complete bundle and reports its manifest identity. Completeness means closure of declared object references, **not** source coverage, independent protection, business correctness or a restore drill. Do not discard an earlier verified copy.

Use only a trusted local bundle. `verify-restore BUNDLE` performs a restore and rebuild in temporary space. `restore BUNDLE --root NEW` requires an empty destination with an existing parent. It preserves the archive UID and creates a new incarnation. A declared missing reference yields a non-success CLI status; even an incomplete recovered cut can be retained on disk. A successful byte restore is not proof of completeness of unobserved sources. Reserve space for another database, the original objects and the rebuilt views. Do not replace the last independent copy.

For encrypted copies, install `age` and use a private, encrypted scratch directory with room for the plaintext bundle. Keep the corresponding recovery material separate from the backup. The wrapper uses the external `age` command, streams a tar archive into encryption, refuses an existing output, and authenticates the encrypted stream before restoring files. No upload or key storage is performed.

```sh
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH backup COPY.tar.age --root ARCHIVE --recipient PUBLIC_RECIPIENT
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH verify COPY.tar.age --identity IDENTITY_FILE
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH restore COPY.tar.age --identity IDENTITY_FILE --root EMPTY_DESTINATION
```

Only run the scratch workflow under an owner account on trusted storage. An abrupt interruption can leave a scratch directory; inspect and remove only that run's temporary files. Schedule independent copies, verify them on a different host, and keep a record of the most recent successfully restored cut.

## Encrypted incremental repository

`wx-protected-2` is a separate, strict repository profile, not a tar archive or an in-place upgrade. It uses Archive 6, Journal 6, Catalog 2 and the existing delivery protocol unchanged. A recovery point names a full SQLite snapshot and the entire object membership at that cut, not a delta against another root. No cache, previous point, original application, network, or running source is needed for verification. The ordinary `backup` command still creates a plaintext, potentially incomplete bundle; the tar.age wrapper above is a separate single-copy option.

### Operator workflow

Use a private, trusted local filesystem with atomic no-clobber creation and directory sync. Separate the primary archive, repository and identity file. Put `TMPDIR` on private encrypted scratch storage outside the repository and archive before starting the CLI or server. Allow space for a plaintext SQLite snapshot, a segment index, an encoded document and, for a restore or drill, a full new archive and rebuilt views. The `diff-points` command needs two database snapshots. Interrupted jobs can leave temporary data; investigate it, never sweep the repository by filename.

Use a **dedicated native X25519 age identity** (one unencrypted identity line with optional comments, e.g. the output of `age-keygen`). Keep an independent offline recovery copy and restrict access. The writer needs the private identity to verify reuse; this is not a public-recipient-only workflow. The Rust binary implements age and Zstd directly. Never pass the actual secret on a command line or store it in the repository. Losing it loses the ability to recover every point using it. Keep the externally trusted `point` from each successful report in a separate, protected record. It is the lowercase SHA-256 of the encrypted root, **not** its internal UUID, the fact sequence or a date. The repository does not authenticate who chose a point and does not prevent rollback to an older valid point.

```sh
wx-db --root ARCHIVE protect REPOSITORY --identity IDENTITY_FILE
wx-db verify-point REPOSITORY POINT --identity IDENTITY_FILE
wx-db diff-points REPOSITORY BEFORE AFTER --identity IDENTITY_FILE
wx-db --root EMPTY restore-point REPOSITORY POINT --identity IDENTITY_FILE
wx-db drill-point REPOSITORY POINT --identity IDENTITY_FILE --domain TEST_HOST --valid-seconds 86400
python3 -I -B tools/read_repository.py REPOSITORY POINT --identity IDENTITY_FILE --work-dir SCRATCH > PRIVATE.jsonl
```

For online intake, configure both paths at owner startup. In a second terminal use the same root and `protect --live` **without** either path:

```sh
wx-db --root ARCHIVE serve --protection-repo REPOSITORY --protection-identity IDENTITY_FILE
wx-db --root ARCHIVE protect --live
```

The optional `protect.sock` has mode 0600 inside the private archive. It accepts only a fixed strict or salvage trigger, not paths, and is disabled for room-restricted serving. A dedicated worker holds a clone of the owner lock and takes a SQLite WAL read snapshot solely for the database copy. New facts and first publications can continue. Explicit replacement of existing originals is fenced for the protection pass. This is a coarse single-store guard, not a durable multi-volume lease. A busy or incomplete installation can require a retry. Disconnecting a triggering client does not cancel a running job. A long database snapshot can grow the WAL. No periodic backup scheduler, remote upload or automatic deletion is configured.

### What is guaranteed

The default `protect` publishes only a strict point with closed historical declarations, no quarantine or unresolved installs, a checked database and verified stored originals. There is no automatic downgrade. Valid transport prefixes are not recovery members. Missing or corrupt encrypted files fail verification; a damaged member is never silently overwritten. An interrupted attempt may leave unreferenced encrypted members but cannot replace an earlier root. Objects can be shared by multiple points; losing one file can affect several points. Keep multiple independently managed copies. An unchanged original need not be read from the primary when a fully verified repository copy already exists. Use `custody` for source-byte integrity.

`new_objects` and `new_logical_bytes` count newly stored **originals** only. Changed SQLite snapshots are copied in full. Existing encrypted members are read and verified again; incremental writes do not imply constant-time execution or incremental reads. `diff-points` fully verifies both points before comparing raw evidence by observation UID and bytes, and published originals by content key and length. Reported UID conflicts are separate from additions/removals. Equality does not establish that all source data was observed.

`restore-point` verifies each object before activating a new root, preserves the archive UID, assigns a fresh incarnation and resets local copy generations and health versions. The CLI rebuilds Catalog and Tantivy after activation. `drill-point` performs a separate temporary restore, checks projection cuts and document counts, opens the archived owner HTML representations and rebuilds the separate article index (`indexed_articles`, `excluded_articles`). Review unresolved, skipped and resource-gap counts. The domain label and expiry (1–31,536,000 seconds) are provided by the operator; the report is not a signed independent-copy attestation, a guarantee of future availability or authorization to reclaim anything.

### Encrypted salvage points

When historical gaps prevent a strict backup, preserve newer facts without pretending the gaps are closed. The explicit `wx-salvage-1` profile shares the encrypted repository and reusable members with strict roots. It requires at least one verified discrepancy. It never supersedes a complete point or authorizes reclamation. Keep the last complete pin and record the salvage pin separately. Do not interpret a successful salvage command as an independent-copy receipt.

```sh
wx-db --root ARCHIVE protect REPOSITORY --identity IDENTITY_FILE --salvage
# Alternatively, while the owner with fixed protection paths is up:
wx-db --root ARCHIVE protect --live --salvage
wx-db verify-point REPOSITORY SALVAGE_PIN --identity IDENTITY_FILE --salvage --gap-report NEW_PRIVATE.jsonl
wx-db diff-points REPOSITORY STRICT_PIN SALVAGE_PIN --identity IDENTITY_FILE --after-salvage
wx-db --root EMPTY restore-point REPOSITORY SALVAGE_PIN --identity IDENTITY_FILE --salvage
python3 -I -B tools/read_repository.py REPOSITORY SALVAGE_PIN --identity IDENTITY_FILE --work-dir SCRATCH --salvage > PRIVATE.jsonl
```

Use `--salvage` only for that profile. Without it, verification, restoration and independent export reject incomplete points. `drill-point`, `verify-member` and `repair-from-point` require strict points. A successful explicit salvage verification or restoration returns `profile: salvage`, `complete: false`, `authorizes_reclamation: false` and a `gaps` summary. The independent reader warns on stderr and emits raw facts only after validating every retained member and exception. `--gap-report` creates a **new private plaintext file** only after successful verification. Every JSONL ledger row includes the exact `point` pin and can disclose private identifiers. Keep it outside the repository. Counts use these distinct units:

- `resource_gaps`: discrepancies per observation. Ledger kind `resource` gives observation, owner, slot (null for incomplete inventory) and reason. Two unresolved observations about the same target can produce two records.
- `missing_objects`: distinct declared or bound digests not yet published. Kind `unpublished` lists each hash once. Use the original facts to find each affected occurrence.
- `omitted_publications`: previously published originals in confirmed source quarantine at the frozen cut. Kind `omitted` records revision, digest, length and reason. The original publication row remains; the restored store has a missing copy and a fresh ticket, never the source's authority. Request a new ticket and repair from an eligible strict point or retained copy. Supply unpublished bytes and outstanding bindings separately, then create a new strict point when all obligations close.

A gap is not permission to drop arbitrary bytes. Pending installs, unexplained files, a wrong store, unexpected I/O, malformed facts, unrecorded missing publications or failed member authentication still stop publication or recovery. Run `scrub` or `audit` on the source to distinguish confirmed damage from a transient outage before retrying. Healthy originals must all verify. `object_revision` includes omissions; `verified_objects` does not. For comparisons, specify `--before-salvage` and/or `--after-salvage` exactly on the incomplete sides. `objects_added/removed` describe logical publication history, while `recoverable_added/removed` compare verified content sets by digest and length. Repair can change recoverability at identical fact and object cuts.

### Recorded recovery drills

A normal `drill-point` is read-only with respect to the source. For a durable observation, stop the owner and use the matching archive and source incarnation. The operation performs the drill itself; it does not accept a supplied report. Each recorded drill and each first revocation appends one immutable fact **after** the tested cut. Include those records in subsequent backups. Polling and member checks do not append facts or extend expiry.

```sh
wx-db --root ARCHIVE drill-point REPOSITORY STRICT_PIN --identity IDENTITY_FILE --domain TEST_HOST --valid-seconds 86400 --record
wx-db --root ARCHIVE drill-status DRILL_ID
wx-db --root ARCHIVE verify-member REPOSITORY STRICT_PIN HASH --identity IDENTITY_FILE --drill-id DRILL_ID
wx-db --root ARCHIVE revoke-drill DRILL_ID --reason 'copy withdrawn'
```

The `owner-recovery` producer uses the local incarnation as its generation. Ordinary ingestion cannot create recovery events in this owner namespace. The `recovery_drill` and `recovery_revocation` streams retain reports and terminal withdrawals, not identity keys or repository paths. Use non-sensitive domain labels and reasons. Repeating the same revocation is idempotent; a different reason cannot overwrite it. `current` means only that the recorded strict drill is within its wall-clock interval on this incarnation and has not been revoked. Check the system clock: times before completion report `clock_error`; times at or beyond expiry report `expired`. Restoring the source makes its receipts `historical` or `revoked`, never current. A `--drill-id` member check also requires the external point pin and re-verifies the exact original now. Failure gives no positive result. Revoke suspect records explicitly. By default there is no automatic storage check. The [optional recheck](#scheduled-drill-recheck) below can withdraw a positive runtime observation, not revoke the historical drill. The label is not a verified failure domain, the observation is not a signature, and none of these operations enables deletion or a producer protection receipt.

### Scheduled drill recheck

After recording a strict drill on the matching source, start the standalone owner with the drill ID and an **externally retained** strict point pin. Supply the repository and its existing age identity explicitly. This is optional; none of these options enables `protect --live`, creates a repository or schedules a new backup.

```sh
wx-db --root ARCHIVE owner --watch-drill DRILL_ID --watch-point STRICT_PIN \
  --watch-repo REPOSITORY --watch-identity IDENTITY_FILE --recheck-interval 86400
wx-db --root ARCHIVE owner-status --supervision
```

The owner verifies one named strict point at startup and again after each successful interval (default 86,400 seconds), or checks expiry sooner. It never follows a newly created root. Choose an interval appropriate for the cost of a **full** scan. Verification takes the repository lock, reads the encrypted root, reconstructs the database in private scratch space, checks closure and all originals against the frozen manifest and compares the complete result to the recorded drill. It checks current incarnation, point, validity and revocation on both sides of verification. It does not run another business restore drill. Temporary files require free space outside the archive and repository. A read-only recheck and a live backup share one execution slot per process. Another process holding the repository lock may make a check temporarily inconclusive. Shutdown requests cancellation at verification milestones, not inside every blocking call.

Inspect `drill_recheck.state` on either private status command. `verified` is a time-limited observation after a successful pass, **not continuous detection**. Damage between passes may go unnoticed until the next check. `last_verified_ms`, `last_verified_cut` and `last_verified_originals` describe history only. The previous positive state is not used during `waiting` or `checking`, beyond the next deadline (`stale`), on clock error or after expiry, or across a restart. A newer Archive cut is not covered by an older observation.

`unverified` means no positive result. Check availability, repository contention, key, scratch space and the pinned contents; a transient error alone does not establish damage. Failed checks retry with exponential backoff (initial interval/8 clamped to 1–300 seconds, capped at the configured interval clamped to 30–3,600 seconds). `expired`, `revoked`, `historical`, `clock_error` or `wrong_point` require operator review. Correct configuration or record a new drill as appropriate; never substitute an untrusted pin. Verification cannot extend expiry, overwrite a damaged member, change a recorded drill or authorize cleanup. `independent_domain_verified` and `authorizes_reclamation` remain false, even when the full point verifies.

### Independent format

- `roots/POINT.age` decrypts to a JSON object (≤16 KiB) containing format, manifest UUID, creation time in Unix milliseconds, account, archive UID, source incarnation, fact cut, coverage and object revisions, resource position count, segment size, and database and index references. The `repository` marker binds a writer to its identity; it is not required for recovery.
- Every reference contains an opaque 64-hex `id`, plaintext `hash` and `bytes`, and a `cipher` object with the encrypted hash and length. Resolve only `data/ID[0:2]/ID[2:4]/ID.age` (the filename uses the full ID). Member IDs are HMAC-SHA-256 locators scoped by kind and archive; independent recovery follows references and does not derive IDs. The encrypted files and roots use binary age v1. File counts, sizes, timing and reuse remain observable.
- Database plaintext is SQLite. Index plaintext is JSONL, one reference per segment. Segment plaintext is JSONL with strictly consecutive `revision`, original `hash` and `bytes`, `codec` and a `stored` reference. Each record including LF is ≤1,024 bytes. Groups contain 8,192 entries except the final nonempty group. Zero originals means an empty index. Each full group is reusable by checked content, not ordinal. Each partial tail is frozen. Every publication is compared with the database in revision order.
- Only salvage roots use `format: wx-salvage-1` and the additional nonempty `gaps` counts. Recompute them from the authenticated snapshot. Frozen quarantine tickets must equal `omitted:` followed by the decimal local blob ID, not an active ticket. For each such row the corresponding segment entry has exactly `revision`, `hash`, `bytes`, `omitted` (the matching `missing` or `damaged` reason) instead of `codec` and `stored`. A reader cannot omit a healthy publication or silently convert a failed read into an exception. Strict roots have no `gaps` field and no omissions.
- `raw` preserves the original bytes. Eligible HTML and structured documents of at least 1 KiB may instead use `zstd` (one independent level-6 frame, no dictionary, chosen only when smaller). Check both stored bytes and decoded logical content. The primary store and media Range reads remain raw.
- The [independent repository reader](../tools/read_repository.py) uses the [shared snapshot checks](../tools/read_bundle.py), Python with SQLite STRICT support and the `age` and `zstd` executables. It verifies all members before emitting the exact unredacted JSONL. JSONL does not contain original files and is not itself a recovery point. The reader does not need a Rust binary or prior catalog.
