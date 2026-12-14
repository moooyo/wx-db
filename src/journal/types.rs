//! Public data types for the V2 producer journal and receipt contract.

use serde::{Deserialize, Serialize};

/// Durability level represented by an archive receipt.
///
/// Receipt classes are validated per subject (fact vs. object) rather than by a numeric rank.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptClass {
    /// Authoritative structured fact committed by the destination archive.
    FactReceived,
    /// Referenced immutable object bytes verified and bound at the destination.
    ObjectVerified,
    /// Covered by an independent backup manifest.
    BackupCovered,
    /// Verified by an independent restore drill.
    RestoreVerified,
}

impl ReceiptClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FactReceived => "fact_received",
            Self::ObjectVerified => "object_verified",
            Self::BackupCovered => "backup_covered",
            Self::RestoreVerified => "restore_verified",
        }
    }

    pub fn ensure_fact_proof(self) -> anyhow::Result<()> {
        match self {
            Self::FactReceived => Ok(()),
            Self::ObjectVerified => {
                anyhow::bail!("wrong receipt subject: `object_verified` cannot acknowledge facts")
            }
            Self::BackupCovered | Self::RestoreVerified => anyhow::bail!(
                "unproven receipt class `{}`: independent backup/restore proof is not implemented and cannot confirm facts",
                self.as_str()
            ),
        }
    }

    pub fn ensure_object_proof(self) -> anyhow::Result<()> {
        match self {
            Self::ObjectVerified => Ok(()),
            Self::FactReceived => anyhow::bail!(
                "wrong receipt subject: `fact_received` cannot acknowledge object obligations"
            ),
            Self::BackupCovered | Self::RestoreVerified => anyhow::bail!(
                "unproven receipt class `{}`: independent backup/restore proof is not implemented and cannot confirm objects",
                self.as_str()
            ),
        }
    }

    pub fn from_str_checked(value: &str) -> anyhow::Result<Self> {
        match value {
            "fact_received" => Ok(Self::FactReceived),
            "object_verified" => Ok(Self::ObjectVerified),
            "backup_covered" => Ok(Self::BackupCovered),
            "restore_verified" => Ok(Self::RestoreVerified),
            other => anyhow::bail!("unknown receipt class: {other}"),
        }
    }
}

/// Pending delivery item carrying immutable observation identity, bytes and producer lineage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub uid: String,
    pub payload: Vec<u8>,
    pub payload_sha256: String,
    pub account: String,
    pub producer: String,
    pub source_namespace: String,
    pub source_schema_version: String,
    pub generation: String,
    pub relation: String,
    pub local_key: String,
    pub record_uid: String,
    pub producer_seq: i64,
    pub record_seq: i64,
    pub prior_uid: Option<String>,
    pub observed_at_ms: i64,
    pub attempts: u32,
}

/// Lightweight metadata for a recorded observation (preserved even after payload compaction).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationMeta {
    pub uid: String,
    pub producer_seq: i64,
    pub prior_uid: Option<String>,
    pub record_uid: String,
    pub generation: String,
    pub relation: String,
    pub local_key: String,
    pub record_seq: i64,
    pub payload_sha256: String,
    pub payload_len: usize,
    pub observed_at_ms: i64,
    pub retained: bool,
    pub rejected: bool,
    pub attempts: u32,
}

/// Retained last-observed state for a physical record within a source generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordHead {
    pub generation: String,
    pub relation: String,
    pub local_key: String,
    pub record_uid: String,
    pub last_observation_uid: String,
    pub last_payload_sha256: String,
    pub record_seq: i64,
    pub first_seen_at_ms: i64,
    pub last_seen_at_ms: i64,
}

/// Bounded delivery batch claimed in a short transaction so network I/O never holds the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryLease {
    pub lease_id: String,
    pub claimed_at_ms: i64,
    pub expires_at_ms: i64,
    pub items: Vec<Item>,
}

/// Reason a source generation was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuityReason {
    Initial,
    Replacement,
    AnchorMismatch,
    RangeShrank,
    SchemaChanged,
    UncertainProvisional,
    Manual,
}

