//! Domain types for V2 ledger observations, owner revisions, and reconciliation reports.
//!
//! All types are pure data structures with deterministic serialization and zero I/O.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ledger::ids::ScopedId;
use crate::ledger::money::Money;

/// High-level kind of an input [`Observation`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ObservationKind {
    /// A financial observation from a statement, payment receipt, or contextual message.
    #[default]
    Financial,
    /// An explicit owner decision or manual revision bound to stable anchors.
    ManualRevision,
    /// File-level statement control totals without an attached row (used when a statement has zero rows).
    StatementControl,
}

/// Economic classification of a financial observation or settlement.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum TxKind {
    #[default]
    Expense,
    Income,
    Refund,
    InternalTransfer,
    Investment,
    Reversal,
}

impl TxKind {
    /// Stable lowercase identifier.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expense => "expense",
            Self::Income => "income",
            Self::Refund => "refund",
            Self::InternalTransfer => "internal_transfer",
            Self::Investment => "investment",
            Self::Reversal => "reversal",
        }
    }
}

/// Explicit cashflow direction relative to the account owner.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    #[default]
    Outflow,
    Inflow,
    Neutral,
}

/// Lifecycle confirmation status of a raw financial observation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ObservationStatus {
    /// Confirmed settled movement of funds.
    #[default]
    Confirmed,
    /// Processing / awaiting confirmation; not yet settled.
    Pending,
    /// Explicitly failed, cancelled, closed, or unpaid.
    Failed,
    /// Contextual / anonymous / unrecognized status requiring review before posting.
    Unconfirmed,
    /// Raw source row could not be parsed validly (e.g. unsupported currency precision).
    Unparseable,
}

/// File and row coordinates of an observation within a source statement.
///
/// Identifies where an observation came from within one file; never serves as economic
/// transaction identity across overlapping statements.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SourceLocator {
    pub file_id: String,
    pub row_no: usize,
}

/// Explicit foreign-exchange target leg for a multi-currency conversion settlement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FxLeg {
    /// Settled target amount in destination currency.
    pub target_amount: Money,
    /// Optional target asset account name.
    #[serde(default)]
    pub target_account: Option<String>,
    /// Versioned exchange rate string (e.g. `"7.2500"`).
    pub rate: String,
    /// Effective date of the rate (e.g. `"2025-03-15"`).
    pub rate_date: String,
    /// Rate source identifier (e.g. `"wechat_fx_settlement"`).
    pub rate_source: String,
    /// Optional rounding policy label (e.g. `"half_even"`).
    #[serde(default)]
    pub rounding_policy: Option<String>,
}

/// Typed code for a row-level parse failure preserved rather than silently dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParseIssueCode {
    UnsupportedPrecision,
    MalformedAmount,
    InvalidTimestamp,
    UnknownCurrency,
    InvalidRow,
}

/// Preserved parse error anchored to the original raw observation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ParseIssue {
    pub code: ParseIssueCode,
    pub raw_value: String,
    pub message: String,
}

/// Declared count and monetary total for one direction bucket in a statement preamble.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StatementControlBucket {
    pub count: usize,
    pub total: Money,
}

/// File-level control totals parsed from a statement header/preamble.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StatementControl {
    pub file_id: String,
    #[serde(default)]
    pub declared_total_rows: Option<usize>,
    #[serde(default)]
    pub declared_income: Option<StatementControlBucket>,
    #[serde(default)]
    pub declared_expense: Option<StatementControlBucket>,
    #[serde(default)]
    pub declared_neutral: Option<StatementControlBucket>,
}

/// Stable anchor reference used by owner manual revisions.
///
/// Anchors never depend on rebuild-local IDs, parser versions, or arrival order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "anchor_type", content = "value", rename_all = "snake_case")]
pub enum AnchorRef {
    /// Targets a specific immutable observation UID.
    ObservationUid(String),
    /// Targets every observation carrying this typed scoped identifier.
    ScopedId(ScopedId),
    /// Targets a specific statement file and row coordinate.
    SourceLocator(SourceLocator),
}

