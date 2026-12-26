//! Read-only query, filtering, period aggregation, and time-range slicing on a reconciled [`Report`].
//!
//! Centralizes accounting projection queries inside `wx-ledger` so HTTP/CLI layers stay thin.
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::model::{
    CurrencyBalanceCheck, CurrencySummary, JournalEntry, Report, Settlement, SettlementStatus,
    TxKind,
};
use crate::money::{currency_scale, format_minor_amount};

/// Convert Unix seconds into `"YYYY-MM"` in the given local timezone offset (`tz_offset_secs`,
/// e.g. `28_800` for `+08:00`), using the same civil date arithmetic as `export.rs`.
pub fn unix_secs_to_month_with_offset(ts: i64, tz_offset_secs: i32) -> Option<String> {
    if !(-86_340..=86_340).contains(&tz_offset_secs) {
        return None;
    }
    let local_secs = ts.checked_add(tz_offset_secs as i64)?;
    if !(-62_135_596_800..=253_402_300_799).contains(&local_secs) {
        return None;
    }
    let days = local_secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
    Some(format!("{year:04}-{m:02}"))
}

fn settlement_month(s: &Settlement) -> Option<String> {
    s.occurred_at
        .and_then(|ts| unix_secs_to_month_with_offset(ts, s.source_tz_offset))
}

fn in_time_range(occurred_at: Option<i64>, after: Option<i64>, before: Option<i64>) -> bool {
    let ok_from = after.is_none_or(|f| occurred_at.is_some_and(|ts| ts >= f));
    let ok_to = before.is_none_or(|t| occurred_at.is_some_and(|ts| ts < t));
    ok_from && ok_to
}

fn recompute_totals_by_currency(
    confirmed: &[Settlement],
    non_confirmed: &[Settlement],
    journal_entries: &[JournalEntry],
) -> (BTreeMap<String, CurrencySummary>, bool) {
    fn ensure_summary<'a>(
        map: &'a mut BTreeMap<String, CurrencySummary>,
        currency: &str,
        scale: u8,
    ) -> &'a mut CurrencySummary {
        map.entry(currency.to_string())
            .or_insert_with(|| CurrencySummary {
                currency: currency.to_string(),
                scale,
                confirmed_settlement_count: 0,
                confirmed_expense_minor: 0,
                confirmed_income_minor: 0,
                confirmed_refund_minor: 0,
                confirmed_net_expense_minor: 0,
                confirmed_internal_transfer_minor: 0,
                confirmed_investment_minor: 0,
                confirmed_reversal_minor: 0,
                confirmed_discount_minor: 0,
                confirmed_fee_minor: 0,
                pending_minor: 0,
                disputed_minor: 0,
                failed_minor: 0,
                unconfirmed_minor: 0,
                journal_balance: CurrencyBalanceCheck {
                    currency: currency.to_string(),
                    scale,
                    posting_count: 0,
                    net_posting_sum_minor: 0,
                    balanced: true,
                },
            })
    }

    let mut totals: BTreeMap<String, CurrencySummary> = BTreeMap::new();
    for s in confirmed {
        let entry = ensure_summary(&mut totals, &s.amount.currency, s.amount.scale);
        entry.confirmed_settlement_count += 1;
        match s.tx_kind {
            TxKind::Expense => {
                entry.confirmed_expense_minor =
                    entry.confirmed_expense_minor.saturating_add(s.amount.minor);
            }
            TxKind::Income => {
                entry.confirmed_income_minor =
                    entry.confirmed_income_minor.saturating_add(s.amount.minor);
            }
            TxKind::Refund => {
                entry.confirmed_refund_minor =
                    entry.confirmed_refund_minor.saturating_add(s.amount.minor);
            }
            TxKind::InternalTransfer => {
                entry.confirmed_internal_transfer_minor = entry
                    .confirmed_internal_transfer_minor
                    .saturating_add(s.amount.minor);
            }
            TxKind::Investment => {
                entry.confirmed_investment_minor = entry
                    .confirmed_investment_minor
                    .saturating_add(s.amount.minor);
            }
            TxKind::Reversal => {
                entry.confirmed_reversal_minor = entry
                    .confirmed_reversal_minor
                    .saturating_add(s.amount.minor);
            }
        }
        if let Some(ref d) = s.discount {
            entry.confirmed_discount_minor =
                entry.confirmed_discount_minor.saturating_add(d.minor);
        }
        if let Some(ref f) = s.fee {
            entry.confirmed_fee_minor = entry.confirmed_fee_minor.saturating_add(f.minor);
        }
    }

    for s in non_confirmed {
        let entry = ensure_summary(&mut totals, &s.amount.currency, s.amount.scale);
        match s.status {
            SettlementStatus::Pending => {
                entry.pending_minor = entry.pending_minor.saturating_add(s.amount.minor);
            }
            SettlementStatus::Disputed => {
                entry.disputed_minor = entry.disputed_minor.saturating_add(s.amount.minor);
            }
            SettlementStatus::Failed => {
                entry.failed_minor = entry.failed_minor.saturating_add(s.amount.minor);
            }
            SettlementStatus::Unconfirmed => {
                entry.unconfirmed_minor = entry.unconfirmed_minor.saturating_add(s.amount.minor);
            }
            SettlementStatus::Confirmed => {}
        }
    }

    let mut all_entries_balanced = true;
    for je in journal_entries {
        if je.balance_by_currency.values().any(|&v| v != 0) {
            all_entries_balanced = false;
        }
        for p in &je.postings {
            let summary = ensure_summary(&mut totals, &p.amount.currency, p.amount.scale);
            summary.journal_balance.posting_count += 1;
            summary.journal_balance.net_posting_sum_minor = summary
                .journal_balance
                .net_posting_sum_minor
                .saturating_add(p.amount.minor);
        }
    }

    let mut all_currencies_balanced = true;
    for summary in totals.values_mut() {
        summary.confirmed_net_expense_minor = summary
            .confirmed_expense_minor
            .saturating_sub(summary.confirmed_refund_minor);
        summary.journal_balance.balanced = summary.journal_balance.net_posting_sum_minor == 0;
        if !summary.journal_balance.balanced {
            all_currencies_balanced = false;
        }
    }

    (totals, all_entries_balanced && all_currencies_balanced)
}

