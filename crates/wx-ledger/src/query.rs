//! Read-only query, filtering, period aggregation, and time-range slicing on a reconciled [`Report`].
//!
//! Centralizes accounting projection queries inside `wx-ledger` so HTTP/CLI layers stay thin.
use std::collections::BTreeSet;

use serde::Serialize;

use crate::model::{Report, Settlement, TxKind};
use crate::money::format_minor_amount;

/// Convert UTC Unix seconds into `"YYYY-MM"` for monthly ledger grouping.
pub fn unix_secs_to_month_utc(ts: i64) -> Option<String> {
    if ts == i64::MIN || !(-62_135_596_800..=253_402_300_799).contains(&ts) {
        return None;
    }
    let days = ts.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    Some(format!("{year:04}-{m:02}"))
}

/// Aggregated per-currency, optional-month summary over confirmed settlements in a [`Report`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeriodSummary {
    pub currency: String,
    pub scale: u8,
    pub month: Option<String>,
    pub months: Vec<String>,
    pub currencies: Vec<String>,
    pub expense_minor: i64,
    pub income_minor: i64,
    pub refund_minor: i64,
    pub net_expense_minor: i64,
    pub matched_count: usize,
    pub total_confirmed: usize,
    pub issue_count: usize,
    pub balance_verified: bool,
}

impl Report {
    /// Total number of surfaced review items across issues, pending refunds, fuzzy candidates,
    /// and parse errors.
    pub fn total_issue_count(&self) -> usize {
        self.issues.len()
            + self.pending_refund_allocations.len()
            + self.match_candidates.len()
            + self.parse_issues.len()
    }

    /// Compute monthly/currency totals over `confirmed_settlements`.
    pub fn period_summary(&self, month: Option<&str>, currency: Option<&str>) -> PeriodSummary {
        let mut months_set: BTreeSet<String> = BTreeSet::new();
        let mut currencies_set: BTreeSet<String> = BTreeSet::new();
        for s in &self.confirmed_settlements {
            if let Some(m) = s.occurred_at.and_then(unix_secs_to_month_utc) {
                months_set.insert(m);
            }
            currencies_set.insert(s.amount.currency.clone());
        }
        let months: Vec<String> = months_set.into_iter().rev().collect();
        let currencies: Vec<String> = if currencies_set.is_empty() {
            vec!["CNY".to_string()]
        } else {
            currencies_set.into_iter().collect()
        };

        let target_currency = currency
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_uppercase)
            .unwrap_or_else(|| currencies[0].clone());
        let target_month = month
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(str::to_string);

        let mut expense_minor = 0i64;
        let mut income_minor = 0i64;
        let mut refund_minor = 0i64;
        let mut scale = 2u8;
        let mut matched_count = 0usize;

        for s in &self.confirmed_settlements {
            if s.amount.currency != target_currency {
                continue;
            }
            if let Some(ref tm) = target_month {
                if s.occurred_at.and_then(unix_secs_to_month_utc).as_deref() != Some(tm.as_str()) {
                    continue;
                }
            }
            scale = s.amount.scale;
            matched_count += 1;
            match s.tx_kind {
                TxKind::Expense => expense_minor += s.amount.minor,
                TxKind::Income => income_minor += s.amount.minor,
                TxKind::Refund => refund_minor += s.amount.minor,
                _ => {}
            }
        }

