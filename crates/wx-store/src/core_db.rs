use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;
use wx_core::{EvidenceEventKind, RawMessageEnvelope, PAY_PARSER_VERSION};

use crate::error::StoreError;
use crate::evidence::{configure_native_sqlite, now_unix, EvidenceStore};
use crate::layout::set_file_mode_0600;
use crate::migrations::CORE_SCHEMA_V1;

/// Summary returned after projecting a batch of events from `evidence.db` into `core.db`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProjectionSummary {
    pub events_processed: usize,
    pub messages_inserted: usize,
    pub messages_revised: usize,
    pub last_evidence_seq: i64,
}

/// Diagnostic snapshot returned by `wx-db doctor`.
#[derive(Debug, Clone)]
pub struct CoreDoctorReport {
    pub integrity_ok: bool,
    pub db_epoch: String,
    pub account_wxid: String,
    pub last_evidence_seq: i64,
    pub message_count: i64,
    pub session_count: i64,
    pub change_log_latest_seq: i64,
    pub pending_dlq_count: i64,
}

/// Native SQLite handle for `core.db` (warm canonical state).
pub struct CoreStore {
    conn: Connection,
}

impl CoreStore {
    pub fn open(path: &Path, account_wxid: &str) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        configure_native_sqlite(&conn)?;
        conn.execute_batch(CORE_SCHEMA_V1)?;
        conn.execute(
            "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![now_unix()],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO projection_state
             (singleton, db_epoch, account_wxid, parser_version, last_evidence_seq)
             VALUES (1, ?1, ?2, ?3, 0)",
            params![Uuid::new_v4().to_string(), account_wxid, PAY_PARSER_VERSION],
        )?;
        set_file_mode_0600(path)?;
        Ok(Self { conn })
    }

    pub fn last_evidence_seq(&self) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT last_evidence_seq FROM projection_state WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?)
    }

    /// Unidirectional, single-DB-atomic projection from `evidence.db` into `core.db`.
    ///
    /// Never relies on cross-DB 2PC: if the process crashes at any point, re-running
    /// this method resumes cleanly from `projection_state.last_evidence_seq`.
    pub fn project_from_evidence(
        &mut self,
        evidence: &EvidenceStore,
        batch_limit: usize,
    ) -> Result<ProjectionSummary, StoreError> {
        let start_seq = self.last_evidence_seq()?;
        let records = evidence.read_events_after(start_seq, batch_limit)?;
        if records.is_empty() {
            return Ok(ProjectionSummary {
                last_evidence_seq: start_seq,
                ..Default::default()
            });
        }

        let tx = self.conn.transaction()?;
        let mut summary = ProjectionSummary {
            last_evidence_seq: start_seq,
            ..Default::default()
        };

        for rec in &records {
            match rec.event_kind {
                EvidenceEventKind::WxMsg => {
                    let env: RawMessageEnvelope = serde_json::from_slice(&rec.payload)?;
                    let (inserted, revised) = project_wx_message(&tx, rec.seq, rec.observed_at, &env)?;
                    if inserted {
                        summary.messages_inserted += 1;
                    }
                    if revised {
                        summary.messages_revised += 1;
                    }
                }
                EvidenceEventKind::CsvRow
                | EvidenceEventKind::UserOverride
                | EvidenceEventKind::MediaEnrichment
                | EvidenceEventKind::ContactSnapshot => {
                    // Handled in Phase 1–3 projectors while still advancing causal watermark cleanly.
                }
            }
            summary.events_processed += 1;
            summary.last_evidence_seq = rec.seq;
        }

        tx.execute(
            "UPDATE projection_state SET last_evidence_seq = ?1 WHERE singleton = 1",
            params![summary.last_evidence_seq],
        )?;
        tx.commit()?;
        Ok(summary)
    }

    pub fn doctor_report(&self) -> Result<CoreDoctorReport, StoreError> {
        let integrity: String = self
            .conn
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        let (db_epoch, account_wxid, last_evidence_seq): (String, String, i64) = self
            .conn
            .query_row(
                "SELECT db_epoch, account_wxid, last_evidence_seq FROM projection_state WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let message_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        let session_count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        let change_log_latest_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM change_log",
            [],
            |r| r.get(0),
        )?;
        let pending_dlq_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM unparsed_notifications WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;

        Ok(CoreDoctorReport {
            integrity_ok: integrity.eq_ignore_ascii_case("ok"),
            db_epoch,
            account_wxid,
            last_evidence_seq,
            message_count,
            session_count,
            change_log_latest_seq,
            pending_dlq_count,
        })
    }
}