/// Owner-authored revision operation persisted independently of parser interpretations.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ManualRevisionOp {
    /// Assign or explicitly clear (`category: None`) the category and tags for a target.
    SetCategory {
        target: AnchorRef,
        category: Option<String>,
        #[serde(default)]
        tags: Vec<String>,
    },
    /// Explicitly confirm an unconfirmed or anonymous candidate so it enters confirmed totals.
    ConfirmCandidate {
        target: AnchorRef,
        #[serde(default)]
        note: Option<String>,
    },
    /// Atomically merge multiple target anchors into one settlement.
    /// Remains pending if any target is missing; never partially applies.
    MergeTargets {
        targets: Vec<AnchorRef>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Durable negative assertion preventing the named targets from being merged.
    SplitTargets {
        targets: Vec<AnchorRef>,
        #[serde(default)]
        note: Option<String>,
    },
    /// Explicitly allocate a refund (full or partial nonnegative amount) to a purchase settlement.
    LinkRefund {
        refund_target: AnchorRef,
        purchase_target: AnchorRef,
        /// Optional partial allocation in minor units; defaults to the full refund amount.
        #[serde(default)]
        amount_minor: Option<i64>,
    },
    /// Resolve a contradictory/disputed cluster by selecting the authoritative observation UID.
    ResolveConflict {
        target: AnchorRef,
        chosen_observation_uid: String,
        #[serde(default)]
        note: Option<String>,
    },
    /// Post an explicit manual journal adjustment entry. Must balance to zero per currency.
    PostAdjustment {
        description: String,
        occurred_at: i64,
        #[serde(default)]
        source_tz_offset: i32,
        postings: Vec<Posting>,
    },
}

/// Envelope for an owner manual revision, supporting explicit supersession without wall-clock guesses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ManualRevision {
    /// Optional UID of an earlier manual revision explicitly superseded by this command.
    #[serde(default)]
    pub supersedes: Option<String>,
    /// Owner command operation.
    pub op: ManualRevisionOp,
}

fn default_true() -> bool {
    true
}

/// Immutable input fact consumed by [`crate::ledger::reconcile`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    /// Immutable unique observation identifier.
    pub uid: String,
    /// Financial observation vs. manual revision vs. standalone statement control.
    #[serde(default)]
    pub kind: ObservationKind,
    /// Version of the parser/adapter that produced this observation (provenance only).
    #[serde(default)]
    pub parser_version: String,
    /// Source file and row coordinates, when extracted from a statement file.
    #[serde(default)]
    pub locator: Option<SourceLocator>,
    /// Business timestamp in UTC Unix seconds.
    #[serde(default)]
    pub occurred_at: Option<i64>,
    /// Source timezone offset in seconds (e.g. `28_800` for `+08:00`).
    #[serde(default)]
    pub source_tz_offset: i32,
    /// Original raw timestamp string from the source.
    #[serde(default)]
    pub raw_time: Option<String>,
    /// Transaction classification.
    #[serde(default)]
    pub tx_kind: TxKind,
    /// Explicit cashflow direction.
    #[serde(default)]
    pub direction: Direction,
    /// Source-reported lifecycle confirmation status.
    #[serde(default)]
    pub status: ObservationStatus,
    /// Original raw status text from the source.
    #[serde(default)]
    pub raw_status: Option<String>,
    /// Checked integer money amount in minor units, currency, and scale.
    #[serde(default)]
    pub amount: Option<Money>,
    /// Original raw monetary text retained verbatim (especially on precision errors).
    #[serde(default)]
    pub raw_amount: Option<String>,
    /// Optional instant discount / coupon amount (same currency, nonnegative).
    #[serde(default)]
    pub discount: Option<Money>,
    /// Optional explicit service / withdrawal fee (same currency, nonnegative).
    #[serde(default)]
    pub fee: Option<Money>,
    /// Optional foreign-exchange target leg.
    #[serde(default)]
    pub fx_leg: Option<FxLeg>,
    /// Typed, provider- and scope-qualified external identifiers.
    #[serde(default)]
    pub identifiers: Vec<ScopedId>,
    /// Merchant or counterparty name.
    #[serde(default)]
    pub counterparty: Option<String>,
    /// Item or transaction description.
    #[serde(default)]
    pub description: Option<String>,
    /// Payment method or funding account description.
    #[serde(default)]
    pub pay_method: Option<String>,
    /// Optional accounting category.
    #[serde(default)]
    pub category: Option<String>,
    /// Optional tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional remark.
    #[serde(default)]
    pub remark: Option<String>,
    /// `true` for authoritative settlement sources (e.g. billing statements);
    /// `false` for contextual/informational observations (e.g. chat cards or anonymous notes).
    #[serde(default = "default_true")]
    pub authoritative_source: bool,
    /// Preserved parse error if the raw row could not be validly interpreted.
    #[serde(default)]
    pub parse_issue: Option<ParseIssue>,
    /// File-level control total metadata attached from the source statement preamble.
    #[serde(default)]
    pub statement_control: Option<StatementControl>,
    /// Manual revision payload when `kind == ObservationKind::ManualRevision`.
    #[serde(default)]
    pub manual_revision: Option<ManualRevision>,
}

