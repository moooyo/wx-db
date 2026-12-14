//! A single sender coordinates receipts; ingestion remains independent.
use super::{
    load_active_destination, map_object_obligation_row, Journal, ObjectObligation, ReceiptClass,
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, OptionalExtension};
use std::fs::File;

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
    /// repeatedly when no deliverable content has changed.
    pub fn has_outbound_work(&self, uid: &str, incarnation: &str) -> Result<bool> {
        self.check_destination(uid, incarnation)?;
        let facts: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM observations o WHERE o.retained=1 AND o.rejected=0
             AND NOT EXISTS(SELECT 1 FROM receipts r WHERE r.observation_uid=o.observation_uid
                 AND r.destination=?1 AND r.incarnation=?2))",
            params![uid, incarnation],
            |r| r.get(0),
        )?;
        Ok(facts || self.next_upload(uid, incarnation)?.is_some())
    }

    /// Do not offer bytes until the corresponding immutable attachment fact is accepted.
    pub(crate) fn next_upload(
        &self,
        uid: &str,
        incarnation: &str,
    ) -> Result<Option<ObjectObligation>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT o.obligation_id, o.observation_uid, o.slot, o.object_sha256, o.byte_len,
                    o.state, o.reason, o.created_at_ms, o.updated_at_ms
             FROM object_obligations o WHERE o.state='staged'
             AND EXISTS (SELECT 1 FROM receipts f WHERE f.destination=?1 AND f.incarnation=?2
                         AND f.observation_uid=o.observation_uid)
             AND NOT EXISTS (SELECT 1 FROM object_receipts r WHERE r.destination=?1 AND r.incarnation=?2
                         AND r.obligation_id=o.obligation_id AND r.receipt_class_rank>=?3)
             ORDER BY o.created_at_ms,o.obligation_id LIMIT 1")?;
        Ok(stmt
            .query_row(
                params![uid, incarnation, ReceiptClass::ObjectVerified.rank()],
                map_object_obligation_row,
            )
            .optional()?)
    }
}
