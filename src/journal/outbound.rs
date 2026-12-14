//! A single sender coordinates receipts; ingestion remains independent.
use super::{
    load_active_destination, map_object_obligation_row,
    schema::now_unix_ms,
    types::{ObjectRetryState, OutboundPlan},
    Journal, ObjectObligation, ReceiptClass,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::fs::File;

pub const OBJECT_RETRY_BASE_MS: i64 = 2_000;
pub const OBJECT_RETRY_MAX_MS: i64 = 300_000;
const MAX_ERROR_BYTES: usize = 256;

/// Bounded exponential retry backoff for failing staged object deliveries.
pub fn object_backoff_ms(consecutive_failures: u32) -> i64 {
    let shift = consecutive_failures.saturating_sub(1).min(20);
    OBJECT_RETRY_BASE_MS
        .saturating_mul(1_i64 << shift)
        .min(OBJECT_RETRY_MAX_MS)
}

fn sanitize_error(error: &str) -> String {
    let cleaned: String = error
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "staged object delivery failed".into();
    }
    let mut end = trimmed.len().min(MAX_ERROR_BYTES);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_string()
}

pub(super) fn object_retry_counts(
    conn: &Connection,
    uid: &str,
    incarnation: &str,
    now_ms: i64,
) -> Result<(usize, usize, Option<i64>)> {
    let (failed, waiting, next_retry): (i64, i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*),
                COALESCE(SUM(CASE WHEN s.next_attempt_at_ms > ?4 THEN 1 ELSE 0 END), 0),
                MIN(CASE WHEN s.next_attempt_at_ms > ?4 THEN s.next_attempt_at_ms END)
           FROM object_delivery_state s
           JOIN object_obligations o ON o.obligation_id = s.obligation_id
          WHERE s.destination = ?1
            AND s.incarnation = ?2
            AND s.consecutive_failures > 0
            AND o.state = 'staged'
            AND NOT EXISTS (
                SELECT 1 FROM object_receipts r
                 WHERE r.destination = ?1
                   AND r.incarnation = ?2
                   AND r.obligation_id = o.obligation_id
                   AND r.receipt_class_rank >= ?3
            )",
        params![
            uid,
            incarnation,
            ReceiptClass::ObjectVerified.rank(),
            now_ms
        ],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok((
        usize::try_from(failed).unwrap_or(0),
        usize::try_from(waiting).unwrap_or(0),
        next_retry,
    ))
}

impl Journal {
    pub fn sender_lock(&self) -> Result<File> {
        crate::archive::lock(self.dir()).context("another sender owns this journal")
    }

    pub(crate) fn check_destination(&self, uid: &str, incarnation: &str) -> Result<()> {
        let (target, active) = load_active_destination(&self.conn)?;
        ensure!(
            (target.is_none() && active.is_none())
                || (target.as_deref() == Some(uid) && active.as_deref() == Some(incarnation)),
            "journal is bound to another destination or incarnation; review and reoffer explicitly"
        );
        Ok(())
    }

    /// Changes made by other connections, e.g. a concurrent capture command.
    pub fn capture_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// A following sender can wait locally instead of opening a remote process
    /// repeatedly when no deliverable content is ready right now.
    pub fn has_outbound_work(&self, uid: &str, incarnation: &str) -> Result<bool> {
        Ok(self.outbound_plan(uid, incarnation)?.has_ready_work())
    }

    /// Summarizes immediately ready facts/objects and deferred retry state for `(uid, incarnation)`.
    pub fn outbound_plan(&self, uid: &str, incarnation: &str) -> Result<OutboundPlan> {
        self.outbound_plan_at(uid, incarnation, now_unix_ms())
    }

