//! Authoritative 11-table `archive.db`, single global `write.lock`, `local_state.json`,
//! monotonic upserts, snapshot export, and true deletion (`purge`).
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use fs4::FileExt;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::objects;

pub const SCHEMA_VERSION: i64 = 1;

/// Default minimum blob size (10 KiB) eligible for automatic chat-image OCR and coverage metrics.
pub const DEFAULT_OCR_MIN_BYTES: i64 = 10_240;
const EXTENSIONS_VERSION: i64 = 4;
const STALE_INCOMING_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

const SCHEMA: &str = r#"
CREATE TABLE meta (
    singleton   INTEGER PRIMARY KEY CHECK (singleton = 1),
    archive_uid TEXT NOT NULL,
    account     TEXT NOT NULL,
    schema_ver  INTEGER NOT NULL,
    created_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE blobs (
    sha256                   TEXT PRIMARY KEY,
    bytes                    INTEGER NOT NULL CHECK (bytes >= 0),
    mime                     TEXT,
    media_kind               TEXT,
    status                   TEXT NOT NULL DEFAULT 'missing'
                             CHECK (status IN ('missing', 'present', 'purged')),
    ocr_text                 TEXT,
    transcript_text          TEXT,
    transcript_segments_json TEXT,
    enrich_model             TEXT,
    first_seen_ms            INTEGER NOT NULL,
    purged_ms                INTEGER,
    purge_reason             TEXT
) STRICT;
CREATE INDEX idx_blobs_non_present ON blobs (status) WHERE status != 'present';
CREATE INDEX idx_blobs_present_ge10k ON blobs (sha256)
    WHERE status = 'present' AND bytes >= 10240;
CREATE INDEX idx_blobs_present_ocr_done ON blobs (sha256, bytes)
    WHERE status = 'present' AND ocr_text IS NOT NULL;
CREATE INDEX idx_blobs_present_audio ON blobs (sha256, transcript_text IS NOT NULL)
    WHERE status = 'present' AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL);

