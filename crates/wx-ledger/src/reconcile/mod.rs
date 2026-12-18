//! Pure, deterministic, permutation-invariant V2 ledger reconciliation engine.
//!
//! Guarantees:
//! - Arrival-order independence: any permutation of `observations` produces the exact same `Report`.
//! - Typed scoped identity: distinct authoritative payment IDs act as negative matches.
//! - Visible uncertainty: fuzzy matches generate review candidates, never automatic postings.
//! - Checked integer arithmetic per currency: zero floating-point math and no dimensionless cross-currency sums.
//! - Explicit refund allocations with nonnegative magnitudes, currency compatibility, and cumulative limits.
//! - Balanced double-entry postings verified per currency on every journal entry and globally.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{anyhow, Result};

use crate::ids::{deterministic_id, IdKind, ScopedId};
use crate::model::{
    AllocationSource, CurrencyBalanceCheck, CurrencySummary, Direction, Issue, IssueKind,
    JournalEntry, MatchCandidate, MatchCandidateKind, Observation, ObservationKind,
    ObservationStatus, ParseIssueRecord, PendingRefundAllocation, PendingRefundStatus, Posting,
    ReconcileStats, RefundAllocation, RejectedMatch, RejectedMatchReason, Report, Settlement,
    SettlementStatus, StatementControl, StatementControlBucket, StatementControlReport,
    StatusRecord, TxKind,
};
use crate::money::{currency_scale, Money};

mod journal;
mod refunds;
mod settlements;

use journal::*;
use refunds::*;
use settlements::*;

