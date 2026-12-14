//! A range declaration is neither a captured payload nor an object obligation.
use super::super::{
    bind_destination, map_coverage_row, schema::now_unix_ms, CoverageRange, Journal,
};
use anyhow::{ensure, Result};
use rusqlite::{params, TransactionBehavior};

impl Journal {
    pub fn pending_coverage_count(&self) -> Result<usize> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM live_coverage", [], |r| r.get(0))?)
    }

    pub fn rejected_coverage_count(&self) -> Result<usize> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM coverage_outcomes o JOIN journal_metadata m
            ON o.destination=m.active_destination AND o.incarnation=m.active_incarnation WHERE o.outcome<>'received'", [], |r| r.get(0))?)
    }

    pub fn coverage_rejections(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT uid FROM coverage_outcomes o JOIN journal_metadata m
            ON o.destination=m.active_destination AND o.incarnation=m.active_incarnation WHERE o.outcome<>'received' ORDER BY range_id")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Only the active target's refusal can be retried. A receipt cannot be revoked here.
    pub fn requeue_coverage(&mut self, uid: &str) -> Result<usize> {
        Ok(self.conn.execute("DELETE FROM coverage_outcomes WHERE uid=? AND outcome<>'received'
             AND (destination,incarnation)=(SELECT active_destination,active_incarnation FROM journal_metadata)", [uid])?)
    }

    pub(crate) fn coverage_identity(&self, r: &CoverageRange) -> (String, String) {
        let record =
            crate::archive::anchor(&["coverage", &r.relation, &r.range_start, &r.range_end]);
        let uid = crate::archive::anchor(&[
            "range",
            self.account(),
            self.producer(),
            &r.generation,
            &record,
            &r.range_id.to_string(),
            &r.recorded_at_ms.to_string(),
        ]);
        (record, uid)
    }

    pub(crate) fn coverage_queue_valid(&self) -> Result<bool> {
        let consistent: bool = self.conn.query_row(
            "SELECT NOT EXISTS(
            SELECT 1 FROM coverage_ranges c LEFT JOIN live_coverage l USING(range_id)
            CROSS JOIN journal_metadata m LEFT JOIN coverage_outcomes o ON o.range_id=c.range_id
                AND o.destination=m.active_destination AND o.incarnation=m.active_incarnation
            WHERE (l.range_id IS NULL)=(o.range_id IS NULL))",
            [],
            |r| r.get(0),
        )?;
        if !consistent {
            return Ok(false);
        }
        // Recheck historical outcomes too: an old target can become active again.
        let mut stmt=self.conn.prepare("SELECT c.range_id,batch_id,generation,relation,range_start,range_end,
            state,scanned_count,mutated_count,policy_version,NULL,c.recorded_at_ms,source_namespace,schema_version,o.uid
            FROM coverage_outcomes o JOIN coverage_ranges c USING(range_id)
            JOIN source_generations USING(generation)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if row.get_ref(14)?.as_str()? != self.coverage_identity(&map_coverage_row(row)?).1 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Select the active queue first; never walk delivered history or read private diagnostics.
    pub(crate) fn pending_coverage(&self, limit: usize) -> Result<Vec<CoverageRange>> {
        let mut stmt = self.conn.prepare("SELECT l.range_id,batch_id,generation,relation,range_start,range_end,
            state,scanned_count,mutated_count,policy_version,NULL,recorded_at_ms,source_namespace,schema_version
            FROM live_coverage l CROSS JOIN coverage_ranges USING(range_id)
            CROSS JOIN source_generations USING(generation) ORDER BY l.range_id LIMIT ?")?;
        let rows = stmt.query_map([limit], map_coverage_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record only the exact, correlated range outcomes from the sent frame.
    pub(crate) fn finish_coverage(
        &mut self,
        destination: &str,
        incarnation: &str,
        sent: &[(i64, String)],
        rejection: Option<(&str, &str)>,
    ) -> Result<()> {
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        bind_destination(&tx, destination, incarnation, now, false)?;
        let mut changed = 0;
        for (id, uid) in sent {
            let outcome = match rejection {
                Some((rejected, code)) if uid == rejected => code,
                Some(_) => continue,
                None => "received",
            };
            changed += tx.prepare_cached("INSERT INTO coverage_outcomes(destination,incarnation,range_id,uid,outcome,recorded_at_ms)
                SELECT ?,?,range_id,?,?,? FROM live_coverage WHERE range_id=?")?
                .execute(params![destination,incarnation,uid,outcome,now,id])?;
        }
        ensure!(
            changed > 0 && changed == if rejection.is_some() { 1 } else { sent.len() },
            "unexpected coverage outcome"
        );
        tx.commit()?;
        Ok(())
    }
}
