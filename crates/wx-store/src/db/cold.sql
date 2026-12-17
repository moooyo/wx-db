CREATE TABLE cold_year (
    archive_uid TEXT NOT NULL,
    year INTEGER PRIMARY KEY,
    start_ts INTEGER NOT NULL,
    end_ts INTEGER NOT NULL
) STRICT;

CREATE TABLE messages (
    id INTEGER PRIMARY KEY,
    msg_key TEXT NOT NULL,
    source_key TEXT,
    room_id TEXT NOT NULL,
    sender TEXT NOT NULL,
    server_id INTEGER,
    msg_type INTEGER NOT NULL,
    sub_type INTEGER NOT NULL,
    sent_ts INTEGER NOT NULL,
    sort_seq INTEGER NOT NULL,
    outgoing INTEGER NOT NULL,
    recalled INTEGER NOT NULL,
    text TEXT NOT NULL,
    reply_to_key TEXT,
    forwarded_json TEXT,
    note TEXT,
    meta_json TEXT,
    updated_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE message_raw (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id),
    raw_zstd BLOB NOT NULL
) STRICT;

CREATE TABLE blobs (
    sha256 TEXT PRIMARY KEY,
    bytes INTEGER NOT NULL,
    mime TEXT,
    media_kind TEXT,
    status TEXT NOT NULL,
    ocr_text TEXT,
    transcript_text TEXT,
    transcript_segments_json TEXT,
    enrich_model TEXT,
    first_seen_ms INTEGER NOT NULL,
    purged_ms INTEGER,
    purge_reason TEXT
) STRICT, WITHOUT ROWID;

CREATE TABLE message_attachments (
    message_id INTEGER NOT NULL REFERENCES messages(id),
    slot TEXT NOT NULL,
    role TEXT NOT NULL,
    quality TEXT NOT NULL,
    blob_sha256 TEXT REFERENCES blobs(sha256),
    thumb_sha256 TEXT REFERENCES blobs(sha256),
    filename TEXT,
    duration_ms INTEGER,
    width INTEGER,
    height INTEGER,
    PRIMARY KEY (message_id, slot)
) STRICT, WITHOUT ROWID;

CREATE TABLE message_tags (
    message_id INTEGER NOT NULL REFERENCES messages(id),
    tag TEXT NOT NULL,
    PRIMARY KEY (message_id, tag)
) STRICT, WITHOUT ROWID;

CREATE TABLE article_refs (
    article_id INTEGER NOT NULL,
    canonical_key TEXT NOT NULL,
    message_id INTEGER NOT NULL REFERENCES messages(id),
    item_index INTEGER NOT NULL,
    room_id TEXT,
    PRIMARY KEY (message_id, item_index, article_id)
) STRICT, WITHOUT ROWID;