/// Per-month confirmed totals for a single currency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MonthlyTotals {
    pub expense_minor: i64,
    pub income_minor: i64,
    pub refund_minor: i64,
    pub count: usize,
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
    pub by_month: BTreeMap<String, MonthlyTotals>,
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
        self.period_summary_in_range(month, currency, None, None)
    }

    /// Compute monthly/currency totals over `confirmed_settlements` restricted to an optional
    /// half-open timestamp window `[after, before)`.
    pub fn period_summary_in_range(
        &self,
        month: Option<&str>,
        currency: Option<&str>,
        after: Option<i64>,
        before: Option<i64>,
    ) -> PeriodSummary {
        let mut months_set: BTreeSet<String> = BTreeSet::new();
        let mut currencies_set: BTreeSet<String> = BTreeSet::new();
        for s in &self.confirmed_settlements {
            if let Some(m) = settlement_month(s) {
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
        let mut scale = currency_scale(&target_currency).unwrap_or(2);
        let mut matched_count = 0usize;
        let mut by_month: BTreeMap<String, MonthlyTotals> = BTreeMap::new();

        for s in &self.confirmed_settlements {
            if s.amount.currency != target_currency {
                continue;
            }
            if !in_time_range(s.occurred_at, after, before) {
                continue;
            }
            scale = s.amount.scale;
            let sm = settlement_month(s);
            if let Some(ref mkey) = sm {
                let mb = by_month.entry(mkey.clone()).or_default();
                mb.count += 1;
                match s.tx_kind {
                    TxKind::Expense => mb.expense_minor += s.amount.minor,
                    TxKind::Income => mb.income_minor += s.amount.minor,
                    TxKind::Refund => mb.refund_minor += s.amount.minor,
                    _ => {}
                }
            }
            if let Some(ref tm) = target_month {
                if sm.as_deref() != Some(tm.as_str()) {
                    continue;
                }
            }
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
            by_month,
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
        self.filter_settlements_in_range(month, currency, query, None, None)
    }

    /// Filter `confirmed_settlements` by optional month (`YYYY-MM`), currency, case-insensitive
    /// substring query, and half-open timestamp window `[after, before)`.
    pub fn filter_settlements_in_range(
        &self,
        month: Option<&str>,
        currency: Option<&str>,
        query: Option<&str>,
        after: Option<i64>,
        before: Option<i64>,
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
                if !in_time_range(s.occurred_at, after, before) {
                    return false;
                }
                if let Some(tm) = target_month {
                    if settlement_month(s).as_deref() != Some(tm) {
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

    /// Return a cloned [`Report`] whose settlements, journal entries, refund allocations, and
    /// per-currency totals are restricted to the half-open timestamp window `[from, to)` for
    /// consistent bounded exports.
    pub fn slice_time_range(&self, from: Option<i64>, to: Option<i64>) -> Report {
        let mut r = self.clone();
        let mut keep_ids = BTreeSet::new();
        r.confirmed_settlements.retain(|s| {
            if in_time_range(s.occurred_at, from, to) {
                keep_ids.insert(s.id.clone());
                true
            } else {
                false
            }
        });
        r.non_confirmed_settlements
            .retain(|s| in_time_range(s.occurred_at, from, to));
        r.journal_entries
            .retain(|je| keep_ids.contains(&je.settlement_id));
        r.refund_allocations.retain(|a| {
            keep_ids.contains(&a.refund_settlement_id)
                && keep_ids.contains(&a.purchase_settlement_id)
        });
        let (totals_by_currency, balance_verified) = recompute_totals_by_currency(
            &r.confirmed_settlements,
            &r.non_confirmed_settlements,
            &r.journal_entries,
        );
        r.totals_by_currency = totals_by_currency;
        r.balance_verified = balance_verified;
        r.stats.confirmed_settlements = r.confirmed_settlements.len();
        r.stats.pending_settlements = r
            .non_confirmed_settlements
            .iter()
            .filter(|s| s.status == SettlementStatus::Pending)
            .count();
        r.stats.failed_settlements = r
            .non_confirmed_settlements
            .iter()
            .filter(|s| s.status == SettlementStatus::Failed)
            .count();
        r.stats.disputed_settlements = r
            .non_confirmed_settlements
            .iter()
            .filter(|s| s.status == SettlementStatus::Disputed)
            .count();
        r.stats.unconfirmed_settlements = r
            .non_confirmed_settlements
            .iter()
            .filter(|s| s.status == SettlementStatus::Unconfirmed)
            .count();
        r.stats.refund_allocations = r.refund_allocations.len();
        r.stats.journal_entries = r.journal_entries.len();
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
        assert_eq!(sliced.totals_by_currency["CNY"].confirmed_expense_minor, 0);
        assert_eq!(
            sliced.totals_by_currency["CNY"].confirmed_income_minor,
            12000
        );
    }

    #[test]
    fn month_grouping_respects_source_tz_offset_at_cst_month_boundary() {
        // 2024-01-31T17:00:00Z == 2024-02-01T01:00:00+08:00
        let ts = 1_706_720_400;
        assert_eq!(
            unix_secs_to_month_with_offset(ts, 28_800).as_deref(),
            Some("2024-02")
        );
        assert_eq!(
            unix_secs_to_month_with_offset(ts, 0).as_deref(),
            Some("2024-01")
        );

        let mut o = Observation::financial("cst-boundary");
        o.occurred_at = Some(ts);
        o.source_tz_offset = 28_800;
        o.tx_kind = TxKind::Expense;
        o.direction = Direction::Outflow;
        o.status = ObservationStatus::Confirmed;
        o.amount = Some(Money::new("CNY", 4200).unwrap());
        o.counterparty = Some("Midnight Diner".into());
        o.identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "P-CST-1"));

        let report = reconcile(&[o]).unwrap();
        let feb = report.period_summary(Some("2024-02"), Some("CNY"));
        assert_eq!(feb.months, vec!["2024-02"]);
        assert_eq!(feb.matched_count, 1);
        assert_eq!(feb.expense_minor, 4200);

        let jan = report.period_summary(Some("2024-01"), Some("CNY"));
        assert_eq!(jan.matched_count, 0);
        assert_eq!(jan.expense_minor, 0);

        let feb_rows = report.filter_settlements(Some("2024-02"), Some("CNY"), None);
        assert_eq!(feb_rows.len(), 1);

        let mut csv = Vec::new();
        crate::export::write_csv(&report, &mut csv).unwrap();
        let csv_text = String::from_utf8(csv).unwrap();
        assert!(csv_text.contains("2024-02-01T01:00:00+08:00"));
    }

    #[test]
    fn period_summary_uses_iso4217_scale_when_zero_rows_match_jpy() {
        let mut o = Observation::financial("jpy-1");
        o.occurred_at = Some(1_704_067_200);
        o.tx_kind = TxKind::Expense;
        o.direction = Direction::Outflow;
        o.status = ObservationStatus::Confirmed;
        o.amount = Some(Money::new("JPY", 1500).unwrap());
        o.identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "P-JPY-1"));

        let report = reconcile(&[o]).unwrap();
        let empty_jpy = report.period_summary(Some("2024-03"), Some("JPY"));
        assert_eq!(empty_jpy.matched_count, 0);
        assert_eq!(empty_jpy.scale, 0);

        let empty_kwd = report.period_summary(Some("2024-03"), Some("KWD"));
        assert_eq!(empty_kwd.scale, 3);
    }

    #[test]
    fn slice_time_range_prunes_refund_allocations_and_recomputes_totals() {
        let mut purchase = Observation::financial("buy-1");
        purchase.occurred_at = Some(1_704_153_600); // 2024-01-02T00:00:00Z
        purchase.tx_kind = TxKind::Expense;
        purchase.direction = Direction::Outflow;
        purchase.status = ObservationStatus::Confirmed;
        purchase.amount = Some(Money::new("CNY", 10_000).unwrap());
        purchase.counterparty = Some("Shop".into());
        purchase
            .identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "PAY-1"));

        let mut refund = Observation::financial("ref-1");
        refund.occurred_at = Some(1_706_832_000); // 2024-02-02T00:00:00Z
        refund.tx_kind = TxKind::Refund;
        refund.direction = Direction::Inflow;
        refund.status = ObservationStatus::Confirmed;
        refund.amount = Some(Money::new("CNY", 3_000).unwrap());
        refund.counterparty = Some("Shop".into());
        refund
            .identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "REF-1"));
        refund
            .identifiers
            .push(ScopedId::original_payment_id(WECHAT_PAY_PROVIDER, "PAY-1"));

        let mut feb_expense = Observation::financial("buy-2");
        feb_expense.occurred_at = Some(1_706_918_400); // 2024-02-03T00:00:00Z
        feb_expense.tx_kind = TxKind::Expense;
        feb_expense.direction = Direction::Outflow;
        feb_expense.status = ObservationStatus::Confirmed;
        feb_expense.amount = Some(Money::new("CNY", 2_500).unwrap());
        feb_expense.counterparty = Some("Bookstore".into());
        feb_expense
            .identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "PAY-2"));

        let report = reconcile(&[purchase, refund, feb_expense]).unwrap();
        assert_eq!(report.refund_allocations.len(), 1);
        assert_eq!(
            report.totals_by_currency["CNY"].confirmed_expense_minor,
            12_500
        );
        assert_eq!(
            report.totals_by_currency["CNY"].confirmed_refund_minor,
            3_000
        );

        // Slice to February only: purchase in January is excluded, so cross-boundary refund
        // allocation must be pruned and totals recomputed for February rows only.
        let feb_only = report.slice_time_range(Some(1_706_745_600), None);
        assert_eq!(feb_only.confirmed_settlements.len(), 2);
        assert_eq!(feb_only.refund_allocations.len(), 0);
        assert_eq!(feb_only.stats.refund_allocations, 0);
        assert!(feb_only.balance_verified);
        let feb_cny = &feb_only.totals_by_currency["CNY"];
        assert_eq!(feb_cny.confirmed_settlement_count, 2);
        assert_eq!(feb_cny.confirmed_expense_minor, 2_500);
        assert_eq!(feb_cny.confirmed_refund_minor, 3_000);
        assert_eq!(feb_cny.confirmed_net_expense_minor, -500);
        assert!(feb_cny.journal_balance.balanced);

        let mut csv = Vec::new();
        crate::export::write_csv(&feb_only, &mut csv).unwrap();
        let csv_text = String::from_utf8(csv).unwrap();
        assert!(!csv_text.contains("purchase:stl:"));

        let mut bean = Vec::new();
        crate::export::write_beancount(&feb_only, &mut bean).unwrap();
    }
}