/// Reconcile a slice of immutable [`Observation`] records into a deterministic V2 [`Report`].
///
/// This function is pure (no I/O, no wall-clock calls, no random IDs) and invariant under
/// any permutation of `observations`.
pub fn reconcile(observations: &[Observation]) -> Result<Report> {
    let input_observations = observations.len();

    // -------------------------------------------------------------------------
    // Step 1: Canonicalize and deduplicate by immutable Observation.uid
    // -------------------------------------------------------------------------
    let mut by_uid: BTreeMap<&str, Vec<&Observation>> = BTreeMap::new();
    for obs in observations {
        by_uid.entry(obs.uid.as_str()).or_default().push(obs);
    }

    let mut duplicate_uid_deliveries = 0usize;
    let mut issues: Vec<Issue> = Vec::new();
    let mut financial_all: Vec<&Observation> = Vec::new();
    let mut statement_controls_by_file: BTreeMap<String, StatementControl> = BTreeMap::new();
    let mut control_conflicts: BTreeSet<String> = BTreeSet::new();

    for (uid, group) in &by_uid {
        let first = group[0];
        let all_equal = group.iter().skip(1).all(|other| *other == first);
        if !all_equal {
            issues.push(make_issue(
                IssueKind::ConflictingObservationUid,
                format!(
                    "conflicting payloads received under identical observation uid '{uid}'; excluded from confirmed projection"
                ),
                vec![(*uid).to_string()],
                vec![],
                None,
                None,
                None,
            ));
            continue;
        }
        if group.len() > 1 {
            duplicate_uid_deliveries += group.len() - 1;
        }

        if let Some(ref ctrl) = first.statement_control {
            match statement_controls_by_file.get(&ctrl.file_id) {
                None => {
                    statement_controls_by_file.insert(ctrl.file_id.clone(), ctrl.clone());
                }
                Some(existing) if existing != ctrl => {
                    control_conflicts.insert(ctrl.file_id.clone());
                }
                Some(_) => {}
            }
        }

        match first.kind {
            ObservationKind::Financial => financial_all.push(first),
            ObservationKind::StatementControl => {}
        }
    }

    // -------------------------------------------------------------------------
    // Step 2: Separate parse errors and invalid monetary observations
    // -------------------------------------------------------------------------
    let mut parse_issues: Vec<ParseIssueRecord> = Vec::new();
    let mut valid_financial: BTreeMap<String, &Observation> = BTreeMap::new();
    let mut all_file_rows: BTreeMap<String, Vec<&Observation>> = BTreeMap::new();

    for obs in &financial_all {
        if let Some(ref loc) = obs.locator {
            all_file_rows
                .entry(loc.file_id.clone())
                .or_default()
                .push(*obs);
        }

        if obs.status == ObservationStatus::Unparseable || obs.parse_issue.is_some() {
            if let Some(ref pi) = obs.parse_issue {
                parse_issues.push(ParseIssueRecord {
                    observation_uid: obs.uid.clone(),
                    locator: obs.locator.clone(),
                    raw_time: obs.raw_time.clone(),
                    raw_amount: obs.raw_amount.clone(),
                    issue: pi.clone(),
                });
                issues.push(make_issue(
                    IssueKind::ParseError,
                    pi.message.clone(),
                    vec![obs.uid.clone()],
                    vec![],
                    None,
                    None,
                    None,
                ));
            } else {
                issues.push(make_issue(
                    IssueKind::ParseError,
                    format!(
                        "observation '{}' marked unparseable without parse_issue details",
                        obs.uid
                    ),
                    vec![obs.uid.clone()],
                    vec![],
                    None,
                    None,
                    None,
                ));
            }
            continue;
        }

        if let Err(msg) = validate_observation_money(obs) {
            issues.push(make_issue(
                IssueKind::InvalidAmount,
                msg,
                vec![obs.uid.clone()],
                vec![],
                obs.amount.as_ref().map(|m| m.currency.clone()),
                None,
                obs.amount.as_ref().map(|m| m.minor),
            ));
            continue;
        }

        valid_financial.insert(obs.uid.clone(), *obs);
    }

    // -------------------------------------------------------------------------
    // Step 3: Deterministic clustering into economic settlement components
    // -------------------------------------------------------------------------
    let obs_uids: Vec<String> = valid_financial.keys().cloned().collect();
    let mut adjacency: BTreeMap<String, BTreeSet<String>> = obs_uids
        .iter()
        .map(|u| (u.clone(), BTreeSet::new()))
        .collect();

    // Index observations by authoritative ScopedId.
    let mut by_auth_id: BTreeMap<ScopedId, Vec<String>> = BTreeMap::new();
    for (uid, obs) in &valid_financial {
        for sid in &obs.identifiers {
            if sid.is_authoritative() && !sid.value.is_empty() {
                by_auth_id.entry(sid.clone()).or_default().push(uid.clone());
            }
        }
    }

    for uids in by_auth_id.values() {
        for i in 0..uids.len() {
            for j in (i + 1)..uids.len() {
                let a = &uids[i];
                let b = &uids[j];
                let obs_a = valid_financial[a];
                let obs_b = valid_financial[b];
                if has_conflicting_authoritative_ids(obs_a, obs_b) {
                    continue;
                }
                adjacency.entry(a.clone()).or_default().insert(b.clone());
                adjacency.entry(b.clone()).or_default().insert(a.clone());
            }
        }
    }

    // Extract connected components deterministically.
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut clusters: Vec<Vec<String>> = Vec::new();
    for uid in &obs_uids {
        if !visited.insert(uid.clone()) {
            continue;
        }
        let mut comp = Vec::new();
        let mut queue = VecDeque::new();
        queue.push_back(uid.clone());
        while let Some(curr) = queue.pop_front() {
            comp.push(curr.clone());
            if let Some(neighbors) = adjacency.get(&curr) {
                for next in neighbors {
                    if visited.insert(next.clone()) {
                        queue.push_back(next.clone());
                    }
                }
            }
        }
        comp.sort();
        clusters.push(comp);
    }

    // -------------------------------------------------------------------------
    // Step 4: Project each cluster into a Settlement
    // -------------------------------------------------------------------------
    let mut settlements_by_id: BTreeMap<String, Settlement> = BTreeMap::new();
    for comp in &clusters {
        let comp_obs: Vec<&Observation> = comp.iter().map(|u| valid_financial[u]).collect();
        let settlement_id = compute_settlement_id(&comp_obs);
        let settlement = build_settlement(&settlement_id, &comp_obs, &mut issues);
        settlements_by_id.insert(settlement_id, settlement);
    }

    // -------------------------------------------------------------------------
    // Step 4b: Visible rejected merges & uncertain review candidates
    // -------------------------------------------------------------------------
    let mut rejected_matches: Vec<RejectedMatch> = Vec::new();
    let mut match_candidates: Vec<MatchCandidate> = Vec::new();

    // Detect R15-style negative matches in O(N log N): index authoritative settlements by
    // (tx_kind, raw_merchant_order) so only genuinely order-colliding pairs are compared.
    let settlements: Vec<&Settlement> = settlements_by_id.values().collect();
    let mut by_merchant_order: BTreeMap<(TxKind, &str), Vec<usize>> = BTreeMap::new();
    let mut unconfirmed_fuzzy_cands: Vec<&Settlement> = Vec::new();

    for (idx, s) in settlements.iter().enumerate() {
        let mut has_nonempty_auth = false;
        let mut has_any_auth = false;
        let mut raw_orders: Vec<&str> = Vec::new();

        for sid in &s.identifiers {
            if sid.is_authoritative() {
                has_any_auth = true;
                if !sid.value.is_empty() {
                    has_nonempty_auth = true;
                }
            }
            if sid.kind == IdKind::MerchantOrderId && !sid.value.is_empty() {
                raw_orders.push(sid.value.as_str());
            }
        }

        if has_nonempty_auth && !raw_orders.is_empty() {
            raw_orders.sort_unstable();
            raw_orders.dedup();
            for order in raw_orders {
                by_merchant_order
                    .entry((s.tx_kind, order))
                    .or_default()
                    .push(idx);
            }
        }

        if s.status == SettlementStatus::Unconfirmed && !has_any_auth {
            unconfirmed_fuzzy_cands.push(*s);
        }
    }

    let mut r15_candidate_pairs: BTreeSet<(usize, usize)> = BTreeSet::new();
    for indices in by_merchant_order.values() {
        if indices.len() < 2 {
            continue;
        }
        for a in 0..indices.len() {
            for b in (a + 1)..indices.len() {
                r15_candidate_pairs.insert((indices[a], indices[b]));
            }
        }
    }

    for (i, j) in r15_candidate_pairs {
        let s1 = settlements[i];
        let s2 = settlements[j];
        if let Some(shared_order) = shared_raw_merchant_order(s1, s2) {
            if settlements_have_distinct_payment_ids(s1, s2) {
                rejected_matches.push(RejectedMatch {
                    left_settlement_id: s1.id.clone(),
                    right_settlement_id: s2.id.clone(),
                    shared_raw_order_id: Some(shared_order.clone()),
                    reason: RejectedMatchReason::DistinctAuthoritativePaymentIds,
                    detail: format!(
                        "distinct authoritative payment IDs prevent merging settlements sharing raw merchant order '{shared_order}'"
                    ),
                });
            }
        }
    }

    // Detect uncertain fuzzy match between an Unconfirmed candidate (without authoritative ID)
    // and a Confirmed settlement via a deterministic (tx_kind, amount) + time-window index.
    if !unconfirmed_fuzzy_cands.is_empty() {
        let confirmed_fuzzy_index = ConfirmedFuzzyIndex::build(&settlements);
        for cand in unconfirmed_fuzzy_cands {
            confirmed_fuzzy_index.emit_fuzzy_candidates(cand, &mut match_candidates);
        }
    }

    // -------------------------------------------------------------------------
    // Step 5: Explicit refund allocations with cumulative limits & no arrival-order bias
    // -------------------------------------------------------------------------
    let mut purchase_allocated: BTreeMap<String, i64> = BTreeMap::new();
    let mut raw_allocations: Vec<RawAllocation> = Vec::new();
    let mut pending_refund_allocations: Vec<PendingRefundAllocation> = Vec::new();

    let confirmed_purchases: Vec<&Settlement> = settlements_by_id
        .values()
        .filter(|s| s.status == SettlementStatus::Confirmed && s.tx_kind == TxKind::Expense)
        .collect();
    let confirmed_refunds: Vec<&Settlement> = settlements_by_id
        .values()
        .filter(|s| s.status == SettlementStatus::Confirmed && s.tx_kind == TxKind::Refund)
        .collect();

    for p in &confirmed_purchases {
        purchase_allocated.insert(p.id.clone(), 0);
    }

    // Group single-candidate automatic requests by purchase_id to enforce cumulative limits
    // without arrival-order bias.
    let mut auto_requests_by_purchase: BTreeMap<String, Vec<(&Settlement, ScopedId)>> =
        BTreeMap::new();

    if !confirmed_refunds.is_empty() {
        let purchase_index = PurchaseIndex::build(&confirmed_purchases);

        for refund in &confirmed_refunds {
            let hard_matches = purchase_index.find_hard_candidates(refund);

            match hard_matches.len() {
                0 => {
                    // Refund is confirmed even while its purchase allocation is pending.
                    let fuzzy_ids =
                        purchase_index.emit_fuzzy_candidates(refund, &mut match_candidates);
                    pending_refund_allocations.push(PendingRefundAllocation {
                        refund_settlement_id: refund.id.clone(),
                        refund_amount: refund.amount.clone(),
                        unallocated_minor: refund.amount.minor,
                        status: PendingRefundStatus::PendingPurchase,
                        candidate_purchase_ids: fuzzy_ids,
                        reason: "no confirmed purchase matched via authoritative or merchant-scoped identifier"
                            .to_string(),
                    });
                    issues.push(make_issue(
                        IssueKind::PendingRefundAllocation,
                        format!(
                            "confirmed refund '{}' ({}) has no hard-linked purchase yet",
                            refund.id, refund.amount
                        ),
                        refund.supporting_observation_uids.clone(),
                        vec![refund.id.clone()],
                        Some(refund.amount.currency.clone()),
                        None,
                        Some(refund.amount.minor),
                    ));
                }
                1 => {
                    let (purchase, via) = &hard_matches[0];
                    if !refund.amount.is_compatible(&purchase.amount) {
                        pending_refund_allocations.push(PendingRefundAllocation {
                            refund_settlement_id: refund.id.clone(),
                            refund_amount: refund.amount.clone(),
                            unallocated_minor: refund.amount.minor,
                            status: PendingRefundStatus::CurrencyMismatch,
                            candidate_purchase_ids: vec![purchase.id.clone()],
                            reason: format!(
                                "refund currency {} does not match purchase '{}' currency {}",
                                refund.amount.currency, purchase.id, purchase.amount.currency
                            ),
                        });
                        issues.push(make_issue(
                            IssueKind::CurrencyMismatchRefund,
                            format!(
                                "refund '{}' ({}) cannot allocate to purchase '{}' ({}): incompatible currency",
                                refund.id, refund.amount, purchase.id, purchase.amount
                            ),
                            refund.supporting_observation_uids.clone(),
                            vec![refund.id.clone(), purchase.id.clone()],
                            Some(refund.amount.currency.clone()),
                            None,
                            Some(refund.amount.minor),
                        ));
                    } else {
                        auto_requests_by_purchase
                            .entry(purchase.id.clone())
                            .or_default()
                            .push((*refund, via.clone()));
                    }
                }
                _ => {
                    // Ambiguous: multiple confirmed purchases matched; never pick by arrival order.
                    let mut cand_ids: Vec<String> =
                        hard_matches.iter().map(|(p, _)| p.id.clone()).collect();
                    cand_ids.sort();
                    cand_ids.dedup();

                    for p_id in &cand_ids {
                        let cid = deterministic_id(
                            "cand",
                            "wx-db:ledger:v2:candidate:ambiguous_refund",
                            &[&refund.id, p_id],
                        );
                        match_candidates.push(MatchCandidate {
                            id: cid,
                            kind: MatchCandidateKind::AmbiguousRefundTarget,
                            left_settlement_id: refund.id.clone(),
                            right_settlement_id: p_id.clone(),
                            reason: "multiple confirmed purchases share the refund's scoped order identifier; manual disambiguation required".to_string(),
                        });
                    }

                    pending_refund_allocations.push(PendingRefundAllocation {
                        refund_settlement_id: refund.id.clone(),
                        refund_amount: refund.amount.clone(),
                        unallocated_minor: refund.amount.minor,
                        status: PendingRefundStatus::AmbiguousTarget,
                        candidate_purchase_ids: cand_ids.clone(),
                        reason: format!(
                            "ambiguous refund target: {} confirmed purchases share the same scoped order identifier",
                            cand_ids.len()
                        ),
                    });

                    let mut stl_ids = vec![refund.id.clone()];
                    stl_ids.extend(cand_ids);
                    issues.push(make_issue(
                        IssueKind::AmbiguousRefundTarget,
                        format!(
                            "confirmed refund '{}' ({}) matched multiple purchases",
                            refund.id, refund.amount
                        ),
                        refund.supporting_observation_uids.clone(),
                        stl_ids,
                        Some(refund.amount.currency.clone()),
                        None,
                        Some(refund.amount.minor),
                    ));
                }
            }
        }
    }

    // Resolve each purchase's automatic refund group atomically to avoid arrival-order bias.
    for (p_id, mut group) in auto_requests_by_purchase {
        group.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        let p_stl = &settlements_by_id[&p_id];
        let limit = p_stl.amount.minor;

        let mut requested_total = 0_i64;
        for (r_stl, _) in &group {
            requested_total = checked_add_i64(
                requested_total,
                r_stl.amount.minor,
                "sum automatic refund requests",
            )?;
        }

        if requested_total <= limit {
            let mut running = 0_i64;
            for (r_stl, via) in group {
                running = checked_add_i64(running, r_stl.amount.minor, "apply automatic refund")?;
                let alloc_id = deterministic_id(
                    "alloc",
                    "wx-db:ledger:v2:allocation:auto",
                    &[&r_stl.id, &p_id, &r_stl.amount.minor.to_string()],
                );
                raw_allocations.push(RawAllocation {
                    id: alloc_id,
                    refund_settlement_id: r_stl.id.clone(),
                    purchase_settlement_id: p_id.clone(),
                    allocated: r_stl.amount.clone(),
                    source: AllocationSource::DeterministicIdMatch { via },
                });
            }
            purchase_allocated.insert(p_id.clone(), running);
        } else {
            // Reject over-limit automatic batch deterministically with zero arrival-order bias.
            let excess = checked_sub_i64(requested_total, limit, "excess refund")?;
            let mut involved_stls = vec![p_id.clone()];
            let mut involved_obs: BTreeSet<String> =
                p_stl.supporting_observation_uids.iter().cloned().collect();

            for (r_stl, _) in &group {
                involved_stls.push(r_stl.id.clone());
                involved_obs.extend(r_stl.supporting_observation_uids.iter().cloned());
                pending_refund_allocations.push(PendingRefundAllocation {
                    refund_settlement_id: r_stl.id.clone(),
                    refund_amount: r_stl.amount.clone(),
                    unallocated_minor: r_stl.amount.minor,
                    status: PendingRefundStatus::ExcessRejected,
                    candidate_purchase_ids: vec![p_id.clone()],
                    reason: format!(
                        "cumulative requested refunds ({requested_total}) exceed remaining purchase limit ({limit}) by {excess} minor units"
                    ),
                });
            }

            issues.push(make_issue(
                IssueKind::ExcessRefundAllocation,
                format!(
                    "rejected excess refund allocation against purchase '{}': requested {} {} exceeds remaining limit {} {} (excess {})",
                    p_id,
                    requested_total,
                    p_stl.amount.currency,
                    limit,
                    p_stl.amount.currency,
                    excess
                ),
                involved_obs.into_iter().collect(),
                involved_stls,
                Some(p_stl.amount.currency.clone()),
                Some(limit),
                Some(requested_total),
            ));
        }
    }

    // Finalize RefundAllocations with final cumulative purchase totals.
    let mut refund_allocations: Vec<RefundAllocation> = raw_allocations
        .into_iter()
        .map(|raw| {
            let p_stl = &settlements_by_id[&raw.purchase_settlement_id];
            let cum = purchase_allocated[&raw.purchase_settlement_id];
            RefundAllocation {
                id: raw.id,
                refund_settlement_id: raw.refund_settlement_id,
                purchase_settlement_id: raw.purchase_settlement_id,
                allocated: raw.allocated,
                purchase_cumulative_allocated_minor: cum,
                purchase_limit_minor: p_stl.amount.minor,
                source: raw.source,
            }
        })
        .collect();
    refund_allocations.sort_by(|a, b| {
        (&a.purchase_settlement_id, &a.refund_settlement_id, &a.id).cmp(&(
            &b.purchase_settlement_id,
            &b.refund_settlement_id,
            &b.id,
        ))
    });

    // Build deterministic lookup for refund -> linked purchase category (for balanced refund posting).
    let mut refund_inherited_category: BTreeMap<String, String> = BTreeMap::new();
    let mut refund_links: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for alloc in &refund_allocations {
        refund_links
            .entry(alloc.refund_settlement_id.as_str())
            .or_default()
            .insert(alloc.purchase_settlement_id.as_str());
    }
    for (r_id, p_ids) in refund_links {
        if p_ids.len() == 1 {
            let p_id = p_ids.into_iter().next().unwrap();
            if let Some(cat) = settlements_by_id
                .get(p_id)
                .and_then(|p| p.category.as_ref())
            {
                refund_inherited_category.insert(r_id.to_string(), cat.clone());
            }
        }
    }

    // -------------------------------------------------------------------------
    // Step 6: Generate balanced double-entry journal entries & per-currency totals
    // -------------------------------------------------------------------------
    let mut confirmed_settlements: Vec<Settlement> = Vec::new();
    let mut non_confirmed_settlements: Vec<Settlement> = Vec::new();

    for settlement in settlements_by_id.into_values() {
        if settlement.status == SettlementStatus::Confirmed {
            confirmed_settlements.push(settlement);
        } else {
            non_confirmed_settlements.push(settlement);
        }
    }

    confirmed_settlements.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));
    non_confirmed_settlements.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));

    let mut journal_entries: Vec<JournalEntry> = Vec::new();

    for s in &confirmed_settlements {
        let inherited_cat = if s.tx_kind == TxKind::Refund && s.category.is_none() {
            refund_inherited_category.get(&s.id).map(String::as_str)
        } else {
            None
        };
        let entry = build_journal_entry_for_settlement(s, inherited_cat)?;
        journal_entries.push(entry);
    }

    journal_entries.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));

    // Compute per-currency totals and journal balance checks (strictly separated by currency).
    let mut totals_by_currency: BTreeMap<String, CurrencySummary> = BTreeMap::new();

    for s in &confirmed_settlements {
        let entry =
            ensure_currency_summary(&mut totals_by_currency, &s.amount.currency, s.amount.scale);
        entry.confirmed_settlement_count += 1;
        match s.tx_kind {
            TxKind::Expense => {
                entry.confirmed_expense_minor = checked_add_i64(
                    entry.confirmed_expense_minor,
                    s.amount.minor,
                    "confirmed expense sum",
                )?;
            }
            TxKind::Income => {
                entry.confirmed_income_minor = checked_add_i64(
                    entry.confirmed_income_minor,
                    s.amount.minor,
                    "confirmed income sum",
                )?;
            }
            TxKind::Refund => {
                entry.confirmed_refund_minor = checked_add_i64(
                    entry.confirmed_refund_minor,
                    s.amount.minor,
                    "confirmed refund sum",
                )?;
            }
            TxKind::InternalTransfer => {
                entry.confirmed_internal_transfer_minor = checked_add_i64(
                    entry.confirmed_internal_transfer_minor,
                    s.amount.minor,
                    "confirmed internal transfer sum",
                )?;
            }
            TxKind::Investment => {
                entry.confirmed_investment_minor = checked_add_i64(
                    entry.confirmed_investment_minor,
                    s.amount.minor,
                    "confirmed investment sum",
                )?;
            }
            TxKind::Reversal => {
                entry.confirmed_reversal_minor = checked_add_i64(
                    entry.confirmed_reversal_minor,
                    s.amount.minor,
                    "confirmed reversal sum",
                )?;
            }
        }
        if let Some(ref d) = s.discount {
            entry.confirmed_discount_minor = checked_add_i64(
                entry.confirmed_discount_minor,
                d.minor,
                "confirmed discount sum",
            )?;
        }
        if let Some(ref f) = s.fee {
            entry.confirmed_fee_minor =
                checked_add_i64(entry.confirmed_fee_minor, f.minor, "confirmed fee sum")?;
        }
    }

    for s in &non_confirmed_settlements {
        let entry =
            ensure_currency_summary(&mut totals_by_currency, &s.amount.currency, s.amount.scale);
        match s.status {
            SettlementStatus::Pending => {
                entry.pending_minor =
                    checked_add_i64(entry.pending_minor, s.amount.minor, "pending sum")?;
            }
            SettlementStatus::Disputed => {
                entry.disputed_minor =
                    checked_add_i64(entry.disputed_minor, s.amount.minor, "disputed sum")?;
            }
            SettlementStatus::Failed => {
                entry.failed_minor =
                    checked_add_i64(entry.failed_minor, s.amount.minor, "failed sum")?;
            }
            SettlementStatus::Unconfirmed => {
                entry.unconfirmed_minor =
                    checked_add_i64(entry.unconfirmed_minor, s.amount.minor, "unconfirmed sum")?;
            }
            SettlementStatus::Confirmed => {}
        }
    }

    let mut all_entries_balanced = true;
    for je in &journal_entries {
        if je.balance_by_currency.values().any(|&v| v != 0) {
            all_entries_balanced = false;
        }
        for p in &je.postings {
            let summary = ensure_currency_summary(
                &mut totals_by_currency,
                &p.amount.currency,
                p.amount.scale,
            );
            summary.journal_balance.posting_count += 1;
            summary.journal_balance.net_posting_sum_minor = checked_add_i64(
                summary.journal_balance.net_posting_sum_minor,
                p.amount.minor,
                "global journal balance sum",
            )?;
        }
    }

    let mut all_currencies_balanced = true;
    for summary in totals_by_currency.values_mut() {
        summary.confirmed_net_expense_minor = checked_sub_i64(
            summary.confirmed_expense_minor,
            summary.confirmed_refund_minor,
            "confirmed net expense",
        )?;
        summary.journal_balance.balanced = summary.journal_balance.net_posting_sum_minor == 0;
        if !summary.journal_balance.balanced {
            all_currencies_balanced = false;
        }
    }

    let balance_verified = all_entries_balanced && all_currencies_balanced;

    // -------------------------------------------------------------------------
    // Step 7: Statement control total verification
    // -------------------------------------------------------------------------
    let mut statement_controls: Vec<StatementControlReport> = Vec::new();
    for (file_id, ctrl) in &statement_controls_by_file {
        let rows = all_file_rows.get(file_id).map(Vec::as_slice).unwrap_or(&[]);
        let report_item =
            verify_statement_control(ctrl, rows, control_conflicts.contains(file_id), &mut issues)?;
        statement_controls.push(report_item);
    }

    // Canonical deterministic ordering for all remaining output collections.
    pending_refund_allocations.sort_by(|a, b| a.refund_settlement_id.cmp(&b.refund_settlement_id));
    match_candidates.sort_by(|a, b| {
        (a.kind, &a.left_settlement_id, &a.right_settlement_id, &a.id).cmp(&(
            b.kind,
            &b.left_settlement_id,
            &b.right_settlement_id,
            &b.id,
        ))
    });
    match_candidates.dedup_by(|a, b| a.id == b.id);
    rejected_matches.sort_by(|a, b| {
        (&a.left_settlement_id, &a.right_settlement_id, a.reason).cmp(&(
            &b.left_settlement_id,
            &b.right_settlement_id,
            b.reason,
        ))
    });
    rejected_matches.dedup();
    parse_issues
        .sort_by(|a, b| (&a.locator, &a.observation_uid).cmp(&(&b.locator, &b.observation_uid)));
    issues.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    issues.dedup_by(|a, b| a.id == b.id);

    let pending_settlements = non_confirmed_settlements
        .iter()
        .filter(|s| s.status == SettlementStatus::Pending)
        .count();
    let failed_settlements = non_confirmed_settlements
        .iter()
        .filter(|s| s.status == SettlementStatus::Failed)
        .count();
    let disputed_settlements = non_confirmed_settlements
        .iter()
        .filter(|s| s.status == SettlementStatus::Disputed)
        .count();
    let unconfirmed_settlements = non_confirmed_settlements
        .iter()
        .filter(|s| s.status == SettlementStatus::Unconfirmed)
        .count();

    let stats = ReconcileStats {
        input_observations,
        duplicate_uid_deliveries,
        confirmed_settlements: confirmed_settlements.len(),
        pending_settlements,
        failed_settlements,
        disputed_settlements,
        unconfirmed_settlements,
        parse_error_observations: parse_issues.len(),
        refund_allocations: refund_allocations.len(),
        pending_refund_allocations: pending_refund_allocations.len(),
        match_candidates: match_candidates.len(),
        rejected_matches: rejected_matches.len(),
        journal_entries: journal_entries.len(),
        issues: issues.len(),
    };

    Ok(Report {
        confirmed_settlements,
        non_confirmed_settlements,
        refund_allocations,
        pending_refund_allocations,
        match_candidates,
        rejected_matches,
        journal_entries,
        totals_by_currency,
        balance_verified,
        parse_issues,
        statement_controls,
        issues,
        stats,
    })
}