impl ContinuityReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Replacement => "replacement",
            Self::AnchorMismatch => "anchor_mismatch",
            Self::RangeShrank => "range_shrank",
            Self::SchemaChanged => "schema_changed",
            Self::UncertainProvisional => "uncertain_provisional",
            Self::Manual => "manual",
        }
    }

    pub fn from_str_checked(value: &str) -> anyhow::Result<Self> {
        match value {
            "initial" => Ok(Self::Initial),
            "replacement" => Ok(Self::Replacement),
            "anchor_mismatch" => Ok(Self::AnchorMismatch),
            "range_shrank" => Ok(Self::RangeShrank),
            "schema_changed" => Ok(Self::SchemaChanged),
            "uncertain_provisional" => Ok(Self::UncertainProvisional),
            "manual" => Ok(Self::Manual),
            other => anyhow::bail!("unknown continuity reason: {other}"),
        }
    }
}

/// Descriptor used to register a source generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationSpec {
    pub generation: String,
    pub source_namespace: String,
    pub predecessor: Option<String>,
    pub reason: ContinuityReason,
    pub provisional: bool,
    pub schema_version: String,
}

/// Persisted source generation record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationInfo {
    pub generation: String,
    pub source_namespace: String,
    pub predecessor: Option<String>,
    pub reason: ContinuityReason,
    pub provisional: bool,
    pub schema_version: String,
    pub created_at_ms: i64,
}

/// Sampled historical anchor used to verify continuity across scans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorSample {
    pub local_key: String,
    pub payload_sha256: String,
}

/// Outcome of comparing sampled source anchors against retained heads of a generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuityCheck {
    pub generation: String,
    pub relation: String,
    pub continuous: bool,
    pub checked_anchors: usize,
    pub mismatched_keys: Vec<String>,
    pub missing_historical_keys: Vec<String>,
    pub suggested_reason: Option<ContinuityReason>,
}

/// Pre-persistence capture policy applied before any raw payload is written to the journal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturePolicy {
    /// Relation names excluded from capture (blocked scopes never persist raw payloads).
    pub excluded_relations: Vec<String>,
}

impl CapturePolicy {
    pub fn is_relation_excluded(&self, relation: &str) -> bool {
        self.excluded_relations.iter().any(|r| r == relation)
    }
}

/// Coverage classification for a scanned range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    Complete,
    Partial,
    Failed,
    Excluded,
}

impl CoverageState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Excluded => "excluded",
        }
    }

    pub fn from_str_checked(value: &str) -> anyhow::Result<Self> {
        match value {
            "complete" => Ok(Self::Complete),
            "partial" => Ok(Self::Partial),
            "failed" => Ok(Self::Failed),
            "excluded" => Ok(Self::Excluded),
            other => anyhow::bail!("unknown coverage state: {other}"),
        }
    }
}

/// Synthetic record input for transactional inventory ingestion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecordInput {
    pub local_key: String,
    pub payload: Vec<u8>,
}

/// Transactional synthetic source scan input covering a declared range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryScan {
    pub source_namespace: String,
    pub generation: String,
    pub schema_version: String,
    pub relation: String,
    pub range_start: String,
    pub range_end: String,
    pub cursor_value: Option<String>,
    pub coverage_state: CoverageState,
    pub policy_version: String,
    pub diagnostics: Option<String>,
    /// When true, verify continuity against retained heads of `generation` before writing;
    /// if discontinuity is detected, automatically branch a new provisional generation.
    pub detect_replacement: bool,
    pub records: Vec<SourceRecordInput>,
}

/// Result of a transactional inventory scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryOutcome {
    pub effective_generation: String,
    pub generation_branched: bool,
    pub continuity_reason: Option<ContinuityReason>,
    pub batch_id: i64,
    pub range_id: i64,
    pub coverage_state: CoverageState,
    pub cursor_advanced: bool,
    pub scanned_count: usize,
    pub mutated_count: usize,
    pub unchanged_count: usize,
    pub excluded_count: usize,
    pub minted_uids: Vec<String>,
}

/// Input to record an explicit coverage range outside `ingest_inventory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageRangeInput {
    pub generation: String,
    pub relation: String,
    pub range_start: String,
    pub range_end: String,
    pub state: CoverageState,
    pub scanned_count: usize,
    pub mutated_count: usize,
    pub policy_version: String,
    pub diagnostics: Option<String>,
}

