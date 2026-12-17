//! Pure personal ledger projection, statement parser, and exporter.
//!
//! Optional workspace crate for `wx-db` (see `ARCHITECTURE.md`):
//!
//! - **Pure & deterministic:** no I/O, clocks, or random IDs inside replay; any
//!   permutation of input [`Observation`]s yields the exact same [`Report`].
//! - **Typed scoped IDs:** authoritative provider payment IDs act as negative matches;
//!   merchant order IDs are scoped by merchant/issuer so distinct merchants never merge.
//! - **Visible uncertainty:** fuzzy/anonymous candidates and contradictions are surfaced
//!   explicitly rather than auto-posted or silently dropped.
//! - **Checked multi-currency accounting:** exact integer minor units with currency and
//!   scale, strict precision rejection (no silent truncation), per-currency totals with
//!   no dimensionless cross-currency sum, and balanced double-entry postings per currency.
//! - **Explicit refund allocations:** nonnegative, currency-compatible allocations with
//!   cumulative purchase/refund limits and zero arrival-order bias.
//!
//! ## Documented `Report` JSON shape (abbreviated example)
//!
//! ```json
//! {
//!   "confirmed_settlements": [
//!     {
//!       "id": "stl:...",
//!       "status": "confirmed",
//!       "tx_kind": "expense",
//!       "direction": "outflow",
//!       "occurred_at": 1742020200,
//!       "source_tz_offset": 28800,
//!       "amount": { "currency": "CNY", "scale": 2, "minor": 3300 },
//!       "counterparty": "Merchant Alpha",
//!       "identifiers": [
//!         { "provider": "wechat_pay", "scope": "provider", "kind": "payment_id", "value": "WX-PAY-001" },
//!         { "provider": "wechat_pay", "scope": "merchant:Merchant Alpha", "kind": "merchant_order_id", "value": "ORD-SHARED-1" }
//!       ],
//!       "supporting_observation_uids": ["obs:..."],
//!       "applied_revision_uids": [],
//!       "status_history": [{ "observation_uid": "obs:...", "status": "confirmed", "raw_status": "支付成功", "authoritative_source": true }]
//!     }
//!   ],
//!   "non_confirmed_settlements": [],
//!   "refund_allocations": [],
//!   "pending_refund_allocations": [],
//!   "match_candidates": [],
//!   "rejected_matches": [],
//!   "journal_entries": [
//!     {
//!       "id": "je:...",
//!       "settlement_id": "stl:...",
//!       "postings": [
//!         { "account": "Expenses:Uncategorized", "amount": { "currency": "CNY", "scale": 2, "minor": 3300 } },
//!         { "account": "Assets:WeChat:Wallet", "amount": { "currency": "CNY", "scale": 2, "minor": -3300 } }
//!       ],
//!       "balance_by_currency": { "CNY": 0 }
//!     }
//!   ],
//!   "totals_by_currency": {
//!     "CNY": {
//!       "currency": "CNY",
//!       "scale": 2,
//!       "confirmed_settlement_count": 1,
//!       "confirmed_expense_minor": 3300,
//!       "confirmed_refund_minor": 0,
//!       "confirmed_net_expense_minor": 3300,
//!       "journal_balance": { "currency": "CNY", "scale": 2, "posting_count": 2, "net_posting_sum_minor": 0, "balanced": true }
//!     }
//!   },
//!   "balance_verified": true,
//!   "decisions": [],
//!   "parse_issues": [],
//!   "statement_controls": [],
//!   "issues": [],
//!   "stats": { "input_observations": 1, "confirmed_settlements": 1, "journal_entries": 1 }
//! }
//! ```

#![forbid(unsafe_code)]

pub mod csv;
pub mod export;
pub mod ids;
pub mod model;
pub mod money;
pub mod query;
pub mod reconcile;

#[cfg(test)]
mod tests;

pub use csv::{parse_statement, PARSER_VERSION, WECHAT_CSV_TZ_OFFSET_SECS, WECHAT_PAY_PROVIDER};
pub use ids::{deterministic_id, merchant_scope, IdKind, ScopedId};
pub use model::{
    AllocationSource, AnchorRef, CurrencyBalanceCheck, CurrencySummary, DecisionOutcome,
    DecisionStatus, Direction, FxLeg, Issue, IssueKind, JournalEntry, ManualRevision,
    ManualRevisionOp, MatchCandidate, MatchCandidateKind, Observation, ObservationKind,
    ObservationStatus, ParseIssue, ParseIssueCode, ParseIssueRecord, PendingRefundAllocation,
    PendingRefundStatus, Posting, ReconcileStats, RefundAllocation, RejectedMatch,
    RejectedMatchReason, Report, Settlement, SettlementStatus, SourceLocator, StatementControl,
    StatementControlBucket, StatementControlReport, StatusRecord, TxKind,
};
pub use money::{currency_scale, format_minor_amount, Money, MoneyError};
pub use query::{unix_secs_to_month_utc, PeriodSummary};
pub use reconcile::reconcile;