fn project_wx_message(
    tx: &rusqlite::Transaction<'_>,
    evidence_seq: i64,
    observed_at: i64,
    env: &RawMessageEnvelope,
) -> Result<(bool, bool), StoreError> {
    let canonical_key = env.canonical_key();
    let content_hash = env.content_hash();
    let (msg_type, sub_type) = env.split_type();
    let is_recall = msg_type == 10002 && env.raw_content.contains("revokemsg");

    let existing: Option<(i64, String, Option<i64>)> = tx
        .query_row(
            "SELECT id, content_hash, revoked_at FROM messages WHERE canonical_key = ?1",
            params![canonical_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    if let Some((msg_id, old_hash, old_revoked)) = existing {
        if old_hash == content_hash {
            return Ok((false, false));
        }

        let revision_kind = if is_recall { "revoked" } else { "edited" };
        let change_seq = append_change(tx, "message", &msg_id.to_string(), "upsert", observed_at)?;

        if is_recall {
            // Preserve the pre-recall display_text while marking revoked_at.
            let revoked_ts = old_revoked.unwrap_or(observed_at);
            tx.execute(
                "UPDATE messages
                 SET revoked_at = ?1,
                     revision_count = revision_count + 1,
                     latest_evidence_seq = ?2,
                     content_hash = ?3,
                     change_seq = ?4
                 WHERE id = ?5",
                params![revoked_ts, evidence_seq, content_hash, change_seq, msg_id],
            )?;
        } else {
            tx.execute(
                "UPDATE messages
                 SET display_text = ?1,
                     revision_count = revision_count + 1,
                     latest_evidence_seq = ?2,
                     content_hash = ?3,
                     change_seq = ?4
                 WHERE id = ?5",
                params![env.raw_content, evidence_seq, content_hash, change_seq, msg_id],
            )?;
        }

        tx.execute(
            "INSERT INTO message_revisions (message_id, evidence_seq, revision_kind, snapshot_text, observed_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![msg_id, evidence_seq, revision_kind, env.raw_content, observed_at],
        )?;
        return Ok((false, true));
    }

    let change_seq = append_change(tx, "message", &canonical_key, "upsert", observed_at)?;
    tx.execute(
        "INSERT INTO messages (
            talker, canonical_key, server_id, sort_seq, create_time,
            sender, direction, msg_type, sub_type, display_text,
            latest_evidence_seq, content_hash, revoked_at, change_seq
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            env.talker,
            canonical_key,
            env.server_id,
            env.sort_seq,
            env.create_time,
            env.sender,
            env.direction.as_str(),
            msg_type as i64,
            sub_type as i64,
            env.raw_content,
            evidence_seq,
            content_hash,
            is_recall.then_some(observed_at),
            change_seq,
        ],
    )?;
    let msg_id = tx.last_insert_rowid();

    tx.execute(
        "UPDATE change_log SET entity_id = ?1 WHERE seq = ?2",
        params![msg_id.to_string(), change_seq],
    )?;

    tx.execute(
        "INSERT INTO message_revisions (message_id, evidence_seq, revision_kind, snapshot_text, observed_at)
         VALUES (?1, ?2, 'initial', ?3, ?4)",
        params![msg_id, evidence_seq, env.raw_content, observed_at],
    )?;

    tx.execute(
        "INSERT INTO sessions (talker, last_message_id, last_message_at, message_count)
         VALUES (?1, ?2, ?3, 1)
         ON CONFLICT (talker) DO UPDATE SET
           message_count = sessions.message_count + 1,
           last_message_id = CASE WHEN excluded.last_message_at >= sessions.last_message_at THEN excluded.last_message_id ELSE sessions.last_message_id END,
           last_message_at = MAX(sessions.last_message_at, excluded.last_message_at)",
        params![env.talker, msg_id, env.create_time],
    )?;

    Ok((true, false))
}

fn append_change(
    tx: &rusqlite::Transaction<'_>,
    entity_type: &str,
    entity_id: &str,
    op: &str,
    created_at: i64,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO change_log (entity_type, entity_id, op, batch_id, created_at)
         VALUES (?1, ?2, ?3, NULL, ?4)",
        params![entity_type, entity_id, op, created_at],
    )?;
    Ok(tx.last_insert_rowid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::NewEvidenceEvent;
    use wx_core::MessageDirection;

    fn sample_msg(server_id: i64, local_type: i64, text: &str) -> RawMessageEnvelope {
        RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: 1,
            talker: "wxid_friend".into(),
            server_id,
            sort_seq: 1700000000_000,
            create_time: 1700000000,
            local_type,
            sender: "wxid_friend".into(),
            direction: MessageDirection::In,
            status: 3,
            raw_content: text.into(),
            packed_info_hex: None,
        }
    }

    #[test]
    fn unidirectional_projection_is_idempotent_and_preserves_recalled_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        let original = sample_msg(9001, 1, "meeting moved to 3pm");
        let ev1 = NewEvidenceEvent {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: original.evidence_natural_key(),
            source_device: Some("mac-1".into()),
            observed_at: 1700000001,
            raw_payload: serde_json::to_vec(&original).unwrap(),
        };

        // Append twice — second must be ignored.
        let (ins1, _) = ev_store.append_events(&[ev1.clone(), ev1]).unwrap();
        assert_eq!(ins1, 1);

        let sum1 = core_store.project_from_evidence(&ev_store, 100).unwrap();
        assert_eq!(sum1.messages_inserted, 1);
        assert_eq!(sum1.messages_revised, 0);

        // Now sender recalls the message (same server_id, different content + type 10002 revokemsg).
        let recalled = sample_msg(9001, 10002, "<sysmsg type=\"revokemsg\">recalled</sysmsg>");
        let ev2 = NewEvidenceEvent {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: recalled.evidence_natural_key(),
            source_device: Some("mac-1".into()),
            observed_at: 1700000050,
            raw_payload: serde_json::to_vec(&recalled).unwrap(),
        };
        let (ins2, _) = ev_store.append_events(&[ev2]).unwrap();
        assert_eq!(ins2, 1);

        let sum2 = core_store.project_from_evidence(&ev_store, 100).unwrap();
        assert_eq!(sum2.messages_inserted, 0);
        assert_eq!(sum2.messages_revised, 1);

        // Verify original display_text was preserved while revoked_at is populated.
        let (display_text, revoked_at, rev_count): (String, Option<i64>, i64) = core_store
            .conn
            .query_row(
                "SELECT display_text, revoked_at, revision_count FROM messages WHERE server_id = 9001",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(display_text, "meeting moved to 3pm");
        assert_eq!(revoked_at, Some(1700000050));
        assert_eq!(rev_count, 2);

        let report = core_store.doctor_report().unwrap();
        assert!(report.integrity_ok);
        assert_eq!(report.message_count, 1);
        assert_eq!(report.session_count, 1);
    }
}
