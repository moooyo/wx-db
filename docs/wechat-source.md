# WeChat 4.2.1 Read-Only Capture & Decryption

**Companion to [ARCHITECTURE.md](../ARCHITECTURE.md) · macOS Apple Silicon (`arm64`)**

This document specifies the read-only macOS collector (`crates/wx-collector/src/wechat/`). It preserves the verified on-disk layout and cryptographic parameters observed on live macOS WeChat `4.2.1` while keeping the collector **stateless, zero-temp-file, and strictly read-only**.

---

## 1. Security & Operational Boundaries

- **Read-only local access:** `wx-db` never opens live WeChat databases for writing, never modifies files inside WeChat's container, and never speaks WeChat's network protocol.
- **User-supplied key only:** `wx-db` does not embed SIP-disabling or LLDB key-extraction flows. The owner stores their 32-byte raw SQLCipher key (64 hex characters) once via `wx-db wechat key-set --account <name>`, backed by macOS Keychain.
- **Zero temporary plaintext database copies:** encrypted `.db`/`.db-wal` shards are opened directly read-only via a custom `sqlite3_vfs` (`crates/wx-sqlcipher-vfs`) with on-demand page decryption and a bounded `<= 1 MiB` LRU page cache, or read directly in RAM via `WalDbReader` for real-time B-tree WAL tailing. There are zero APFS clones and zero decrypted temp files written to disk.
- **Zero C SQLCipher build:** page decryption, WAL frame overlay, and media decoding are implemented in pure Rust (`aes`, `cbc`, `pbkdf2`, `hmac`, `sha2`, `md-5`, `zstd`); only the thin read-only `sqlite3_vfs` shim lives in `crates/wx-sqlcipher-vfs`.

---

## 2. Verified macOS WeChat 4.2.1 On-Disk Layout

Root directory:
`~/Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files/<wxid>_<suffix>/`

### Encrypted SQLite WAL Databases (`db_storage/`)
- `message/message_*.db` — primary private and group chat shards (`Msg_<md5(talker)>` tables).
- `message/biz_message_*.db` — official-account pushes, service notifications, and WeChat Pay vouchers (`gh_3dfda90e39d6`, `notifymessage`). Must be scanned alongside `message_*.db`.
- `message/media_*.db` — embedded voice blobs (`VoiceInfo(chat_name_id, svr_id, voice_data)` in SILK format).
- `message/message_resource.db` — resource metadata (`MessageResourceInfo.packed_info`, marker `\x12\x22\x0a\x20`).
- `contact/contact.db` — `contact(username, alias, remark, nick_name, description, extra_buffer)` and `chat_room(username, owner, ext_buffer)` (protobuf `RoomDataProto`: repeated `tag 1 { tag 1: user_name, tag 2: display_name }`).
- `session/session.db` — `SessionTable(username, sort_timestamp, summary, ...)` (`summary` may be Zstd-compressed).
- `head_image/head_image.db` — avatar image blobs.
- `hardlink/hardlink.db` — physical file mapping (`{image|video|file}_hardlink_info_v3/v4` joined with `dir2id`).

### Media Directories (`msg/`)
- **Images:** `msg/attach/<talker_md5>/<YYYY-MM>/Img/` — encrypted `.dat` files (`<hash>_t.dat` thumbnail, `<hash>.dat` preview, `<hash>_h.dat` HD original).
- **Forwarded nested media:** `msg/attach/<talker_md5>/<YYYY-MM>/Rec/<rec_hash>/` — `Img/<n>_t`, `Img/<n>`, and `Dat/<n>` (no `.dat` extension).
- **Videos:** `msg/video/<YYYY-MM>/` — plaintext `<hash>_thumb.jpg` and `.mp4`.
- **Files:** `msg/file/` — downloaded chat attachments.

---

## 3. Stateless Page & Two-Phase WAL Decryption