impl Observation {
    /// Construct a financial [`Observation`] with default optional fields.
    pub fn financial(uid: impl Into<String>) -> Self {
        Self {
            uid: uid.into(),
            kind: ObservationKind::Financial,
            parser_version: String::new(),
            locator: None,
            occurred_at: None,
            source_tz_offset: 0,
            raw_time: None,
            tx_kind: TxKind::Expense,
            direction: Direction::Outflow,
            status: ObservationStatus::Confirmed,
            raw_status: None,
            amount: None,
            raw_amount: None,
            discount: None,
            fee: None,
            fx_leg: None,
            identifiers: Vec::new(),
            counterparty: None,
            description: None,
            pay_method: None,
            category: None,
            tags: Vec::new(),
            remark: None,
            authoritative_source: true,
            parse_issue: None,
            statement_control: None,
            manual_revision: None,
        }
    }

    /// Construct an owner manual-revision [`Observation`].
    pub fn manual_revision(
        uid: impl Into<String>,
        op: ManualRevisionOp,
        supersedes: Option<String>,
    ) -> Self {
        let mut obs = Self::financial(uid);
        obs.kind = ObservationKind::ManualRevision;
        obs.manual_revision = Some(ManualRevision { supersedes, op });
        obs
    }
}

/// Resolved status of a projected economic settlement cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementStatus {
    Confirmed,
    Pending,
    Failed,
    Disputed,
    Unconfirmed,
}

/// Recorded source status provenance entry on a [`Settlement`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StatusRecord {
    pub observation_uid: String,
    pub status: ObservationStatus,
    pub raw_status: Option<String>,
    pub authoritative_source: bool,
}

/// Canonical resolved economic settlement projected from one or more supporting observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settlement {
    /// Deterministic, replay-stable settlement identifier.
    pub id: String,
    pub status: SettlementStatus,
    pub tx_kind: TxKind,
    pub direction: Direction,
    pub occurred_at: Option<i64>,
    pub source_tz_offset: i32,
    pub amount: Money,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discount: Option<Money>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee: Option<Money>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx_leg: Option<FxLeg>,
    pub counterparty: Option<String>,
    pub description: Option<String>,
    pub pay_method: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub remark: Option<String>,
    pub identifiers: Vec<ScopedId>,
    pub supporting_observation_uids: Vec<String>,
    pub applied_revision_uids: Vec<String>,
    pub status_history: Vec<StatusRecord>,
}

/// Provenance of a [`RefundAllocation`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AllocationSource {
    /// Matched deterministically via typed scoped identifier (e.g. `OriginalPaymentId` or merchant-scoped `MerchantOrderId`).
    DeterministicIdMatch { via: ScopedId },
    /// Explicitly linked by an owner `ManualRevision::LinkRefund`.
    ManualRevision { revision_uid: String },
}

/// Typed, nonnegative, currency-compatible allocation linking a confirmed refund to a confirmed purchase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundAllocation {
    /// Deterministic allocation identifier.
    pub id: String,
    pub refund_settlement_id: String,
    pub purchase_settlement_id: String,
    /// Allocated refund magnitude (strictly positive, same currency & scale as both settlements).
    pub allocated: Money,
    /// Cumulative allocated amount against the purchase after all valid allocations.
    pub purchase_cumulative_allocated_minor: i64,
    /// Total confirmed purchase amount (hard upper bound on cumulative allocations).
    pub purchase_limit_minor: i64,
    pub source: AllocationSource,
}

