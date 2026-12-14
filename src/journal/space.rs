//! Producer capacity is separate from the receiver's budget. Receipts remove
//! pending work, not retained bytes. No operation here grants reclamation.
use super::{schema::now_unix_ms, Journal, SpaceBudget};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{io, os::unix::fs::MetadataExt, path::Path};

const MIB: u64 = 1024 * 1024;
const MEDIA_MARGIN: u64 = 128 * MIB;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    pub facts: Limit,
    pub objects: Limit,
    pub physical_reserve_bytes: u64,
    pub journal_available_bytes: Option<u64>,
    pub staging_available_bytes: Option<u64>,
    /// Space for new writes, after the reserve, active staging and minimum DB overhead.
    pub journal_headroom_bytes: Option<u64>,
    pub staging_headroom_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limit {
    pub remaining_bytes: u64,
    /// Ten percent or less left, inclusive of exhaustion.
    pub low: bool,
    /// Full windows only. Estimates apply to the logical limit, not the filesystem.
    pub growth: Vec<Growth>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Growth {
    pub days: u64,
    pub retained_additions_bytes: u64,
    pub estimated_remaining_days: Option<u64>,
}

impl Limit {
    fn new(limit: u64, used: u64) -> Self {
        let remaining_bytes = limit.saturating_sub(used);
        Self {
            remaining_bytes,
            low: remaining_bytes <= limit / 10,
            growth: Vec::new(),
        }
    }
    fn window(&mut self, days: u64, bytes: u64) {
        let estimate = (self.remaining_bytes as u128 * days as u128)
            .checked_div(bytes as u128)
            .and_then(|days| u64::try_from(days).ok());
        self.growth.push(Growth {
            days,
            retained_additions_bytes: bytes,
            estimated_remaining_days: estimate,
        });
    }
}

/// Reserve room for receipts even when a small logical cap is configured.
fn floor(metadata_reserve: u64) -> u64 {
    metadata_reserve.max(crate::capacity::DEFAULT_RESERVE)
}

fn pending_write(db: &Connection) -> Result<u64> {
    // Conservative during a concurrent write: some of its bytes may already
    // be charged to available space. Never trust an unsealed file's length.
    Ok(db.query_row(
        "SELECT coalesce(sum(bytes),0) FROM stage_intents WHERE ready=0",
        [],
        |r| r.get(0),
    )?)
}

fn require(available: u64, reserve: u64, bytes: u64) -> Result<()> {
    if available < reserve || available - reserve < bytes {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "producer physical space low; capture or staging deferred",
        )
        .into());
    }
    Ok(())
}

/// Check the current persisted policy under the capture writer fence, not a
/// possibly stale value from when the process opened this journal.
pub(super) fn admit_capture(db: &Connection, dir: &Path, payload: u64) -> Result<()> {
    let reserve = db.query_row(
        "SELECT metadata_reserve_bytes FROM journal_metadata",
        [],
        |r| r.get(0),
    )?;
    let work = MIB.saturating_add(payload.saturating_mul(4));
    let mut in_flight = pending_write(db)?;
    if in_flight > 0 && dir.metadata()?.dev() != dir.join(super::STAGED_DIR_NAME).metadata()?.dev()
    {
        in_flight = 0;
    }
    require(
        fs4::available_space(dir)?,
        floor(reserve),
        work.saturating_add(in_flight),
    )
}

pub(super) fn admit_stage(
    dir: &Path,
    staged: &Path,
    metadata_reserve: u64,
    additional: u64,
) -> Result<()> {
    let reserve = floor(metadata_reserve);
    require(fs4::available_space(dir)?, reserve, MIB)?;
    if additional > 0 {
        let db_cost = if dir.metadata()?.dev() == staged.metadata()?.dev() {
            MIB
        } else {
            0
        };
        require(
            fs4::available_space(staged)?,
            reserve.saturating_add(MEDIA_MARGIN),
            additional.saturating_add(db_cost),
        )?;
    }
    Ok(())
}

