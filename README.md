# wx-db

A local-first personal archive and searchable catalog. This greenfield Rust implementation is for **fresh, owner-controlled archives**. Do not use it as the only copy of personal data. The prototype's commands, databases and deployment units are not supported. This build reads explicitly provided JSONL, statement CSV and object files. It does not discover, open or modify live WeChat accounts.

[Architecture review](ARCHITECTURE.md) · [Open decisions](ARCHITECTURE.md#9-decisions-still-open) · [Delivery plan](docs/personal-archive.md#delivery-order) · [Implemented behavior](docs/current-format.md)

## Try a complete synthetic archive

```sh
cargo build --release --locked
bin=target/release/wx-db
work=$(mktemp -d)
"$bin" --root "$work/source" init --account sample
"$bin" --root "$work/source" import tests/fixtures/demo.jsonl
"$bin" --root "$work/source" search 'iPhone手'
"$bin" --root "$work/source" names zhangming
"$bin" --root "$work/source" coverage
"$bin" --root "$work/source" backup "$work/bundle"
"$bin" --root "$work/source" verify-bundle "$work/bundle"
python3 -I tools/read_bundle.py --require-complete "$work/bundle"
"$bin" --root "$work/source" verify-restore "$work/bundle"
"$bin" --root "$work/restored" restore "$work/bundle"
"$bin" --root "$work/restored" serve
```

Open `http://127.0.0.1:8787/` on the same trusted, single-user computer. Stop with Ctrl-C. The local UI is read-only, **not authenticated** and never intended for port forwarding or shared hosts. It holds exclusive ownership until stopped. The example writes only to the new temporary directory; retain or remove that directory as appropriate.

- `import` accepts raw [fact envelopes](docs/current-format.md) and commits bounded, independently retryable batches. `sync` advances views. `status` catches up the catalog and `issues` reports pending or unsupported facts. `rebuild` creates a new generation and keeps the previous one on disk. Use [generations and --max-generations](docs/current-format.md#chat-generation-space) to inspect and cap explicit chat rebuilds. `audit` verifies archived objects and reports missing declarations. `audit-room ROOM` independently replays the room from raw facts to check its projection and dependency indexes.
- [Independent receiver](docs/current-format.md#independent-archive-owner): run `owner` for private live delivery and no HTTP, or `owner --web-port 8787` for an optional loopback view. `owner-status` reports the writer PID, durable cut, independent view progress, space pressure and [reader load and WAL backlog](docs/current-format.md#bounded-reads-and-wal-progress). Check [online protection history](docs/current-format.md#online-protection-health) independently of listener availability. Use a short, private archive path. Use `receive-stream --live` with a running receiver.
- [Owner supervision](docs/current-format.md#owner-supervision): if the writer is slow, `owner-status --supervision` can report stalls without waiting for a writer reply. It does not confirm durable intake. Optionally [recheck one pinned drill](docs/current-format.md#scheduled-drill-recheck) without granting backup writes or cleanup rights.
- `serve --inbox DIR` or `owner --inbox DIR` watches an existing, trusted directory outside the archive for immutable JSONL inputs. Write each file under a temporary name and atomically rename it to a **new** `.jsonl` name. Rejected files remain for inspection; retries are idempotent. The UI offers a refresh when the view changes. On Unix, send `SIGHUP` to the serving process to stage a rebuild while queries continue.
- `serve --room ROOM` fixes the local reading scope to one conversation, with no inbox or global reports. It is **not** a sharing mechanism. `media HANDLE` lists original availability and recognition choices; the browser supports byte-range playback and timed transcript navigation for supported media.
- [Offline push intake](docs/current-format.md#offline-push-intake) preserves supplied XML in the producer journal. Inspect a file with `parse-push` or an archived observation with `push-items`. No subscription manager, live access or page retrieval is involved.
- [Offline HTML captures](docs/current-format.md#offline-html-captures) accept an owner-saved page and optional push position. Use [import-html --mhtml](docs/current-format.md#saved-mhtml-pages) for a supported browser snapshot, its original container and exactly matched illustrations. Inspect preserved document JSON and per-image gaps with `read-capture`; `article-history` keeps separate captures and editorial order. Use `article-search` to browse selected versions, or open **Articles** in the unrestricted local browser. The reader never retrieves missing images online.
- [Resumable verification](docs/current-format.md#resumable-verification): `scrub` checks one batch; `serve --scrub-interval 300` opts into periodic checks. `status` reports the store marker, frozen range, progress, faults and quarantine. No automatic replacement or deletion.
- [Custody and explicit repair](docs/current-format.md#custody-and-explicit-repair) checks both registered originals and unregistered files. A current repair ticket lets a verified retained copy repair damage without reissuing past receipts. [Selective point recovery](docs/current-format.md#selective-point-recovery) can check and repair a single original even when another encrypted original is unavailable.
- [Resource inventory](docs/current-format.md#resource-inventory) distinguishes expected keys, verified bytes and unresolved positions. Use `audit` or `verify-bundle` to check historical resource gaps, not just the current chat view.
- [Resumable delivery](docs/current-format.md#resumable-delivery) uses `producer … stage` and `producer … push` with an explicit transport such as SSH. Use `--follow` for continuous delivery. Use `owner` to keep reception independent of the browser. `serve --delivery` is also available for interactive browsing. Neither provides an HTTP write route.
- [Producer capacity](docs/current-format.md#producer-capacity): `producer … status --forecast` estimates logical budget runway. `producer … budget` changes explicit limits without dropping retained content. Journal 6 refuses earlier queues; keep the matching binary and its staged data.
- `producer … audit` checks counters, queued obligations and retained bytes. Use `producer … rejections` for permanent fact conflicts, `producer … failures` for deferred media and `producer … requeue UID` only after reviewing a conflict. Neither a primary receipt nor a local backup triggers automatic deletion.
- `push` delivers source ranges independently of new messages. Check `pending_coverage` and `rejected_coverage` on the producer. Archive `coverage` reports received declarations and gaps in imported media and search. A complete scan is not a delivery receipt or proof of full source coverage. See [inventory and capture policy](docs/current-format.md#inventory-and-capture-policy).
- `search` supports `--room`, `--sender`, `--kind`, `--has-image`, `--same-image`, `--after`, `--before`, `--exclude`, `--limit`, `--cursor` and `--relevance`. Chronological continuations expire when the query or index changes. Use `context HANDLE` to navigate. `names TEXT --suggest` explicitly requests a contact spelling alternative on a miss. `suggest TEXT --pairs FILE` reads a JSON array of approved Han phrase pairs.
- `import-csv FILE` preserves an original UTF-8 statement; `ledger` parses it and outputs a JSON report. Totals are separated by currency. Review unresolved candidates, control differences and parse issues before using `ledger-export csv` or `ledger-export beancount`. This is not certified accounting software.
- `put FILE` stores original bytes, `object HASH` streams them to stdout. `export` emits unredacted JSONL, **not** a backup. `backup` makes a **plaintext** bundle. Check `complete` and keep its `manifest_id`; the fact cut alone does not identify which originals are present. Use [the age wrapper and recovery instructions](docs/current-format.md#recovery) for an encrypted copy.
- [Encrypted incremental repository](docs/current-format.md#encrypted-incremental-repository): `protect` publishes a strict, logically full point and reuses verified immutable objects. Keep its `point` identifier separately. `verify-point`, `diff-points`, `restore-point` and `drill-point` work without the source archive. An optional owner-local socket enables `protect --live` without an HTTP write route.
- [Encrypted salvage](docs/current-format.md#encrypted-salvage-points): a missing illustration need not leave new messages unprotected. Explicit `protect --salvage` and `protect --live --salvage` preserve available originals and the exact outstanding obligations. A salvage point is never a strict point; retain the last independently verified complete backup.
- [Drill history](docs/current-format.md#recorded-recovery-drills): `drill-point --record` on the source, `drill-status`, `verify-member --drill-id` and `revoke-drill` track what was tested. This is not proof of independent storage or permission to delete data.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
RUSTFLAGS='-D warnings' cargo test --workspace --locked
cargo build --release --locked
python3 -I -B tools/verify_release.py target/release/wx-db
python3 -I -B tools/verify_views.py target/release/wx-db
# Includes two real-time checkpoint intervals (about one minute):
python3 -I -B tools/verify_readers.py target/release/wx-db --wal
python3 -I -B tools/verify_delivery.py target/release/wx-db
# Also requires age, age-keygen and zstd in PATH:
python3 -I -B tools/verify_protection.py target/release/wx-db
python3 -I -B tools/verify_owner.py target/release/wx-db
python3 -I -B tools/verify_continuity.py target/release/wx-db
python3 -I -B tools/verify_supervision.py target/release/wx-db
python3 -I -B tools/soak_owner.py target/release/wx-db --seconds 20 --interval 1 --report-every 5
python3 -I -B tools/verify_salvage.py target/release/wx-db
python3 -I -B tools/verify_articles.py target/release/wx-db
# Optional: append --browser /path/to/chromium to the article probe.
# Requires Node and playwright-core resolvable by Node (tested with 1.56.1).
python3 -I -B tools/journal_bench.py target/release/wx-db --drain
python3 -I -B tools/soak.py target/release/wx-db --seconds 12 --interval 1 --restart-every 3 --check-views
cargo run --release --locked --example upload_bench
cargo run --release --locked --example delta_bench -- 100000 30
cargo run --release --locked --example archive_bench -- 100000
cargo run --release --locked --example lexical_bench -- --docs 100000
```

## Architecture and delivery

Start with the [personal archive design](ARCHITECTURE.md), [delivery order](docs/personal-archive.md#delivery-order) and [code removal audit](docs/removal-audit.md). One Mac can queue approved inputs for one Linux archive, or a single machine can import and read locally. The older V2 milestone and operational checklists are reference material, not additional release requirements.

See the [implemented format](docs/current-format.md) and [verification report](docs/v2-progress.md) for what runs today. Live push collection, automatic article fetching and the proposed Restic workflow are not implemented. The earlier prototype research, handoff and deployment guide are historical only.
