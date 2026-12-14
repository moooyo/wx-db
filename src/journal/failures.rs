//! Explicit owner diagnostics for correcting a staged original, never included in web queries.
use super::{Journal, ReceiptClass};
use anyhow::{ensure, Result};
use rusqlite::params;
use serde::Serialize;

#[derive(Serialize)]
pub struct FailedUpload {
    pub obligation_id: String,
    pub observation_uid: String,
    pub slot: String,
    pub hash: Option<String>,
    pub consecutive_failures: u32,
    pub next_attempt_at_ms: i64,
    pub last_error: String,
}
impl Journal {
    pub fn failed_uploads(&self, after: Option<&str>, limit: u16) -> Result<Vec<FailedUpload>> {
        ensure!((1..=500).contains(&limit), "invalid failure page size");
        let mut stmt = self.conn.prepare(
            "SELECT s.obligation_id,o.observation_uid,o.slot,o.object_sha256,
                    s.consecutive_failures,s.next_attempt_at_ms,s.last_error
             FROM journal_metadata m JOIN object_delivery_state s
                ON s.destination=m.active_destination AND s.incarnation=m.active_incarnation
             JOIN object_obligations o USING(obligation_id)
             WHERE m.singleton=1 AND s.obligation_id>?1 AND o.state='staged'
                AND NOT EXISTS(SELECT 1 FROM object_receipts r
                    WHERE r.destination=s.destination AND r.incarnation=s.incarnation
                    AND r.obligation_id=s.obligation_id AND r.receipt_class_rank>=?2)
             ORDER BY s.obligation_id LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                after.unwrap_or(""),
                ReceiptClass::ObjectVerified.rank(),
                limit
            ],
            |r| {
                Ok(FailedUpload {
                    obligation_id: r.get(0)?,
                    observation_uid: r.get(1)?,
                    slot: r.get(2)?,
                    hash: r.get(3)?,
                    consecutive_failures: r.get(4)?,
                    next_attempt_at_ms: r.get(5)?,
                    last_error: r.get(6)?,
                })
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
