//! Transactional producer journal and destination receipt contract for wx-db V2 (M3).
//!
//! This module implements offline, account-scoped capture persistence, head retention,
//! bounded delivery leases, exact destination receipts with explicit gap tracking,
//! incarnation-change reconciliation, coverage recording, space budgets, and staged
//! object obligations without live source access or network transport.

pub mod schema;
pub mod types;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use uuid::Uuid;

use schema::{
    configure_and_verify_pragmas, derive_record_uid, initialize_fresh, now_unix_ms, sha256_hex,
    validate_existing_readonly, validate_non_empty, JOURNAL_DB_FILENAME, STAGED_DIR_NAME,
};

pub use types::{
    AnchorSample, AuditReport, CapturePolicy, CompactReport, ContinuityCheck, ContinuityReason,
    CoverageRange, CoverageRangeInput, CoverageState, DeliveryLease, DestinationStatus, GapItem,
    GenerationInfo, GenerationSpec, InventoryOutcome, InventoryScan, Item, JournalDiagnostics,
    ObjectObligation, ObjectState, ObservationMeta, ReceiptClass, ReceiptSummary, ReclaimReport,
    ReconcileReport, RecordHead, RejectedItem, SourceRecordInput, SpaceBudget, StagedObject,
    UnrecoverableGap,
};

/// Durable producer journal owning `journal.db` and locally staged bytes for one `(account, producer)`.
pub struct Journal {
    dir: PathBuf,
    db_path: PathBuf,
    staged_dir: PathBuf,
    account: String,
    producer: String,
    conn: Connection,
    space_budget: SpaceBudget,
    capture_policy: CapturePolicy,
}

impl Journal {
    /// Opens an existing V2 producer journal or initializes a fresh one in `dir`.
    ///
    /// Existing databases are validated read-only before opening for writes so an unknown,
    /// partial, or mismatched root (wrong format, version, account, or producer) is refused
    /// without modifying it.
    pub fn open(dir: &Path, account: &str, producer: &str) -> Result<Self> {
        crate::archive::validate_name(account)?;
        crate::archive::validate_name(producer)?;

        if dir.exists() {
            ensure!(
                dir.is_dir(),
                "journal root path is not a directory: {}",
                dir.display()
            );
        } else {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create journal directory {}", dir.display()))?;
        }

        let db_path = dir.join(JOURNAL_DB_FILENAME);
        let staged_dir = dir.join(STAGED_DIR_NAME);

        let (conn, loaded) = if db_path.exists() {
            let loaded = validate_existing_readonly(&db_path, account, producer)?;
            let conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("failed to open journal database {}", db_path.display()))?;
            configure_and_verify_pragmas(&conn)?;
            (conn, loaded)
        } else {
            for suffix in ["-wal", "-shm", "-journal"] {
                let sidecar = dir.join(format!("{JOURNAL_DB_FILENAME}{suffix}"));
                ensure!(
                    !sidecar.exists(),
                    "refusing partial journal root at {}: orphaned sidecar `{}` without `{JOURNAL_DB_FILENAME}`",
                    dir.display(),
                    sidecar.display()
                );
            }

            let mut conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("failed to create journal database {}", db_path.display()))?;

            let init_res = (|| -> Result<schema::LoadedMetadata> {
                configure_and_verify_pragmas(&conn)?;
                initialize_fresh(&mut conn, account, producer)
            })();