CREATE TABLE contacts (
    handle              TEXT PRIMARY KEY,
    kind                TEXT NOT NULL DEFAULT 'person'
                        CHECK (kind IN ('person', 'group', 'biz', 'service')),
    alias_id            TEXT,
    nickname            TEXT,
    remark              TEXT,
    avatar_sha256       TEXT REFERENCES blobs(sha256),
    announcement        TEXT,
    announcement_editor TEXT,
    announcement_ts     INTEGER,
    owner               TEXT,
    signature           TEXT,
    region              TEXT,
    labels_json         TEXT,
    extra_json          TEXT,
    pinned_ts           INTEGER,
    is_hidden           INTEGER NOT NULL DEFAULT 0,
    draft               TEXT,
    raw_json            TEXT,
    updated_ms          INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_contacts_updated_ms ON contacts (updated_ms);
CREATE INDEX idx_contacts_avatar ON contacts (avatar_sha256) WHERE avatar_sha256 IS NOT NULL;

CREATE TABLE room_members (
    room_id      TEXT NOT NULL,
    member_id    TEXT NOT NULL,
    display_name TEXT,
    updated_ms   INTEGER NOT NULL,
    PRIMARY KEY (room_id, member_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_room_members_member ON room_members (member_id);

CREATE TABLE contact_aliases (
    handle        TEXT NOT NULL,
    room_id       TEXT NOT NULL DEFAULT '',
    name          TEXT NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    last_seen_ms  INTEGER NOT NULL,
    PRIMARY KEY (handle, room_id, name)
) STRICT, WITHOUT ROWID;

CREATE TABLE messages (
    id             INTEGER PRIMARY KEY,
    msg_key        TEXT NOT NULL UNIQUE,
    source_key     TEXT,
    room_id        TEXT NOT NULL,
    sender         TEXT NOT NULL,
    server_id      INTEGER,
    msg_type       INTEGER NOT NULL,
    sub_type       INTEGER NOT NULL DEFAULT 0,
    sent_ts        INTEGER NOT NULL,
    sort_seq       INTEGER NOT NULL,
    outgoing       INTEGER NOT NULL DEFAULT 0,
    recalled       INTEGER NOT NULL DEFAULT 0,
    text           TEXT NOT NULL DEFAULT '',
    reply_to_key   TEXT,
    forwarded_json TEXT,
    note           TEXT,
    tags_json      TEXT,
    meta_json      TEXT,
    raw_json       TEXT NOT NULL,
    updated_ms     INTEGER NOT NULL
) STRICT;
CREATE TABLE message_raw (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    raw_zstd   BLOB NOT NULL
) STRICT;
CREATE INDEX idx_messages_timeline ON messages (room_id, sent_ts, sort_seq, id);
CREATE INDEX idx_messages_sender_ts ON messages (sender, sent_ts);
CREATE UNIQUE INDEX idx_messages_source ON messages (source_key) WHERE source_key IS NOT NULL;
CREATE INDEX idx_messages_room_link ON messages (room_id, sent_ts DESC, sort_seq DESC, id DESC, outgoing, sender)
    WHERE msg_type = 49 AND sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135);
CREATE INDEX idx_messages_tags ON messages (tags_json) WHERE tags_json IS NOT NULL AND tags_json != '';

CREATE TABLE room_stats (
    room_id    TEXT PRIMARY KEY,
    msg_count  INTEGER NOT NULL DEFAULT 0,
    last_ts    INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX idx_room_stats_last_ts ON room_stats (last_ts DESC, room_id);
CREATE TRIGGER trg_messages_ai_room_stats AFTER INSERT ON messages BEGIN
    INSERT INTO room_stats (room_id, msg_count, last_ts)
    VALUES (NEW.room_id, 1, NEW.sent_ts)
    ON CONFLICT(room_id) DO UPDATE SET
        msg_count = msg_count + 1,
        last_ts = MAX(last_ts, excluded.last_ts);
END;
CREATE TRIGGER trg_messages_au_room_stats AFTER UPDATE OF sent_ts ON messages
WHEN NEW.sent_ts > OLD.sent_ts BEGIN
    UPDATE room_stats
    SET last_ts = MAX(last_ts, NEW.sent_ts)
    WHERE room_id = NEW.room_id;
END;
CREATE TRIGGER trg_messages_ad_room_stats AFTER DELETE ON messages BEGIN
    UPDATE room_stats
    SET msg_count = MAX(0, msg_count - 1),
        last_ts = COALESCE(
            (SELECT MAX(sent_ts) FROM messages WHERE room_id = OLD.room_id),
            0
        )
    WHERE room_id = OLD.room_id;
    DELETE FROM room_stats WHERE room_id = OLD.room_id AND msg_count <= 0;
END;

CREATE TABLE message_attachments (
    message_id   INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    slot         TEXT NOT NULL,
    role         TEXT NOT NULL,
    quality      TEXT NOT NULL DEFAULT 'none'
                 CHECK (quality IN ('none', 'thumb', 'original')),
    blob_sha256  TEXT REFERENCES blobs(sha256),
    thumb_sha256 TEXT REFERENCES blobs(sha256),
    filename     TEXT,
    duration_ms  INTEGER,
    width        INTEGER,
    height       INTEGER,
    PRIMARY KEY (message_id, slot)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_att_blob ON message_attachments (blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX idx_att_image_blob ON message_attachments (blob_sha256) WHERE role = 'image' AND blob_sha256 IS NOT NULL;
CREATE INDEX idx_att_thumb ON message_attachments (thumb_sha256) WHERE thumb_sha256 IS NOT NULL;

CREATE TABLE room_media (
    room_id    TEXT NOT NULL,
    role       TEXT NOT NULL,
    sent_ts    INTEGER NOT NULL,
    sort_seq   INTEGER NOT NULL,
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    slot       TEXT NOT NULL,
    sender     TEXT NOT NULL,
    outgoing   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (room_id, role, sent_ts DESC, sort_seq DESC, message_id DESC, slot DESC)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_room_media_msg ON room_media (message_id, slot);
CREATE TRIGGER trg_att_ai_room_media AFTER INSERT ON message_attachments
WHEN NEW.role IN ('image', 'video', 'file') BEGIN
    INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
    SELECT m.room_id, NEW.role, m.sent_ts, m.sort_seq, NEW.message_id, NEW.slot, m.sender,
           CASE WHEN m.outgoing != 0 THEN 1 ELSE 0 END
    FROM messages m WHERE m.id = NEW.message_id;
END;
CREATE TRIGGER trg_att_au_room_media AFTER UPDATE OF role ON message_attachments
WHEN NEW.role IS NOT OLD.role BEGIN
    DELETE FROM room_media WHERE message_id = OLD.message_id AND slot = OLD.slot;
    INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
    SELECT m.room_id, NEW.role, m.sent_ts, m.sort_seq, NEW.message_id, NEW.slot, m.sender,
           CASE WHEN m.outgoing != 0 THEN 1 ELSE 0 END
    FROM messages m WHERE m.id = NEW.message_id AND NEW.role IN ('image', 'video', 'file');
END;
CREATE TRIGGER trg_att_ad_room_media AFTER DELETE ON message_attachments BEGIN
    DELETE FROM room_media WHERE message_id = OLD.message_id AND slot = OLD.slot;
END;
CREATE TRIGGER trg_msg_au_room_media AFTER UPDATE OF room_id, sent_ts, sort_seq, sender, outgoing ON messages
WHEN NEW.room_id IS NOT OLD.room_id
  OR NEW.sent_ts IS NOT OLD.sent_ts
  OR NEW.sort_seq IS NOT OLD.sort_seq
  OR NEW.sender IS NOT OLD.sender
  OR (NEW.outgoing != 0) != (OLD.outgoing != 0) BEGIN
    DELETE FROM room_media WHERE message_id = OLD.id;
    INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
    SELECT NEW.room_id, ma.role, NEW.sent_ts, NEW.sort_seq, NEW.id, ma.slot, NEW.sender,
           CASE WHEN NEW.outgoing != 0 THEN 1 ELSE 0 END
    FROM message_attachments ma
    WHERE ma.message_id = NEW.id AND ma.role IN ('image', 'video', 'file');
END;

CREATE TABLE articles (
    id             INTEGER PRIMARY KEY,
    canonical_key  TEXT NOT NULL UNIQUE,
    publisher_id   TEXT NOT NULL,
    publisher_name TEXT,
    title          TEXT,
    author         TEXT,
    published_ts   INTEGER,
    canonical_url  TEXT NOT NULL,
    capture_state  TEXT NOT NULL DEFAULT 'pending'
                   CHECK (capture_state IN ('pending', 'partial', 'complete', 'blocked', 'deleted', 'failed')),
    html_sha256    TEXT REFERENCES blobs(sha256),
    body_text      TEXT NOT NULL DEFAULT '',
    assets_json    TEXT,
    note           TEXT,
    tags_json      TEXT,
    captured_ms    INTEGER,
    updated_ms     INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_articles_state ON articles (capture_state, updated_ms);
CREATE INDEX idx_articles_updated ON articles (updated_ms DESC, id DESC);
CREATE INDEX idx_articles_html ON articles (html_sha256) WHERE html_sha256 IS NOT NULL;

CREATE TABLE article_assets (
    article_id  INTEGER NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
    url         TEXT NOT NULL,
    blob_sha256 TEXT NOT NULL REFERENCES blobs(sha256),
    PRIMARY KEY (article_id, url)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_article_assets_blob ON article_assets (blob_sha256);

CREATE TABLE article_refs (
    article_id INTEGER NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    item_index INTEGER NOT NULL DEFAULT 0,
    room_id    TEXT,
    PRIMARY KEY (article_id, message_id, item_index)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_article_refs_msg ON article_refs (message_id, item_index);
CREATE INDEX idx_article_refs_room_msg ON article_refs (room_id, message_id);

CREATE TABLE statements (
    id           INTEGER PRIMARY KEY,
    blob_sha256  TEXT NOT NULL UNIQUE REFERENCES blobs(sha256),
    source       TEXT NOT NULL,
    period_start INTEGER,
    period_end   INTEGER,
    filename     TEXT,
    imported_ms  INTEGER NOT NULL,
    note         TEXT
) STRICT;

CREATE TABLE moments (
    id            INTEGER PRIMARY KEY,
    tid           TEXT NOT NULL UNIQUE,
    author        TEXT NOT NULL,
    posted_ts     INTEGER NOT NULL,
    text          TEXT NOT NULL DEFAULT '',
    location      TEXT,
    link_title    TEXT,
    link_url      TEXT,
    media_json    TEXT,
    likes_json    TEXT,
    comments_json TEXT,
    note          TEXT,
    tags_json     TEXT,
    raw_xml       TEXT NOT NULL,
    updated_ms    INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_moments_time ON moments (posted_ts DESC, id DESC);

CREATE TABLE moment_media (
    moment_id   INTEGER NOT NULL REFERENCES moments(id) ON DELETE CASCADE,
    idx         INTEGER NOT NULL,
    blob_sha256 TEXT NOT NULL REFERENCES blobs(sha256),
    PRIMARY KEY (moment_id, idx)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_moment_media_blob ON moment_media (blob_sha256);

CREATE TABLE transfers (
    transfer_id   TEXT PRIMARY KEY,
    kind          TEXT NOT NULL DEFAULT 'transfer',
    room_id       TEXT,
    payer         TEXT,
    receiver      TEXT,
    server_id     INTEGER,
    status_code   INTEGER,
    begin_ts      INTEGER,
    modified_ts   INTEGER,
    raw_json      TEXT,
    updated_ms    INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_transfers_room_srv ON transfers (room_id, server_id) WHERE server_id IS NOT NULL;
CREATE INDEX idx_transfers_ts ON transfers (begin_ts DESC);
CREATE INDEX idx_transfers_kind_ts ON transfers (kind, begin_ts DESC);

CREATE TABLE friend_requests (
    id          INTEGER PRIMARY KEY,
    username    TEXT NOT NULL,
    req_type    INTEGER,
    ts          INTEGER NOT NULL,
    content     TEXT,
    is_sender   INTEGER NOT NULL DEFAULT 0,
    scene       INTEGER,
    remark      TEXT,
    labels_json TEXT,
    updated_ms  INTEGER NOT NULL,
    UNIQUE(username, ts)
) STRICT;

CREATE TABLE moment_notifications (
    id          INTEGER PRIMARY KEY,
    local_id    INTEGER NOT NULL UNIQUE,
    feed_id     TEXT,
    notif_type  INTEGER,
    ts          INTEGER NOT NULL,
    from_user   TEXT,
    from_nick   TEXT,
    to_user     TEXT,
    to_nick     TEXT,
    content     TEXT,
    updated_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE solitaires (
    sid         TEXT PRIMARY KEY,
    room_id     TEXT,
    title       TEXT,
    header      TEXT,
    footer      TEXT,
    content     TEXT NOT NULL DEFAULT '',
    active_ts   INTEGER,
    updated_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE emoticon_packages (
    package_id   TEXT PRIMARY KEY,
    name         TEXT,
    author       TEXT,
    introduction TEXT,
    copyright    TEXT,
    icon_url     TEXT,
    panel_url    TEXT,
    install_ts   INTEGER,
    updated_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE emoticons (
    md5           TEXT PRIMARY KEY,
    package_id    TEXT,
    caption       TEXT,
    emoticon_type INTEGER,
    blob_sha256   TEXT REFERENCES blobs(sha256),
    cdn_url       TEXT,
    thumb_url     TEXT,
    encrypt_url   TEXT,
    aes_key       TEXT,
    updated_ms    INTEGER NOT NULL
) STRICT;
CREATE INDEX idx_emoticons_pkg ON emoticons (package_id) WHERE package_id IS NOT NULL;
CREATE INDEX idx_emoticons_blob_upd ON emoticons (updated_ms DESC) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX idx_emoticons_blob ON emoticons (blob_sha256) WHERE blob_sha256 IS NOT NULL;
CREATE INDEX idx_emoticons_null_blob_upd ON emoticons (updated_ms DESC) WHERE blob_sha256 IS NULL;

CREATE TABLE purge_blocklist (
    entity_kind TEXT NOT NULL,
    key_hash    TEXT NOT NULL,
    purged_ms   INTEGER NOT NULL,
    PRIMARY KEY (entity_kind, key_hash)
) STRICT, WITHOUT ROWID;

CREATE TABLE index_dirty (
    entity_kind TEXT NOT NULL,
    entity_id   INTEGER NOT NULL,
    op          TEXT NOT NULL CHECK (op IN ('upsert', 'delete')),
    PRIMARY KEY (entity_kind, entity_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE saved_searches (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,
    q            TEXT NOT NULL DEFAULT '',
    filters_json TEXT NOT NULL DEFAULT '{}',
    last_seen_ts INTEGER NOT NULL,
    created_ms   INTEGER NOT NULL,
    updated_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE enrich_attempts (
    kind         TEXT NOT NULL,
    blob_sha256  TEXT NOT NULL,
    outcome      TEXT NOT NULL,
    model        TEXT,
    attempted_ms INTEGER NOT NULL,
    PRIMARY KEY (kind, blob_sha256)
) STRICT, WITHOUT ROWID;

CREATE TABLE article_fetch_state (
    article_id    INTEGER PRIMARY KEY REFERENCES articles(id) ON DELETE CASCADE,
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_retry_ms INTEGER NOT NULL
) STRICT;
"#;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Canonical directory layout for a single-account archive root.
#[derive(Debug, Clone)]
pub struct ArchivePaths {
    root: PathBuf,
}

impl ArchivePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("archive.db")
    }

    pub fn objects_dir(&self) -> PathBuf {
        self.root.join("objects")
    }

    pub fn incoming_dir(&self) -> PathBuf {
        self.root.join("incoming")
    }

    pub fn views_dir(&self) -> PathBuf {
        self.root.join("views")
    }

    pub fn tantivy_link(&self) -> PathBuf {
        self.views_dir().join("tantivy")
    }

    pub fn derivatives_dir(&self) -> PathBuf {
        self.views_dir().join("derivatives")
    }

    pub fn local_state_path(&self) -> PathBuf {
        self.root.join("local_state.json")
    }

    pub fn write_lock_path(&self) -> PathBuf {
        self.root.join("write.lock")
    }
}

/// Snapshot of purged and blocklisted blob digests for fast O(1) sync filtering.
#[derive(Debug, Clone, Default)]
pub struct BlockedBlobFilter {
    blocklist_hashes: HashSet<String>,
    purged_shas: HashSet<String>,
}

impl BlockedBlobFilter {
    pub fn is_blocked(&self, sha256: &str) -> bool {
        if self.purged_shas.contains(sha256) {
            return true;
        }
        !self.blocklist_hashes.is_empty()
            && self
                .blocklist_hashes
                .contains(&objects::sha256_bytes(sha256.as_bytes()))
    }
}

/// Host-local operational state (never backed up; recreated cleanly on a new machine).
/// Kept tiny (<1 KiB); per-blob enrichment attempts live in SQLite `enrich_attempts`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalState {
    #[serde(default)]
    pub last_verify_ms: Option<i64>,
    #[serde(default)]
    pub last_backup_ms: Option<i64>,
    #[serde(default)]
    pub last_ingest_ms: Option<i64>,
    #[serde(default)]
    pub corrupt_blobs: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveMeta {
    pub archive_uid: String,
    pub account: String,
    pub schema_ver: i64,
    pub created_ms: i64,
}

/// Handle to `archive.db`. Read-write instances hold the single global `write.lock`.
pub struct ArchiveDb {
    paths: ArchivePaths,
    conn: Connection,
    meta: ArchiveMeta,
    _lock: Option<File>,
}

impl ArchiveDb {
    /// Initialize a brand-new archive root. Refuses to overwrite an existing `archive.db`.
    pub fn init(root: &Path, account: &str) -> Result<Self> {
        ensure!(!account.trim().is_empty(), "account name must not be empty");
        let paths = ArchivePaths::new(root);
        ensure!(
            !paths.db_path().exists(),
            "archive already exists at {}",
            paths.db_path().display()
        );
        fs::create_dir_all(paths.objects_dir())?;
        fs::create_dir_all(paths.incoming_dir())?;
        fs::create_dir_all(paths.derivatives_dir())?;

        let lock = acquire_write_lock(&paths)?;
        let conn = Connection::open(paths.db_path())?;
        configure_conn(&conn, false)?;
        conn.execute_batch(SCHEMA)?;
        conn.pragma_update(None, "user_version", EXTENSIONS_VERSION)?;

        let meta = ArchiveMeta {
            archive_uid: Uuid::new_v4().to_string(),
            account: account.trim().to_string(),
            schema_ver: SCHEMA_VERSION,
            created_ms: now_ms(),
        };
        conn.execute(
            "INSERT INTO meta (singleton, archive_uid, account, schema_ver, created_ms)
             VALUES (1, ?1, ?2, ?3, ?4)",
            params![
                meta.archive_uid,
                meta.account,
                meta.schema_ver,
                meta.created_ms
            ],
        )?;

        let db = Self {
            paths,
            conn,
            meta,
            _lock: Some(lock),
        };
        db.save_local_state(&LocalState::default())?;
        Ok(db)
    }

    /// Open an existing archive read-write under the single global `write.lock`.
    pub fn open(root: &Path) -> Result<Self> {
        let paths = ArchivePaths::new(root);
        ensure!(
            paths.db_path().exists(),
            "archive not found at {} (run `wx-db init` first)",
            paths.db_path().display()
        );
        let lock = acquire_write_lock(&paths)?;
        let mut conn = Connection::open(paths.db_path())?;
        configure_conn(&conn, false)?;
        let meta = load_meta(&conn)?;
        ensure!(
            meta.schema_ver == SCHEMA_VERSION,
            "unsupported archive.db schema_ver {} (expected {})",
            meta.schema_ver,
            SCHEMA_VERSION
        );
        ensure_extensions(&mut conn)?;
        Ok(Self {
            paths,
            conn,
            meta,
            _lock: Some(lock),
        })
    }

    /// Open an existing archive strictly read-only without acquiring `write.lock`.
    pub fn open_readonly(root: &Path) -> Result<Self> {
        let paths = ArchivePaths::new(root);
        ensure!(
            paths.db_path().exists(),
            "archive not found at {}",
            paths.db_path().display()
        );
        let conn = Connection::open_with_flags(
            paths.db_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        configure_conn(&conn, true)?;
        let meta = load_meta(&conn)?;
        ensure!(
            meta.schema_ver == SCHEMA_VERSION,
            "unsupported archive.db schema_ver {} (expected {})",
            meta.schema_ver,
            SCHEMA_VERSION
        );
        Ok(Self {
            paths,
            conn,
            meta,
            _lock: None,
        })
    }

    pub fn paths(&self) -> &ArchivePaths {
        &self.paths
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn meta(&self) -> &ArchiveMeta {
        &self.meta
    }

    /// Return SQLite's `PRAGMA data_version`, which increments whenever any other connection
    /// (including external CLI processes) commits a write transaction to `archive.db`.
    pub fn data_version(&self) -> Result<i64> {
        self.conn
            .pragma_query_value(None, "data_version", |r| r.get(0))
            .map_err(Into::into)
    }

    /// Load a single message's archival raw JSON, transparently decoding zstd bytes from cold
    /// `message_raw` when present or falling back to legacy inline `messages.raw_json`.
    pub fn load_message_raw_json(&self, message_id: i64) -> Result<Option<String>> {
        let row: Option<(String, Option<Vec<u8>>)> = self
            .conn
            .query_row(
                "SELECT m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(legacy, zstd_blob)| resolve_raw_json(legacy, zstd_blob.as_deref())))
    }

    /// Load all archival raw JSON payloads for messages of a given `msg_type` (e.g. `47` stickers).
    pub fn load_raw_json_by_msg_type(&self, msg_type: i64) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.raw_json, mr.raw_zstd
             FROM messages m
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE m.msg_type = ?1",
        )?;
        let rows = stmt
            .query_map([msg_type], |r| {
                let legacy: String = r.get(0)?;
                let zstd_blob: Option<Vec<u8>> = r.get(1)?;
                Ok(resolve_raw_json(legacy, zstd_blob.as_deref()))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Resolve the archive owner's real WeChat handle (e.g. `wxid_...`).
    /// `meta.account` often stores a logical archive label such as `"personal"`,
    /// so prefer the first outgoing non-group message's `sender` and fall back to `meta.account`.
    pub fn self_wxid(&self) -> Option<String> {
        if let Ok(sender) = self.conn.query_row(
            "SELECT sender FROM messages
             WHERE outgoing = 1
               AND length(sender) > 0
               AND sender NOT LIKE '%@chatroom'
               AND sender NOT LIKE '%@im.chatroom'
             LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        ) {
            let trimmed = sender.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let acct = self.meta.account.trim();
        if !acct.is_empty() {
            Some(acct.to_string())
        } else {
            None
        }
    }

    pub fn load_local_state(&self) -> Result<LocalState> {
        let p = self.paths.local_state_path();
        if !p.exists() {
            return Ok(LocalState::default());
        }
        let raw =
            fs::read_to_string(&p).with_context(|| format!("failed to read {}", p.display()))?;
        Ok(serde_json::from_str(&raw).unwrap_or_default())
    }

    pub fn save_local_state(&self, state: &LocalState) -> Result<()> {
        self.save_local_state_opts(state, true)
    }

    pub fn save_local_state_opts(&self, state: &LocalState, durable: bool) -> Result<()> {
        let p = self.paths.local_state_path();
        let parent = p.parent().expect("root dir");
        fs::create_dir_all(parent)?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        let body = serde_json::to_vec_pretty(state)?;
        tmp.write_all(&body)?;
        if durable {
            tmp.as_file().sync_all()?;
        }
        tmp.persist(&p)?;
        Ok(())
    }

    /// Apply a batch of records with monotonic upsert semantics in a single SQLite transaction.
    pub fn ingest_batch(&mut self, records: &[IngestRecord]) -> Result<IngestStats> {
        let mut stats = IngestStats::default();
        if records.is_empty() {
            return Ok(stats);
        }

        // 1. Collect all referenced blob hashes and inspect incoming/ outside the write transaction.
        let mut referenced_blobs: BTreeMap<String, BlobHint> = BTreeMap::new();
        for rec in records {
            rec.collect_blob_hints(&mut referenced_blobs);
        }

        let mut blocked_blobs: BTreeSet<String> = BTreeSet::new();
        let mut candidate_shas: Vec<String> = Vec::with_capacity(referenced_blobs.len());

        // Preload all purge_blocklist entries (by entity_kind) & purged blob hashes in 2 queries
        // instead of per-record SHA-256 + SQLite point lookups inside the write transaction.
        let blocklist_by_kind: HashMap<String, HashSet<String>> = {
            let mut st = self
                .conn
                .prepare("SELECT entity_kind, key_hash FROM purge_blocklist")?;
            let mut rows = st.query([])?;
            let mut map: HashMap<String, HashSet<String>> = HashMap::new();
            while let Some(r) = rows.next()? {
                let kind: String = r.get(0)?;
                let hash: String = r.get(1)?;
                map.entry(kind).or_default().insert(hash);
            }
            map
        };
        let is_in_blocklist = |kind: &str, key: &str| -> bool {
            blocklist_by_kind.get(kind).is_some_and(|set| {
                !set.is_empty() && set.contains(&objects::sha256_bytes(key.as_bytes()))
            })
        };
        let purged_shas: BTreeSet<String> = {
            let mut st = self
                .conn
                .prepare("SELECT sha256 FROM blobs WHERE status = 'purged'")?;
            let rows = st
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<BTreeSet<_>, _>>()?;
            rows
        };

        for sha in referenced_blobs.keys() {
            objects::validate_sha256(sha)?;
            let is_blocked = is_in_blocklist("blob", sha) || purged_shas.contains(sha);
            if is_blocked {
                objects::remove_incoming(&self.paths, sha);
                blocked_blobs.insert(sha.clone());
                stats.skipped_blocklisted += 1;
                continue;
            }
            candidate_shas.push(sha.clone());
        }

        let install_res = objects::install_batch_from_incoming(&self.paths, &candidate_shas)?;
        let installed_blobs = install_res.present;
        let newly_installed_from_incoming = install_res.newly_installed;
        stats.blobs_installed = installed_blobs.len();

        let now = now_ms();
        let tx = self.conn.transaction()?;

        // 2. Upsert all referenced blobs FIRST so PRAGMA foreign_keys = ON always succeeds.
        for (sha, hint) in &referenced_blobs {
            if blocked_blobs.contains(sha) {
                continue;
            }
            let (status, bytes) = if let Some(&len) = installed_blobs.get(sha) {
                ("present", len as i64)
            } else {
                ("missing", hint.bytes.unwrap_or(0) as i64)
            };
            upsert_blob_tx(
                &tx,
                sha,
                bytes,
                hint.mime.as_deref(),
                hint.media_kind.as_deref(),
                status,
                now,
            )?;
        }

        // 3. Apply each record monotonically (deferring unresolved article_refs until all
        //    messages in this batch have been inserted).
        let mut deferred_article_refs: Vec<(i64, String, i64)> = Vec::new();
        for rec in records {
            match rec {
                IngestRecord::Blob(b) => {
                    if blocked_blobs.contains(&b.sha256) {
                        continue;
                    }
                    if b.ocr_text.is_some() || b.transcript_text.is_some() {
                        update_blob_enrichment_tx(
                            &tx,
                            &b.sha256,
                            b.ocr_text.as_deref(),
                            b.transcript_text.as_deref(),
                            b.transcript_segments_json.as_deref(),
                            b.enrich_model.as_deref(),
                            true,
                        )?;
                    }
                }
                IngestRecord::Contact(c) => {
                    upsert_contact_tx(&tx, c, &blocked_blobs, now)?;
                    stats.contacts_upserted += 1;
                }
                IngestRecord::Message(m) => {
                    if is_in_blocklist("message", &m.msg_key) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    upsert_message_tx(&tx, m, &blocked_blobs, now)?;
                    stats.messages_upserted += 1;
                }
                IngestRecord::Recall {
                    room_id,
                    target_server_id,
                } => {
                    if mark_recalled_by_server_id_tx(&tx, room_id, *target_server_id, now)? {
                        stats.recalls_applied += 1;
                    }
                }
                IngestRecord::Article(a) => {
                    if is_in_blocklist("article", &a.canonical_key) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    let (art_id, unresolved_ref) = upsert_article_tx(&tx, a, &blocked_blobs, now)?;
                    if let Some((ref_key, item_idx)) = unresolved_ref {
                        deferred_article_refs.push((art_id, ref_key, item_idx));
                    }
                    stats.articles_upserted += 1;
                }
                IngestRecord::Statement(s) => {
                    if blocked_blobs.contains(&s.blob_sha256) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    upsert_statement_tx(&tx, s, now)?;
                    stats.statements_upserted += 1;
                }
                IngestRecord::Moment(m) => {
                    if is_in_blocklist("moment", &m.tid) {
                        stats.skipped_blocklisted += 1;
                        continue;
                    }
                    upsert_moment_tx(&tx, m, now)?;
                    stats.moments_upserted += 1;
                }
                IngestRecord::Transfer(t) => {
                    upsert_transfer_tx(&tx, t, now)?;
                    stats.transfers_upserted += 1;
                }
                IngestRecord::RoomMembers(rm) => {
                    upsert_room_members_tx(&tx, rm, now)?;
                    stats.room_members_upserted += rm.members.len();
                }
                IngestRecord::SessionMeta(sm) => {
                    upsert_session_meta_tx(&tx, sm, now)?;
                    stats.sessions_upserted += 1;
                }
                IngestRecord::FriendRequest(fr) => {
                    upsert_friend_request_tx(&tx, fr, now)?;
                    stats.friend_requests_upserted += 1;
                }
                IngestRecord::MomentNotification(mn) => {
                    upsert_moment_notification_tx(&tx, mn, now)?;
                    stats.moment_notifications_upserted += 1;
                }
                IngestRecord::Solitaire(sol) => {
                    upsert_solitaire_tx(&tx, sol, now)?;
                    stats.solitaires_upserted += 1;
                }
                IngestRecord::EmoticonPackage(ep) => {
                    upsert_emoticon_package_tx(&tx, ep, now)?;
                    stats.emoticon_packages_upserted += 1;
                }
                IngestRecord::Emoticon(em) => {
                    upsert_emoticon_tx(&tx, em, &blocked_blobs, now)?;
                    stats.emoticons_upserted += 1;
                }
            }
        }

        for (article_id, ref_key, item_index) in deferred_article_refs {
            let msg_row: Option<(i64, String)> = tx
                .query_row(
                    "SELECT id, room_id FROM messages WHERE msg_key = ?1",
                    [&ref_key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((mid, m_room_id)) = msg_row {
                tx.execute(
                    "INSERT OR IGNORE INTO article_refs (article_id, message_id, item_index, room_id)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![article_id, mid, item_index, m_room_id],
                )?;
            }
        }

        tx.commit()?;

        // Best-effort cleanup of stale unreferenced incoming/ orphans (> 7 days) only when
        // this batch actually moved newly uploaded files out of `incoming/` (rate-limited).
        if newly_installed_from_incoming > 0 {
            let _ = objects::maybe_sweep_stale_incoming(&self.paths, STALE_INCOMING_AGE);
        }

        Ok(stats)
    }

    /// Import a local billing CSV directly into `objects/` and `statements`.
    pub fn import_csv(
        &mut self,
        path: &Path,
        source: &str,
        period_start: Option<i64>,
        period_end: Option<i64>,
        note: Option<String>,
    ) -> Result<StatementImportReport> {
        let (sha256, bytes) = objects::put_file(&self.paths, path)?;
        let filename = path.file_name().map(|s| s.to_string_lossy().to_string());
        let rec = IngestRecord::Statement(StatementInput {
            blob_sha256: sha256.clone(),
            bytes: Some(bytes),
            source: source.to_string(),
            period_start,
            period_end,
            filename,
            note,
        });
        let stats = self.ingest_batch(&[rec])?;
        Ok(StatementImportReport {
            sha256,
            bytes,
            inserted: stats.statements_upserted,
        })
    }

    /// Import raw billing CSV bytes directly into `objects/` and `statements`.
    pub fn import_csv_bytes(
        &mut self,
        raw: &[u8],
        filename: Option<String>,
        source: &str,
        note: Option<String>,
    ) -> Result<StatementImportReport> {
        let (sha256, bytes) = objects::put_bytes(&self.paths, raw)?;
        let rec = IngestRecord::Statement(StatementInput {
            blob_sha256: sha256.clone(),
            bytes: Some(bytes),
            source: source.to_string(),
            period_start: None,
            period_end: None,
            filename,
            note,
        });
        let stats = self.ingest_batch(&[rec])?;
        Ok(StatementImportReport {
            sha256,
            bytes,
            inserted: stats.statements_upserted,
        })
    }

    /// Update owner note and/or tags on a message or article and enqueue `index_dirty`.
    pub fn set_annotation(
        &mut self,
        entity_kind: &str,
        id: i64,
        note: Option<Option<&str>>,
        tags: Option<&[String]>,
    ) -> Result<()> {
        ensure!(
            matches!(entity_kind, "message" | "article"),
            "entity_kind must be 'message' or 'article'"
        );
        if note.is_none() && tags.is_none() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let now = now_ms();
        let tags_json = tags.map(serde_json::to_string).transpose()?;
        let table = if entity_kind == "message" {
            "messages"
        } else {
            "articles"
        };
        let changed = match (note, tags_json) {
            (Some(note_opt), Some(tj)) => tx.execute(
                &format!(
                    "UPDATE {table}
                     SET note = ?1, tags_json = ?2, updated_ms = ?3
                     WHERE id = ?4 AND (note IS NOT ?1 OR tags_json IS NOT ?2)"
                ),
                params![note_opt, tj, now, id],
            )?,
            (Some(note_opt), None) => tx.execute(
                &format!(
                    "UPDATE {table}
                     SET note = ?1, updated_ms = ?2
                     WHERE id = ?3 AND note IS NOT ?1"
                ),
                params![note_opt, now, id],
            )?,
            (None, Some(tj)) => tx.execute(
                &format!(
                    "UPDATE {table}
                     SET tags_json = ?1, updated_ms = ?2
                     WHERE id = ?3 AND tags_json IS NOT ?1"
                ),
                params![tj, now, id],
            )?,
            (None, None) => unreachable!(),
        };
        if changed == 0 {
            let exists: Option<i64> = tx
                .query_row(
                    &format!("SELECT 1 FROM {table} WHERE id = ?1"),
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            ensure!(exists.is_some(), "{entity_kind} {id} not found");
        } else {
            enqueue_dirty_tx(&tx, entity_kind, id, "upsert")?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Export a consistent portable SQLite snapshot via the SQLite Online Backup API into a
    /// sibling temp file + atomic rename (preserving page layout for Restic chunk deduplication
    /// and avoiding full index rebuild / temp sort writes), and optionally write known corrupt
    /// object paths for `restic backup --exclude-file`.
    pub fn snapshot(&self, dest: &Path, corrupt_exclude: Option<&Path>) -> Result<SnapshotReport> {
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let tmp_name = format!(
            ".archive-snapshot-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        );
        let tmp_path = parent.join(tmp_name);
        let backup_res = (|| -> Result<()> {
            let mut dst_conn = Connection::open(&tmp_path)?;
            dst_conn.execute_batch(
                "PRAGMA journal_mode = OFF;
                 PRAGMA synchronous = OFF;
                 PRAGMA temp_store = MEMORY;",
            )?;
            let backup = rusqlite::backup::Backup::new(&self.conn, &mut dst_conn)?;
            backup.run_to_completion(4096, Duration::ZERO, None)?;
            Ok(())
        })();
        if let Err(err) = backup_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        File::open(&tmp_path)?.sync_all()?;
        fs::rename(&tmp_path, dest)?;

        let bytes = fs::metadata(dest)?.len();
        let state = self.load_local_state()?;
        let corrupt_count = state.corrupt_blobs.len();

        write_corrupt_exclude_file(&state, corrupt_exclude)?;

        let mut updated = state;
        updated.last_backup_ms = Some(now_ms());
        let _ = self.save_local_state(&updated);

        Ok(SnapshotReport {
            dest: dest.display().to_string(),
            bytes,
            corrupt_excluded: corrupt_count,
        })
    }

    /// Stream a consistent SQLite snapshot directly into `writer` (e.g. `stdout` piped to
    /// `restic backup --stdin --stdin-filename archive.db`) with zero temporary DB disk writes.
    ///
    /// Briefly acquires `write.lock` to run `PRAGMA wal_checkpoint(TRUNCATE)`, opens a read-only
    /// transaction pinning WAL `READ_LOCK(0)` so concurrent writers append to `-wal` without
    /// modifying `archive.db`, releases `write.lock`, and streams `archive.db` lock-free.
    /// Falls back to an online backup into an ephemeral temp file only if active readers prevent
    /// WAL truncation.
    pub fn snapshot_to_writer<W: Write>(
        root: &Path,
        writer: &mut W,
        corrupt_exclude: Option<&Path>,
    ) -> Result<SnapshotReport> {
        let db = Self::open(root)?;
        let paths = db.paths().clone();
        let state = db.load_local_state()?;
        let corrupt_count = state.corrupt_blobs.len();
        write_corrupt_exclude_file(&state, corrupt_exclude)?;

        // Attempt up to ~1s to truncate WAL so the main `archive.db` file is a complete snapshot.
        let mut wal_truncated = false;
        for attempt in 0..10 {
            let (busy, log_frames, _ckpt): (i64, i64, i64) = db.conn.query_row(
                "PRAGMA wal_checkpoint(TRUNCATE)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if busy == 0 && log_frames == 0 {
                wal_truncated = true;
                break;
            }
            if attempt + 1 < 10 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        let mut updated = state;
        updated.last_backup_ms = Some(now_ms());
        let _ = db.save_local_state(&updated);

        let bytes = if wal_truncated {
            // Pin WAL READ_LOCK(0) before releasing `write.lock` so concurrent writers only
            // append to `-wal` and cannot checkpoint over `archive.db` while we stream it.
            let pin_conn = Connection::open_with_flags(
                paths.db_path(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            pin_conn.execute_batch("PRAGMA query_only = ON; BEGIN DEFERRED;")?;
            let _: i64 = pin_conn.query_row(
                "SELECT singleton FROM meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )?;
            // Release `write.lock` immediately; streaming now runs completely lock-free.
            drop(db);

            let mut src = File::open(paths.db_path())?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut total = 0u64;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
                total += n as u64;
            }
            writer.flush()?;
            let _ = pin_conn.execute_batch("COMMIT;");
            drop(pin_conn);
            total
        } else {
            // Fallback when a long-lived external reader blocks WAL truncation: run a fast
            // no-journal online backup to a temp file (preferring `/dev/shm` on Linux), drop
            // `write.lock`, stream it out, and immediately delete the temp file.
            let fallback_dir = {
                #[cfg(target_os = "linux")]
                {
                    let shm = Path::new("/dev/shm");
                    if shm.is_dir() {
                        shm.to_path_buf()
                    } else {
                        std::env::temp_dir()
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    std::env::temp_dir()
                }
            };
            let tmp_path = fallback_dir.join(format!(
                ".wx-db-stream-snap-{}-{}.db",
                std::process::id(),
                Uuid::new_v4()
            ));
            let backup_res = (|| -> Result<()> {
                let mut dst_conn = Connection::open(&tmp_path)?;
                dst_conn.execute_batch(
                    "PRAGMA journal_mode = OFF;
                     PRAGMA synchronous = OFF;
                     PRAGMA temp_store = MEMORY;",
                )?;
                let backup = rusqlite::backup::Backup::new(&db.conn, &mut dst_conn)?;
                backup.run_to_completion(4096, Duration::ZERO, None)?;
                Ok(())
            })();
            drop(db);
            if let Err(err) = backup_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(err);
            }
            let stream_res = (|| -> Result<u64> {
                let mut src = File::open(&tmp_path)?;
                let mut total = io::copy(&mut src, writer)?;
                writer.flush()?;
                let _ = &mut total;
                Ok(total)
            })();
            let _ = fs::remove_file(&tmp_path);
            stream_res?
        };

        Ok(SnapshotReport {
            dest: "-".to_string(),
            bytes,
            corrupt_excluded: corrupt_count,
        })
    }

    /// Delete a blob's physical bytes while keeping message text; marks `blobs.status = 'purged'`.
    pub fn purge_blob(
        &mut self,
        sha256: &str,
        reason: &str,
        block_rescan: bool,
    ) -> Result<PurgeBlobReport> {
        objects::validate_sha256(sha256)?;
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE blobs SET status = 'purged', purged_ms = ?1, purge_reason = ?2 WHERE sha256 = ?3",
            params![now, reason, sha256],
        )?;
        ensure!(changed == 1, "blob {sha256} not found in archive.db");
        if block_rescan {
            insert_blocklist_tx(&tx, "blob", sha256, now)?;
        }
        tx.commit()?;

        objects::remove_object_and_derivatives(&self.paths, sha256)?;
        objects::remove_incoming(&self.paths, sha256);

        let mut state = self.load_local_state()?;
        state.corrupt_blobs.remove(sha256);
        self.save_local_state(&state)?;

        let rel = format!("objects/{}/{}", &sha256[..2], sha256);
        Ok(PurgeBlobReport {
            sha256: sha256.to_string(),
            restic_command: format!(
                "restic rewrite --exclude \"{rel}\" && restic forget --tag rewrite --prune"
            ),
        })
    }

    /// Completely erase a message or article, enqueue Tantivy deletion, and delete any blobs
    /// that have zero remaining references across all six reference sites.
    pub fn purge_record(
        &mut self,
        entity_kind: &str,
        id: i64,
        block_rescan: bool,
        vacuum: bool,
    ) -> Result<PurgeRecordReport> {
        ensure!(
            matches!(entity_kind, "message" | "article"),
            "entity_kind must be 'message' or 'article'"
        );
        let now = now_ms();
        let tx = self.conn.transaction()?;

        let mut candidate_blobs: BTreeSet<String> = BTreeSet::new();
        let record_key: String;

        if entity_kind == "message" {
            record_key = tx
                .query_row("SELECT msg_key FROM messages WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .optional()?
                .ok_or_else(|| anyhow!("message {id} not found"))?;
            {
                let mut stmt = tx.prepare(
                    "SELECT blob_sha256, thumb_sha256 FROM message_attachments WHERE message_id = ?1",
                )?;
                let mut rows = stmt.query([id])?;
                while let Some(r) = rows.next()? {
                    if let Some(s) = r.get::<_, Option<String>>(0)? {
                        candidate_blobs.insert(s);
                    }
                    if let Some(s) = r.get::<_, Option<String>>(1)? {
                        candidate_blobs.insert(s);
                    }
                }
            }
            tx.execute("DELETE FROM messages WHERE id = ?1", [id])?;
        } else {
            let (ck, html, assets): (String, Option<String>, Option<String>) = tx
                .query_row(
                    "SELECT canonical_key, html_sha256, assets_json FROM articles WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| anyhow!("article {id} not found"))?;
            record_key = ck;
            if let Some(h) = html {
                candidate_blobs.insert(h);
            }
            if let Some(ajson) = assets {
                if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&ajson) {
                    for v in map.into_values() {
                        if objects::validate_sha256(&v).is_ok() {
                            candidate_blobs.insert(v);
                        }
                    }
                }
            }
            tx.execute("DELETE FROM articles WHERE id = ?1", [id])?;
        }

        enqueue_dirty_tx(&tx, entity_kind, id, "delete")?;
        if block_rescan {
            insert_blocklist_tx(&tx, entity_kind, &record_key, now)?;
        }

        // Check ALL 6 blob reference sites before deleting any physical file!
        let mut deleted_blobs = Vec::new();
        for sha in candidate_blobs {
            if blob_ref_count_tx(&tx, &sha)? == 0 {
                tx.execute("DELETE FROM blobs WHERE sha256 = ?1", [&sha])?;
                deleted_blobs.push(sha);
            }
        }

        tx.commit()?;

        if !deleted_blobs.is_empty() {
            let mut state = self.load_local_state()?;
            let mut state_dirty = false;
            for sha in &deleted_blobs {
                objects::remove_object_and_derivatives(&self.paths, sha)?;
                if state.corrupt_blobs.remove(sha) {
                    state_dirty = true;
                }
            }
            if state_dirty {
                self.save_local_state(&state)?;
            }
        }

        if vacuum {
            self.conn.execute("VACUUM", [])?;
        }

        Ok(PurgeRecordReport {
            entity_kind: entity_kind.to_string(),
            id,
            deleted_blobs,
            blocklisted: block_rescan,
        })
    }

    pub fn list_present_blobs(&self) -> Result<Vec<(String, u64)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT sha256, bytes FROM blobs WHERE status = 'present' ORDER BY sha256")?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let len: i64 = r.get(1)?;
            out.push((sha, len as u64));
        }
        Ok(out)
    }

    pub fn blob_status_and_len(&self, sha256: &str) -> Result<Option<(String, u64)>> {
        let res = self
            .conn
            .query_row(
                "SELECT status, bytes FROM blobs WHERE sha256 = ?1",
                [sha256],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)),
            )
            .optional()?;
        Ok(res)
    }

    pub fn update_blob_enrichment(
        &mut self,
        sha256: &str,
        ocr_text: Option<&str>,
        transcript_text: Option<&str>,
        transcript_segments_json: Option<&str>,
        enrich_model: Option<&str>,
    ) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let affected = update_blob_enrichment_tx(
            &tx,
            sha256,
            ocr_text,
            transcript_text,
            transcript_segments_json,
            enrich_model,
            true,
        )?;
        tx.commit()?;
        Ok(affected)
    }

    /// Apply multiple blob enrichments in a single SQLite transaction (1 fsync per batch instead of N).
    pub fn update_blob_enrichments_batch(
        &mut self,
        items: &[BlobEnrichBatchItem],
        enrich_model: Option<&str>,
    ) -> Result<usize> {
        self.update_blob_enrichments_batch_opts(items, enrich_model, true)
    }

    pub fn update_blob_enrichments_batch_opts(
        &mut self,
        items: &[BlobEnrichBatchItem],
        enrich_model: Option<&str>,
        enqueue_dirty: bool,
    ) -> Result<usize> {
        self.commit_enrich_batch_opts(items, "", &[], enrich_model, enqueue_dirty)
    }

    /// Atomically commit enriched blob texts AND non-ok `enrich_attempts` (`empty` / `err:...`)
    /// in a single SQLite transaction without rewriting `local_state.json`.
    pub fn commit_enrich_batch_opts(
        &mut self,
        items: &[BlobEnrichBatchItem],
        kind: &str,
        non_ok_attempts: &[(String, String)],
        enrich_model: Option<&str>,
        enqueue_dirty: bool,
    ) -> Result<usize> {
        if items.is_empty() && non_ok_attempts.is_empty() {
            return Ok(0);
        }
        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut total_affected = 0usize;
        for item in items {
            total_affected += update_blob_enrichment_tx(
                &tx,
                &item.sha256,
                item.ocr_text.as_deref(),
                item.transcript_text.as_deref(),
                item.transcript_segments_json.as_deref(),
                enrich_model,
                enqueue_dirty,
            )?;
            if !kind.is_empty() {
                tx.execute(
                    "DELETE FROM enrich_attempts WHERE kind = ?1 AND blob_sha256 = ?2",
                    params![kind, item.sha256],
                )?;
            }
        }
        if !kind.is_empty() && !non_ok_attempts.is_empty() {
            let mut stmt = tx.prepare(
                "INSERT INTO enrich_attempts (kind, blob_sha256, outcome, model, attempted_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(kind, blob_sha256) DO UPDATE SET
                   outcome = excluded.outcome,
                   model = excluded.model,
                   attempted_ms = excluded.attempted_ms",
            )?;
            for (sha, outcome) in non_ok_attempts {
                stmt.execute(params![kind, sha, outcome, enrich_model, now])?;
            }
        }
        tx.commit()?;
        Ok(total_affected)
    }

    pub fn is_blocklisted(&self, entity_kind: &str, key: &str) -> Result<bool> {
        is_blocklisted_tx(&self.conn, entity_kind, key)
    }

    /// Returns `true` if `sha256` was previously purged (`blobs.status = 'purged'`) or appears in
    /// `purge_blocklist` under `entity_kind = 'blob'`.
    pub fn is_blob_blocked(&self, sha256: &str) -> Result<bool> {
        if is_blocklisted_tx(&self.conn, "blob", sha256)? {
            return Ok(true);
        }
        let purged: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM blobs WHERE sha256 = ?1 AND status = 'purged'",
                [sha256],
                |r| r.get(0),
            )
            .optional()?;
        Ok(purged.is_some())
    }

    /// Snapshot all purged and blocklisted blob SHA-256 digests so sync endpoints can filter
    /// candidate uploads in O(1) without per-hash SQLite queries.
    pub fn blocked_blob_filter(&self) -> Result<BlockedBlobFilter> {
        let mut blocklist_hashes = HashSet::new();
        {
            let mut st = self
                .conn
                .prepare("SELECT key_hash FROM purge_blocklist WHERE entity_kind = 'blob'")?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                blocklist_hashes.insert(r.get::<_, String>(0)?);
            }
        }
        let mut purged_shas = HashSet::new();
        {
            let mut st = self
                .conn
                .prepare("SELECT sha256 FROM blobs WHERE status = 'purged'")?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                purged_shas.insert(r.get::<_, String>(0)?);
            }
        }
        Ok(BlockedBlobFilter {
            blocklist_hashes,
            purged_shas,
        })
    }

    /// Fetch conversation context around `message_id` (up to `before` earlier and `after` later).
    pub fn message_context(
        &self,
        message_id: i64,
        before: usize,
        after: usize,
    ) -> Result<Vec<MessageRow>> {
        let anchor: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT room_id, sent_ts, sort_seq FROM messages WHERE id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((room_id, sent_ts, sort_seq)) = anchor else {
            bail!("message {message_id} not found");
        };

        let mut prev = self.query_messages_sql(
            "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                    outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
             FROM messages
             WHERE room_id = ?1
               AND (sent_ts, sort_seq, id) < (?2, ?3, ?4)
             ORDER BY sent_ts DESC, sort_seq DESC, id DESC
             LIMIT ?5",
            params![room_id, sent_ts, sort_seq, message_id, before as i64],
        )?;
        prev.reverse();

        let center = self.query_messages_sql(
            "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                    outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
             FROM messages WHERE id = ?1",
            params![message_id],
        )?;

        let next = self.query_messages_sql(
            "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                    outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
             FROM messages
             WHERE room_id = ?1
               AND (sent_ts, sort_seq, id) > (?2, ?3, ?4)
             ORDER BY sent_ts ASC, sort_seq ASC, id ASC
             LIMIT ?5",
            params![room_id, sent_ts, sort_seq, message_id, after as i64],
        )?;

        prev.extend(center);
        prev.extend(next);
        Ok(prev)
    }

    pub fn room_messages(
        &self,
        room_id: &str,
        before_ts_id: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        self.room_messages_filtered(room_id, None, before_ts_id, limit)
    }

    pub fn room_messages_filtered(
        &self,
        room_id: &str,
        sender: Option<&str>,
        before_ts_id: Option<(i64, i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let sender = sender.map(str::trim).filter(|s| !s.is_empty());
        let mut rows = match (sender, before_ts_id) {
            (Some(snd), Some((ts, seq, id))) => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                   AND sender = ?2
                   AND (sent_ts < ?3 OR (sent_ts = ?3 AND (sort_seq < ?4 OR (sort_seq = ?4 AND id < ?5))))
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?6",
                params![room_id, snd, ts, seq, id, limit as i64],
            )?,
            (Some(snd), None) => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                   AND sender = ?2
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?3",
                params![room_id, snd, limit as i64],
            )?,
            (None, Some((ts, seq, id))) => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                   AND (sent_ts, sort_seq, id) < (?2, ?3, ?4)
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?5",
                params![room_id, ts, seq, id, limit as i64],
            )?,
            (None, None) => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                 ORDER BY sent_ts DESC, sort_seq DESC, id DESC
                 LIMIT ?2",
                params![room_id, limit as i64],
            )?,
        };
        rows.reverse();
        Ok(rows)
    }

    /// Forward keyset pagination for loading newer messages after jumping to an older anchor.
    pub fn room_messages_after(
        &self,
        room_id: &str,
        sender: Option<&str>,
        after_ts_id: (i64, i64, i64),
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let sender = sender.map(str::trim).filter(|s| !s.is_empty());
        let (ts, seq, id) = after_ts_id;
        match sender {
            Some(snd) => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                   AND sender = ?2
                   AND (sent_ts > ?3 OR (sent_ts = ?3 AND (sort_seq > ?4 OR (sort_seq = ?4 AND id > ?5))))
                 ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                 LIMIT ?6",
                params![room_id, snd, ts, seq, id, limit as i64],
            ),
            None => self.query_messages_sql(
                "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                        outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
                 FROM messages
                 WHERE room_id = ?1
                   AND (sent_ts > ?2 OR (sent_ts = ?2 AND (sort_seq > ?3 OR (sort_seq = ?3 AND id > ?4))))
                 ORDER BY sent_ts ASC, sort_seq ASC, id ASC
                 LIMIT ?5",
                params![room_id, ts, seq, id, limit as i64],
            ),
        }
    }

    /// Fetch a single message by primary key `messages.id`.
    pub fn get_message_by_id(&self, id: i64) -> Result<Option<MessageRow>> {
        let mut rows = self.query_messages_sql(
            "SELECT id, msg_key, room_id, sender, server_id, msg_type, sub_type, sent_ts, sort_seq,
                    outgoing, recalled, text, reply_to_key, forwarded_json, note, tags_json
             FROM messages WHERE id = ?1",
            [id],
        )?;
        Ok(rows.pop())
    }

    /// Filter-only message query used when the user searches by room/sender/date/kind without a text keyword.
    pub fn filter_messages(
        &self,
        q: &crate::search::MessageSearchQuery,
    ) -> Result<crate::search::MessageSearchResponse> {
        let build_where = |skip: Option<&str>| -> (Vec<String>, Vec<rusqlite::types::Value>) {
            let mut conds: Vec<String> = Vec::new();
            let mut binds: Vec<rusqlite::types::Value> = Vec::new();
            if skip != Some("room") {
                if let Some(room) = q.room.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(rusqlite::types::Value::Text(room.to_string()));
                    conds.push(format!("m.room_id = ?{}", binds.len()));
                }
            }
            if skip != Some("sender") {
                if let Some(sender) = q.sender.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    binds.push(rusqlite::types::Value::Text(sender.to_string()));
                    conds.push(format!("m.sender = ?{}", binds.len()));
                }
            }
            if skip != Some("month") {
                if let Some(after) = q.after {
                    binds.push(rusqlite::types::Value::Integer(after));
                    conds.push(format!("m.sent_ts >= ?{}", binds.len()));
                }
                if let Some(before) = q.before {
                    binds.push(rusqlite::types::Value::Integer(before));
                    conds.push(format!("m.sent_ts < ?{}", binds.len()));
                }
            }
            if q.has_image || q.same_image {
                conds.push(
                    "EXISTS (SELECT 1 FROM message_attachments ma WHERE ma.message_id = m.id AND ma.role = 'image')"
                        .to_string(),
                );
            }
            if skip != Some("kind") {
                if let Some(kind) = q.kind.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(expr) = kind_sql_predicate(kind) {
                        conds.push(expr.to_string());
                    }
                }
            }
            (conds, binds)
        };

        let (conds, binds) = build_where(None);
        if conds.is_empty() {
            return Ok(crate::search::MessageSearchResponse {
                total: 0,
                facets: crate::search::StructuredFacets::default(),
                hits: Vec::new(),
                next_cursor: None,
            });
        }

        let where_sql = conds.join(" AND ");
        let is_cursor_page = q.cursor.as_deref().is_some_and(|c| !c.trim().is_empty());
        let total: usize = if is_cursor_page {
            0
        } else {
            self.conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM messages m WHERE {where_sql}"),
                    rusqlite::params_from_iter(binds.iter()),
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize
        };

        // Disjunctive facets: room, sender, month, kind. Skipped when facets are disabled or
        // paginating via cursor.
        let mut facets = crate::search::StructuredFacets::default();
        if !q.skip_facets && !is_cursor_page {
            {
                let (rc, rb) = build_where(Some("room"));
                let w = if rc.is_empty() {
                    "1=1".to_string()
                } else {
                    rc.join(" AND ")
                };
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT m.room_id, COUNT(*) FROM messages m WHERE {w} GROUP BY m.room_id"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(rb.iter()))?;
                while let Some(r) = rows.next()? {
                    facets.room.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
                }
            }
            {
                let (sc, sb) = build_where(Some("sender"));
                let w = if sc.is_empty() {
                    "1=1".to_string()
                } else {
                    sc.join(" AND ")
                };
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT m.sender, COUNT(*) FROM messages m WHERE {w} GROUP BY m.sender"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(sb.iter()))?;
                while let Some(r) = rows.next()? {
                    facets
                        .sender
                        .insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
                }
            }
            {
                let (mc, mb) = build_where(Some("month"));
                let w = if mc.is_empty() {
                    "1=1".to_string()
                } else {
                    mc.join(" AND ")
                };
                let mut stmt = self.conn.prepare(&format!(
                    "SELECT strftime('%Y-%m', m.sent_ts, 'unixepoch') AS ym, COUNT(*) FROM messages m WHERE {w} GROUP BY ym"
                ))?;
                let mut rows = stmt.query(rusqlite::params_from_iter(mb.iter()))?;
                while let Some(r) = rows.next()? {
                    if let Ok(Some(ym)) = r.get::<_, Option<String>>(0) {
                        facets.month.insert(ym, r.get::<_, i64>(1)?.max(0) as usize);
                    }
                }
            }
            {
                let (kc, kb) = build_where(Some("kind"));
                let base_w = if kc.is_empty() {
                    "1=1".to_string()
                } else {
                    kc.join(" AND ")
                };
                for k in ["body", "ocr", "voice", "forward", "file"] {
                    if let Some(pred) = kind_sql_predicate(k) {
                        let cnt: i64 = self.conn.query_row(
                            &format!("SELECT COUNT(*) FROM messages m WHERE {base_w} AND {pred}"),
                            rusqlite::params_from_iter(kb.iter()),
                            |r| r.get(0),
                        )?;
                        if cnt > 0 {
                            facets.kind.insert(k.to_string(), cnt as usize);
                        }
                    }
                }
            }
        }

        let limit = if q.limit == 0 { 30 } else { q.limit.min(200) };
        let mut hit_conds = conds;
        let mut hit_binds = binds;
        if let Some(cur) = q.cursor.as_deref().and_then(parse_sql_msg_cursor) {
            let i1 = hit_binds.len() + 1;
            let i2 = i1 + 1;
            let i3 = i1 + 2;
            hit_binds.push(rusqlite::types::Value::Integer(cur.0));
            hit_binds.push(rusqlite::types::Value::Integer(cur.1));
            hit_binds.push(rusqlite::types::Value::Integer(cur.2));
            hit_conds.push(format!(
                "(m.sent_ts < ?{i1} OR (m.sent_ts = ?{i1} AND (m.sort_seq < ?{i2} OR (m.sort_seq = ?{i2} AND m.id < ?{i3}))))"
            ));
        }
        hit_binds.push(rusqlite::types::Value::Integer((limit + 1) as i64));
        let hit_where = hit_conds.join(" AND ");
        let hit_sql = format!(
            "SELECT m.id, m.msg_key, m.room_id, m.sender, m.sent_ts, m.sort_seq, m.recalled, m.text, m.forwarded_json
             FROM messages m
             WHERE {hit_where}
             ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
             LIMIT ?{}",
            hit_binds.len()
        );
        struct RawFilterRow {
            id: i64,
            msg_key: String,
            room_id: String,
            sender: String,
            sent_ts: i64,
            sort_seq: i64,
            recalled: bool,
            text: String,
            forwarded_json: Option<String>,
        }
        let mut raw_rows: Vec<RawFilterRow> = Vec::with_capacity(limit);
        let mut has_more = false;
        {
            let mut stmt = self.conn.prepare(&hit_sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(hit_binds.iter()))?;
            while let Some(r) = rows.next()? {
                if raw_rows.len() >= limit {
                    has_more = true;
                    break;
                }
                raw_rows.push(RawFilterRow {
                    id: r.get(0)?,
                    msg_key: r.get(1)?,
                    room_id: r.get(2)?,
                    sender: r.get(3)?,
                    sent_ts: r.get(4)?,
                    sort_seq: r.get(5)?,
                    recalled: r.get::<_, i64>(6)? != 0,
                    text: r.get(7)?,
                    forwarded_json: r.get(8)?,
                });
            }
        }

        let want_kind = q.kind.as_deref().unwrap_or("");
        let need_atts = matches!(want_kind, "ocr" | "voice" | "file")
            || (want_kind != "forward" && q.has_image);
        let mut atts_by_msg = if need_atts && !raw_rows.is_empty() {
            let ids: Vec<i64> = raw_rows.iter().map(|r| r.id).collect();
            self.attachments_for_messages(&ids)?
        } else {
            HashMap::new()
        };

        let mut hits = Vec::with_capacity(raw_rows.len());
        let mut last_cursor_tuple: Option<(i64, i64, i64)> = None;
        let to_hit_att = |a: &AttachmentRow| crate::search::SearchHitAttachment {
            blob_sha256: a.blob_sha256.clone(),
            thumb_sha256: a.thumb_sha256.clone(),
            filename: a.filename.clone(),
            size_bytes: a.bytes,
            mime: a.mime.clone(),
            width: a.width,
            height: a.height,
        };
        for r in raw_rows {
            let id = r.id;
            let sent_ts = r.sent_ts;
            let sort_seq = r.sort_seq;
            let text = r.text;
            let forwarded_json = r.forwarded_json;
            let mut snippets = Vec::new();
            let mut hit_attachment: Option<crate::search::SearchHitAttachment> = None;
            let mut forward_title: Option<String> = None;
            let row_atts = atts_by_msg.remove(&id).unwrap_or_default();
            if want_kind == "ocr" {
                for a in row_atts {
                    if let Some(ocr) = a.ocr_text.as_deref().filter(|s| !s.trim().is_empty()) {
                        hit_attachment = Some(to_hit_att(&a));
                        snippets.push(crate::search::Snippet {
                            kind: "ocr".to_string(),
                            text: ocr.to_string(),
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "voice" {
                for a in row_atts {
                    if let Some(tr) = a.transcript_text.filter(|s| !s.trim().is_empty()) {
                        snippets.push(crate::search::Snippet {
                            kind: "voice".to_string(),
                            text: tr,
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "file" {
                for a in row_atts {
                    if let Some(fname) = a.filename.as_deref().filter(|s| !s.trim().is_empty()) {
                        hit_attachment = Some(to_hit_att(&a));
                        snippets.push(crate::search::Snippet {
                            kind: "file".to_string(),
                            text: fname.to_string(),
                            spans: Vec::new(),
                            offset_ms: None,
                        });
                        break;
                    }
                }
            } else if want_kind == "forward" {
                let fwd_preview = forwarded_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
                    .and_then(|arr| {
                        arr.first().map(|it| {
                            let who = it.get("sender").and_then(|v| v.as_str()).unwrap_or("");
                            let txt = it.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if who.is_empty() {
                                txt.to_string()
                            } else {
                                format!("{who}：{txt}")
                            }
                        })
                    })
                    .unwrap_or_else(|| text.clone());
                forward_title = text
                    .lines()
                    .next()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                snippets.push(crate::search::Snippet {
                    kind: "forward".to_string(),
                    text: fwd_preview,
                    spans: Vec::new(),
                    offset_ms: None,
                });
            } else {
                if q.has_image {
                    if let Some(img_att) = row_atts.into_iter().find(|a| a.role == "image") {
                        hit_attachment = Some(to_hit_att(&img_att));
                        if let Some(ocr) = img_att.ocr_text.filter(|s| !s.trim().is_empty()) {
                            snippets.push(crate::search::Snippet {
                                kind: "ocr".to_string(),
                                text: ocr,
                                spans: Vec::new(),
                                offset_ms: None,
                            });
                        }
                    }
                }
                if snippets.is_empty() && !text.trim().is_empty() {
                    snippets.push(crate::search::Snippet {
                        kind: "body".to_string(),
                        text,
                        spans: Vec::new(),
                        offset_ms: None,
                    });
                }
            }
            last_cursor_tuple = Some((sent_ts, sort_seq, id));
            hits.push(crate::search::MessageHit {
                id,
                msg_key: r.msg_key,
                room_id: r.room_id,
                sender: r.sender,
                sent_ts,
                recalled: r.recalled,
                snippets,
                attachment: hit_attachment,
                forward_title,
            });
        }

        let next_cursor = if has_more {
            last_cursor_tuple.map(|(ts, seq, id)| format!("s:{ts}:{seq}:{id}"))
        } else {
            None
        };

        Ok(crate::search::MessageSearchResponse {
            total,
            facets,
            hits,
            next_cursor,
        })
    }

    fn query_messages_sql<P: rusqlite::Params>(
        &self,
        sql: &str,
        params: P,
    ) -> Result<Vec<MessageRow>> {
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params)?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(MessageRow {
                id: r.get(0)?,
                msg_key: r.get(1)?,
                room_id: r.get(2)?,
                sender: r.get(3)?,
                server_id: r.get(4)?,
                msg_type: r.get(5)?,
                sub_type: r.get(6)?,
                sent_ts: r.get(7)?,
                sort_seq: r.get(8)?,
                outgoing: r.get::<_, i64>(9)? != 0,
                recalled: r.get::<_, i64>(10)? != 0,
                text: r.get(11)?,
                reply_to_key: r.get(12)?,
                forwarded_json: r.get(13)?,
                note: r.get(14)?,
                tags_json: r.get(15)?,
                attachments: Vec::new(),
            });
        }
        if !out.is_empty() {
            let ids: Vec<i64> = out.iter().map(|m| m.id).collect();
            let mut by_msg = self.attachments_for_messages(&ids)?;
            for m in &mut out {
                if let Some(atts) = by_msg.remove(&m.id) {
                    m.attachments = atts;
                }
            }
        }
        Ok(out)
    }

    /// Batch-fetch attachments for a slice of message IDs in a single query instead of N+1.
    pub fn attachments_for_messages(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<AttachmentRow>>> {
        let mut by_msg: HashMap<i64, Vec<AttachmentRow>> = HashMap::new();
        if message_ids.is_empty() {
            return Ok(by_msg);
        }
        for chunk in message_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT ma.message_id, ma.slot, ma.role, ma.quality, ma.blob_sha256, ma.thumb_sha256,
                        ma.filename, ma.duration_ms, ma.width, ma.height,
                        b.status, b.mime, b.bytes, b.enrich_model, b.ocr_text, b.transcript_text,
                        b.transcript_segments_json
                 FROM message_attachments ma
                 LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
                 WHERE ma.message_id IN ({placeholders})
                 ORDER BY ma.message_id, ma.slot"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = rows.next()? {
                let mid: i64 = r.get(0)?;
                by_msg.entry(mid).or_default().push(AttachmentRow {
                    slot: r.get(1)?,
                    role: r.get(2)?,
                    quality: r.get(3)?,
                    blob_sha256: r.get(4)?,
                    thumb_sha256: r.get(5)?,
                    filename: r.get(6)?,
                    duration_ms: r.get(7)?,
                    width: r.get(8)?,
                    height: r.get(9)?,
                    blob_status: r.get(10)?,
                    mime: r.get(11)?,
                    bytes: r.get(12)?,
                    enrich_model: r.get(13)?,
                    ocr_text: r.get(14)?,
                    transcript_text: r.get(15)?,
                    transcript_segments_json: r.get(16)?,
                });
            }
        }
        Ok(by_msg)
    }

    pub fn attachments_for_message(&self, message_id: i64) -> Result<Vec<AttachmentRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT ma.slot, ma.role, ma.quality, ma.blob_sha256, ma.thumb_sha256,
                    ma.filename, ma.duration_ms, ma.width, ma.height,
                    b.status, b.mime, b.bytes, b.enrich_model, b.ocr_text, b.transcript_text,
                    b.transcript_segments_json
             FROM message_attachments ma
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             WHERE ma.message_id = ?1
             ORDER BY ma.slot",
        )?;
        let mut rows = stmt.query([message_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(AttachmentRow {
                slot: r.get(0)?,
                role: r.get(1)?,
                quality: r.get(2)?,
                blob_sha256: r.get(3)?,
                thumb_sha256: r.get(4)?,
                filename: r.get(5)?,
                duration_ms: r.get(6)?,
                width: r.get(7)?,
                height: r.get(8)?,
                blob_status: r.get(9)?,
                mime: r.get(10)?,
                bytes: r.get(11)?,
                enrich_model: r.get(12)?,
                ocr_text: r.get(13)?,
                transcript_text: r.get(14)?,
                transcript_segments_json: r.get(15)?,
            });
        }
        Ok(out)
    }

    /// Best-effort creation/cleanup of read-performance indexes on startup when the archive is
    /// writable. Checks `PRAGMA user_version` read-only first so up-to-date archives take zero
    /// write locks.
    pub fn ensure_web_read_indexes(root: &Path) {
        let Ok(ro) = Self::open_readonly(root) else {
            return;
        };
        let ver: i64 = ro
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap_or(0);
        drop(ro);
        if ver < EXTENSIONS_VERSION {
            let _ = Self::open(root);
        }
    }

    /// Lightweight active-room metadata scan (from `room_stats` + `contacts`, touching zero rows
    /// of `messages`) used as phase 1 of `/api/rooms?q=...` search before hydrating only matched IDs.
    pub fn list_room_search_candidates(
        &self,
        kind: Option<&str>,
        pinned_only: bool,
    ) -> Result<Vec<RoomSearchCandidate>> {
        let kind_filter = kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let pinned_flag: i64 = if pinned_only { 1 } else { 0 };

        let sql = "SELECT rs.room_id,
                          COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rs.room_id) AS title,
                          COALESCE(c.kind,
                            CASE
                              WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                              WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                              WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                              ELSE 'person'
                            END) AS kind,
                          c.pinned_ts,
                          rs.last_ts
                   FROM room_stats rs
                   LEFT JOIN contacts c ON c.handle = rs.room_id
                   WHERE rs.msg_count > 0
                     AND (?1 IS NULL OR COALESCE(c.kind,
                          CASE
                            WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                            WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                            WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                            ELSE 'person'
                          END) = ?1)
                     AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))";
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params![kind_filter, pinned_flag])?;
        let mut out = Vec::new();
        let mut unnamed_indices: Vec<usize> = Vec::new();
        while let Some(r) = rows.next()? {
            let room_id: String = r.get(0)?;
            let mut title: String = r.get(1)?;
            let mut kind: String = r.get(2)?;
            let mut needs_synth = false;
            if title == room_id {
                if let Some((sys_name, sys_kind)) = known_system_contact(&room_id) {
                    title = sys_name.to_string();
                    if kind == "person" {
                        kind = sys_kind.to_string();
                    }
                } else if room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom") {
                    needs_synth = true;
                }
            }
            if needs_synth {
                unnamed_indices.push(out.len());
            }
            out.push(RoomSearchCandidate {
                room_id,
                title,
                kind,
                pinned_ts: r.get(3)?,
                last_ts: r.get(4)?,
            });
        }
        if !unnamed_indices.is_empty() {
            let mut synth_titles = {
                let unnamed_ids: Vec<&str> = unnamed_indices
                    .iter()
                    .map(|&idx| out[idx].room_id.as_str())
                    .collect();
                self.synthesize_group_titles_batch(&unnamed_ids)
            };
            for idx in unnamed_indices {
                if let Some(synth) = synth_titles.remove(&out[idx].room_id) {
                    out[idx].title = synth;
                }
            }
        }
        Ok(out)
    }

    /// Hydrate full [`RoomSummary`] rows (including `last_preview`, `first_ts`, `member_count`)
    /// strictly for the given `room_ids` slice.
    pub fn load_room_summaries_by_ids(
        &self,
        room_ids: &[String],
    ) -> Result<HashMap<String, RoomSummary>> {
        let mut map = HashMap::with_capacity(room_ids.len());
        if room_ids.is_empty() {
            return Ok(map);
        }

        for chunk in room_ids.chunks(400) {
            let placeholders = (1..=chunk.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "WITH page AS (
                    SELECT rs.room_id, rs.msg_count, rs.last_ts,
                           c.remark, c.nickname,
                           COALESCE(c.kind,
                             CASE
                               WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                               WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                               WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                               ELSE 'person'
                             END) AS kind,
                           c.avatar_sha256,
                           c.announcement, c.announcement_editor, c.announcement_ts,
                           c.owner, c.signature, c.region, c.labels_json,
                           c.pinned_ts, COALESCE(c.is_hidden, 0) AS is_hidden, c.draft,
                           (SELECT lm.id FROM messages lm
                            WHERE lm.room_id = rs.room_id
                            ORDER BY lm.sent_ts DESC, lm.sort_seq DESC, lm.id DESC
                            LIMIT 1) AS last_msg_id
                    FROM room_stats rs
                    LEFT JOIN contacts c ON c.handle = rs.room_id
                    WHERE rs.room_id IN ({placeholders})
                )
                SELECT p.room_id,
                       COALESCE(NULLIF(p.remark,''), NULLIF(p.nickname,''), p.room_id) AS title,
                       p.kind,
                       p.avatar_sha256,
                       p.announcement,
                       p.announcement_editor,
                       p.announcement_ts,
                       p.owner,
                       p.signature,
                       p.region,
                       p.labels_json,
                       p.pinned_ts,
                       p.is_hidden,
                       p.draft,
                       (SELECT COUNT(*) FROM room_members rm WHERE rm.room_id = p.room_id) AS member_count,
                       p.msg_count,
                       (SELECT MIN(fm.sent_ts) FROM messages fm WHERE fm.room_id = p.room_id) AS first_ts,
                       p.last_ts,
                       CASE
                         WHEN lm.id IS NULL THEN NULL
                         WHEN lm.text != '' THEN lm.text
                         ELSE (SELECT CASE ma.role
                                 WHEN 'image' THEN '[图片]'
                                 WHEN 'voice' THEN '[语音]'
                                 WHEN 'video' THEN '[视频]'
                                 WHEN 'file'  THEN COALESCE('[文件] ' || ma.filename, '[文件]')
                                 ELSE ''
                               END
                               FROM message_attachments ma
                               WHERE ma.message_id = lm.id
                               ORDER BY ma.slot LIMIT 1)
                       END AS last_preview,
                       CASE
                         WHEN lm.id IS NULL THEN NULL
                         ELSE COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), lm.sender)
                       END AS last_sender_name,
                       lm.msg_type AS last_msg_type
                FROM page p
                LEFT JOIN messages lm ON lm.id = p.last_msg_id
                LEFT JOIN contacts sc ON sc.handle = lm.sender"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            let mut items = collect_room_summaries(&mut rows)?;
            self.enrich_room_display_titles(&mut items);
            for item in items {
                map.insert(item.room_id.clone(), item);
            }
        }
        Ok(map)
    }

    pub fn list_rooms(&self, limit: usize) -> Result<Vec<RoomSummary>> {
        let (_, page) = self.list_rooms_page(None, false, 0, limit)?;
        Ok(page)
    }

    /// Paginated, SQL-filtered room list returning `(total, items)` with a single
    /// last-message lookup per room in the page.
    pub fn list_rooms_page(
        &self,
        kind: Option<&str>,
        pinned_only: bool,
        offset: usize,
        limit: usize,
    ) -> Result<(usize, Vec<RoomSummary>)> {
        let kind_filter = kind
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let pinned_flag: i64 = if pinned_only { 1 } else { 0 };

        let total: usize = self
            .conn
            .query_row(
                    "SELECT COUNT(*)
                     FROM room_stats rs
                     LEFT JOIN contacts c ON c.handle = rs.room_id
                     WHERE rs.msg_count > 0
                       AND (?1 IS NULL OR COALESCE(c.kind,
                            CASE
                              WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                              WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                              WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                              ELSE 'person'
                            END) = ?1)
                       AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))",
                    params![kind_filter, pinned_flag],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize;

            let sql = "WITH page AS MATERIALIZED (
                SELECT rs.room_id, rs.msg_count, rs.last_ts,
                       c.remark, c.nickname,
                       COALESCE(c.kind,
                         CASE
                           WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                           WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                           WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                           ELSE 'person'
                         END) AS kind,
                       c.avatar_sha256,
                       c.announcement, c.announcement_editor, c.announcement_ts,
                       c.owner, c.signature, c.region, c.labels_json,
                       c.pinned_ts, COALESCE(c.is_hidden, 0) AS is_hidden, c.draft
                FROM room_stats rs
                LEFT JOIN contacts c ON c.handle = rs.room_id
                WHERE rs.msg_count > 0
                  AND (?1 IS NULL OR COALESCE(c.kind,
                       CASE
                         WHEN rs.room_id LIKE '%@chatroom' OR rs.room_id LIKE '%@im.chatroom' THEN 'group'
                         WHEN rs.room_id LIKE 'gh_%' THEN 'biz'
                         WHEN rs.room_id IN ('brandservicebox@hardcode', 'brandprivatemsg@hardcode', 'notifymessage', 'weixin', 'fmessage') THEN 'service'
                         ELSE 'person'
                       END) = ?1)
                  AND (?2 = 0 OR (c.pinned_ts IS NOT NULL AND c.pinned_ts > 0))
                ORDER BY (CASE WHEN c.pinned_ts IS NOT NULL AND c.pinned_ts > 0 THEN 1 ELSE 0 END) DESC,
                         rs.last_ts DESC,
                         rs.room_id ASC
                LIMIT ?3 OFFSET ?4
            ),
            hydrated AS (
                SELECT p.*,
                       (SELECT lm.id FROM messages lm
                        WHERE lm.room_id = p.room_id
                        ORDER BY lm.sent_ts DESC, lm.sort_seq DESC, lm.id DESC
                        LIMIT 1) AS last_msg_id
                FROM page p
            )
            SELECT h.room_id,
                   COALESCE(NULLIF(h.remark,''), NULLIF(h.nickname,''), h.room_id) AS title,
                   h.kind,
                   h.avatar_sha256,
                   h.announcement,
                   h.announcement_editor,
                   h.announcement_ts,
                   h.owner,
                   h.signature,
                   h.region,
                   h.labels_json,
                   h.pinned_ts,
                   h.is_hidden,
                   h.draft,
                   (SELECT COUNT(*) FROM room_members rm WHERE rm.room_id = h.room_id) AS member_count,
                   h.msg_count,
                   (SELECT MIN(fm.sent_ts) FROM messages fm WHERE fm.room_id = h.room_id) AS first_ts,
                   h.last_ts,
                   CASE
                     WHEN lm.id IS NULL THEN NULL
                     WHEN lm.text != '' THEN lm.text
                     ELSE (SELECT CASE ma.role
                             WHEN 'image' THEN '[图片]'
                             WHEN 'voice' THEN '[语音]'
                             WHEN 'video' THEN '[视频]'
                             WHEN 'file'  THEN COALESCE('[文件] ' || ma.filename, '[文件]')
                             ELSE ''
                           END
                           FROM message_attachments ma
                           WHERE ma.message_id = lm.id
                           ORDER BY ma.slot LIMIT 1)
                   END AS last_preview,
                   CASE
                     WHEN lm.id IS NULL THEN NULL
                     ELSE COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), lm.sender)
                   END AS last_sender_name,
                   lm.msg_type AS last_msg_type
            FROM hydrated h
            LEFT JOIN messages lm ON lm.id = h.last_msg_id
            LEFT JOIN contacts sc ON sc.handle = lm.sender
            ORDER BY (CASE WHEN h.pinned_ts IS NOT NULL AND h.pinned_ts > 0 THEN 1 ELSE 0 END) DESC,
                     h.last_ts DESC,
                     h.room_id ASC";
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = stmt.query(params![
                kind_filter,
                pinned_flag,
                limit as i64,
                offset as i64
            ])?;
            let mut items = collect_room_summaries(&mut rows)?;
            self.enrich_room_display_titles(&mut items);
            Ok((total, items))
    }

    pub fn set_room_pinned(&mut self, room_id: &str, pinned: bool) -> Result<Option<i64>> {
        let now = now_ms();
        let pinned_ts = pinned.then_some(now / 1000);
        let kind = if room_id.ends_with("@chatroom") {
            "group"
        } else if room_id.starts_with("gh_") {
            "biz"
        } else {
            "person"
        };
        self.conn.execute(
            "INSERT INTO contacts (handle, kind, pinned_ts, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(handle) DO UPDATE SET
               pinned_ts = ?3,
               updated_ms = excluded.updated_ms",
            params![room_id, kind, pinned_ts, now],
        )?;
        Ok(pinned_ts)
    }

    pub fn list_room_members(&self, room_id: &str) -> Result<Vec<RoomMemberRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT rm.member_id,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rm.member_id) AS display_name,
                    rm.display_name AS room_nick,
                    c.avatar_sha256,
                    CASE WHEN g.owner = rm.member_id THEN 1 ELSE 0 END AS is_owner
             FROM room_members rm
             LEFT JOIN contacts c ON c.handle = rm.member_id
             LEFT JOIN contacts g ON g.handle = rm.room_id
             WHERE rm.room_id = ?1
             ORDER BY is_owner DESC, display_name ASC",
        )?;
        let mut rows = stmt.query([room_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(RoomMemberRow {
                member_id: r.get(0)?,
                display_name: r.get(1)?,
                room_nickname: r.get(2)?,
                avatar_sha256: r.get(3)?,
                is_owner: r.get::<_, i64>(4)? != 0,
            });
        }
        Ok(out)
    }

    pub fn contact_profile(&self, handle: &str) -> Result<Option<ContactProfile>> {
        let row = self
            .conn
            .query_row(
                "SELECT handle, kind, alias_id, nickname, remark, avatar_sha256, signature, region, labels_json, extra_json
                 FROM contacts WHERE handle = ?1",
                [handle],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            handle,
            kind,
            alias_id,
            nickname,
            remark,
            avatar_sha256,
            signature,
            region,
            labels_json,
            extra_json,
        )) = row
        else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT rm.room_id, COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), rm.room_id)
             FROM room_members rm
             LEFT JOIN contacts c ON c.handle = rm.room_id
             WHERE rm.member_id = ?1
             ORDER BY 2 ASC",
        )?;
        let shared_rooms: Vec<(String, String)> = stmt
            .query_map([&handle], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_dm: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM room_stats WHERE room_id = ?1 AND msg_count > 0)",
                [&handle],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            != 0;
        let dm_room_id = has_dm.then(|| handle.clone());
        // Split `WHERE sender = ?1 OR room_id = ?1` into separate single-seek MIN/MAX index lookups
        // (`idx_messages_timeline` for `room_id`, `idx_messages_sender_ts` for `sender`) to avoid
        // full-table scans on large archives.
        let room_min: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(sent_ts) FROM messages WHERE room_id = ?1",
                [&handle],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let room_max: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(sent_ts) FROM messages WHERE room_id = ?1",
                [&handle],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let (sender_min, sender_max) = if is_group_room_id(&handle) {
            (None, None)
        } else {
            let smin: Option<i64> = self
                .conn
                .query_row(
                    "SELECT MIN(sent_ts) FROM messages WHERE sender = ?1",
                    [&handle],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            let smax: Option<i64> = self
                .conn
                .query_row(
                    "SELECT MAX(sent_ts) FROM messages WHERE sender = ?1",
                    [&handle],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            (smin, smax)
        };
        let first_ts = match (room_min, sender_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let last_ts = match (room_max, sender_max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        Ok(Some(ContactProfile {
            handle,
            kind,
            alias_id,
            nickname,
            remark,
            avatar_sha256,
            signature,
            region,
            labels_json,
            extra_json,
            dm_room_id,
            first_ts,
            last_ts,
            shared_rooms,
        }))
    }

    pub fn transfer_status_map(&self) -> Result<HashMap<(String, i64), (String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT room_id, server_id, kind, COALESCE(status_code, 0)
             FROM transfers WHERE room_id IS NOT NULL AND server_id IS NOT NULL",
        )?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            map.insert((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?));
        }
        Ok(map)
    }

    /// Targeted transfer status lookup for a page of messages using `idx_transfers_room_srv`
    /// instead of scanning the entire `transfers` table.
    pub fn transfer_statuses_for_messages(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<(String, i64), (String, i64)>> {
        let mut out = HashMap::new();
        let candidates: Vec<(&str, i64)> = rows
            .iter()
            .filter_map(|m| {
                if m.msg_type == 49 && (m.sub_type == 2000 || m.sub_type == 2001) {
                    m.server_id.map(|sid| (m.room_id.as_str(), sid))
                } else {
                    None
                }
            })
            .collect();
        if candidates.is_empty() {
            return Ok(out);
        }
        let mut stmt = self.conn.prepare(
            "SELECT kind, COALESCE(status_code, 0)
             FROM transfers
             WHERE room_id = ?1 AND server_id = ?2
             LIMIT 1",
        )?;
        for (room_id, sid) in candidates {
            if let Ok((kind, status)) =
                stmt.query_row(params![room_id, sid], |r| Ok((r.get(0)?, r.get(1)?)))
            {
                out.insert((room_id.to_string(), sid), (kind, status));
            }
        }
        Ok(out)
    }

    /// Targeted rich transfer / red-envelope metadata lookup for a page of messages,
    /// combining `transfers` table state with `<wcpayinfo>` XML tags (`payer_username`,
    /// `receiver_username`, `paysubtype`, `transferid`) so group transfers and receipt
    /// confirmation bubbles always carry accurate parties and settlement status.
    pub fn transfer_info_for_messages(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, MessageTransferInfo>> {
        let mut out = HashMap::new();
        let candidates: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| m.msg_type == 49 && matches!(m.sub_type, 2000 | 2001 | 2003))
            .collect();
        if candidates.is_empty() {
            return Ok(out);
        }
        let mut by_room_srv = self.conn.prepare(
            "SELECT kind, payer, receiver, status_code
             FROM transfers
             WHERE room_id = ?1 AND server_id = ?2
             LIMIT 1",
        )?;
        let mut by_tid = self.conn.prepare(
            "SELECT kind, payer, receiver, status_code
             FROM transfers
             WHERE transfer_id = ?1
             LIMIT 1",
        )?;

        let sub2000_ids: Vec<i64> = candidates
            .iter()
            .filter(|m| m.sub_type == 2000)
            .map(|m| m.id)
            .collect();
        let mut xml_by_id = HashMap::with_capacity(sub2000_ids.len());
        for chunk in sub2000_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let meta_json: Option<String> = r.get(1)?;
                if let Some(meta) = parse_message_meta(meta_json.as_deref()) {
                    xml_by_id.insert(
                        id,
                        crate::wechat::rich::ParsedTransfer {
                            amount: meta.transfer_amount,
                            memo: meta.transfer_memo,
                            pay_subtype: meta.pay_subtype,
                            transfer_id: meta.transfer_id,
                            payer: meta.transfer_payer,
                            receiver: meta.transfer_receiver,
                        },
                    );
                    continue;
                }
                let raw = resolve_raw_json(r.get(2)?, r.get::<_, Option<Vec<u8>>>(3)?.as_deref());
                if let Some(c) = extract_raw_json_content(&raw) {
                    xml_by_id.insert(id, crate::wechat::rich::extract_transfer_details(&c));
                }
            }
        }

        for m in candidates {
            let db_hit: Option<(String, Option<String>, Option<String>, Option<i64>)> = m
                .server_id
                .and_then(|sid| {
                    by_room_srv
                        .query_row(params![&m.room_id, sid], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                        })
                        .ok()
                });

            if m.sub_type != 2000 {
                if let Some((kind, payer, receiver, status_code)) = db_hit {
                    out.insert(
                        m.id,
                        MessageTransferInfo {
                            kind,
                            status_code,
                            payer: non_empty_opt(payer),
                            receiver: non_empty_opt(receiver),
                            pay_subtype: None,
                        },
                    );
                }
                continue;
            }

            let xml_parsed = xml_by_id.remove(&m.id);

            let db_hit = db_hit.or_else(|| {
                let tid = xml_parsed.as_ref().and_then(|p| p.transfer_id.as_deref())?;
                by_tid
                    .query_row([tid], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .ok()
            });

            let pay_subtype = xml_parsed.as_ref().and_then(|p| p.pay_subtype.clone());
            let is_receipt = matches!(pay_subtype.as_deref(), Some("3" | "4"));
            let xml_status =
                crate::wechat::rich::transfer_status_code_from_subtype(pay_subtype.as_deref());

            let (db_payer, db_receiver, db_status) = match db_hit {
                Some((_, p, r, sc)) => (non_empty_opt(p), non_empty_opt(r), sc),
                None => (None, None, None),
            };

            let sender_person = (!m.sender.trim().is_empty() && !is_group_room_id(&m.sender))
                .then(|| m.sender.clone());
            let payer = db_payer
                .or_else(|| xml_parsed.as_ref().and_then(|p| p.payer.clone()))
                .or_else(|| (!is_receipt).then_some(sender_person.clone()).flatten());
            let receiver = db_receiver
                .or_else(|| xml_parsed.as_ref().and_then(|p| p.receiver.clone()))
                .or_else(|| is_receipt.then_some(sender_person).flatten());

            let status_code = if is_receipt {
                xml_status.or(db_status)
            } else {
                refine_transfer_status_code("transfer", db_status, xml_status)
            };

            out.insert(
                m.id,
                MessageTransferInfo {
                    kind: "transfer".to_string(),
                    status_code,
                    payer,
                    receiver,
                    pay_subtype,
                },
            );
        }
        Ok(out)
    }

    pub fn emoticon_blob_map(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT md5, blob_sha256 FROM emoticons WHERE blob_sha256 IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            map.insert(r.get::<_, String>(0)?.to_ascii_lowercase(), r.get(1)?);
        }
        Ok(map)
    }

    /// Resolve `<emoji md5="...">` -> archived `emoticons.blob_sha256` for a batch of sticker messages
    /// using batched `WHERE id IN (...)` and primary-key `WHERE md5 IN (...)` lookups.
    pub fn message_sticker_blobs(&self, rows: &[MessageRow]) -> Result<HashMap<i64, String>> {
        let sticker_ids: Vec<i64> = rows
            .iter()
            .filter(|m| m.msg_type == 47 || (m.msg_type == 49 && m.sub_type == 8))
            .map(|m| m.id)
            .collect();
        if sticker_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut msg_md5s: Vec<(i64, String)> = Vec::with_capacity(sticker_ids.len());
        let mut unique_md5s: Vec<String> = Vec::with_capacity(sticker_ids.len());
        let mut seen_md5s: HashSet<String> = HashSet::with_capacity(sticker_ids.len());
        for chunk in sticker_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let meta_json: Option<String> = r.get(1)?;
                let md5 = parse_message_meta(meta_json.as_deref())
                    .and_then(|m| m.sticker_md5)
                    .or_else(|| {
                        let raw = resolve_raw_json(
                            r.get(2).ok()?,
                            r.get::<_, Option<Vec<u8>>>(3).ok()?.as_deref(),
                        );
                        let body = extract_raw_json_content(&raw).unwrap_or(raw);
                        crate::wechat::emoticons::extract_xml_attr(&body, "md5")
                    });
                if let Some(md5) = md5 {
                    let low = md5.to_ascii_lowercase();
                    if seen_md5s.insert(low.clone()) {
                        unique_md5s.push(low.clone());
                    }
                    msg_md5s.push((id, low));
                }
            }
        }
        if msg_md5s.is_empty() {
            return Ok(HashMap::new());
        }

        let mut md5_to_sha: HashMap<String, String> = HashMap::with_capacity(unique_md5s.len());
        for chunk in unique_md5s.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT md5, blob_sha256 FROM emoticons
                 WHERE md5 IN ({placeholders}) AND blob_sha256 IS NOT NULL"
            );
            let mut em_stmt = self.conn.prepare(&sql)?;
            let mut qrows = em_stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(r) = qrows.next()? {
                md5_to_sha.insert(r.get::<_, String>(0)?, r.get::<_, String>(1)?);
            }
        }

        let mut out = HashMap::with_capacity(msg_md5s.len());
        for (id, low) in msg_md5s {
            if let Some(sha) = md5_to_sha.get(&low) {
                out.insert(id, sha.clone());
            }
        }
        Ok(out)
    }

    pub fn message_article_refs(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, Vec<MessageArticleRef>>> {
        let ids: Vec<i64> = rows
            .iter()
            .filter(|m| m.msg_type == 49)
            .map(|m| m.id)
            .collect();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT r.message_id, a.id, r.item_index, COALESCE(a.title, ''), a.author,
                    a.publisher_name, a.canonical_url, a.capture_state
             FROM article_refs r
             JOIN articles a ON a.id = r.article_id
             WHERE r.message_id IN ({placeholders})
             ORDER BY r.message_id ASC, r.item_index ASC, a.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut qrows = stmt.query(rusqlite::params_from_iter(ids.iter()))?;
        let mut out: HashMap<i64, Vec<MessageArticleRef>> = HashMap::new();
        while let Some(r) = qrows.next()? {
            let msg_id: i64 = r.get(0)?;
            out.entry(msg_id).or_default().push(MessageArticleRef {
                article_id: r.get(1)?,
                item_index: r.get(2)?,
                title: r.get(3)?,
                author: r.get(4)?,
                publisher_name: r.get(5)?,
                canonical_url: r.get(6)?,
                capture_state: r.get(7)?,
            });
        }
        Ok(out)
    }

    fn load_link_card_meta_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, crate::wechat::rich::LinkCardMeta>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
             FROM messages m
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE m.id IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut qrows = stmt.query(rusqlite::params_from_iter(ids.iter()))?;
        let mut out = HashMap::new();
        while let Some(r) = qrows.next()? {
            let msg_id: i64 = r.get(0)?;
            let meta_json: Option<String> = r.get(1)?;
            let meta = if let Some(parsed) = parse_message_meta(meta_json.as_deref()) {
                crate::wechat::rich::LinkCardMeta {
                    url: parsed.link_url,
                    source: parsed.link_source,
                }
            } else {
                let raw_json =
                    resolve_raw_json(r.get(2)?, r.get::<_, Option<Vec<u8>>>(3)?.as_deref());
                let body = extract_raw_json_content(&raw_json).unwrap_or(raw_json);
                crate::wechat::rich::extract_link_card_meta(&body)
            };
            if meta.url.is_some() || meta.source.is_some() {
                out.insert(msg_id, meta);
            }
        }
        Ok(out)
    }

    /// Batch-extract external link URLs and source app names from `raw_json` for non-article
    /// `msg_type = 49` link/music cards on the current page.
    pub fn message_link_meta(
        &self,
        rows: &[MessageRow],
        amap: &HashMap<i64, Vec<MessageArticleRef>>,
    ) -> Result<HashMap<i64, crate::wechat::rich::LinkCardMeta>> {
        let ids: Vec<i64> = rows
            .iter()
            .filter(|m| {
                m.msg_type == 49
                    && crate::wechat::rich::is_link_card_sub_type(m.sub_type)
                    && !amap.contains_key(&m.id)
            })
            .map(|m| m.id)
            .collect();
        self.load_link_card_meta_by_ids(&ids)
    }

    pub fn message_reply_previews(
        &self,
        rows: &[MessageRow],
    ) -> Result<HashMap<i64, ReplyPreview>> {
        let reply_rows: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| (m.msg_type == 49 && m.sub_type == 57) || m.reply_to_key.is_some())
            .collect();
        if reply_rows.is_empty() {
            return Ok(HashMap::new());
        }

        // 1. Batch-lookup all referenced messages by `msg_key IN (...)` in one query.
        let mut ref_keys: Vec<&str> = Vec::new();
        {
            let mut seen: HashSet<&str> = HashSet::new();
            for m in &reply_rows {
                if let Some(rk) = m.reply_to_key.as_deref() {
                    if seen.insert(rk) {
                        ref_keys.push(rk);
                    }
                }
            }
        }
        let mut linked_by_key: HashMap<String, (i64, String, String)> =
            HashMap::with_capacity(ref_keys.len());
        for chunk in ref_keys.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.msg_key,
                        m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.sender),
                        m.text
                 FROM messages m
                 LEFT JOIN contacts c ON c.handle = m.sender
                 WHERE m.msg_key IN ({placeholders})"
            );
            let mut key_stmt = self.conn.prepare(&sql)?;
            let mut qrows = key_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let key: String = r.get(0)?;
                linked_by_key.insert(key, (r.get(1)?, r.get(2)?, r.get(3)?));
            }
        }

        // 2. Only fetch & parse `raw_json` for replies where the linked target was missing
        //    or had an empty sender/text.
        let need_raw_ids: Vec<i64> = reply_rows
            .iter()
            .filter(|m| {
                match m
                    .reply_to_key
                    .as_deref()
                    .and_then(|rk| linked_by_key.get(rk))
                {
                    Some((_, ref_sender, ref_text)) => {
                        ref_sender.is_empty() || ref_text.is_empty()
                    }
                    None => true,
                }
            })
            .map(|m| m.id)
            .collect();

        let mut xml_previews: HashMap<i64, (String, String)> =
            HashMap::with_capacity(need_raw_ids.len());
        for chunk in need_raw_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT m.id, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id IN ({placeholders})"
            );
            let mut raw_stmt = self.conn.prepare(&sql)?;
            let mut qrows = raw_stmt.query(rusqlite::params_from_iter(chunk.iter().copied()))?;
            while let Some(r) = qrows.next()? {
                let id: i64 = r.get(0)?;
                let meta_json: Option<String> = r.get(1)?;
                if let Some(parsed) = parse_message_meta(meta_json.as_deref()) {
                    if parsed.reply_sender.is_some() || parsed.reply_text.is_some() {
                        xml_previews.insert(
                            id,
                            (
                                parsed.reply_sender.unwrap_or_default(),
                                parsed.reply_text.unwrap_or_default(),
                            ),
                        );
                        continue;
                    }
                }
                let raw = resolve_raw_json(r.get(2)?, r.get::<_, Option<Vec<u8>>>(3)?.as_deref());
                let body = extract_raw_json_content(&raw).unwrap_or(raw);
                if let Some(preview) = crate::wechat::rich::extract_reply_preview(&body) {
                    xml_previews.insert(id, preview);
                }
            }
        }

        let mut out = HashMap::with_capacity(reply_rows.len());
        for m in reply_rows {
            let linked = m
                .reply_to_key
                .as_deref()
                .and_then(|rk| linked_by_key.get(rk));
            let xml_preview = xml_previews.remove(&m.id);
            if let Some((ref_id, ref_sender, ref_text)) = linked {
                let (xml_name, xml_text) = xml_preview.unwrap_or_default();
                let sender_name = if !ref_sender.is_empty() {
                    ref_sender.clone()
                } else {
                    xml_name
                };
                let text = if !ref_text.is_empty() {
                    ref_text.chars().take(160).collect()
                } else {
                    xml_text
                };
                out.insert(
                    m.id,
                    ReplyPreview {
                        msg_id: Some(*ref_id),
                        sender_name,
                        text,
                    },
                );
            } else if let Some((sender_name, text)) = xml_preview {
                out.insert(
                    m.id,
                    ReplyPreview {
                        msg_id: None,
                        sender_name,
                        text,
                    },
                );
            }
        }
        Ok(out)
    }

    pub fn list_emoticon_packages(&self) -> Result<Vec<EmoticonPackageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.package_id, p.name, p.author, p.introduction, p.copyright, p.icon_url, p.install_ts,
                    (SELECT COUNT(*) FROM emoticons e WHERE e.package_id = p.package_id) AS item_count
             FROM emoticon_packages p
             ORDER BY COALESCE(p.install_ts, 0) DESC, p.name ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(EmoticonPackageRow {
                package_id: r.get(0)?,
                name: r.get(1)?,
                author: r.get(2)?,
                introduction: r.get(3)?,
                copyright: r.get(4)?,
                icon_url: r.get(5)?,
                install_ts: r.get(6)?,
                item_count: r.get(7)?,
            });
        }
        Ok(out)
    }

    pub fn list_emoticons(
        &self,
        package_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EmoticonRow>> {
        self.list_emoticons_page(package_id, 0, limit)
    }

    /// Indexed paginated emoticon query (blobs first, then unarchived) avoiding full-table sorts.
    pub fn list_emoticons_page(
        &self,
        package_id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EmoticonRow>> {
        let mut out = Vec::new();
        if let Some(pid) = package_id {
            let mut stmt = self.conn.prepare(
                "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
                 FROM emoticons WHERE package_id = ?1 ORDER BY updated_ms DESC LIMIT ?2 OFFSET ?3",
            )?;
            let mut rows = stmt.query(params![pid, limit as i64, offset as i64])?;
            while let Some(r) = rows.next()? {
                out.push(EmoticonRow {
                    md5: r.get(0)?,
                    package_id: r.get(1)?,
                    caption: r.get(2)?,
                    emoticon_type: r.get(3)?,
                    blob_sha256: r.get(4)?,
                    cdn_url: r.get(5)?,
                    thumb_url: r.get(6)?,
                });
            }
            return Ok(out);
        }

        // First slice from the indexed `WHERE blob_sha256 IS NOT NULL` set.
        let mut stmt = self.conn.prepare(
            "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
             FROM emoticons
             WHERE blob_sha256 IS NOT NULL
             ORDER BY updated_ms DESC
             LIMIT ?1 OFFSET ?2",
        )?;
        let mut rows = stmt.query(params![limit as i64, offset as i64])?;
        while let Some(r) = rows.next()? {
            out.push(EmoticonRow {
                md5: r.get(0)?,
                package_id: r.get(1)?,
                caption: r.get(2)?,
                emoticon_type: r.get(3)?,
                blob_sha256: r.get(4)?,
                cdn_url: r.get(5)?,
                thumb_url: r.get(6)?,
            });
        }
        if out.len() < limit {
            let with_blob_count: usize = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM emoticons WHERE blob_sha256 IS NOT NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )?
                .max(0) as usize;
            let rem_limit = limit - out.len();
            let rem_offset = offset.saturating_sub(with_blob_count);
            let mut stmt2 = self.conn.prepare(
                "SELECT md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url
                 FROM emoticons
                 WHERE blob_sha256 IS NULL
                 ORDER BY updated_ms DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let mut rows2 = stmt2.query(params![rem_limit as i64, rem_offset as i64])?;
            while let Some(r) = rows2.next()? {
                out.push(EmoticonRow {
                    md5: r.get(0)?,
                    package_id: r.get(1)?,
                    caption: r.get(2)?,
                    emoticon_type: r.get(3)?,
                    blob_sha256: r.get(4)?,
                    cdn_url: r.get(5)?,
                    thumb_url: r.get(6)?,
                });
            }
        }
        Ok(out)
    }

    pub fn list_solitaires(&self, limit: usize) -> Result<Vec<SolitaireRow>> {
        self.list_solitaires_filtered(None, limit)
    }

    pub fn list_solitaires_filtered(
        &self,
        room_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SolitaireRow>> {
        let room_filter = room_id.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT s.sid, s.room_id,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), s.room_id) AS room_title,
                    s.title, s.header, s.footer, s.content, s.active_ts
             FROM solitaires s
             LEFT JOIN contacts c ON c.handle = s.room_id
             WHERE (?1 IS NULL OR s.room_id = ?1)
             ORDER BY COALESCE(s.active_ts, 0) DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![room_filter, limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(SolitaireRow {
                sid: r.get(0)?,
                room_id: r.get(1)?,
                room_title: r.get(2)?,
                title: r.get(3)?,
                header: r.get(4)?,
                footer: r.get(5)?,
                content: r.get(6)?,
                active_ts: r.get(7)?,
            });
        }
        Ok(out)
    }

    pub fn list_friend_requests(&self, limit: usize) -> Result<Vec<FriendRequestRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT f.id, f.username,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(f.remark,''), f.username) AS display_name,
                    c.avatar_sha256, f.req_type, f.ts, f.content, f.is_sender, f.scene, f.remark, f.labels_json
             FROM friend_requests f
             LEFT JOIN contacts c ON c.handle = f.username
             ORDER BY f.ts DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query([limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(FriendRequestRow {
                id: r.get(0)?,
                username: r.get(1)?,
                display_name: r.get(2)?,
                avatar_sha256: r.get(3)?,
                req_type: r.get(4)?,
                ts: r.get(5)?,
                content: r.get(6)?,
                is_sender: r.get::<_, i64>(7)? != 0,
                scene: r.get(8)?,
                remark: r.get(9)?,
                labels_json: r.get(10)?,
            });
        }
        Ok(out)
    }

    pub fn list_moment_notifications(&self, limit: usize) -> Result<Vec<MomentNotificationRow>> {
        Ok(self.list_moment_notifications_paged(None, limit)?.items)
    }

    pub fn list_moment_notifications_paged(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<MomentNotificationPage> {
        let lim = if limit == 0 { 50 } else { limit.min(200) };
        let total: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM moment_notifications", [], |r| {
                r.get::<_, i64>(0)
            })?
            .max(0) as usize;
        let parsed = cursor.and_then(|c| {
            let mut it = c.split(':');
            let ts = it.next()?.parse::<i64>().ok()?;
            let id = it.next()?.parse::<i64>().ok()?;
            Some((ts, id))
        });
        let mut rows_vec = Vec::new();
        let mut has_more = false;
        let (sql, binds): (&str, Vec<rusqlite::types::Value>) = match parsed {
            Some((ts, id)) => (
                "SELECT id, local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content
                 FROM moment_notifications
                 WHERE ts < ?1 OR (ts = ?1 AND id < ?2)
                 ORDER BY ts DESC, id DESC LIMIT ?3",
                vec![ts.into(), id.into(), ((lim + 1) as i64).into()],
            ),
            None => (
                "SELECT id, local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content
                 FROM moment_notifications
                 ORDER BY ts DESC, id DESC LIMIT ?1",
                vec![((lim + 1) as i64).into()],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        while let Some(r) = rows.next()? {
            if rows_vec.len() >= lim {
                has_more = true;
                break;
            }
            rows_vec.push(MomentNotificationRow {
                id: r.get(0)?,
                local_id: r.get(1)?,
                feed_id: r.get(2)?,
                notif_type: r.get(3)?,
                ts: r.get(4)?,
                from_user: r.get(5)?,
                from_nick: r.get(6)?,
                to_user: r.get(7)?,
                to_nick: r.get(8)?,
                content: r.get(9)?,
            });
        }
        let next_cursor = if has_more {
            rows_vec.last().map(|r| format!("{}:{}", r.ts, r.id))
        } else {
            None
        };
        Ok(MomentNotificationPage {
            total,
            items: rows_vec,
            next_cursor,
        })
    }

    /// Paginated media/files/links belonging to a conversation for the chat InfoPane (B-6).
    ///
    /// Optional `sender` filter:
    /// - `None` / `""` / `"all"` -> all senders
    /// - `"self"` / `"me"` -> outgoing messages sent by the archive owner (`m.outgoing != 0`)
    /// - `"other"` -> incoming messages (`m.outgoing = 0`)
    /// - any other handle -> exact match on `m.sender`
    /// O(1) lookup of a conversation's latest message timestamp from `room_stats` for cache freshness.
    pub fn room_last_ts(&self, room_id: &str) -> Result<i64> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_ts FROM room_stats WHERE room_id = ?1",
                [room_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Paginated media/files/links belonging to a conversation for the chat InfoPane (B-6).
    ///
    /// Optional `sender` filter:
    /// - `None` / `""` / `"all"` -> all senders
    /// - `"self"` / `"me"` -> outgoing messages sent by the archive owner (`m.outgoing != 0`)
    /// - `"other"` -> incoming messages (`m.outgoing = 0`)
    /// - any other handle -> exact match on `m.sender`
    ///
    /// Performance notes:
    /// - Paginated requests (`cursor.is_some()`) never re-run `COUNT(*)` (`total` is `None`).
    /// - When page 1 fits entirely within `limit` (`!has_more`), `total` is returned as
    ///   `Some(items.len())` with zero extra SQL queries.
    /// - Pass `include_total = false` to always skip `COUNT(*)` when the caller fetches totals
    ///   and sender counts in parallel via `list_room_media_senders`.
    pub fn list_room_media(
        &self,
        room_id: &str,
        kind: &str,
        cursor: Option<&str>,
        limit: usize,
        sender: Option<&str>,
        include_total: bool,
    ) -> Result<RoomMediaPage> {
        #[derive(Clone, Copy)]
        enum SenderFilter<'a> {
            All,
            SelfOnly,
            OtherOnly,
            Handle(&'a str),
        }

        let sender_filter = match sender.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("all") => SenderFilter::All,
            Some("self") | Some("me") => SenderFilter::SelfOnly,
            Some("other") => SenderFilter::OtherOnly,
            Some(h) => SenderFilter::Handle(h),
        };

        let lim = if limit == 0 { 60 } else { limit.min(200) };

        if kind == "link" || kind == "article" {
            let parsed_cur = cursor.and_then(|c| {
                let mut it = c.split(':');
                let ts = it.next()?.parse::<i64>().ok()?;
                let seq = it.next()?.parse::<i64>().ok()?;
                let id = it.next()?.parse::<i64>().ok()?;
                Some((ts, seq, id))
            });

            // Combine covering partial index `idx_messages_room_link` (bounded to `lim + 1` rows)
            // with `idx_article_refs_room_msg` so even million-message rooms finish in <2ms.
            let mut binds: Vec<rusqlite::types::Value> = vec![room_id.to_string().into()];
            let sender_bind_idx = match sender_filter {
                SenderFilter::Handle(h) => {
                    binds.push(h.to_string().into());
                    Some(binds.len())
                }
                _ => None,
            };
            let cur_bind_start = if let Some((ts, seq, id)) = parsed_cur {
                let start = binds.len() + 1;
                binds.push(ts.into());
                binds.push(seq.into());
                binds.push(id.into());
                Some(start)
            } else {
                None
            };
            let lim_bind = binds.len() + 1;
            binds.push(((lim + 1) as i64).into());

            let sender_sql = match sender_filter {
                SenderFilter::All => String::new(),
                SenderFilter::SelfOnly => " AND m.outgoing != 0".to_string(),
                SenderFilter::OtherOnly => " AND m.outgoing = 0".to_string(),
                SenderFilter::Handle(_) => format!(" AND m.sender = ?{}", sender_bind_idx.unwrap()),
            };
            let cur_sql = match cur_bind_start {
                Some(p) => format!(
                    " AND (m.sent_ts < ?{p} OR (m.sent_ts = ?{p} AND (m.sort_seq < ?{p1} OR (m.sort_seq = ?{p1} AND m.id < ?{p2}))))",
                    p = p,
                    p1 = p + 1,
                    p2 = p + 2,
                ),
                None => String::new(),
            };

            let sql = format!(
                "WITH cand(id, sent_ts, sort_seq, sender, outgoing) AS (
                     SELECT * FROM (
                         SELECT m.id, m.sent_ts, m.sort_seq, m.sender, m.outgoing
                         FROM messages m
                         WHERE m.room_id = ?1
                           AND m.msg_type = 49
                           AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
                           {sender_sql}
                           {cur_sql}
                         ORDER BY m.sent_ts DESC, m.sort_seq DESC, m.id DESC
                         LIMIT ?{lim_bind}
                     )
                     UNION
                     SELECT m.id, m.sent_ts, m.sort_seq, m.sender, m.outgoing
                     FROM article_refs ar
                     JOIN messages m ON m.id = ar.message_id
                     WHERE ar.room_id = ?1
                       {sender_sql}
                       {cur_sql}
                 )
                 SELECT cand.id, cand.sent_ts, cand.sort_seq, cand.sender, cand.outgoing,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), cand.sender),
                        m.text
                 FROM cand
                 JOIN messages m ON m.id = cand.id
                 LEFT JOIN contacts c ON c.handle = cand.sender
                 LEFT JOIN room_members rm ON rm.room_id = ?1 AND rm.member_id = cand.sender
                 ORDER BY cand.sent_ts DESC, cand.sort_seq DESC, cand.id DESC
                 LIMIT ?{lim_bind}"
            );

            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
            let mut items = Vec::new();
            let mut last_cursor: Option<String> = None;
            let mut has_more = false;
            while let Some(r) = rows.next()? {
                if items.len() >= lim {
                    has_more = true;
                    break;
                }
                let msg_id: i64 = r.get(0)?;
                let sent_ts: i64 = r.get(1)?;
                let sort_seq: i64 = r.get(2)?;
                let sender_handle: String = r.get(3)?;
                let outgoing = r.get::<_, i64>(4)? != 0;
                let msg_text: String = r.get(6)?;
                last_cursor = Some(format!("{sent_ts}:{sort_seq}:{msg_id}"));
                items.push(RoomMediaItem {
                    message_id: msg_id,
                    sent_ts,
                    sender: sender_handle,
                    outgoing,
                    sender_name: r.get(5)?,
                    blob_sha256: None,
                    thumb_sha256: None,
                    filename: None,
                    size_bytes: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                    link_title: {
                        let t = msg_text.trim();
                        (!t.is_empty()).then(|| t.to_string())
                    },
                    link_url: None,
                    link_source: None,
                    article_id: None,
                    capture_state: None,
                    quality: None,
                    mime: None,
                    blob_status: None,
                });
            }

            // Batch-hydrate article metadata for only the returned page using `idx_article_refs_msg`.
            if !items.is_empty() {
                let placeholders: Vec<String> =
                    (1..=items.len()).map(|i| format!("?{i}")).collect();
                let art_sql = format!(
                    "SELECT r.message_id, a.id, a.title, a.canonical_url, a.capture_state
                     FROM article_refs r
                     JOIN articles a ON a.id = r.article_id
                     WHERE r.message_id IN ({})
                     ORDER BY r.message_id ASC, r.item_index ASC",
                    placeholders.join(",")
                );
                let id_params: Vec<rusqlite::types::Value> =
                    items.iter().map(|it| it.message_id.into()).collect();
                let mut ast = self.conn.prepare(&art_sql)?;
                let mut arows = ast.query(rusqlite::params_from_iter(id_params.iter()))?;
                let mut art_by_msg: BTreeMap<
                    i64,
                    (i64, Option<String>, Option<String>, Option<String>),
                > = BTreeMap::new();
                while let Some(r) = arows.next()? {
                    let mid: i64 = r.get(0)?;
                    art_by_msg.entry(mid).or_insert((
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ));
                }
                for it in &mut items {
                    if let Some((aid, title, url, state)) = art_by_msg.remove(&it.message_id) {
                        it.article_id = Some(aid);
                        if title.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                            it.link_title = title;
                        }
                        it.link_url = url;
                        it.capture_state = state;
                    }
                }
                let external_ids: Vec<i64> = items
                    .iter()
                    .filter(|it| it.article_id.is_none() && it.link_url.is_none())
                    .map(|it| it.message_id)
                    .collect();
                if !external_ids.is_empty() {
                    if let Ok(mut lmap) = self.load_link_card_meta_by_ids(&external_ids) {
                        for it in &mut items {
                            if let Some(meta) = lmap.remove(&it.message_id) {
                                it.link_url = meta.url;
                                it.link_source = meta.source;
                            }
                        }
                    }
                }
            }

            let total = if cursor.is_some() {
                None
            } else if !has_more {
                Some(items.len())
            } else if include_total {
                let senders_page = self.list_room_media_senders(room_id, kind)?;
                Some(senders_page.filtered_total(sender))
            } else {
                None
            };
            let next_cursor = if has_more { last_cursor } else { None };
            return Ok(RoomMediaPage {
                total,
                items,
                next_cursor,
            });
        }

        let role = match kind {
            "image" | "video" | "file" => kind,
            other => bail!("unsupported media kind {other:?}; expected image, video, file, or link"),
        };

        let parsed_cur = cursor.and_then(|c| {
            let mut it = c.splitn(4, ':');
            let ts = it.next()?.parse::<i64>().ok()?;
            let seq = it.next()?.parse::<i64>().ok()?;
            let id = it.next()?.parse::<i64>().ok()?;
            let slot = it.next()?;
            Some((ts, seq, id, slot))
        });

        let mut sql = String::from(
            "SELECT rm.message_id, rm.sent_ts, rm.sort_seq, rm.slot, rm.sender, rm.outgoing,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), rm.sender),
                    ma.blob_sha256, ma.thumb_sha256, ma.filename, b.bytes,
                    ma.duration_ms, ma.width, ma.height,
                    ma.quality, b.mime, b.status
             FROM room_media rm
             JOIN message_attachments ma ON ma.message_id = rm.message_id AND ma.slot = rm.slot
             LEFT JOIN blobs b ON b.sha256 = ma.blob_sha256
             LEFT JOIN contacts c ON c.handle = rm.sender
             LEFT JOIN room_members gm ON gm.room_id = rm.room_id AND gm.member_id = rm.sender
             WHERE rm.room_id = ?1 AND rm.role = ?2",
        );
        let mut binds: Vec<rusqlite::types::Value> =
            vec![room_id.to_string().into(), role.to_string().into()];
        match sender_filter {
            SenderFilter::All => {}
            SenderFilter::SelfOnly => sql.push_str(" AND rm.outgoing = 1"),
            SenderFilter::OtherOnly => sql.push_str(" AND rm.outgoing = 0"),
            SenderFilter::Handle(h) => {
                binds.push(h.to_string().into());
                sql.push_str(&format!(" AND rm.outgoing IN (0, 1) AND rm.sender = ?{}", binds.len()));
            }
        }
        if let Some((ts, seq, id, slot)) = parsed_cur {
            let p_ts = binds.len() + 1;
            let p_seq = binds.len() + 2;
            let p_id = binds.len() + 3;
            let p_slot = binds.len() + 4;
            binds.push(ts.into());
            binds.push(seq.into());
            binds.push(id.into());
            binds.push(slot.to_string().into());
            sql.push_str(&format!(
                " AND (rm.sent_ts < ?{p_ts} OR (rm.sent_ts = ?{p_ts} AND (rm.sort_seq < ?{p_seq} OR (rm.sort_seq = ?{p_seq} AND (rm.message_id < ?{p_id} OR (rm.message_id = ?{p_id} AND rm.slot < ?{p_slot}))))))"
            ));
        }
        let p_lim = binds.len() + 1;
        binds.push(((lim + 1) as i64).into());
        sql.push_str(&format!(
            " ORDER BY rm.sent_ts DESC, rm.sort_seq DESC, rm.message_id DESC, rm.slot DESC LIMIT ?{p_lim}"
        ));

        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut items = Vec::new();
        let mut last_cursor: Option<String> = None;
        let mut has_more = false;
        while let Some(r) = rows.next()? {
            if items.len() >= lim {
                has_more = true;
                break;
            }
            let msg_id: i64 = r.get(0)?;
            let sent_ts: i64 = r.get(1)?;
            let sort_seq: i64 = r.get(2)?;
            let slot: String = r.get(3)?;
            last_cursor = Some(format!("{sent_ts}:{sort_seq}:{msg_id}:{slot}"));
            items.push(RoomMediaItem {
                message_id: msg_id,
                sent_ts,
                sender: r.get(4)?,
                outgoing: r.get::<_, i64>(5)? != 0,
                sender_name: r.get(6)?,
                blob_sha256: r.get(7)?,
                thumb_sha256: r.get(8)?,
                filename: r.get(9)?,
                size_bytes: r.get(10)?,
                duration_ms: r.get(11)?,
                width: r.get(12)?,
                height: r.get(13)?,
                link_title: None,
                link_url: None,
                link_source: None,
                article_id: None,
                capture_state: None,
                quality: r.get(14)?,
                mime: r.get(15)?,
                blob_status: r.get(16)?,
            });
        }
        let total = if cursor.is_some() {
            None
        } else if !has_more {
            Some(items.len())
        } else if include_total {
            let senders_page = self.list_room_media_senders(room_id, kind)?;
            Some(senders_page.filtered_total(sender))
        } else {
            None
        };
        let next_cursor = if has_more { last_cursor } else { None };
        Ok(RoomMediaPage {
            total,
            items,
            next_cursor,
        })
    }

    /// Aggregate distinct senders contributing items of `kind` in `room_id`.
    /// Groups in a subquery BEFORE joining `contacts` and `room_members` so large rooms
    /// only perform ~N_senders metadata joins instead of ~N_items joins.
    pub fn list_room_media_senders(
        &self,
        room_id: &str,
        kind: &str,
    ) -> Result<RoomMediaSendersPage> {
        let mut raw: Vec<(String, bool, String, Option<String>, Option<String>, usize)> = Vec::new();
        if kind == "link" || kind == "article" {
            let mut stmt = self.conn.prepare(
                "WITH link_msgs(id, sender, outgoing) AS (
                     SELECT m.id, m.sender, m.outgoing
                     FROM messages m
                     WHERE m.room_id = ?1
                       AND m.msg_type = 49
                       AND m.sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
                     UNION
                     SELECT m.id, m.sender, m.outgoing
                     FROM article_refs ar
                     JOIN messages m ON m.id = ar.message_id
                     WHERE ar.room_id = ?1
                 ),
                 agg(sender, is_self, cnt) AS (
                     SELECT sender, CASE WHEN outgoing != 0 THEN 1 ELSE 0 END, COUNT(*)
                     FROM link_msgs
                     GROUP BY CASE WHEN outgoing != 0 THEN 1 ELSE 0 END, sender
                 )
                 SELECT agg.sender,
                        agg.is_self,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(rm.display_name,''), agg.sender),
                        NULLIF(rm.display_name,''),
                        c.avatar_sha256,
                        agg.cnt
                 FROM agg
                 LEFT JOIN contacts c ON c.handle = agg.sender
                 LEFT JOIN room_members rm ON rm.room_id = ?1 AND rm.member_id = agg.sender",
            )?;
            let mut rows = stmt.query([room_id])?;
            while let Some(r) = rows.next()? {
                raw.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?.max(0) as usize,
                ));
            }
        } else {
            let role = match kind {
                "image" | "video" | "file" => kind,
                other => {
                    bail!("unsupported media kind {other:?}; expected image, video, file, or link")
                }
            };
            let mut stmt = self.conn.prepare(
                "WITH agg(sender, is_self, cnt) AS (
                     SELECT rm.sender, rm.outgoing, COUNT(*)
                     FROM room_media rm
                     WHERE rm.room_id = ?1 AND rm.role = ?2
                     GROUP BY rm.outgoing, rm.sender
                 )
                 SELECT agg.sender,
                        agg.is_self,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(gm.display_name,''), agg.sender),
                        NULLIF(gm.display_name,''),
                        c.avatar_sha256,
                        agg.cnt
                 FROM agg
                 LEFT JOIN contacts c ON c.handle = agg.sender
                 LEFT JOIN room_members gm ON gm.room_id = ?1 AND gm.member_id = agg.sender",
            )?;
            let mut rows = stmt.query(params![room_id, role])?;
            while let Some(r) = rows.next()? {
                raw.push((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?.max(0) as usize,
                ));
            }
        }

        let total: usize = raw.iter().map(|(_, _, _, _, _, c)| *c).sum();
        let mut self_entry: Option<RoomMediaSender> = None;
        let mut senders = Vec::new();
        for (handle, is_self, display_name, room_nickname, avatar_sha256, count) in raw {
            if is_self {
                if let Some(existing) = self_entry.as_mut() {
                    existing.count += count;
                    if existing.handle.is_empty() && !handle.is_empty() {
                        existing.handle = handle;
                    }
                    if existing.room_nickname.is_none() && room_nickname.is_some() {
                        existing.room_nickname = room_nickname;
                    }
                    if existing.avatar_sha256.is_none() && avatar_sha256.is_some() {
                        existing.avatar_sha256 = avatar_sha256;
                    }
                } else {
                    self_entry = Some(RoomMediaSender {
                        handle,
                        display_name,
                        room_nickname,
                        avatar_sha256,
                        is_self: true,
                        count,
                    });
                }
            } else {
                senders.push(RoomMediaSender {
                    handle,
                    display_name,
                    room_nickname,
                    avatar_sha256,
                    is_self: false,
                    count,
                });
            }
        }
        if let Some(se) = self_entry {
            senders.push(se);
        }
        senders.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.is_self.cmp(&a.is_self))
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        Ok(RoomMediaSendersPage { total, senders })
    }

    /// Look up non-`original` message attachments matching `(thumb_sha256, role)` so the real-time
    /// collector can upgrade historical videos or images on demand without uploading duplicates or
    /// writing anything when the server already holds `quality = 'original'`.
    pub fn find_thumb_upgrade_targets(
        &self,
        queries: &[ThumbUpgradeQuery],
    ) -> Result<Vec<ThumbUpgradeMatch>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare(
            "WITH matched(message_id, slot) AS (
                 SELECT message_id, slot FROM message_attachments
                 WHERE thumb_sha256 = ?1 AND role = ?2 AND quality != 'original'
                 UNION
                 SELECT message_id, slot FROM message_attachments
                 WHERE blob_sha256 = ?1 AND role = ?2 AND quality != 'original'
             )
             SELECT m.msg_key, m.source_key, m.room_id, m.msg_type, ma.slot, ma.role,
                    COALESCE(ma.thumb_sha256, ma.blob_sha256)
             FROM matched
             JOIN message_attachments ma
               ON ma.message_id = matched.message_id AND ma.slot = matched.slot
             JOIN messages m ON m.id = matched.message_id
             LIMIT 64",
        )?;
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut out = Vec::new();
        for q in queries {
            let role = q.role.trim();
            if role != "video" && role != "image" {
                bail!("unsupported upgrade role: {role:?}");
            }
            let sha = q.thumb_sha256.trim().to_ascii_lowercase();
            objects::validate_sha256(&sha)?;
            let mut rows = stmt.query(params![sha, role])?;
            while let Some(r) = rows.next()? {
                let msg_key: String = r.get(0)?;
                let slot: String = r.get(4)?;
                if !seen.insert((msg_key.clone(), slot.clone())) {
                    continue;
                }
                let matched_thumb: Option<String> = r.get(6)?;
                out.push(ThumbUpgradeMatch {
                    thumb_sha256: matched_thumb.unwrap_or_else(|| sha.clone()),
                    role: r.get(5)?,
                    slot,
                    msg_key,
                    source_key: r.get(1)?,
                    room_id: r.get(2)?,
                    msg_type: r.get(3)?,
                });
            }
        }
        Ok(out)
    }

    /// List all message and moment occurrences of a content-addressed blob (B-8).
    pub fn blob_refs(&self, sha256: &str) -> Result<Vec<BlobRefItem>> {
        objects::validate_sha256(sha256)?;
        let mut out = Vec::new();
        {
            // Split `blob_sha256` and `thumb_sha256` into a UNION so SQLite uses both
            // `idx_att_blob` and `idx_att_thumb` instead of full-scanning `message_attachments`.
            let mut stmt = self.conn.prepare(
                "WITH matched(message_id) AS (
                     SELECT message_id FROM message_attachments WHERE blob_sha256 = ?1
                     UNION
                     SELECT message_id FROM message_attachments WHERE thumb_sha256 = ?1
                 )
                 SELECT m.id, m.room_id,
                        COALESCE(NULLIF(rc.remark,''), NULLIF(rc.nickname,''), m.room_id) AS room_title,
                        COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), m.sender) AS sender_name,
                        m.sent_ts
                 FROM matched
                 JOIN messages m ON m.id = matched.message_id
                 LEFT JOIN contacts rc ON rc.handle = m.room_id
                 LEFT JOIN contacts sc ON sc.handle = m.sender
                 ORDER BY m.sent_ts ASC, m.id ASC
                 LIMIT 200",
            )?;
            let mut rows = stmt.query([sha256])?;
            let mut idx = 0usize;
            while let Some(r) = rows.next()? {
                out.push(BlobRefItem {
                    kind: "message".into(),
                    id: r.get(0)?,
                    room_id: Some(r.get(1)?),
                    room_title: Some(r.get(2)?),
                    sender_name: r.get(3)?,
                    ts: r.get(4)?,
                    role: if idx == 0 { "original" } else { "forward" }.into(),
                });
                idx += 1;
            }
        }
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS sender_name,
                        m.posted_ts
                 FROM moment_media mm
                 JOIN moments m ON m.id = mm.moment_id
                 LEFT JOIN contacts c ON c.handle = m.author
                 WHERE mm.blob_sha256 = ?1
                 ORDER BY m.posted_ts ASC
                 LIMIT 100",
            )?;
            let mut rows = stmt.query([sha256])?;
            while let Some(r) = rows.next()? {
                out.push(BlobRefItem {
                    kind: "moment".into(),
                    id: r.get(0)?,
                    room_id: None,
                    room_title: None,
                    sender_name: r.get(1)?,
                    ts: r.get(2)?,
                    role: "moment".into(),
                });
            }
        }
        out.sort_by_key(|it| it.ts);
        Ok(out)
    }

    /// Batch version of `blob_refs` for up to 64 SHA-256 digests in 2 SQL queries.
    pub fn blob_refs_batch(&self, shas: &[String]) -> Result<HashMap<String, Vec<BlobRefItem>>> {
        let mut unique: Vec<String> = Vec::with_capacity(shas.len());
        let mut out: HashMap<String, Vec<BlobRefItem>> = HashMap::with_capacity(shas.len());
        for raw in shas {
            let sha = raw.trim().to_ascii_lowercase();
            objects::validate_sha256(&sha)?;
            if !out.contains_key(&sha) {
                out.insert(sha.clone(), Vec::new());
                unique.push(sha);
            }
        }
        if unique.is_empty() {
            return Ok(out);
        }

        // 1. Batched message attachment references using `idx_att_blob` and `idx_att_thumb`.
        {
            let n = unique.len();
            let ph1 = (1..=n).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
            let sql = format!(
                "WITH matched(sha, message_id) AS (
                     SELECT blob_sha256, message_id FROM message_attachments WHERE blob_sha256 IN ({ph1})
                     UNION
                     SELECT thumb_sha256, message_id FROM message_attachments WHERE thumb_sha256 IN ({ph1})
                 )
                 SELECT matched.sha, m.id, m.room_id,
                        COALESCE(NULLIF(rc.remark,''), NULLIF(rc.nickname,''), m.room_id) AS room_title,
                        COALESCE(NULLIF(sc.remark,''), NULLIF(sc.nickname,''), m.sender) AS sender_name,
                        m.sent_ts
                 FROM matched
                 JOIN messages m ON m.id = matched.message_id
                 LEFT JOIN contacts rc ON rc.handle = m.room_id
                 LEFT JOIN contacts sc ON sc.handle = m.sender
                 ORDER BY matched.sha ASC, m.sent_ts ASC, m.id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                if let Some(list) = out.get_mut(&sha) {
                    if list.len() >= 200 {
                        continue;
                    }
                    let role = if list.is_empty() { "original" } else { "forward" };
                    list.push(BlobRefItem {
                        kind: "message".into(),
                        id: r.get(1)?,
                        room_id: Some(r.get(2)?),
                        room_title: Some(r.get(3)?),
                        sender_name: r.get(4)?,
                        ts: r.get(5)?,
                        role: role.into(),
                    });
                }
            }
        }

        // 2. Indexed lookup over `moment_media` for all requested SHA-256 digests.
        {
            let ph = (1..=unique.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT DISTINCT mm.blob_sha256,
                        m.id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS sender_name,
                        m.posted_ts
                 FROM moment_media mm
                 JOIN moments m ON m.id = mm.moment_id
                 LEFT JOIN contacts c ON c.handle = m.author
                 WHERE mm.blob_sha256 IN ({ph})
                 ORDER BY mm.blob_sha256 ASC, m.posted_ts ASC"
            );
            let mut moment_counts: HashMap<String, usize> = HashMap::new();
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(unique.iter()))?;
            while let Some(r) = rows.next()? {
                let sha: String = r.get(0)?;
                let cnt = moment_counts.entry(sha.clone()).or_insert(0);
                if *cnt < 100 {
                    *cnt += 1;
                    if let Some(list) = out.get_mut(&sha) {
                        list.push(BlobRefItem {
                            kind: "moment".into(),
                            id: r.get(1)?,
                            room_id: None,
                            room_title: None,
                            sender_name: r.get(2)?,
                            ts: r.get(3)?,
                            role: "moment".into(),
                        });
                    }
                }
            }
        }

        for list in out.values_mut() {
            list.sort_by_key(|it| it.ts);
        }
        Ok(out)
    }

    /// Aggregate all user-assigned tags across messages, articles, and moments (B-15).
    pub fn list_tags(&self) -> Result<Vec<TagCountRow>> {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for sql in [
            "SELECT tags_json FROM messages WHERE tags_json IS NOT NULL AND tags_json != ''",
            "SELECT tags_json FROM articles WHERE tags_json IS NOT NULL AND tags_json != ''",
            "SELECT tags_json FROM moments WHERE tags_json IS NOT NULL AND tags_json != ''",
        ] {
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                if let Ok(raw) = r.get::<_, String>(0) {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(&raw) {
                        for t in arr {
                            let clean = t.trim();
                            if !clean.is_empty() {
                                *counts.entry(clean.to_string()).or_default() += 1;
                            }
                        }
                    }
                }
            }
        }
        let mut out: Vec<TagCountRow> = counts
            .into_iter()
            .map(|(tag, count)| TagCountRow { tag, count })
            .collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
        Ok(out)
    }

    /// Count articles grouped by `capture_state` (B-12).
    pub fn article_state_counts(&self) -> Result<BTreeMap<String, usize>> {
        let mut out = BTreeMap::new();
        let mut stmt = self
            .conn
            .prepare("SELECT capture_state, COUNT(*) FROM articles GROUP BY capture_state")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as usize);
        }
        Ok(out)
    }

    /// Reset a non-deleted article back to `pending` so the scheduled/CLI fetcher retries it (B-12).
    pub fn queue_article_refetch(&mut self, article_id: i64) -> Result<bool> {
        let state: Option<String> = self
            .conn
            .query_row(
                "SELECT capture_state FROM articles WHERE id = ?1",
                [article_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(st) = state else {
            bail!("article {article_id} not found");
        };
        if st == "deleted" {
            bail!("deleted articles cannot be refetched");
        }
        let now = now_ms();
        self.conn.execute(
            "UPDATE articles SET capture_state = 'pending', updated_ms = ?2 WHERE id = ?1",
            params![article_id, now],
        )?;
        Ok(true)
    }

    /// Saved searches CRUD (B-14).
    pub fn list_saved_searches(&self) -> Result<Vec<SavedSearchRow>> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, name, q, filters_json, last_seen_ts, created_ms, updated_ms
             FROM saved_searches ORDER BY updated_ms DESC, id DESC",
        ) else {
            return Ok(Vec::new());
        };
        let rows = stmt
            .query_map([], |r| {
                Ok(SavedSearchRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    q: r.get(2)?,
                    filters_json: r.get(3)?,
                    last_seen_ts: r.get(4)?,
                    created_ms: r.get(5)?,
                    updated_ms: r.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_saved_search(
        &mut self,
        name: &str,
        q: &str,
        filters_json: &str,
    ) -> Result<SavedSearchRow> {
        let clean_name = name.trim();
        ensure!(!clean_name.is_empty(), "saved search name must not be empty");
        let now = now_ms();
        let last_seen_ts = now / 1000;
        self.conn.execute(
            "INSERT INTO saved_searches (name, q, filters_json, last_seen_ts, created_ms, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![clean_name, q.trim(), filters_json, last_seen_ts, now],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(SavedSearchRow {
            id,
            name: clean_name.to_string(),
            q: q.trim().to_string(),
            filters_json: filters_json.to_string(),
            last_seen_ts,
            created_ms: now,
            updated_ms: now,
        })
    }

    pub fn update_saved_search(
        &mut self,
        id: i64,
        name: Option<&str>,
        last_seen_ts: Option<i64>,
    ) -> Result<SavedSearchRow> {
        let cur = self
            .conn
            .query_row(
                "SELECT id, name, q, filters_json, last_seen_ts, created_ms, updated_ms
                 FROM saved_searches WHERE id = ?1",
                [id],
                |r| {
                    Ok(SavedSearchRow {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        q: r.get(2)?,
                        filters_json: r.get(3)?,
                        last_seen_ts: r.get(4)?,
                        created_ms: r.get(5)?,
                        updated_ms: r.get(6)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| anyhow!("saved search {id} not found"))?;
        let new_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&cur.name)
            .to_string();
        let new_seen = last_seen_ts.unwrap_or(cur.last_seen_ts);
        let now = now_ms();
        self.conn.execute(
            "UPDATE saved_searches SET name = ?2, last_seen_ts = ?3, updated_ms = ?4 WHERE id = ?1",
            params![id, new_name, new_seen, now],
        )?;
        Ok(SavedSearchRow {
            id: cur.id,
            name: new_name,
            q: cur.q,
            filters_json: cur.filters_json,
            last_seen_ts: new_seen,
            created_ms: cur.created_ms,
            updated_ms: now,
        })
    }

    pub fn delete_saved_search(&mut self, id: i64) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM saved_searches WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    /// Lightweight fingerprint of `statements` table to cache `ledger_report()` in memory.
    pub fn statements_fingerprint(&self) -> Result<(i64, i64, i64)> {
        self.conn
            .query_row(
                "SELECT COUNT(*), COALESCE(MAX(imported_ms), 0), COALESCE(MAX(id), 0) FROM statements",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(Into::into)
    }

    /// Coverage counts for OCR and voice transcription enrichment (honest status metrics for B-7).
    ///
    /// OCR coverage is aligned with `wx-db enrich --kind ocr`: eligible blobs are present chat
    /// image attachments (`message_attachments.role = 'image'`) of at least `DEFAULT_OCR_MIN_BYTES`
    /// (10 KiB), plus any smaller chat image that already has recognized text or an `empty`
    /// attempt. Both non-null texts and completed `empty` outcomes count toward `done`.
    pub fn enrich_coverage(&self) -> Result<(i64, i64, i64, i64)> {
        let ge10k_total: i64 = self.conn.query_row(
            "SELECT COUNT(*)
             FROM blobs b
             WHERE b.status = 'present'
               AND b.bytes >= 10240
               AND EXISTS (
                   SELECT 1 FROM message_attachments ma
                   WHERE ma.blob_sha256 = b.sha256
                     AND ma.role = 'image'
                     AND ma.blob_sha256 IS NOT NULL
               )",
            [],
            |r| r.get(0),
        )?;
        let (ocr_text_done, ocr_text_lt10k): (i64, i64) = self.conn.query_row(
            "SELECT
               COUNT(*),
               COALESCE(SUM(CASE WHEN b.bytes < 10240 THEN 1 ELSE 0 END), 0)
             FROM blobs b
             WHERE b.status = 'present'
               AND b.ocr_text IS NOT NULL
               AND EXISTS (
                   SELECT 1 FROM message_attachments ma
                   WHERE ma.blob_sha256 = b.sha256
                     AND ma.role = 'image'
                     AND ma.blob_sha256 IS NOT NULL
               )",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (voice_total_base, voice_text_done): (i64, i64) = self.conn.query_row(
            "SELECT
               COUNT(*),
               COALESCE(SUM(CASE WHEN transcript_text IS NOT NULL THEN 1 ELSE 0 END), 0)
             FROM blobs
             WHERE status = 'present'
               AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (ocr_empty_done, ocr_empty_lt10k, voice_empty_done, voice_empty_extra_total) =
            empty_enrich_coverage_adjustments(&self.conn)?;
        let ocr_done = ocr_text_done + ocr_empty_done;
        let ocr_total = ge10k_total + ocr_text_lt10k + ocr_empty_lt10k;
        let voice_done = voice_text_done + voice_empty_done;
        let voice_total = voice_total_base + voice_empty_extra_total;
        Ok((ocr_done, ocr_total, voice_done, voice_total))
    }

    /// Record a freshly downloaded emoticon original blob in `blobs` + `emoticons.blob_sha256`.
    pub fn set_emoticon_blob(
        &mut self,
        md5: &str,
        sha256: &str,
        bytes: u64,
        mime: &str,
    ) -> Result<()> {
        self.set_emoticon_blobs_batch(&[(
            md5.to_string(),
            sha256.to_string(),
            bytes,
            mime.to_string(),
        )])
    }

    /// Record a batch of freshly downloaded emoticon original blobs in a single SQLite transaction.
    pub fn set_emoticon_blobs_batch(&mut self, items: &[(String, String, u64, String)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let tx = self.conn.transaction()?;
        for (md5, sha256, bytes, mime) in items {
            upsert_blob_tx(
                &tx,
                sha256,
                *bytes as i64,
                Some(mime.as_str()),
                Some("image"),
                "present",
                now,
            )?;
            tx.execute(
                "UPDATE emoticons SET blob_sha256 = ?2, updated_ms = ?3
                 WHERE md5 = ?1 AND blob_sha256 IS NOT ?2",
                params![md5.to_ascii_lowercase(), sha256, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn contact_display_map(&self) -> Result<HashMap<String, (String, Option<String>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT handle, COALESCE(NULLIF(remark,''), NULLIF(nickname,''), handle), avatar_sha256
             FROM contacts",
        )?;
        let mut rows = stmt.query([])?;
        let mut map = HashMap::new();
        while let Some(r) = rows.next()? {
            let handle: String = r.get(0)?;
            let mut name: String = r.get(1)?;
            let avatar: Option<String> = r.get(2)?;
            if name == handle {
                if let Some((sys_name, _)) = known_system_contact(&handle) {
                    name = sys_name.to_string();
                }
            }
            map.insert(handle, (name, avatar));
        }
        // Register well-known WeChat hardcoded system boxes even when absent from `contacts`.
        for (handle, sys_name) in [
            ("brandservicebox@hardcode", "服务号"),
            ("brandprivatemsg@hardcode", "服务号私信"),
            ("notifymessage", "服务通知"),
            ("weixin", "微信团队"),
            ("fmessage", "朋友推荐消息"),
            ("moments", "朋友圈"),
        ] {
            map.entry(handle.to_string())
                .or_insert_with(|| (sys_name.to_string(), None));
        }
        // Synthesize readable display names for unnamed `@chatroom` groups from their member names
        // in a single batched query instead of N+1 per-room lookups.
        let unnamed_rooms: Vec<String> = map
            .iter()
            .filter(|(h, (name, _))| {
                (h.ends_with("@chatroom") || h.ends_with("@im.chatroom")) && name == *h
            })
            .map(|(h, _)| h.clone())
            .collect();
        if !unnamed_rooms.is_empty() {
            let room_refs: Vec<&str> = unnamed_rooms.iter().map(String::as_str).collect();
            let synth_titles = self.synthesize_group_titles_batch(&room_refs);
            for (room_id, synth) in synth_titles {
                if let Some(entry) = map.get_mut(&room_id) {
                    entry.0 = synth;
                }
            }
        }
        Ok(map)
    }

    fn synthesize_group_titles_batch(&self, room_ids: &[&str]) -> HashMap<String, String> {
        let mut titles = HashMap::with_capacity(room_ids.len());
        if room_ids.is_empty() {
            return titles;
        }
        for chunk in room_ids.chunks(500) {
            let placeholders = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "WITH ranked AS (
                     SELECT room_id, member_id, display_name,
                            ROW_NUMBER() OVER (PARTITION BY room_id ORDER BY member_id ASC) AS rn
                     FROM room_members
                     WHERE room_id IN ({placeholders})
                 )
                 SELECT r.room_id,
                        COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), NULLIF(r.display_name,''), r.member_id)
                 FROM ranked r
                 LEFT JOIN contacts c ON c.handle = r.member_id
                 WHERE r.rn <= 5
                 ORDER BY r.room_id ASC, r.rn ASC"
            );
            let Ok(mut stmt) = self.conn.prepare(&sql) else {
                return titles;
            };
            let Ok(mut qrows) = stmt.query(rusqlite::params_from_iter(chunk.iter().copied())) else {
                return titles;
            };
            let mut names_by_room: HashMap<String, Vec<String>> = HashMap::with_capacity(chunk.len());
            while let Ok(Some(r)) = qrows.next() {
                if let (Ok(rid), Ok(name)) = (r.get::<_, String>(0), r.get::<_, String>(1)) {
                    if !name.trim().is_empty() && !name.ends_with("@chatroom") {
                        names_by_room.entry(rid).or_default().push(name);
                    }
                }
            }
            for &room_id in chunk {
                let title = match names_by_room.remove(room_id) {
                    Some(names) if !names.is_empty() => {
                        let has_more = names.len() > 4;
                        let shown = &names[..names.len().min(4)];
                        let joined = shown.join("、");
                        if has_more {
                            format!("{joined} 等")
                        } else {
                            joined
                        }
                    }
                    _ => "未命名群聊".to_string(),
                };
                titles.insert(room_id.to_string(), title);
            }
        }
        titles
    }

    fn enrich_room_display_titles(&self, rooms: &mut [RoomSummary]) {
        let mut unnamed_indices: Vec<usize> = Vec::new();
        for (idx, r) in rooms.iter_mut().enumerate() {
            if r.title == r.room_id {
                if let Some((sys_name, sys_kind)) = known_system_contact(&r.room_id) {
                    r.title = sys_name.to_string();
                    if r.kind == "person" {
                        r.kind = sys_kind.to_string();
                    }
                } else if r.room_id.ends_with("@chatroom") || r.room_id.ends_with("@im.chatroom") {
                    unnamed_indices.push(idx);
                }
            }
        }
        if !unnamed_indices.is_empty() {
            let mut synth_titles = {
                let unnamed_ids: Vec<&str> = unnamed_indices
                    .iter()
                    .map(|&idx| rooms[idx].room_id.as_str())
                    .collect();
                self.synthesize_group_titles_batch(&unnamed_ids)
            };
            for idx in unnamed_indices {
                if let Some(synth) = synth_titles.remove(&rooms[idx].room_id) {
                    rooms[idx].title = synth;
                }
            }
        }
    }

    pub fn list_moments(&self, before_ts: Option<i64>, limit: usize) -> Result<Vec<MomentRow>> {
        let sql = if before_ts.is_some() {
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS author_name,
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note, m.tags_json
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             WHERE m.posted_ts < ?1
             ORDER BY m.posted_ts DESC, m.id DESC
             LIMIT ?2"
        } else {
            "SELECT m.id, m.tid, m.author,
                    COALESCE(NULLIF(c.remark,''), NULLIF(c.nickname,''), m.author) AS author_name,
                    c.avatar_sha256, m.posted_ts, m.text, m.location, m.link_title, m.link_url,
                    m.media_json, m.likes_json, m.comments_json, m.note, m.tags_json
             FROM moments m
             LEFT JOIN contacts c ON c.handle = m.author
             ORDER BY m.posted_ts DESC, m.id DESC
             LIMIT ?1"
        };
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = if let Some(ts) = before_ts {
            stmt.query(params![ts, limit as i64])?
        } else {
            stmt.query(params![limit as i64])?
        };
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(MomentRow {
                id: r.get(0)?,
                tid: r.get(1)?,
                author: r.get(2)?,
                author_name: r.get(3)?,
                author_avatar: r.get(4)?,
                posted_ts: r.get(5)?,
                text: r.get(6)?,
                location: r.get(7)?,
                link_title: r.get(8)?,
                link_url: r.get(9)?,
                media_json: r.get(10)?,
                likes_json: r.get(11)?,
                comments_json: r.get(12)?,
                note: r.get(13)?,
                tags_json: r.get(14)?,
            });
        }
        Ok(out)
    }

    pub fn transfers_fingerprint(&self) -> Result<(i64, i64)> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), COALESCE(MAX(updated_ms), 0) FROM transfers",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }

    pub fn list_transfers(&self, limit: usize) -> Result<Vec<TransferRow>> {
        self.list_transfers_filtered(None, None, None, limit)
    }

    /// Indexed transfer listing pushing `kind` and `[after, before)` predicates into SQL.
    pub fn list_transfers_filtered(
        &self,
        kind: Option<&str>,
        after: Option<i64>,
        before: Option<i64>,
        limit: usize,
    ) -> Result<Vec<TransferRow>> {
        let mut conds: Vec<String> = Vec::new();
        let mut binds: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(k) = kind {
            binds.push(k.to_string().into());
            conds.push(format!("t.kind = ?{}", binds.len()));
        }
        if let Some(a) = after {
            binds.push(a.into());
            conds.push(format!("t.begin_ts >= ?{}", binds.len()));
        }
        if let Some(b) = before {
            binds.push(b.into());
            conds.push(format!("t.begin_ts < ?{}", binds.len()));
        }
        binds.push((limit as i64).into());
        let where_sql = if conds.is_empty() {
            "1=1".to_string()
        } else {
            conds.join(" AND ")
        };
        let sql = format!(
            "SELECT t.transfer_id, t.kind, t.room_id, t.payer, t.receiver, t.server_id,
                    t.status_code, t.begin_ts, t.modified_ts,
                    m.id, m.outgoing, m.text, m.meta_json, m.raw_json, mr.raw_zstd, m.sender
             FROM transfers t
             LEFT JOIN messages m
               ON t.room_id IS NOT NULL
              AND t.server_id IS NOT NULL
              AND m.msg_key = 'srv:' || t.room_id || ':' || t.server_id
             LEFT JOIN message_raw mr ON mr.message_id = m.id
             WHERE {where_sql}
             ORDER BY t.begin_ts DESC
             LIMIT ?{}",
            binds.len()
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(binds.iter()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let kind: String = r.get(1)?;
            let db_payer = non_empty_opt(r.get(3)?);
            let db_receiver = non_empty_opt(r.get(4)?);
            let db_status_code: Option<i64> = r.get(6)?;
            let message_id: Option<i64> = r.get(9)?;
            let outgoing: Option<bool> = r.get::<_, Option<i64>>(10)?.map(|v| v != 0);
            let msg_text: Option<String> = r.get(11)?;
            let msg_meta_json: Option<String> = r.get(12)?;
            let msg_legacy_raw: Option<String> = r.get(13)?;
            let msg_raw_zstd: Option<Vec<u8>> = r.get(14)?;
            let msg_sender = non_empty_opt(r.get(15)?)
                .filter(|s| !is_group_room_id(s));

            let (extracted, is_group_split) = if let Some(meta) =
                parse_message_meta(msg_meta_json.as_deref())
            {
                let xml_status_code = crate::wechat::rich::transfer_status_code_from_subtype(
                    meta.pay_subtype.as_deref(),
                );
                let mut ex = ExtractedTransferFields {
                    amount: meta.transfer_amount,
                    memo: meta.transfer_memo,
                    payer: meta.transfer_payer,
                    receiver: meta.transfer_receiver,
                    xml_status_code,
                };
                if ex.amount.is_none() || ex.memo.is_none() {
                    let fb = extract_transfer_msg_fields(&kind, msg_text.as_deref(), None);
                    if ex.amount.is_none() {
                        ex.amount = fb.amount;
                    }
                    if ex.memo.is_none() {
                        ex.memo = fb.memo;
                    }
                }
                (
                    ex,
                    kind == "red_envelope" && meta.is_group_split.unwrap_or(false),
                )
            } else {
                let msg_raw_json = msg_legacy_raw
                    .map(|legacy| resolve_raw_json(legacy, msg_raw_zstd.as_deref()));
                let ex = extract_transfer_msg_fields(
                    &kind,
                    msg_text.as_deref(),
                    msg_raw_json.as_deref(),
                );
                let gs = kind == "red_envelope"
                    && msg_raw_json
                        .as_deref()
                        .is_some_and(crate::wechat::rich::is_group_split_xml);
                (ex, gs)
            };
            let payer = db_payer.or(extracted.payer).or(msg_sender);
            let receiver = db_receiver.or(extracted.receiver);
            let status_code =
                refine_transfer_status_code(&kind, db_status_code, extracted.xml_status_code);
            out.push(TransferRow {
                transfer_id: r.get(0)?,
                kind,
                room_id: non_empty_opt(r.get(2)?),
                payer,
                receiver,
                server_id: r.get(5)?,
                status_code,
                begin_ts: r.get(7)?,
                modified_ts: r.get(8)?,
                message_id,
                outgoing,
                amount: extracted.amount,
                memo: extracted.memo,
                is_group_split,
            });
        }
        Ok(out)
    }

    pub fn list_statements(&self) -> Result<Vec<StatementRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, blob_sha256, source, period_start, period_end, filename, imported_ms, note
             FROM statements
             ORDER BY imported_ms DESC, id DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(StatementRow {
                    id: r.get(0)?,
                    blob_sha256: r.get(1)?,
                    source: r.get(2)?,
                    period_start: r.get(3)?,
                    period_end: r.get(4)?,
                    filename: r.get(5)?,
                    imported_ms: r.get(6)?,
                    note: r.get(7)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Re-extract clean readable `text` / `forwarded_json` for already-archived rich XML messages
    /// from `raw_json` in bounded memory chunks.
    pub fn reparse_existing_messages(&mut self) -> Result<usize> {
        self.reparse_existing_messages_scoped(ReparseScope::All)
    }

    /// Streaming, chunked variant of [`Self::reparse_existing_messages`]. When `only_forwards` is
    /// true, only `(49, 19)` merged-forward records are scanned and updated.
    pub fn reparse_existing_messages_filtered(&mut self, only_forwards: bool) -> Result<usize> {
        let scope = if only_forwards {
            ReparseScope::OnlyForwards
        } else {
            ReparseScope::All
        };
        self.reparse_existing_messages_scoped(scope)
    }

    /// Streaming, chunked re-parse restricted to `scope` (`All`, `OnlyForwards`, or `OnlySystem`).
    pub fn reparse_existing_messages_scoped(&mut self, scope: ReparseScope) -> Result<usize> {
        const CHUNK: i64 = 2_000;
        struct ReparseRow {
            id: i64,
            room_id: String,
            sender: String,
            msg_type: i64,
            sub_type: i64,
            text: String,
            reply_to_key: Option<String>,
            forwarded_json: Option<String>,
            meta_json: Option<String>,
            raw_json: String,
        }
        let empty_caps = HashMap::new();
        let select_sql = match scope {
            ReparseScope::OnlyForwards => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type = 49 AND m.sub_type = 19
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::OnlySystem => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type IN (10000, 10002)
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::OnlyMalformed => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1
                   AND m.msg_type IN (3, 42, 43, 47, 48, 49, 50, 62, 66, 67, 10000, 10002)
                   AND (m.text LIKE '%<%' OR m.text LIKE '%$wxid_%' OR (m.msg_type = 49 AND m.sub_type = 2001))
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
            ReparseScope::All => {
                "SELECT m.id, m.room_id, m.sender, m.msg_type, m.sub_type, m.text, m.reply_to_key, m.forwarded_json, m.meta_json, m.raw_json, mr.raw_zstd
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.msg_type IN (3, 42, 43, 47, 48, 49, 50, 62, 66, 67, 10000, 10002)
                 ORDER BY m.id ASC
                 LIMIT ?2"
            }
        };

        let mut after_id: i64 = 0;
        let mut updated = 0usize;

        loop {
            let candidates: Vec<ReparseRow> = {
                let mut stmt = self.conn.prepare(select_sql)?;
                let rows = stmt
                    .query_map(params![after_id, CHUNK], |r| {
                        let legacy_raw: String = r.get(9)?;
                        let zstd_blob: Option<Vec<u8>> = r.get(10)?;
                        Ok(ReparseRow {
                            id: r.get(0)?,
                            room_id: r.get(1)?,
                            sender: r.get(2)?,
                            msg_type: r.get(3)?,
                            sub_type: r.get(4)?,
                            text: r.get(5)?,
                            reply_to_key: r.get(6)?,
                            forwarded_json: r.get(7)?,
                            meta_json: r.get(8)?,
                            raw_json: resolve_raw_json(legacy_raw, zstd_blob.as_deref()),
                        })
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            if candidates.is_empty() {
                break;
            }
            after_id = candidates.last().expect("non-empty chunk").id;

            let now = now_ms();
            let tx = self.conn.transaction()?;
            for ReparseRow {
                id,
                room_id,
                sender: old_sender,
                msg_type,
                sub_type,
                text: old_text,
                reply_to_key: old_reply,
                forwarded_json: old_fwd,
                meta_json: old_meta,
                raw_json,
            } in candidates
            {
                let new_meta = extract_message_meta(msg_type, sub_type, &raw_json);
                if new_meta != old_meta && new_meta.is_some() {
                    tx.execute(
                        "UPDATE messages SET meta_json = ?1 WHERE id = ?2",
                        params![new_meta, id],
                    )?;
                }
                let body = serde_json::from_str::<serde_json::Value>(&raw_json)
                    .ok()
                    .and_then(|v| {
                        v.get("content")
                            .and_then(|c| c.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| old_text.clone());

                if msg_type == 43 {
                    if room_id.ends_with("@chatroom") && old_sender == room_id {
                        if let Some(from_u) =
                            crate::wechat::rich::extract_xml_attr(&body, "fromusername")
                        {
                            if !from_u.ends_with("@chatroom") && from_u != old_sender {
                                tx.execute(
                                    "UPDATE messages SET sender = ?1, updated_ms = ?2 WHERE id = ?3",
                                    params![from_u, now, id],
                                )?;
                                enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                                updated += 1;
                            }
                        }
                    }
                    continue;
                }

                if msg_type == 49 && sub_type == 6 {
                    continue;
                }

                if msg_type == 49 && sub_type == 19 {
                    let (title, items) = crate::wechat::rich::extract_forwarded_record(&body);
                    let new_text = title.unwrap_or_else(|| old_text.clone());
                    let new_fwd = if !items.is_empty() {
                        Some(serde_json::to_string(&items)?)
                    } else {
                        old_fwd.clone()
                    };
                    if new_text != old_text || new_fwd != old_fwd {
                        tx.execute(
                            "UPDATE messages SET text = ?1, forwarded_json = ?2, updated_ms = ?3 WHERE id = ?4",
                            params![new_text, new_fwd, now, id],
                        )?;
                        enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                        updated += 1;
                    }
                    continue;
                }

                if msg_type == 49 && sub_type == 57 {
                    if let Some((title, refer_srv)) =
                        crate::wechat::rich::extract_quote_fields(&body)
                    {
                        let new_reply = refer_srv
                            .map(|svrid| format!("srv:{room_id}:{svrid}"))
                            .or_else(|| old_reply.clone());
                        if title != old_text || new_reply != old_reply {
                            tx.execute(
                                "UPDATE messages SET text = ?1, reply_to_key = ?2, updated_ms = ?3 WHERE id = ?4",
                                params![title, new_reply, now, id],
                            )?;
                            enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                            updated += 1;
                        }
                    }
                    continue;
                }

                let parsed =
                    crate::wechat::rich::parse_rich_message(msg_type, sub_type, &body, &empty_caps);
                if let Some(mut new_text) = parsed.readable_text {
                    if matches!(msg_type, 10000 | 10002) && new_text.contains("$wxid_") {
                        new_text = crate::wechat::rich::resolve_inline_wxid_placeholders(
                            &new_text,
                            |handle| lookup_contact_display_tx(&tx, handle),
                        );
                    }
                    if new_text != old_text {
                        tx.execute(
                            "UPDATE messages SET text = ?1, updated_ms = ?2 WHERE id = ?3",
                            params![new_text, now, id],
                        )?;
                        enqueue_dirty_tx(&tx, "message", id, "upsert")?;
                        updated += 1;
                    }
                }
            }
            tx.commit()?;
        }
        Ok(updated)
    }

    /// Inspect video attachments on disk and fix JPEG/PNG cover thumbnails that were mislabeled
    /// as `video/mp4` or erroneously promoted to `quality = 'original'`.
    pub fn repair_video_attachment_mimes(&mut self) -> Result<usize> {
        let rows: Vec<(String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT b.sha256, COALESCE(b.mime, '')
                 FROM message_attachments ma
                 JOIN blobs b ON b.sha256 = ma.blob_sha256
                 WHERE ma.role = 'video' AND b.status = 'present'",
            )?;
            let out = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };

        // Perform all disk file opens and magic-header reads outside the SQLite write transaction.
        let mut updates: Vec<(String, String, &'static str)> = Vec::new();
        for (sha, old_mime) in rows {
            let Ok(path) = objects::object_path(&self.paths, &sha) else {
                continue;
            };
            let Ok(mut f) = std::fs::File::open(&path) else {
                continue;
            };
            let mut hdr = [0u8; 16];
            let Ok(n) = std::io::Read::read(&mut f, &mut hdr) else {
                continue;
            };
            let magic = &hdr[..n];
            let detected_img = crate::media_http::sniff_image_mime(magic)
                .filter(|m| matches!(*m, "image/jpeg" | "image/png" | "image/gif" | "image/webp"));
            if let Some(img_mime) = detected_img {
                updates.push((sha, old_mime, img_mime));
            }
        }

        if updates.is_empty() {
            return Ok(0);
        }

        let tx = self.conn.transaction()?;
        let mut repaired = 0usize;
        {
            let mut mime_stmt = tx.prepare("UPDATE blobs SET mime = ?1 WHERE sha256 = ?2")?;
            let mut att_stmt = tx.prepare(
                "UPDATE message_attachments
                 SET quality = 'thumb', thumb_sha256 = COALESCE(thumb_sha256, blob_sha256)
                 WHERE role = 'video' AND quality = 'original' AND blob_sha256 = ?1",
            )?;
            for (sha, old_mime, img_mime) in updates {
                if old_mime != img_mime {
                    mime_stmt.execute(params![img_mime, sha])?;
                    repaired += 1;
                }
                let downgraded = att_stmt.execute([&sha])?;
                repaired += downgraded;
            }
        }
        tx.commit()?;
        Ok(repaired)
    }

    /// Backfill `chksm=` signatures onto existing `articles.canonical_url` rows from archived
    /// push/share XML in `messages.raw_json` so WeChat does not redirect long URLs to captcha.
    pub fn repair_article_urls(&mut self) -> Result<usize> {
        let candidates: Vec<(i64, String, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT a.id, a.canonical_key, a.canonical_url, m.raw_json, mr.raw_zstd
                 FROM articles a
                 JOIN article_refs r ON r.article_id = a.id
                 JOIN messages m ON m.id = r.message_id
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE a.canonical_url LIKE '%/s?%'
                   AND a.canonical_url NOT LIKE '%chksm=%'",
            )?;
            let mut out = Vec::new();
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let raw_json =
                    resolve_raw_json(r.get(3)?, r.get::<_, Option<Vec<u8>>>(4)?.as_deref());
                if raw_json.contains("chksm=") {
                    out.push((r.get(0)?, r.get(1)?, r.get(2)?, raw_json));
                }
            }
            out
        };

        let now = now_ms();
        let tx = self.conn.transaction()?;
        let mut repaired = 0usize;
        let mut seen = BTreeSet::new();
        for (art_id, ckey, _old_url, raw_json) in candidates {
            if !seen.insert(art_id) {
                continue;
            }
            let body = serde_json::from_str::<serde_json::Value>(&raw_json)
                .ok()
                .and_then(|v| {
                    v.get("content")
                        .and_then(|c| c.as_str())
                        .map(str::to_string)
                })
                .unwrap_or(raw_json);
            for item in crate::articles::push::extract_push_articles(&body) {
                if item.canonical_key == ckey && item.fetch_url.contains("chksm=") {
                    tx.execute(
                        "UPDATE articles SET
                           canonical_url = ?2,
                           capture_state = CASE WHEN capture_state IN ('failed', 'blocked') THEN 'pending' ELSE capture_state END,
                           updated_ms = ?3
                         WHERE id = ?1",
                        params![art_id, item.fetch_url, now],
                    )?;
                    repaired += 1;
                    break;
                }
            }
        }
        tx.commit()?;
        Ok(repaired)
    }

    pub fn status_summary(&self) -> Result<StatusSummary> {
        let (messages, last_message_ts): (i64, Option<i64>) = self.conn.query_row(
            "SELECT COALESCE(SUM(msg_count), 0), MAX(last_ts) FROM room_stats WHERE msg_count > 0",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let contacts: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM contacts", [], |r| r.get(0))?;
        let mut blobs_present = 0i64;
        let mut blobs_missing = 0i64;
        let mut blobs_purged = 0i64;
        {
            // Pure covering scan over `idx_blobs_status`.
            let mut st = self
                .conn
                .prepare("SELECT status, COUNT(*) FROM blobs GROUP BY status")?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let status: String = r.get(0)?;
                let cnt: i64 = r.get(1)?;
                match status.as_str() {
                    "present" => blobs_present = cnt,
                    "missing" => blobs_missing = cnt,
                    "purged" => blobs_purged = cnt,
                    _ => {}
                }
            }
        }
        let (ocr_done, ocr_total, voice_done, voice_total) = self.enrich_coverage()?;
        let articles_total: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM articles", [], |r| r.get(0))?;
        let articles_pending: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM articles WHERE capture_state IN ('pending', 'partial', 'failed', 'blocked')",
            [],
            |r| r.get(0),
        )?;
        let statements: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM statements", [], |r| r.get(0))?;
        let index_dirty: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        let moments: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM moments", [], |r| r.get(0))
            .unwrap_or(0);
        let emoticons: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM emoticons", [], |r| r.get(0))
            .unwrap_or(0);
        let local = self.load_local_state()?;

        // Derive last_ingest_ms from O(1) rightmost index/PK probes (plus any legacy
        // local_state.json value) so ingest_batch never rewrites local_state.json on disk.
        let mut derived_ingest_ms = local.last_ingest_ms;
        for sql in [
            "SELECT updated_ms FROM messages ORDER BY id DESC LIMIT 1",
            "SELECT updated_ms FROM contacts ORDER BY updated_ms DESC LIMIT 1",
            "SELECT updated_ms FROM articles ORDER BY updated_ms DESC LIMIT 1",
            "SELECT updated_ms FROM moments ORDER BY id DESC LIMIT 1",
        ] {
            if let Ok(Some(ts)) = self.conn.query_row(sql, [], |r| r.get::<_, i64>(0)).optional() {
                derived_ingest_ms = Some(derived_ingest_ms.map_or(ts, |prev| prev.max(ts)));
            }
        }

        Ok(StatusSummary {
            archive_uid: self.meta.archive_uid.clone(),
            account: self.meta.account.clone(),
            messages,
            contacts,
            blobs_present,
            blobs_missing,
            blobs_purged,
            articles_total,
            articles_pending,
            moments,
            emoticons,
            statements,
            index_dirty,
            last_message_ts,
            last_ingest_ms: derived_ingest_ms,
            last_verify_ms: local.last_verify_ms,
            last_backup_ms: local.last_backup_ms,
            corrupt_blobs: local.corrupt_blobs.len(),
            ocr_done,
            ocr_total,
            voice_done,
            voice_total,
        })
    }

    #[cfg(feature = "ledger")]
    pub fn ledger_report(&self) -> Result<wx_ledger::Report> {
        let mut stmt = self
            .conn
            .prepare("SELECT blob_sha256 FROM statements ORDER BY id")?;
        let mut rows = stmt.query([])?;
        let mut observations = Vec::new();
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let path = objects::object_path(&self.paths, &sha)?;
            let bytes = fs::read(&path)
                .with_context(|| format!("missing statement blob {}", path.display()))?;
            ensure!(
                objects::sha256_bytes(&bytes) == sha,
                "corrupt statement blob {sha}"
            );
            observations.extend(wx_ledger::parse_statement(&bytes, &sha)?);
        }
        wx_ledger::reconcile(&observations)
    }
}

// ============================================================================
// Input & Output Types
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IngestRecord {
    Blob(BlobInput),
    Contact(ContactInput),
    Message(MessageInput),
    Recall {
        room_id: String,
        target_server_id: i64,
    },
    Article(ArticleInput),
    Statement(StatementInput),
    Moment(MomentInput),
    Transfer(TransferInput),
    RoomMembers(RoomMembersInput),
    SessionMeta(SessionMetaInput),
    FriendRequest(FriendRequestInput),
    MomentNotification(MomentNotificationInput),
    Solitaire(SolitaireInput),
    EmoticonPackage(EmoticonPackageInput),
    Emoticon(EmoticonInput),
}

#[derive(Debug, Clone, Default)]
struct BlobHint {
    bytes: Option<u64>,
    mime: Option<String>,
    media_kind: Option<String>,
}

impl IngestRecord {
    fn collect_blob_hints(&self, map: &mut BTreeMap<String, BlobHint>) {
        let mut add = |sha: &str, bytes: Option<u64>, mime: Option<&str>, mk: Option<&str>| {
            let e = map.entry(sha.to_string()).or_default();
            if e.bytes.is_none() {
                e.bytes = bytes;
            }
            if e.mime.is_none() {
                e.mime = mime.map(str::to_string);
            }
            if e.media_kind.is_none() {
                e.media_kind = mk.map(str::to_string);
            }
        };
        match self {
            IngestRecord::Blob(b) => {
                add(
                    &b.sha256,
                    b.bytes,
                    b.mime.as_deref(),
                    b.media_kind.as_deref(),
                );
            }
            IngestRecord::Contact(c) => {
                if let Some(av) = &c.avatar_sha256 {
                    add(av, None, None, Some("image"));
                }
            }
            IngestRecord::Message(m) => {
                for a in &m.attachments {
                    if let Some(s) = &a.blob_sha256 {
                        add(s, a.bytes, a.mime.as_deref(), Some(&a.role));
                    }
                    if let Some(t) = &a.thumb_sha256 {
                        add(t, None, None, Some("image"));
                    }
                }
            }
            IngestRecord::Article(a) => {
                if let Some(h) = &a.html_sha256 {
                    add(h, None, None, Some("html"));
                }
                for sha in a.assets.values() {
                    add(sha, None, None, Some("image"));
                }
            }
            IngestRecord::Statement(s) => {
                add(&s.blob_sha256, s.bytes, Some("text/csv"), Some("csv"));
            }
            IngestRecord::Moment(m) => {
                if let Some(mj) = &m.media_json {
                    if let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(mj) {
                        for it in items {
                            if let Some(sha) = it.get("blob_sha256").and_then(|v| v.as_str()) {
                                let mk = it.get("kind").and_then(|v| v.as_str());
                                add(sha, None, None, mk);
                            }
                        }
                    }
                }
            }
            IngestRecord::Emoticon(em) => {
                if let Some(sha) = &em.blob_sha256 {
                    add(sha, None, None, Some("image"));
                }
            }
            IngestRecord::Recall { .. }
            | IngestRecord::Transfer(_)
            | IngestRecord::RoomMembers(_)
            | IngestRecord::SessionMeta(_)
            | IngestRecord::FriendRequest(_)
            | IngestRecord::MomentNotification(_)
            | IngestRecord::Solitaire(_)
            | IngestRecord::EmoticonPackage(_) => {}
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobInput {
    pub sha256: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub media_kind: Option<String>,
    #[serde(default)]
    pub ocr_text: Option<String>,
    #[serde(default)]
    pub transcript_text: Option<String>,
    #[serde(default)]
    pub transcript_segments_json: Option<String>,
    #[serde(default)]
    pub enrich_model: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseScope {
    All,
    OnlyForwards,
    OnlySystem,
    OnlyMalformed,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContactInput {
    pub handle: String,
    #[serde(rename = "contact_kind", default = "default_person_kind")]
    pub kind: String,
    #[serde(default)]
    pub alias_id: Option<String>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub avatar_sha256: Option<String>,
    #[serde(default)]
    pub announcement: Option<String>,
    #[serde(default)]
    pub announcement_editor: Option<String>,
    #[serde(default)]
    pub announcement_ts: Option<i64>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub signature: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub labels_json: Option<String>,
    #[serde(default)]
    pub extra_json: Option<String>,
    #[serde(default)]
    pub room_nicknames: Vec<(String, String)>,
    #[serde(default)]
    pub raw_json: Option<String>,
}

fn default_person_kind() -> String {
    "person".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentInput {
    pub slot: String,
    pub role: String,
    #[serde(default = "default_none_quality")]
    pub quality: String,
    #[serde(default)]
    pub blob_sha256: Option<String>,
    #[serde(default)]
    pub thumb_sha256: Option<String>,
    #[serde(default)]
    pub bytes: Option<u64>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub width: Option<i64>,
    #[serde(default)]
    pub height: Option<i64>,
}

fn default_none_quality() -> String {
    "none".to_string()
}

#[derive(Debug, Clone)]
pub struct BlobEnrichBatchItem {
    pub sha256: String,
    pub ocr_text: Option<String>,
    pub transcript_text: Option<String>,
    pub transcript_segments_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageInput {
    pub msg_key: String,
    #[serde(default)]
    pub source_key: Option<String>,
    pub room_id: String,
    pub sender: String,
    #[serde(default)]
    pub server_id: Option<i64>,
    pub msg_type: i64,
    #[serde(default)]
    pub sub_type: i64,
    pub sent_ts: i64,
    pub sort_seq: i64,
    #[serde(default)]
    pub outgoing: bool,
    #[serde(default)]
    pub recalled: bool,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reply_to_key: Option<String>,
    #[serde(default)]
    pub forwarded_json: Option<String>,
    #[serde(default)]
    pub recall_target_server_id: Option<i64>,
    #[serde(default = "default_raw_json")]
    pub raw_json: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentInput>,
}

fn default_raw_json() -> String {
    "{}".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArticleInput {
    pub canonical_key: String,
    pub publisher_id: String,
    #[serde(default)]
    pub publisher_name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub published_ts: Option<i64>,
    pub canonical_url: String,
    #[serde(default = "default_pending_state")]
    pub capture_state: String,
    #[serde(default)]
    pub html_sha256: Option<String>,
    #[serde(default)]
    pub body_text: String,
    #[serde(default)]
    pub assets: BTreeMap<String, String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub ref_msg_key: Option<String>,
    #[serde(default)]
    pub ref_item_index: i64,
}

fn default_pending_state() -> String {
    "pending".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatementInput {
    pub blob_sha256: String,
    #[serde(default)]
    pub bytes: Option<u64>,
    pub source: String,
    #[serde(default)]
    pub period_start: Option<i64>,
    #[serde(default)]
    pub period_end: Option<i64>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentInput {
    pub tid: String,
    pub author: String,
    pub posted_ts: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub link_title: Option<String>,
    #[serde(default)]
    pub link_url: Option<String>,
    #[serde(default)]
    pub media_json: Option<String>,
    #[serde(default)]
    pub likes_json: Option<String>,
    #[serde(default)]
    pub comments_json: Option<String>,
    #[serde(default)]
    pub raw_xml: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferInput {
    pub transfer_id: String,
    #[serde(rename = "transfer_kind", default = "default_transfer_kind")]
    pub kind: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub payer: Option<String>,
    #[serde(default)]
    pub receiver: Option<String>,
    #[serde(default)]
    pub server_id: Option<i64>,
    #[serde(default)]
    pub status_code: Option<i64>,
    #[serde(default)]
    pub begin_ts: Option<i64>,
    #[serde(default)]
    pub modified_ts: Option<i64>,
    #[serde(default)]
    pub raw_json: Option<String>,
}

fn default_transfer_kind() -> String {
    "transfer".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMembersInput {
    pub room_id: String,
    /// `(member_handle, optional_room_display_name)`
    pub members: Vec<(String, Option<String>)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetaInput {
    pub room_id: String,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub draft: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FriendRequestInput {
    pub username: String,
    #[serde(default)]
    pub req_type: Option<i64>,
    pub ts: i64,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub is_sender: bool,
    #[serde(default)]
    pub scene: Option<i64>,
    #[serde(default)]
    pub remark: Option<String>,
    #[serde(default)]
    pub labels_json: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MomentNotificationInput {
    pub local_id: i64,
    #[serde(default)]
    pub feed_id: Option<String>,
    #[serde(default)]
    pub notif_type: Option<i64>,
    pub ts: i64,
    #[serde(default)]
    pub from_user: Option<String>,
    #[serde(default)]
    pub from_nick: Option<String>,
    #[serde(default)]
    pub to_user: Option<String>,
    #[serde(default)]
    pub to_nick: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SolitaireInput {
    pub sid: String,
    #[serde(default)]
    pub room_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub footer: Option<String>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub active_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmoticonPackageInput {
    pub package_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub introduction: Option<String>,
    #[serde(default)]
    pub copyright: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub panel_url: Option<String>,
    #[serde(default)]
    pub install_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmoticonInput {
    pub md5: String,
    #[serde(default)]
    pub package_id: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub emoticon_type: Option<i64>,
    #[serde(default)]
    pub blob_sha256: Option<String>,
    #[serde(default)]
    pub cdn_url: Option<String>,
    #[serde(default)]
    pub thumb_url: Option<String>,
    #[serde(default)]
    pub encrypt_url: Option<String>,
    #[serde(default)]
    pub aes_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestStats {
    pub blobs_installed: usize,
    pub contacts_upserted: usize,
    pub messages_upserted: usize,
    pub recalls_applied: usize,
    pub articles_upserted: usize,
    pub statements_upserted: usize,
    pub moments_upserted: usize,
    pub transfers_upserted: usize,
    pub room_members_upserted: usize,
    pub sessions_upserted: usize,
    pub friend_requests_upserted: usize,
    pub moment_notifications_upserted: usize,
    pub solitaires_upserted: usize,
    pub emoticon_packages_upserted: usize,
    pub emoticons_upserted: usize,
    pub skipped_blocklisted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatementImportReport {
    pub sha256: String,
    pub bytes: u64,
    pub inserted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotReport {
    pub dest: String,
    pub bytes: u64,
    pub corrupt_excluded: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeBlobReport {
    pub sha256: String,
    pub restic_command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PurgeRecordReport {
    pub entity_kind: String,
    pub id: i64,
    pub deleted_blobs: Vec<String>,
    pub blocklisted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttachmentRow {
    pub slot: String,
    pub role: String,
    pub quality: String,
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub blob_status: Option<String>,
    pub mime: Option<String>,
    pub bytes: Option<i64>,
    pub enrich_model: Option<String>,
    pub ocr_text: Option<String>,
    pub transcript_text: Option<String>,
    pub transcript_segments_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplyPreview {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<i64>,
    pub sender_name: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageArticleRef {
    pub article_id: i64,
    pub item_index: i64,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher_name: Option<String>,
    pub canonical_url: String,
    pub capture_state: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageRow {
    pub id: i64,
    pub msg_key: String,
    pub room_id: String,
    pub sender: String,
    pub server_id: Option<i64>,
    pub msg_type: i64,
    pub sub_type: i64,
    pub sent_ts: i64,
    pub sort_seq: i64,
    pub outgoing: bool,
    pub recalled: bool,
    pub text: String,
    pub reply_to_key: Option<String>,
    pub forwarded_json: Option<String>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
    pub attachments: Vec<AttachmentRow>,
}

#[derive(Debug, Clone)]
pub struct RoomSearchCandidate {
    pub room_id: String,
    pub title: String,
    pub kind: String,
    pub pinned_ts: Option<i64>,
    pub last_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub title: String,
    pub kind: String,
    pub avatar_sha256: Option<String>,
    pub announcement: Option<String>,
    pub announcement_editor: Option<String>,
    pub announcement_ts: Option<i64>,
    pub owner: Option<String>,
    pub signature: Option<String>,
    pub region: Option<String>,
    pub labels_json: Option<String>,
    pub pinned_ts: Option<i64>,
    pub is_hidden: bool,
    pub draft: Option<String>,
    pub member_count: i64,
    pub message_count: i64,
    pub first_ts: Option<i64>,
    pub last_ts: i64,
    pub last_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<RoomLastMessage>,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub match_info: Option<RoomMatchInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomLastMessage {
    pub sender_name: String,
    pub preview: String,
    pub msg_type: i64,
    pub sent_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMatchInfo {
    pub field: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaItem {
    pub message_id: i64,
    pub sent_ts: i64,
    pub sender: String,
    pub outgoing: bool,
    pub sender_name: String,
    pub blob_sha256: Option<String>,
    pub thumb_sha256: Option<String>,
    pub filename: Option<String>,
    pub size_bytes: Option<i64>,
    pub duration_ms: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub link_title: Option<String>,
    pub link_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbUpgradeQuery {
    pub thumb_sha256: String,
    pub role: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThumbUpgradeMatch {
    pub thumb_sha256: String,
    pub role: String,
    pub slot: String,
    pub msg_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_key: Option<String>,
    pub room_id: String,
    pub msg_type: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaSender {
    pub handle: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_nickname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_sha256: Option<String>,
    pub is_self: bool,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaSendersPage {
    pub total: usize,
    pub senders: Vec<RoomMediaSender>,
}

impl RoomMediaSendersPage {
    pub fn filtered_total(&self, sender: Option<&str>) -> usize {
        match sender.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("all") => self.total,
            Some("self") | Some("me") => self
                .senders
                .iter()
                .filter(|s| s.is_self)
                .map(|s| s.count)
                .sum(),
            Some("other") => self
                .senders
                .iter()
                .filter(|s| !s.is_self)
                .map(|s| s.count)
                .sum(),
            Some(h) => self
                .senders
                .iter()
                .filter(|s| s.handle == h)
                .map(|s| s.count)
                .sum(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMediaPage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    pub items: Vec<RoomMediaItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlobRefItem {
    pub kind: String,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_title: Option<String>,
    pub sender_name: String,
    pub ts: i64,
    pub role: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TagCountRow {
    pub tag: String,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SavedSearchRow {
    pub id: i64,
    pub name: String,
    pub q: String,
    pub filters_json: String,
    pub last_seen_ts: i64,
    pub created_ms: i64,
    pub updated_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentNotificationPage {
    pub total: usize,
    pub items: Vec<MomentNotificationRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomMemberRow {
    pub member_id: String,
    pub display_name: String,
    pub room_nickname: Option<String>,
    pub avatar_sha256: Option<String>,
    pub is_owner: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContactProfile {
    pub handle: String,
    pub kind: String,
    pub alias_id: Option<String>,
    pub nickname: Option<String>,
    pub remark: Option<String>,
    pub avatar_sha256: Option<String>,
    pub signature: Option<String>,
    pub region: Option<String>,
    pub labels_json: Option<String>,
    pub extra_json: Option<String>,
    pub dm_room_id: Option<String>,
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    pub shared_rooms: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmoticonPackageRow {
    pub package_id: String,
    pub name: Option<String>,
    pub author: Option<String>,
    pub introduction: Option<String>,
    pub copyright: Option<String>,
    pub icon_url: Option<String>,
    pub install_ts: Option<i64>,
    pub item_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EmoticonRow {
    pub md5: String,
    pub package_id: Option<String>,
    pub caption: Option<String>,
    pub emoticon_type: Option<i64>,
    pub blob_sha256: Option<String>,
    pub cdn_url: Option<String>,
    pub thumb_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SolitaireRow {
    pub sid: String,
    pub room_id: Option<String>,
    pub room_title: Option<String>,
    pub title: Option<String>,
    pub header: Option<String>,
    pub footer: Option<String>,
    pub content: String,
    pub active_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FriendRequestRow {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub avatar_sha256: Option<String>,
    pub req_type: Option<i64>,
    pub ts: i64,
    pub content: Option<String>,
    pub is_sender: bool,
    pub scene: Option<i64>,
    pub remark: Option<String>,
    pub labels_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentNotificationRow {
    pub id: i64,
    pub local_id: i64,
    pub feed_id: Option<String>,
    pub notif_type: Option<i64>,
    pub ts: i64,
    pub from_user: Option<String>,
    pub from_nick: Option<String>,
    pub to_user: Option<String>,
    pub to_nick: Option<String>,
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MomentRow {
    pub id: i64,
    pub tid: String,
    pub author: String,
    pub author_name: String,
    pub author_avatar: Option<String>,
    pub posted_ts: i64,
    pub text: String,
    pub location: Option<String>,
    pub link_title: Option<String>,
    pub link_url: Option<String>,
    pub media_json: Option<String>,
    pub likes_json: Option<String>,
    pub comments_json: Option<String>,
    pub note: Option<String>,
    pub tags_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MessageTransferInfo {
    pub kind: String,
    pub status_code: Option<i64>,
    pub payer: Option<String>,
    pub receiver: Option<String>,
    pub pay_subtype: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferRow {
    pub transfer_id: String,
    pub kind: String,
    pub room_id: Option<String>,
    pub payer: Option<String>,
    pub receiver: Option<String>,
    pub server_id: Option<i64>,
    pub status_code: Option<i64>,
    pub begin_ts: Option<i64>,
    pub modified_ts: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memo: Option<String>,
    #[serde(default)]
    pub is_group_split: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatementRow {
    pub id: i64,
    pub blob_sha256: String,
    pub source: String,
    pub period_start: Option<i64>,
    pub period_end: Option<i64>,
    pub filename: Option<String>,
    pub imported_ms: i64,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusSummary {
    pub archive_uid: String,
    pub account: String,
    pub messages: i64,
    pub contacts: i64,
    pub blobs_present: i64,
    pub blobs_missing: i64,
    pub blobs_purged: i64,
    pub articles_total: i64,
    pub articles_pending: i64,
    pub moments: i64,
    pub emoticons: i64,
    pub statements: i64,
    pub index_dirty: i64,
    pub last_message_ts: Option<i64>,
    pub last_ingest_ms: Option<i64>,
    pub last_verify_ms: Option<i64>,
    pub last_backup_ms: Option<i64>,
    pub corrupt_blobs: usize,
    pub ocr_done: i64,
    pub ocr_total: i64,
    pub voice_done: i64,
    pub voice_total: i64,
}

fn kind_sql_predicate(kind: &str) -> Option<&'static str> {
    match kind {
        "body" => Some("length(trim(m.text)) > 0"),
        "ocr" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma JOIN blobs b ON b.sha256 = ma.blob_sha256 WHERE ma.message_id = m.id AND b.ocr_text IS NOT NULL AND length(trim(b.ocr_text)) > 0)",
        ),
        "voice" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma JOIN blobs b ON b.sha256 = ma.blob_sha256 WHERE ma.message_id = m.id AND b.transcript_text IS NOT NULL AND length(trim(b.transcript_text)) > 0)",
        ),
        "forward" => Some("m.forwarded_json IS NOT NULL AND length(trim(m.forwarded_json)) > 0"),
        "file" => Some(
            "EXISTS (SELECT 1 FROM message_attachments ma WHERE ma.message_id = m.id AND ma.filename IS NOT NULL AND length(trim(ma.filename)) > 0)",
        ),
        _ => None,
    }
}

fn parse_sql_msg_cursor(raw: &str) -> Option<(i64, i64, i64)> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 4 || parts[0] != "s" {
        return None;
    }
    Some((
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
        parts[3].parse().ok()?,
    ))
}

// ============================================================================
// Internal SQLite & Monotonic Upsert Helpers
// ============================================================================

/// Map well-known WeChat internal hardcoded box handles to human-readable `(title, kind)`.
pub fn known_system_contact(handle: &str) -> Option<(&'static str, &'static str)> {
    match handle {
        "brandservicebox@hardcode" => Some(("服务号", "service")),
        "brandprivatemsg@hardcode" => Some(("服务号私信", "service")),
        "notifymessage" => Some(("服务通知", "service")),
        "weixin" => Some(("微信团队", "service")),
        "fmessage" => Some(("朋友推荐消息", "service")),
        "moments" => Some(("朋友圈", "service")),
        _ => None,
    }
}

/// Extract transfer amount + memo (or red-envelope greeting) from the linked message's XML or text.
fn collect_room_summaries(rows: &mut rusqlite::Rows<'_>) -> Result<Vec<RoomSummary>> {
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let last_ts: i64 = r.get(17)?;
        let last_preview: Option<String> = r.get::<_, Option<String>>(18)?.map(|p| {
            if p.contains("<a ") && p.contains("</a>") {
                crate::wechat::rich::strip_inline_html_tags(&p)
            } else {
                p
            }
        });
        let last_sender_name: Option<String> = r.get(19)?;
        let last_msg_type: Option<i64> = r.get(20)?;
        let last_message = last_sender_name.map(|sender_name| RoomLastMessage {
            sender_name,
            preview: last_preview.clone().unwrap_or_default(),
            msg_type: last_msg_type.unwrap_or(1),
            sent_ts: last_ts,
        });
        out.push(RoomSummary {
            room_id: r.get(0)?,
            title: r.get(1)?,
            kind: r.get(2)?,
            avatar_sha256: r.get(3)?,
            announcement: r.get(4)?,
            announcement_editor: r.get(5)?,
            announcement_ts: r.get(6)?,
            owner: r.get(7)?,
            signature: r.get(8)?,
            region: r.get(9)?,
            labels_json: r.get(10)?,
            pinned_ts: r.get(11)?,
            is_hidden: r.get::<_, i64>(12)? != 0,
            draft: r.get(13)?,
            member_count: r.get(14)?,
            message_count: r.get(15)?,
            first_ts: r.get(16)?,
            last_ts,
            last_preview,
            last_message,
            match_info: None,
        });
    }
    Ok(out)
}

#[derive(Debug, Default)]
struct ExtractedTransferFields {
    amount: Option<String>,
    memo: Option<String>,
    payer: Option<String>,
    receiver: Option<String>,
    xml_status_code: Option<i64>,
}

pub fn is_group_room_id(room_id: &str) -> bool {
    room_id.ends_with("@chatroom") || room_id.ends_with("@im.chatroom")
}

fn non_empty_opt(s: Option<String>) -> Option<String> {
    s.and_then(|v| {
        let t = v.trim();
        if t.is_empty() {
            None
        } else if t.len() == v.len() {
            Some(v)
        } else {
            Some(t.to_string())
        }
    })
}

fn extract_raw_json_content(raw_json: &str) -> Option<String> {
    let v = serde_json::from_str::<serde_json::Value>(raw_json).ok()?;
    let content = v.get("content")?.as_str()?;
    content.contains('<').then(|| content.to_string())
}

fn refine_transfer_status_code(
    kind: &str,
    db_status_code: Option<i64>,
    xml_status_code: Option<i64>,
) -> Option<i64> {
    if kind != "transfer" {
        return db_status_code;
    }
    // iOS `MM.sqlite` uses a binary status (`1 -> 3`) that labels refunded (`paysubtype=9`)
    // and expired (`paysubtype=10`) transfers as received; let terminal XML subtypes win.
    if matches!(xml_status_code, Some(4 | 5)) {
        return xml_status_code;
    }
    match db_status_code {
        Some(c) if c > 0 => Some(c),
        _ => xml_status_code.or(db_status_code),
    }
}

fn extract_transfer_msg_fields(
    kind: &str,
    msg_text: Option<&str>,
    msg_raw_json: Option<&str>,
) -> ExtractedTransferFields {
    let mut out = ExtractedTransferFields::default();

    if let Some(content) = msg_raw_json.and_then(extract_raw_json_content) {
        if kind == "red_envelope" {
            out.memo = crate::wechat::rich::extract_red_envelope_wish(&content);
        } else {
            let parsed = crate::wechat::rich::extract_transfer_details(&content);
            out.amount = parsed.amount;
            out.memo = parsed.memo;
            out.payer = parsed.payer;
            out.receiver = parsed.receiver;
            out.xml_status_code = crate::wechat::rich::transfer_status_code_from_subtype(
                parsed.pay_subtype.as_deref(),
            );
        }
    }

    if let Some(text) = msg_text.map(str::trim).filter(|s| !s.is_empty()) {
        if kind == "red_envelope" {
            if out.memo.is_none() {
                if let Some(rest) = text
                    .strip_prefix("[微信红包]")
                    .or_else(|| text.strip_prefix("[红包]"))
                {
                    let rest = rest.trim();
                    if !rest.is_empty() {
                        out.memo = Some(rest.to_string());
                    }
                }
            }
        } else if let Some(inner_and_rest) = text.strip_prefix('[') {
            if let Some((bracket, after)) = inner_and_rest.split_once(']') {
                if out.amount.is_none() {
                    if let Some((_, fee)) = bracket.split_once(' ') {
                        let fee = fee.trim();
                        if !fee.is_empty()
                            && (fee.starts_with('¥')
                                || fee.starts_with('￥')
                                || fee.starts_with('$')
                                || fee.chars().next().is_some_and(|c| c.is_ascii_digit()))
                        {
                            out.amount = Some(fee.replace('￥', "¥"));
                        }
                    }
                }
                if out.memo.is_none() {
                    let after = after.trim();
                    if !after.is_empty() {
                        out.memo = Some(after.to_string());
                    }
                }
            }
        }
    }

    // Normalize full-width currency symbol to `¥` for consistent display.
    out.amount = out.amount.map(|a| a.replace('￥', "¥"));
    out
}

fn acquire_write_lock(paths: &ArchivePaths) -> Result<File> {
    fs::create_dir_all(paths.root())?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(paths.write_lock_path())?;
    file.lock_exclusive()
        .context("failed to acquire write.lock")?;
    Ok(file)
}

fn write_corrupt_exclude_file(state: &LocalState, corrupt_exclude: Option<&Path>) -> Result<()> {
    if let Some(excl_path) = corrupt_exclude {
        if let Some(ep) = excl_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(ep)?;
        }
        let mut out = String::new();
        for sha in &state.corrupt_blobs {
            out.push_str(&format!("objects/{}/{}\n", &sha[..2], sha));
        }
        fs::write(excl_path, out)?;
    }
    Ok(())
}

fn configure_conn(conn: &Connection, readonly: bool) -> Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    if !readonly {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -32000;
             PRAGMA wal_autocheckpoint = 4000;
             PRAGMA journal_size_limit = 67108864;
             PRAGMA mmap_size = 268435456;",
        )?;
    } else {
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -16000;
             PRAGMA mmap_size = 268435456;",
        )?;
    }
    Ok(())
}

fn load_meta(conn: &Connection) -> Result<ArchiveMeta> {
    conn.query_row(
        "SELECT archive_uid, account, schema_ver, created_ms FROM meta WHERE singleton = 1",
        [],
        |r| {
            Ok(ArchiveMeta {
                archive_uid: r.get(0)?,
                account: r.get(1)?,
                schema_ver: r.get(2)?,
                created_ms: r.get(3)?,
            })
        },
    )
    .context("missing or corrupt archive.db meta table")
}

fn is_blocklisted_tx(conn: &Connection, entity_kind: &str, key: &str) -> Result<bool> {
    let key_hash = objects::sha256_bytes(key.as_bytes());
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM purge_blocklist WHERE entity_kind = ?1 AND key_hash = ?2",
            params![entity_kind, key_hash],
            |r| r.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

fn insert_blocklist_tx(tx: &Transaction<'_>, entity_kind: &str, key: &str, now: i64) -> Result<()> {
    let key_hash = objects::sha256_bytes(key.as_bytes());
    tx.execute(
        "INSERT OR IGNORE INTO purge_blocklist (entity_kind, key_hash, purged_ms)
         VALUES (?1, ?2, ?3)",
        params![entity_kind, key_hash, now],
    )?;
    Ok(())
}

fn enqueue_dirty_tx(tx: &Transaction<'_>, entity_kind: &str, id: i64, op: &str) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO index_dirty (entity_kind, entity_id, op) VALUES (?1, ?2, ?3)
         ON CONFLICT(entity_kind, entity_id) DO UPDATE SET op = excluded.op
         WHERE index_dirty.op IS NOT excluded.op",
    )?;
    stmt.execute(params![entity_kind, id, op])?;
    Ok(())
}

fn upsert_blob_tx(
    tx: &Transaction<'_>,
    sha256: &str,
    bytes: i64,
    mime: Option<&str>,
    media_kind: Option<&str>,
    status: &str,
    now: i64,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO blobs (sha256, bytes, mime, media_kind, status, first_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(sha256) DO UPDATE SET
           bytes = CASE WHEN excluded.status = 'present' THEN excluded.bytes
                        WHEN blobs.bytes = 0 THEN excluded.bytes
                        ELSE blobs.bytes END,
           mime = COALESCE(blobs.mime, excluded.mime),
           media_kind = COALESCE(blobs.media_kind, excluded.media_kind),
           status = CASE WHEN blobs.status = 'purged' THEN 'purged'
                         WHEN blobs.status = 'present' OR excluded.status = 'present' THEN 'present'
                         ELSE 'missing' END
         WHERE
           blobs.bytes IS NOT (CASE WHEN excluded.status = 'present' THEN excluded.bytes
                                    WHEN blobs.bytes = 0 THEN excluded.bytes
                                    ELSE blobs.bytes END)
           OR blobs.mime IS NOT COALESCE(blobs.mime, excluded.mime)
           OR blobs.media_kind IS NOT COALESCE(blobs.media_kind, excluded.media_kind)
           OR blobs.status IS NOT (CASE WHEN blobs.status = 'purged' THEN 'purged'
                                        WHEN blobs.status = 'present' OR excluded.status = 'present' THEN 'present'
                                        ELSE 'missing' END)",
    )?;
    stmt.execute(params![sha256, bytes, mime, media_kind, status, now])?;
    Ok(())
}

fn update_blob_enrichment_tx(
    tx: &Transaction<'_>,
    sha256: &str,
    ocr_text: Option<&str>,
    transcript_text: Option<&str>,
    transcript_segments_json: Option<&str>,
    enrich_model: Option<&str>,
    enqueue_dirty: bool,
) -> Result<usize> {
    let changes = {
        let mut stmt = tx.prepare_cached(
            "UPDATE blobs SET
               ocr_text = COALESCE(?2, ocr_text),
               transcript_text = COALESCE(?3, transcript_text),
               transcript_segments_json = COALESCE(?4, transcript_segments_json),
               enrich_model = COALESCE(?5, enrich_model)
             WHERE sha256 = ?1
               AND (
                 ocr_text IS NOT COALESCE(?2, ocr_text)
                 OR transcript_text IS NOT COALESCE(?3, transcript_text)
                 OR transcript_segments_json IS NOT COALESCE(?4, transcript_segments_json)
                 OR enrich_model IS NOT COALESCE(?5, enrich_model)
               )",
        )?;
        stmt.execute(params![
            sha256,
            ocr_text,
            transcript_text,
            transcript_segments_json,
            enrich_model
        ])?
    };
    if !enqueue_dirty || changes == 0 {
        return Ok(0);
    }
    // Mark every message referencing this blob dirty so Tantivy picks up OCR/transcript.
    let ids: Vec<i64> = {
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT message_id FROM message_attachments WHERE blob_sha256 = ?1",
        )?;
        let rows = stmt
            .query_map([sha256], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    for id in &ids {
        enqueue_dirty_tx(tx, "message", *id, "upsert")?;
    }
    Ok(ids.len())
}

/// Count completed `empty` outcomes in `enrich_attempts` for present blobs that still have NULL
/// text columns:
/// - OCR: chat image attachments (`role = 'image'`), plus how many of those are `< 10 KiB` (so
///   `ocr_total` includes them if run with a lower `--min-bytes` and `ocr_done <= ocr_total`).
/// - Voice: present audio blobs, plus how many lack an `audio/%` MIME.
fn empty_enrich_coverage_adjustments(conn: &Connection) -> Result<(i64, i64, i64, i64)> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'enrich_attempts')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok((0, 0, 0, 0));
    }
    let (ocr_done, ocr_lt10k): (i64, i64) = conn.query_row(
        "SELECT
           COUNT(*),
           COALESCE(SUM(CASE WHEN b.bytes < 10240 THEN 1 ELSE 0 END), 0)
         FROM enrich_attempts ea
         CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
         WHERE ea.kind = 'ocr'
           AND ea.outcome = 'empty'
           AND b.status = 'present'
           AND b.ocr_text IS NULL
           AND EXISTS (
               SELECT 1 FROM message_attachments ma
               WHERE ma.blob_sha256 = ea.blob_sha256
                 AND ma.role = 'image'
                 AND ma.blob_sha256 IS NOT NULL
           )",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let (voice_done, voice_extra_total): (i64, i64) = conn.query_row(
        "SELECT
           COUNT(*),
           COALESCE(SUM(CASE WHEN COALESCE(b.mime, '') NOT LIKE 'audio/%' THEN 1 ELSE 0 END), 0)
         FROM enrich_attempts ea
         CROSS JOIN blobs b ON b.sha256 = ea.blob_sha256
         WHERE ea.kind = 'transcript'
           AND ea.outcome = 'empty'
           AND b.status = 'present'
           AND b.transcript_text IS NULL",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((ocr_done, ocr_lt10k, voice_done, voice_extra_total))
}

fn upsert_contact_tx(
    tx: &Transaction<'_>,
    c: &ContactInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<()> {
    let avatar = c
        .avatar_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let kind = match c.kind.as_str() {
        "person" | "group" | "biz" | "service" => c.kind.as_str(),
        _ => "person",
    };
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO contacts (
               handle, kind, alias_id, nickname, remark, avatar_sha256,
               announcement, announcement_editor, announcement_ts, owner,
               signature, region, labels_json, extra_json, raw_json, updated_ms
             ) VALUES (
               ?1, ?2, NULLIF(?3, ''), NULLIF(?4, ''), NULLIF(?5, ''), ?6,
               NULLIF(?7, ''), NULLIF(?8, ''), ?9, NULLIF(?10, ''),
               NULLIF(?11, ''), NULLIF(?12, ''), ?13, ?14, ?15, ?16
             )
             ON CONFLICT(handle) DO UPDATE SET
               kind = excluded.kind,
               alias_id = COALESCE(excluded.alias_id, contacts.alias_id),
               nickname = COALESCE(excluded.nickname, contacts.nickname),
               remark = COALESCE(excluded.remark, contacts.remark),
               avatar_sha256 = COALESCE(excluded.avatar_sha256, contacts.avatar_sha256),
               announcement = COALESCE(excluded.announcement, contacts.announcement),
               announcement_editor = COALESCE(excluded.announcement_editor, contacts.announcement_editor),
               announcement_ts = COALESCE(excluded.announcement_ts, contacts.announcement_ts),
               owner = COALESCE(excluded.owner, contacts.owner),
               signature = COALESCE(excluded.signature, contacts.signature),
               region = COALESCE(excluded.region, contacts.region),
               labels_json = COALESCE(excluded.labels_json, contacts.labels_json),
               extra_json = COALESCE(excluded.extra_json, contacts.extra_json),
               raw_json = COALESCE(excluded.raw_json, contacts.raw_json),
               updated_ms = excluded.updated_ms
             WHERE
               contacts.kind IS NOT excluded.kind
               OR contacts.alias_id IS NOT COALESCE(excluded.alias_id, contacts.alias_id)
               OR contacts.nickname IS NOT COALESCE(excluded.nickname, contacts.nickname)
               OR contacts.remark IS NOT COALESCE(excluded.remark, contacts.remark)
               OR contacts.avatar_sha256 IS NOT COALESCE(excluded.avatar_sha256, contacts.avatar_sha256)
               OR contacts.announcement IS NOT COALESCE(excluded.announcement, contacts.announcement)
               OR contacts.announcement_editor IS NOT COALESCE(excluded.announcement_editor, contacts.announcement_editor)
               OR contacts.announcement_ts IS NOT COALESCE(excluded.announcement_ts, contacts.announcement_ts)
               OR contacts.owner IS NOT COALESCE(excluded.owner, contacts.owner)
               OR contacts.signature IS NOT COALESCE(excluded.signature, contacts.signature)
               OR contacts.region IS NOT COALESCE(excluded.region, contacts.region)
               OR contacts.labels_json IS NOT COALESCE(excluded.labels_json, contacts.labels_json)
               OR contacts.extra_json IS NOT COALESCE(excluded.extra_json, contacts.extra_json)
               OR contacts.raw_json IS NOT COALESCE(excluded.raw_json, contacts.raw_json)",
        )?;
        stmt.execute(params![
            c.handle,
            kind,
            c.alias_id.as_deref().unwrap_or(""),
            c.nickname.as_deref().unwrap_or(""),
            c.remark.as_deref().unwrap_or(""),
            avatar,
            c.announcement.as_deref().unwrap_or(""),
            c.announcement_editor.as_deref().unwrap_or(""),
            c.announcement_ts,
            c.owner.as_deref().unwrap_or(""),
            c.signature.as_deref().unwrap_or(""),
            c.region.as_deref().unwrap_or(""),
            c.labels_json,
            c.extra_json,
            c.raw_json,
            now
        ])?;
    }

    for name in [
        c.nickname.as_deref(),
        c.remark.as_deref(),
        c.alias_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !name.trim().is_empty() {
            record_alias_tx(tx, &c.handle, "", name, now)?;
        }
    }
    for (room_id, rname) in &c.room_nicknames {
        if !room_id.is_empty() && !rname.trim().is_empty() {
            record_alias_tx(tx, &c.handle, room_id, rname, now)?;
        }
    }
    Ok(())
}

fn record_alias_tx(
    tx: &Transaction<'_>,
    handle: &str,
    room_id: &str,
    name: &str,
    now: i64,
) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT OR IGNORE INTO contact_aliases (handle, room_id, name, first_seen_ms, last_seen_ms)
         VALUES (?1, ?2, ?3, ?4, ?4)",
    )?;
    stmt.execute(params![handle, room_id, name, now])?;
    Ok(())
}

fn lookup_contact_display_tx(tx: &Transaction<'_>, handle: &str) -> Option<String> {
    tx.prepare_cached(
        "SELECT COALESCE(NULLIF(remark, ''), NULLIF(nickname, '')) FROM contacts WHERE handle = ?1",
    )
    .ok()?
    .query_row([handle], |r| r.get::<_, Option<String>>(0))
    .ok()
    .flatten()
    .filter(|s| !s.trim().is_empty())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct MessageMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sticker_md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pay_subtype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_payer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_receiver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_amount: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transfer_memo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    is_group_split: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_text: Option<String>,
}

impl MessageMeta {
    fn is_empty(&self) -> bool {
        self.sticker_md5.is_none()
            && self.link_url.is_none()
            && self.link_source.is_none()
            && self.transfer_id.is_none()
            && self.pay_subtype.is_none()
            && self.transfer_payer.is_none()
            && self.transfer_receiver.is_none()
            && self.transfer_amount.is_none()
            && self.transfer_memo.is_none()
            && self.is_group_split.is_none()
            && self.reply_sender.is_none()
            && self.reply_text.is_none()
    }
}

fn parse_message_meta(meta_json: Option<&str>) -> Option<MessageMeta> {
    let raw = meta_json?.trim();
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

/// Extract compact read-path metadata from `raw_json` once at ingest/reparse time so hot chat
/// page loads do not need to decompress cold `message_raw` or re-parse XML.
fn extract_message_meta(msg_type: i64, sub_type: i64, raw_json: &str) -> Option<String> {
    if raw_json.len() <= 2 {
        return None;
    }
    let is_sticker = msg_type == 47 || (msg_type == 49 && sub_type == 8);
    let is_link = msg_type == 49 && crate::wechat::rich::is_link_card_sub_type(sub_type);
    let is_transfer = msg_type == 49 && sub_type == 2000;
    let is_red_packet = msg_type == 49 && sub_type == 2001;
    let is_quote = msg_type == 49 && sub_type == 57;
    if !(is_sticker || is_link || is_transfer || is_red_packet || is_quote) {
        return None;
    }
    let body = extract_raw_json_content(raw_json).unwrap_or_else(|| raw_json.to_string());
    let mut meta = MessageMeta::default();
    if is_sticker {
        meta.sticker_md5 = crate::wechat::emoticons::extract_xml_attr(&body, "md5")
            .map(|s| s.to_ascii_lowercase());
    }
    if is_link {
        let lm = crate::wechat::rich::extract_link_card_meta(&body);
        meta.link_url = lm.url;
        meta.link_source = lm.source;
    }
    if is_transfer {
        let p = crate::wechat::rich::extract_transfer_details(&body);
        meta.transfer_id = p.transfer_id;
        meta.pay_subtype = p.pay_subtype;
        meta.transfer_payer = p.payer;
        meta.transfer_receiver = p.receiver;
        meta.transfer_amount = p.amount.map(|a| a.replace('￥', "¥"));
        meta.transfer_memo = p.memo;
    }
    if is_red_packet {
        meta.transfer_memo = crate::wechat::rich::extract_red_envelope_wish(&body);
        if crate::wechat::rich::is_group_split_xml(&body) {
            meta.is_group_split = Some(true);
        }
    }
    if is_quote {
        if let Some((sender, text)) = crate::wechat::rich::extract_reply_preview(&body) {
            if !sender.is_empty() {
                meta.reply_sender = Some(sender);
            }
            if !text.is_empty() {
                meta.reply_text = Some(text);
            }
        }
    }
    if meta.is_empty() {
        None
    } else {
        serde_json::to_string(&meta).ok()
    }
}

fn compress_raw_json(raw: &str) -> Result<Vec<u8>> {
    zstd::bulk::compress(raw.as_bytes(), 3).context("zstd compress message_raw failed")
}

fn resolve_raw_json(legacy_raw: String, raw_zstd: Option<&[u8]>) -> String {
    if let Some(blob) = raw_zstd {
        if let Ok(decompressed) = zstd::bulk::decompress(blob, 16 * 1024 * 1024) {
            if let Ok(s) = String::from_utf8(decompressed) {
                return s;
            }
        }
    }
    legacy_raw
}

fn load_single_message_raw_tx(
    tx: &Transaction<'_>,
    msg_id: i64,
    legacy_raw: &str,
) -> Result<String> {
    let zstd_blob: Option<Vec<u8>> = {
        let mut stmt =
            tx.prepare_cached("SELECT raw_zstd FROM message_raw WHERE message_id = ?1")?;
        stmt.query_row([msg_id], |r| r.get(0)).optional()?
    };
    Ok(resolve_raw_json(
        legacy_raw.to_string(),
        zstd_blob.as_deref(),
    ))
}

struct ExistingMessageRow {
    id: i64,
    msg_key: String,
    source_key: Option<String>,
    server_id: Option<i64>,
    sender: String,
    outgoing: i64,
    msg_type: i64,
    sub_type: i64,
    sent_ts: i64,
    sort_seq: i64,
    recalled: i64,
    text: String,
    reply_to_key: Option<String>,
    forwarded_json: Option<String>,
    meta_json: Option<String>,
    raw_json: String,
}

fn fetch_existing_message_tx(
    tx: &Transaction<'_>,
    sql: &str,
    key: &str,
) -> Result<Option<ExistingMessageRow>> {
    let mut stmt = tx.prepare_cached(sql)?;
    stmt.query_row([key], |r| {
        Ok(ExistingMessageRow {
            id: r.get(0)?,
            msg_key: r.get(1)?,
            source_key: r.get(2)?,
            server_id: r.get(3)?,
            sender: r.get(4)?,
            outgoing: r.get(5)?,
            msg_type: r.get(6)?,
            sub_type: r.get(7)?,
            sent_ts: r.get(8)?,
            sort_seq: r.get(9)?,
            recalled: r.get(10)?,
            text: r.get(11)?,
            reply_to_key: r.get(12)?,
            forwarded_json: r.get(13)?,
            meta_json: r.get(14)?,
            raw_json: r.get(15)?,
        })
    })
    .optional()
    .map_err(Into::into)
}

fn source_key_owned_by_other_tx(
    tx: &Transaction<'_>,
    source_key: &str,
    exclude_id: Option<i64>,
) -> Result<bool> {
    let mut stmt = tx.prepare_cached("SELECT id FROM messages WHERE source_key = ?1")?;
    let owner: Option<i64> = stmt.query_row([source_key], |r| r.get(0)).optional()?;
    Ok(owner.is_some_and(|oid| Some(oid) != exclude_id))
}

fn upsert_message_tx(
    tx: &Transaction<'_>,
    m: &MessageInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<i64> {
    const MSG_SELECT_BY_KEY: &str = "SELECT id, msg_key, source_key, server_id, sender, outgoing, \
        msg_type, sub_type, sent_ts, sort_seq, recalled, text, reply_to_key, forwarded_json, meta_json, raw_json \
        FROM messages WHERE msg_key = ?1";
    const MSG_SELECT_BY_SRC: &str = "SELECT id, msg_key, source_key, server_id, sender, outgoing, \
        msg_type, sub_type, sent_ts, sort_seq, recalled, text, reply_to_key, forwarded_json, meta_json, raw_json \
        FROM messages WHERE source_key = ?1";

    // 1. Resolve existing message by msg_key, or fallback to source_key for late server_id backfill
    //    / server_id-cleared recall. Never merge two DISTINCT `srv:` messages that collided on
    //    `source_key` across shards or pre-fix records!
    let mut insert_source_key: Option<&str> = m.source_key.as_deref();
    let existing = match fetch_existing_message_tx(tx, MSG_SELECT_BY_KEY, &m.msg_key)? {
        Some(row) => Some(row),
        None => match m.source_key.as_deref() {
            Some(sk) => match fetch_existing_message_tx(tx, MSG_SELECT_BY_SRC, sk)? {
                Some(row)
                    if row.msg_key.starts_with("srv:")
                        && m.msg_key.starts_with("srv:")
                        && row.msg_key != m.msg_key =>
                {
                    // Distinct server message already owns this source_key: refuse to overwrite it,
                    // and insert the incoming message with NULL source_key to avoid UNIQUE poison-pill.
                    insert_source_key = None;
                    None
                }
                other => other,
            },
            None => None,
        },
    };

    let resolved_text: std::borrow::Cow<'_, str> =
        if matches!(m.msg_type, 10000 | 10002) && m.text.contains("$wxid_") {
            std::borrow::Cow::Owned(crate::wechat::rich::resolve_inline_wxid_placeholders(
                &m.text,
                |handle| lookup_contact_display_tx(tx, handle),
            ))
        } else {
            std::borrow::Cow::Borrowed(m.text.as_str())
        };

    let recall_target = m
        .recall_target_server_id
        .or_else(|| extract_recall_newmsgid(m.msg_type, &m.raw_json, &resolved_text));

    let (msg_id, search_dirty) = if let Some(old) = existing {
        let incoming_is_recall = m.recalled
            || (!matches!(old.msg_type, 10000 | 10002) && matches!(m.msg_type, 10000 | 10002))
            || recall_target.is_some_and(|target| {
                m.server_id == Some(target) || old.msg_key == format!("srv:{}:{target}", m.room_id)
            });
        let merged_msg_key = if old.msg_key.starts_with("srv:") && !m.msg_key.starts_with("srv:") {
            old.msg_key.clone()
        } else {
            m.msg_key.clone()
        };
        let merged_source_key = match m.source_key.as_deref() {
            Some(sk) if old.source_key.as_deref() == Some(sk) => Some(sk.to_string()),
            Some(sk) if !source_key_owned_by_other_tx(tx, sk, Some(old.id))? => {
                Some(sk.to_string())
            }
            _ => old.source_key.clone(),
        };
        let merged_server_id = m.server_id.or(old.server_id);
        let update_sender = (!incoming_is_recall || old.sender.is_empty()) && !m.sender.is_empty();
        let merged_sender = if update_sender {
            m.sender.as_str()
        } else {
            old.sender.as_str()
        };
        let merged_outgoing = if update_sender {
            m.outgoing as i64
        } else {
            old.outgoing
        };
        let merged_recalled = (old.recalled != 0 || incoming_is_recall) as i64;
        // Never overwrite archived message content (including empty text on media rows)
        // with an in-place recall notice or empty string.
        let merged_text = if incoming_is_recall {
            if matches!(old.msg_type, 10000 | 10002)
                && old.text.is_empty()
                && !resolved_text.is_empty()
            {
                resolved_text.as_ref()
            } else {
                old.text.as_str()
            }
        } else if !resolved_text.is_empty() {
            resolved_text.as_ref()
        } else {
            old.text.as_str()
        };
        let merged_reply_to = m.reply_to_key.as_deref().or(old.reply_to_key.as_deref());
        let merged_fwd = if incoming_is_recall {
            old.forwarded_json.as_deref()
        } else {
            m.forwarded_json.as_deref().or(old.forwarded_json.as_deref())
        };
        let preserve_raw = incoming_is_recall || m.raw_json.len() <= 2;

        // If a MediaUpgrade placeholder arrived before the main message (`sent_ts == 0`), backfill
        // the true timestamp, sort_seq, msg_type, and sub_type once the real message arrives.
        let backfill_shell = old.sent_ts == 0 && m.sent_ts > 0;
        let merged_sent_ts = if backfill_shell { m.sent_ts } else { old.sent_ts };
        let merged_sort_seq = if old.sort_seq == 0 && m.sort_seq > 0 {
            m.sort_seq
        } else {
            old.sort_seq
        };
        let merged_msg_type = if backfill_shell { m.msg_type } else { old.msg_type };
        let merged_sub_type = if backfill_shell { m.sub_type } else { old.sub_type };

        // Only read/update cold `message_raw` when an actual non-trivial raw payload arrived
        // (never rewrite cold XML on server_id backfill, recall toggles, or identical re-ingest).
        let (raw_changed, merged_meta) = if preserve_raw {
            (false, old.meta_json.clone())
        } else {
            let existing_raw = load_single_message_raw_tx(tx, old.id, &old.raw_json)?;
            if m.raw_json == existing_raw {
                (false, old.meta_json.clone())
            } else {
                let next_meta = extract_message_meta(merged_msg_type, merged_sub_type, &m.raw_json)
                    .or_else(|| old.meta_json.clone());
                (true, next_meta)
            }
        };

        let row_changed = merged_msg_key != old.msg_key
            || merged_source_key != old.source_key
            || merged_server_id != old.server_id
            || merged_sender != old.sender
            || merged_outgoing != old.outgoing
            || merged_msg_type != old.msg_type
            || merged_sub_type != old.sub_type
            || merged_sent_ts != old.sent_ts
            || merged_sort_seq != old.sort_seq
            || merged_recalled != old.recalled
            || merged_text != old.text
            || merged_reply_to != old.reply_to_key.as_deref()
            || merged_fwd != old.forwarded_json.as_deref()
            || merged_meta != old.meta_json;

        let search_changed = merged_sender != old.sender
            || merged_text != old.text
            || merged_fwd != old.forwarded_json.as_deref()
            || merged_sent_ts != old.sent_ts
            || merged_sort_seq != old.sort_seq;

        if raw_changed {
            let compressed = compress_raw_json(&m.raw_json)?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_raw (message_id, raw_zstd) VALUES (?1, ?2)
                 ON CONFLICT(message_id) DO UPDATE SET raw_zstd = excluded.raw_zstd",
            )?;
            stmt.execute(params![old.id, compressed])?;
        }

        if row_changed || (raw_changed && !old.raw_json.is_empty()) {
            let next_inline_raw = if raw_changed { "" } else { old.raw_json.as_str() };
            let mut stmt = tx.prepare_cached(
                "UPDATE messages SET
                   msg_key = ?2,
                   source_key = ?3,
                   server_id = ?4,
                   sender = ?5,
                   outgoing = ?6,
                   msg_type = ?7,
                   sub_type = ?8,
                   sent_ts = ?9,
                   sort_seq = ?10,
                   recalled = ?11,
                   text = ?12,
                   reply_to_key = ?13,
                   forwarded_json = ?14,
                   meta_json = ?15,
                   raw_json = ?16,
                   updated_ms = ?17
                 WHERE id = ?1",
            )?;
            stmt.execute(params![
                old.id,
                merged_msg_key,
                merged_source_key,
                merged_server_id,
                merged_sender,
                merged_outgoing,
                merged_msg_type,
                merged_sub_type,
                merged_sent_ts,
                merged_sort_seq,
                merged_recalled,
                merged_text,
                merged_reply_to,
                merged_fwd,
                merged_meta,
                next_inline_raw,
                now
            ])?;
        }
        (old.id, search_changed)
    } else {
        let meta_json = extract_message_meta(m.msg_type, m.sub_type, &m.raw_json);
        let msg_id = {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO messages (
                   msg_key, source_key, room_id, sender, server_id, msg_type, sub_type,
                   sent_ts, sort_seq, outgoing, recalled, text, reply_to_key, forwarded_json,
                   meta_json, raw_json, updated_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, '', ?16)",
            )?;
            stmt.execute(params![
                m.msg_key,
                insert_source_key,
                m.room_id,
                m.sender,
                m.server_id,
                m.msg_type,
                m.sub_type,
                m.sent_ts,
                m.sort_seq,
                m.outgoing as i64,
                m.recalled as i64,
                resolved_text.as_ref(),
                m.reply_to_key,
                m.forwarded_json,
                meta_json,
                now
            ])?;
            tx.last_insert_rowid()
        };
        if m.raw_json.len() > 2 {
            let compressed = compress_raw_json(&m.raw_json)?;
            let mut stmt = tx.prepare_cached(
                "INSERT INTO message_raw (message_id, raw_zstd) VALUES (?1, ?2)",
            )?;
            stmt.execute(params![msg_id, compressed])?;
        }
        (msg_id, true)
    };

    let mut att_changed = false;
    for att in &m.attachments {
        if upsert_attachment_tx(tx, msg_id, att, blocked_blobs)? {
            att_changed = true;
        }
    }
    if search_dirty || att_changed {
        enqueue_dirty_tx(tx, "message", msg_id, "upsert")?;
    }

    // Handle independent recall notice (msg_type = 10002 with <revokemsg><newmsgid>).
    if let Some(target_srv) = recall_target {
        let _ = mark_recalled_by_server_id_tx(tx, &m.room_id, target_srv, now)?;
    }

    Ok(msg_id)
}

fn mark_recalled_by_server_id_tx(
    tx: &Transaction<'_>,
    room_id: &str,
    server_id: i64,
    now: i64,
) -> Result<bool> {
    let msg_key = format!("srv:{room_id}:{server_id}");
    let target: Option<i64> = {
        let mut stmt = tx.prepare_cached("SELECT id FROM messages WHERE msg_key = ?1")?;
        stmt.query_row(params![msg_key], |r| r.get(0)).optional()?
    };
    let Some(id) = target else {
        return Ok(false);
    };
    let changed = {
        let mut stmt = tx.prepare_cached(
            "UPDATE messages SET recalled = 1, updated_ms = ?1 WHERE id = ?2 AND recalled = 0",
        )?;
        stmt.execute(params![now, id])?
    };
    // `recalled` is not indexed in Tantivy (build_message_document), so toggling it must not
    // enqueue a redundant index_dirty rewrite.
    Ok(changed > 0)
}

fn extract_recall_newmsgid(msg_type: i64, raw_json: &str, text: &str) -> Option<i64> {
    if msg_type != 10002 && msg_type != 10000 {
        return None;
    }
    for haystack in [raw_json, text] {
        if let Some(start) = haystack.find("<newmsgid>") {
            let rest = &haystack[start + "<newmsgid>".len()..];
            if let Some(end) = rest.find("</newmsgid>") {
                let inner = rest[..end].trim();
                let inner = inner
                    .strip_prefix("<![CDATA[")
                    .and_then(|s| s.strip_suffix("]]>"))
                    .unwrap_or(inner)
                    .trim();
                if let Ok(v) = inner.parse::<i64>() {
                    if v > 0 {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn quality_rank(q: &str) -> u8 {
    match q {
        "original" => 2,
        "thumb" => 1,
        _ => 0,
    }
}

fn upsert_attachment_tx(
    tx: &Transaction<'_>,
    message_id: i64,
    att: &AttachmentInput,
    blocked_blobs: &BTreeSet<String>,
) -> Result<bool> {
    let blob_sha = att
        .blob_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let thumb_sha = att
        .thumb_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let new_q = match att.quality.as_str() {
        "original" | "thumb" | "none" => att.quality.as_str(),
        _ => "none",
    };

    type ExistingAtt = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    );
    let existing: Option<ExistingAtt> = {
        let mut stmt = tx.prepare_cached(
            "SELECT quality, blob_sha256, thumb_sha256, filename, duration_ms, width, height
             FROM message_attachments WHERE message_id = ?1 AND slot = ?2",
        )?;
        stmt.query_row(params![message_id, att.slot], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .optional()?
    };

    if let Some((old_q, old_blob, old_thumb, old_fname, old_dur, old_w, old_h)) = existing {
        let upgrade = quality_rank(new_q) >= quality_rank(&old_q);
        let final_q = if upgrade { new_q } else { old_q.as_str() };
        let final_blob = if upgrade && blob_sha.is_some() {
            blob_sha
        } else {
            old_blob.as_deref()
        };
        let final_thumb = thumb_sha.or(old_thumb.as_deref());
        let final_fname = old_fname.as_deref().or(att.filename.as_deref());
        let final_dur = old_dur.or(att.duration_ms);
        let final_w = old_w.or(att.width);
        let final_h = old_h.or(att.height);

        let changed = final_q != old_q
            || final_blob != old_blob.as_deref()
            || final_thumb != old_thumb.as_deref()
            || final_fname != old_fname.as_deref()
            || final_dur != old_dur
            || final_w != old_w
            || final_h != old_h;

        if changed {
            let mut stmt = tx.prepare_cached(
                "UPDATE message_attachments SET
                   quality = ?3,
                   blob_sha256 = ?4,
                   thumb_sha256 = ?5,
                   filename = ?6,
                   duration_ms = ?7,
                   width = ?8,
                   height = ?9
                 WHERE message_id = ?1 AND slot = ?2",
            )?;
            stmt.execute(params![
                message_id,
                att.slot,
                final_q,
                final_blob,
                final_thumb,
                final_fname,
                final_dur,
                final_w,
                final_h
            ])?;
        }
        Ok(changed)
    } else {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO message_attachments (
               message_id, slot, role, quality, blob_sha256, thumb_sha256,
               filename, duration_ms, width, height
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        stmt.execute(params![
            message_id,
            att.slot,
            att.role,
            new_q,
            blob_sha,
            thumb_sha,
            att.filename,
            att.duration_ms,
            att.width,
            att.height
        ])?;
        Ok(true)
    }
}

fn article_state_rank(s: &str) -> u8 {
    match s {
        "complete" => 4,
        "partial" => 3,
        "blocked" | "deleted" => 2,
        "failed" => 1,
        _ => 0,
    }
}

fn upsert_article_tx(
    tx: &Transaction<'_>,
    a: &ArticleInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<(i64, Option<(String, i64)>)> {
    let html_sha = a
        .html_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    let filtered_assets: BTreeMap<String, String> = a
        .assets
        .iter()
        .filter(|(_, v)| !blocked_blobs.contains(v.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    type ExistingArticle = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        String,
        Option<String>,
        String,
        Option<String>,
        Option<i64>,
    );
    let existing: Option<ExistingArticle> = tx
        .query_row(
            "SELECT id, publisher_name, title, author, published_ts, capture_state,
                    html_sha256, body_text, assets_json, captured_ms
             FROM articles WHERE canonical_key = ?1",
            [&a.canonical_key],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                ))
            },
        )
        .optional()?;

    let (article_id, article_changed) = if let Some((
        id,
        old_pub,
        old_title,
        old_author,
        old_pub_ts,
        old_state,
        old_html_sha,
        old_body,
        old_assets_json,
        old_captured_ms,
    )) = existing
    {
        let mut merged_assets: BTreeMap<String, String> = old_assets_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        for (k, v) in filtered_assets {
            merged_assets.entry(k).or_insert(v);
        }
        let assets_str = if merged_assets.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&merged_assets)?)
        };

        let allow_overwrite = a.force
            || (old_state != "complete"
                && article_state_rank(&a.capture_state) >= article_state_rank(&old_state));

        if allow_overwrite {
            let new_pub = a.publisher_name.as_deref().or(old_pub.as_deref());
            let new_title = a.title.as_deref().or(old_title.as_deref());
            let new_author = a.author.as_deref().or(old_author.as_deref());
            let new_pub_ts = a.published_ts.or(old_pub_ts);
            let new_html = html_sha.or(old_html_sha.as_deref());
            let new_body = if !a.body_text.is_empty() {
                a.body_text.as_str()
            } else {
                old_body.as_str()
            };
            let new_assets = assets_str.as_deref().or(old_assets_json.as_deref());
            let searchable_changed = new_pub != old_pub.as_deref()
                || new_title != old_title.as_deref()
                || new_author != old_author.as_deref()
                || new_pub_ts != old_pub_ts
                || new_body != old_body;
            let changed = searchable_changed
                || a.capture_state != old_state
                || new_html != old_html_sha.as_deref()
                || new_assets != old_assets_json.as_deref();
            if changed {
                let captured_ms = if a.capture_state == "complete" || a.capture_state == "partial" {
                    Some(now)
                } else {
                    old_captured_ms
                };
                tx.execute(
                    "UPDATE articles SET
                       publisher_name = ?2,
                       title = ?3,
                       author = ?4,
                       published_ts = ?5,
                       capture_state = ?6,
                       html_sha256 = ?7,
                       body_text = ?8,
                       assets_json = ?9,
                       captured_ms = ?10,
                       updated_ms = ?11
                     WHERE id = ?1",
                    params![
                        id,
                        new_pub,
                        new_title,
                        new_author,
                        new_pub_ts,
                        a.capture_state,
                        new_html,
                        new_body,
                        new_assets,
                        captured_ms,
                        now
                    ],
                )?;
                if new_assets != old_assets_json.as_deref() {
                    sync_article_assets_tx(tx, id, &merged_assets)?;
                }
            }
            (id, searchable_changed)
        } else {
            // Keep complete body/HTML protected; still backfill missing metadata if helpful.
            let new_pub = old_pub.as_deref().or(a.publisher_name.as_deref());
            let new_title = old_title.as_deref().or(a.title.as_deref());
            let new_author = old_author.as_deref().or(a.author.as_deref());
            let new_pub_ts = old_pub_ts.or(a.published_ts);
            let changed = new_pub != old_pub.as_deref()
                || new_title != old_title.as_deref()
                || new_author != old_author.as_deref()
                || new_pub_ts != old_pub_ts;
            if changed {
                tx.execute(
                    "UPDATE articles SET
                       publisher_name = ?2,
                       title = ?3,
                       author = ?4,
                       published_ts = ?5
                     WHERE id = ?1",
                    params![id, new_pub, new_title, new_author, new_pub_ts],
                )?;
            }
            (id, changed)
        }
    } else {
        let assets_str = if filtered_assets.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&filtered_assets)?)
        };
        let captured_ms = if a.capture_state == "complete" || a.capture_state == "partial" {
            Some(now)
        } else {
            None
        };
        tx.execute(
            "INSERT INTO articles (
               canonical_key, publisher_id, publisher_name, title, author, published_ts,
               canonical_url, capture_state, html_sha256, body_text, assets_json,
               captured_ms, updated_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                a.canonical_key,
                a.publisher_id,
                a.publisher_name,
                a.title,
                a.author,
                a.published_ts,
                a.canonical_url,
                a.capture_state,
                html_sha,
                a.body_text,
                assets_str,
                captured_ms,
                now
            ],
        )?;
        let new_id = tx.last_insert_rowid();
        if !filtered_assets.is_empty() {
            sync_article_assets_tx(tx, new_id, &filtered_assets)?;
        }
        (new_id, true)
    };

    let mut unresolved_ref = None;
    if let Some(ref_key) = &a.ref_msg_key {
        let msg_row: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, room_id FROM messages WHERE msg_key = ?1",
                [ref_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((mid, m_room_id)) = msg_row {
            tx.execute(
                "INSERT OR IGNORE INTO article_refs (article_id, message_id, item_index, room_id)
                 VALUES (?1, ?2, ?3, ?4)",
                params![article_id, mid, a.ref_item_index, m_room_id],
            )?;
        } else {
            unresolved_ref = Some((ref_key.clone(), a.ref_item_index));
        }
    }

    if article_changed {
        enqueue_dirty_tx(tx, "article", article_id, "upsert")?;
    }
    Ok((article_id, unresolved_ref))
}

fn upsert_statement_tx(tx: &Transaction<'_>, s: &StatementInput, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO statements (blob_sha256, source, period_start, period_end, filename, imported_ms, note)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(blob_sha256) DO UPDATE SET
           period_start = COALESCE(excluded.period_start, statements.period_start),
           period_end = COALESCE(excluded.period_end, statements.period_end),
           filename = COALESCE(excluded.filename, statements.filename),
           note = COALESCE(excluded.note, statements.note)
         WHERE
           statements.period_start IS NOT COALESCE(excluded.period_start, statements.period_start)
           OR statements.period_end IS NOT COALESCE(excluded.period_end, statements.period_end)
           OR statements.filename IS NOT COALESCE(excluded.filename, statements.filename)
           OR statements.note IS NOT COALESCE(excluded.note, statements.note)",
        params![
            s.blob_sha256,
            s.source,
            s.period_start,
            s.period_end,
            s.filename,
            now,
            s.note
        ],
    )?;
    Ok(())
}

fn ensure_extensions(conn: &mut Connection) -> Result<()> {
    let cur_ver: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if cur_ver >= EXTENSIONS_VERSION {
        return Ok(());
    }
    if cur_ver < 3 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_to_v3(&tx)?;
        tx.pragma_update(None, "user_version", 3)?;
        tx.commit()?;
    }
    if cur_ver < 4 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_to_v4(&tx)?;
        tx.pragma_update(None, "user_version", 4)?;
        tx.commit()?;
    }
    Ok(())
}

fn migrate_to_v3(conn: &Transaction<'_>) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS moments (
            id            INTEGER PRIMARY KEY,
            tid           TEXT NOT NULL UNIQUE,
            author        TEXT NOT NULL,
            posted_ts     INTEGER NOT NULL,
            text          TEXT NOT NULL DEFAULT '',
            location      TEXT,
            link_title    TEXT,
            link_url      TEXT,
            media_json    TEXT,
            likes_json    TEXT,
            comments_json TEXT,
            note          TEXT,
            tags_json     TEXT,
            raw_xml       TEXT NOT NULL,
            updated_ms    INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS idx_moments_time ON moments (posted_ts DESC, id DESC);
         CREATE TABLE IF NOT EXISTS transfers (
            transfer_id   TEXT PRIMARY KEY,
            kind          TEXT NOT NULL DEFAULT 'transfer',
            room_id       TEXT,
            payer         TEXT,
            receiver      TEXT,
            server_id     INTEGER,
            status_code   INTEGER,
            begin_ts      INTEGER,
            modified_ts   INTEGER,
            raw_json      TEXT,
            updated_ms    INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS idx_transfers_room_srv ON transfers (room_id, server_id) WHERE server_id IS NOT NULL;
         CREATE TABLE IF NOT EXISTS room_members (
            room_id      TEXT NOT NULL,
            member_id    TEXT NOT NULL,
            display_name TEXT,
            updated_ms   INTEGER NOT NULL,
            PRIMARY KEY (room_id, member_id)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_room_members_member ON room_members (member_id);
         CREATE TABLE IF NOT EXISTS friend_requests (
            id          INTEGER PRIMARY KEY,
            username    TEXT NOT NULL,
            req_type    INTEGER,
            ts          INTEGER NOT NULL,
            content     TEXT,
            is_sender   INTEGER NOT NULL DEFAULT 0,
            scene       INTEGER,
            remark      TEXT,
            labels_json TEXT,
            updated_ms  INTEGER NOT NULL,
            UNIQUE(username, ts)
         ) STRICT;
         CREATE TABLE IF NOT EXISTS moment_notifications (
            id          INTEGER PRIMARY KEY,
            local_id    INTEGER NOT NULL UNIQUE,
            feed_id     TEXT,
            notif_type  INTEGER,
            ts          INTEGER NOT NULL,
            from_user   TEXT,
            from_nick   TEXT,
            to_user     TEXT,
            to_nick     TEXT,
            content     TEXT,
            updated_ms  INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS solitaires (
            sid         TEXT PRIMARY KEY,
            room_id     TEXT,
            title       TEXT,
            header      TEXT,
            footer      TEXT,
            content     TEXT NOT NULL DEFAULT '',
            active_ts   INTEGER,
            updated_ms  INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS emoticon_packages (
            package_id   TEXT PRIMARY KEY,
            name         TEXT,
            author       TEXT,
            introduction TEXT,
            copyright    TEXT,
            icon_url     TEXT,
            panel_url    TEXT,
            install_ts   INTEGER,
            updated_ms   INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS emoticons (
            md5           TEXT PRIMARY KEY,
            package_id    TEXT,
            caption       TEXT,
            emoticon_type INTEGER,
            blob_sha256   TEXT REFERENCES blobs(sha256),
            cdn_url       TEXT,
            thumb_url     TEXT,
            encrypt_url   TEXT,
            aes_key       TEXT,
            updated_ms    INTEGER NOT NULL
         ) STRICT;
         CREATE INDEX IF NOT EXISTS idx_emoticons_pkg ON emoticons (package_id) WHERE package_id IS NOT NULL;
         CREATE TABLE IF NOT EXISTS saved_searches (
            id           INTEGER PRIMARY KEY,
            name         TEXT NOT NULL,
            q            TEXT NOT NULL DEFAULT '',
            filters_json TEXT NOT NULL DEFAULT '{}',
            last_seen_ts INTEGER NOT NULL,
            created_ms   INTEGER NOT NULL,
            updated_ms   INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS enrich_attempts (
            kind         TEXT NOT NULL,
            blob_sha256  TEXT NOT NULL,
            outcome      TEXT NOT NULL,
            model        TEXT,
            attempted_ms INTEGER NOT NULL,
            PRIMARY KEY (kind, blob_sha256)
         ) STRICT, WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS article_fetch_state (
            article_id    INTEGER PRIMARY KEY REFERENCES articles(id) ON DELETE CASCADE,
            attempts      INTEGER NOT NULL DEFAULT 0,
            next_retry_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    let mut stmt = conn.prepare("PRAGMA table_info(contacts)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(stmt);
    for (col, ddl) in [
        (
            "announcement",
            "ALTER TABLE contacts ADD COLUMN announcement TEXT",
        ),
        (
            "announcement_editor",
            "ALTER TABLE contacts ADD COLUMN announcement_editor TEXT",
        ),
        (
            "announcement_ts",
            "ALTER TABLE contacts ADD COLUMN announcement_ts INTEGER",
        ),
        ("owner", "ALTER TABLE contacts ADD COLUMN owner TEXT"),
        (
            "signature",
            "ALTER TABLE contacts ADD COLUMN signature TEXT",
        ),
        ("region", "ALTER TABLE contacts ADD COLUMN region TEXT"),
        (
            "labels_json",
            "ALTER TABLE contacts ADD COLUMN labels_json TEXT",
        ),
        (
            "extra_json",
            "ALTER TABLE contacts ADD COLUMN extra_json TEXT",
        ),
        (
            "pinned_ts",
            "ALTER TABLE contacts ADD COLUMN pinned_ts INTEGER",
        ),
        (
            "is_hidden",
            "ALTER TABLE contacts ADD COLUMN is_hidden INTEGER NOT NULL DEFAULT 0",
        ),
        ("draft", "ALTER TABLE contacts ADD COLUMN draft TEXT"),
    ] {
        if !cols.iter().any(|c| c == col) {
            conn.execute(ddl, [])?;
        }
    }
    let ea_cols: Vec<String> = {
        let mut st = conn.prepare("PRAGMA table_info(enrich_attempts)")?;
        let mut rows = st.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(r.get::<_, String>(1)?);
        }
        out
    };
    if !ea_cols.iter().any(|c| c == "model") {
        conn.execute("ALTER TABLE enrich_attempts ADD COLUMN model TEXT", [])?;
    }
    let ar_cols: Vec<String> = {
        let mut st = conn.prepare("PRAGMA table_info(article_refs)")?;
        let mut rows = st.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(r.get::<_, String>(1)?);
        }
        out
    };
    if !ar_cols.iter().any(|c| c == "room_id") {
        conn.execute("ALTER TABLE article_refs ADD COLUMN room_id TEXT", [])?;
    }
    let has_null_ar_room: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM article_refs WHERE room_id IS NULL LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    if has_null_ar_room {
        conn.execute(
            "UPDATE article_refs
             SET room_id = (SELECT m.room_id FROM messages m WHERE m.id = article_refs.message_id)
             WHERE room_id IS NULL",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_sender_ts ON messages (sender, sent_ts);
         CREATE INDEX IF NOT EXISTS idx_messages_room_link ON messages (room_id, sent_ts DESC, sort_seq DESC, id DESC, outgoing, sender)
             WHERE msg_type = 49 AND sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135);
         CREATE INDEX IF NOT EXISTS idx_messages_tags ON messages (tags_json) WHERE tags_json IS NOT NULL AND tags_json != '';
         CREATE INDEX IF NOT EXISTS idx_contacts_updated_ms ON contacts (updated_ms);
         DROP INDEX IF EXISTS idx_blobs_status;
         CREATE INDEX IF NOT EXISTS idx_blobs_non_present ON blobs (status) WHERE status != 'present';
         CREATE INDEX IF NOT EXISTS idx_blobs_present_ge10k ON blobs (sha256)
             WHERE status = 'present' AND bytes >= 10240;
         CREATE INDEX IF NOT EXISTS idx_blobs_present_ocr_done ON blobs (sha256, bytes)
             WHERE status = 'present' AND ocr_text IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_blobs_present_audio ON blobs (sha256, transcript_text IS NOT NULL)
             WHERE status = 'present' AND (mime LIKE 'audio/%' OR transcript_text IS NOT NULL);
         CREATE INDEX IF NOT EXISTS idx_att_image_blob ON message_attachments (blob_sha256)
             WHERE role = 'image' AND blob_sha256 IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_att_thumb ON message_attachments (thumb_sha256) WHERE thumb_sha256 IS NOT NULL;
         DROP INDEX IF EXISTS idx_att_role_msg;
         DROP INDEX IF EXISTS idx_att_msg_role;
         DROP INDEX IF EXISTS idx_messages_server;
         CREATE INDEX IF NOT EXISTS idx_article_refs_msg ON article_refs (message_id, item_index);
         CREATE INDEX IF NOT EXISTS idx_article_refs_room_msg ON article_refs (room_id, message_id);
         CREATE INDEX IF NOT EXISTS idx_articles_updated ON articles (updated_ms DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_transfers_ts ON transfers (begin_ts DESC);
         CREATE INDEX IF NOT EXISTS idx_transfers_kind_ts ON transfers (kind, begin_ts DESC);
         CREATE INDEX IF NOT EXISTS idx_emoticons_blob_upd ON emoticons (updated_ms DESC) WHERE blob_sha256 IS NOT NULL;
         DROP INDEX IF EXISTS idx_emoticons_updated;
         CREATE INDEX IF NOT EXISTS idx_emoticons_null_blob_upd ON emoticons (updated_ms DESC) WHERE blob_sha256 IS NULL;
         CREATE TABLE IF NOT EXISTS room_stats (
             room_id    TEXT PRIMARY KEY,
             msg_count  INTEGER NOT NULL DEFAULT 0,
             last_ts    INTEGER NOT NULL DEFAULT 0
         ) STRICT;
         CREATE INDEX IF NOT EXISTS idx_room_stats_last_ts ON room_stats (last_ts DESC, room_id);
         CREATE TRIGGER IF NOT EXISTS trg_messages_ai_room_stats AFTER INSERT ON messages BEGIN
             INSERT INTO room_stats (room_id, msg_count, last_ts)
             VALUES (NEW.room_id, 1, NEW.sent_ts)
             ON CONFLICT(room_id) DO UPDATE SET
                 msg_count = msg_count + 1,
                 last_ts = MAX(last_ts, excluded.last_ts);
         END;
         CREATE TRIGGER IF NOT EXISTS trg_messages_ad_room_stats AFTER DELETE ON messages BEGIN
             UPDATE room_stats
             SET msg_count = MAX(0, msg_count - 1),
                 last_ts = COALESCE(
                     (SELECT MAX(sent_ts) FROM messages WHERE room_id = OLD.room_id),
                     0
                 )
             WHERE room_id = OLD.room_id;
             DELETE FROM room_stats WHERE room_id = OLD.room_id AND msg_count <= 0;
         END;
         CREATE TABLE IF NOT EXISTS room_media (
             room_id    TEXT NOT NULL,
             role       TEXT NOT NULL,
             sent_ts    INTEGER NOT NULL,
             sort_seq   INTEGER NOT NULL,
             message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
             slot       TEXT NOT NULL,
             sender     TEXT NOT NULL,
             outgoing   INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (room_id, role, sent_ts DESC, sort_seq DESC, message_id DESC, slot DESC)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_room_media_msg ON room_media (message_id, slot);
         DROP INDEX IF EXISTS idx_room_media_sender;
         CREATE TRIGGER IF NOT EXISTS trg_att_ai_room_media AFTER INSERT ON message_attachments
         WHEN NEW.role IN ('image', 'video', 'file') BEGIN
             INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
             SELECT m.room_id, NEW.role, m.sent_ts, m.sort_seq, NEW.message_id, NEW.slot, m.sender,
                    CASE WHEN m.outgoing != 0 THEN 1 ELSE 0 END
             FROM messages m WHERE m.id = NEW.message_id;
         END;
         DROP TRIGGER IF EXISTS trg_att_au_room_media;
         CREATE TRIGGER trg_att_au_room_media AFTER UPDATE OF role ON message_attachments
         WHEN NEW.role IS NOT OLD.role BEGIN
             DELETE FROM room_media WHERE message_id = OLD.message_id AND slot = OLD.slot;
             INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
             SELECT m.room_id, NEW.role, m.sent_ts, m.sort_seq, NEW.message_id, NEW.slot, m.sender,
                    CASE WHEN m.outgoing != 0 THEN 1 ELSE 0 END
             FROM messages m WHERE m.id = NEW.message_id AND NEW.role IN ('image', 'video', 'file');
         END;
         CREATE TRIGGER IF NOT EXISTS trg_att_ad_room_media AFTER DELETE ON message_attachments BEGIN
             DELETE FROM room_media WHERE message_id = OLD.message_id AND slot = OLD.slot;
         END;
         DROP TRIGGER IF EXISTS trg_msg_au_room_media;
         CREATE TRIGGER trg_msg_au_room_media AFTER UPDATE OF room_id, sent_ts, sort_seq, sender, outgoing ON messages
         WHEN NEW.room_id IS NOT OLD.room_id
           OR NEW.sent_ts IS NOT OLD.sent_ts
           OR NEW.sort_seq IS NOT OLD.sort_seq
           OR NEW.sender IS NOT OLD.sender
           OR (NEW.outgoing != 0) != (OLD.outgoing != 0) BEGIN
             DELETE FROM room_media WHERE message_id = OLD.id;
             INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
             SELECT NEW.room_id, ma.role, NEW.sent_ts, NEW.sort_seq, NEW.id, ma.slot, NEW.sender,
                    CASE WHEN NEW.outgoing != 0 THEN 1 ELSE 0 END
             FROM message_attachments ma
             WHERE ma.message_id = NEW.id AND ma.role IN ('image', 'video', 'file');
         END;",
    )?;
    let rs_empty: bool = conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM room_stats LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    if rs_empty {
        let has_msgs: bool =
            conn.query_row("SELECT EXISTS(SELECT 1 FROM messages LIMIT 1)", [], |r| {
                r.get(0)
            })?;
        if has_msgs {
            conn.execute(
                "INSERT OR REPLACE INTO room_stats (room_id, msg_count, last_ts)
                 SELECT room_id, COUNT(*), COALESCE(MAX(sent_ts), 0)
                 FROM messages
                 GROUP BY room_id",
                [],
            )?;
        }
    }
    let rm_empty: bool = conn.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM room_media LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    if rm_empty {
        let has_att: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM message_attachments WHERE role IN ('image', 'video', 'file') LIMIT 1)",
            [],
            |r| r.get(0),
        )?;
        if has_att {
            conn.execute(
                "INSERT OR REPLACE INTO room_media (room_id, role, sent_ts, sort_seq, message_id, slot, sender, outgoing)
                 SELECT m.room_id, ma.role, m.sent_ts, m.sort_seq, ma.message_id, ma.slot, m.sender,
                        CASE WHEN m.outgoing != 0 THEN 1 ELSE 0 END
                 FROM message_attachments ma
                 JOIN messages m ON m.id = ma.message_id
                 WHERE ma.role IN ('image', 'video', 'file')",
                [],
            )?;
        }
    }
    Ok(())
}

fn migrate_to_v4(tx: &Transaction<'_>) -> Result<()> {
    let has_meta_col: bool = {
        let mut st = tx.prepare("PRAGMA table_info(messages)")?;
        let mut rows = st.query([])?;
        let mut found = false;
        while let Some(r) = rows.next()? {
            if r.get::<_, String>(1)? == "meta_json" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_meta_col {
        tx.execute("ALTER TABLE messages ADD COLUMN meta_json TEXT", [])?;
    }

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS message_raw (
             message_id INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
             raw_zstd   BLOB NOT NULL
         ) STRICT;
         CREATE TRIGGER IF NOT EXISTS trg_messages_au_room_stats AFTER UPDATE OF sent_ts ON messages
         WHEN NEW.sent_ts > OLD.sent_ts BEGIN
             UPDATE room_stats
             SET last_ts = MAX(last_ts, NEW.sent_ts)
             WHERE room_id = NEW.room_id;
         END;
         CREATE TABLE IF NOT EXISTS article_assets (
             article_id  INTEGER NOT NULL REFERENCES articles(id) ON DELETE CASCADE,
             url         TEXT NOT NULL,
             blob_sha256 TEXT NOT NULL REFERENCES blobs(sha256),
             PRIMARY KEY (article_id, url)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_article_assets_blob ON article_assets (blob_sha256);
         CREATE TABLE IF NOT EXISTS moment_media (
             moment_id   INTEGER NOT NULL REFERENCES moments(id) ON DELETE CASCADE,
             idx         INTEGER NOT NULL,
             blob_sha256 TEXT NOT NULL REFERENCES blobs(sha256),
             PRIMARY KEY (moment_id, idx)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_moment_media_blob ON moment_media (blob_sha256);
         CREATE INDEX IF NOT EXISTS idx_contacts_avatar ON contacts (avatar_sha256) WHERE avatar_sha256 IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_emoticons_blob ON emoticons (blob_sha256) WHERE blob_sha256 IS NOT NULL;
         CREATE INDEX IF NOT EXISTS idx_articles_html ON articles (html_sha256) WHERE html_sha256 IS NOT NULL;",
    )?;

    // One-time backfill of `article_assets` from existing `articles.assets_json` (only valid blobs).
    let art_rows: Vec<(i64, String)> = {
        let mut st = tx.prepare(
            "SELECT id, assets_json FROM articles
             WHERE assets_json IS NOT NULL AND assets_json != '' AND assets_json != '{}'",
        )?;
        let out = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    for (art_id, raw) in art_rows {
        if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&raw) {
            sync_article_assets_tx(tx, art_id, &map)?;
        }
    }

    // One-time backfill of `moment_media` from existing `moments.media_json` (only valid blobs).
    let mom_rows: Vec<(i64, String)> = {
        let mut st = tx.prepare(
            "SELECT id, media_json FROM moments
             WHERE media_json IS NOT NULL AND media_json != '' AND media_json != '[]'",
        )?;
        let out = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        out
    };
    for (mom_id, raw) in mom_rows {
        sync_moment_media_tx(tx, mom_id, Some(&raw))?;
    }

    Ok(())
}

/// Monotonically merge `moments.media_json` arrays so rescanning `sns.db` after WeChat evicts
/// local `cache/*/Sns/` never wipes out previously archived `blob_sha256` references.
fn merge_moment_media_json(old_json: Option<&str>, new_json: Option<&str>) -> Option<String> {
    let Some(new_str) = new_json else {
        return old_json.map(str::to_string);
    };
    let Some(old_str) = old_json else {
        return Some(new_str.to_string());
    };
    if old_str == new_str {
        return Some(old_str.to_string());
    }
    let (Ok(old_arr), Ok(mut new_arr)) = (
        serde_json::from_str::<Vec<serde_json::Value>>(old_str),
        serde_json::from_str::<Vec<serde_json::Value>>(new_str),
    ) else {
        return Some(new_str.to_string());
    };
    if old_arr.is_empty() {
        return Some(new_str.to_string());
    }

    let mut by_md5: HashMap<String, &serde_json::Value> = HashMap::new();
    let mut by_url: HashMap<String, &serde_json::Value> = HashMap::new();
    for item in &old_arr {
        if let Some(md5) = item
            .get("md5")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            by_md5.entry(md5.to_string()).or_insert(item);
        }
        if let Some(url) = item
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            by_url.entry(url.to_string()).or_insert(item);
        }
    }

    let new_len = new_arr.len();
    for (idx, item) in new_arr.iter_mut().enumerate() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let matched_old = obj
            .get("md5")
            .and_then(|v| v.as_str())
            .and_then(|m| by_md5.get(m).copied())
            .or_else(|| {
                obj.get("url")
                    .and_then(|v| v.as_str())
                    .and_then(|u| by_url.get(u).copied())
            })
            .or_else(|| {
                if old_arr.len() == new_len {
                    old_arr.get(idx)
                } else {
                    None
                }
            });
        let Some(old_obj) = matched_old.and_then(|v| v.as_object()) else {
            continue;
        };
        for field in ["blob_sha256", "md5", "url", "thumb_url"] {
            let missing_in_new = obj
                .get(field)
                .and_then(|v| v.as_str())
                .map(|s| s.is_empty())
                .unwrap_or(true);
            if missing_in_new {
                if let Some(old_val) = old_obj.get(field).filter(|v| {
                    v.as_str().map(|s| !s.is_empty()).unwrap_or(false)
                }) {
                    obj.insert(field.to_string(), old_val.clone());
                }
            }
        }
    }

    serde_json::to_string(&new_arr)
        .ok()
        .or_else(|| Some(new_str.to_string()))
}

fn upsert_moment_tx(tx: &Transaction<'_>, m: &MomentInput, now: i64) -> Result<i64> {
    type ExistingMoment = (
        i64,
        String,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );
    let existing: Option<ExistingMoment> = {
        let mut stmt = tx.prepare_cached(
            "SELECT id, author, posted_ts, text, location, link_title, link_url,
                    media_json, likes_json, comments_json, raw_xml
             FROM moments WHERE tid = ?1",
        )?;
        stmt.query_row([&m.tid], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        })
        .optional()?
    };
    let (id, changed) = if let Some((
        id,
        old_author,
        old_ts,
        old_text,
        old_loc,
        old_link_title,
        old_link_url,
        old_media,
        old_likes,
        old_comments,
        old_raw_xml,
    )) = existing
    {
        let new_author = if !m.author.is_empty() {
            m.author.as_str()
        } else {
            old_author.as_str()
        };
        let new_ts = if m.posted_ts > 0 { m.posted_ts } else { old_ts };
        let new_text = if !m.text.is_empty() {
            m.text.as_str()
        } else {
            old_text.as_str()
        };
        let new_loc = m.location.as_deref().or(old_loc.as_deref());
        let new_link_title = m.link_title.as_deref().or(old_link_title.as_deref());
        let new_link_url = m.link_url.as_deref().or(old_link_url.as_deref());
        let new_media = merge_moment_media_json(old_media.as_deref(), m.media_json.as_deref());
        let new_likes = m.likes_json.as_deref().or(old_likes.as_deref());
        let new_comments = m.comments_json.as_deref().or(old_comments.as_deref());
        let new_raw_xml = if !m.raw_xml.is_empty() {
            m.raw_xml.as_str()
        } else {
            old_raw_xml.as_str()
        };

        let row_changed = new_author != old_author
            || new_ts != old_ts
            || new_text != old_text
            || new_loc != old_loc.as_deref()
            || new_link_title != old_link_title.as_deref()
            || new_link_url != old_link_url.as_deref()
            || new_media != old_media
            || new_likes != old_likes.as_deref()
            || new_comments != old_comments.as_deref()
            || new_raw_xml != old_raw_xml;

        if row_changed {
            let mut stmt = tx.prepare_cached(
                "UPDATE moments SET
                   author = ?2,
                   posted_ts = ?3,
                   text = ?4,
                   location = ?5,
                   link_title = ?6,
                   link_url = ?7,
                   media_json = ?8,
                   likes_json = ?9,
                   comments_json = ?10,
                   raw_xml = ?11,
                   updated_ms = ?12
                 WHERE id = ?1",
            )?;
            stmt.execute(params![
                id,
                new_author,
                new_ts,
                new_text,
                new_loc,
                new_link_title,
                new_link_url,
                new_media,
                new_likes,
                new_comments,
                new_raw_xml,
                now
            ])?;
            if new_media != old_media {
                sync_moment_media_tx(tx, id, new_media.as_deref())?;
            }
        }
        (id, row_changed)
    } else {
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO moments (
                   tid, author, posted_ts, text, location, link_title, link_url,
                   media_json, likes_json, comments_json, raw_xml, updated_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            stmt.execute(params![
                m.tid,
                m.author,
                m.posted_ts,
                m.text,
                m.location,
                m.link_title,
                m.link_url,
                m.media_json,
                m.likes_json,
                m.comments_json,
                m.raw_xml,
                now
            ])?;
        }
        let new_id = tx.last_insert_rowid();
        if m.media_json.is_some() {
            sync_moment_media_tx(tx, new_id, m.media_json.as_deref())?;
        }
        (new_id, true)
    };
    if changed {
        enqueue_dirty_tx(tx, "moment", id, "upsert")?;
    }
    Ok(id)
}

fn upsert_transfer_tx(tx: &Transaction<'_>, t: &TransferInput, now: i64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO transfers (
           transfer_id, kind, room_id, payer, receiver, server_id,
           status_code, begin_ts, modified_ts, raw_json, updated_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(transfer_id) DO UPDATE SET
           room_id = COALESCE(excluded.room_id, transfers.room_id),
           payer = COALESCE(excluded.payer, transfers.payer),
           receiver = COALESCE(excluded.receiver, transfers.receiver),
           server_id = COALESCE(excluded.server_id, transfers.server_id),
           status_code = COALESCE(excluded.status_code, transfers.status_code),
           begin_ts = COALESCE(excluded.begin_ts, transfers.begin_ts),
           modified_ts = CASE
             WHEN transfers.modified_ts IS NULL THEN excluded.modified_ts
             WHEN excluded.modified_ts IS NULL THEN transfers.modified_ts
             ELSE MAX(transfers.modified_ts, excluded.modified_ts)
           END,
           raw_json = COALESCE(excluded.raw_json, transfers.raw_json),
           updated_ms = excluded.updated_ms
         WHERE
           transfers.room_id IS NOT COALESCE(excluded.room_id, transfers.room_id)
           OR transfers.payer IS NOT COALESCE(excluded.payer, transfers.payer)
           OR transfers.receiver IS NOT COALESCE(excluded.receiver, transfers.receiver)
           OR transfers.server_id IS NOT COALESCE(excluded.server_id, transfers.server_id)
           OR transfers.status_code IS NOT COALESCE(excluded.status_code, transfers.status_code)
           OR transfers.begin_ts IS NOT COALESCE(excluded.begin_ts, transfers.begin_ts)
           OR transfers.modified_ts IS NOT (CASE
             WHEN transfers.modified_ts IS NULL THEN excluded.modified_ts
             WHEN excluded.modified_ts IS NULL THEN transfers.modified_ts
             ELSE MAX(transfers.modified_ts, excluded.modified_ts)
           END)
           OR transfers.raw_json IS NOT COALESCE(excluded.raw_json, transfers.raw_json)",
    )?;
    stmt.execute(params![
        t.transfer_id,
        t.kind,
        t.room_id,
        t.payer,
        t.receiver,
        t.server_id,
        t.status_code,
        t.begin_ts,
        t.modified_ts,
        t.raw_json,
        now
    ])?;
    Ok(())
}

fn upsert_room_members_tx(tx: &Transaction<'_>, rm: &RoomMembersInput, now: i64) -> Result<()> {
    if rm.members.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO room_members (room_id, member_id, display_name, updated_ms)
         VALUES (?1, ?2, NULLIF(?3, ''), ?4)
         ON CONFLICT(room_id, member_id) DO UPDATE SET
           display_name = COALESCE(excluded.display_name, room_members.display_name),
           updated_ms = excluded.updated_ms
         WHERE room_members.display_name IS NOT COALESCE(excluded.display_name, room_members.display_name)",
    )?;
    for (member_id, disp) in &rm.members {
        if member_id.is_empty() {
            continue;
        }
        stmt.execute(params![
            rm.room_id,
            member_id,
            disp.as_deref().unwrap_or(""),
            now
        ])?;
    }
    Ok(())
}

/// Upsert session metadata (`is_hidden`, `draft`) from WeChat `session.db`.
/// `contacts.pinned_ts` is intentionally untouched here because conversation pinning is
/// managed exclusively from the Web UI via `set_room_pinned`.
fn upsert_session_meta_tx(tx: &Transaction<'_>, sm: &SessionMetaInput, now: i64) -> Result<()> {
    let kind = if sm.room_id.ends_with("@chatroom") {
        "group"
    } else if sm.room_id.starts_with("gh_") {
        "biz"
    } else {
        "person"
    };
    tx.execute(
        "INSERT INTO contacts (handle, kind, is_hidden, draft, updated_ms)
         VALUES (?1, ?2, ?3, NULLIF(?4, ''), ?5)
         ON CONFLICT(handle) DO UPDATE SET
           is_hidden = ?3,
           draft = NULLIF(?4, ''),
           updated_ms = excluded.updated_ms
         WHERE
           contacts.is_hidden IS NOT ?3
           OR contacts.draft IS NOT NULLIF(?4, '')",
        params![
            sm.room_id,
            kind,
            sm.is_hidden as i64,
            sm.draft.as_deref().unwrap_or(""),
            now
        ],
    )?;
    Ok(())
}

fn upsert_friend_request_tx(tx: &Transaction<'_>, fr: &FriendRequestInput, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO friend_requests (username, req_type, ts, content, is_sender, scene, remark, labels_json, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(username, ts) DO UPDATE SET
           content = COALESCE(excluded.content, friend_requests.content),
           remark = COALESCE(excluded.remark, friend_requests.remark),
           labels_json = COALESCE(excluded.labels_json, friend_requests.labels_json),
           updated_ms = excluded.updated_ms
         WHERE
           friend_requests.content IS NOT COALESCE(excluded.content, friend_requests.content)
           OR friend_requests.remark IS NOT COALESCE(excluded.remark, friend_requests.remark)
           OR friend_requests.labels_json IS NOT COALESCE(excluded.labels_json, friend_requests.labels_json)",
        params![
            fr.username,
            fr.req_type,
            fr.ts,
            fr.content,
            fr.is_sender as i64,
            fr.scene,
            fr.remark,
            fr.labels_json,
            now
        ],
    )?;
    Ok(())
}

fn upsert_moment_notification_tx(
    tx: &Transaction<'_>,
    mn: &MomentNotificationInput,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO moment_notifications (local_id, feed_id, notif_type, ts, from_user, from_nick, to_user, to_nick, content, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(local_id) DO UPDATE SET
           content = COALESCE(excluded.content, moment_notifications.content),
           updated_ms = excluded.updated_ms
         WHERE moment_notifications.content IS NOT COALESCE(excluded.content, moment_notifications.content)",
        params![
            mn.local_id,
            mn.feed_id,
            mn.notif_type,
            mn.ts,
            mn.from_user,
            mn.from_nick,
            mn.to_user,
            mn.to_nick,
            mn.content,
            now
        ],
    )?;
    Ok(())
}

fn upsert_solitaire_tx(tx: &Transaction<'_>, s: &SolitaireInput, now: i64) -> Result<()> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO solitaires (sid, room_id, title, header, footer, content, active_ts, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(sid) DO UPDATE SET
           room_id = COALESCE(excluded.room_id, solitaires.room_id),
           title = COALESCE(excluded.title, solitaires.title),
           header = COALESCE(excluded.header, solitaires.header),
           footer = COALESCE(excluded.footer, solitaires.footer),
           content = CASE WHEN length(excluded.content) >= length(solitaires.content) THEN excluded.content ELSE solitaires.content END,
           active_ts = CASE
             WHEN solitaires.active_ts IS NULL THEN excluded.active_ts
             WHEN excluded.active_ts IS NULL THEN solitaires.active_ts
             ELSE MAX(solitaires.active_ts, excluded.active_ts)
           END,
           updated_ms = excluded.updated_ms
         WHERE
           solitaires.room_id IS NOT COALESCE(excluded.room_id, solitaires.room_id)
           OR solitaires.title IS NOT COALESCE(excluded.title, solitaires.title)
           OR solitaires.header IS NOT COALESCE(excluded.header, solitaires.header)
           OR solitaires.footer IS NOT COALESCE(excluded.footer, solitaires.footer)
           OR solitaires.content IS NOT (CASE WHEN length(excluded.content) >= length(solitaires.content) THEN excluded.content ELSE solitaires.content END)
           OR solitaires.active_ts IS NOT (CASE
             WHEN solitaires.active_ts IS NULL THEN excluded.active_ts
             WHEN excluded.active_ts IS NULL THEN solitaires.active_ts
             ELSE MAX(solitaires.active_ts, excluded.active_ts)
           END)",
    )?;
    stmt.execute(params![
        s.sid,
        s.room_id,
        s.title,
        s.header,
        s.footer,
        s.content,
        s.active_ts,
        now
    ])?;
    Ok(())
}

fn upsert_emoticon_package_tx(
    tx: &Transaction<'_>,
    ep: &EmoticonPackageInput,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT INTO emoticon_packages (package_id, name, author, introduction, copyright, icon_url, panel_url, install_ts, updated_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(package_id) DO UPDATE SET
           name = COALESCE(excluded.name, emoticon_packages.name),
           author = COALESCE(excluded.author, emoticon_packages.author),
           introduction = COALESCE(excluded.introduction, emoticon_packages.introduction),
           copyright = COALESCE(excluded.copyright, emoticon_packages.copyright),
           icon_url = COALESCE(excluded.icon_url, emoticon_packages.icon_url),
           panel_url = COALESCE(excluded.panel_url, emoticon_packages.panel_url),
           install_ts = COALESCE(excluded.install_ts, emoticon_packages.install_ts),
           updated_ms = excluded.updated_ms
         WHERE
           emoticon_packages.name IS NOT COALESCE(excluded.name, emoticon_packages.name)
           OR emoticon_packages.author IS NOT COALESCE(excluded.author, emoticon_packages.author)
           OR emoticon_packages.introduction IS NOT COALESCE(excluded.introduction, emoticon_packages.introduction)
           OR emoticon_packages.copyright IS NOT COALESCE(excluded.copyright, emoticon_packages.copyright)
           OR emoticon_packages.icon_url IS NOT COALESCE(excluded.icon_url, emoticon_packages.icon_url)
           OR emoticon_packages.panel_url IS NOT COALESCE(excluded.panel_url, emoticon_packages.panel_url)
           OR emoticon_packages.install_ts IS NOT COALESCE(excluded.install_ts, emoticon_packages.install_ts)",
        params![
            ep.package_id,
            ep.name,
            ep.author,
            ep.introduction,
            ep.copyright,
            ep.icon_url,
            ep.panel_url,
            ep.install_ts,
            now
        ],
    )?;
    Ok(())
}

fn upsert_emoticon_tx(
    tx: &Transaction<'_>,
    em: &EmoticonInput,
    blocked_blobs: &BTreeSet<String>,
    now: i64,
) -> Result<()> {
    let sha = em
        .blob_sha256
        .as_deref()
        .filter(|s| !blocked_blobs.contains(*s));
    tx.execute(
        "INSERT INTO emoticons (md5, package_id, caption, emoticon_type, blob_sha256, cdn_url, thumb_url, encrypt_url, aes_key, updated_ms)
         VALUES (?1, NULLIF(?2, ''), NULLIF(?3, ''), ?4, ?5, NULLIF(?6, ''), NULLIF(?7, ''), NULLIF(?8, ''), NULLIF(?9, ''), ?10)
         ON CONFLICT(md5) DO UPDATE SET
           package_id = COALESCE(excluded.package_id, emoticons.package_id),
           caption = COALESCE(excluded.caption, emoticons.caption),
           emoticon_type = COALESCE(excluded.emoticon_type, emoticons.emoticon_type),
           blob_sha256 = COALESCE(emoticons.blob_sha256, excluded.blob_sha256),
           cdn_url = COALESCE(excluded.cdn_url, emoticons.cdn_url),
           thumb_url = COALESCE(excluded.thumb_url, emoticons.thumb_url),
           encrypt_url = COALESCE(excluded.encrypt_url, emoticons.encrypt_url),
           aes_key = COALESCE(excluded.aes_key, emoticons.aes_key),
           updated_ms = excluded.updated_ms
         WHERE
           emoticons.package_id IS NOT COALESCE(excluded.package_id, emoticons.package_id)
           OR emoticons.caption IS NOT COALESCE(excluded.caption, emoticons.caption)
           OR emoticons.emoticon_type IS NOT COALESCE(excluded.emoticon_type, emoticons.emoticon_type)
           OR emoticons.blob_sha256 IS NOT COALESCE(emoticons.blob_sha256, excluded.blob_sha256)
           OR emoticons.cdn_url IS NOT COALESCE(excluded.cdn_url, emoticons.cdn_url)
           OR emoticons.thumb_url IS NOT COALESCE(excluded.thumb_url, emoticons.thumb_url)
           OR emoticons.encrypt_url IS NOT COALESCE(excluded.encrypt_url, emoticons.encrypt_url)
           OR emoticons.aes_key IS NOT COALESCE(excluded.aes_key, emoticons.aes_key)",
        params![
            em.md5.to_ascii_lowercase(),
            em.package_id.as_deref().unwrap_or(""),
            em.caption.as_deref().unwrap_or(""),
            em.emoticon_type,
            sha,
            em.cdn_url.as_deref().unwrap_or(""),
            em.thumb_url.as_deref().unwrap_or(""),
            em.encrypt_url.as_deref().unwrap_or(""),
            em.aes_key.as_deref().unwrap_or(""),
            now
        ],
    )?;
    Ok(())
}

fn sync_article_assets_tx(
    tx: &Transaction<'_>,
    article_id: i64,
    assets: &BTreeMap<String, String>,
) -> Result<()> {
    tx.execute(
        "DELETE FROM article_assets WHERE article_id = ?1",
        [article_id],
    )?;
    if assets.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare_cached(
        "INSERT OR REPLACE INTO article_assets (article_id, url, blob_sha256)
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM blobs WHERE sha256 = ?3)",
    )?;
    for (url, sha) in assets {
        stmt.execute(params![article_id, url, sha])?;
    }
    Ok(())
}

fn sync_moment_media_tx(
    tx: &Transaction<'_>,
    moment_id: i64,
    media_json: Option<&str>,
) -> Result<()> {
    tx.execute(
        "DELETE FROM moment_media WHERE moment_id = ?1",
        [moment_id],
    )?;
    let Some(raw) = media_json else {
        return Ok(());
    };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Ok(());
    };
    let mut stmt = tx.prepare_cached(
        "INSERT OR REPLACE INTO moment_media (moment_id, idx, blob_sha256)
         SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM blobs WHERE sha256 = ?3)",
    )?;
    for (idx, item) in items.iter().enumerate() {
        if let Some(sha) = item.get("blob_sha256").and_then(|v| v.as_str()) {
            if sha.len() == 64 {
                stmt.execute(params![moment_id, idx as i64, sha])?;
            }
        }
    }
    Ok(())
}

/// Count references to `sha256` across ALL 8 indexed reference sites in `archive.db`.
fn blob_ref_count_tx(tx: &Transaction<'_>, sha256: &str) -> Result<i64> {
    let count: i64 = tx.query_row(
        "SELECT
           (SELECT COUNT(*) FROM message_attachments WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM message_attachments WHERE thumb_sha256 = ?1) +
           (SELECT COUNT(*) FROM contacts WHERE avatar_sha256 = ?1) +
           (SELECT COUNT(*) FROM emoticons WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM articles WHERE html_sha256 = ?1) +
           (SELECT COUNT(*) FROM article_assets WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM moment_media WHERE blob_sha256 = ?1) +
           (SELECT COUNT(*) FROM statements WHERE blob_sha256 = ?1)",
        [sha256],
        |r| r.get(0),
    )?;
    Ok(count)
}

#[cfg(test)]
mod sysmsg_tests {
    use super::*;

    #[test]
    fn reparse_only_system_repairs_sysmsgtemplate_revokemsgcontent_and_wxid_placeholders() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // Seed contact for $wxid_...$ resolution
        db.ingest_batch(&[IngestRecord::Contact(ContactInput {
            handle: "wxid_alice01".into(),
            kind: "person".into(),
            nickname: Some("Alice".into()),
            ..Default::default()
        })])?;

        // Seed broken legacy 10002 sysmsgtemplate + revokemsgcontent + 10000 hongbao wxid notice + normal text msg
        let raw_tmpl = serde_json::json!({
            "content": r#"<sysmsg type="sysmsgtemplate"><sysmsgtemplate><content_template type="tmpl_type_profile"><plain><![CDATA[]]></plain><template><![CDATA["$username$"修改群名为“$remark$”]]></template><link_list><link name="username" type="link_profile"><memberlist><member><username><![CDATA[wxid_alice01]]></username><nickname><![CDATA[Alice]]></nickname></member></memberlist></link><link name="remark" type="link_plain"><plain><![CDATA[已结算]]></plain></link></link_list></content_template></sysmsgtemplate></sysmsg>"#
        })
        .to_string();
        let raw_revoke = serde_json::json!({
            "content": r#"<sysmsg type="revokemsgcontent"><revokemsgcontent><link><isRead>1</isRead><scene>revokemsgcontent</scene><stringContent>&quot;Alice&quot; 撤回了一条消息</stringContent></link><text>&quot;Alice&quot; 撤回了一条消息</text></revokemsgcontent></sysmsg>"#
        })
        .to_string();
        let raw_hongbao = serde_json::json!({
            "content": r#"<img src="SystemMessages_HongbaoIcon.png"/> 你领取了$wxid_alice01$的<_wc_custom_link_ href="weixin://hb">红包</_wc_custom_link_>"#
        })
        .to_string();

        // Insert directly with old broken texts to simulate pre-fix archive rows
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m1', '100@chatroom', '100@chatroom', 10002, 0, 1000, 1, 0, 0, '\"$username$\"修改群名为“$remark$” wxid_alice01 Alice 已结算', ?1, 1000)",
            [&raw_tmpl],
        )?;
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m2', '100@chatroom', '100@chatroom', 10002, 0, 1001, 2, 0, 0, '1revokemsgcontent\"Alice\" 撤回了一条消息\"Alice\" 撤回了一条消息', ?1, 1001)",
            [&raw_revoke],
        )?;
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m3', '100@chatroom', '100@chatroom', 10000, 0, 1002, 3, 0, 0, '你领取了$wxid_alice01$的红包', ?1, 1002)",
            [&raw_hongbao],
        )?;

        let updated = db.reparse_existing_messages_scoped(ReparseScope::OnlySystem)?;
        assert_eq!(updated, 3);

        let t1: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm1'", [], |r| r.get(0))?;
        let t2: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm2'", [], |r| r.get(0))?;
        let t3: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm3'", [], |r| r.get(0))?;
        assert_eq!(t1, "\"Alice\"修改群名为“已结算”");
        assert_eq!(t2, "\"Alice\" 撤回了一条消息");
        assert_eq!(t3, "你领取了Alice的红包");
        Ok(())
    }

    #[test]
    fn cross_shard_source_key_collision_never_overwrites_or_poisons_ingest() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // 1. Insert shard-0 message with colliding legacy source_key.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:100001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "alice".into(),
            server_id: Some(100001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "shard 0 original message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":1}".into(),
            attachments: vec![],
        })])?;

        // 2. Insert a DIFFERENT server message that collides on the same source_key:
        //    must NOT overwrite 100001 and must NOT fail UNIQUE(source_key).
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:200001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "bob".into(),
            server_id: Some(200001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "shard 1 distinct message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":2}".into(),
            attachments: vec![],
        })])?;

        // 3. Re-ingesting 200001 (which already exists by msg_key) with the colliding source_key
        //    must ALSO succeed without triggering UNIQUE poison-pill.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:roomA:200001".into(),
            source_key: Some("b1:roomA:1".into()),
            room_id: "roomA".into(),
            sender: "bob".into(),
            server_id: Some(200001),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_002,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: "shard 1 distinct message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"v\":2}".into(),
            attachments: vec![],
        })])?;

        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(count, 2, "both distinct server messages must survive");
        let t1: String = db.conn().query_row(
            "SELECT text FROM messages WHERE msg_key = 'srv:roomA:100001'",
            [],
            |r| r.get(0),
        )?;
        let t2: String = db.conn().query_row(
            "SELECT text FROM messages WHERE msg_key = 'srv:roomA:200001'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(t1, "shard 0 original message");
        assert_eq!(t2, "shard 1 distinct message");
        Ok(())
    }

    #[test]
    fn moment_rescan_preserves_archived_media_blob_sha256() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let sha1 = objects::sha256_bytes(b"moment-img-1");
        let sha2 = objects::sha256_bytes(b"moment-vid-2");
        let initial_media = serde_json::json!([
            {
                "kind": "image",
                "md5": "abc123",
                "url": "https://example.invalid/1.jpg",
                "blob_sha256": sha1
            },
            {
                "kind": "video",
                "md5": "def456",
                "url": "https://example.invalid/2.mp4",
                "blob_sha256": sha2
            }
        ])
        .to_string();

        db.ingest_batch(&[IngestRecord::Moment(MomentInput {
            tid: "sns_1".into(),
            author: "alice".into(),
            posted_ts: 1_700_000_100,
            text: "hello moments".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: Some(initial_media),
            likes_json: None,
            comments_json: None,
            raw_xml: "<xml/>".into(),
        })])?;

        // Later rescan after WeChat evicted local cache/*/Sns/: blob_sha256 is absent/null.
        let evicted_media = serde_json::json!([
            {
                "kind": "image",
                "md5": "abc123",
                "url": "https://example.invalid/1.jpg"
            },
            {
                "kind": "video",
                "md5": "def456",
                "url": "https://example.invalid/2.mp4"
            }
        ])
        .to_string();

        db.ingest_batch(&[IngestRecord::Moment(MomentInput {
            tid: "sns_1".into(),
            author: "alice".into(),
            posted_ts: 1_700_000_100,
            text: "hello moments".into(),
            location: None,
            link_title: None,
            link_url: None,
            media_json: Some(evicted_media),
            likes_json: Some("[{\"username\":\"bob\",\"nickname\":\"Bob\"}]".into()),
            comments_json: None,
            raw_xml: "<xml/>".into(),
        })])?;

        let saved_media: String = db.conn().query_row(
            "SELECT media_json FROM moments WHERE tid = 'sns_1'",
            [],
            |r| r.get(0),
        )?;
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&saved_media)?;
        assert_eq!(parsed[0]["blob_sha256"], sha1);
        assert_eq!(parsed[1]["blob_sha256"], sha2);
        Ok(())
    }

    #[test]
    fn identical_reingest_is_zero_write_and_enqueues_no_dirty_index_rows() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let batch = vec![
            IngestRecord::Contact(ContactInput {
                handle: "wxid_bob".into(),
                kind: "person".into(),
                nickname: Some("Bob".into()),
                ..Default::default()
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:wxid_bob:42".into(),
                source_key: Some("b1:message_0.db:wxid_bob:1".into()),
                room_id: "wxid_bob".into(),
                sender: "wxid_bob".into(),
                server_id: Some(42),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_050,
                sort_seq: 100,
                outgoing: false,
                recalled: false,
                text: "unchanged hello".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{\"k\":1}".into(),
                attachments: vec![],
            }),
            IngestRecord::Moment(MomentInput {
                tid: "sns_same".into(),
                author: "wxid_bob".into(),
                posted_ts: 1_700_000_060,
                text: "same moment".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: None,
                likes_json: None,
                comments_json: None,
                raw_xml: "<m/>".into(),
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:1:2:1".into(),
                publisher_id: "gh_pub".into(),
                publisher_name: Some("Pub".into()),
                title: Some("Title".into()),
                author: None,
                published_ts: Some(1_700_000_070),
                canonical_url: "https://mp.weixin.qq.com/s/test".into(),
                capture_state: "pending".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
        ];

        db.ingest_batch(&batch)?;
        // Drain index_dirty to simulate completed search sync.
        db.conn().execute("DELETE FROM index_dirty", [])?;

        let changes_before = db.conn().total_changes();
        let state_before = db.load_local_state()?;

        // Re-ingest the exact same batch: must execute 0 SQLite row mutations and 0 dirty enqueues.
        db.ingest_batch(&batch)?;
        assert_eq!(
            db.conn().total_changes(),
            changes_before,
            "identical re-ingest must perform zero SQLite row writes"
        );
        let dirty_count: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(dirty_count, 0, "identical re-ingest must not enqueue index_dirty");
        assert_eq!(
            db.load_local_state()?.last_ingest_ms,
            state_before.last_ingest_ms,
            "no-op ingest must not rewrite local_state.json"
        );
        Ok(())
    }

    #[test]
    fn article_before_message_in_same_batch_resolves_article_refs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:biz:99:1".into(),
                publisher_id: "gh_pub".into(),
                publisher_name: Some("Pub".into()),
                title: Some("Article First".into()),
                author: None,
                published_ts: Some(1_700_000_070),
                canonical_url: "https://mp.weixin.qq.com/s/first".into(),
                capture_state: "pending".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("srv:gh_pub:777".into()),
                ref_item_index: 0,
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "srv:gh_pub:777".into(),
                source_key: Some("b1:biz_message_0.db:gh_pub:1".into()),
                room_id: "gh_pub".into(),
                sender: "gh_pub".into(),
                server_id: Some(777),
                msg_type: 49,
                sub_type: 0,
                sent_ts: 1_700_000_070,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "Article First".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        let refs: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM article_refs", [], |r| r.get(0))?;
        assert_eq!(
            refs, 1,
            "deferred article_refs must link article to message in same batch"
        );
        Ok(())
    }

    #[test]
    fn synthesizes_unnamed_group_and_system_box_titles_and_repairs_malformed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_a".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "wxid_b".into(),
                kind: "person".into(),
                nickname: Some("Bob".into()),
                ..Default::default()
            }),
            IngestRecord::RoomMembers(RoomMembersInput {
                room_id: "555@chatroom".into(),
                members: vec![
                    ("wxid_a".into(), Some("Alice".into())),
                    ("wxid_b".into(), Some("Bob".into())),
                ],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_grp".into(),
                source_key: None,
                room_id: "555@chatroom".into(),
                sender: "wxid_a".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "hi".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_box".into(),
                source_key: None,
                room_id: "brandservicebox@hardcode".into(),
                sender: "brandservicebox@hardcode".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1001,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "notice".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        let (_, rooms) = db.list_rooms_page(None, false, 0, 20)?;
        let grp = rooms.iter().find(|r| r.room_id == "555@chatroom").unwrap();
        assert_eq!(grp.title, "Alice、Bob");
        assert_eq!(grp.kind, "group");
        let box_room = rooms
            .iter()
            .find(|r| r.room_id == "brandservicebox@hardcode")
            .unwrap();
        assert_eq!(box_room.title, "服务号");
        assert_eq!(box_room.kind, "service");

        // Malformed HTML link message repaired by ReparseScope::OnlyMalformed
        let raw_link = serde_json::json!({
            "content": r#"<msg><appmsg><title>通知</title><des><![CDATA[<a href="https://example.com">查看详情</a>]]></des><type>5</type></appmsg></msg>"#
        })
        .to_string();
        db.conn().execute(
            "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, outgoing, recalled, text, raw_json, updated_ms)
             VALUES ('m_mal', '555@chatroom', 'wxid_a', 49, 5, 1002, 3, 0, 0, '[链接] 通知 — <a href=\"https://example.com\">查看详情</a>', ?1, 1002)",
            [&raw_link],
        )?;
        let reparsed = db.reparse_existing_messages_scoped(ReparseScope::OnlyMalformed)?;
        assert_eq!(reparsed, 1);
        let cleaned: String = db
            .conn()
            .query_row("SELECT text FROM messages WHERE msg_key = 'm_mal'", [], |r| r.get(0))?;
        assert_eq!(cleaned, "[链接] 通知 — 查看详情");
        Ok(())
    }

    #[test]
    fn media_upgrade_shell_before_main_message_backfills_sent_ts_and_room_stats() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        // 1. Out-of-order MediaUpgrade arrives first with sent_ts = 0, sort_seq = 0.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_m2:555".into(),
            source_key: Some("b1:message_0.db:room_m2:10".into()),
            room_id: "room_m2".into(),
            sender: String::new(),
            server_id: Some(555),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 0,
            sort_seq: 0,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;

        // 2. Real message arrives afterwards -> must backfill sent_ts, sort_seq, and room_stats.last_ts.
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_m2:555".into(),
            source_key: Some("b1:message_0.db:room_m2:10".into()),
            room_id: "room_m2".into(),
            sender: "alice".into(),
            server_id: Some(555),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_750_000_000,
            sort_seq: 1_750_000_000_001,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{\"ok\":true}".into(),
            attachments: vec![],
        })])?;

        let (ts, seq): (i64, i64) = db.conn().query_row(
            "SELECT sent_ts, sort_seq FROM messages WHERE msg_key = 'srv:room_m2:555'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(ts, 1_750_000_000);
        assert_eq!(seq, 1_750_000_000_001);
        let last_ts: i64 = db.conn().query_row(
            "SELECT last_ts FROM room_stats WHERE room_id = 'room_m2'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(last_ts, 1_750_000_000);
        Ok(())
    }

    #[test]
    fn contact_profile_uses_sender_ts_index_and_room_search_candidates_hydrate_subset() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_alice".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "100@chatroom".into(),
                kind: "group".into(),
                nickname: Some("Alpha Group".into()),
                ..Default::default()
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "dm1".into(),
                source_key: None,
                room_id: "wxid_alice".into(),
                sender: "wxid_me".into(),
                server_id: Some(1),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: true,
                recalled: false,
                text: "hello dm".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "grp1".into(),
                source_key: None,
                room_id: "100@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(2),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 2500,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: "hello group".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        // 1. Verify idx_messages_sender_ts is used as covering index for sender MIN/MAX lookups
        let plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT MIN(sent_ts) FROM messages WHERE sender = 'wxid_alice'",
            [],
            |r| r.get(3),
        )?;
        assert!(
            plan.contains("idx_messages_sender_ts"),
            "expected idx_messages_sender_ts covering seek, got: {plan}"
        );

        // 2. Verify contact_profile merges DM (room_id=wxid_alice, ts=1000) and group (sender=wxid_alice, ts=2500)
        let prof = db.contact_profile("wxid_alice")?.expect("profile exists");
        assert_eq!(prof.dm_room_id.as_deref(), Some("wxid_alice"));
        assert_eq!(prof.first_ts, Some(1000));
        assert_eq!(prof.last_ts, Some(2500));

        // 3. Verify two-phase room search candidates + targeted hydration
        let cands = db.list_room_search_candidates(Some("group"), false)?;
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].room_id, "100@chatroom");
        assert_eq!(cands[0].title, "Alpha Group");

        let hydrated = db.load_room_summaries_by_ids(&["100@chatroom".to_string()])?;
        let sum = hydrated.get("100@chatroom").expect("hydrated summary");
        assert_eq!(sum.last_preview.as_deref(), Some("hello group"));
        assert_eq!(sum.first_ts, Some(2500));
        Ok(())
    }

    #[test]
    fn list_room_media_filters_by_sender_and_paginates_without_gaps() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;

        let mk_img = |slot: &str, name: &str| AttachmentInput {
            slot: slot.into(),
            role: "image".into(),
            quality: "none".into(),
            blob_sha256: None,
            thumb_sha256: None,
            bytes: None,
            mime: Some("image/jpeg".into()),
            filename: Some(name.into()),
            duration_ms: None,
            width: None,
            height: None,
        };

        db.ingest_batch(&[
            IngestRecord::Contact(ContactInput {
                handle: "wxid_alice".into(),
                kind: "person".into(),
                nickname: Some("Alice".into()),
                ..Default::default()
            }),
            IngestRecord::Contact(ContactInput {
                handle: "200@chatroom".into(),
                kind: "group".into(),
                nickname: Some("Media Room".into()),
                ..Default::default()
            }),
            IngestRecord::RoomMembers(RoomMembersInput {
                room_id: "200@chatroom".into(),
                members: vec![
                    ("wxid_alice".into(), Some("AliceAlias".into())),
                    ("wxid_bob".into(), Some("BobInGroup".into())),
                ],
            }),
            // Equal sent_ts=2000 with different sort_seq to verify cursor stability
            IngestRecord::Message(MessageInput {
                msg_key: "m1".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_me".into(),
                server_id: Some(1),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 10,
                outgoing: true,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "me_1.jpg"), mk_img("img2", "me_2.jpg")],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m2".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(2),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 5,
                outgoing: false,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "alice_1.jpg")],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m3".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_bob".into(),
                server_id: Some(3),
                msg_type: 3,
                sub_type: 0,
                sent_ts: 1500,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[图片]".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![mk_img("img1", "bob_1.jpg")],
            }),
            // Link messages from self and Alice
            IngestRecord::Message(MessageInput {
                msg_key: "l1".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_me".into(),
                server_id: Some(4),
                msg_type: 49,
                sub_type: 5,
                sent_ts: 3000,
                sort_seq: 2,
                outgoing: true,
                recalled: false,
                text: "[链接] Self Link".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "l2".into(),
                source_key: None,
                room_id: "200@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: Some(5),
                msg_type: 49,
                sub_type: 5,
                sent_ts: 3000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[链接] Alice Link".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![],
            }),
        ])?;

        // 1. Page through all 4 images with limit=1 (covers equal sent_ts and multi-slot message)
        let mut collected = Vec::new();
        let mut cursor: Option<String> = None;
        let mut page_idx = 0;
        loop {
            let page =
                db.list_room_media("200@chatroom", "image", cursor.as_deref(), 1, None, true)?;
            if page_idx == 0 {
                assert_eq!(page.total, Some(4));
            } else {
                assert_eq!(
                    page.total, None,
                    "paginated cursor requests skip COUNT(*)"
                );
            }
            for it in page.items {
                collected.push(it.filename.unwrap());
            }
            page_idx += 1;
            if page.next_cursor.is_none() {
                break;
            }
            cursor = page.next_cursor;
            assert!(page_idx <= 5, "cursor loop must terminate");
        }
        assert_eq!(
            collected,
            vec!["me_2.jpg", "me_1.jpg", "alice_1.jpg", "bob_1.jpg"]
        );

        // 1b. include_total=false skips COUNT(*) when has_more is true, returns exact len when !has_more
        let fast_p1 = db.list_room_media("200@chatroom", "image", None, 1, None, false)?;
        assert_eq!(fast_p1.total, None);
        assert!(fast_p1.next_cursor.is_some());

        // 1c. Separate senders aggregation endpoint returns room_nickname and exact counts
        let img_senders = db.list_room_media_senders("200@chatroom", "image")?;
        assert_eq!(img_senders.total, 4);
        assert_eq!(img_senders.senders.len(), 3);
        assert_eq!(img_senders.senders[0].handle, "wxid_me");
        assert!(img_senders.senders[0].is_self);
        assert_eq!(img_senders.senders[0].count, 2);
        let alice = img_senders
            .senders
            .iter()
            .find(|s| s.handle == "wxid_alice")
            .expect("alice sender");
        assert_eq!(alice.display_name, "Alice");
        assert_eq!(alice.room_nickname.as_deref(), Some("AliceAlias"));
        let bob = img_senders
            .senders
            .iter()
            .find(|s| s.handle == "wxid_bob")
            .expect("bob sender");
        assert_eq!(bob.display_name, "BobInGroup");
        assert_eq!(bob.room_nickname.as_deref(), Some("BobInGroup"));
        assert_eq!(bob.count, 1);
        assert_eq!(img_senders.filtered_total(Some("self")), 2);
        assert_eq!(img_senders.filtered_total(Some("other")), 2);
        assert_eq!(img_senders.filtered_total(Some("wxid_bob")), 1);

        // 2. Filter images by self, other, and specific handle
        let self_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("self"), false)?;
        assert_eq!(self_page.total, Some(2));
        assert!(self_page.items.iter().all(|it| it.outgoing));

        let other_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("other"), false)?;
        assert_eq!(other_page.total, Some(2));
        assert!(other_page.items.iter().all(|it| !it.outgoing));

        let bob_page =
            db.list_room_media("200@chatroom", "image", None, 10, Some("wxid_bob"), false)?;
        assert_eq!(bob_page.total, Some(1));
        assert_eq!(bob_page.items[0].filename.as_deref(), Some("bob_1.jpg"));
        assert_eq!(bob_page.items[0].sender_name, "BobInGroup");

        // 3. Links: filter, paginate, and verify covering index + article_refs index usage
        let l_p1 = db.list_room_media("200@chatroom", "link", None, 1, None, true)?;
        assert_eq!(l_p1.total, Some(2));
        assert_eq!(l_p1.items[0].link_title.as_deref(), Some("[链接] Self Link"));
        let l_p2 = db.list_room_media(
            "200@chatroom",
            "link",
            l_p1.next_cursor.as_deref(),
            1,
            None,
            true,
        )?;
        assert_eq!(l_p2.total, None);
        assert_eq!(l_p2.items.len(), 1);
        assert_eq!(l_p2.items[0].link_title.as_deref(), Some("[链接] Alice Link"));
        assert!(l_p2.next_cursor.is_none());

        let l_alice =
            db.list_room_media("200@chatroom", "link", None, 10, Some("wxid_alice"), false)?;
        assert_eq!(l_alice.total, Some(1));
        assert_eq!(l_alice.items[0].sender, "wxid_alice");

        let link_senders = db.list_room_media_senders("200@chatroom", "link")?;
        assert_eq!(link_senders.total, 2);
        assert_eq!(link_senders.senders.len(), 2);

        // Populate sqlite_stat1 so SQLite's cost planner sees partial-index selectivity.
        db.conn().execute("ANALYZE", [])?;
        // Verify query plans use the new indexes (no full table scan on article_refs or messages)
        let ar_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT article_id FROM article_refs WHERE message_id = 1",
            [],
            |r| r.get(3),
        )?;
        assert!(
            ar_plan.contains("idx_article_refs_msg"),
            "expected idx_article_refs_msg, got: {ar_plan}"
        );
        let link_plan: String = db.conn().query_row(
            "EXPLAIN QUERY PLAN SELECT id, sender, outgoing FROM messages
             WHERE room_id = '200@chatroom'
               AND msg_type = 49 AND sub_type IN (3, 4, 5, 24, 44, 53, 68, 92, 135)
             ORDER BY sent_ts DESC, sort_seq DESC, id DESC LIMIT 10",
            [],
            |r| r.get(3),
        )?;
        assert!(
            link_plan.contains("idx_messages_room_link"),
            "expected idx_messages_room_link, got: {link_plan}"
        );

        // Verify room_media PK scan avoids touching messages table
        let mut senders_plan_lines = Vec::new();
        {
            let mut st = db.conn().prepare(
                "EXPLAIN QUERY PLAN
                 SELECT rm.sender, rm.outgoing, COUNT(*)
                 FROM room_media rm
                 WHERE rm.room_id = '200@chatroom' AND rm.role = 'image'
                 GROUP BY rm.outgoing, rm.sender",
            )?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                senders_plan_lines.push(r.get::<_, String>(3)?);
            }
        }
        let senders_plan = senders_plan_lines.join(" | ");
        assert!(
            senders_plan.contains("USING PRIMARY KEY") && !senders_plan.contains("messages"),
            "expected room_media PK scan without touching messages, got: {senders_plan}"
        );

        // Verify WHEN guard prevents unnecessary room_media delete+reinsert when unrelated columns change
        let changes_before_noop = db.conn().total_changes();
        db.conn().execute(
            "UPDATE messages SET recalled = 1, sender = sender, sent_ts = sent_ts, sort_seq = sort_seq, outgoing = outgoing WHERE id = ?1",
            [bob_page.items[0].message_id],
        )?;
        assert_eq!(
            db.conn().total_changes() - changes_before_noop,
            1,
            "WHEN guard must prevent trg_msg_au_room_media from rewriting room_media when key fields are unchanged"
        );

        // Verify triggers keep room_media consistent on message UPDATE, attachment role UPDATE, and DELETE
        let bob_msg_id = bob_page.items[0].message_id;
        db.conn().execute(
            "UPDATE messages SET sender = 'wxid_alice', sent_ts = 2500 WHERE id = ?1",
            [bob_msg_id],
        )?;
        let after_upd = db.list_room_media_senders("200@chatroom", "image")?;
        assert_eq!(after_upd.filtered_total(Some("wxid_bob")), 0);
        assert_eq!(after_upd.filtered_total(Some("wxid_alice")), 2);
        let newest_img = db.list_room_media("200@chatroom", "image", None, 1, None, false)?;
        assert_eq!(newest_img.items[0].message_id, bob_msg_id);
        assert_eq!(newest_img.items[0].sent_ts, 2500);

        db.conn().execute(
            "UPDATE message_attachments SET role = 'video' WHERE message_id = ?1",
            [bob_msg_id],
        )?;
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "image")?.total,
            3
        );
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "video")?.total,
            1
        );

        db.conn()
            .execute("DELETE FROM messages WHERE id = ?1", [bob_msg_id])?;
        assert_eq!(
            db.list_room_media_senders("200@chatroom", "video")?.total,
            0
        );
        Ok(())
    }

    #[test]
    fn room_media_exposes_video_quality_and_mime_for_thumb_vs_original() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;
        let thumb_bytes = b"\xFF\xD8\xFF\xE0thumb-jpeg-bytes".to_vec();
        let mp4_bytes = b"\x00\x00\x00\x18ftypisomvideo-bytes".to_vec();
        let thumb_sha = objects::put_bytes(db.paths(), &thumb_bytes)?.0;
        let mp4_sha = objects::put_bytes(db.paths(), &mp4_bytes)?.0;

        let batch = vec![
            IngestRecord::Message(MessageInput {
                msg_key: "v_thumb".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 43,
                sub_type: 0,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "video".into(),
                    quality: "thumb".into(),
                    blob_sha256: Some(thumb_sha.clone()),
                    thumb_sha256: Some(thumb_sha.clone()),
                    bytes: Some(thumb_bytes.len() as u64),
                    mime: Some("image/jpeg".into()),
                    filename: None,
                    duration_ms: None,
                    width: None,
                    height: None,
                }],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "v_orig".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 43,
                sub_type: 0,
                sent_ts: 2000,
                sort_seq: 2,
                outgoing: false,
                recalled: false,
                text: String::new(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments: vec![AttachmentInput {
                    slot: "main".into(),
                    role: "video".into(),
                    quality: "original".into(),
                    blob_sha256: Some(mp4_sha.clone()),
                    thumb_sha256: Some(thumb_sha.clone()),
                    bytes: Some(mp4_bytes.len() as u64),
                    mime: Some("video/mp4".into()),
                    filename: None,
                    duration_ms: Some(12_000),
                    width: None,
                    height: None,
                }],
            }),
        ];
        db.ingest_batch(&batch)?;

        let page = db.list_room_media("300@chatroom", "video", None, 10, None, false)?;
        assert_eq!(page.items.len(), 2);
        // Ordered newest first: original MP4, then thumb-only JPEG cover.
        assert_eq!(page.items[0].quality.as_deref(), Some("original"));
        assert_eq!(page.items[0].mime.as_deref(), Some("video/mp4"));
        assert_eq!(page.items[0].blob_status.as_deref(), Some("present"));
        assert_eq!(page.items[1].quality.as_deref(), Some("thumb"));
        assert_eq!(page.items[1].mime.as_deref(), Some("image/jpeg"));
        assert_eq!(page.items[1].blob_status.as_deref(), Some("present"));

        // Verify find_thumb_upgrade_targets returns only non-original matches for the requested role.
        let targets = db.find_thumb_upgrade_targets(&[
            ThumbUpgradeQuery {
                thumb_sha256: thumb_sha.clone(),
                role: "video".into(),
            },
            ThumbUpgradeQuery {
                thumb_sha256: thumb_sha.clone(),
                role: "image".into(),
            },
        ])?;
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].msg_key, "v_thumb");
        assert_eq!(targets[0].slot, "main");
        assert_eq!(targets[0].role, "video");
        assert_eq!(targets[0].room_id, "300@chatroom");
        assert_eq!(targets[0].msg_type, 43);
        Ok(())
    }

    #[test]
    fn external_link_card_meta_hydrates_messages_and_room_media_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_me")?;

        let xhs_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 4,
            "content": "<msg><appmsg><title>Hotel Review</title><des>Great view</des><type>4</type><url>https://www.example.com/item/42?a=1&amp;b=2</url></appmsg><appinfo><appname>ExampleApp</appname></appinfo></msg>"
        })
        .to_string();
        let stub_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 24,
            "content": "<msg><appmsg><title>Note</title><type>24</type><url>https://support.weixin.qq.com/update/</url></appmsg></msg>"
        })
        .to_string();
        let article_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 5,
            "content": "<msg><appmsg><title>MP Post</title><type>5</type><url>https://mp.weixin.qq.com/s/demo123</url></appmsg></msg>"
        })
        .to_string();

        let batch = vec![
            IngestRecord::Message(MessageInput {
                msg_key: "m_video_link".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 4,
                sent_ts: 1000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[视频链接] Hotel Review — Great view".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: xhs_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_note_stub".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 24,
                sent_ts: 1100,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[笔记] Note".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: stub_raw,
                attachments: vec![],
            }),
            IngestRecord::Message(MessageInput {
                msg_key: "m_article".into(),
                source_key: None,
                room_id: "300@chatroom".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 5,
                sent_ts: 1200,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "[链接] MP Post".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: article_raw,
                attachments: vec![],
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:s:demo123".into(),
                publisher_id: "gh_demo".into(),
                publisher_name: Some("DemoPub".into()),
                title: Some("MP Post".into()),
                author: None,
                published_ts: Some(1200),
                canonical_url: "https://mp.weixin.qq.com/s/demo123".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: String::new(),
                assets: BTreeMap::new(),
                force: false,
                ref_msg_key: Some("m_article".into()),
                ref_item_index: 0,
            }),
        ];
        db.ingest_batch(&batch)?;

        // Timeline hydration: external video link gets url + source; stub gets none; archived article stays in amap
        let rows = db.room_messages_filtered("300@chatroom", None, None, 10)?;
        let amap = db.message_article_refs(&rows)?;
        let lmap = db.message_link_meta(&rows, &amap)?;

        let video_row = rows.iter().find(|r| r.msg_key == "m_video_link").unwrap();
        let stub_row = rows.iter().find(|r| r.msg_key == "m_note_stub").unwrap();
        let art_row = rows.iter().find(|r| r.msg_key == "m_article").unwrap();

        assert_eq!(
            lmap.get(&video_row.id).and_then(|m| m.url.as_deref()),
            Some("https://www.example.com/item/42?a=1&b=2")
        );
        assert_eq!(
            lmap.get(&video_row.id).and_then(|m| m.source.as_deref()),
            Some("ExampleApp")
        );
        assert!(lmap.get(&stub_row.id).is_none());
        assert!(lmap.get(&art_row.id).is_none());
        assert!(amap.contains_key(&art_row.id));

        // InfoPane "link" tab hydration
        let media = db.list_room_media("300@chatroom", "link", None, 10, None, true)?;
        assert_eq!(media.items.len(), 3);
        let m_art = media
            .items
            .iter()
            .find(|it| it.message_id == art_row.id)
            .unwrap();
        assert!(m_art.article_id.is_some());
        assert_eq!(
            m_art.link_url.as_deref(),
            Some("https://mp.weixin.qq.com/s/demo123")
        );

        let m_vid = media
            .items
            .iter()
            .find(|it| it.message_id == video_row.id)
            .unwrap();
        assert!(m_vid.article_id.is_none());
        assert_eq!(
            m_vid.link_url.as_deref(),
            Some("https://www.example.com/item/42?a=1&b=2")
        );
        assert_eq!(m_vid.link_source.as_deref(), Some("ExampleApp"));

        let m_stub = media
            .items
            .iter()
            .find(|it| it.message_id == stub_row.id)
            .unwrap();
        assert!(m_stub.article_id.is_none());
        assert!(m_stub.link_url.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_to_writer_streams_consistent_db_while_allowing_concurrent_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "wxid_owner")?;
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_snap:1".into(),
            source_key: None,
            room_id: "room_snap".into(),
            sender: "wxid_alice".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "before snapshot".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;
        drop(db);

        // Writer that triggers a concurrent write on the first write() call to verify `write.lock`
        // has already been released and WAL READ_LOCK(0) keeps the streamed DB snapshot pristine.
        struct ConcurrentWriter {
            root: PathBuf,
            triggered: bool,
            buf: Vec<u8>,
        }
        impl Write for ConcurrentWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if !self.triggered {
                    self.triggered = true;
                    let mut live = ArchiveDb::open(&self.root)
                        .map_err(|e| io::Error::other(format!("{e:#}")))?;
                    live.ingest_batch(&[IngestRecord::Message(MessageInput {
                        msg_key: "srv:room_snap:2".into(),
                        source_key: None,
                        room_id: "room_snap".into(),
                        sender: "wxid_bob".into(),
                        server_id: Some(2),
                        msg_type: 1,
                        sub_type: 0,
                        sent_ts: 2000,
                        sort_seq: 1,
                        outgoing: false,
                        recalled: false,
                        text: "during snapshot".into(),
                        reply_to_key: None,
                        forwarded_json: None,
                        recall_target_server_id: None,
                        raw_json: "{}".into(),
                        attachments: vec![],
                    })])
                    .map_err(|e| io::Error::other(format!("{e:#}")))?;
                }
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut cw = ConcurrentWriter {
            root: dir.path().to_path_buf(),
            triggered: false,
            buf: Vec::new(),
        };
        let excl = dir.path().join("corrupt.exclude");
        let rep = ArchiveDb::snapshot_to_writer(dir.path(), &mut cw, Some(&excl))?;
        assert!(cw.triggered);
        assert_eq!(rep.bytes as usize, cw.buf.len());
        assert!(excl.exists());

        // Write streamed bytes to a standalone SQLite file and verify integrity + point-in-time isolation.
        let restored = dir.path().join("restored.db");
        fs::write(&restored, &cw.buf)?;
        let rconn = Connection::open(&restored)?;
        let check: String = rconn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        assert_eq!(check, "ok");
        let snap_count: i64 =
            rconn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(snap_count, 1, "snapshot must isolate concurrent post-pin writes");

        // Live archive must have both messages intact.
        let live_ro = ArchiveDb::open_readonly(dir.path())?;
        let live_count: i64 =
            live_ro
                .conn()
                .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(live_count, 2);
        Ok(())
    }

    #[test]
    fn ingest_skips_local_state_write_and_recall_skips_index_dirty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "self_acc")?;
        let state_before = db.load_local_state()?;
        assert_eq!(state_before.last_ingest_ms, None);

        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_wa:100".into(),
            source_key: None,
            room_id: "room_wa".into(),
            sender: "wxid_alice".into(),
            server_id: Some(100),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_700_000_000,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "hello world".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })])?;
        assert_eq!(
            db.load_local_state()?.last_ingest_ms,
            None,
            "ingest_batch must not rewrite local_state.json to avoid write amplification"
        );
        assert!(
            db.status_summary()?.last_ingest_ms.is_some(),
            "status_summary must still derive last_ingest_ms from SQLite"
        );

        // Drain index_dirty, then ingest an independent recall notice targeting server_id 100.
        db.conn().execute("DELETE FROM index_dirty", [])?;
        db.ingest_batch(&[IngestRecord::Recall {
            room_id: "room_wa".into(),
            target_server_id: 100,
        }])?;
        let recalled: i64 = db.conn().query_row(
            "SELECT recalled FROM messages WHERE msg_key = 'srv:room_wa:100'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(recalled, 1);
        let dirty_count: i64 =
            db.conn()
                .query_row("SELECT COUNT(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(
            dirty_count, 0,
            "toggling recalled must not enqueue redundant Tantivy index_dirty writes"
        );
        Ok(())
    }

    #[test]
    fn schema_v4_cold_message_raw_write_time_meta_and_v3_migration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(dir.path(), "self_acc")?;

        let art_sha = objects::sha256_bytes(b"article-img");
        let mom_sha = objects::sha256_bytes(b"moment-img");
        let link_raw = serde_json::json!({
            "msg_type": 49,
            "sub_type": 5,
            "content": "<msg><appmsg><title>Card</title><url>https://example.com/a</url></appmsg><appinfo><appname>DemoApp</appname></appinfo></msg>"
        })
        .to_string();

        db.ingest_batch(&[
            IngestRecord::Message(MessageInput {
                msg_key: "loc:b1:room_v4:1".into(),
                source_key: Some("b1:room_v4:1".into()),
                room_id: "room_v4".into(),
                sender: "wxid_alice".into(),
                server_id: None,
                msg_type: 49,
                sub_type: 5,
                sent_ts: 1_700_000_000,
                sort_seq: 1,
                outgoing: false,
                recalled: false,
                text: "Card".into(),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: link_raw.clone(),
                attachments: vec![],
            }),
            IngestRecord::Article(ArticleInput {
                canonical_key: "mp:biz:1:0".into(),
                publisher_id: "gh_test".into(),
                publisher_name: None,
                title: Some("Art".into()),
                author: None,
                published_ts: Some(1_700_000_000),
                canonical_url: "https://mp.weixin.qq.com/s/test".into(),
                capture_state: "complete".into(),
                html_sha256: None,
                body_text: "body".into(),
                assets: BTreeMap::from([("https://mmbiz.qpic.cn/1".into(), art_sha.clone())]),
                force: false,
                ref_msg_key: None,
                ref_item_index: 0,
            }),
            IngestRecord::Moment(MomentInput {
                tid: "mom_1".into(),
                author: "wxid_alice".into(),
                posted_ts: 1_700_000_010,
                text: "nice photo".into(),
                location: None,
                link_title: None,
                link_url: None,
                media_json: Some(
                    serde_json::json!([{"blob_sha256": mom_sha}]).to_string(),
                ),
                likes_json: None,
                comments_json: None,
                raw_xml: "<TimelineObject/>".into(),
            }),
        ])?;

        // 1. Hot messages.raw_json is empty, cold message_raw holds zstd bytes, and meta_json is populated.
        let (mid, inline_raw, meta_json): (i64, String, Option<String>) = db.conn().query_row(
            "SELECT id, raw_json, meta_json FROM messages WHERE source_key = 'b1:room_v4:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(inline_raw, "");
        assert!(meta_json.as_deref().unwrap_or("").contains("https://example.com/a"));
        assert_eq!(db.load_message_raw_json(mid)?.as_deref(), Some(link_raw.as_str()));

        // Link card meta resolves directly from meta_json even if message_raw is deleted.
        db.conn()
            .execute("DELETE FROM message_raw WHERE message_id = ?1", [mid])?;
        let rows = db.room_messages("room_v4", None, 10)?;
        let links = db.message_link_meta(&rows, &HashMap::new())?;
        assert_eq!(
            links.get(&mid).and_then(|l| l.url.as_deref()),
            Some("https://example.com/a")
        );

        // 2. Normalized child tables power indexed blob_refs and blob_refs_batch.
        let mrefs = db.blob_refs(&mom_sha)?;
        assert_eq!(mrefs.len(), 1);
        assert_eq!(mrefs[0].kind, "moment");
        let batch_refs = db.blob_refs_batch(&[mom_sha.clone()])?;
        assert_eq!(batch_refs.get(&mom_sha).map(Vec::len), Some(1));

        // 3. Simulate a v3 database (drop v4 child tables & set user_version = 3) and confirm
        //    ArchiveDb::open cleanly migrates and backfills both child tables atomically.
        db.conn().execute_batch(
            "DROP TABLE article_assets;
             DROP TABLE moment_media;
             PRAGMA user_version = 3;",
        )?;
        drop(db);

        let reopened = ArchiveDb::open(dir.path())?;
        let ver: i64 = reopened
            .conn()
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(ver, 4);
        let art_cnt: i64 = reopened.conn().query_row(
            "SELECT COUNT(*) FROM article_assets WHERE blob_sha256 = ?1",
            [&art_sha],
            |r| r.get(0),
        )?;
        let mom_cnt: i64 = reopened.conn().query_row(
            "SELECT COUNT(*) FROM moment_media WHERE blob_sha256 = ?1",
            [&mom_sha],
            |r| r.get(0),
        )?;
        assert_eq!(art_cnt, 1);
        assert_eq!(mom_cnt, 1);
        Ok(())
    }
}
