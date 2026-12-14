/// Schema migrations for `evidence.db` (cold append-only source of truth).
pub const EVIDENCE_SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS compression_dicts (
    dict_id    INTEGER PRIMARY KEY,
    created_at INTEGER NOT NULL,
    dict_bytes BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS evidence_events (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    event_kind    TEXT NOT NULL,
    natural_key   TEXT NOT NULL,
    source_device TEXT,
    observed_at   INTEGER NOT NULL,
    dict_id       INTEGER REFERENCES compression_dicts(dict_id),
    payload_blob  BLOB NOT NULL,
    UNIQUE (event_kind, natural_key)
);

CREATE INDEX IF NOT EXISTS idx_evidence_events_kind_seq
    ON evidence_events (event_kind, seq);

CREATE TABLE IF NOT EXISTS ingest_cursors (
    device_id          TEXT NOT NULL,
    source_shard       TEXT NOT NULL,
    talker             TEXT NOT NULL,
    last_local_id      INTEGER NOT NULL DEFAULT 0,
    hot_window_checked INTEGER NOT NULL DEFAULT 0,
    known_row_count    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (device_id, source_shard, talker)
);
"#;

/// Schema migrations for `core.db` (warm canonical queryable state).
pub const CORE_SCHEMA_V1: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    applied_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS projection_state (
    singleton         INTEGER PRIMARY KEY CHECK (singleton = 1),
    db_epoch          TEXT NOT NULL,
    account_wxid      TEXT NOT NULL,
    parser_version    TEXT NOT NULL,
    last_evidence_seq INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS contacts (
    wxid               TEXT PRIMARY KEY,
    alias              TEXT,
    remark             TEXT,
    nick_name          TEXT,
    labels_json        TEXT,
    avatar_blob_sha256 TEXT,
    privacy_level      TEXT NOT NULL DEFAULT 'normal'
);

CREATE TABLE IF NOT EXISTS chatroom_members (
    chatroom_id       TEXT NOT NULL,
    member_wxid       TEXT NOT NULL,
    room_display_name TEXT,
    first_seen_at     INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL,
    PRIMARY KEY (chatroom_id, member_wxid)
);

CREATE TABLE IF NOT EXISTS contact_alias_history (
    wxid          TEXT NOT NULL,
    scope_talker  TEXT NOT NULL DEFAULT '',
    name_kind     TEXT NOT NULL,
    name_value    TEXT NOT NULL,
    first_seen_at INTEGER NOT NULL,
    last_seen_at  INTEGER NOT NULL,
    PRIMARY KEY (wxid, scope_talker, name_kind, name_value)
);

CREATE TABLE IF NOT EXISTS sessions (
    talker          TEXT PRIMARY KEY,
    last_message_id INTEGER,
    last_message_at INTEGER NOT NULL DEFAULT 0,
    message_count   INTEGER NOT NULL DEFAULT 0,
    is_pinned       INTEGER NOT NULL DEFAULT 0,
    privacy_level   TEXT NOT NULL DEFAULT 'normal'
);

CREATE TABLE IF NOT EXISTS messages (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    talker              TEXT NOT NULL,
    canonical_key       TEXT NOT NULL UNIQUE,
    server_id           INTEGER NOT NULL DEFAULT 0,
    sort_seq            INTEGER NOT NULL,
    create_time         INTEGER NOT NULL,
    sender              TEXT NOT NULL,
    direction           TEXT NOT NULL,
    msg_type            INTEGER NOT NULL,
    sub_type            INTEGER NOT NULL DEFAULT 0,
    display_text        TEXT NOT NULL,
    rich_payload        TEXT,
    reply_to_server_id  INTEGER,
    reply_to_message_id INTEGER REFERENCES messages(id),
    latest_evidence_seq INTEGER NOT NULL,
    content_hash        TEXT NOT NULL,
    revoked_at          INTEGER,
    revision_count      INTEGER NOT NULL DEFAULT 1,
    is_hidden_privacy   INTEGER NOT NULL DEFAULT 0,
    change_seq          INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_messages_context
    ON messages (talker, sort_seq, create_time, id);

CREATE INDEX IF NOT EXISTS idx_messages_reply
    ON messages (talker, reply_to_server_id)
    WHERE reply_to_server_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_messages_change
    ON messages (change_seq);

CREATE TABLE IF NOT EXISTS message_revisions (
    revision_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    evidence_seq  INTEGER NOT NULL,
    revision_kind TEXT NOT NULL,
    snapshot_text TEXT,
    observed_at   INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS media_blobs (
    sha256        TEXT PRIMARY KEY,
    mime_type     TEXT NOT NULL,
    byte_size     INTEGER NOT NULL,
    storage_state TEXT NOT NULL,
    cas_rel_path  TEXT,
    archived_at   INTEGER
);

CREATE TABLE IF NOT EXISTS message_attachments (
    attachment_id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    media_kind    TEXT NOT NULL,
    file_name     TEXT,
    duration_ms   INTEGER,
    width         INTEGER,
    height        INTEGER,
    emoji_md5     TEXT,
    inline_thumb  BLOB
);

CREATE TABLE IF NOT EXISTS attachment_variants (
    attachment_id   INTEGER NOT NULL REFERENCES message_attachments(attachment_id) ON DELETE CASCADE,
    variant_role    TEXT NOT NULL,
    wechat_rel_path TEXT,
    availability    TEXT NOT NULL,
    blob_sha256     TEXT REFERENCES media_blobs(sha256),
    PRIMARY KEY (attachment_id, variant_role)
);

CREATE TABLE IF NOT EXISTS media_enrichments (
    blob_sha256   TEXT NOT NULL REFERENCES media_blobs(sha256) ON DELETE CASCADE,
    kind          TEXT NOT NULL,
    model_version TEXT NOT NULL,
    text_content  TEXT NOT NULL,
    segments_json TEXT,
    confidence    REAL,
    evidence_seq  INTEGER NOT NULL,
    updated_at    INTEGER NOT NULL,
    PRIMARY KEY (blob_sha256, kind)
);

CREATE TABLE IF NOT EXISTS forwarded_items (
    item_id            INTEGER PRIMARY KEY AUTOINCREMENT,
    root_message_id    INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    parent_item_id     INTEGER REFERENCES forwarded_items(item_id),
    seq_in_parent      INTEGER NOT NULL,
    original_sender    TEXT,
    original_time_text TEXT,
    original_time_ts   INTEGER,
    item_type          INTEGER NOT NULL,
    display_text       TEXT NOT NULL,
    rich_payload       TEXT,
    attachment_id      INTEGER REFERENCES message_attachments(attachment_id)
);

CREATE INDEX IF NOT EXISTS idx_forwarded_root
    ON forwarded_items (root_message_id, seq_in_parent);

CREATE TABLE IF NOT EXISTS message_links (
    message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    domain     TEXT NOT NULL,
    title      TEXT
);

CREATE INDEX IF NOT EXISTS idx_message_links_domain
    ON message_links (domain, message_id);

CREATE TABLE IF NOT EXISTS financial_observations (
    obs_id             INTEGER PRIMARY KEY AUTOINCREMENT,
    obs_key            TEXT NOT NULL UNIQUE,
    source_type        TEXT NOT NULL,
    evidence_seq       INTEGER NOT NULL,
    message_id         INTEGER REFERENCES messages(id),
    parser_version     TEXT NOT NULL,
    external_tx_id     TEXT,
    occurred_at        INTEGER NOT NULL,
    source_tz_offset   INTEGER NOT NULL DEFAULT 28800,
    tx_kind            TEXT NOT NULL,
    currency           TEXT NOT NULL DEFAULT 'CNY',
    gross_amount_minor INTEGER NOT NULL,
    net_amount_minor   INTEGER NOT NULL,
    discount_minor     INTEGER NOT NULL DEFAULT 0,
    counterparty       TEXT,
    counterparty_wxid  TEXT,
    pay_method         TEXT,
    title              TEXT,
    item_desc          TEXT,
    summary_fields     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS ledger_transactions (
    tx_id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at           INTEGER NOT NULL,
    source_tz_offset      INTEGER NOT NULL DEFAULT 28800,
    tx_kind               TEXT NOT NULL,
    currency              TEXT NOT NULL DEFAULT 'CNY',
    gross_amount_minor    INTEGER NOT NULL,
    net_amount_minor      INTEGER NOT NULL,
    discount_minor        INTEGER NOT NULL DEFAULT 0,
    base_cny_minor        INTEGER,
    merchant_normalized   TEXT,
    counterparty_wxid     TEXT,
    pay_method            TEXT,
    title                 TEXT,
    item_desc             TEXT,
    primary_message_id    INTEGER REFERENCES messages(id),
    linked_original_tx_id INTEGER REFERENCES ledger_transactions(tx_id),
    category_id           TEXT,
    tags_json             TEXT,
    reconciliation_status TEXT NOT NULL,
    change_seq            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS ledger_postings (
    posting_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    tx_id        INTEGER NOT NULL REFERENCES ledger_transactions(tx_id) ON DELETE CASCADE,
    account_name TEXT NOT NULL,
    amount_minor INTEGER NOT NULL,
    currency     TEXT NOT NULL DEFAULT 'CNY'
);

CREATE TABLE IF NOT EXISTS transaction_evidence_links (
    tx_id      INTEGER NOT NULL REFERENCES ledger_transactions(tx_id) ON DELETE CASCADE,
    obs_id     INTEGER NOT NULL REFERENCES financial_observations(obs_id) ON DELETE CASCADE,
    match_rule TEXT NOT NULL,
    confidence REAL NOT NULL,
    PRIMARY KEY (tx_id, obs_id)
);

CREATE TABLE IF NOT EXISTS coupon_events (
    coupon_event_id      INTEGER PRIMARY KEY AUTOINCREMENT,
    event_kind           TEXT NOT NULL,
    coupon_name          TEXT,
    issuer               TEXT,
    discount_minor       INTEGER,
    min_spend_minor      INTEGER,
    expires_at           INTEGER,
    tx_id                INTEGER REFERENCES ledger_transactions(tx_id),
    message_id           INTEGER REFERENCES messages(id),
    inference_confidence REAL NOT NULL DEFAULT 1.0,
    change_seq           INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS unparsed_notifications (
    dlq_id         INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id     INTEGER NOT NULL REFERENCES messages(id),
    evidence_seq   INTEGER NOT NULL,
    parser_version TEXT NOT NULL,
    failure_reason TEXT NOT NULL,
    unknown_keys   TEXT,
    status         TEXT NOT NULL DEFAULT 'pending'
);

CREATE TABLE IF NOT EXISTS change_log (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    op          TEXT NOT NULL,
    batch_id    TEXT,
    created_at  INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_change_log_type_seq
    ON change_log (entity_type, seq);
"#;