### Cryptographic Parameters (WeChat 4.1.7+ / 4.2.1)
- `page_size = 4096`, `salt_size = 16` (first 16 bytes of page 0, unique per `.db`), `iv_size = 16`, `hmac_size = 64` (SHA-512), `reserve = 80` (`IV || HMAC` at end of every page), `kdf_iter = 256_000`.
- **Key derivation (cached per 16-byte `salt` in Keychain/local cache so 256k PBKDF2 runs only once per DB file):**
  - `enc_key = PBKDF2-HMAC-SHA512(raw_key_32B, salt_16B, 256_000)` (32 bytes)
  - `mac_key = PBKDF2-HMAC-SHA512(enc_key, salt XOR 0x3a, 2)` (32 bytes)
- **Page verification & decryption:**
  - `offset = 16` on page 0, `0` on all other pages.
  - Verify `HMAC-SHA512(mac_key, page[offset..4096-80+16] || (page_num_0 + 1).to_le_bytes()) == page[4096-64..4096]`.
  - Decrypt `page[offset..4096-80]` with `AES-256-CBC (NoPadding)`.
  - Prepend `b"SQLite format 3\0"` on page 0; retain trailing 80-byte reserve.
- **Two-phase in-memory WAL overlay:**
  - WAL header is 32 bytes (magic `0x377f0682/83`, `salt1`, `salt2`), followed by `24B frame header + 4096B encrypted page` frames.
  - Phase 1 scans frames matching `(salt1, salt2)` with cumulative WAL checksum verification to locate the last frame with `commit_size > 0` (excluding uncommitted partial transactions) and records a `page_num -> wal_offset` map in memory.
  - Phase 2 serves SQLite page reads on demand through `crates/wx-sqlcipher-vfs` (or directly in `WalDbReader` during real-time `wechat watch`), preferring the latest committed WAL frame offset over the main `.db` file and decrypting each requested page into the bounded `<= 1 MiB` per-connection LRU cache.

### Fast-Skip Execution
1. Compare `(mtime, size)` of each WeChat `.db` and `.db-wal` against `state.json`. Unchanged shards are skipped with zero I/O.
2. For changed shards only, open the `.db` + `-wal` pair strictly read-only via `open_decrypted_db_ro` (`crates/wx-sqlcipher-vfs`, reusing `DerivedKeyCache` so 256k PBKDF2 runs once per salt), scan incrementally with zero temp files and zero full-table RAM hydration, and automatically retry up to 3 times on transient concurrent WeChat WAL checkpoint tears.

---

## 4. Four-Way Incremental Extraction

1. **Contacts & `md5(talker)` reverse map:** scan `contact.db`, `session.db`, and `head_image.db` to emit `contacts` / `contact_aliases` updates and build the `md5(username) -> username` table needed to resolve `Msg_<md5>` shard tables (falling back to `unknown:<md5>` if an orphaned table has no contact entry).
2. **Messages (`message_*.db` + `biz_message_*.db`):**
   - Track `(last_sort_seq, last_local_id)` per `(shard, table)` in `state.json`.
   - Scan all rows with `sort_seq > last_sort_seq`, **plus a 10-minute / last-50-row hot lookback window** to catch recent message recalls and `server_id` backfills (deduplicated idempotently by Linux monotonic upsert).
   - Decompress Zstd content when `WCDB_CT_message_content == 4` or magic `28 B5 2F FD` is detected; split group `sender` from `<wxid>:\n` prefix.
   - Normalize message keys: `srv:<room>:<server_id>` when `server_id > 0`; otherwise `loc:<source_batch>:<room>:<local_id>` (increment `source_batch` only when reinstalling WeChat or switching Macs). Always emit `source_key = '<source_batch>:<room>:<local_id>'` and defer emitting brand-new `server_id == 0` rows (< 60 s old) by one tick so almost all messages arrive with `server_id` already populated; any late `server_id` backfill upgrades the existing `loc:` row in place via `source_key` without creating a duplicate.
   - Extract core message types (`1` text, `3` image, `34` voice, `43` video, `47` sticker, `10000`/`10002` recall notices via `<revokemsg><newmsgid>`, `49` quotes `sub_type=57`, recursive forwarded records `sub_type=19`, official-account pushes & shared article cards `sub_type=5`, and raw payment/transfer XML `sub_type=2000/2001/2003`). Unknown types are never dropped — their full payload stays in `raw_json`.