struct RawAllocation {
    id: String,
    refund_settlement_id: String,
    purchase_settlement_id: String,
    allocated: Money,
    source: AllocationSource,
}

fn validate_observation_money(obs: &Observation) -> Result<(), String> {
    let Some(ref amount) = obs.amount else {
        return Err(format!(
            "financial observation '{}' is missing amount without parse_issue",
            obs.uid
        ));
    };
    amount
        .validate()
        .map_err(|e| format!("observation '{}' invalid amount: {e}", obs.uid))?;
    if amount.minor < 0 {
        return Err(format!(
            "observation '{}' has negative amount {} {}",
            obs.uid, amount.minor, amount.currency
        ));
    }
    if let Some(ref d) = obs.discount {
        d.validate()
            .map_err(|e| format!("observation '{}' invalid discount: {e}", obs.uid))?;
        if d.minor < 0 {
            return Err(format!(
                "observation '{}' has negative discount {} {}",
                obs.uid, d.minor, d.currency
            ));
        }
        if !d.is_compatible(amount) {
            return Err(format!(
                "observation '{}' discount currency {} does not match amount currency {}",
                obs.uid, d.currency, amount.currency
            ));
        }
    }
    if let Some(ref f) = obs.fee {
        f.validate()
            .map_err(|e| format!("observation '{}' invalid fee: {e}", obs.uid))?;
        if f.minor < 0 {
            return Err(format!(
                "observation '{}' has negative fee {} {}",
                obs.uid, f.minor, f.currency
            ));
        }
        if !f.is_compatible(amount) {
            return Err(format!(
                "observation '{}' fee currency {} does not match amount currency {}",
                obs.uid, f.currency, amount.currency
            ));
        }
    }
    Ok(())
}

