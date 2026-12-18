use super::*;

pub(super) const SCHEMA: &str = r#"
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
CREATE INDEX idx_att_blob ON message_attachments (blob_sha256, role) WHERE blob_sha256 IS NOT NULL;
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
    note           TEXT,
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
    kind          TEXT NOT NULL,
    blob_sha256   TEXT NOT NULL,
    outcome       TEXT NOT NULL,
    model         TEXT,
    attempted_ms  INTEGER NOT NULL,
    attempts      INTEGER NOT NULL DEFAULT 1,
    next_retry_ms INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (kind, blob_sha256)
) STRICT, WITHOUT ROWID;

CREATE TABLE article_fetch_state (
    article_id    INTEGER PRIMARY KEY REFERENCES articles(id) ON DELETE CASCADE,
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_retry_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE maintenance_jobs (
    name             TEXT PRIMARY KEY,
    last_started_ms  INTEGER,
    last_finished_ms INTEGER,
    last_error       TEXT,
    run_count        INTEGER NOT NULL DEFAULT 0,
    updated_ms       INTEGER NOT NULL
) STRICT;

CREATE TABLE local_ops (
    key        TEXT PRIMARY KEY,
    val        TEXT NOT NULL,
    updated_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE entity_tags (
    entity_kind TEXT NOT NULL CHECK (entity_kind IN ('message', 'article', 'moment')),
    entity_id   INTEGER NOT NULL,
    tag         TEXT NOT NULL,
    PRIMARY KEY (entity_kind, entity_id, tag)
) STRICT, WITHOUT ROWID;
CREATE INDEX idx_entity_tags_tag ON entity_tags (tag, entity_kind, entity_id);

CREATE VIRTUAL TABLE articles_fts USING fts5(
    body_pair,
    body_unit,
    tokenize = 'ascii'
);

CREATE VIRTUAL TABLE moments_fts USING fts5(
    body_pair,
    body_unit,
    comment_pair,
    comment_unit,
    tokenize = 'ascii'
);
"#;


pub(super) const INDEX_APPEND_SCHEMA: &str = "CREATE TABLE index_append (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    first_id  INTEGER NOT NULL
) STRICT;";

pub(super) const INDEX_REBUILD_SCHEMA: &str = "
CREATE TABLE index_rebuild (
    singleton       INTEGER PRIMARY KEY CHECK (singleton = 1),
    through         INTEGER NOT NULL,
    first_reused_id INTEGER
) STRICT;
CREATE TABLE index_rebuild_changes (
    message_id INTEGER PRIMARY KEY
) STRICT;";

pub(super) const EMOTICON_FETCH_STATE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS emoticon_fetch_state (
    md5           TEXT PRIMARY KEY REFERENCES emoticons(md5) ON DELETE CASCADE,
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_retry_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;";

pub(super) fn ensure_extensions(conn: &mut Connection) -> Result<()> {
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
    if cur_ver < 5 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_to_v5(&tx)?;
        tx.pragma_update(None, "user_version", 5)?;
        tx.commit()?;
    }
    if cur_ver < 6 {
        {
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            migrate_to_v6_metadata(&tx)?;
            tx.commit()?;
        }
        migrate_v6_compress_legacy_raw_json_batched(conn)?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.pragma_update(None, "user_version", 6)?;
        tx.commit()?;
    }
    if cur_ver < 7 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        migrate_to_v7(&tx)?;
        tx.pragma_update(None, "user_version", 7)?;
        tx.commit()?;
    }
    if cur_ver < 8 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_messages_tags;
             ALTER TABLE articles DROP COLUMN assets_json;",
        )?;
        tx.pragma_update(None, "user_version", 8)?;
        tx.commit()?;
    }
    if cur_ver < 9 {
        // v6 already populated entity_tags. Do not DROP COLUMN here: SQLite would rewrite
        // every row, including the message table. The obsolete columns are no longer used.
        conn.pragma_update(None, "user_version", 9)?;
    }
    if cur_ver < 10 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(INDEX_APPEND_SCHEMA)?;
        tx.pragma_update(None, "user_version", 10)?;
        tx.commit()?;
    }
    if cur_ver < 11 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(INDEX_REBUILD_SCHEMA)?;
        tx.pragma_update(None, "user_version", 11)?;
        tx.commit()?;
    }
    if cur_ver < 12 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(EMOTICON_FETCH_STATE_SCHEMA)?;
        tx.pragma_update(None, "user_version", 12)?;
        tx.commit()?;
    }
    if cur_ver < 13 {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_att_image_blob;
             DROP INDEX IF EXISTS idx_att_blob;
             CREATE INDEX idx_att_blob ON message_attachments (blob_sha256, role)
                 WHERE blob_sha256 IS NOT NULL;",
        )?;
        tx.pragma_update(None, "user_version", 13)?;
        tx.commit()?;
    }
    Ok(())
}