    /// Deterministic-clock variant of [`Self::outbound_plan`].
    pub fn outbound_plan_at(
        &self,
        uid: &str,
        incarnation: &str,
        now_ms: i64,
    ) -> Result<OutboundPlan> {
        self.check_destination(uid, incarnation)?;
        let pending_facts: bool = self.conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                  FROM live_pending w
                  CROSS JOIN observations o ON o.observation_uid = w.observation_uid
                 WHERE o.retained = 1
                   AND o.rejected = 0
                   AND NOT EXISTS (
                       SELECT 1 FROM receipts r
                        WHERE r.observation_uid = o.observation_uid
                          AND r.destination = ?1
                          AND r.incarnation = ?2
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM observations prev
                        WHERE prev.generation = o.generation
                          AND prev.relation = o.relation
                          AND prev.local_key = o.local_key
                          AND prev.record_seq < o.record_seq
                          AND prev.rejected = 1
                   )
            )",
            params![uid, incarnation],
            |r| r.get(0),
        )?;
        let ready_object = self.next_upload_at(uid, incarnation, now_ms)?.is_some();
        let (failed_objects, waiting_objects, next_retry_at_ms) =
            object_retry_counts(&self.conn, uid, incarnation, now_ms)?;
        Ok(OutboundPlan {
            pending_facts,
            ready_object,
            failed_objects,
            waiting_objects,
            next_retry_at_ms,
        })
    }

    /// Counts observations currently quarantined by permanent delivery rejections.
    pub fn unresolved_rejection_count(&self) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM observations WHERE rejected = 1",
            [],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Do not offer bytes until the corresponding immutable attachment fact is accepted.
    /// Due retries compete fairly by scheduled retry time against obligation creation time
    /// so neither healthy backlog nor repaired retries starve under continuous arrivals.
    pub fn next_upload_at(
        &self,
        uid: &str,
        incarnation: &str,
        now_ms: i64,
    ) -> Result<Option<ObjectObligation>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.obligation_id, o.observation_uid, o.slot, o.object_sha256, o.byte_len,
                    o.state, o.reason, o.created_at_ms, o.updated_at_ms
               FROM object_obligations o
               JOIN observations obs
                 ON obs.observation_uid = o.observation_uid
               LEFT JOIN object_delivery_state s
                 ON s.destination = ?1
                AND s.incarnation = ?2
                AND s.obligation_id = o.obligation_id
              WHERE o.state = 'staged'
                AND EXISTS (
                    SELECT 1 FROM receipts f
                     WHERE f.destination = ?1
                       AND f.incarnation = ?2
                       AND f.observation_uid = o.observation_uid
                )
                AND NOT EXISTS (
                    SELECT 1 FROM object_receipts r
                     WHERE r.destination = ?1
                       AND r.incarnation = ?2
                       AND r.obligation_id = o.obligation_id
                       AND r.receipt_class_rank >= ?3
                )
                AND (s.next_attempt_at_ms IS NULL OR s.next_attempt_at_ms <= ?4)
              ORDER BY COALESCE(s.next_attempt_at_ms, o.created_at_ms) ASC,
                       o.created_at_ms ASC,
                       obs.producer_seq ASC,
                       o.obligation_id ASC
              LIMIT 1",
        )?;
        Ok(stmt
            .query_row(
                params![
                    uid,
                    incarnation,
                    ReceiptClass::ObjectVerified.rank(),
                    now_ms
                ],
                map_object_obligation_row,
            )
            .optional()?)
    }

    /// Persists a failed staged-object delivery attempt with bounded exponential backoff,
    /// scoped strictly to `(uid, incarnation)` without acknowledging or deleting data.
    pub fn record_object_failure_at(
        &mut self,
        uid: &str,
        incarnation: &str,
        obligation_id: &str,
        error: &str,
        now_ms: i64,
    ) -> Result<ObjectRetryState> {
        self.check_destination(uid, incarnation)?;
        let message = sanitize_error(error);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prev: Option<i64> = tx
            .query_row(
                "SELECT consecutive_failures
                   FROM object_delivery_state
                  WHERE destination = ?1 AND incarnation = ?2 AND obligation_id = ?3",
                params![uid, incarnation, obligation_id],
                |r| r.get(0),
            )
            .optional()?;
        let failures = u32::try_from(prev.unwrap_or(0))
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        let next_attempt_at_ms = now_ms.saturating_add(object_backoff_ms(failures));
        tx.execute(
            "INSERT INTO object_delivery_state (
                destination, incarnation, obligation_id, consecutive_failures,
                next_attempt_at_ms, last_attempt_at_ms, last_error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(destination, incarnation, obligation_id) DO UPDATE SET
                consecutive_failures = excluded.consecutive_failures,
                next_attempt_at_ms = excluded.next_attempt_at_ms,
                last_attempt_at_ms = excluded.last_attempt_at_ms,
                last_error = excluded.last_error",
            params![
                uid,
                incarnation,
                obligation_id,
                i64::from(failures),
                next_attempt_at_ms,
                now_ms,
                message,
            ],
        )?;
        tx.commit()?;
        Ok(ObjectRetryState {
            destination: uid.to_string(),
            incarnation: incarnation.to_string(),
            obligation_id: obligation_id.to_string(),
            consecutive_failures: failures,
            next_attempt_at_ms,
            last_attempt_at_ms: now_ms,
            last_error: message,
        })
    }

    /// Reads the persisted retry state for one obligation at a specific `(uid, incarnation)`.
    pub fn object_retry_state(
        &self,
        uid: &str,
        incarnation: &str,
        obligation_id: &str,
    ) -> Result<Option<ObjectRetryState>> {
        let row = self
            .conn
            .query_row(
                "SELECT consecutive_failures, next_attempt_at_ms, last_attempt_at_ms, last_error
                   FROM object_delivery_state
                  WHERE destination = ?1 AND incarnation = ?2 AND obligation_id = ?3",
                params![uid, incarnation, obligation_id],
                |r| {
                    let failures: i64 = r.get(0)?;
                    Ok(ObjectRetryState {
                        destination: uid.to_string(),
                        incarnation: incarnation.to_string(),
                        obligation_id: obligation_id.to_string(),
                        consecutive_failures: u32::try_from(failures).unwrap_or(u32::MAX),
                        next_attempt_at_ms: r.get(1)?,
                        last_attempt_at_ms: r.get(2)?,
                        last_error: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Verifies whether a staged obligation's local metadata, attachment binding (when retained),
    /// and staged file bytes are intact so sender errors can be distinguished from transport drops.
    pub(crate) fn diagnose_staged_obligation(
        &self,
        item: &ObjectObligation,
        max_object_bytes: u64,
    ) -> Result<()> {
        ensure!(
            item.byte_len <= max_object_bytes,
            "object exceeds delivery limit"
        );
        let hash = item
            .object_sha256
            .as_deref()
            .context("missing content address")?;
        crate::model::validate_hash(hash)?;
        self.verify_staged_for_audit(hash, item.byte_len)?;

        type ObsRow = (String, String, String, i64, i64, i64, Option<Vec<u8>>);
        let row: Option<ObsRow> = self
            .conn
            .query_row(
                "SELECT o.generation, o.relation, o.local_key, o.record_seq,
                        o.observed_at_ms, o.retained, p.bytes
                   FROM observations o
                   LEFT JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.observation_uid = ?1",
                params![item.observation_uid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((
            generation,
            relation,
            local_key,
            record_seq,
            observed_at_ms,
            retained,
            bytes,
        )) = row
        {
            if retained != 0 {
                let raw = bytes.context("missing retained payload for staged obligation")?;
                let payload: serde_json::Value = serde_json::from_slice(&raw)?;
                let fact = crate::Fact {
                    uid: item.observation_uid.clone(),
                    account: self.account().to_string(),
                    producer: self.producer().to_string(),
                    generation,
                    stream: relation,
                    record: local_key,
                    version: record_seq,
                    observed: observed_at_ms,
                    payload,
                };
                ensure!(
                    matches!(
                        crate::model::Claim::parse(&fact)?,
                        crate::model::Claim::Attachment(d)
                            if d.hash == hash && d.slot == item.slot
                    ),
                    "attachment binding mismatch"
                );
            }
        }
        Ok(())
    }
}