fn make_issue(
    kind: IssueKind,
    message: String,
    mut observation_uids: Vec<String>,
    mut settlement_ids: Vec<String>,
    currency: Option<String>,
    expected_minor: Option<i64>,
    actual_minor: Option<i64>,
) -> Issue {
    observation_uids.sort();
    observation_uids.dedup();
    settlement_ids.sort();
    settlement_ids.dedup();

    let kind_s = format!("{kind:?}");
    let obs_joined = observation_uids.join(",");
    let stl_joined = settlement_ids.join(",");
    let id = deterministic_id(
        "iss",
        "wx-db:ledger:v2:issue",
        &[&kind_s, &obs_joined, &stl_joined, &message],
    );
    Issue {
        id,
        kind,
        message,
        observation_uids,
        settlement_ids,
        currency,
        expected_minor,
        actual_minor,
    }
}

fn checked_add_i64(a: i64, b: i64, ctx: &str) -> Result<i64> {
    a.checked_add(b)
        .ok_or_else(|| anyhow!("checked i64 addition overflow in {ctx}: {a} + {b}"))
}

fn checked_sub_i64(a: i64, b: i64, ctx: &str) -> Result<i64> {
    a.checked_sub(b)
        .ok_or_else(|| anyhow!("checked i64 subtraction overflow in {ctx}: {a} - {b}"))
}
