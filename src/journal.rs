//! Transactional producer journal and destination receipt contract for wx-db V2 (M3).
//!
//! This module implements offline, account-scoped capture persistence, head retention,
//! bounded delivery leases, exact destination receipts with explicit gap tracking,
//! incarnation-change reconciliation, coverage recording, space budgets, and staged
//! object obligations without live source access or network transport.

mod failures;
pub use failures::FailedUpload;
mod outbound;
pub mod schema;
mod space;
pub use space::{Capacity, Growth, Limit};
mod staging;
pub mod types;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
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
    ObjectObligation, ObjectObligationEvent, ObjectObligationEventKind, ObjectState,
    ObservationMeta, ReceiptClass, ReceiptSummary, ReclaimReport, ReconcileReport, RecordHead,
    RejectedItem, SourceRecordInput, SpaceBudget, StagedObject, UnrecoverableGap,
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
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
            }
            #[cfg(not(unix))]
            fs::create_dir_all(dir)?;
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

            // Capture and the follower may start together. Only the process
            // that created the database may clean up a failed initialization.
            File::create_new(&db_path).context("journal initialization in progress; retry open")?;
            let mut conn = Connection::open_with_flags(
                &db_path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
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

        let mut journal = Self {
            dir: dir.to_path_buf(),
            db_path,
            staged_dir,
            account: account.to_string(),
            producer: producer.to_string(),
            conn,
            space_budget: loaded.space_budget,
            capture_policy: loaded.capture_policy,
        };
        journal.resume_staging()?;
        Ok(journal)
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
        self.update_space_budget(
            Some(budget.max_fact_bytes),
            Some(budget.max_object_bytes),
            Some(budget.metadata_reserve_bytes),
        )?;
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
        self.observe_source("default", "v1", generation, relation, local_key, payload)
    }

    /// Caller-supplied scope is checked before any record head can be updated.
    pub fn observe_source(
        &mut self,
        namespace: &str,
        schema: &str,
        generation: &str,
        relation: &str,
        local_key: &str,
        payload: &[u8],
    ) -> Result<Option<String>> {
        validate_non_empty("source_namespace", namespace)?;
        validate_non_empty("schema_version", schema)?;
        validate_non_empty("generation", generation)?;
        validate_non_empty("relation", relation)?;
        validate_non_empty("local_key", local_key)?;

        if self.capture_policy.is_relation_excluded(relation) {
            return Ok(None);
        }

        let now = now_unix_ms();
        let account = self.account.clone();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin observe transaction")?;
        space::admit_capture(&tx, &self.dir, payload.len() as u64)?;

        ensure_generation_in_tx(
            &tx,
            generation,
            namespace,
            None,
            &ContinuityReason::Initial,
            false,
            schema,
            now,
        )?;
        let minted = observe_in_tx(&tx, &account, generation, relation, local_key, payload, now)?;

        tx.commit()
            .context("failed to commit observe transaction")?;
        Ok(minted)
    }

    /// Returns up to `limit` unacknowledged retained items ordered by `producer_seq ASC`.
    pub fn pending(&self, limit: usize) -> Result<Vec<Item>> {
        self.pending_bounded(limit, usize::MAX)
    }

    pub(crate) fn pending_bounded(&self, limit: usize, max_bytes: usize) -> Result<Vec<Item>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        query_pending_items(
            &self.conn,
            &self.account,
            &self.producer,
            None,
            (limit, max_bytes),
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

        query_pending_items(
            &self.conn,
            &self.account,
            &self.producer,
            Some(destination),
            (limit, usize::MAX),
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

        let mut items = query_pending_items(
            &tx,
            &self.account,
            &self.producer,
            None,
            (limit, usize::MAX),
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

    /// Applies an exact receipt at a specific fact [`ReceiptClass`] and returns a summary.
    ///
    /// Rejects non-fact or unproven receipt classes and stale/non-active destinations or
    /// incarnations without mutating queues.
    pub fn ack_with_class(
        &mut self,
        destination: &str,
        incarnation: &str,
        class: ReceiptClass,
        ids: &[String],
    ) -> Result<ReceiptSummary> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;
        class.ensure_fact_proof()?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin ack transaction")?;

        let (summary, _prev_inc) =
            apply_receipts_in_tx(&tx, destination, incarnation, class, ids, now, false)?;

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
            true,
        )?;

        // Release stale leases on items that are now unacked under the new incarnation so they
        // can be immediately re-delivered without waiting for prior lease expiry.
        if summary.incarnation_changed {
            tx.execute(
                "DELETE FROM delivery_leases
                  WHERE observation_uid NOT IN (
                        SELECT observation_uid FROM receipts
                         WHERE destination = ?1
                           AND incarnation = ?2
                           AND receipt_class = 'fact_received'
                  )",
                params![destination, incarnation],
            )?;
        }

        let reoffered_uids: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT observation_uid FROM live_pending ORDER BY producer_seq")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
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
        if permanent {
            let (dest, inc) = load_active_destination(&tx)?;
            if dest.is_none() && inc.is_none() {
                // Even a conflict-only first round pins the receiver, without a receipt.
                apply_receipts_in_tx(
                    &tx,
                    destination,
                    incarnation,
                    ReceiptClass::FactReceived,
                    &[],
                    now,
                    false,
                )?;
            } else {
                ensure!(
                    dest.as_deref() == Some(destination) && inc.as_deref() == Some(incarnation),
                    "rejection for another destination or incarnation"
                );
            }
        }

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

    /// Compacts retained observation payloads with an exact `FactReceived` receipt
    /// at the active destination incarnation.
    ///
    /// Always retains `record_heads`, observation lineage rows, receipts, generations and coverage.
    pub fn compact(&mut self, receipt_class: ReceiptClass) -> Result<CompactReport> {
        receipt_class.ensure_fact_proof()?;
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

        self.compact_for(&dest, &inc, receipt_class)
    }

    /// Compacts retained payloads acknowledged with `receipt_class` for the active `(destination, incarnation)`.
    pub fn compact_for(
        &mut self,
        destination: &str,
        incarnation: &str,
        receipt_class: ReceiptClass,
    ) -> Result<CompactReport> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;
        receipt_class.ensure_fact_proof()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin compact transaction")?;
        let (active_dest, active_inc) = load_active_destination(&tx)?;
        ensure!(
            active_dest.as_deref() == Some(destination)
                && active_inc.as_deref() == Some(incarnation),
            "cannot compact for an inactive destination or incarnation"
        );

        let compacted_observations = tx.execute(
            "UPDATE observations
                SET retained = 0
              WHERE retained = 1
                AND EXISTS (
                    SELECT 1 FROM receipts r
                     WHERE r.destination = ?1
                       AND r.incarnation = ?2
                       AND r.observation_uid = observations.observation_uid
                       AND r.receipt_class = ?3
                )",
            params![destination, incarnation, receipt_class.as_str()],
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
                    "SELECT 1 FROM source_generations WHERE generation = ?1 AND source_namespace=?2",
                    params![pred,spec.source_namespace],
                    |r| r.get(0),
                )
                .optional()?;
            ensure!(
                exists.is_some(),
                "predecessor generation `{pred}` does not exist in this namespace"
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
        let excluded_by_policy = self.capture_policy.is_relation_excluded(&scan.relation);

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("failed to begin ingest_inventory transaction")?;
        let mut estimate = scan.diagnostics.as_ref().map_or(0, |s| s.len() as u64);
        if !excluded_by_policy
            && !matches!(
                scan.coverage_state,
                CoverageState::Excluded | CoverageState::Failed
            )
        {
            for row in &scan.records {
                // Allow for repeated keys, heads, and pending queue rows even
                // for small payloads. An inventory never advances a partial cut.
                estimate = estimate
                    .saturating_add(row.payload.len() as u64 + row.local_key.len() as u64 + 512);
            }
        }
        space::admit_capture(&tx, &self.dir, estimate)?;

        let stored: Option<(String, String)> = tx
            .query_row(
                "SELECT source_namespace,schema_version FROM source_generations WHERE generation=?",
                [&scan.generation],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let mut schema_changed = false;
        if let Some((namespace, schema)) = stored {
            ensure!(
                namespace == scan.source_namespace,
                "source namespace mismatch; use a distinct generation"
            );
            schema_changed = schema != scan.schema_version;
            ensure!(
                !schema_changed
                    || (scan.detect_replacement
                        && !excluded_by_policy
                        && !matches!(
                            scan.coverage_state,
                            CoverageState::Failed | CoverageState::Excluded
                        )),
                "source schema mismatch; use a distinct generation or request continuity detection"
            );
        } else {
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
        }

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
            let detected = if schema_changed {
                Some(ContinuityReason::SchemaChanged)
            } else {
                let prior_heads = load_heads_ordered(&tx, &scan.generation, &scan.relation)?;
                if prior_heads.is_empty() {
                    None
                } else {
                    detect_replacement_reason(&tx, &prior_heads, scan)?
                }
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
        self.record_source_coverage("default", "v1", range)
    }

    pub fn record_source_coverage(
        &mut self,
        namespace: &str,
        schema: &str,
        range: &CoverageRangeInput,
    ) -> Result<i64> {
        validate_non_empty("source_namespace", namespace)?;
        validate_non_empty("schema_version", schema)?;
        validate_non_empty("generation", &range.generation)?;
        validate_non_empty("relation", &range.relation)?;
        validate_non_empty("policy_version", &range.policy_version)?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        space::admit_capture(
            &tx,
            &self.dir,
            range.diagnostics.as_ref().map_or(0, |s| s.len() as u64),
        )?;
        ensure_generation_in_tx(
            &tx,
            &range.generation,
            namespace,
            None,
            &ContinuityReason::Initial,
            false,
            schema,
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
                        state, scanned_count, mutated_count, policy_version, diagnostics, recorded_at_ms,
                        source_namespace, schema_version
                   FROM coverage_ranges JOIN source_generations USING(generation)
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
                        state, scanned_count, mutated_count, policy_version, diagnostics, recorded_at_ms,
                        source_namespace, schema_version
                   FROM coverage_ranges JOIN source_generations USING(generation)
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

    /// Records an explicit missing-object obligation so unavailable media remains visible.
    ///
    /// Repeating a compatible declaration for the same `(observation_uid, slot)` is idempotent
    /// and returns the existing `obligation_id` without creating duplicate gaps. An unknown digest
    /// (`None`) is valid and can later be refined to a known digest; contradictory digests fail.
    pub fn declare_missing_object(
        &mut self,
        observation_uid: &str,
        slot: &str,
        expected_sha256: Option<&str>,
        reason: &str,
    ) -> Result<String> {
        self.declare_missing_object_with_len(observation_uid, slot, expected_sha256, None, reason)
    }

    /// Records an explicit missing-object obligation with optional expected digest and optional
    /// asserted byte length (`None` = unknown size; `Some(0)` = asserted zero; both remain
    /// distinct from a measured empty staged file whose `measured_byte_len == Some(0)`).
    pub fn declare_missing_object_with_len(
        &mut self,
        observation_uid: &str,
        slot: &str,
        expected_sha256: Option<&str>,
        expected_byte_len: Option<u64>,
        reason: &str,
    ) -> Result<String> {
        validate_non_empty("observation_uid", observation_uid)?;
        validate_non_empty("slot", slot)?;
        validate_non_empty("reason", reason)?;
        if let Some(sha) = expected_sha256 {
            crate::model::validate_hash(sha)?;
        }
        let expected_len_i64 = expected_byte_len
            .map(|len| i64::try_from(len).context("expected_byte_len exceeds i64"))
            .transpose()?;
        validate_expected_empty_consistency(expected_sha256, expected_len_i64)?;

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

        type ExistingMissingRow = (String, Option<String>, Option<i64>, String, Option<String>);
        let existing: Option<ExistingMissingRow> = tx
            .query_row(
                "SELECT obligation_id, object_sha256, expected_byte_len, state, reason
                   FROM object_obligations
                  WHERE observation_uid = ?1 AND slot = ?2",
                params![observation_uid, slot],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let obligation_id = match existing {
            Some((existing_id, existing_sha, existing_exp_len, state, existing_reason)) => {
                ensure!(
                    state == "missing",
                    "cannot declare missing object for ({observation_uid}, {slot}): obligation {existing_id} is already `{state}`"
                );
                if let (Some(old), Some(new)) = (existing_sha.as_deref(), expected_sha256) {
                    ensure!(
                        old == new,
                        "contradictory expected sha256 for missing obligation {existing_id} ({observation_uid}, {slot}): existing {old}, declared {new}"
                    );
                }
                if let (Some(old), Some(new)) = (existing_exp_len, expected_len_i64) {
                    ensure!(
                        old == new,
                        "contradictory expected length for missing obligation {existing_id} ({observation_uid}, {slot}): existing {old}, declared {new}"
                    );
                }
                let merged_sha = existing_sha.as_deref().or(expected_sha256);
                let merged_exp_len = existing_exp_len.or(expected_len_i64);
                validate_expected_empty_consistency(merged_sha, merged_exp_len)?;

                let refined = merged_sha != existing_sha.as_deref()
                    || merged_exp_len != existing_exp_len
                    || existing_reason.as_deref() != Some(reason);
                if refined {
                    tx.execute(
                        "UPDATE object_obligations
                            SET object_sha256 = ?1,
                                expected_byte_len = ?2,
                                reason = ?3,
                                updated_at_ms = ?4
                          WHERE obligation_id = ?5",
                        params![merged_sha, merged_exp_len, reason, now, existing_id],
                    )?;
                }
                existing_id
            }
            None => {
                let obligation_id = format!("obj_{}", Uuid::new_v4().simple());
                tx.execute(
                    "INSERT INTO object_obligations (
                        obligation_id, observation_uid, slot, object_sha256,
                        expected_byte_len, byte_len, state, reason, created_at_ms, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, 'missing', ?6, ?7, ?7)",
                    params![
                        obligation_id,
                        observation_uid,
                        slot,
                        expected_sha256,
                        expected_len_i64,
                        reason,
                        now
                    ],
                )?;
                obligation_id
            }
        };
        tx.commit()?;
        Ok(obligation_id)
    }

    /// Fetches the single object obligation for `(observation_uid, slot)` if declared or staged.
    pub fn object_obligation(
        &self,
        observation_uid: &str,
        slot: &str,
    ) -> Result<Option<ObjectObligation>> {
        validate_non_empty("observation_uid", observation_uid)?;
        validate_non_empty("slot", slot)?;
        let row = self
            .conn
            .query_row(
                "SELECT obligation_id, observation_uid, slot, object_sha256,
                        expected_byte_len, byte_len, state, reason, created_at_ms, updated_at_ms
                   FROM object_obligations
                  WHERE observation_uid = ?1 AND slot = ?2",
                params![observation_uid, slot],
                map_object_obligation_row,
            )
            .optional()?;
        Ok(row)
    }

    /// Lists up to `limit` outstanding missing-object obligations ordered by creation time.
    pub fn missing_objects(&self, limit: usize) -> Result<Vec<ObjectObligation>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT obligation_id, observation_uid, slot, object_sha256,
                    expected_byte_len, byte_len, state, reason, created_at_ms, updated_at_ms
               FROM object_obligations
              WHERE state = 'missing'
              ORDER BY created_at_ms ASC, obligation_id ASC
              LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit_i64], map_object_obligation_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Returns append-only lifecycle evidence events recorded for `obligation_id`.
    pub fn object_obligation_events(
        &self,
        obligation_id: &str,
    ) -> Result<Vec<ObjectObligationEvent>> {
        validate_non_empty("obligation_id", obligation_id)?;
        let mut stmt = self.conn.prepare(
            "SELECT event_id, obligation_id, event_kind, object_sha256,
                    expected_byte_len, byte_len, reason, recorded_at_ms
               FROM object_obligation_events
              WHERE obligation_id = ?1
              ORDER BY event_id ASC",
        )?;
        let rows = stmt.query_map(params![obligation_id], |r| {
            let kind_str: String = r.get(2)?;
            let kind = ObjectObligationEventKind::from_str_checked(&kind_str).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        e.to_string(),
                    )),
                )
            })?;
            Ok(ObjectObligationEvent {
                event_id: r.get(0)?,
                obligation_id: r.get(1)?,
                kind,
                object_sha256: r.get(3)?,
                expected_byte_len: r.get(4)?,
                measured_byte_len: r.get(5)?,
                reason: r.get(6)?,
                recorded_at_ms: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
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
                "SELECT obligation_id, observation_uid, slot, object_sha256,
                        expected_byte_len, byte_len, state, reason, created_at_ms, updated_at_ms
                   FROM object_obligations o
                  WHERE o.state = 'staged'
                    AND NOT EXISTS (
                        SELECT 1 FROM object_receipts r
                         WHERE r.destination = ?1
                           AND r.incarnation = ?2
                           AND r.obligation_id = o.obligation_id
                           AND r.receipt_class = 'object_verified'
                    )
                  ORDER BY o.created_at_ms ASC, o.obligation_id ASC
                  LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![dest, inc, limit_i64], map_object_obligation_row)?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT obligation_id, observation_uid, slot, object_sha256,
                        expected_byte_len, byte_len, state, reason, created_at_ms, updated_at_ms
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

    /// Records distinct object receipts (`ReceiptClass::ObjectVerified`).
    ///
    /// Rejects non-object or unproven receipt classes, stale/non-active destinations or
    /// incarnations, and missing/unstaged obligations. Validation runs atomically against
    /// database state before any queue or destination mutation.
    pub fn ack_objects(
        &mut self,
        destination: &str,
        incarnation: &str,
        class: ReceiptClass,
        obligation_ids: &[String],
    ) -> Result<()> {
        validate_non_empty("destination", destination)?;
        validate_non_empty("incarnation", incarnation)?;
        class.ensure_object_proof()?;

        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let unique_ids = dedup_preserve_order(obligation_ids);
        let mut to_insert = Vec::with_capacity(unique_ids.len());
        for oid in &unique_ids {
            type ObjCheckRow = (String, Option<String>, Option<i64>);
            let row: Option<ObjCheckRow> = tx
                .query_row(
                    "SELECT state, object_sha256, byte_len
                       FROM object_obligations
                      WHERE obligation_id = ?1",
                    params![oid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let (state_str, sha_opt, byte_len_opt) =
                row.ok_or_else(|| anyhow!("unknown object obligation id: {oid}"))?;
            ensure!(
                state_str != "missing",
                "cannot acknowledge missing object obligation `{oid}`: bytes are not staged"
            );
            let sha = sha_opt
                .ok_or_else(|| anyhow!("object obligation `{oid}` has no staged content digest"))?;
            crate::model::validate_hash(&sha)?;
            let byte_len_i64 = byte_len_opt
                .ok_or_else(|| anyhow!("object obligation `{oid}` has no measured byte length"))?;
            let _byte_len = u64::try_from(byte_len_i64)
                .with_context(|| format!("negative byte_len on object obligation `{oid}`"))?;

            let already_acked: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM object_receipts
                     WHERE destination = ?1
                       AND incarnation = ?2
                       AND obligation_id = ?3
                       AND receipt_class = ?4
                )",
                params![destination, incarnation, oid, class.as_str()],
                |r| r.get(0),
            )?;
            if !already_acked {
                ensure!(
                    state_str == "staged",
                    "cannot record `{}` receipt for non-staged object obligation `{oid}` (state=`{state_str}`)",
                    class.as_str()
                );
                to_insert.push(oid.as_str());
            }
        }

        bind_destination(&tx, destination, incarnation, now, false)?;

        for oid in to_insert {
            tx.execute(
                "INSERT INTO object_receipts (
                    destination, incarnation, obligation_id, receipt_class, acked_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![destination, incarnation, oid, class.as_str(), now],
            )?;
            tx.execute(
                "DELETE FROM object_delivery_state
                  WHERE destination = ?1 AND incarnation = ?2 AND obligation_id = ?3",
                params![destination, incarnation, oid],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Reclaims staged local object files only after EVERY referencing obligation has achieved
    /// `receipt_class` at the active destination incarnation and the configured `grace_ms`
    /// has elapsed since receipt. Unknown files are preserved for operator review.
    ///
    /// This method is strictly explicit and never invoked automatically.
    pub fn reclaim_staged_objects(
        &mut self,
        receipt_class: ReceiptClass,
        grace_ms: u64,
        now_ms: i64,
    ) -> Result<ReclaimReport> {
        receipt_class.ensure_object_proof()?;

        let _guard = self.staging_lock()?;
        ensure!(
            !self
                .conn
                .prepare("SELECT 1 FROM stage_intents LIMIT 1")?
                .exists([])?,
            "unresolved staging intent"
        );
        let cutoff_ms = now_ms.saturating_sub(i64::try_from(grace_ms).unwrap_or(i64::MAX));
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (active_dest, active_inc) = load_active_destination(&tx)?;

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
                               AND r.receipt_class = ?4
                               AND r.acked_at_ms <= ?5
                        )",
                    params![sha, dest, inc, receipt_class.as_str(), cutoff_ms],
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

        tx.commit()?;

        let mut removed_files = 0usize;
        let mut freed_bytes = 0u64;

        for sha in &shas_to_remove {
            let path = self.staged_dir.join(sha);
            if path.try_exists()? {
                let meta = fs::symlink_metadata(&path)?;
                ensure!(meta.is_file(), "unexpected staged file type");
                fs::remove_file(&path)?;
                removed_files += 1;
                freed_bytes = freed_bytes.saturating_add(meta.len());
            }
        }

        sync_dir(&self.staged_dir)?;
        Ok(ReclaimReport {
            reclaimed_obligations,
            removed_files,
            removed_orphan_files: 0,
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
              WHERE r.destination = ?1
                AND r.incarnation = ?2
                AND r.receipt_class = 'fact_received'",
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
                       AND r.receipt_class = 'fact_received'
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
                        AND r.receipt_class = 'fact_received'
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
                           AND r.receipt_class = 'fact_received'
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
                           AND r.receipt_class = 'fact_received'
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
        self.diagnostics_with_forecast(false)
    }

    /// Growth estimates require a scan of retained history, never on the hot path.
    pub fn diagnostics_with_forecast(&self, forecast: bool) -> Result<JournalDiagnostics> {
        let _snapshot = self.conn.unchecked_transaction()?;
        let (active_destination, active_incarnation) = load_active_destination(&self.conn)?;

        let total_observations: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM observations", [], |r| r.get(0))?;
        let retained_observations: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM observations WHERE retained = 1",
            [],
            |r| r.get(0),
        )?;

        let (pending_items, pending_payload_bytes, oldest_pending_observed_at_ms, retained_payload_bytes, space_budget) = self.conn.query_row(
            "SELECT pending_count,pending_bytes,(SELECT min(observed_at_ms) FROM live_pending),
                    retained_payload_bytes,max_fact_bytes,max_object_bytes,metadata_reserve_bytes FROM journal_metadata",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?,r.get(3)?, SpaceBudget {
                max_fact_bytes:r.get(4)?, max_object_bytes:r.get(5)?,metadata_reserve_bytes:r.get(6)?
            })))?;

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

        let unstaged_attachments = self.conn.query_row(
            "SELECT COUNT(*) FROM observations f WHERE f.relation='attachment' AND f.retained=1 AND f.rejected=0
             AND NOT EXISTS (SELECT 1 FROM object_obligations o WHERE o.observation_uid=f.observation_uid)",
            [], |r| r.get(0))?;
        let pending_objects =
            self.conn
                .query_row("SELECT count(*) FROM live_uploads", [], |r| r.get(0))?;
        let (failed_objects, waiting_objects, next_object_retry_at_ms) =
            if let (Some(dest), Some(inc)) = (&active_destination, &active_incarnation) {
                outbound::object_retry_counts(&self.conn, dest, inc, now_unix_ms())?
            } else {
                (0, 0, None)
            };
        let missing_objects: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM object_obligations WHERE state = 'missing'",
            [],
            |r| r.get(0),
        )?;
        let staged_object_bytes = current_staged_object_bytes(&self.conn)?;
        let pending_staged_bytes = self.conn.query_row(
            "SELECT coalesce(sum(byte_len),0) FROM (
                SELECT DISTINCT o.object_sha256,o.byte_len FROM live_uploads w
                CROSS JOIN object_obligations o ON o.obligation_id=w.obligation_id
            )",
            [],
            |r| r.get(0),
        )?;
        let reserved_object_bytes = space::reserved_objects(&self.conn)?;
        let capacity = self.capacity(
            space_budget,
            retained_payload_bytes,
            staged_object_bytes,
            reserved_object_bytes,
            forecast,
        )?;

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
            "SELECT COUNT(*) FROM coverage_ranges c WHERE c.state IN ('partial','failed')
                AND NOT EXISTS(SELECT 1 FROM coverage_ranges n WHERE n.generation=c.generation
                    AND n.relation=c.relation AND n.range_start=c.range_start AND n.range_end=c.range_end
                    AND n.range_id>c.range_id)",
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
            retained_payload_bytes,
            pending_items,
            pending_payload_bytes,
            oldest_pending_observed_at_ms,
            active_leases: usize::try_from(active_leases).unwrap_or(0),
            rejected_items: usize::try_from(rejected_items).unwrap_or(0),
            retained_heads: usize::try_from(retained_heads).unwrap_or(0),
            pending_objects,
            failed_objects,
            waiting_objects,
            next_object_retry_at_ms,
            unstaged_attachments,
            missing_objects: usize::try_from(missing_objects).unwrap_or(0),
            staged_object_bytes,
            pending_staged_bytes,
            staging_intents: self.conn.query_row(
                "SELECT count(*) FROM stage_intents",
                [],
                |r| r.get(0),
            )?,
            reserved_object_bytes,
            capacity,
            unrecoverable_gap_count: usize::try_from(unrecoverable_gap_count).unwrap_or(0),
            incomplete_coverage_ranges: usize::try_from(incomplete_coverage_ranges).unwrap_or(0),
            pending_coverage: self.pending_coverage_count()?,
            rejected_coverage: self.rejected_coverage_count()?,
            space_budget,
        })
    }

    /// Deep integrity check: SQLite integrity, foreign keys, retained payload digests, and staged object files.
    pub fn audit(&self) -> Result<AuditReport> {
        // Keep all counter and membership checks on one SQLite snapshot.
        let snapshot = self.conn.unchecked_transaction()?;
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
        if !self.coverage_queue_valid()? {
            issues.push("coverage queue mismatch".into());
        }

        // The hot path never scans history to determine how much space remains.
        let (recorded,actual,staged):(u64,u64,u64)=self.conn.query_row(
            "SELECT retained_payload_bytes,(SELECT coalesce(sum(byte_len),0) FROM payloads),staged_bytes FROM journal_metadata",[],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        if recorded != actual {
            issues.push(format!(
                "retained byte counter mismatch: {recorded} vs {actual}"
            ));
        }
        if staged != audited_staged_bytes(&self.conn)? {
            issues.push("staged byte counter mismatch".into());
        }
        let inconsistent: bool = snapshot.query_row(
            "SELECT pending_count<>(SELECT count(*) FROM live_pending)
                 OR pending_bytes<>(SELECT coalesce(sum(payload_len),0) FROM live_pending)
                 OR EXISTS (
                    SELECT 1 FROM observations o LEFT JOIN live_pending w USING(observation_uid)
                    WHERE (o.retained=1 AND o.rejected=0 AND NOT EXISTS(
                        SELECT 1 FROM receipts r WHERE r.destination=m.active_destination
                        AND r.incarnation=m.active_incarnation
                        AND r.observation_uid=o.observation_uid
                        AND r.receipt_class='fact_received'
                    )) <> (w.observation_uid IS NOT NULL)
                    OR w.producer_seq<>o.producer_seq OR w.payload_len<>o.payload_len
                    OR w.observed_at_ms<>o.observed_at_ms
                 ) FROM journal_metadata m",
            [],
            |r| r.get(0),
        )?;
        if inconsistent {
            issues.push("pending queue membership or counter mismatch".into());
        }

        // Audit active destination/incarnation binding consistency.
        let invalid_active_binding: bool = snapshot.query_row(
            "SELECT (m.active_destination IS NULL) <> (m.active_incarnation IS NULL)
                 OR (m.active_destination IS NOT NULL AND NOT EXISTS (
                        SELECT 1 FROM destinations d
                          JOIN destination_incarnations di
                            ON di.destination = d.destination
                           AND di.incarnation = d.active_incarnation
                         WHERE d.destination = m.active_destination
                           AND d.active_incarnation = m.active_incarnation
                 ))
               FROM journal_metadata m
              WHERE m.singleton = 1",
            [],
            |r| r.get(0),
        )?;
        if invalid_active_binding {
            issues.push("active destination/incarnation binding mismatch".into());
        }

        // Audit receipt subjects: only implemented subject-scoped receipt classes are valid.
        let invalid_fact_receipts: i64 = snapshot.query_row(
            "SELECT COUNT(*) FROM receipts WHERE receipt_class <> 'fact_received'",
            [],
            |r| r.get(0),
        )?;
        if invalid_fact_receipts > 0 {
            issues.push(format!(
                "{invalid_fact_receipts} fact receipt rows have invalid or unproven receipt_class"
            ));
        }

        let invalid_object_receipts: i64 = snapshot.query_row(
            "SELECT COUNT(*) FROM object_receipts WHERE receipt_class <> 'object_verified'",
            [],
            |r| r.get(0),
        )?;
        if invalid_object_receipts > 0 {
            issues.push(format!(
                "{invalid_object_receipts} object receipt rows have invalid or unproven receipt_class"
            ));
        }

        // Object receipts must never reference missing or unstaged obligations.
        let missing_object_receipts: i64 = snapshot.query_row(
            "SELECT COUNT(*)
               FROM object_receipts r
               JOIN object_obligations o ON o.obligation_id = r.obligation_id
              WHERE o.state = 'missing' OR o.object_sha256 IS NULL OR o.byte_len IS NULL",
            [],
            |r| r.get(0),
        )?;
        if missing_object_receipts > 0 {
            issues.push(format!(
                "{missing_object_receipts} object receipt rows reference missing or unstaged obligations"
            ));
        }

        // Audit object_obligations slot uniqueness, digest format, and missing vs. measured size invariants.
        let dup_slots: i64 = snapshot.query_row(
            "SELECT COUNT(*) FROM (
                SELECT observation_uid, slot FROM object_obligations
                 GROUP BY observation_uid, slot HAVING COUNT(*) > 1
             )",
            [],
            |r| r.get(0),
        )?;
        if dup_slots > 0 {
            issues.push(format!(
                "{dup_slots} duplicate (observation_uid, slot) entries in object_obligations"
            ));
        }

        let invalid_obligations: i64 = snapshot.query_row(
            "SELECT COUNT(*)
               FROM object_obligations
              WHERE (state = 'missing' AND byte_len IS NOT NULL)
                 OR (state IN ('staged', 'reclaimed') AND (object_sha256 IS NULL OR byte_len IS NULL OR byte_len < 0))
                 OR (expected_byte_len IS NOT NULL AND byte_len IS NOT NULL AND expected_byte_len <> byte_len)
                 OR (object_sha256 IS NOT NULL AND (length(object_sha256) <> 64 OR object_sha256 GLOB '*[^0-9a-f]*'))",
            [],
            |r| r.get(0),
        )?;
        if invalid_obligations > 0 {
            issues.push(format!(
                "{invalid_obligations} object obligation rows violate state, digest, or length invariants"
            ));
        }

        let wrong_uploads: bool = snapshot.query_row(
            "SELECT EXISTS(SELECT 1 FROM object_obligations o CROSS JOIN journal_metadata m
             LEFT JOIN live_uploads u USING(obligation_id)
             LEFT JOIN object_delivery_state s ON s.obligation_id=o.obligation_id
                AND s.destination=m.active_destination AND s.incarnation=m.active_incarnation
             WHERE (u.obligation_id IS NOT NULL) <> (o.state='staged' AND NOT EXISTS (
                SELECT 1 FROM object_receipts r WHERE r.destination=m.active_destination
                AND r.incarnation=m.active_incarnation AND r.obligation_id=o.obligation_id))
             OR u.observation_uid<>o.observation_uid OR u.created_at_ms<>o.created_at_ms
             OR u.failed<>(s.obligation_id IS NOT NULL)
             OR (u.failed AND (u.next_attempt_at_ms IS NOT s.next_attempt_at_ms OR u.ready_at_ms IS NOT s.next_attempt_at_ms))
             OR u.fact_ready <> EXISTS(SELECT 1 FROM receipts f WHERE f.destination=m.active_destination
                AND f.incarnation=m.active_incarnation AND f.observation_uid=o.observation_uid))", [],|r|r.get(0))?;
        if wrong_uploads {
            issues.push("active upload membership or fact readiness mismatch".into());
        }
        let stale_events: i64 = snapshot.query_row(
            "SELECT COUNT(*) FROM object_obligations o
             LEFT JOIN object_obligation_events e ON e.event_id=(
                SELECT MAX(event_id) FROM object_obligation_events WHERE obligation_id=o.obligation_id)
             WHERE e.event_kind IS NOT CASE o.state WHEN 'missing' THEN 'declared_missing' ELSE o.state END
                OR e.object_sha256 IS NOT o.object_sha256 OR e.byte_len IS NOT o.byte_len
                OR e.expected_byte_len IS NOT o.expected_byte_len OR e.reason IS NOT o.reason",
            [], |r| r.get(0),
        )?;
        if stale_events != 0 {
            issues.push(format!(
                "{stale_events} obligations disagree with their latest event"
            ));
        }

        snapshot.commit()?;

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

        // Avoid mistaking a live writer's scratch file for an orphan.
        let _guard = self.staging_lock()?;
        let unresolved: u64 =
            self.conn
                .query_row("SELECT count(*) FROM stage_intents", [], |r| r.get(0))?;
        if unresolved > 0 {
            issues.push(format!("{unresolved} unresolved stage intents"));
        }
        let mut orphaned = 0u64;
        let mut orphan_bytes = 0u64;
        crate::custody::walk(&self.staged_dir, |e| {
            let name = e.file_name();
            let hash = name.to_string_lossy();
            let regular = e.file_type()?.is_file();
            if !regular || !self.conn.prepare_cached("SELECT 1 FROM object_obligations WHERE object_sha256=? AND state='staged' LIMIT 1")?.exists([hash.as_ref()])? {
                orphaned+=1;
                if regular {orphan_bytes+=e.metadata()?.len();}
                if orphaned<=16 {issues.push(format!("unregistered staged entry: {hash}"));}
            }
            Ok(())
        })?;
        if orphaned > 0 {
            issues.push(format!(
                "{orphaned} unregistered staged entries ({orphan_bytes} bytes)"
            ));
        }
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
                match u64::try_from(expected_len) {
                    Ok(expected_u64) => match self.verify_staged_for_audit(&sha, expected_u64) {
                        Ok(()) => verified_staged_objects += 1,
                        Err(err) => issues.push(format!("staged object {sha}: {err}")),
                    },
                    Err(_) => issues.push(format!(
                        "staged object {sha} has negative recorded length {expected_len}"
                    )),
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
    let inserted = tx.execute(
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
    if inserted == 0 {
        let matches:bool=tx.query_row("SELECT source_namespace=? AND schema_version=? FROM source_generations WHERE generation=?",
            params![source_namespace,schema_version,generation],|r|r.get(0))?;
        ensure!(
            matches,
            "source binding mismatch; use a distinct generation"
        );
    }
    Ok(())
}

fn observe_in_tx(
    tx: &Transaction<'_>,
    account: &str,
    generation: &str,
    relation: &str,
    local_key: &str,
    payload: &[u8],
    now: i64,
) -> Result<Option<String>> {
    let payload_sha256 = sha256_hex(payload);

    let existing_head: Option<(String, String, i64)> = tx
        .prepare_cached(
            "SELECT last_observation_uid, last_payload_sha256, record_seq
               FROM record_heads
              WHERE generation = ?1 AND relation = ?2 AND local_key = ?3",
        )?
        .query_row(params![generation, relation, local_key], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;

    if let Some((_, ref last_sha, _)) = existing_head {
        if last_sha == &payload_sha256 {
            tx.prepare_cached(
                "UPDATE record_heads
                    SET last_seen_at_ms = ?1
                  WHERE generation = ?2 AND relation = ?3 AND local_key = ?4",
            )?
            .execute(params![now, generation, relation, local_key])?;
            return Ok(None);
        }
    }

    // The payload_charge trigger checks the persisted budget on actual insertion.
    let producer_seq: i64 = tx
        .prepare_cached("SELECT next_producer_seq FROM journal_metadata WHERE singleton = 1")?
        .query_row([], |r| r.get(0))?;
    tx.prepare_cached("UPDATE journal_metadata SET next_producer_seq = ?1 WHERE singleton = 1")?
        .execute(params![producer_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("producer_seq overflow"))?])?;

    let uid = format!("obs_{}", Uuid::new_v4().simple());
    let record_uid = derive_record_uid(account, generation, relation, local_key);
    let (prior_uid, record_seq) = match existing_head {
        Some((prev_uid, _, prev_seq)) => (Some(prev_uid), prev_seq + 1),
        None => (None, 1),
    };
    let payload_len = i64::try_from(payload.len()).context("payload length exceeds i64")?;

    tx.prepare_cached(
        "INSERT OR IGNORE INTO payloads (payload_sha256, bytes, byte_len, created_at_ms)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![payload_sha256, payload, payload_len, now])?;

    tx.prepare_cached(
        "INSERT INTO observations (
            observation_uid, producer_seq, prior_uid, record_uid, generation,
            relation, local_key, record_seq, payload_sha256, payload_len,
            observed_at_ms, retained, rejected, attempts
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, 0, 0)",
    )?
    .execute(params![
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
    ])?;

    tx.prepare_cached(
        "INSERT INTO record_heads (
            generation, relation, local_key, record_uid, last_observation_uid,
            last_payload_sha256, record_seq, first_seen_at_ms, last_seen_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         ON CONFLICT(generation, relation, local_key) DO UPDATE SET
            last_observation_uid = excluded.last_observation_uid,
            last_payload_sha256 = excluded.last_payload_sha256,
            record_seq = excluded.record_seq,
            last_seen_at_ms = excluded.last_seen_at_ms",
    )?
    .execute(params![
        generation,
        relation,
        local_key,
        record_uid,
        uid,
        payload_sha256,
        record_seq,
        now,
    ])?;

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

fn query_pending_items(
    conn: &Connection,
    account: &str,
    producer: &str,
    destination: Option<&str>,
    (limit, max_bytes): (usize, usize),
    exclude_active_leases: bool,
    now_ms: i64,
) -> Result<Vec<Item>> {
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

    fn collect_bounded(
        rows: impl Iterator<Item = rusqlite::Result<Item>>,
        mut remaining: usize,
    ) -> Result<Vec<Item>> {
        let mut items = Vec::new();
        for row in rows {
            let item = row?;
            if item.payload.len() > remaining {
                ensure!(!items.is_empty(), "first payload exceeds delivery budget");
                break;
            }
            remaining -= item.payload.len();
            items.push(item);
        }
        Ok(items)
    }
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Item> {
        let attempts_i64: i64 = r.get(11)?;
        Ok(Item {
            uid: r.get(0)?,
            payload: r.get(1)?,
            payload_sha256: r.get(2)?,
            account: account.to_string(),
            producer: producer.to_string(),
            source_namespace: r.get(12)?,
            source_schema_version: r.get(13)?,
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

    // The sender and leases read only the active queue. A query for an
    // arbitrary destination instead evaluates that destination's receipts.
    let (source, order) = match destination {
        None => (
            "live_pending w CROSS JOIN observations o ON o.observation_uid=w.observation_uid",
            "w.producer_seq",
        ),
        Some(_) => ("observations o", "o.producer_seq"),
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT o.observation_uid,p.bytes,o.payload_sha256,o.generation,
                o.relation,o.local_key,o.record_uid,o.producer_seq,
                o.record_seq,o.prior_uid,o.observed_at_ms,o.attempts,
                g.source_namespace,g.schema_version
           FROM {source}
           JOIN source_generations g ON g.generation=o.generation
           JOIN payloads p ON p.payload_sha256=o.payload_sha256
          WHERE o.retained=1 AND o.rejected=0
            AND (?1 IS NULL OR NOT EXISTS (
                SELECT 1 FROM receipts r JOIN destinations d ON d.destination=r.destination
                AND d.active_incarnation=r.incarnation
                WHERE r.destination=?1
                  AND r.observation_uid=o.observation_uid
                  AND r.receipt_class='fact_received'
            ))
            AND NOT EXISTS (
                SELECT 1 FROM observations prev
                 WHERE prev.generation=o.generation AND prev.relation=o.relation
                   AND prev.local_key=o.local_key AND prev.record_seq<o.record_seq
                   AND prev.rejected=1
            )
            AND (?2=0 OR NOT EXISTS (
                SELECT 1 FROM delivery_leases l WHERE l.observation_uid=o.observation_uid
                  AND l.expires_at_ms>?3
            ))
          ORDER BY {order} LIMIT ?4"
    ))?;
    let rows = stmt.query_map(
        params![destination, exclude_active_leases, now_ms, limit_i64],
        map_row,
    )?;
    collect_bounded(rows, max_bytes)
}

/// Receipts may establish the first binding. Only reconciliation may replace it.
fn bind_destination(
    tx: &Transaction<'_>,
    destination: &str,
    incarnation: &str,
    now: i64,
    allow_rebind: bool,
) -> Result<(bool, Option<String>)> {
    let (prev_active_dest, prev_active_inc) = load_active_destination(tx)?;
    ensure!(
        prev_active_dest.is_some() == prev_active_inc.is_some(),
        "corrupt active destination metadata"
    );
    if !allow_rebind {
        if let (Some(active_dest), Some(active_inc)) = (&prev_active_dest, &prev_active_inc) {
            ensure!(
                active_dest == destination && active_inc == incarnation,
                "cannot acknowledge for stale or non-active destination/incarnation ({destination}, {incarnation}); active is ({active_dest}, {active_inc}); reconcile explicitly"
            );
        }
    }

    let existing_dest_inc: Option<String> = tx
        .prepare_cached("SELECT active_incarnation FROM destinations WHERE destination = ?1")?
        .query_row(params![destination], |r| r.get(0))
        .optional()?;

    let (incarnation_changed, previous_incarnation) = match existing_dest_inc {
        None => {
            tx.prepare_cached("INSERT INTO destinations (destination, active_incarnation, created_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?3)")?.execute(
                params![destination, incarnation, now],
            )?;
            tx.prepare_cached("INSERT INTO destination_incarnations (destination, incarnation, predecessor_incarnation, activated_at_ms)
                 VALUES (?1, ?2, NULL, ?3)")?.execute(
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
            tx.prepare_cached("UPDATE destinations SET updated_at_ms = ?1 WHERE destination = ?2")?
                .execute(params![now, destination])?;
            (prev_active_dest.as_deref() != Some(destination), Some(prev))
        }
        Some(prev) => {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO destination_incarnations (
                    destination, incarnation, predecessor_incarnation, activated_at_ms
                 ) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![destination, incarnation, prev, now])?;
            tx.prepare_cached(
                "UPDATE destinations
                    SET active_incarnation = ?1, updated_at_ms = ?2
                  WHERE destination = ?3",
            )?
            .execute(params![incarnation, now, destination])?;
            (true, Some(prev))
        }
    };

    tx.prepare_cached(
        "UPDATE journal_metadata
            SET active_destination = ?1, active_incarnation = ?2
          WHERE singleton = 1",
    )?
    .execute(params![destination, incarnation])?;

    Ok((incarnation_changed, previous_incarnation))
}

fn apply_receipts_in_tx(
    tx: &Transaction<'_>,
    destination: &str,
    incarnation: &str,
    class: ReceiptClass,
    ids: &[String],
    now: i64,
    allow_rebind: bool,
) -> Result<(ReceiptSummary, Option<String>)> {
    class.ensure_fact_proof()?;
    let unique_ids = dedup_preserve_order(ids);

    // Validate all UIDs exist before mutating destination or receipt state.
    for uid in &unique_ids {
        let exists: Option<i64> = tx
            .prepare_cached("SELECT 1 FROM observations WHERE observation_uid = ?1")?
            .query_row(params![uid], |r| r.get(0))
            .optional()?;
        if exists.is_none() {
            bail!("cannot acknowledge unknown observation uid: {uid}");
        }
    }

    let (incarnation_changed, previous_incarnation) =
        bind_destination(tx, destination, incarnation, now, allow_rebind)?;

    let mut newly_acked = 0usize;
    let mut already_acked = 0usize;

    for uid in &unique_ids {
        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO receipts (
                destination, incarnation, observation_uid, receipt_class, acked_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![destination, incarnation, uid, class.as_str(), now])?;
        if inserted > 0 {
            newly_acked += 1;
        } else {
            already_acked += 1;
        }

        tx.prepare_cached("DELETE FROM delivery_leases WHERE observation_uid = ?1")?
            .execute(params![uid])?;
        tx.prepare_cached("DELETE FROM delivery_rejections WHERE observation_uid = ?1")?
            .execute(params![uid])?;
        tx.prepare_cached(
            "UPDATE observations SET rejected = 0 WHERE observation_uid = ?1 AND rejected = 1",
        )?
        .execute(params![uid])?;
        tx.prepare_cached(
            "DELETE FROM unrecoverable_gaps
              WHERE destination = ?1 AND incarnation = ?2 AND observation_uid = ?3",
        )?
        .execute(params![destination, incarnation, uid])?;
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
                       AND r_old.receipt_class = 'fact_received'
                       AND NOT (r_old.destination = ?1 AND r_old.incarnation = ?2)
                )
                AND NOT EXISTS (
                    SELECT 1 FROM receipts r_cur
                     WHERE r_cur.destination = ?1
                       AND r_cur.incarnation = ?2
                       AND r_cur.observation_uid = o.observation_uid
                       AND r_cur.receipt_class = 'fact_received'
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
          ORDER BY first_seen_at_ms ASC, local_key ASC LIMIT 16",
    )?;
    let rows = stmt.query_map(params![generation, relation], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Evaluates bounded historical anchors and completeness to detect source replacement or shrinkage.
fn detect_replacement_reason(
    conn: &Connection,
    prior_heads: &[(String, String)],
    scan: &InventoryScan,
) -> Result<Option<ContinuityReason>> {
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
        return Ok(Some(ContinuityReason::Replacement));
    }
    if overlapping >= 4 && mismatched * 2 >= overlapping {
        return Ok(Some(ContinuityReason::AnchorMismatch));
    }
    // Even an empty range beyond the sampled prefix can have lost records.
    if scan.coverage_state == CoverageState::Complete
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM record_heads WHERE generation=? AND relation=? AND local_key BETWEEN ? AND ? LIMIT 1 OFFSET ?)",
            params![scan.generation,scan.relation,scan.range_start,scan.range_end,i64::try_from(scan.records.len())?],|r|r.get::<_,bool>(0))?
    {
        return Ok(Some(ContinuityReason::RangeShrank));
    }
    if scan.coverage_state == CoverageState::Complete
        && overlapping == 0
        && missing_in_full_scan == sample_limit
        && sample_limit > 0
    {
        return Ok(Some(ContinuityReason::Replacement));
    }

    Ok(None)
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
    validate_non_empty("range_start", range_start)?;
    validate_non_empty("range_end", range_end)?;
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
        source_namespace: r.get(12)?,
        source_schema_version: r.get(13)?,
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

fn validate_expected_empty_consistency(
    expected_sha256: Option<&str>,
    expected_len: Option<i64>,
) -> Result<()> {
    const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    match (expected_sha256, expected_len) {
        (Some(sha), Some(0)) if sha != EMPTY_SHA256 => {
            bail!(
                "contradictory missing declaration: asserted zero length with non-empty digest {sha}"
            );
        }
        (Some(EMPTY_SHA256), Some(len)) if len != 0 => {
            bail!(
                "contradictory missing declaration: empty-file digest with non-zero expected length {len}"
            );
        }
        _ => Ok(()),
    }
}

fn map_object_obligation_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ObjectObligation> {
    let state_str: String = r.get(6)?;
    let state = ObjectState::from_str_checked(&state_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                e.to_string(),
            )),
        )
    })?;
    Ok(ObjectObligation {
        obligation_id: r.get(0)?,
        observation_uid: r.get(1)?,
        slot: r.get(2)?,
        object_sha256: r.get(3)?,
        expected_byte_len: r.get(4)?,
        measured_byte_len: r.get(5)?,
        state,
        reason: r.get(7)?,
        created_at_ms: r.get(8)?,
        updated_at_ms: r.get(9)?,
    })
}

fn current_staged_object_bytes(conn: &Connection) -> Result<u64> {
    Ok(
        conn.query_row("SELECT staged_bytes FROM journal_metadata", [], |r| {
            r.get(0)
        })?,
    )
}

fn audited_staged_bytes(conn: &Connection) -> Result<u64> {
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