        PeriodSummary {
            currency: target_currency,
            scale,
            month: target_month,
            months,
            currencies,
            expense_minor,
            income_minor,
            refund_minor,
            net_expense_minor: expense_minor - refund_minor,
            matched_count,
            total_confirmed: self.confirmed_settlements.len(),
            issue_count: self.total_issue_count(),
            balance_verified: self.balance_verified,
        }
    }

    /// Filter `confirmed_settlements` by optional month (`YYYY-MM`), currency, and case-insensitive
    /// substring query (matching counterparty, category, formatted amount, or `tx_kind`), sorted
    /// descending by `occurred_at` with deterministic `id` tie-breaking.
    pub fn filter_settlements(
        &self,
        month: Option<&str>,
        currency: Option<&str>,
        query: Option<&str>,
    ) -> Vec<&Settlement> {
        let target_month = month
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all");
        let target_currency = currency
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(str::to_uppercase);
        let q_low = query
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();

        let mut matched: Vec<&Settlement> = self
            .confirmed_settlements
            .iter()
            .filter(|s| {
                if let Some(ref cur) = target_currency {
                    if &s.amount.currency != cur {
                        return false;
                    }
                }
                if let Some(tm) = target_month {
                    if s.occurred_at.and_then(unix_secs_to_month_utc).as_deref() != Some(tm) {
                        return false;
                    }
                }
                if !q_low.is_empty() {
                    let amt = format_minor_amount(s.amount.minor, s.amount.scale);
                    let cp = s.counterparty.as_deref().unwrap_or("").to_lowercase();
                    let cat = s.category.as_deref().unwrap_or("").to_lowercase();
                    let kind = s.tx_kind.as_str();
                    if !(cp.contains(&q_low)
                        || cat.contains(&q_low)
                        || amt.contains(&q_low)
                        || kind.contains(&q_low))
                    {
                        return false;
                    }
                }
                true
            })
            .collect();
        matched.sort_by(|a, b| b.occurred_at.cmp(&a.occurred_at).then_with(|| a.id.cmp(&b.id)));
        matched
    }

    /// Return a cloned [`Report`] whose `confirmed_settlements` and `journal_entries` are restricted
    /// to the half-open timestamp window `[from, to)` for bounded exports.
    pub fn slice_time_range(&self, from: Option<i64>, to: Option<i64>) -> Report {
        let mut r = self.clone();
        let mut keep_ids = BTreeSet::new();
        r.confirmed_settlements.retain(|s| {
            let ok_from = from.is_none_or(|f| s.occurred_at.is_some_and(|ts| ts >= f));
            let ok_to = to.is_none_or(|t| s.occurred_at.is_some_and(|ts| ts < t));
            if ok_from && ok_to {
                keep_ids.insert(s.id.clone());
                true
            } else {
                false
            }
        });
        r.journal_entries.retain(|je| {
            je.settlement_id
                .as_deref()
                .is_some_and(|sid| keep_ids.contains(sid))
        });
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        reconcile, Direction, Money, Observation, ObservationStatus, ScopedId, WECHAT_PAY_PROVIDER,
    };

    #[test]
    fn period_summary_filter_and_time_slice_match_expected_totals() {
        let mut o1 = Observation::financial("o1");
        o1.occurred_at = Some(1_704_067_200); // 2024-01-01T00:00:00Z
        o1.tx_kind = TxKind::Expense;
        o1.direction = Direction::Outflow;
        o1.status = ObservationStatus::Confirmed;
        o1.amount = Some(Money::new("CNY", 5000).unwrap());
        o1.counterparty = Some("Coffee Shop".into());
        o1.identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "P1"));

        let mut o2 = Observation::financial("o2");
        o2.occurred_at = Some(1_706_745_600); // 2024-02-01T00:00:00Z
        o2.tx_kind = TxKind::Income;
        o2.direction = Direction::Inflow;
        o2.status = ObservationStatus::Confirmed;
        o2.amount = Some(Money::new("CNY", 12000).unwrap());
        o2.counterparty = Some("Client Ltd".into());
        o2.identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "P2"));

        let report = reconcile(&[o1, o2]).unwrap();
        let jan = report.period_summary(Some("2024-01"), Some("cny"));
        assert_eq!(jan.expense_minor, 5000);
        assert_eq!(jan.income_minor, 0);
        assert_eq!(jan.months, vec!["2024-02", "2024-01"]);

        let filtered = report.filter_settlements(None, Some("CNY"), Some("coffee"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].counterparty.as_deref(), Some("Coffee Shop"));

        let sliced = report.slice_time_range(Some(1_706_000_000), None);
        assert_eq!(sliced.confirmed_settlements.len(), 1);
        assert_eq!(sliced.journal_entries.len(), 1);
    }
}