/// Status of a confirmed refund whose purchase allocation is unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingRefundStatus {
    /// No confirmed purchase matching a hard identifier was found.
    PendingPurchase,
    /// Multiple candidate purchases matched; requires owner disambiguation.
    AmbiguousTarget,
    /// Requested allocation(s) exceeded the purchase's cumulative refund limit.
    ExcessRejected,
    /// Candidate purchase had an incompatible currency or scale.
    CurrencyMismatch,
}

/// Confirmed refund settlement whose purchase allocation is pending or rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRefundAllocation {
    pub refund_settlement_id: String,
    pub refund_amount: Money,
    pub unallocated_minor: i64,
    pub status: PendingRefundStatus,
    pub candidate_purchase_ids: Vec<String>,
    pub reason: String,
}

/// Category of an uncertain match surfaced for owner review (never auto-merged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchCandidateKind {
    /// Unconfirmed / contextual / anonymous observation possibly matching a confirmed settlement.
    UnconfirmedToConfirmed,
    /// Unlinked refund possibly matching a confirmed purchase by fuzzy heuristics.
    FuzzyRefundTarget,
    /// Multiple hard-matched purchases competing for a single refund.
    AmbiguousRefundTarget,
}

/// Review candidate surfaced when evidence is uncertain or incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchCandidate {
    pub id: String,
    pub kind: MatchCandidateKind,
    pub left_settlement_id: String,
    pub right_settlement_id: String,
    pub reason: String,
}

/// Reason why a potential merge between two settlements was explicitly rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectedMatchReason {
    /// Distinct authoritative provider payment IDs act as a negative match despite shared raw order string.
    DistinctAuthoritativePaymentIds,
    /// Owner recorded a durable `SplitTargets` negative assertion.
    ExplicitOwnerSplit,
}

/// Visible record of a rejected merge (e.g. R15 same raw merchant order across distinct payment IDs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedMatch {
    pub left_settlement_id: String,
    pub right_settlement_id: String,
    pub shared_raw_order_id: Option<String>,
    pub reason: RejectedMatchReason,
    pub detail: String,
}

/// Single double-entry accounting leg.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Posting {
    pub account: String,
    pub amount: Money,
}

/// Balanced double-entry journal entry projected from a confirmed settlement or manual adjustment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    /// Deterministic journal entry identifier.
    pub id: String,
    /// Source settlement ID (`None` for standalone manual adjustments).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_id: Option<String>,
    pub occurred_at: Option<i64>,
    pub source_tz_offset: i32,
    pub description: String,
    pub supporting_observation_uids: Vec<String>,
    pub applied_revision_uids: Vec<String>,
    pub postings: Vec<Posting>,
    /// Per-currency sum of postings in minor units (every entry MUST be `0`).
    pub balance_by_currency: BTreeMap<String, i64>,
}

/// Per-currency journal balance verification result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrencyBalanceCheck {
    pub currency: String,
    pub scale: u8,
    pub posting_count: usize,
    pub net_posting_sum_minor: i64,
    pub balanced: bool,
}

/// Per-currency financial summary. Never combined across currencies without an explicit FX policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrencySummary {
    pub currency: String,
    pub scale: u8,
    pub confirmed_settlement_count: usize,
    pub confirmed_expense_minor: i64,
    pub confirmed_income_minor: i64,
    pub confirmed_refund_minor: i64,
    /// `confirmed_expense_minor - confirmed_refund_minor` (checked integer arithmetic).
    pub confirmed_net_expense_minor: i64,
    pub confirmed_internal_transfer_minor: i64,
    pub confirmed_investment_minor: i64,
    pub confirmed_reversal_minor: i64,
    pub confirmed_discount_minor: i64,
    pub confirmed_fee_minor: i64,
    /// Sum of `Pending` settlement amounts (excluded from confirmed totals).
    pub pending_minor: i64,
    /// Sum of `Disputed` settlement amounts (excluded from confirmed totals).
    pub disputed_minor: i64,
    /// Sum of `Failed` settlement amounts (excluded from confirmed totals).
    pub failed_minor: i64,
    /// Sum of `Unconfirmed` / anonymous candidate amounts (excluded from confirmed totals).
    pub unconfirmed_minor: i64,
    pub journal_balance: CurrencyBalanceCheck,
}

/// Resolution lifecycle status of an owner manual revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Applied,
    Pending,
    Superseded,
    Conflict,
    Rejected,
}