impl Journal {
    /// Patch only explicitly supplied limits. A concurrent capture or stage
    /// reservation must fit even if a different process changed the policy.
    pub fn update_space_budget(
        &mut self,
        facts: Option<u64>,
        objects: Option<u64>,
        reserve: Option<u64>,
    ) -> Result<SpaceBudget> {
        ensure!(
            facts.is_some() || objects.is_some() || reserve.is_some(),
            "specify at least one producer budget"
        );
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (budget, retained, staged): (_, u64, u64) = tx.query_row(
            "SELECT coalesce(?1,max_fact_bytes), coalesce(?2,max_object_bytes),
                    coalesce(?3,metadata_reserve_bytes), retained_payload_bytes, staged_bytes
               FROM journal_metadata WHERE singleton=1",
            params![facts, objects, reserve],
            |r| {
                let budget = SpaceBudget {
                    max_fact_bytes: r.get(0)?,
                    max_object_bytes: r.get(1)?,
                    metadata_reserve_bytes: r.get(2)?,
                };
                Ok((budget, r.get(3)?, r.get(4)?))
            },
        )?;
        ensure!(
            budget.max_fact_bytes >= budget.metadata_reserve_bytes
                && budget.effective_fact_payload_limit() >= retained,
            "fact budget below retained payloads and metadata reserve"
        );
        ensure!(
            budget.max_object_bytes >= staged.saturating_add(reserved_objects(&tx)?),
            "object budget below staged or reserved bytes"
        );
        tx.execute(
            "UPDATE journal_metadata SET max_fact_bytes=?,max_object_bytes=?,
                    metadata_reserve_bytes=? WHERE singleton=1",
            params![
                budget.max_fact_bytes,
                budget.max_object_bytes,
                budget.metadata_reserve_bytes
            ],
        )?;
        tx.commit()?;
        self.space_budget = budget;
        Ok(budget)
    }

    pub(super) fn capacity(
        &self,
        budget: SpaceBudget,
        retained: u64,
        staged: u64,
        reserved: u64,
        forecast: bool,
    ) -> Result<Capacity> {
        let mut facts = Limit::new(budget.effective_fact_payload_limit(), retained);
        let mut objects = Limit::new(budget.max_object_bytes, staged.saturating_add(reserved));
        if forecast {
            self.forecast(&mut facts, &mut objects)?;
        }
        let reserve = floor(budget.metadata_reserve_bytes);
        let active = pending_write(&self.conn)?;
        let available = fs4::available_space(&self.dir).ok();
        let stage = match self.staged_dir.symlink_metadata() {
            Ok(m) if m.is_dir() => Some(self.staged_dir.as_path()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some(self.dir.as_path()),
            _ => None,
        };
        let shared =
            stage.and_then(|p| Some(p.metadata().ok()?.dev() == self.dir.metadata().ok()?.dev()));
        let stage_available = stage.and_then(|p| fs4::available_space(p).ok());
        let journal_headroom = available.map(|n| {
            n.saturating_sub(reserve)
                .saturating_sub(MIB)
                .saturating_sub(if shared == Some(false) { 0 } else { active })
        });
        let staging_headroom = stage_available.zip(shared).map(|(n, same)| {
            n.saturating_sub(reserve)
                .saturating_sub(MEDIA_MARGIN)
                .saturating_sub(if same { MIB } else { 0 })
                .saturating_sub(active)
        });
        Ok(Capacity {
            facts,
            objects,
            physical_reserve_bytes: reserve,
            journal_available_bytes: available,
            staging_available_bytes: stage_available,
            journal_headroom_bytes: journal_headroom,
            staging_headroom_bytes: staging_headroom,
        })
    }

    // This explicit report scans retained history only. First active staging
    // time per hash avoids treating new placements as new physical growth.
    fn forecast(&self, facts: &mut Limit, objects: &mut Limit) -> Result<()> {
        let now = now_unix_ms();
        let created: i64 =
            self.conn
                .query_row("SELECT created_at_ms FROM journal_metadata", [], |r| {
                    r.get(0)
                })?;
        if created <= 0 || created > now - 7 * DAY_MS {
            return Ok(());
        }
        let windows = |sql: &str, limit: &mut Limit| -> Result<()> {
            let (short, long, future): (u64, u64, bool) = self.conn.query_row(
                sql,
                params![now - 7 * DAY_MS, now - 30 * DAY_MS, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if !future {
                limit.window(7, short);
                if created <= now - 30 * DAY_MS {
                    limit.window(30, long);
                }
            }
            Ok(())
        };
        windows(
            "SELECT coalesce(sum(byte_len) FILTER(WHERE created_at_ms>?1),0),
                    coalesce(sum(byte_len) FILTER(WHERE created_at_ms>?2),0),
                    coalesce(max(created_at_ms>?3 OR created_at_ms<=0),0)
               FROM payloads",
            facts,
        )?;
        windows(
            "SELECT coalesce(sum(bytes) FILTER(WHERE first_ms>?1),0),
                    coalesce(sum(bytes) FILTER(WHERE first_ms>?2),0),
                    coalesce(max(last_ms>?3 OR first_ms<=0),0)
               FROM (SELECT min(updated_at_ms) first_ms, max(updated_at_ms) last_ms,
                            max(byte_len) bytes FROM object_obligations
                      WHERE state='staged' GROUP BY object_sha256)",
            objects,
        )
    }
}

pub(super) fn reserved_objects(db: &Connection) -> Result<u64> {
    db.query_row("SELECT coalesce(sum(bytes),0) FROM stage_intents t WHERE NOT EXISTS(SELECT 1 FROM object_obligations o WHERE o.state='staged' AND o.object_sha256=t.hash)", [], |r|r.get(0)).context("reading producer staging reservations")
}
