# Current development format and recovery

This is the implemented subset, not a promise of backward compatibility. Use a private local filesystem. Treat archives, exports, queues, web content, search indexes and backups as sensitive. All command examples assume the release binary is on `PATH` or use the explicit binary path. Do not import untrusted commands, assertions or archives. The CLI and its local view assume a single trusted owner.

## Observations

A direct import is UTF-8 JSONL with one object per line. The exact line bytes excluding LF or CRLF are preserved. Blank lines are ignored. At most 16 MiB per fact; the CLI commits up to 512 rows or 32 MiB at a time. A failed batch rolls back, not earlier successful batches. Repeat the same bytes for a retry. A duplicate UID with different bytes or a conflicting version at a physical coordinate fails the batch. The sample is [demo.jsonl](../tests/fixtures/demo.jsonl).

| Field | Meaning |
|---|---|
| `uid` | Globally unique observation ID within the account, retained across retries |
| `account` | Account label exactly as passed to `init` |
| `producer`, `generation`, `stream`, `record` | Producer identity, data generation, record class and stable producer-local record key. Include the table namespace in the key if needed. Never recycle these coordinates. |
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
| `derivation` | `hash`, `model`, `kind` (`ocr`, `voice` or `file`), `text`, optional `segments` with `start_ms`, `end_ms`, `text`. Use the same record key with a higher version to replace a selected interpretation. No live model invocation. |
| `statement` | `hash` of the original object, normally created by `import-csv`. The ledger reads each distinct file once, with a 64 MiB per-file interpretation budget. |
| `ledger_decision` | A revision command with optional `supersedes` and an `op` object. Use a fresh UID for each operation. See the [round-trip test](../tests/finance.rs) and [typed decision schema](../src/ledger/model.rs). |

Unsupported record types are not discarded. `issues` reports unrecognized or invalid interpretations; originals remain in `export`. Never equate the consumed sequence with coverage. The present accepted input contract is caller-supplied facts, not arbitrary application databases.

## Journal transport

The optional producer journal consumes snapshot rows containing only `generation`, `stream`, `record` and object `payload`. It compares the serialized JSON value, not file formatting. In contrast, direct `import` preserves envelope bytes. Do not alternate the two methods for the same physical records. Use one producer and a single ordered sender per journal directory, separate from the archive. A sender can use an existing trusted encrypted transport (such as an owner-managed SSH channel) for stdin/stdout. No background network service or credentials are required.

1. `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE observe SNAPSHOT.jsonl` records changed states; it does not infer the generation from a filename. A snapshot is a set of individually committed rows. A disappearance is not a deletion.
2. `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE batch` writes one ordered batch. Stop when output is empty. Do not edit the batch. Feed it to `wx-db --root ARCHIVE receive` on the destination. The receiver must own the archive exclusively; stop its local browser first.
3. Feed the receiver's intact JSON response to `wx-db --root QUEUE producer --account ACCOUNT --producer DEVICE confirm --destination ARCHIVE_UID --incarnation INSTANCE_UID`. Pin the two values separately from the destination's initialization or status output. Never accept a receipt from an untrusted party. Repeat from the batch step on a lost response. Confirm only after successful receipt, not after writing to a pipe.
4. Use `producer ... status` for backlog and gaps. After a verified restore the archive UID survives but the runtime incarnation changes. Before resuming use `producer ... reoffer --destination ARCHIVE_UID --incarnation NEW_INSTANCE_UID` to resend retained items; the receiver deduplicates. Review missing ranges separately. CLI confirmation does not purge source data or compact journal payloads. Media bytes are not transported by `batch`; supply them separately via `put` and verify them with `audit`.

## Recovery

`backup DEST` creates a plaintext snapshot in an empty directory with `facts.sqlite`, `objects/<first-two-hex>/<digest>` and a final `manifest.json`. The manifest includes the SQLite object's size and digest and the inventory at the snapshot cut, including known missing references. SQLite uses application ID `0x57584442` and schema version 2. Read `identity`, `facts` (in ascending `seq`, `raw` is the original line) and `objects`; projection/index files are unnecessary. [The independent reader](../tools/read_bundle.py) requires only Python and SQLite with STRICT table support. A digest verifies content, not who made a bundle.

Use only a trusted local bundle. `verify-restore BUNDLE` performs a restore and rebuild in temporary space. `restore BUNDLE --root NEW` requires an empty destination with an existing parent. It preserves the archive UID and creates a new incarnation. A declared missing reference yields a non-success CLI status; even an incomplete recovered cut can be retained on disk. A successful byte restore is not proof of completeness of unobserved sources. Reserve space for another database, the original objects and the rebuilt views. Do not replace the last independent copy.

For encrypted copies, install `age` and use a private, encrypted scratch directory with room for the plaintext bundle. Keep the corresponding recovery material separate from the backup. The wrapper uses the external `age` command, streams a tar archive into encryption, refuses an existing output, and authenticates the encrypted stream before restoring files. No upload or key storage is performed.

```sh
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH backup COPY.tar.age --root ARCHIVE --recipient PUBLIC_RECIPIENT
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH verify COPY.tar.age --identity IDENTITY_FILE
python3 -I tools/encrypted_backup.py --binary target/release/wx-db --work-dir SCRATCH restore COPY.tar.age --identity IDENTITY_FILE --root EMPTY_DESTINATION
```

Only run the scratch workflow under an owner account on trusted storage. An abrupt interruption can leave a scratch directory; inspect and remove only that run's temporary files. Schedule independent copies, verify them on a different host, and keep a record of the most recent successfully restored cut.