/// Persisted coverage range declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageRange {
    pub source_namespace: String,
    pub source_schema_version: String,
    pub range_id: i64,
    pub batch_id: Option<i64>,
    pub generation: String,
    pub relation: String,
    pub range_start: String,
    pub range_end: String,
    pub state: CoverageState,
    pub scanned_count: usize,
    pub mutated_count: usize,
    pub policy_version: String,
    pub diagnostics: Option<String>,
    pub recorded_at_ms: i64,
}

/// Separate space budgets and metadata reserve protecting receipts and compaction under pressure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceBudget {
    pub max_fact_bytes: u64,
    pub max_object_bytes: u64,
    pub metadata_reserve_bytes: u64,
}

impl Default for SpaceBudget {
    fn default() -> Self {
        Self {
            max_fact_bytes: 512 * 1024 * 1024,
            max_object_bytes: 2 * 1024 * 1024 * 1024,
            metadata_reserve_bytes: 8 * 1024 * 1024,
        }
    }
}

impl SpaceBudget {
    /// Maximum payload bytes allowed for facts while keeping the metadata reserve intact.
    pub fn effective_fact_payload_limit(self) -> u64 {
        self.max_fact_bytes
            .saturating_sub(self.metadata_reserve_bytes)
    }
}

/// Summary returned by receipt application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptSummary {
    pub destination: String,
    pub incarnation: String,
    pub receipt_class: ReceiptClass,
    pub newly_acked: usize,
    pub already_acked: usize,
    pub incarnation_changed: bool,
}

/// Out-of-order pending gap preceding the highest acknowledged producer sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapItem {
    pub uid: String,
    pub producer_seq: i64,
    pub generation: String,
    pub relation: String,
    pub local_key: String,
    pub retained: bool,
    pub rejected: bool,
}

/// Previously acknowledged observation that was compacted locally and is absent from a restored destination incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrecoverableGap {
    pub destination: String,
    pub incarnation: String,
    pub previous_incarnation: String,
    pub uid: String,
    pub producer_seq: i64,
    pub record_uid: String,
    pub generation: String,
    pub relation: String,
    pub local_key: String,
    pub payload_sha256: String,
    pub detected_at_ms: i64,
}

/// Receipt and gap status for a destination archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestinationStatus {
    pub destination: String,
    pub active_incarnation: String,
    pub acked_count: usize,
    pub contiguous_watermark_seq: i64,
    pub highest_acked_seq: Option<i64>,
    pub pending_gaps: Vec<GapItem>,
    pub trailing_pending_count: usize,
    pub unrecoverable_gaps: Vec<UnrecoverableGap>,
}

/// Result of reconciling a destination after an incarnation change or restore drill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub destination: String,
    pub previous_incarnation: Option<String>,
    pub new_incarnation: String,
    pub incarnation_changed: bool,
    pub already_present_count: usize,
    pub reoffered_uids: Vec<String>,
    pub unrecoverable_gaps: Vec<UnrecoverableGap>,
}

/// Result of compacting acknowledged observation payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactReport {
    pub compacted_observations: usize,
    pub removed_payloads: usize,
    pub freed_bytes: u64,
    pub retained_heads: usize,
}

/// Durable diagnostic record for a rejected delivery item (never silently deleted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedItem {
    pub uid: String,
    pub producer_seq: i64,
    pub destination: String,
    pub incarnation: String,
    pub code: String,
    pub message: String,
    pub permanent: bool,
    pub rejected_at_ms: i64,
    pub attempts: u32,
}

/// Lifecycle state of an object obligation in the producer journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectState {
    Staged,
    Missing,
    Reclaimed,
}

impl ObjectState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Staged => "staged",
            Self::Missing => "missing",
            Self::Reclaimed => "reclaimed",
        }
    }

    pub fn from_str_checked(value: &str) -> anyhow::Result<Self> {
        match value {
            "staged" => Ok(Self::Staged),
            "missing" => Ok(Self::Missing),
            "reclaimed" => Ok(Self::Reclaimed),
            other => anyhow::bail!("unknown object state: {other}"),
        }
    }
}

/// Result of durably staging object bytes locally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedObject {
    pub obligation_id: String,
    pub observation_uid: String,
    pub slot: String,
    pub object_sha256: String,
    pub byte_len: u64,
    pub staged_path: String,
}

