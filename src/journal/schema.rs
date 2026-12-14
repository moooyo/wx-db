//! SQLite schema, format validation, pragmas and deterministic identity helpers for the producer journal.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use super::types::{CapturePolicy, SpaceBudget};

pub const JOURNAL_FORMAT_ID: &str = "wx-db-v2-journal";
pub const JOURNAL_FORMAT_VERSION: i64 = 6;
pub const JOURNAL_DB_FILENAME: &str = "journal.db";
pub const STAGED_DIR_NAME: &str = "staged";

const REQUIRED_TABLES: &[&str] = &[
    "journal_metadata",
    "source_generations",
    "payloads",
    "observations",
    "live_pending",
    "record_heads",
    "delivery_leases",
    "destinations",
    "destination_incarnations",
    "receipts",
    "delivery_rejections",
    "unrecoverable_gaps",
    "capture_batches",
    "coverage_ranges",
    "live_coverage",
    "coverage_outcomes",
    "extraction_cursors",
    "stage_intents",
    "object_obligations",
    "object_obligation_events",
    "object_receipts",
    "object_delivery_state",
    "live_uploads",
];

const REQUIRED_TRIGGERS: &[&str] = &[
    "payload_charge",
    "payload_release",
    "staged_charge",
    "staged_charge_update",
    "staged_release",
    "object_obligation_transition_guard",
    "obligation_created",
    "obligation_changed",
    "obligation_event_update",
    "obligation_event_delete",
    "object_receipt_guard",
    "pending_charge",
    "pending_release",
    "pending_capture",
    "pending_receipt",
    "pending_state",
    "pending_rebind",
    "coverage_capture",
    "coverage_finished",
    "coverage_requeue",
    "coverage_rebind",
    "upload_stage_insert",
    "upload_stage_update",
    "upload_unstage",
    "upload_fact_receipt",
    "upload_object_receipt",
    "upload_failure_insert",
    "upload_failure_update",
    "upload_failure_clear",
    "upload_rebind",
];

const SCHEMA_DDL: &str = r#"
CREATE TABLE journal_metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    format_id TEXT NOT NULL,
    format_version INTEGER NOT NULL,
    account_uid TEXT NOT NULL,
    producer_uid TEXT NOT NULL,
    next_producer_seq INTEGER NOT NULL CHECK (next_producer_seq >= 1),
    active_destination TEXT,
    active_incarnation TEXT,
    max_fact_bytes INTEGER NOT NULL CHECK (max_fact_bytes >= 0),
    max_object_bytes INTEGER NOT NULL CHECK (max_object_bytes >= 0),
    metadata_reserve_bytes INTEGER NOT NULL CHECK (metadata_reserve_bytes >= 0),
    excluded_relations_json TEXT NOT NULL,
    retained_payload_bytes INTEGER NOT NULL DEFAULT 0 CHECK(retained_payload_bytes >= 0),
    staged_bytes INTEGER NOT NULL DEFAULT 0 CHECK(staged_bytes >= 0),
    pending_count INTEGER NOT NULL DEFAULT 0 CHECK(pending_count >= 0),
    pending_bytes INTEGER NOT NULL DEFAULT 0 CHECK(pending_bytes >= 0),
    created_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE source_generations (
    generation TEXT PRIMARY KEY,
    source_namespace TEXT NOT NULL,
    predecessor TEXT,
    continuity_reason TEXT NOT NULL,
    provisional INTEGER NOT NULL CHECK (provisional IN (0, 1)),
    schema_version TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    FOREIGN KEY (predecessor) REFERENCES source_generations(generation)
) STRICT;

CREATE TABLE payloads (
    payload_sha256 TEXT PRIMARY KEY,
    bytes BLOB NOT NULL,
    byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
    created_at_ms INTEGER NOT NULL
) STRICT;

-- Charge exact content once. Admission uses the persisted budget even if
-- another process changed it after this journal handle was opened.
CREATE TRIGGER payload_charge AFTER INSERT ON payloads BEGIN
    UPDATE journal_metadata SET retained_payload_bytes=retained_payload_bytes+NEW.byte_len;
    SELECT RAISE(ABORT,'fact space budget exceeded') FROM journal_metadata
        WHERE retained_payload_bytes > max(0,max_fact_bytes-metadata_reserve_bytes);
END;
CREATE TRIGGER payload_release AFTER DELETE ON payloads BEGIN
    UPDATE journal_metadata SET retained_payload_bytes=retained_payload_bytes-OLD.byte_len;
END;