pub(super) fn migrate_to_v3(conn: &Transaction<'_>) -> Result<()> {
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

pub(super) fn migrate_to_v4(tx: &Transaction<'_>) -> Result<()> {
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
            insert_article_assets_tx(tx, art_id, &map)?;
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

pub(super) fn migrate_to_v5(tx: &Transaction<'_>) -> Result<()> {
    let mut has_attempts = false;
    let mut has_next_retry = false;
    {
        let mut st = tx.prepare("PRAGMA table_info(enrich_attempts)")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let col: String = r.get(1)?;
            if col == "attempts" {
                has_attempts = true;
            } else if col == "next_retry_ms" {
                has_next_retry = true;
            }
        }
    }
    if !has_attempts {
        tx.execute(
            "ALTER TABLE enrich_attempts ADD COLUMN attempts INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    if !has_next_retry {
        tx.execute(
            "ALTER TABLE enrich_attempts ADD COLUMN next_retry_ms INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }

    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS maintenance_jobs (
             name             TEXT PRIMARY KEY,
             last_started_ms  INTEGER,
             last_finished_ms INTEGER,
             last_error       TEXT,
             run_count        INTEGER NOT NULL DEFAULT 0,
             updated_ms       INTEGER NOT NULL
         ) STRICT;
         CREATE TABLE IF NOT EXISTS local_ops (
             key        TEXT PRIMARY KEY,
             val        TEXT NOT NULL,
             updated_ms INTEGER NOT NULL
         ) STRICT;",
    )?;
    Ok(())
}

pub(super) fn migrate_to_v6_metadata(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS entity_tags (
             entity_kind TEXT NOT NULL CHECK (entity_kind IN ('message', 'article', 'moment')),
             entity_id   INTEGER NOT NULL,
             tag         TEXT NOT NULL,
             PRIMARY KEY (entity_kind, entity_id, tag)
         ) STRICT, WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_entity_tags_tag
             ON entity_tags (tag, entity_kind, entity_id);",
    )?;

    // 1. Backfill normalized `entity_tags` from legacy `tags_json` columns across all 3 entities.
    for (kind, table) in [
        ("message", "messages"),
        ("article", "articles"),
        ("moment", "moments"),
    ] {
        let rows: Vec<(i64, String)> = {
            let mut st = tx.prepare(&format!(
                "SELECT id, tags_json FROM {table} WHERE tags_json IS NOT NULL AND tags_json != ''"
            ))?;
            let out = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };
        for (id, raw) in rows {
            if let Ok(arr) = serde_json::from_str::<Vec<String>>(&raw) {
                sync_entity_tags_tx(tx, kind, id, &arr)?;
            }
        }
    }

    // 2. Ensure `article_assets` is populated from any legacy `articles.assets_json`, then clear
    //    the shadow `assets_json` column so `article_assets` is the sole source of truth.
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
            insert_article_assets_tx(tx, art_id, &map)?;
        }
    }
    tx.execute(
        "UPDATE articles SET assets_json = NULL WHERE assets_json IS NOT NULL",
        [],
    )?;

    Ok(())
}

/// Compress any remaining legacy inline `messages.raw_json` rows into `message_raw.raw_zstd`
/// in bounded keyset-paginated transactions so multi-GB archives migrate with constant low RAM
/// and bounded WAL size, and remain crash-safe/resumable across restarts.
fn migrate_v6_compress_legacy_raw_json_batched(conn: &mut Connection) -> Result<()> {
    const BATCH_ROWS: i64 = 2_000;
    const CHECKPOINT_EVERY_BATCHES: u64 = 10;

    let mut last_id = 0i64;
    let mut batches = 0u64;
    let mut migrated = 0u64;

    loop {
        let batch: Vec<(i64, String, bool)> = {
            let mut st = conn.prepare_cached(
                "SELECT m.id, m.raw_json, (mr.message_id IS NOT NULL)
                 FROM messages m
                 LEFT JOIN message_raw mr ON mr.message_id = m.id
                 WHERE m.id > ?1 AND m.raw_json != ''
                 ORDER BY m.id ASC
                 LIMIT ?2",
            )?;
            let out = st
                .query_map(params![last_id, BATCH_ROWS], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            out
        };
        if batch.is_empty() {
            break;
        }
        last_id = batch.last().map(|r| r.0).unwrap_or(last_id);
        let batch_len = batch.len() as u64;

        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO message_raw (message_id, raw_zstd) VALUES (?1, ?2)",
            )?;
            let mut clr = tx.prepare_cached("UPDATE messages SET raw_json = '' WHERE id = ?1")?;
            for (mid, raw, already_cold) in &batch {
                if !already_cold && raw != "{}" {
                    let zst = compress_raw_json(raw)?;
                    ins.execute(params![mid, zst])?;
                }
                clr.execute([mid])?;
            }
        }
        tx.commit()?;

        migrated += batch_len;
        batches += 1;
        if batches.is_multiple_of(CHECKPOINT_EVERY_BATCHES) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            eprintln!("wx-db: schema v6 migration compressed {migrated} legacy raw_json rows...");
        }
    }

    if migrated > 0 {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        eprintln!("wx-db: schema v6 migration finished ({migrated} legacy raw_json rows).");
    }
    Ok(())
}

pub(super) fn migrate_to_v7(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS articles_fts USING fts5(
             body_pair,
             body_unit,
             tokenize = 'ascii'
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS moments_fts USING fts5(
             body_pair,
             body_unit,
             comment_pair,
             comment_unit,
             tokenize = 'ascii'
         );",
    )?;
    let _ = rebuild_sqlite_fts_tx(tx)?;
    // Articles and moments are now transactionally indexed in SQLite FTS5; clear any stale dirty rows.
    tx.execute(
        "DELETE FROM index_dirty WHERE entity_kind IN ('article', 'moment')",
        [],
    )?;
    Ok(())
}

