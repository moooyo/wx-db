//! A single sender coordinates receipts; ingestion remains independent.
mod coverage;
use super::{
    load_active_destination, map_object_obligation_row,
    schema::now_unix_ms,
    types::{ObjectRetryState, OutboundPlan},
    Journal, ObjectObligation,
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
    let (active_dest, active_inc) = load_active_destination(conn)?;
    if active_dest.as_deref() != Some(uid) || active_inc.as_deref() != Some(incarnation) {
        return Ok((0, 0, None));
    }
    let failed: i64 = conn.query_row(
        "SELECT COUNT(*) FROM live_uploads WHERE failed = 1",
        [],
        |r| r.get(0),
    )?;
    if failed == 0 {
        return Ok((0, 0, None));
    }
    let (waiting, next_retry): (i64, Option<i64>) = conn.query_row(
        "SELECT COUNT(*), MIN(next_attempt_at_ms)
           FROM live_uploads
          WHERE failed = 1
            AND next_attempt_at_ms > ?1",
        params![now_ms],
        |r| Ok((r.get(0)?, r.get(1)?)),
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
                          AND r.receipt_class = 'fact_received'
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
        let (active_dest, active_inc) = load_active_destination(&self.conn)?;
        let ready_object = if active_dest.as_deref() == Some(uid)
            && active_inc.as_deref() == Some(incarnation)
        {
            self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM live_uploads WHERE fact_ready = 1 AND failed = 0
                ) OR EXISTS(
                    SELECT 1 FROM live_uploads WHERE fact_ready = 1 AND failed = 1 AND ready_at_ms <= ?1
                )",
                params![now_ms],
                |r| r.get(0),
            )?
        } else {
            false
        };
        let (failed_objects, waiting_objects, next_retry_at_ms) =
            object_retry_counts(&self.conn, uid, incarnation, now_ms)?;
        Ok(OutboundPlan {
            pending_coverage: self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM live_coverage)",
                [],
                |r| r.get(0),
            )?,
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
    /// Non-failed obligations stay immediately eligible even under clock skew; due retries
    /// compete fairly by scheduled ready time so neither healthy backlog nor repaired retries
    /// starve under continuous arrivals.
    pub fn next_upload_at(
        &self,
        uid: &str,
        incarnation: &str,
        now_ms: i64,
    ) -> Result<Option<ObjectObligation>> {
        self.check_destination(uid, incarnation)?;
        let (active_dest, active_inc) = load_active_destination(&self.conn)?;
        if active_dest.as_deref() != Some(uid) || active_inc.as_deref() != Some(incarnation) {
            return Ok(None);
        }
        type Candidate = (i64, i64, i64, i64, String);
        let ready = self
            .conn
            .prepare_cached(
                "SELECT ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id
                   FROM live_uploads
                  WHERE fact_ready = 1
                    AND failed = 0
                  ORDER BY ready_at_ms ASC,
                           turn_seq ASC,
                           created_at_ms ASC,
                           producer_seq ASC,
                           obligation_id ASC
                  LIMIT 1",
            )?
            .query_row([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let retry: Option<Candidate> = self
            .conn
            .prepare_cached(
                "SELECT ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id
                   FROM live_uploads
                  WHERE fact_ready = 1
                    AND failed = 1
                    AND ready_at_ms <= ?1
                  ORDER BY ready_at_ms ASC,
                           turn_seq ASC,
                           created_at_ms ASC,
                           producer_seq ASC,
                           obligation_id ASC
                  LIMIT 1",
            )?
            .query_row(params![now_ms], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .optional()?;
        let winner = match (ready, retry) {
            (Some(a), Some(b)) => Some(if a <= b { a.4 } else { b.4 }),
            (Some(a), None) => Some(a.4),
            (None, Some(b)) => Some(b.4),
            (None, None) => None,
        };
        let Some(obligation_id) = winner else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT obligation_id, observation_uid, slot, object_sha256,
                    expected_byte_len, byte_len, state, reason,
                    created_at_ms, updated_at_ms
               FROM object_obligations
              WHERE obligation_id = ?1",
        )?;
        Ok(stmt
            .query_row(params![obligation_id], map_object_obligation_row)
            .optional()?)
    }

    /// Rotates an active staged obligation after verified partial progress so multi-chunk
    /// uploads share bandwidth fairly without delaying ready work or deleting staged bytes.
    pub fn rotate_upload(
        &mut self,
        uid: &str,
        incarnation: &str,
        obligation_id: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.check_destination(uid, incarnation)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (target, active) = load_active_destination(&tx)?;
        ensure!(
            target.as_deref() == Some(uid) && active.as_deref() == Some(incarnation),
            "cannot rotate upload for unbound or non-active destination ({uid}, {incarnation})"
        );
        let ready: Option<i64> = tx
            .query_row(
                "SELECT fact_ready FROM live_uploads WHERE obligation_id = ?1",
                params![obligation_id],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            ready == Some(1),
            "cannot rotate upload `{obligation_id}`: obligation is not ready for active destination"
        );
        tx.execute(
            "DELETE FROM object_delivery_state
              WHERE destination = ?1 AND incarnation = ?2 AND obligation_id = ?3",
            params![uid, incarnation, obligation_id],
        )?;
        tx.execute(
            "UPDATE live_uploads
                SET ready_at_ms = ?1,
                    turn_seq = (SELECT COALESCE(MAX(turn_seq), 0) + 1 FROM live_uploads)
              WHERE obligation_id = ?2",
            params![now_ms, obligation_id],
        )?;
        tx.commit()?;
        Ok(())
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
        let byte_len = item
            .measured_byte_len
            .context("no measured length for staged object")?;
        ensure!(
            byte_len <= max_object_bytes,
            "object exceeds delivery limit"
        );
        let hash = item
            .object_sha256
            .as_deref()
            .context("missing content address")?;
        crate::model::validate_hash(hash)?;
        self.verify_staged_for_audit(hash, byte_len)?;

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
                    crate::vault::transfer_key(&fact, Some(&item.slot), byte_len)?.1 == hash,
                    "resource binding mismatch"
                );
            }
        }
        Ok(())
    }
}