CREATE TABLE observations (
    observation_uid TEXT PRIMARY KEY,
    producer_seq INTEGER NOT NULL UNIQUE CHECK (producer_seq >= 1),
    prior_uid TEXT,
    record_uid TEXT NOT NULL,
    generation TEXT NOT NULL,
    relation TEXT NOT NULL,
    local_key TEXT NOT NULL,
    record_seq INTEGER NOT NULL CHECK (record_seq >= 1),
    payload_sha256 TEXT NOT NULL,
    payload_len INTEGER NOT NULL CHECK (payload_len >= 0),
    observed_at_ms INTEGER NOT NULL,
    retained INTEGER NOT NULL CHECK (retained IN (0, 1)),
    rejected INTEGER NOT NULL CHECK (rejected IN (0, 1)),
    attempts INTEGER NOT NULL CHECK (attempts >= 0),
    FOREIGN KEY (generation) REFERENCES source_generations(generation),
    FOREIGN KEY (prior_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE INDEX idx_observations_record_seq
    ON observations(generation, relation, local_key, record_seq);
CREATE INDEX idx_observations_pending
    ON observations(retained, rejected, producer_seq);
CREATE INDEX rejected_predecessors
    ON observations(generation,relation,local_key,record_seq) WHERE rejected=1;
CREATE INDEX idx_observations_payload_retained
    ON observations(payload_sha256, retained);

CREATE TABLE record_heads (
    generation TEXT NOT NULL,
    relation TEXT NOT NULL,
    local_key TEXT NOT NULL,
    record_uid TEXT NOT NULL,
    last_observation_uid TEXT NOT NULL,
    last_payload_sha256 TEXT NOT NULL,
    record_seq INTEGER NOT NULL CHECK (record_seq >= 1),
    first_seen_at_ms INTEGER NOT NULL,
    last_seen_at_ms INTEGER NOT NULL,
    PRIMARY KEY (generation, relation, local_key),
    FOREIGN KEY (generation) REFERENCES source_generations(generation),
    FOREIGN KEY (last_observation_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE INDEX idx_record_heads_gen_rel
    ON record_heads(generation, relation, first_seen_at_ms, local_key);

CREATE TABLE delivery_leases (
    observation_uid TEXT PRIMARY KEY,
    lease_id TEXT NOT NULL,
    claimed_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    FOREIGN KEY (observation_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE INDEX idx_delivery_leases_lease_id ON delivery_leases(lease_id);
CREATE INDEX idx_delivery_leases_expires ON delivery_leases(expires_at_ms);

CREATE TABLE destinations (
    destination TEXT PRIMARY KEY,
    active_incarnation TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE destination_incarnations (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    predecessor_incarnation TEXT,
    activated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (destination, incarnation),
    FOREIGN KEY (destination) REFERENCES destinations(destination)
) STRICT;

CREATE TABLE receipts (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    observation_uid TEXT NOT NULL,
    receipt_class TEXT NOT NULL CHECK (receipt_class = 'fact_received'),
    acked_at_ms INTEGER NOT NULL,
    PRIMARY KEY (destination, incarnation, observation_uid, receipt_class),
    FOREIGN KEY (destination, incarnation) REFERENCES destination_incarnations(destination, incarnation),
    FOREIGN KEY (observation_uid) REFERENCES observations(observation_uid)
) STRICT;

-- Active destination only. Blocked successors remain obligations, not receipts.
CREATE TABLE live_pending (
    producer_seq INTEGER PRIMARY KEY,
    observation_uid TEXT UNIQUE NOT NULL REFERENCES observations(observation_uid),
    payload_len INTEGER NOT NULL,
    observed_at_ms INTEGER NOT NULL
) STRICT;
CREATE INDEX pending_age ON live_pending(observed_at_ms);
CREATE TRIGGER pending_charge AFTER INSERT ON live_pending BEGIN
    UPDATE journal_metadata SET pending_count=pending_count+1,pending_bytes=pending_bytes+NEW.payload_len;
END;
CREATE TRIGGER pending_release AFTER DELETE ON live_pending BEGIN
    UPDATE journal_metadata SET pending_count=pending_count-1,pending_bytes=pending_bytes-OLD.payload_len;
END;
CREATE TRIGGER pending_capture AFTER INSERT ON observations WHEN NEW.retained=1 AND NEW.rejected=0 BEGIN
    INSERT INTO live_pending VALUES(NEW.producer_seq,NEW.observation_uid,NEW.payload_len,NEW.observed_at_ms);
END;
CREATE TRIGGER pending_state AFTER UPDATE OF rejected,retained ON observations
WHEN OLD.rejected<>NEW.rejected OR OLD.retained<>NEW.retained BEGIN
    DELETE FROM live_pending WHERE producer_seq=OLD.producer_seq;
    INSERT INTO live_pending SELECT NEW.producer_seq,NEW.observation_uid,NEW.payload_len,NEW.observed_at_ms
        FROM journal_metadata m WHERE NEW.retained=1 AND NEW.rejected=0 AND NOT EXISTS (
            SELECT 1 FROM receipts r WHERE r.destination=m.active_destination
                AND r.incarnation=m.active_incarnation
                AND r.observation_uid=NEW.observation_uid
                AND r.receipt_class='fact_received'
        );
END;
CREATE TRIGGER pending_receipt AFTER INSERT ON receipts
WHEN NEW.receipt_class='fact_received' AND EXISTS (
    SELECT 1 FROM journal_metadata WHERE active_destination=NEW.destination AND active_incarnation=NEW.incarnation
) BEGIN
    DELETE FROM live_pending WHERE observation_uid=NEW.observation_uid;
END;
-- The first binding has no earlier receipts. Only reoffers need to scan history.
CREATE TRIGGER pending_rebind AFTER UPDATE OF active_destination,active_incarnation ON journal_metadata
WHEN OLD.active_destination IS NOT NULL AND (OLD.active_destination IS NOT NEW.active_destination
    OR OLD.active_incarnation IS NOT NEW.active_incarnation) BEGIN
    DELETE FROM live_pending;
    INSERT INTO live_pending SELECT producer_seq,observation_uid,payload_len,observed_at_ms
        FROM observations o WHERE retained=1 AND rejected=0 AND NOT EXISTS (
            SELECT 1 FROM receipts r WHERE r.destination=NEW.active_destination
                AND r.incarnation=NEW.active_incarnation
                AND r.observation_uid=o.observation_uid
                AND r.receipt_class='fact_received'
        );
END;

CREATE TABLE delivery_rejections (
    observation_uid TEXT PRIMARY KEY,
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    code TEXT NOT NULL,
    message TEXT NOT NULL,
    permanent INTEGER NOT NULL CHECK (permanent IN (0, 1)),
    rejected_at_ms INTEGER NOT NULL,
    FOREIGN KEY (observation_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE TABLE unrecoverable_gaps (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    observation_uid TEXT NOT NULL,
    previous_incarnation TEXT NOT NULL,
    detected_at_ms INTEGER NOT NULL,
    PRIMARY KEY (destination, incarnation, observation_uid),
    FOREIGN KEY (destination, incarnation) REFERENCES destination_incarnations(destination, incarnation),
    FOREIGN KEY (observation_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE TABLE capture_batches (
    batch_id INTEGER PRIMARY KEY AUTOINCREMENT,
    generation TEXT NOT NULL,
    relation TEXT NOT NULL,
    scanned_count INTEGER NOT NULL CHECK (scanned_count >= 0),
    mutated_count INTEGER NOT NULL CHECK (mutated_count >= 0),
    excluded_count INTEGER NOT NULL CHECK (excluded_count >= 0),
    cursor_value TEXT,
    coverage_state TEXT NOT NULL,
    diagnostics TEXT,
    recorded_at_ms INTEGER NOT NULL,
    FOREIGN KEY (generation) REFERENCES source_generations(generation)
) STRICT;

CREATE TABLE coverage_ranges (
    range_id INTEGER PRIMARY KEY AUTOINCREMENT,
    batch_id INTEGER,
    generation TEXT NOT NULL,
    relation TEXT NOT NULL,
    range_start TEXT NOT NULL,
    range_end TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('complete', 'partial', 'failed', 'excluded')),
    scanned_count INTEGER NOT NULL CHECK (scanned_count >= 0),
    mutated_count INTEGER NOT NULL CHECK (mutated_count >= 0),
    policy_version TEXT NOT NULL,
    diagnostics TEXT,
    recorded_at_ms INTEGER NOT NULL,
    FOREIGN KEY (batch_id) REFERENCES capture_batches(batch_id),
    FOREIGN KEY (generation) REFERENCES source_generations(generation)
) STRICT;

CREATE INDEX idx_coverage_ranges_gen_rel
    ON coverage_ranges(generation, relation, range_id);
CREATE INDEX idx_coverage_exact_range
    ON coverage_ranges(generation, relation, range_start, range_end, range_id);

-- Declarations have exact target-specific receipts and refusals, independently
-- of observations. Rebinding reoffers every range not settled on that instance.
CREATE TABLE live_coverage (
    range_id INTEGER PRIMARY KEY REFERENCES coverage_ranges(range_id)
) STRICT;
CREATE TABLE coverage_outcomes (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    range_id INTEGER NOT NULL REFERENCES coverage_ranges(range_id),
    uid TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK (outcome IN ('received','uid_conflict','version_conflict')),
    recorded_at_ms INTEGER NOT NULL,
    PRIMARY KEY(destination,incarnation,range_id),
    UNIQUE(destination,incarnation,uid),
    FOREIGN KEY(destination,incarnation) REFERENCES destination_incarnations(destination,incarnation)
) STRICT, WITHOUT ROWID;
CREATE INDEX coverage_refusals ON coverage_outcomes(destination,incarnation,range_id) WHERE outcome<>'received';
CREATE TRIGGER coverage_capture AFTER INSERT ON coverage_ranges BEGIN
    INSERT INTO live_coverage VALUES(NEW.range_id);
END;
CREATE TRIGGER coverage_finished AFTER INSERT ON coverage_outcomes
WHEN EXISTS (SELECT 1 FROM journal_metadata WHERE active_destination=NEW.destination AND active_incarnation=NEW.incarnation) BEGIN
    DELETE FROM live_coverage WHERE range_id=NEW.range_id;
END;
CREATE TRIGGER coverage_requeue AFTER DELETE ON coverage_outcomes
WHEN EXISTS (SELECT 1 FROM journal_metadata WHERE active_destination=OLD.destination AND active_incarnation=OLD.incarnation) BEGIN
    INSERT INTO live_coverage VALUES(OLD.range_id);
END;
CREATE TRIGGER coverage_rebind AFTER UPDATE OF active_destination,active_incarnation ON journal_metadata
WHEN OLD.active_destination IS NOT NULL AND (OLD.active_destination IS NOT NEW.active_destination
    OR OLD.active_incarnation IS NOT NEW.active_incarnation) BEGIN
    DELETE FROM live_coverage;
    INSERT INTO live_coverage SELECT range_id FROM coverage_ranges c WHERE NOT EXISTS (
        SELECT 1 FROM coverage_outcomes o WHERE o.destination=NEW.active_destination
            AND o.incarnation=NEW.active_incarnation AND o.range_id=c.range_id
    );
END;

CREATE TABLE extraction_cursors (
    generation TEXT NOT NULL,
    relation TEXT NOT NULL,
    cursor_value TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (generation, relation),
    FOREIGN KEY (generation) REFERENCES source_generations(generation)
) STRICT;

CREATE TABLE object_obligations (
    obligation_id TEXT PRIMARY KEY,
    observation_uid TEXT NOT NULL,
    slot TEXT NOT NULL,
    object_sha256 TEXT CHECK (
        object_sha256 IS NULL OR (
            length(object_sha256) = 64
            AND NOT (object_sha256 GLOB '*[^0-9a-f]*')
        )
    ),
    expected_byte_len INTEGER CHECK (expected_byte_len IS NULL OR expected_byte_len >= 0),
    byte_len INTEGER CHECK (byte_len IS NULL OR byte_len >= 0),
    state TEXT NOT NULL CHECK (state IN ('staged', 'missing', 'reclaimed')),
    reason TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    UNIQUE (observation_uid, slot),
    CHECK (
        (state = 'missing' AND byte_len IS NULL)
        OR
        (state IN ('staged', 'reclaimed') AND object_sha256 IS NOT NULL AND byte_len IS NOT NULL)
    ),
    CHECK (
        expected_byte_len IS NULL OR byte_len IS NULL OR expected_byte_len = byte_len
    ),
    FOREIGN KEY (observation_uid) REFERENCES observations(observation_uid)
) STRICT;

CREATE INDEX idx_object_obligations_sha
    ON object_obligations(object_sha256, state);
CREATE INDEX idx_pending_upload_order
    ON object_obligations(created_at_ms, obligation_id) WHERE state='staged';

CREATE TRIGGER object_obligation_transition_guard BEFORE UPDATE ON object_obligations
BEGIN
    SELECT RAISE(ABORT, 'cannot move object obligation')
     WHERE NEW.obligation_id <> OLD.obligation_id OR NEW.observation_uid <> OLD.observation_uid OR NEW.slot <> OLD.slot;
    SELECT RAISE(ABORT, 'cannot regress staged or reclaimed obligation to missing')
     WHERE OLD.state IN ('staged', 'reclaimed') AND NEW.state = 'missing';
    SELECT RAISE(ABORT, 'cannot change staged object identity')
     WHERE OLD.state IN ('staged', 'reclaimed')
       AND (NEW.object_sha256 IS NOT OLD.object_sha256 OR NEW.byte_len IS NOT OLD.byte_len);
    SELECT RAISE(ABORT, 'cannot satisfy missing obligation with contradictory expected digest')
     WHERE OLD.state = 'missing'
       AND OLD.object_sha256 IS NOT NULL
       AND NEW.object_sha256 IS NOT OLD.object_sha256;
    SELECT RAISE(ABORT, 'cannot change missing obligation expected length to contradictory value')
     WHERE OLD.state = 'missing'
       AND OLD.expected_byte_len IS NOT NULL
       AND NEW.expected_byte_len IS NOT OLD.expected_byte_len;
END;

-- Multiple bindings share one physical staged file. A charge is created
-- on the first live reference (whether inserted or transitioned from missing)
-- and released on the last reclamation.
CREATE TRIGGER staged_charge AFTER INSERT ON object_obligations
WHEN NEW.state='staged' AND NOT EXISTS (
    SELECT 1 FROM object_obligations WHERE object_sha256=NEW.object_sha256
        AND state='staged' AND obligation_id<>NEW.obligation_id
) BEGIN
    UPDATE journal_metadata SET staged_bytes=staged_bytes+NEW.byte_len;
    SELECT RAISE(ABORT,'object space budget exceeded') FROM journal_metadata
        WHERE staged_bytes > max_object_bytes;
END;
CREATE TRIGGER staged_charge_update AFTER UPDATE OF state ON object_obligations
WHEN OLD.state<>'staged' AND NEW.state='staged' AND NOT EXISTS (
    SELECT 1 FROM object_obligations WHERE object_sha256=NEW.object_sha256
        AND state='staged' AND obligation_id<>NEW.obligation_id
) BEGIN
    UPDATE journal_metadata SET staged_bytes=staged_bytes+NEW.byte_len;
    SELECT RAISE(ABORT,'object space budget exceeded') FROM journal_metadata
        WHERE staged_bytes > max_object_bytes;
END;
CREATE TRIGGER staged_release AFTER UPDATE OF state ON object_obligations
WHEN OLD.state='staged' AND NEW.state<>'staged' AND NOT EXISTS (
    SELECT 1 FROM object_obligations WHERE object_sha256=OLD.object_sha256 AND state='staged'
) BEGIN
    UPDATE journal_metadata SET staged_bytes=staged_bytes-OLD.byte_len;
END;

CREATE TABLE object_obligation_events (
    event_id INTEGER PRIMARY KEY AUTOINCREMENT,
    obligation_id TEXT NOT NULL,
    event_kind TEXT NOT NULL CHECK (event_kind IN ('declared_missing', 'staged', 'reclaimed')),
    object_sha256 TEXT CHECK (
        object_sha256 IS NULL OR (
            length(object_sha256) = 64
            AND NOT (object_sha256 GLOB '*[^0-9a-f]*')
        )
    ),
    expected_byte_len INTEGER CHECK (expected_byte_len IS NULL OR expected_byte_len >= 0),
    byte_len INTEGER CHECK (byte_len IS NULL OR byte_len >= 0),
    reason TEXT,
    recorded_at_ms INTEGER NOT NULL,
    FOREIGN KEY (obligation_id) REFERENCES object_obligations(obligation_id)
) STRICT;

CREATE INDEX idx_object_obligation_events_oid
    ON object_obligation_events(obligation_id, event_id);

CREATE TRIGGER obligation_event_update BEFORE UPDATE ON object_obligation_events BEGIN
    SELECT RAISE(ABORT, 'immutable obligation event');
END;
CREATE TRIGGER obligation_event_delete BEFORE DELETE ON object_obligation_events BEGIN
    SELECT RAISE(ABORT, 'immutable obligation event');
END;
CREATE TRIGGER obligation_created AFTER INSERT ON object_obligations
BEGIN
    INSERT INTO object_obligation_events (obligation_id, event_kind, object_sha256,
        expected_byte_len, byte_len, reason, recorded_at_ms)
    VALUES (NEW.obligation_id, CASE NEW.state WHEN 'missing' THEN 'declared_missing' ELSE NEW.state END,
        NEW.object_sha256, NEW.expected_byte_len, NEW.byte_len, NEW.reason, NEW.updated_at_ms);
END;
CREATE TRIGGER obligation_changed AFTER UPDATE ON object_obligations
WHEN OLD.state <> NEW.state OR OLD.object_sha256 IS NOT NEW.object_sha256
  OR OLD.expected_byte_len IS NOT NEW.expected_byte_len OR OLD.reason IS NOT NEW.reason
BEGIN
    INSERT INTO object_obligation_events (obligation_id, event_kind, object_sha256,
        expected_byte_len, byte_len, reason, recorded_at_ms)
    VALUES (NEW.obligation_id, CASE NEW.state WHEN 'missing' THEN 'declared_missing' ELSE NEW.state END,
        NEW.object_sha256, NEW.expected_byte_len, NEW.byte_len, NEW.reason, NEW.updated_at_ms);
END;

CREATE TABLE object_receipts (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    obligation_id TEXT NOT NULL,
    receipt_class TEXT NOT NULL CHECK (receipt_class = 'object_verified'),
    acked_at_ms INTEGER NOT NULL,
    PRIMARY KEY (destination, incarnation, obligation_id, receipt_class),
    FOREIGN KEY (destination, incarnation) REFERENCES destination_incarnations(destination, incarnation),
    FOREIGN KEY (obligation_id) REFERENCES object_obligations(obligation_id)
) STRICT;

CREATE TRIGGER object_receipt_guard BEFORE INSERT ON object_receipts
BEGIN
    SELECT RAISE(ABORT, 'cannot record object receipt for missing or unstaged obligation')
     WHERE EXISTS (
        SELECT 1 FROM object_obligations o
         WHERE o.obligation_id = NEW.obligation_id
           AND (o.state <> 'staged' OR o.object_sha256 IS NULL OR o.byte_len IS NULL)
     );
END;

CREATE TABLE object_delivery_state (
    destination TEXT NOT NULL,
    incarnation TEXT NOT NULL,
    obligation_id TEXT NOT NULL,
    consecutive_failures INTEGER NOT NULL CHECK (consecutive_failures >= 1),
    next_attempt_at_ms INTEGER NOT NULL,
    last_attempt_at_ms INTEGER NOT NULL,
    last_error TEXT NOT NULL,
    PRIMARY KEY (destination, incarnation, obligation_id),
    FOREIGN KEY (destination, incarnation) REFERENCES destination_incarnations(destination, incarnation),
    FOREIGN KEY (obligation_id) REFERENCES object_obligations(obligation_id)
) STRICT;

CREATE INDEX idx_object_delivery_state_due
    ON object_delivery_state(destination, incarnation, next_attempt_at_ms, obligation_id);

-- Active destination only: unverified staged obligations, their fact-receipt prerequisite,
-- retry backoff state, and fair-rotation schedule.
CREATE TABLE live_uploads (
    obligation_id TEXT PRIMARY KEY REFERENCES object_obligations(obligation_id),
    observation_uid TEXT NOT NULL REFERENCES observations(observation_uid),
    producer_seq INTEGER NOT NULL CHECK (producer_seq >= 1),
    created_at_ms INTEGER NOT NULL,
    fact_ready INTEGER NOT NULL CHECK (fact_ready IN (0, 1)),
    failed INTEGER NOT NULL DEFAULT 0 CHECK (failed IN (0, 1)),
    next_attempt_at_ms INTEGER,
    ready_at_ms INTEGER NOT NULL,
    turn_seq INTEGER NOT NULL DEFAULT 0 CHECK (turn_seq >= 0),
    CHECK (
        (failed = 0 AND next_attempt_at_ms IS NULL)
        OR
        (failed = 1 AND next_attempt_at_ms IS NOT NULL)
    )
) STRICT;

CREATE INDEX idx_live_uploads_ready
    ON live_uploads(ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id)
    WHERE fact_ready = 1 AND failed = 0;
CREATE INDEX idx_live_uploads_due_retry
    ON live_uploads(ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id)
    WHERE fact_ready = 1 AND failed = 1;
CREATE INDEX idx_live_uploads_obs
    ON live_uploads(observation_uid);
CREATE INDEX idx_live_uploads_failed
    ON live_uploads(next_attempt_at_ms, obligation_id)
    WHERE failed = 1;
CREATE INDEX idx_live_uploads_failed_id
    ON live_uploads(obligation_id)
    WHERE failed = 1;
CREATE INDEX idx_live_uploads_turn
    ON live_uploads(turn_seq);

CREATE TRIGGER upload_stage_insert AFTER INSERT ON object_obligations
WHEN NEW.state = 'staged'
BEGIN
    INSERT INTO live_uploads (
        obligation_id, observation_uid, producer_seq, created_at_ms,
        fact_ready, failed, next_attempt_at_ms, ready_at_ms, turn_seq
    )
    SELECT NEW.obligation_id,
           NEW.observation_uid,
           obs.producer_seq,
           NEW.created_at_ms,
           EXISTS (
               SELECT 1 FROM journal_metadata m
               JOIN receipts f
                 ON f.destination = m.active_destination
                AND f.incarnation = m.active_incarnation
                AND f.observation_uid = NEW.observation_uid
                AND f.receipt_class = 'fact_received'
              WHERE m.singleton = 1
           ),
           0,
           NULL,
           NEW.created_at_ms,
           0
      FROM observations obs
     WHERE obs.observation_uid = NEW.observation_uid;
END;

CREATE TRIGGER upload_stage_update AFTER UPDATE OF state ON object_obligations
WHEN OLD.state <> 'staged' AND NEW.state = 'staged'
 AND NOT EXISTS (
     SELECT 1 FROM journal_metadata m
     JOIN object_receipts r
       ON r.destination = m.active_destination
      AND r.incarnation = m.active_incarnation
      AND r.obligation_id = NEW.obligation_id
      AND r.receipt_class = 'object_verified'
    WHERE m.singleton = 1
 )
BEGIN
    INSERT INTO live_uploads (
        obligation_id, observation_uid, producer_seq, created_at_ms,
        fact_ready, failed, next_attempt_at_ms, ready_at_ms, turn_seq
    )
    SELECT NEW.obligation_id,
           NEW.observation_uid,
           obs.producer_seq,
           NEW.created_at_ms,
           EXISTS (
               SELECT 1 FROM journal_metadata m
               JOIN receipts f
                 ON f.destination = m.active_destination
                AND f.incarnation = m.active_incarnation
                AND f.observation_uid = NEW.observation_uid
                AND f.receipt_class = 'fact_received'
              WHERE m.singleton = 1
           ),
           CASE WHEN s.obligation_id IS NOT NULL THEN 1 ELSE 0 END,
           s.next_attempt_at_ms,
           COALESCE(s.next_attempt_at_ms, NEW.created_at_ms),
           0
      FROM observations obs
      LEFT JOIN journal_metadata m ON m.singleton = 1
      LEFT JOIN object_delivery_state s
        ON s.destination = m.active_destination
       AND s.incarnation = m.active_incarnation
       AND s.obligation_id = NEW.obligation_id
     WHERE obs.observation_uid = NEW.observation_uid;
END;

CREATE TRIGGER upload_unstage AFTER UPDATE OF state ON object_obligations
WHEN OLD.state = 'staged' AND NEW.state <> 'staged'
BEGIN
    DELETE FROM live_uploads WHERE obligation_id = OLD.obligation_id;
END;

CREATE TRIGGER upload_fact_receipt AFTER INSERT ON receipts
WHEN NEW.receipt_class = 'fact_received'
 AND EXISTS (
     SELECT 1 FROM journal_metadata
      WHERE singleton = 1
        AND active_destination = NEW.destination
        AND active_incarnation = NEW.incarnation
 )
BEGIN
    UPDATE live_uploads
       SET fact_ready = 1
     WHERE observation_uid = NEW.observation_uid
       AND fact_ready = 0;
END;

CREATE TRIGGER upload_object_receipt AFTER INSERT ON object_receipts
WHEN NEW.receipt_class = 'object_verified'
 AND EXISTS (
     SELECT 1 FROM journal_metadata
      WHERE singleton = 1
        AND active_destination = NEW.destination
        AND active_incarnation = NEW.incarnation
 )
BEGIN
    DELETE FROM live_uploads WHERE obligation_id = NEW.obligation_id;
END;

CREATE TRIGGER upload_failure_insert AFTER INSERT ON object_delivery_state
WHEN EXISTS (
    SELECT 1 FROM journal_metadata
     WHERE singleton = 1
       AND active_destination = NEW.destination
       AND active_incarnation = NEW.incarnation
)
BEGIN
    UPDATE live_uploads
       SET failed = 1,
           next_attempt_at_ms = NEW.next_attempt_at_ms,
           ready_at_ms = NEW.next_attempt_at_ms,
           turn_seq = 0
     WHERE obligation_id = NEW.obligation_id;
END;

CREATE TRIGGER upload_failure_update AFTER UPDATE OF consecutive_failures, next_attempt_at_ms ON object_delivery_state
WHEN EXISTS (
    SELECT 1 FROM journal_metadata
     WHERE singleton = 1
       AND active_destination = NEW.destination
       AND active_incarnation = NEW.incarnation
)
BEGIN
    UPDATE live_uploads
       SET failed = 1,
           next_attempt_at_ms = NEW.next_attempt_at_ms,
           ready_at_ms = NEW.next_attempt_at_ms,
           turn_seq = 0
     WHERE obligation_id = NEW.obligation_id;
END;

CREATE TRIGGER upload_failure_clear AFTER DELETE ON object_delivery_state
WHEN EXISTS (
    SELECT 1 FROM journal_metadata
     WHERE singleton = 1
       AND active_destination = OLD.destination
       AND active_incarnation = OLD.incarnation
)
BEGIN
    UPDATE live_uploads
       SET failed = 0,
           next_attempt_at_ms = NULL,
           ready_at_ms = created_at_ms
     WHERE obligation_id = OLD.obligation_id;
END;

-- The first binding has no earlier receipts. Only reoffers need to scan staged obligations.
CREATE TRIGGER upload_rebind AFTER UPDATE OF active_destination, active_incarnation ON journal_metadata
WHEN OLD.active_destination IS NOT NULL
 AND (OLD.active_destination IS NOT NEW.active_destination
      OR OLD.active_incarnation IS NOT NEW.active_incarnation)
BEGIN
    DELETE FROM live_uploads;
    INSERT INTO live_uploads (
        obligation_id, observation_uid, producer_seq, created_at_ms,
        fact_ready, failed, next_attempt_at_ms, ready_at_ms, turn_seq
    )
    SELECT o.obligation_id,
           o.observation_uid,
           obs.producer_seq,
           o.created_at_ms,
           EXISTS (
               SELECT 1 FROM receipts f
                WHERE f.destination = NEW.active_destination
                  AND f.incarnation = NEW.active_incarnation
                  AND f.observation_uid = o.observation_uid
                  AND f.receipt_class = 'fact_received'
           ),
           CASE WHEN s.obligation_id IS NOT NULL THEN 1 ELSE 0 END,
           s.next_attempt_at_ms,
           COALESCE(s.next_attempt_at_ms, o.created_at_ms),
           0
      FROM object_obligations o
      JOIN observations obs ON obs.observation_uid = o.observation_uid
      LEFT JOIN object_delivery_state s
        ON s.destination = NEW.active_destination
       AND s.incarnation = NEW.active_incarnation
       AND s.obligation_id = o.obligation_id
     WHERE o.state = 'staged'
       AND NOT EXISTS (
           SELECT 1 FROM object_receipts r
            WHERE r.destination = NEW.active_destination
              AND r.incarnation = NEW.active_incarnation
              AND r.obligation_id = o.obligation_id
              AND r.receipt_class = 'object_verified'
       );
END;
"#;

pub struct LoadedMetadata {
    pub space_budget: SpaceBudget,
    pub capture_policy: CapturePolicy,
}

/// Validates a non-empty bounded identifier without control characters.
pub fn validate_non_empty(label: &str, value: &str) -> Result<()> {
    ensure!(
        !value.trim().is_empty(),
        "{label} must be a non-empty string"
    );
    ensure!(
        value.len() <= 512,
        "{label} exceeds 512-byte identifier limit"
    );
    ensure!(
        !value.chars().any(char::is_control),
        "{label} must not contain control characters"
    );
    Ok(())
}

/// Returns current wall-clock time in Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Computes lowercase hex SHA-256 of exact bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Derives a versioned, domain-separated, length-prefixed physical record UID scoped to an account.
pub fn derive_record_uid(
    account: &str,
    generation: &str,
    relation: &str,
    local_key: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"wx-db:v2:record_uid:v1");
    for part in [account, generation, relation, local_key] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    format!("rec_{}", &digest[..32])
}

/// Validates an existing journal database in READ-ONLY mode so unrecognized or mismatched files are never modified.
pub fn validate_existing_readonly(
    db_path: &Path,
    expected_account: &str,
    expected_producer: &str,
) -> Result<LoadedMetadata> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| {
        format!(
            "failed to open existing journal read-only at {}",
            db_path.display()
        )
    })?;

    // Check journal_metadata first so legacy format versions fail immediately with a clear error.
    let meta_present: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'journal_metadata'",
            [],
            |row| row.get(0),
        )
        .optional()
        .with_context(|| {
            format!(
                "database at {} is unreadable or unrecognized",
                db_path.display()
            )
        })?;
    ensure!(
        meta_present.is_some(),
        "refusing partial or unrecognized journal database at {}: missing table `journal_metadata`",
        db_path.display()
    );

    struct RawMetadataRow {
        format_id: String,
        format_version: i64,
        account_uid: String,
        producer_uid: String,
        max_fact_bytes: i64,
        max_object_bytes: i64,
        metadata_reserve_bytes: i64,
        excluded_relations_json: String,
    }

    let row: Option<RawMetadataRow> = conn
        .query_row(
            "SELECT format_id, format_version, account_uid, producer_uid,
                    max_fact_bytes, max_object_bytes, metadata_reserve_bytes,
                    excluded_relations_json
               FROM journal_metadata
              WHERE singleton = 1",
            [],
            |r| {
                Ok(RawMetadataRow {
                    format_id: r.get(0)?,
                    format_version: r.get(1)?,
                    account_uid: r.get(2)?,
                    producer_uid: r.get(3)?,
                    max_fact_bytes: r.get(4)?,
                    max_object_bytes: r.get(5)?,
                    metadata_reserve_bytes: r.get(6)?,
                    excluded_relations_json: r.get(7)?,
                })
            },
        )
        .optional()
        .context("failed to read journal_metadata")?;

    let RawMetadataRow {
        format_id,
        format_version,
        account_uid,
        producer_uid,
        max_fact_bytes,
        max_object_bytes,
        metadata_reserve_bytes,
        excluded_relations_json,
    } = match row {
        Some(v) => v,
        None => bail!(
            "refusing partial journal database at {}: missing metadata stamp",
            db_path.display()
        ),
    };

    ensure!(
        format_id == JOURNAL_FORMAT_ID && format_version == JOURNAL_FORMAT_VERSION,
        "refusing journal with unsupported format `{format_id}` v{format_version} (expected `{JOURNAL_FORMAT_ID}` v{JOURNAL_FORMAT_VERSION})"
    );

    // Verify every required table and enforcement trigger for the current format.
    for table in REQUIRED_TABLES {
        let present: Option<String> = conn
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
                params![table],
                |row| row.get(0),
            )
            .optional()
            .with_context(|| {
                format!(
                    "database at {} is unreadable or unrecognized",
                    db_path.display()
                )
            })?;
        ensure!(
            present.is_some(),
            "refusing partial or unrecognized journal database at {}: missing table `{table}`",
            db_path.display()
        );
    }

    for trigger in REQUIRED_TRIGGERS {
        let exists: bool = conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?)",
            )?
            .query_row([trigger], |row| row.get(0))?;
        ensure!(
            exists,
            "refusing incomplete journal: missing trigger `{trigger}`"
        );
    }
    ensure!(
        account_uid == expected_account,
        "account binding mismatch: journal belongs to `{account_uid}`, requested `{expected_account}`"
    );
    ensure!(
        producer_uid == expected_producer,
        "producer binding mismatch: journal belongs to `{producer_uid}`, requested `{expected_producer}`"
    );

    let excluded_relations: Vec<String> = serde_json::from_str(&excluded_relations_json)
        .context("corrupt excluded_relations_json in journal_metadata")?;

    Ok(LoadedMetadata {
        space_budget: SpaceBudget {
            max_fact_bytes: u64::try_from(max_fact_bytes).context("negative max_fact_bytes")?,
            max_object_bytes: u64::try_from(max_object_bytes)
                .context("negative max_object_bytes")?,
            metadata_reserve_bytes: u64::try_from(metadata_reserve_bytes)
                .context("negative metadata_reserve_bytes")?,
        },
        capture_policy: CapturePolicy { excluded_relations },
    })
}

/// Applies and verifies durability pragmas required for non-reproducible journal writes.
pub fn configure_and_verify_pragmas(conn: &Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_millis(5_000))
        .context("failed to set sqlite busy_timeout")?;

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
        .context("failed to enable WAL mode")?;
    ensure!(
        journal_mode.eq_ignore_ascii_case("wal"),
        "expected SQLite journal_mode=wal, got `{journal_mode}`"
    );

    conn.execute_batch(
        "PRAGMA synchronous = FULL;
         PRAGMA fullfsync = ON;
         PRAGMA foreign_keys = ON;",
    )
    .context("failed to set durability pragmas")?;

    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .context("failed to verify PRAGMA synchronous")?;
    ensure!(
        synchronous == 2,
        "expected SQLite synchronous=FULL (2), got {synchronous}"
    );

    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .context("failed to verify PRAGMA foreign_keys")?;
    ensure!(
        foreign_keys == 1,
        "expected SQLite foreign_keys=ON (1), got {foreign_keys}"
    );

    Ok(())
}

/// Initializes a brand-new journal schema and metadata stamp in one atomic transaction.
pub fn initialize_fresh(
    conn: &mut Connection,
    account: &str,
    producer: &str,
) -> Result<LoadedMetadata> {
    let budget = SpaceBudget::default();
    let policy = CapturePolicy::default();
    let excluded_json = serde_json::to_string(&policy.excluded_relations)?;
    let now = now_unix_ms();

    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .context("failed to start journal initialization transaction")?;

    tx.execute_batch(SCHEMA_DDL)
        .context("failed to initialize journal schema")?;
    tx.execute_batch(super::staging::INTENT_SCHEMA)?;

    tx.execute(
        "INSERT INTO journal_metadata (
            singleton, format_id, format_version, account_uid, producer_uid,
            next_producer_seq, active_destination, active_incarnation,
            max_fact_bytes, max_object_bytes, metadata_reserve_bytes,
            excluded_relations_json, created_at_ms
         ) VALUES (1, ?1, ?2, ?3, ?4, 1, NULL, NULL, ?5, ?6, ?7, ?8, ?9)",
        params![
            JOURNAL_FORMAT_ID,
            JOURNAL_FORMAT_VERSION,
            account,
            producer,
            i64::try_from(budget.max_fact_bytes)?,
            i64::try_from(budget.max_object_bytes)?,
            i64::try_from(budget.metadata_reserve_bytes)?,
            excluded_json,
            now,
        ],
    )
    .context("failed to stamp journal_metadata")?;

    tx.commit()
        .context("failed to commit journal initialization transaction")?;

    Ok(LoadedMetadata {
        space_budget: budget,
        capture_policy: policy,
    })
}