/// Outcome recorded for every owner manual revision in the input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOutcome {
    pub revision_uid: String,
    pub status: DecisionStatus,
    pub resolved_settlement_ids: Vec<String>,
    pub detail: Option<String>,
}

/// Typed classification for reconciliation issues, conflicts, and unresolved differences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    ConflictingObservationUid,
    ParseError,
    InvalidAmount,
    AmountContradiction,
    StatusContradiction,
    UnconfirmedCandidate,
    ExcessRefundAllocation,
    AmbiguousRefundTarget,
    CurrencyMismatchRefund,
    PendingRefundAllocation,
    ConflictingDecision,
    UnbalancedManualEntry,
    StatementControlMismatch,
}

/// Explicit visible diagnostic for any conflict, parse failure, ambiguity, or policy rejection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub id: String,
    pub kind: IssueKind,
    pub message: String,
    pub observation_uids: Vec<String>,
    pub settlement_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_minor: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_minor: Option<i64>,
}

/// Preserved unparseable statement row retained visibly in [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseIssueRecord {
    pub observation_uid: String,
    pub locator: Option<SourceLocator>,
    pub raw_time: Option<String>,
    pub raw_amount: Option<String>,
    pub issue: ParseIssue,
}

/// Reconciliation verification against a statement file's declared preamble control totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatementControlReport {
    pub file_id: String,
    pub declared_total_rows: Option<usize>,
    pub observed_total_rows: usize,
    pub unparseable_rows: usize,
    pub matches_control_totals: bool,
    pub discrepancies: Vec<String>,
}

/// High-level counts for quick inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileStats {
    pub input_observations: usize,
    pub duplicate_uid_deliveries: usize,
    pub confirmed_settlements: usize,
    pub pending_settlements: usize,
    pub failed_settlements: usize,
    pub disputed_settlements: usize,
    pub unconfirmed_settlements: usize,
    pub parse_error_observations: usize,
    pub refund_allocations: usize,
    pub pending_refund_allocations: usize,
    pub match_candidates: usize,
    pub rejected_matches: usize,
    pub journal_entries: usize,
    pub issues: usize,
}

/// Complete deterministic V2 ledger projection report returned by [`crate::ledger::reconcile`].
///
/// Contains NO dimensionless cross-currency sum: every monetary total is strictly grouped
/// by ISO-4217 currency in `totals_by_currency`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Confirmed settlements eligible for accounting totals and balanced journal entries.
    pub confirmed_settlements: Vec<Settlement>,
    /// Non-confirmed settlements (`Pending`, `Failed`, `Disputed`, `Unconfirmed`) kept separate and visible.
    pub non_confirmed_settlements: Vec<Settlement>,
    /// Explicit, nonnegative, cumulative-limit-checked refund allocations.
    pub refund_allocations: Vec<RefundAllocation>,
    /// Confirmed refunds whose purchase allocation is pending, ambiguous, mismatched, or excess-rejected.
    pub pending_refund_allocations: Vec<PendingRefundAllocation>,
    /// Uncertain / fuzzy matches surfaced for owner review (never auto-merged).
    pub match_candidates: Vec<MatchCandidate>,
    /// Explicitly rejected merges (e.g. distinct authoritative payment IDs sharing a raw merchant order).
    pub rejected_matches: Vec<RejectedMatch>,
    /// Balanced double-entry journal entries with full provenance.
    pub journal_entries: Vec<JournalEntry>,
    /// Per-currency financial totals and balance checks (no dimensionless sum across currencies).
    pub totals_by_currency: BTreeMap<String, CurrencySummary>,
    /// `true` if and only if every journal entry and every currency balances exactly to zero.
    pub balance_verified: bool,
    /// Lifecycle outcomes of all owner manual revisions.
    pub decisions: Vec<DecisionOutcome>,
    /// Preserved row-level parse issues (e.g. unsupported currency precision).
    pub parse_issues: Vec<ParseIssueRecord>,
    /// Verification against file-level statement control totals when declared.
    pub statement_controls: Vec<StatementControlReport>,
    /// All visible conflicts, ambiguities, limit rejections, and discrepancies.
    pub issues: Vec<Issue>,
    /// Summary counts.
    pub stats: ReconcileStats,
}