            match init_res {
                Ok(loaded) => (conn, loaded),
                Err(err) => {
                    drop(conn);
                    let _ = fs::remove_file(&db_path);
                    for suffix in ["-wal", "-shm", "-journal"] {
                        let _ = fs::remove_file(dir.join(format!("{JOURNAL_DB_FILENAME}{suffix}")));
                    }
                    return Err(err);
                }
            }
        };

        Ok(Self {
            dir: dir.to_path_buf(),
            db_path,
            staged_dir,
            account: account.to_string(),
            producer: producer.to_string(),
            conn,
            space_budget: loaded.space_budget,
            capture_policy: loaded.capture_policy,
        })
    }

    pub fn account(&self) -> &str {
        &self.account
    }

    pub fn producer(&self) -> &str {
        &self.producer
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn space_budget(&self) -> SpaceBudget {
        self.space_budget
    }

    pub fn capture_policy(&self) -> &CapturePolicy {
        &self.capture_policy
    }

    /// Updates and persists the separate fact/object space budgets and metadata reserve.
    pub fn set_space_budget(&mut self, budget: SpaceBudget) -> Result<()> {
        let max_fact = i64::try_from(budget.max_fact_bytes)
            .context("max_fact_bytes exceeds SQLite i64 range")?;
        let max_object = i64::try_from(budget.max_object_bytes)
            .context("max_object_bytes exceeds SQLite i64 range")?;
        let reserve = i64::try_from(budget.metadata_reserve_bytes)
            .context("metadata_reserve_bytes exceeds SQLite i64 range")?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE journal_metadata
                SET max_fact_bytes = ?1,
                    max_object_bytes = ?2,
                    metadata_reserve_bytes = ?3
              WHERE singleton = 1",
            params![max_fact, max_object, reserve],
        )?;
        tx.commit()?;
        self.space_budget = budget;
        Ok(())
    }

    /// Updates and persists the pre-persistence capture policy.
    pub fn set_capture_policy(&mut self, policy: CapturePolicy) -> Result<()> {
        let json = serde_json::to_string(&policy.excluded_relations)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE journal_metadata SET excluded_relations_json = ?1 WHERE singleton = 1",
            params![json],
        )?;
        tx.commit()?;
        self.capture_policy = policy;
        Ok(())
    }

    /// Observes a single synthetic record payload within `(generation, relation, local_key)`.
    ///
    /// Mints a durable `observation_uid` ONLY on a state transition (first observation for
    /// this record in this generation, or changed bytes compared to the retained record head).
    /// Unchanged payloads return `Ok(None)` without enqueuing duplicate deliveries.
    /// Record heads are retained even after acknowledged payloads are compacted.
    pub fn observe(
        &mut self,
        generation: &str,
        relation: &str,
        local_key: &str,
        payload: &[u8],
    ) -> Result<Option<String>> {
        validate_non_empty("generation", generation)?;
        validate_non_empty("relation", relation)?;
        validate_non_empty("local_key", local_key)?;

        if self.capture_policy.is_relation_excluded(relation) {
            return Ok(None);
        }

        let now = now_unix_ms();
        let account = self.account.clone();
        let budget = self.space_budget;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin observe transaction")?;

        ensure_generation_in_tx(
            &tx,
            generation,
            "default",
            None,
            &ContinuityReason::Initial,
            false,
            "v1",
            now,
        )?;
        let minted = observe_in_tx(
            &tx, &account, budget, generation, relation, local_key, payload, now,
        )?;

        tx.commit()
            .context("failed to commit observe transaction")?;
        Ok(minted)
    }

    /// Returns up to `limit` unacknowledged retained items ordered by `producer_seq ASC`.
    pub fn pending(&self, limit: usize) -> Result<Vec<Item>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let (active_dest, active_inc) = load_active_destination(&self.conn)?;
        query_pending_items(
            &self.conn,
            &self.account,
            &self.producer,
            active_dest.as_deref(),
            active_inc.as_deref(),
            limit,
            false,
            0,
        )
    }

    /// Returns up to `limit` items not yet acknowledged by `destination`'s active incarnation.
    pub fn pending_for(&self, destination: &str, limit: usize) -> Result<Vec<Item>> {
        validate_non_empty("destination", destination)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let inc: Option<String> = self
            .conn
            .query_row(
                "SELECT active_incarnation FROM destinations WHERE destination = ?1",
                params![destination],
                |r| r.get(0),
            )
            .optional()?;

        query_pending_items(
            &self.conn,
            &self.account,
            &self.producer,
            inc.as_deref().map(|_| destination),
            inc.as_deref(),
            limit,
            false,
            0,
        )
    }

    /// Claims a bounded batch of pending items in a short transaction and releases SQLite
    /// before any delivery I/O runs. Expired leases are automatically reclaimed.
    pub fn claim_batch(&mut self, limit: usize, lease_ms: u64) -> Result<DeliveryLease> {
        self.claim_batch_at(limit, lease_ms, now_unix_ms())
    }

    /// Deterministic-clock variant of [`Self::claim_batch`] for crash and lease-expiry testing.
    pub fn claim_batch_at(
        &mut self,
        limit: usize,
        lease_ms: u64,
        now_ms: i64,
    ) -> Result<DeliveryLease> {
        let lease_duration = i64::try_from(lease_ms).context("lease_ms exceeds i64")?;
        let expires_at_ms = now_ms.saturating_add(lease_duration);
        let lease_id = format!("lease_{}", Uuid::new_v4().simple());

        if limit == 0 {
            return Ok(DeliveryLease {
                lease_id,
                claimed_at_ms: now_ms,
                expires_at_ms,
                items: Vec::new(),
            });
        }

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin claim_batch transaction")?;

        tx.execute(
            "DELETE FROM delivery_leases WHERE expires_at_ms <= ?1",
            params![now_ms],
        )?;

        let (active_dest, active_inc) = load_active_destination(&tx)?;
        let mut items = query_pending_items(
            &tx,
            &self.account,
            &self.producer,
            active_dest.as_deref(),
            active_inc.as_deref(),
            limit,
            true,
            now_ms,
        )?;

        for item in &mut items {
            tx.execute(
                "INSERT INTO delivery_leases (observation_uid, lease_id, claimed_at_ms, expires_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![item.uid, lease_id, now_ms, expires_at_ms],
            )?;
            tx.execute(
                "UPDATE observations SET attempts = attempts + 1 WHERE observation_uid = ?1",
                params![item.uid],
            )?;
            item.attempts = item.attempts.saturating_add(1);
        }

        tx.commit()
            .context("failed to commit claim_batch transaction")?;

        Ok(DeliveryLease {
            lease_id,
            claimed_at_ms: now_ms,
            expires_at_ms,
            items,
        })
    }

    /// Explicitly releases a previously claimed lease (for example after a transient transport error).
    pub fn release_lease(&mut self, lease_id: &str) -> Result<usize> {
        validate_non_empty("lease_id", lease_id)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM delivery_leases WHERE lease_id = ?1",
            params![lease_id],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Expires all leases whose `expires_at_ms <= now_ms`.
    pub fn expire_leases(&mut self, now_ms: i64) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM delivery_leases WHERE expires_at_ms <= ?1",
            params![now_ms],
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Applies an exact `FactReceived` receipt for the listed `ids` at `(destination, incarnation)`.
    ///
    /// Only the exact UIDs provided are acknowledged; missing intermediate IDs remain pending
    /// as explicit gaps. Unknown UIDs fail the entire receipt transaction atomically.
    /// Re-acknowledging the same UIDs under the same `(destination, incarnation)` is idempotent.
    pub fn ack(&mut self, destination: &str, incarnation: &str, ids: &[String]) -> Result<()> {
        self.ack_with_class(destination, incarnation, ReceiptClass::FactReceived, ids)?;
        Ok(())
    }

    /// Applies an exact receipt at a specific [`ReceiptClass`] and returns a summary.
    pub fn ack_with_class(
        &mut self,
        destination: &str,
        incarnation: &str,
        class: ReceiptClass,
        ids: &[String],
    ) -> Result<ReceiptSummary> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin ack transaction")?;

        let (summary, _prev_inc) =
            apply_receipts_in_tx(&tx, destination, incarnation, class, ids, now)?;

        tx.commit().context("failed to commit ack transaction")?;
        Ok(summary)
    }

    /// Reconciles a destination archive after reconnection, restore, or host replacement.
    ///
    /// Detects incarnation changes, records durable receipts for `accepted_uids` already present
    /// at the destination, re-offers any retained observations missing from the destination, and
    /// records explicit unrecoverable gaps for compacted observations that were previously
    /// acknowledged but are absent from the restored cut.
    pub fn reconcile_destination(
        &mut self,
        destination: &str,
        incarnation: &str,
        accepted_uids: &[String],
    ) -> Result<ReconcileReport> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin reconcile_destination transaction")?;

        let (summary, prev_inc) = apply_receipts_in_tx(
            &tx,
            destination,
            incarnation,
            ReceiptClass::FactReceived,
            accepted_uids,
            now,
        )?;

        // Release stale leases on items that are now unacked under the new incarnation so they
        // can be immediately re-delivered without waiting for prior lease expiry.
        if summary.incarnation_changed {
            tx.execute(
                "DELETE FROM delivery_leases
                  WHERE observation_uid NOT IN (
                        SELECT observation_uid FROM receipts
                         WHERE destination = ?1 AND incarnation = ?2
                  )",
                params![destination, incarnation],
            )?;
        }

        let reoffered_uids: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT o.observation_uid
                   FROM observations o
                  WHERE o.retained = 1
                    AND o.rejected = 0
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )
                  ORDER BY o.producer_seq ASC",
            )?;
            let rows = stmt.query_map(params![destination, incarnation], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<String>>>()?
        };

        let unrecoverable_gaps = load_unrecoverable_gaps_in_tx(&tx, destination, incarnation)?;

        tx.commit()
            .context("failed to commit reconcile_destination transaction")?;

        Ok(ReconcileReport {
            destination: destination.to_string(),
            previous_incarnation: prev_inc,
            new_incarnation: incarnation.to_string(),
            incarnation_changed: summary.incarnation_changed,
            already_present_count: summary.newly_acked + summary.already_acked,
            reoffered_uids,
            unrecoverable_gaps,
        })
    }

    /// Records an explicit destination rejection for a single item without deleting it.
    ///
    /// When `permanent` is `true`, the item is parked out of normal `pending()` / `claim_batch()`
    /// pulls so unrelated records make fair progress, while remaining durable, inspectable via
    /// [`Self::rejected_items`], visible as a gap, and retryable via [`Self::requeue_rejected`].
    pub fn record_rejection(
        &mut self,
        destination: &str,
        incarnation: &str,
        uid: &str,
        code: &str,
        message: &str,
        permanent: bool,
    ) -> Result<()> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;
        validate_non_empty("uid", uid)?;
        validate_non_empty("code", code)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM observations WHERE observation_uid = ?1",
                params![uid],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(exists.is_some(), "unknown observation uid: {uid}");

        tx.execute(
            "INSERT INTO delivery_rejections (
                observation_uid, destination, incarnation, code, message, permanent, rejected_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(observation_uid) DO UPDATE SET
                destination = excluded.destination,
                incarnation = excluded.incarnation,
                code = excluded.code,
                message = excluded.message,
                permanent = excluded.permanent,
                rejected_at_ms = excluded.rejected_at_ms",
            params![
                uid,
                destination,
                incarnation,
                code,
                message,
                i64::from(permanent),
                now
            ],
        )?;

        tx.execute(
            "DELETE FROM delivery_leases WHERE observation_uid = ?1",
            params![uid],
        )?;

        if permanent {
            tx.execute(
                "UPDATE observations SET rejected = 1 WHERE observation_uid = ?1",
                params![uid],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Lists all recorded delivery rejections (permanent and transient).
    pub fn rejected_items(&self) -> Result<Vec<RejectedItem>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.observation_uid, o.producer_seq, r.destination, r.incarnation,
                    r.code, r.message, r.permanent, r.rejected_at_ms, o.attempts
               FROM delivery_rejections r
               JOIN observations o ON o.observation_uid = r.observation_uid
              ORDER BY o.producer_seq ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let permanent_int: i64 = r.get(6)?;
            let attempts_int: i64 = r.get(8)?;
            Ok(RejectedItem {
                uid: r.get(0)?,
                producer_seq: r.get(1)?,
                destination: r.get(2)?,
                incarnation: r.get(3)?,
                code: r.get(4)?,
                message: r.get(5)?,
                permanent: permanent_int != 0,
                rejected_at_ms: r.get(7)?,
                attempts: u32::try_from(attempts_int).unwrap_or(u32::MAX),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Requeues previously rejected observations so they re-enter normal `pending()` delivery.
    pub fn requeue_rejected(&mut self, ids: &[String]) -> Result<usize> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut requeued = 0usize;
        for uid in ids {
            let changed = tx.execute(
                "UPDATE observations SET rejected = 0 WHERE observation_uid = ?1 AND rejected = 1",
                params![uid],
            )?;
            let deleted = tx.execute(
                "DELETE FROM delivery_rejections WHERE observation_uid = ?1",
                params![uid],
            )?;
            if changed > 0 || deleted > 0 {
                requeued += 1;
            }
        }
        tx.commit()?;
        Ok(requeued)
    }

    /// Compacts retained observation payloads that have reached at least `min_receipt_class`
    /// at the active destination incarnation.
    ///
    /// Always retains `record_heads`, observation lineage rows, receipts, generations and coverage.
    pub fn compact(&mut self, min_receipt_class: ReceiptClass) -> Result<CompactReport> {
        let (active_dest, active_inc) = load_active_destination(&self.conn)?;
        let (Some(dest), Some(inc)) = (active_dest, active_inc) else {
            let retained_heads = self.record_head_count(None)?;
            return Ok(CompactReport {
                compacted_observations: 0,
                removed_payloads: 0,
                freed_bytes: 0,
                retained_heads,
            });
        };

        self.compact_for(&dest, &inc, min_receipt_class)
    }

    /// Compacts retained payloads acknowledged at `>= min_receipt_class` for a specific `(destination, incarnation)`.
    pub fn compact_for(
        &mut self,
        destination: &str,
        incarnation: &str,
        min_receipt_class: ReceiptClass,
    ) -> Result<CompactReport> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin compact transaction")?;

        let compacted_observations = tx.execute(
            "UPDATE observations
                SET retained = 0
              WHERE retained = 1
                AND EXISTS (
                    SELECT 1 FROM receipts r
                     WHERE r.destination = ?1
                       AND r.incarnation = ?2
                       AND r.observation_uid = observations.observation_uid
                       AND r.receipt_class_rank >= ?3
                )",
            params![destination, incarnation, min_receipt_class.rank()],
        )?;

        tx.execute(
            "DELETE FROM delivery_leases
              WHERE observation_uid IN (SELECT observation_uid FROM observations WHERE retained = 0)",
            [],
        )?;

        let (removed_payloads, freed_bytes): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(byte_len), 0)
               FROM payloads
              WHERE payload_sha256 NOT IN (
                    SELECT payload_sha256 FROM observations WHERE retained = 1
              )",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        if removed_payloads > 0 {
            tx.execute(
                "DELETE FROM payloads
                  WHERE payload_sha256 NOT IN (
                        SELECT payload_sha256 FROM observations WHERE retained = 1
                  )",
                [],
            )?;
        }

        let retained_heads: i64 =
            tx.query_row("SELECT COUNT(*) FROM record_heads", [], |r| r.get(0))?;

        tx.commit()
            .context("failed to commit compact transaction")?;

        Ok(CompactReport {
            compacted_observations,
            removed_payloads: usize::try_from(removed_payloads).unwrap_or(0),
            freed_bytes: u64::try_from(freed_bytes).unwrap_or(0),
            retained_heads: usize::try_from(retained_heads).unwrap_or(0),
        })
    }

    /// Registers a source generation descriptor with optional predecessor and continuity reason.
    pub fn register_generation(&mut self, spec: &GenerationSpec) -> Result<()> {
        validate_non_empty("generation", &spec.generation)?;
        validate_non_empty("source_namespace", &spec.source_namespace)?;
        validate_non_empty("schema_version", &spec.schema_version)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(pred) = &spec.predecessor {
            validate_non_empty("predecessor", pred)?;
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM source_generations WHERE generation = ?1",
                    params![pred],
                    |r| r.get(0),
                )
                .optional()?;
            ensure!(
                exists.is_some(),
                "predecessor generation `{pred}` does not exist"
            );
        }

        tx.execute(
            "INSERT INTO source_generations (
                generation, source_namespace, predecessor, continuity_reason,
                provisional, schema_version, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                spec.generation,
                spec.source_namespace,
                spec.predecessor,
                spec.reason.as_str(),
                i64::from(spec.provisional),
                spec.schema_version,
                now,
            ],
        )
        .with_context(|| format!("failed to register generation `{}`", spec.generation))?;

        tx.commit()?;
        Ok(())
    }

    /// Lists all persisted source generations in creation order.
    pub fn generations(&self) -> Result<Vec<GenerationInfo>> {
        let mut stmt = self.conn.prepare(
            "SELECT generation, source_namespace, predecessor, continuity_reason,
                    provisional, schema_version, created_at_ms
               FROM source_generations
              ORDER BY created_at_ms ASC, generation ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let reason_str: String = r.get(3)?;
            let provisional_int: i64 = r.get(4)?;
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                reason_str,
                provisional_int != 0,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (
                generation,
                source_namespace,
                predecessor,
                reason_str,
                provisional,
                schema_version,
                created_at_ms,
            ) = row?;
            out.push(GenerationInfo {
                generation,
                source_namespace,
                predecessor,
                reason: ContinuityReason::from_str_checked(&reason_str)?,
                provisional,
                schema_version,
                created_at_ms,
            });
        }
        Ok(out)
    }

    /// Compares bounded historical anchor samples from a source against retained heads of `generation`.
    pub fn check_continuity(
        &self,
        generation: &str,
        relation: &str,
        anchors: &[AnchorSample],
    ) -> Result<ContinuityCheck> {
        validate_non_empty("generation", generation)?;
        validate_non_empty("relation", relation)?;

        let heads = load_heads_map(&self.conn, generation, relation)?;
        if heads.is_empty() {
            return Ok(ContinuityCheck {
                generation: generation.to_string(),
                relation: relation.to_string(),
                continuous: true,
                checked_anchors: 0,
                mismatched_keys: Vec::new(),
                missing_historical_keys: Vec::new(),
                suggested_reason: None,
            });
        }

        let mut checked_anchors = 0usize;
        let mut mismatched_keys = Vec::new();
        let mut anchor_keys = HashSet::with_capacity(anchors.len());

        for anchor in anchors {
            anchor_keys.insert(anchor.local_key.as_str());
            if let Some(expected_sha) = heads.get(&anchor.local_key) {
                checked_anchors += 1;
                if expected_sha != &anchor.payload_sha256 {
                    mismatched_keys.push(anchor.local_key.clone());
                }
            }
        }

        let mut missing_historical_keys = Vec::new();
        for key in heads.keys() {
            if !anchor_keys.contains(key.as_str()) {
                missing_historical_keys.push(key.clone());
            }
        }
        missing_historical_keys.sort();

        let (continuous, suggested_reason) = if !mismatched_keys.is_empty() {
            let reason = if checked_anchors > 0 && mismatched_keys.len() == checked_anchors {
                ContinuityReason::Replacement
            } else {
                ContinuityReason::AnchorMismatch
            };
            (false, Some(reason))
        } else if !anchors.is_empty() && !missing_historical_keys.is_empty() && checked_anchors == 0
        {
            (false, Some(ContinuityReason::Replacement))
        } else {
            (true, None)
        };

        Ok(ContinuityCheck {
            generation: generation.to_string(),
            relation: relation.to_string(),
            continuous,
            checked_anchors,
            mismatched_keys,
            missing_historical_keys,
            suggested_reason,
        })
    }

    /// Executes a full transactional synthetic inventory scan:
    /// applies capture policy before persisting payloads, checks generation continuity if
    /// requested (branching a provisional generation on replacement/shrinkage without deleting
    /// history), persists transitions and heads, records coverage ranges, and advances the
    /// extraction cursor ONLY when coverage is [`CoverageState::Complete`].
    pub fn ingest_inventory(&mut self, scan: &InventoryScan) -> Result<InventoryOutcome> {
        validate_non_empty("source_namespace", &scan.source_namespace)?;
        validate_non_empty("generation", &scan.generation)?;
        validate_non_empty("schema_version", &scan.schema_version)?;
        validate_non_empty("relation", &scan.relation)?;
        validate_non_empty("policy_version", &scan.policy_version)?;

        let now = now_unix_ms();
        let account = self.account.clone();
        let budget = self.space_budget;
        let excluded_by_policy = self.capture_policy.is_relation_excluded(&scan.relation);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin ingest_inventory transaction")?;

        ensure_generation_in_tx(
            &tx,
            &scan.generation,
            &scan.source_namespace,
            None,
            &ContinuityReason::Initial,
            false,
            &scan.schema_version,
            now,
        )?;

        if excluded_by_policy || scan.coverage_state == CoverageState::Excluded {
            let excluded_count = scan.records.len();
            let batch_id = insert_batch_in_tx(
                &tx,
                &scan.generation,
                &scan.relation,
                0,
                0,
                excluded_count,
                None,
                CoverageState::Excluded,
                scan.diagnostics
                    .as_deref()
                    .or(Some("excluded by capture policy")),
                now,
            )?;
            let range_id = insert_coverage_in_tx(
                &tx,
                Some(batch_id),
                &scan.generation,
                &scan.relation,
                &scan.range_start,
                &scan.range_end,
                CoverageState::Excluded,
                0,
                0,
                &scan.policy_version,
                scan.diagnostics
                    .as_deref()
                    .or(Some("excluded by capture policy")),
                now,
            )?;
            tx.commit()?;
            return Ok(InventoryOutcome {
                effective_generation: scan.generation.clone(),
                generation_branched: false,
                continuity_reason: None,
                batch_id,
                range_id,
                coverage_state: CoverageState::Excluded,
                cursor_advanced: false,
                scanned_count: 0,
                mutated_count: 0,
                unchanged_count: 0,
                excluded_count,
                minted_uids: Vec::new(),
            });
        }

        // Continuity check before writing any payloads when requested.
        let mut effective_generation = scan.generation.clone();
        let mut generation_branched = false;
        let mut continuity_reason = None;

        if scan.detect_replacement && scan.coverage_state != CoverageState::Failed {
            let existing_schema: String = tx.query_row(
                "SELECT schema_version FROM source_generations WHERE generation = ?1",
                params![scan.generation],
                |r| r.get(0),
            )?;

            let prior_heads = load_heads_ordered(&tx, &scan.generation, &scan.relation)?;
            let detected = if !prior_heads.is_empty() && existing_schema != scan.schema_version {
                Some(ContinuityReason::SchemaChanged)
            } else if !prior_heads.is_empty() && !scan.records.is_empty() {
                detect_replacement_reason(&prior_heads, scan)
            } else {
                None
            };

            if let Some(reason) = detected {
                effective_generation = allocate_branched_generation(&tx, &scan.generation)?;
                crate::archive::validate_name(&effective_generation)?;
                ensure_generation_in_tx(
                    &tx,
                    &effective_generation,
                    &scan.source_namespace,
                    Some(&scan.generation),
                    &reason,
                    true,
                    &scan.schema_version,
                    now,
                )?;
                generation_branched = true;
                continuity_reason = Some(reason);
            }
        }

        let mut minted_uids = Vec::new();
        let mut unchanged_count = 0usize;
        let scanned_count = if scan.coverage_state == CoverageState::Failed {
            0
        } else {
            for rec in &scan.records {
                validate_non_empty("local_key", &rec.local_key)?;
                if let Some(uid) = observe_in_tx(
                    &tx,
                    &account,
                    budget,
                    &effective_generation,
                    &scan.relation,
                    &rec.local_key,
                    &rec.payload,
                    now,
                )? {
                    minted_uids.push(uid);
                } else {
                    unchanged_count += 1;
                }
            }
            scan.records.len()
        };

        let mutated_count = minted_uids.len();
        let cursor_advanced =
            scan.coverage_state == CoverageState::Complete && scan.cursor_value.is_some();

        if let (true, Some(cursor)) = (cursor_advanced, scan.cursor_value.as_deref()) {
            tx.execute(
                "INSERT INTO extraction_cursors (generation, relation, cursor_value, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(generation, relation) DO UPDATE SET
                    cursor_value = excluded.cursor_value,
                    updated_at_ms = excluded.updated_at_ms",
                params![effective_generation, scan.relation, cursor, now],
            )?;
        }

        let batch_id = insert_batch_in_tx(
            &tx,
            &effective_generation,
            &scan.relation,
            scanned_count,
            mutated_count,
            0,
            if cursor_advanced {
                scan.cursor_value.as_deref()
            } else {
                None
            },
            scan.coverage_state,
            scan.diagnostics.as_deref(),
            now,
        )?;

        let range_id = insert_coverage_in_tx(
            &tx,
            Some(batch_id),
            &effective_generation,
            &scan.relation,
            &scan.range_start,
            &scan.range_end,
            scan.coverage_state,
            scanned_count,
            mutated_count,
            &scan.policy_version,
            scan.diagnostics.as_deref(),
            now,
        )?;

        tx.commit()
            .context("failed to commit ingest_inventory transaction")?;

        Ok(InventoryOutcome {
            effective_generation,
            generation_branched,
            continuity_reason,
            batch_id,
            range_id,
            coverage_state: scan.coverage_state,
            cursor_advanced,
            scanned_count,
            mutated_count,
            unchanged_count,
            excluded_count: 0,
            minted_uids,
        })
    }

    /// Reads the persisted completeness extraction cursor for `(generation, relation)`.
    pub fn extraction_cursor(&self, generation: &str, relation: &str) -> Result<Option<String>> {
        let cursor: Option<String> = self
            .conn
            .query_row(
                "SELECT cursor_value FROM extraction_cursors WHERE generation = ?1 AND relation = ?2",
                params![generation, relation],
                |r| r.get(0),
            )
            .optional()?;
        Ok(cursor)
    }

    /// Records a standalone coverage declaration (for example a failed or excluded range).
    pub fn record_coverage(&mut self, range: &CoverageRangeInput) -> Result<i64> {
        validate_non_empty("generation", &range.generation)?;
        validate_non_empty("relation", &range.relation)?;
        validate_non_empty("policy_version", &range.policy_version)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_generation_in_tx(
            &tx,
            &range.generation,
            "default",
            None,
            &ContinuityReason::Initial,
            false,
            "v1",
            now,
        )?;
        let range_id = insert_coverage_in_tx(
            &tx,
            None,
            &range.generation,
            &range.relation,
            &range.range_start,
            &range.range_end,
            range.state,
            range.scanned_count,
            range.mutated_count,
            &range.policy_version,
            range.diagnostics.as_deref(),
            now,
        )?;
        tx.commit()?;
        Ok(range_id)
    }

    /// Lists recorded coverage ranges, optionally filtered to a single generation.
    pub fn coverage_ranges(&self, generation: Option<&str>) -> Result<Vec<CoverageRange>> {
        let mut out = Vec::new();
        if let Some(gen) = generation {
            let mut stmt = self.conn.prepare(
                "SELECT range_id, batch_id, generation, relation, range_start, range_end,
                        state, scanned_count, mutated_count, policy_version, diagnostics, recorded_at_ms
                   FROM coverage_ranges
                  WHERE generation = ?1
                  ORDER BY range_id ASC",
            )?;
            let rows = stmt.query_map(params![gen], map_coverage_row)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT range_id, batch_id, generation, relation, range_start, range_end,
                        state, scanned_count, mutated_count, policy_version, diagnostics, recorded_at_ms
                   FROM coverage_ranges
                  ORDER BY range_id ASC",
            )?;
            let rows = stmt.query_map([], map_coverage_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Returns the retained record head for `(generation, relation, local_key)` if observed.
    pub fn record_head(
        &self,
        generation: &str,
        relation: &str,
        local_key: &str,
    ) -> Result<Option<RecordHead>> {
        let row = self
            .conn
            .query_row(
                "SELECT generation, relation, local_key, record_uid, last_observation_uid,
                        last_payload_sha256, record_seq, first_seen_at_ms, last_seen_at_ms
                   FROM record_heads
                  WHERE generation = ?1 AND relation = ?2 AND local_key = ?3",
                params![generation, relation, local_key],
                |r| {
                    Ok(RecordHead {
                        generation: r.get(0)?,
                        relation: r.get(1)?,
                        local_key: r.get(2)?,
                        record_uid: r.get(3)?,
                        last_observation_uid: r.get(4)?,
                        last_payload_sha256: r.get(5)?,
                        record_seq: r.get(6)?,
                        first_seen_at_ms: r.get(7)?,
                        last_seen_at_ms: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Counts retained record heads, optionally filtered by `generation`.
    pub fn record_head_count(&self, generation: Option<&str>) -> Result<usize> {
        let count: i64 = if let Some(gen) = generation {
            self.conn.query_row(
                "SELECT COUNT(*) FROM record_heads WHERE generation = ?1",
                params![gen],
                |r| r.get(0),
            )?
        } else {
            self.conn
                .query_row("SELECT COUNT(*) FROM record_heads", [], |r| r.get(0))?
        };
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Returns the number of distinct retained payloads currently stored in `payloads`.
    pub fn payload_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM payloads", [], |r| r.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Returns total observation count (including compacted observations whose lineage is retained).
    pub fn observation_count(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM observations", [], |r| r.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    /// Fetches lightweight metadata for a single observation UID.
    pub fn observation(&self, uid: &str) -> Result<Option<ObservationMeta>> {
        let row = self
            .conn
            .query_row(
                "SELECT observation_uid, producer_seq, prior_uid, record_uid, generation,
                        relation, local_key, record_seq, payload_sha256, payload_len,
                        observed_at_ms, retained, rejected, attempts
                   FROM observations
                  WHERE observation_uid = ?1",
                params![uid],
                |r| {
                    let payload_len: i64 = r.get(9)?;
                    let retained: i64 = r.get(11)?;
                    let rejected: i64 = r.get(12)?;
                    let attempts: i64 = r.get(13)?;
                    Ok(ObservationMeta {
                        uid: r.get(0)?,
                        producer_seq: r.get(1)?,
                        prior_uid: r.get(2)?,
                        record_uid: r.get(3)?,
                        generation: r.get(4)?,
                        relation: r.get(5)?,
                        local_key: r.get(6)?,
                        record_seq: r.get(7)?,
                        payload_sha256: r.get(8)?,
                        payload_len: usize::try_from(payload_len).unwrap_or(0),
                        observed_at_ms: r.get(10)?,
                        retained: retained != 0,
                        rejected: rejected != 0,
                        attempts: u32::try_from(attempts).unwrap_or(u32::MAX),
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Durably stages local object bytes before recording an independent object delivery obligation.
    ///
    /// Object obligations are acknowledged independently of fact receipts so slow or large media
    /// never blocks unrelated messages.
    pub fn stage_object(
        &mut self,
        observation_uid: &str,
        slot: &str,
        bytes: &[u8],
    ) -> Result<StagedObject> {
        validate_non_empty("observation_uid", observation_uid)?;
        validate_non_empty("slot", slot)?;

        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM observations WHERE observation_uid = ?1",
                params![observation_uid],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            exists.is_some(),
            "unknown observation uid: {observation_uid}"
        );

        let sha = sha256_hex(bytes);
        let byte_len = bytes.len() as u64;

        let already_staged: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM object_obligations WHERE object_sha256 = ?1 AND state = 'staged' LIMIT 1",
                params![sha],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some();

        let current_staged_bytes = current_staged_object_bytes(&self.conn)?;
        let additional = if already_staged { 0 } else { byte_len };
        ensure!(
            current_staged_bytes.saturating_add(additional) <= self.space_budget.max_object_bytes,
            "object space budget exceeded ({} + {} > {} bytes): pausing bulk media staging while preserving metadata/facts",
            current_staged_bytes,
            additional,
            self.space_budget.max_object_bytes
        );

        fs::create_dir_all(&self.staged_dir).with_context(|| {
            format!("failed to create staged dir {}", self.staged_dir.display())
        })?;

        let final_path = self.staged_dir.join(&sha);
        if final_path.exists() {
            let existing = fs::read(&final_path).with_context(|| {
                format!(
                    "failed to verify existing staged object {}",
                    final_path.display()
                )
            })?;
            ensure!(
                sha256_hex(&existing) == sha && existing.len() == bytes.len(),
                "corrupt existing staged object at {}",
                final_path.display()
            );
        } else {
            let tmp_path = self
                .staged_dir
                .join(format!(".tmp_{}", Uuid::new_v4().simple()));
            let write_res = (|| -> Result<()> {
                let mut f = File::create(&tmp_path)?;
                f.write_all(bytes)?;
                f.sync_all()?;
                let meta = f.metadata()?;
                ensure!(
                    meta.len() == byte_len,
                    "staged object length mismatch: expected {byte_len}, wrote {}",
                    meta.len()
                );
                Ok(())
            })();
            if let Err(err) = write_res {
                let _ = fs::remove_file(&tmp_path);
                return Err(err).context("failed to durably stage object bytes");
            }
            fs::rename(&tmp_path, &final_path).with_context(|| {
                format!(
                    "failed to atomically publish staged object {}",
                    final_path.display()
                )
            })?;
            sync_dir(&self.staged_dir)?;
        }

        let obligation_id = format!("obj_{}", Uuid::new_v4().simple());
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO object_obligations (
                obligation_id, observation_uid, slot, object_sha256, byte_len,
                state, reason, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'staged', NULL, ?6, ?6)",
            params![
                obligation_id,
                observation_uid,
                slot,
                sha,
                i64::try_from(byte_len)?,
                now,
            ],
        )?;
        tx.commit()?;

        Ok(StagedObject {
            obligation_id,
            observation_uid: observation_uid.to_string(),
            slot: slot.to_string(),
            object_sha256: sha,
            byte_len,
            staged_path: final_path.to_string_lossy().into_owned(),
        })
    }

    /// Records an explicit missing-object obligation so unavailable media remains visible.
    pub fn declare_missing_object(
        &mut self,
        observation_uid: &str,
        slot: &str,
        expected_sha256: Option<&str>,
        reason: &str,
    ) -> Result<String> {
        validate_non_empty("observation_uid", observation_uid)?;
        validate_non_empty("slot", slot)?;
        validate_non_empty("reason", reason)?;

        let obligation_id = format!("obj_{}", Uuid::new_v4().simple());
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM observations WHERE observation_uid = ?1",
                params![observation_uid],
                |r| r.get(0),
            )
            .optional()?;
        ensure!(
            exists.is_some(),
            "unknown observation uid: {observation_uid}"
        );

        tx.execute(
            "INSERT INTO object_obligations (
                obligation_id, observation_uid, slot, object_sha256, byte_len,
                state, reason, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, 0, 'missing', ?5, ?6, ?6)",
            params![
                obligation_id,
                observation_uid,
                slot,
                expected_sha256,
                reason,
                now
            ],
        )?;
        tx.commit()?;
        Ok(obligation_id)
    }

    /// Reads a staged local object by its SHA-256 content address and verifies its digest.
    pub fn read_staged_object(&self, object_sha256: &str) -> Result<Vec<u8>> {
        validate_non_empty("object_sha256", object_sha256)?;
        ensure!(
            object_sha256.len() == 64 && object_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid sha256 digest: {object_sha256}"
        );
        let path = self.staged_dir.join(object_sha256);
        let bytes = fs::read(&path)
            .with_context(|| format!("staged object not found at {}", path.display()))?;
        let actual = sha256_hex(&bytes);
        ensure!(
            actual == object_sha256,
            "staged object digest mismatch for {}: got {}",
            object_sha256,
            actual
        );
        Ok(bytes)
    }

    /// Lists up to `limit` staged object obligations not yet verified at the active destination.
    pub fn pending_objects(&self, limit: usize) -> Result<Vec<ObjectObligation>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (active_dest, active_inc) = load_active_destination(&self.conn)?;
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut out = Vec::new();
        if let (Some(dest), Some(inc)) = (active_dest, active_inc) {
            let mut stmt = self.conn.prepare(
                "SELECT obligation_id, observation_uid, slot, object_sha256, byte_len,
                        state, reason, created_at_ms, updated_at_ms
                   FROM object_obligations o
                  WHERE o.state = 'staged'
                    AND NOT EXISTS (
                        SELECT 1 FROM object_receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.obligation_id = o.obligation_id
                           AND r.receipt_class_rank >= ?3
                    )
                  ORDER BY o.created_at_ms ASC, o.obligation_id ASC
                  LIMIT ?4",
            )?;
            let rows = stmt.query_map(
                params![dest, inc, ReceiptClass::ObjectVerified.rank(), limit_i64],
                map_object_obligation_row,
            )?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT obligation_id, observation_uid, slot, object_sha256, byte_len,
                        state, reason, created_at_ms, updated_at_ms
                   FROM object_obligations
                  WHERE state = 'staged'
                  ORDER BY created_at_ms ASC, obligation_id ASC
                  LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit_i64], map_object_obligation_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Records distinct object receipts (minimum [`ReceiptClass::ObjectVerified`]).
    pub fn ack_objects(
        &mut self,
        destination: &str,
        incarnation: &str,
        class: ReceiptClass,
        obligation_ids: &[String],
    ) -> Result<()> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;
        ensure!(
            class >= ReceiptClass::ObjectVerified,
            "object receipt class must be at least object_verified, got {}",
            class.as_str()
        );

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Ensure destination + incarnation exists for FK integrity without clobbering active fact incarnation.
        let existing_dest: Option<String> = tx
            .query_row(
                "SELECT active_incarnation FROM destinations WHERE destination = ?1",
                params![destination],
                |r| r.get(0),
            )
            .optional()?;
        match existing_dest {
            None => {
                tx.execute(
                    "INSERT INTO destinations (destination, active_incarnation, created_at_ms, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?3)",
                    params![destination, incarnation, now],
                )?;
                tx.execute(
                    "INSERT INTO destination_incarnations (destination, incarnation, predecessor_incarnation, activated_at_ms)
                     VALUES (?1, ?2, NULL, ?3)",
                    params![destination, incarnation, now],
                )?;
                // Bind active destination if none was set yet.
                tx.execute(
                    "UPDATE journal_metadata
                        SET active_destination = COALESCE(active_destination, ?1),
                            active_incarnation = COALESCE(active_incarnation, ?2)
                      WHERE singleton = 1",
                    params![destination, incarnation],
                )?;
            }
            Some(prev) => {
                let pred = if prev == incarnation {
                    None
                } else {
                    Some(prev)
                };
                tx.execute(
                    "INSERT OR IGNORE INTO destination_incarnations (
                        destination, incarnation, predecessor_incarnation, activated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4)",
                    params![destination, incarnation, pred, now],
                )?;
            }
        }

        let unique_ids = dedup_preserve_order(obligation_ids);
        for oid in &unique_ids {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM object_obligations WHERE obligation_id = ?1",
                    params![oid],
                    |r| r.get(0),
                )
                .optional()?;
            ensure!(exists.is_some(), "unknown object obligation id: {oid}");
        }

        for oid in &unique_ids {
            tx.execute(
                "INSERT OR IGNORE INTO object_receipts (
                    destination, incarnation, obligation_id, receipt_class, receipt_class_rank, acked_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![destination, incarnation, oid, class.as_str(), class.rank(), now],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Reclaims staged local object files only after EVERY referencing obligation has achieved
    /// `>= min_receipt_class` and the configured `grace_ms` has elapsed since receipt.
    /// Also removes unreferenced orphan files in `<dir>/staged/`.
    pub fn reclaim_staged_objects(
        &mut self,
        min_receipt_class: ReceiptClass,
        grace_ms: u64,
        now_ms: i64,
    ) -> Result<ReclaimReport> {
        ensure!(
            min_receipt_class >= ReceiptClass::ObjectVerified,
            "cannot reclaim staged objects on fact_received alone; require at least object_verified"
        );

        let cutoff_ms = now_ms.saturating_sub(i64::try_from(grace_ms).unwrap_or(i64::MAX));
        let (active_dest, active_inc) = load_active_destination(&self.conn)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut reclaimed_obligations = 0usize;
        let mut shas_to_remove: Vec<String> = Vec::new();

        if let (Some(dest), Some(inc)) = (active_dest, active_inc) {
            let candidate_shas: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT object_sha256
                       FROM object_obligations
                      WHERE state = 'staged' AND object_sha256 IS NOT NULL",
                )?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<Vec<String>>>()?
            };

            for sha in candidate_shas {
                let unready_count: i64 = tx.query_row(
                    "SELECT COUNT(*)
                       FROM object_obligations o
                      WHERE o.state = 'staged'
                        AND o.object_sha256 = ?1
                        AND NOT EXISTS (
                            SELECT 1 FROM object_receipts r
                             WHERE r.destination = ?2
                               AND r.incarnation = ?3
                               AND r.obligation_id = o.obligation_id
                               AND r.receipt_class_rank >= ?4
                               AND r.acked_at_ms <= ?5
                        )",
                    params![sha, dest, inc, min_receipt_class.rank(), cutoff_ms],
                    |r| r.get(0),
                )?;

                if unready_count == 0 {
                    let updated = tx.execute(
                        "UPDATE object_obligations
                            SET state = 'reclaimed', updated_at_ms = ?1
                          WHERE state = 'staged' AND object_sha256 = ?2",
                        params![now_ms, sha],
                    )?;
                    reclaimed_obligations += updated;
                    shas_to_remove.push(sha);
                }
            }
        }

        let still_referenced: HashSet<String> = {
            let mut stmt = tx.prepare(
                "SELECT DISTINCT object_sha256
                   FROM object_obligations
                  WHERE state = 'staged' AND object_sha256 IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<HashSet<String>>>()?
        };

        tx.commit()?;

        let mut removed_files = 0usize;
        let mut removed_orphan_files = 0usize;
        let mut freed_bytes = 0u64;

        for sha in &shas_to_remove {
            let path = self.staged_dir.join(sha);
            if path.exists() {
                if let Ok(meta) = fs::metadata(&path) {
                    freed_bytes = freed_bytes.saturating_add(meta.len());
                }
                if fs::remove_file(&path).is_ok() {
                    removed_files += 1;
                }
            }
        }

        if self.staged_dir.exists() {
            for entry in fs::read_dir(&self.staged_dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !still_referenced.contains(name) {
                    if let Ok(meta) = fs::metadata(&path) {
                        freed_bytes = freed_bytes.saturating_add(meta.len());
                    }
                    if fs::remove_file(&path).is_ok() {
                        removed_orphan_files += 1;
                    }
                }
            }
        }

        Ok(ReclaimReport {
            reclaimed_obligations,
            removed_files,
            removed_orphan_files,
            freed_bytes,
        })
    }

    /// Returns receipt watermarks, explicit out-of-order gaps, and unrecoverable gaps for `destination`.
    pub fn destination_status(&self, destination: &str) -> Result<Option<DestinationStatus>> {
        validate_non_empty("destination", destination)?;

        let active_incarnation: Option<String> = self
            .conn
            .query_row(
                "SELECT active_incarnation FROM destinations WHERE destination = ?1",
                params![destination],
                |r| r.get(0),
            )
            .optional()?;

        let Some(incarnation) = active_incarnation else {
            return Ok(None);
        };

        let (acked_count, highest_acked_seq): (i64, Option<i64>) = self.conn.query_row(
            "SELECT COUNT(DISTINCT r.observation_uid), MAX(o.producer_seq)
               FROM receipts r
               JOIN observations o ON o.observation_uid = r.observation_uid
              WHERE r.destination = ?1 AND r.incarnation = ?2",
            params![destination, incarnation],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;

        let min_unacked_seq: Option<i64> = self.conn.query_row(
            "SELECT MIN(o.producer_seq)
               FROM observations o
              WHERE NOT EXISTS (
                    SELECT 1 FROM receipts r
                     WHERE r.destination = ?1
                       AND r.incarnation = ?2
                       AND r.observation_uid = o.observation_uid
              )",
            params![destination, incarnation],
            |r| r.get(0),
        )?;

        let contiguous_watermark_seq = match min_unacked_seq {
            None => highest_acked_seq.unwrap_or(0),
            Some(min_u) => self.conn.query_row(
                "SELECT COALESCE(MAX(o.producer_seq), 0)
                       FROM observations o
                       JOIN receipts r ON r.observation_uid = o.observation_uid
                      WHERE r.destination = ?1
                        AND r.incarnation = ?2
                        AND o.producer_seq < ?3",
                params![destination, incarnation, min_u],
                |r| r.get(0),
            )?,
        };

        let pending_gaps = if let Some(highest) = highest_acked_seq {
            let mut stmt = self.conn.prepare(
                "SELECT o.observation_uid, o.producer_seq, o.generation, o.relation,
                        o.local_key, o.retained, o.rejected
                   FROM observations o
                  WHERE o.producer_seq < ?3
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )
                  ORDER BY o.producer_seq ASC",
            )?;
            let rows = stmt.query_map(params![destination, incarnation, highest], |r| {
                let retained: i64 = r.get(5)?;
                let rejected: i64 = r.get(6)?;
                Ok(GapItem {
                    uid: r.get(0)?,
                    producer_seq: r.get(1)?,
                    generation: r.get(2)?,
                    relation: r.get(3)?,
                    local_key: r.get(4)?,
                    retained: retained != 0,
                    rejected: rejected != 0,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            Vec::new()
        };

        let trailing_pending_count: i64 = match highest_acked_seq {
            Some(highest) => self.conn.query_row(
                "SELECT COUNT(*)
                   FROM observations o
                  WHERE o.retained = 1
                    AND o.producer_seq > ?3
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )",
                params![destination, incarnation, highest],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COUNT(*) FROM observations WHERE retained = 1",
                [],
                |r| r.get(0),
            )?,
        };

        let unrecoverable_gaps =
            load_unrecoverable_gaps_conn(&self.conn, destination, &incarnation)?;

        Ok(Some(DestinationStatus {
            destination: destination.to_string(),
            active_incarnation: incarnation,
            acked_count: usize::try_from(acked_count).unwrap_or(0),
            contiguous_watermark_seq,
            highest_acked_seq,
            pending_gaps,
            trailing_pending_count: usize::try_from(trailing_pending_count).unwrap_or(0),
            unrecoverable_gaps,
        }))
    }

    /// Lists persisted unrecoverable gaps for `destination`'s active incarnation.
    pub fn unrecoverable_gaps(&self, destination: &str) -> Result<Vec<UnrecoverableGap>> {
        validate_non_empty("destination", destination)?;
        let active_incarnation: Option<String> = self
            .conn
            .query_row(
                "SELECT active_incarnation FROM destinations WHERE destination = ?1",
                params![destination],
                |r| r.get(0),
            )
            .optional()?;
        match active_incarnation {
            Some(inc) => load_unrecoverable_gaps_conn(&self.conn, destination, &inc),
            None => Ok(Vec::new()),
        }
    }

    /// Produces content-free operational diagnostics (pending bytes, oldest item, leases, gaps, objects).
    pub fn diagnostics(&self) -> Result<JournalDiagnostics> {
        let (active_destination, active_incarnation) = load_active_destination(&self.conn)?;

        let total_observations: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM observations", [], |r| r.get(0))?;
        let retained_observations: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM observations WHERE retained = 1",
            [],
            |r| r.get(0),
        )?;

        let (pending_items, pending_payload_bytes, oldest_pending_observed_at_ms): (
            i64,
            i64,
            Option<i64>,
        ) = if let (Some(dest), Some(inc)) = (&active_destination, &active_incarnation) {
            self.conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(o.payload_len), 0), MIN(o.observed_at_ms)
                   FROM observations o
                  WHERE o.retained = 1
                    AND o.rejected = 0
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )",
                params![dest, inc],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
        } else {
            self.conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(payload_len), 0), MIN(observed_at_ms)
                   FROM observations
                  WHERE retained = 1 AND rejected = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
        };

        let active_leases: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM delivery_leases", [], |r| r.get(0))?;
        let rejected_items: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM observations WHERE rejected = 1",
            [],
            |r| r.get(0),
        )?;
        let retained_heads: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM record_heads", [], |r| r.get(0))?;

        let pending_objects = self.pending_objects(usize::MAX)?.len();
        let missing_objects: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM object_obligations WHERE state = 'missing'",
            [],
            |r| r.get(0),
        )?;
        let staged_object_bytes = current_staged_object_bytes(&self.conn)?;

        let unrecoverable_gap_count: i64 = if let (Some(dest), Some(inc)) =
            (&active_destination, &active_incarnation)
        {
            self.conn.query_row(
                    "SELECT COUNT(*) FROM unrecoverable_gaps WHERE destination = ?1 AND incarnation = ?2",
                    params![dest, inc],
                    |r| r.get(0),
                )?
        } else {
            0
        };

        let incomplete_coverage_ranges: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM coverage_ranges WHERE state IN ('partial', 'failed')",
            [],
            |r| r.get(0),
        )?;

        Ok(JournalDiagnostics {
            account: self.account.clone(),
            producer: self.producer.clone(),
            active_destination,
            active_incarnation,
            total_observations: usize::try_from(total_observations).unwrap_or(0),
            retained_observations: usize::try_from(retained_observations).unwrap_or(0),
            pending_items: usize::try_from(pending_items).unwrap_or(0),
            pending_payload_bytes: u64::try_from(pending_payload_bytes).unwrap_or(0),
            oldest_pending_observed_at_ms,
            active_leases: usize::try_from(active_leases).unwrap_or(0),
            rejected_items: usize::try_from(rejected_items).unwrap_or(0),
            retained_heads: usize::try_from(retained_heads).unwrap_or(0),
            pending_objects,
            missing_objects: usize::try_from(missing_objects).unwrap_or(0),
            staged_object_bytes,
            unrecoverable_gap_count: usize::try_from(unrecoverable_gap_count).unwrap_or(0),
            incomplete_coverage_ranges: usize::try_from(incomplete_coverage_ranges).unwrap_or(0),
            space_budget: self.space_budget,
        })
    }

    /// Deep integrity check: SQLite integrity, foreign keys, retained payload digests, and staged object files.
    pub fn audit(&self) -> Result<AuditReport> {
        let mut issues = Vec::new();

        let integrity: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        let sqlite_integrity_ok = integrity.eq_ignore_ascii_case("ok");
        if !sqlite_integrity_ok {
            issues.push(format!("sqlite integrity_check failed: {integrity}"));
        }

        let fk_violations: Vec<String> = {
            let mut stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
            let rows = stmt.query_map([], |r| {
                let table: String = r.get(0)?;
                let rowid: i64 = r.get(1)?;
                let parent: String = r.get(2)?;
                Ok(format!("fk violation in {table} row {rowid} -> {parent}"))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let foreign_keys_ok = fk_violations.is_empty();
        issues.extend(fk_violations);

        // Verify every retained observation has a payload row.
        let dangling_retained: i64 = self.conn.query_row(
            "SELECT COUNT(*)
               FROM observations o
              WHERE o.retained = 1
                AND NOT EXISTS (
                    SELECT 1 FROM payloads p WHERE p.payload_sha256 = o.payload_sha256
                )",
            [],
            |r| r.get(0),
        )?;
        if dangling_retained > 0 {
            issues.push(format!(
                "{dangling_retained} retained observations are missing their payload row"
            ));
        }

        // Verify payload byte digests.
        let mut verified_payloads = 0usize;
        {
            let mut stmt = self
                .conn
                .prepare("SELECT payload_sha256, bytes, byte_len FROM payloads")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (expected_sha, bytes, byte_len) = row?;
                let actual_sha = sha256_hex(&bytes);
                if actual_sha != expected_sha || bytes.len() as i64 != byte_len {
                    issues.push(format!(
                        "payload digest/length mismatch for {expected_sha}: actual {actual_sha}"
                    ));
                } else {
                    verified_payloads += 1;
                }
            }
        }

        // Verify staged object files on disk.
        let mut verified_staged_objects = 0usize;
        {
            let mut stmt = self.conn.prepare(
                "SELECT DISTINCT object_sha256, byte_len
                   FROM object_obligations
                  WHERE state = 'staged' AND object_sha256 IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
            for row in rows {
                let (sha, expected_len) = row?;
                let path = self.staged_dir.join(&sha);
                match fs::read(&path) {
                    Ok(bytes) => {
                        let actual = sha256_hex(&bytes);
                        if actual != sha || bytes.len() as i64 != expected_len {
                            issues.push(format!(
                                "staged object {sha} digest/length mismatch on disk"
                            ));
                        } else {
                            verified_staged_objects += 1;
                        }
                    }
                    Err(err) => {
                        issues.push(format!("missing staged object file {sha}: {err}"));
                    }
                }
            }
        }

        Ok(AuditReport {
            sqlite_integrity_ok,
            foreign_keys_ok,
            verified_payloads,
            verified_staged_objects,
            issues,
        })
    }
}

// ---------------------------------------------------------------------------
// Internal transactional helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn ensure_generation_in_tx(
    tx: &Transaction<'_>,
    generation: &str,
    source_namespace: &str,
    predecessor: Option<&str>,
    reason: &ContinuityReason,
    provisional: bool,
    schema_version: &str,
    now: i64,
) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO source_generations (
            generation, source_namespace, predecessor, continuity_reason,
            provisional, schema_version, created_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            generation,
            source_namespace,
            predecessor,
            reason.as_str(),
            i64::from(provisional),
            schema_version,
            now,
        ],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn observe_in_tx(
    tx: &Transaction<'_>,
    account: &str,
    budget: SpaceBudget,
    generation: &str,
    relation: &str,
    local_key: &str,
    payload: &[u8],
    now: i64,
) -> Result<Option<String>> {
    let payload_sha256 = sha256_hex(payload);

    let existing_head: Option<(String, String, i64)> = tx
        .query_row(
            "SELECT last_observation_uid, last_payload_sha256, record_seq
               FROM record_heads
              WHERE generation = ?1 AND relation = ?2 AND local_key = ?3",
            params![generation, relation, local_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    if let Some((_, ref last_sha, _)) = existing_head {
        if last_sha == &payload_sha256 {
            tx.execute(
                "UPDATE record_heads
                    SET last_seen_at_ms = ?1
                  WHERE generation = ?2 AND relation = ?3 AND local_key = ?4",
                params![now, generation, relation, local_key],
            )?;
            return Ok(None);
        }
    }

    // Check fact space budget while keeping the metadata reserve protected.
    let payload_exists: bool = tx
        .query_row(
            "SELECT 1 FROM payloads WHERE payload_sha256 = ?1",
            params![payload_sha256],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .is_some();

    if !payload_exists {
        let current_bytes: i64 =
            tx.query_row("SELECT COALESCE(SUM(byte_len), 0) FROM payloads", [], |r| {
                r.get(0)
            })?;
        let current_u64 = u64::try_from(current_bytes).unwrap_or(0);
        let limit = budget.effective_fact_payload_limit();
        let new_bytes = payload.len() as u64;
        ensure!(
            current_u64.saturating_add(new_bytes) <= limit,
            "fact space budget exceeded ({} + {} > {} effective bytes, metadata reserve {} bytes protected)",
            current_u64,
            new_bytes,
            limit,
            budget.metadata_reserve_bytes
        );
    }

    let producer_seq: i64 = tx.query_row(
        "SELECT next_producer_seq FROM journal_metadata WHERE singleton = 1",
        [],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE journal_metadata SET next_producer_seq = ?1 WHERE singleton = 1",
        params![producer_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("producer_seq overflow"))?],
    )?;

    let uid = format!("obs_{}", Uuid::new_v4().simple());
    let record_uid = derive_record_uid(account, generation, relation, local_key);
    let (prior_uid, record_seq) = match existing_head {
        Some((prev_uid, _, prev_seq)) => (Some(prev_uid), prev_seq + 1),
        None => (None, 1),
    };
    let payload_len = i64::try_from(payload.len()).context("payload length exceeds i64")?;

    tx.execute(
        "INSERT OR IGNORE INTO payloads (payload_sha256, bytes, byte_len, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
        params![payload_sha256, payload, payload_len, now],
    )?;

    tx.execute(
        "INSERT INTO observations (
            observation_uid, producer_seq, prior_uid, record_uid, generation,
            relation, local_key, record_seq, payload_sha256, payload_len,
            observed_at_ms, retained, rejected, attempts
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, 0, 0)",
        params![
            uid,
            producer_seq,
            prior_uid,
            record_uid,
            generation,
            relation,
            local_key,
            record_seq,
            payload_sha256,
            payload_len,
            now,
        ],
    )?;

    tx.execute(
        "INSERT INTO record_heads (
            generation, relation, local_key, record_uid, last_observation_uid,
            last_payload_sha256, record_seq, first_seen_at_ms, last_seen_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         ON CONFLICT(generation, relation, local_key) DO UPDATE SET
            last_observation_uid = excluded.last_observation_uid,
            last_payload_sha256 = excluded.last_payload_sha256,
            record_seq = excluded.record_seq,
            last_seen_at_ms = excluded.last_seen_at_ms",
        params![
            generation,
            relation,
            local_key,
            record_uid,
            uid,
            payload_sha256,
            record_seq,
            now,
        ],
    )?;

    Ok(Some(uid))
}

fn load_active_destination(conn: &Connection) -> Result<(Option<String>, Option<String>)> {
    let row = conn.query_row(
        "SELECT active_destination, active_incarnation FROM journal_metadata WHERE singleton = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
fn query_pending_items(
    conn: &Connection,
    account: &str,
    producer: &str,
    destination: Option<&str>,
    incarnation: Option<&str>,
    limit: usize,
    exclude_active_leases: bool,
    now_ms: i64,
) -> Result<Vec<Item>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Item> {
        let attempts_i64: i64 = r.get(11)?;
        Ok(Item {
            uid: r.get(0)?,
            payload: r.get(1)?,
            payload_sha256: r.get(2)?,
            account: account.to_string(),
            producer: producer.to_string(),
            generation: r.get(3)?,
            relation: r.get(4)?,
            local_key: r.get(5)?,
            record_uid: r.get(6)?,
            producer_seq: r.get(7)?,
            record_seq: r.get(8)?,
            prior_uid: r.get(9)?,
            observed_at_ms: r.get(10)?,
            attempts: u32::try_from(attempts_i64).unwrap_or(u32::MAX),
        })
    };

    match (destination, incarnation, exclude_active_leases) {
        (Some(dest), Some(inc), false) => {
            let mut stmt = conn.prepare(
                "SELECT o.observation_uid, p.bytes, o.payload_sha256, o.generation,
                        o.relation, o.local_key, o.record_uid, o.producer_seq,
                        o.record_seq, o.prior_uid, o.observed_at_ms, o.attempts
                   FROM observations o
                   JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.retained = 1
                    AND o.rejected = 0
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )
                  ORDER BY o.producer_seq ASC
                  LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![dest, inc, limit_i64], map_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
        (Some(dest), Some(inc), true) => {
            let mut stmt = conn.prepare(
                "SELECT o.observation_uid, p.bytes, o.payload_sha256, o.generation,
                        o.relation, o.local_key, o.record_uid, o.producer_seq,
                        o.record_seq, o.prior_uid, o.observed_at_ms, o.attempts
                   FROM observations o
                   JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.retained = 1
                    AND o.rejected = 0
                    AND NOT EXISTS (
                        SELECT 1 FROM receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.observation_uid = o.observation_uid
                    )
                    AND NOT EXISTS (
                        SELECT 1 FROM delivery_leases l
                         WHERE l.observation_uid = o.observation_uid
                           AND l.expires_at_ms > ?3
                    )
                  ORDER BY o.producer_seq ASC
                  LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![dest, inc, now_ms, limit_i64], map_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
        (_, _, false) => {
            let mut stmt = conn.prepare(
                "SELECT o.observation_uid, p.bytes, o.payload_sha256, o.generation,
                        o.relation, o.local_key, o.record_uid, o.producer_seq,
                        o.record_seq, o.prior_uid, o.observed_at_ms, o.attempts
                   FROM observations o
                   JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.retained = 1
                    AND o.rejected = 0
                  ORDER BY o.producer_seq ASC
                  LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit_i64], map_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
        (_, _, true) => {
            let mut stmt = conn.prepare(
                "SELECT o.observation_uid, p.bytes, o.payload_sha256, o.generation,
                        o.relation, o.local_key, o.record_uid, o.producer_seq,
                        o.record_seq, o.prior_uid, o.observed_at_ms, o.attempts
                   FROM observations o
                   JOIN payloads p ON p.payload_sha256 = o.payload_sha256
                  WHERE o.retained = 1
                    AND o.rejected = 0
                    AND NOT EXISTS (
                        SELECT 1 FROM delivery_leases l
                         WHERE l.observation_uid = o.observation_uid
                           AND l.expires_at_ms > ?1
                    )
                  ORDER BY o.producer_seq ASC
                  LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![now_ms, limit_i64], map_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }
}

fn apply_receipts_in_tx(
    tx: &Transaction<'_>,
    destination: &str,
    incarnation: &str,
    class: ReceiptClass,
    ids: &[String],
    now: i64,
) -> Result<(ReceiptSummary, Option<String>)> {
    let unique_ids = dedup_preserve_order(ids);

    // Validate all UIDs exist before mutating destination or receipt state.
    for uid in &unique_ids {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM observations WHERE observation_uid = ?1",
                params![uid],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            bail!("cannot acknowledge unknown observation uid: {uid}");
        }
    }

    let (prev_active_dest, prev_active_inc) = load_active_destination(tx)?;

    let existing_dest_inc: Option<String> = tx
        .query_row(
            "SELECT active_incarnation FROM destinations WHERE destination = ?1",
            params![destination],
            |r| r.get(0),
        )
        .optional()?;

    let (incarnation_changed, previous_incarnation) = match existing_dest_inc {
        None => {
            tx.execute(
                "INSERT INTO destinations (destination, active_incarnation, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?3)",
                params![destination, incarnation, now],
            )?;
            tx.execute(
                "INSERT INTO destination_incarnations (destination, incarnation, predecessor_incarnation, activated_at_ms)
                 VALUES (?1, ?2, NULL, ?3)",
                params![destination, incarnation, now],
            )?;
            let replaced_other_dest = prev_active_dest
                .as_deref()
                .is_some_and(|d| d != destination);
            (
                replaced_other_dest,
                prev_active_inc.filter(|_| replaced_other_dest),
            )
        }
        Some(prev) if prev == incarnation => {
            tx.execute(
                "UPDATE destinations SET updated_at_ms = ?1 WHERE destination = ?2",
                params![now, destination],
            )?;
            (false, Some(prev))
        }
        Some(prev) => {
            tx.execute(
                "INSERT OR IGNORE INTO destination_incarnations (
                    destination, incarnation, predecessor_incarnation, activated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4)",
                params![destination, incarnation, prev, now],
            )?;
            tx.execute(
                "UPDATE destinations
                    SET active_incarnation = ?1, updated_at_ms = ?2
                  WHERE destination = ?3",
                params![incarnation, now, destination],
            )?;
            (true, Some(prev))
        }
    };

    tx.execute(
        "UPDATE journal_metadata
            SET active_destination = ?1, active_incarnation = ?2
          WHERE singleton = 1",
        params![destination, incarnation],
    )?;

    let mut newly_acked = 0usize;
    let mut already_acked = 0usize;

    for uid in &unique_ids {
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO receipts (
                destination, incarnation, observation_uid, receipt_class, receipt_class_rank, acked_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![destination, incarnation, uid, class.as_str(), class.rank(), now],
        )?;
        if inserted > 0 {
            newly_acked += 1;
        } else {
            already_acked += 1;
        }

        tx.execute(
            "DELETE FROM delivery_leases WHERE observation_uid = ?1",
            params![uid],
        )?;
        tx.execute(
            "DELETE FROM delivery_rejections WHERE observation_uid = ?1",
            params![uid],
        )?;
        tx.execute(
            "UPDATE observations SET rejected = 0 WHERE observation_uid = ?1 AND rejected = 1",
            params![uid],
        )?;
        tx.execute(
            "DELETE FROM unrecoverable_gaps
              WHERE destination = ?1 AND incarnation = ?2 AND observation_uid = ?3",
            params![destination, incarnation, uid],
        )?;
    }

    // On incarnation or destination switch, record any compacted observations previously
    // acknowledged elsewhere that are absent from the new `(destination, incarnation)`.
    if incarnation_changed {
        let prev_label = previous_incarnation
            .as_deref()
            .unwrap_or("prior_destination");
        tx.execute(
            "INSERT OR IGNORE INTO unrecoverable_gaps (
                destination, incarnation, observation_uid, previous_incarnation, detected_at_ms
             )
             SELECT ?1, ?2, o.observation_uid, ?3, ?4
               FROM observations o
              WHERE o.retained = 0
                AND EXISTS (
                    SELECT 1 FROM receipts r_old
                     WHERE r_old.observation_uid = o.observation_uid
                       AND NOT (r_old.destination = ?1 AND r_old.incarnation = ?2)
                )
                AND NOT EXISTS (
                    SELECT 1 FROM receipts r_cur
                     WHERE r_cur.destination = ?1
                       AND r_cur.incarnation = ?2
                       AND r_cur.observation_uid = o.observation_uid
                )",
            params![destination, incarnation, prev_label, now],
        )?;
    }

    Ok((
        ReceiptSummary {
            destination: destination.to_string(),
            incarnation: incarnation.to_string(),
            receipt_class: class,
            newly_acked,
            already_acked,
            incarnation_changed,
        },
        previous_incarnation,
    ))
}

fn load_unrecoverable_gaps_in_tx(
    tx: &Transaction<'_>,
    destination: &str,
    incarnation: &str,
) -> Result<Vec<UnrecoverableGap>> {
    load_unrecoverable_gaps_conn(tx, destination, incarnation)
}

fn load_unrecoverable_gaps_conn(
    conn: &Connection,
    destination: &str,
    incarnation: &str,
) -> Result<Vec<UnrecoverableGap>> {
    let mut stmt = conn.prepare(
        "SELECT g.destination, g.incarnation, g.previous_incarnation, g.observation_uid,
                o.producer_seq, o.record_uid, o.generation, o.relation, o.local_key,
                o.payload_sha256, g.detected_at_ms
           FROM unrecoverable_gaps g
           JOIN observations o ON o.observation_uid = g.observation_uid
          WHERE g.destination = ?1 AND g.incarnation = ?2
          ORDER BY o.producer_seq ASC",
    )?;
    let rows = stmt.query_map(params![destination, incarnation], |r| {
        Ok(UnrecoverableGap {
            destination: r.get(0)?,
            incarnation: r.get(1)?,
            previous_incarnation: r.get(2)?,
            uid: r.get(3)?,
            producer_seq: r.get(4)?,
            record_uid: r.get(5)?,
            generation: r.get(6)?,
            relation: r.get(7)?,
            local_key: r.get(8)?,
            payload_sha256: r.get(9)?,
            detected_at_ms: r.get(10)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_heads_map(
    conn: &Connection,
    generation: &str,
    relation: &str,
) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT local_key, last_payload_sha256
           FROM record_heads
          WHERE generation = ?1 AND relation = ?2",
    )?;
    let rows = stmt.query_map(params![generation, relation], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (k, sha) = row?;
        map.insert(k, sha);
    }
    Ok(map)
}

fn load_heads_ordered(
    conn: &Connection,
    generation: &str,
    relation: &str,
) -> Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT local_key, last_payload_sha256
           FROM record_heads
          WHERE generation = ?1 AND relation = ?2
          ORDER BY first_seen_at_ms ASC, local_key ASC",
    )?;
    let rows = stmt.query_map(params![generation, relation], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Evaluates bounded historical anchors and completeness to detect source replacement or shrinkage.
fn detect_replacement_reason(
    prior_heads: &[(String, String)],
    scan: &InventoryScan,
) -> Option<ContinuityReason> {
    let mut incoming: HashMap<&str, String> = HashMap::with_capacity(scan.records.len());
    for rec in &scan.records {
        incoming.insert(rec.local_key.as_str(), sha256_hex(&rec.payload));
    }

    // Check bounded historical anchors (up to 16 earliest heads).
    let sample_limit = prior_heads.len().min(16);
    let mut overlapping = 0usize;
    let mut mismatched = 0usize;
    let mut missing_in_full_scan = 0usize;

    for (key, expected_sha) in prior_heads.iter().take(sample_limit) {
        match incoming.get(key.as_str()) {
            Some(actual_sha) => {
                overlapping += 1;
                if actual_sha != expected_sha {
                    mismatched += 1;
                }
            }
            None => {
                if scan.coverage_state == CoverageState::Complete
                    && key.as_str() >= scan.range_start.as_str()
                    && key.as_str() <= scan.range_end.as_str()
                {
                    missing_in_full_scan += 1;
                }
            }
        }
    }

    if overlapping > 0 && mismatched == overlapping && (overlapping >= 2 || prior_heads.len() == 1)
    {
        return Some(ContinuityReason::Replacement);
    }
    if overlapping >= 4 && mismatched * 2 >= overlapping {
        return Some(ContinuityReason::AnchorMismatch);
    }
    if scan.coverage_state == CoverageState::Complete
        && missing_in_full_scan > 0
        && scan.records.len() < prior_heads.len()
    {
        return Some(ContinuityReason::RangeShrank);
    }
    if scan.coverage_state == CoverageState::Complete
        && overlapping == 0
        && missing_in_full_scan == sample_limit
        && sample_limit > 0
    {
        return Some(ContinuityReason::Replacement);
    }

    None
}

fn allocate_branched_generation(tx: &Transaction<'_>, base: &str) -> Result<String> {
    for idx in 2u32..100_000 {
        let candidate = format!("{base}#{idx}");
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM source_generations WHERE generation = ?1",
                params![candidate],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Ok(candidate);
        }
    }
    Ok(format!("{base}#{}", Uuid::new_v4().simple()))
}

#[allow(clippy::too_many_arguments)]
fn insert_batch_in_tx(
    tx: &Transaction<'_>,
    generation: &str,
    relation: &str,
    scanned_count: usize,
    mutated_count: usize,
    excluded_count: usize,
    cursor_value: Option<&str>,
    coverage_state: CoverageState,
    diagnostics: Option<&str>,
    now: i64,
) -> Result<i64> {
    tx.execute(
        "INSERT INTO capture_batches (
            generation, relation, scanned_count, mutated_count, excluded_count,
            cursor_value, coverage_state, diagnostics, recorded_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            generation,
            relation,
            i64::try_from(scanned_count)?,
            i64::try_from(mutated_count)?,
            i64::try_from(excluded_count)?,
            cursor_value,
            coverage_state.as_str(),
            diagnostics,
            now,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

#[allow(clippy::too_many_arguments)]
fn insert_coverage_in_tx(
    tx: &Transaction<'_>,
    batch_id: Option<i64>,
    generation: &str,
    relation: &str,
    range_start: &str,
    range_end: &str,
    state: CoverageState,
    scanned_count: usize,
    mutated_count: usize,
    policy_version: &str,
    diagnostics: Option<&str>,
    now: i64,
) -> Result<i64> {
    tx.execute(
        "INSERT INTO coverage_ranges (
            batch_id, generation, relation, range_start, range_end,
            state, scanned_count, mutated_count, policy_version, diagnostics, recorded_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            batch_id,
            generation,
            relation,
            range_start,
            range_end,
            state.as_str(),
            i64::try_from(scanned_count)?,
            i64::try_from(mutated_count)?,
            policy_version,
            diagnostics,
            now,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn map_coverage_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CoverageRange> {
    let state_str: String = r.get(6)?;
    let state = CoverageState::from_str_checked(&state_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            )),
        )
    })?;
    let scanned: i64 = r.get(7)?;
    let mutated: i64 = r.get(8)?;
    Ok(CoverageRange {
        range_id: r.get(0)?,
        batch_id: r.get(1)?,
        generation: r.get(2)?,
        relation: r.get(3)?,
        range_start: r.get(4)?,
        range_end: r.get(5)?,
        state,
        scanned_count: usize::try_from(scanned).unwrap_or(0),
        mutated_count: usize::try_from(mutated).unwrap_or(0),
        policy_version: r.get(9)?,
        diagnostics: r.get(10)?,
        recorded_at_ms: r.get(11)?,
    })
}

fn map_object_obligation_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ObjectObligation> {
    let state_str: String = r.get(5)?;
    let state = ObjectState::from_str_checked(&state_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            )),
        )
    })?;
    let byte_len: i64 = r.get(4)?;
    Ok(ObjectObligation {
        obligation_id: r.get(0)?,
        observation_uid: r.get(1)?,
        slot: r.get(2)?,
        object_sha256: r.get(3)?,
        byte_len: u64::try_from(byte_len).unwrap_or(0),
        state,
        reason: r.get(6)?,
        created_at_ms: r.get(7)?,
        updated_at_ms: r.get(8)?,
    })
}

fn current_staged_object_bytes(conn: &Connection) -> Result<u64> {
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(byte_len), 0)
           FROM (
                SELECT DISTINCT object_sha256, byte_len
                  FROM object_obligations
                 WHERE state = 'staged' AND object_sha256 IS NOT NULL
           )",
        [],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(bytes).unwrap_or(0))
}

fn dedup_preserve_order(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if seen.insert(id.as_str()) {
            out.push(id.clone());
        }
    }
    out
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        if let Ok(dir_file) = File::open(path) {
            dir_file
                .sync_all()
                .with_context(|| format!("failed to sync directory {}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}