/// Independent object delivery obligation tracked separately from fact receipts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectObligation {
    pub obligation_id: String,
    pub observation_uid: String,
    pub slot: String,
    pub object_sha256: Option<String>,
    /// Optional asserted byte length declared before staging (distinct from measured length).
    pub expected_byte_len: Option<u64>,
    /// Measured logical byte length once staged (`None` while missing; `Some(0)` for an empty file).
    pub measured_byte_len: Option<u64>,
    pub state: ObjectState,
    pub reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Lifecycle transition recorded for an object obligation (retains prior missing evidence after closure).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObjectObligationEventKind {
    DeclaredMissing,
    Staged,
    Reclaimed,
}

impl ObjectObligationEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeclaredMissing => "declared_missing",
            Self::Staged => "staged",
            Self::Reclaimed => "reclaimed",
        }
    }

    pub fn from_str_checked(value: &str) -> anyhow::Result<Self> {
        match value {
            "declared_missing" => Ok(Self::DeclaredMissing),
            "staged" => Ok(Self::Staged),
            "reclaimed" => Ok(Self::Reclaimed),
            other => anyhow::bail!("unknown object obligation event kind: {other}"),
        }
    }
}

/// Append-only evidence record for an object obligation's lifecycle transitions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectObligationEvent {
    pub event_id: i64,
    pub obligation_id: String,
    pub kind: ObjectObligationEventKind,
    pub object_sha256: Option<String>,
    pub expected_byte_len: Option<u64>,
    pub measured_byte_len: Option<u64>,
    pub reason: Option<String>,
    pub recorded_at_ms: i64,
}

/// Persistent per-destination retry state for a failing staged object obligation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRetryState {
    pub destination: String,
    pub incarnation: String,
    pub obligation_id: String,
    pub consecutive_failures: u32,
    pub next_attempt_at_ms: i64,
    pub last_attempt_at_ms: i64,
    pub last_error: String,
}

/// Delivery readiness and deferred object retry summary for one destination incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundPlan {
    pub pending_facts: bool,
    pub pending_coverage: bool,
    pub ready_object: bool,
    pub failed_objects: usize,
    pub waiting_objects: usize,
    pub next_retry_at_ms: Option<i64>,
}

impl OutboundPlan {
    pub fn has_ready_work(&self) -> bool {
        self.pending_facts || self.pending_coverage || self.ready_object
    }
}

/// Result of reclaiming verified staged object files after the grace period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReclaimReport {
    pub reclaimed_obligations: usize,
    pub removed_files: usize,
    pub removed_orphan_files: usize,
    pub freed_bytes: u64,
}

/// Content-free operational diagnostics for the producer journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalDiagnostics {
    pub account: String,
    pub producer: String,
    pub active_destination: Option<String>,
    pub active_incarnation: Option<String>,
    pub total_observations: usize,
    pub retained_observations: usize,
    /// Distinct retained payloads, not the size of the database or its WAL.
    pub retained_payload_bytes: u64,
    pub pending_items: usize,
    pub pending_payload_bytes: u64,
    pub oldest_pending_observed_at_ms: Option<i64>,
    pub active_leases: usize,
    pub rejected_items: usize,
    pub retained_heads: usize,
    pub pending_objects: usize,
    /// Unconfirmed staged obligations with at least one recorded delivery failure
    /// for the active destination incarnation.
    pub failed_objects: usize,
    /// Unconfirmed staged obligations currently waiting in retry backoff
    /// for the active destination incarnation.
    pub waiting_objects: usize,
    /// Earliest scheduled retry timestamp among waiting staged obligations.
    pub next_object_retry_at_ms: Option<i64>,
    /// Retained attachment facts with no staged, missing or reclaimed obligation.
    pub unstaged_attachments: usize,
    pub missing_objects: usize,
    pub staged_object_bytes: u64,
    /// Distinct staged bytes with at least one unconfirmed binding. Not wire bytes remaining.
    pub pending_staged_bytes: u64,
    pub staging_intents: u64,
    pub reserved_object_bytes: u64,
    pub unrecoverable_gap_count: usize,
    pub incomplete_coverage_ranges: usize,
    pub pending_coverage: usize,
    pub rejected_coverage: usize,
    pub space_budget: SpaceBudget,
    pub capacity: super::Capacity,
}

/// Result of running a journal integrity and content-digest audit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditReport {
    pub sqlite_integrity_ok: bool,
    pub foreign_keys_ok: bool,
    pub verified_payloads: usize,
    pub verified_staged_objects: usize,
    pub issues: Vec<String>,
}