3. **Voice (`media_*.db`):** fetch `VoiceInfo.voice_data` (SILK bytes) by `svr_id` and bind to the voice message's `main` attachment slot.
4. **Media path resolution:** extract 32-char media MD5 from `packed_info_data` protobuf (`image`: tag `3 -> 4`; `video`: tag `4 -> 8`) or `message_resource.db`, then resolve via `hardlink.db` (preferring `_h.dat` → `<hash>.dat` → `<hash>_t.dat`).

---

## 5. Pure-Rust Media Decoding & Upgrade Tracking

Decoded standard bytes (not proprietary `.dat` wrappers) are hashed with SHA-256 and placed into `staged/<xx>/<sha256>` so files remain readable ten years later by ordinary tools:

| Source Format | Pure-Rust Decode Rule | Archived Form |
|---|---|---|
| Plain XOR `.dat` | Derive 1-byte XOR key from image header magic (`JPG`/`PNG`/`GIF`/`WebP`/`TIFF`/`WXGF`). | Standard image |
| V1 `.dat` (`07 08 V1 08 07`) | 15B header (`6B magic + 4B le aes_size + 4B le xor_size + 1B pad`); AES-128-ECB (PKCS7) head with key `cfcd208495d565ef` (`md5("0")[:16]`) + raw middle + 1B XOR tail (auto-detected via `_t.dat` JPEG `FF D9` majority vote). | Standard image |
| V2 `.dat` (`07 08 V2 08 07`) | Same layout as V1 with per-account AES-128-ECB key `md5(format!("{uin}{wxid}")).hex()[..16]`, reading `last_uin=<base64>` from `Documents/app_data/radium/ilink/<hash>/kvcomm/config.ini`. | Standard image |
| `WXGF` | Extract embedded JPG/PNG inside first 4 KB if present; otherwise store raw HEVC bitstream and transcode lazily to WebP on Linux. | Standard image or raw HEVC + lazy WebP |
| Video / Channels video | Plain `.mp4` + `_thumb.jpg`; for Channels encrypted video, XOR first 128 KB with `ISAAC64(seed)` keystream and keep remaining plaintext MP4. | Standard MP4 + JPG |
| Voice (`media_*.db`) | Store raw SILK bytes in `objects/`; transcode lazily to Opus on Linux for browser playback. | Raw SILK + lazy Opus |
| Forwarded (`Rec/`) | Same `.dat` decoders applied to extensionless `Img/<n>[_t]` and `Dat/<n>` files. | Standard image / original file |

**Missing / Thumbnail → Original Auto-Upgrade:** WeChat often commits a message row slightly before writing its `_t.dat` thumbnail or `.mp4` to `msg/`. Whenever an attachment is first captured with `quality IN ('none', 'thumb')`, record `(msg_key, slot, candidate_paths, expires_at)` in `state.json` (30-day window). Subsequent `launchd` ticks run a cheap `stat` check; as soon as the thumbnail or full original appears on disk, the collector decodes and syncs it, monotonically upgrading `message_attachments.quality` (`none -> thumb -> original`).

---

## 6. Schema-Change Guard & Diagnostics

- **Fail safe on WeChat upgrades:** if a decrypted database fails `PRAGMA quick_check` or lacks expected core columns, the collector aborts **without advancing cursors** and exits non-zero so the wrapper triggers a webhook alert.
- **`wx-db wechat doctor`:** read-only diagnostic command that verifies Keychain key validity, shard decryption, V2 XOR key detection, and sample message/media resolution without writing to the archive.
- **Payment XML note (for optional `wx-ledger`):** WeChat Pay vouchers (`gh_3dfda90e39d6`), service notifications (`notifymessage`), and P2P transfers (`sub_type=2000`, deduped by `<transferid>`) are captured verbatim in `messages.raw_json`. Because offline mobile payments are absent from Mac WeChat, mobile-exported official billing CSVs are imported via `wx-db import-csv` into `statements`.
