//! Regression tests for M5 Ledger (R15–R18), statement CSV parsing, precision rejection,
//! multi-currency posting balance, and permutation invariance.

use crate::{
    parse_statement, reconcile, Direction, IdKind, IssueKind, MatchCandidateKind, Money,
    MoneyError, Observation, ObservationStatus, ParseIssueCode, PendingRefundStatus,
    RejectedMatchReason, ScopedId, SettlementStatus, TxKind, WECHAT_PAY_PROVIDER,
};

fn all_permutations<T: Clone>(items: &[T]) -> Vec<Vec<T>> {
    if items.len() <= 1 {
        return vec![items.to_vec()];
    }
    let mut out = Vec::new();
    for i in 0..items.len() {
        let mut rest = items.to_vec();
        let head = rest.remove(i);
        for mut tail in all_permutations(&rest) {
            let mut perm = Vec::with_capacity(items.len());
            perm.push(head.clone());
            perm.append(&mut tail);
            out.push(perm);
        }
    }
    out
}

fn make_expense(
    uid: &str,
    merchant: &str,
    payment_id: &str,
    merchant_order: Option<&str>,
    currency: &str,
    minor: i64,
    occurred_at: i64,
) -> Observation {
    let mut obs = Observation::financial(uid);
    obs.parser_version = "wxcsv-v2".to_string();
    obs.occurred_at = Some(occurred_at);
    obs.source_tz_offset = 28_800;
    obs.tx_kind = TxKind::Expense;
    obs.direction = Direction::Outflow;
    obs.status = ObservationStatus::Confirmed;
    obs.raw_status = Some("支付成功".to_string());
    obs.amount = Some(Money::new(currency, minor).unwrap());
    obs.counterparty = Some(merchant.to_string());
    obs.description = Some(format!("Purchase at {merchant}"));
    obs.pay_method = Some("招商银行储蓄卡(1234)".to_string());
    obs.identifiers
        .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, payment_id));
    if let Some(order) = merchant_order {
        obs.identifiers.push(ScopedId::merchant_order_id(
            WECHAT_PAY_PROVIDER,
            merchant,
            order,
        ));
    }
    obs
}

#[allow(clippy::too_many_arguments)]
fn make_refund(
    uid: &str,
    merchant: &str,
    refund_payment_id: &str,
    merchant_order: Option<&str>,
    original_payment_id: Option<&str>,
    currency: &str,
    minor: i64,
    occurred_at: i64,
) -> Observation {
    let mut obs = Observation::financial(uid);
    obs.parser_version = "wxcsv-v2".to_string();
    obs.occurred_at = Some(occurred_at);
    obs.source_tz_offset = 28_800;
    obs.tx_kind = TxKind::Refund;
    obs.direction = Direction::Inflow;
    obs.status = ObservationStatus::Confirmed;
    obs.raw_status = Some("已退款".to_string());
    obs.amount = Some(Money::new(currency, minor).unwrap());
    obs.counterparty = Some(merchant.to_string());
    obs.description = Some(format!("Refund from {merchant}"));
    obs.pay_method = Some("招商银行储蓄卡(1234)".to_string());
    obs.identifiers
        .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, refund_payment_id));
    if let Some(order) = merchant_order {
        obs.identifiers.push(ScopedId::merchant_order_id(
            WECHAT_PAY_PROVIDER,
            merchant,
            order,
        ));
    }
    if let Some(orig) = original_payment_id {
        obs.identifiers
            .push(ScopedId::original_payment_id(WECHAT_PAY_PROVIDER, orig));
    }
    obs
}

// =============================================================================
// R15: Different merchants & payment IDs, same merchant order, CNY 33 and 67
// Required: Two settlements, CNY 100; no fuzzy merge.
// =============================================================================
#[test]
fn r15_distinct_merchants_and_payment_ids_with_same_merchant_order_never_merge() {
    let csv = concat!(
        "\u{FEFF}微信支付账单明细,,,,,,,,\r\n",
        "共2笔记录,,,,,,,,\r\n",
        "支出：2笔 100.00元,,,,,,,,\r\n",
        "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
        "2025-03-15 10:00:00,商户消费,Cafe Alpha,Coffee,支出,¥33.00,零钱,支付成功,42000001\t,ORDER-2025-8888\t,/\r\n",
        "2025-03-15 10:00:05,商户消费,Bookstore Beta,Book,支出,¥67.00,零钱,支付成功,42000002\t,ORDER-2025-8888\t,/\r\n"
    );

    let obs = parse_statement(csv.as_bytes(), "r15-bill.csv").unwrap();
    assert_eq!(obs.len(), 2);

    // Merchant order IDs must be scoped by merchant, not bare strings.
    let m0 = obs[0]
        .identifiers
        .iter()
        .find(|i| i.kind == IdKind::MerchantOrderId)
        .unwrap();
    let m1 = obs[1]
        .identifiers
        .iter()
        .find(|i| i.kind == IdKind::MerchantOrderId)
        .unwrap();
    assert_eq!(m0.value, "ORDER-2025-8888");
    assert_eq!(m1.value, "ORDER-2025-8888");
    assert_ne!(m0.scope, m1.scope);

    let r_forward = reconcile(&obs).unwrap();
    let r_reverse = reconcile(&[obs[1].clone(), obs[0].clone()]).unwrap();
    assert_eq!(
        serde_json::to_string(&r_forward).unwrap(),
        serde_json::to_string(&r_reverse).unwrap()
    );

    assert_eq!(r_forward.confirmed_settlements.len(), 2);
    assert_eq!(r_forward.totals_by_currency.len(), 1);
    let cny = &r_forward.totals_by_currency["CNY"];
    assert_eq!(cny.confirmed_settlement_count, 2);
    assert_eq!(cny.confirmed_expense_minor, 10_000); // CNY 100.00
    assert!(r_forward.balance_verified);
    assert_eq!(r_forward.statement_controls.len(), 1);
    assert!(r_forward.statement_controls[0].matches_control_totals);

    // Negative match must be visibly recorded.
    assert_eq!(r_forward.rejected_matches.len(), 1);
    assert_eq!(
        r_forward.rejected_matches[0].reason,
        RejectedMatchReason::DistinctAuthoritativePaymentIds
    );
    assert_eq!(
        r_forward.rejected_matches[0].shared_raw_order_id.as_deref(),
        Some("ORDER-2025-8888")
    );
}

// =============================================================================
// R16: Purchase/refund in either order, split refunds, excess allocations,
// ambiguity, pending purchase allocation, and currency mismatch.
// =============================================================================
#[test]
fn r16_purchase_and_split_refunds_converge_across_all_permutations() {
    let purchase = make_expense(
        "obs:p1",
        "Starbucks",
        "WX-P-100",
        Some("MCH-100"),
        "CNY",
        10_000,
        1_742_000_000,
    );
    let refund1 = make_refund(
        "obs:r1",
        "Starbucks",
        "WX-R-30",
        Some("MCH-100"),
        None,
        "CNY",
        3_000,
        1_742_010_000,
    );
    let refund2 = make_refund(
        "obs:r2",
        "Starbucks",
        "WX-R-70",
        Some("MCH-100"),
        None,
        "CNY",
        7_000,
        1_742_020_000,
    );

    // Purchase + single refund in either order.
    let rep_pr = reconcile(&[purchase.clone(), refund1.clone()]).unwrap();
    let rep_rp = reconcile(&[refund1.clone(), purchase.clone()]).unwrap();
    assert_eq!(
        serde_json::to_string(&rep_pr).unwrap(),
        serde_json::to_string(&rep_rp).unwrap()
    );
    assert_eq!(rep_pr.refund_allocations.len(), 1);
    assert_eq!(rep_pr.refund_allocations[0].allocated.minor, 3_000);
    assert_eq!(
        rep_pr.totals_by_currency["CNY"].confirmed_net_expense_minor,
        7_000
    );

    // Purchase + split refunds (30 + 70 == 100) across all 6 permutations.
    let perms = all_permutations(&[purchase, refund1, refund2]);
    assert_eq!(perms.len(), 6);
    let baseline = serde_json::to_string(&reconcile(&perms[0]).unwrap()).unwrap();
    for perm in &perms {
        let rep = reconcile(perm).unwrap();
        assert_eq!(serde_json::to_string(&rep).unwrap(), baseline);
        assert_eq!(rep.refund_allocations.len(), 2);
        assert!(rep.pending_refund_allocations.is_empty());
        assert!(rep.balance_verified);
        for alloc in &rep.refund_allocations {
            assert_eq!(alloc.purchase_cumulative_allocated_minor, 10_000);
            assert_eq!(alloc.purchase_limit_minor, 10_000);
        }
        let cny = &rep.totals_by_currency["CNY"];
        assert_eq!(cny.confirmed_expense_minor, 10_000);
        assert_eq!(cny.confirmed_refund_minor, 10_000);
        assert_eq!(cny.confirmed_net_expense_minor, 0);
    }
}

#[test]
fn r16_excess_refund_allocations_rejected_without_arrival_order_bias() {
    let purchase = make_expense(
        "obs:p1",
        "GadgetShop",
        "WX-P-100",
        Some("MCH-EX"),
        "CNY",
        10_000,
        1_742_000_000,
    );
    // Split refunds summing to 110.00 > 100.00 limit.
    let refund1 = make_refund(
        "obs:r1",
        "GadgetShop",
        "WX-R-60",
        Some("MCH-EX"),
        None,
        "CNY",
        6_000,
        1_742_010_000,
    );
    let refund2 = make_refund(
        "obs:r2",
        "GadgetShop",
        "WX-R-50",
        Some("MCH-EX"),
        None,
        "CNY",
        5_000,
        1_742_020_000,
    );

    let perms = all_permutations(&[purchase.clone(), refund1.clone(), refund2.clone()]);
    let baseline = serde_json::to_string(&reconcile(&perms[0]).unwrap()).unwrap();
    for perm in &perms {
        let rep = reconcile(perm).unwrap();
        assert_eq!(serde_json::to_string(&rep).unwrap(), baseline);
        // Zero arrival-order bias: neither refund arbitrarily wins; over-limit group rejected visibly.
        assert!(rep.refund_allocations.is_empty());
        assert_eq!(rep.pending_refund_allocations.len(), 2);
        assert!(rep
            .pending_refund_allocations
            .iter()
            .all(|p| p.status == PendingRefundStatus::ExcessRejected));
        assert!(rep
            .issues
            .iter()
            .any(|i| i.kind == IssueKind::ExcessRefundAllocation
                && i.expected_minor == Some(10_000)
                && i.actual_minor == Some(11_000)));
        assert!(rep.balance_verified);
    }
}

#[test]
fn r16_ambiguous_refund_pending_purchase_and_currency_mismatch() {
    // Two distinct purchases at same merchant sharing the same MerchantOrderId -> Ambiguous.
    let p1 = make_expense(
        "obs:p1",
        "ShopX",
        "WX-P1",
        Some("DUP-ORD"),
        "CNY",
        5_000,
        1_742_000_000,
    );
    let p2 = make_expense(
        "obs:p2",
        "ShopX",
        "WX-P2",
        Some("DUP-ORD"),
        "CNY",
        5_000,
        1_742_000_100,
    );
    let r = make_refund(
        "obs:r1",
        "ShopX",
        "WX-R1",
        Some("DUP-ORD"),
        None,
        "CNY",
        5_000,
        1_742_010_000,
    );

    let rep_a = reconcile(&[p1.clone(), p2.clone(), r.clone()]).unwrap();
    let rep_b = reconcile(&[r.clone(), p2.clone(), p1.clone()]).unwrap();
    assert_eq!(
        serde_json::to_string(&rep_a).unwrap(),
        serde_json::to_string(&rep_b).unwrap()
    );
    assert!(rep_a.refund_allocations.is_empty());
    assert_eq!(rep_a.pending_refund_allocations.len(), 1);
    assert_eq!(
        rep_a.pending_refund_allocations[0].status,
        PendingRefundStatus::AmbiguousTarget
    );
    assert!(rep_a
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::AmbiguousRefundTarget));

    // Settled refund without purchase yet -> confirmed settlement, PendingPurchase allocation.
    let orphan_r = make_refund(
        "obs:r_orphan",
        "ShopY",
        "WX-R-ORPHAN",
        Some("MISSING-ORD"),
        None,
        "CNY",
        2_500,
        1_742_020_000,
    );
    let rep_orphan = reconcile(&[orphan_r]).unwrap();
    assert_eq!(rep_orphan.confirmed_settlements.len(), 1);
    assert_eq!(
        rep_orphan.totals_by_currency["CNY"].confirmed_refund_minor,
        2_500
    );
    assert_eq!(rep_orphan.pending_refund_allocations.len(), 1);
    assert_eq!(
        rep_orphan.pending_refund_allocations[0].status,
        PendingRefundStatus::PendingPurchase
    );

    // Currency mismatch refund -> rejected visibly.
    let p_usd = make_expense(
        "obs:pusd",
        "Hotel",
        "WX-P-USD",
        Some("HTL-1"),
        "USD",
        1_000,
        1_742_000_000,
    );
    let r_cny = make_refund(
        "obs:rcny",
        "Hotel",
        "WX-R-CNY",
        Some("HTL-1"),
        None,
        "CNY",
        1_000,
        1_742_010_000,
    );
    let rep_cur = reconcile(&[p_usd, r_cny]).unwrap();
    assert!(rep_cur.refund_allocations.is_empty());
    assert_eq!(
        rep_cur.pending_refund_allocations[0].status,
        PendingRefundStatus::CurrencyMismatch
    );
    assert!(rep_cur
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::CurrencyMismatchRefund));
}

// =============================================================================
// R17: CNY 120, USD 10, JPY 1,000 -> three separate totals; no dimensionless sum;
// balanced postings per currency; unsupported precision rejected without truncation.
// =============================================================================
#[test]
fn r17_multi_currency_separate_totals_balanced_postings_and_precision_rejection() {
    let mut o_cny = make_expense(
        "obs:cny",
        "LocalCafe",
        "WX-CNY-1",
        None,
        "CNY",
        12_000,
        1_742_000_000,
    );
    o_cny.discount = Some(Money::new("CNY", 500).unwrap());
    let o_usd = make_expense(
        "obs:usd",
        "CloudHost",
        "WX-USD-1",
        None,
        "USD",
        1_000,
        1_742_000_100,
    );
    let o_jpy = make_expense(
        "obs:jpy",
        "TokyoRamen",
        "WX-JPY-1",
        None,
        "JPY",
        1_000,
        1_742_000_200,
    );

    let report = reconcile(&[o_cny, o_usd, o_jpy]).unwrap();
    assert_eq!(report.totals_by_currency.len(), 3);
    assert_eq!(report.totals_by_currency["CNY"].scale, 2);
    assert_eq!(
        report.totals_by_currency["CNY"].confirmed_expense_minor,
        12_000
    );
    assert_eq!(
        report.totals_by_currency["CNY"].confirmed_discount_minor,
        500
    );
    assert_eq!(report.totals_by_currency["USD"].scale, 2);
    assert_eq!(
        report.totals_by_currency["USD"].confirmed_expense_minor,
        1_000
    );
    assert_eq!(report.totals_by_currency["JPY"].scale, 0);
    assert_eq!(
        report.totals_by_currency["JPY"].confirmed_expense_minor,
        1_000
    );

    assert!(report.balance_verified);
    for summary in report.totals_by_currency.values() {
        assert!(summary.journal_balance.balanced);
        assert_eq!(summary.journal_balance.net_posting_sum_minor, 0);
        assert!(summary.journal_balance.posting_count >= 2);
    }
    for je in &report.journal_entries {
        assert!(je.balance_by_currency.values().all(|&v| v == 0));
    }

    // Strict precision rejection: never silently truncate extra fractional digits.
    assert!(matches!(
        Money::parse("¥12.345"),
        Err(MoneyError::UnsupportedPrecision {
            scale: 2,
            actual_decimals: 3,
            ..
        })
    ));
    assert!(matches!(
        Money::parse("JPY 1000.5"),
        Err(MoneyError::UnsupportedPrecision {
            scale: 0,
            actual_decimals: 1,
            ..
        })
    ));

    // CSV row with unsupported precision is retained visibly in parse_issues, never truncated.
    let bad_csv = concat!(
        "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
        "2025-03-15 10:00:00,商户消费,Cafe,Latte,支出,¥12.345,零钱,支付成功,WX-BAD-1\t,/\t,/\r\n",
        "2025-03-15 10:05:00,商户消费,Ramen,Bowl,支出,JPY 1000.5,零钱,支付成功,WX-BAD-2\t,/\t,/\r\n"
    );
    let parsed = parse_statement(bad_csv.as_bytes(), "bad-precision.csv").unwrap();
    assert_eq!(parsed.len(), 2);
    let rep_bad = reconcile(&parsed).unwrap();
    assert!(rep_bad.confirmed_settlements.is_empty());
    assert_eq!(rep_bad.parse_issues.len(), 2);
    assert!(rep_bad
        .parse_issues
        .iter()
        .all(|p| p.issue.code == ParseIssueCode::UnsupportedPrecision));
    assert_eq!(
        rep_bad.parse_issues[0].raw_amount.as_deref(),
        Some("¥12.345")
    );
    assert_eq!(
        rep_bad.parse_issues[1].raw_amount.as_deref(),
        Some("JPY 1000.5")
    );
}

#[test]
fn r17_checked_arithmetic_detects_overflow() {
    let huge1 = make_expense(
        "obs:h1",
        "M1",
        "WX-H1",
        None,
        "CNY",
        i64::MAX - 10,
        1_742_000_000,
    );
    let huge2 = make_expense("obs:h2", "M2", "WX-H2", None, "CNY", 100, 1_742_000_001);
    let err = reconcile(&[huge1, huge2]).unwrap_err();
    assert!(err.to_string().contains("overflow"));
}

// =============================================================================
// R18: Repeated & overlapping statements, failed payments, anonymous candidates,
// contradictory evidence, and settlement ID stability across parser upgrades.
// =============================================================================
#[test]
fn r18_overlapping_statements_failed_anonymous_and_stable_settlement_ids() {
    let march_csv = concat!(
        "\u{FEFF}微信支付账单明细,,,,,,,,\r\n",
        "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
        "2025-03-15 14:30:00,商户消费,\"Starbucks, Inc.\",Latte,支出,¥33.00,招商银行储蓄卡(1234),支付成功,4200009901\t,MCH9901\t,/\r\n",
        "2025-03-16 09:00:00,商户消费,TrainTicket,Ticket,支出,¥150.00,零钱,支付失败,4200009902\t,MCH9902\t,/\r\n"
    );
    // Overlapping Q1 statement contains the exact same confirmed transaction 4200009901.
    let q1_csv = concat!(
        "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
        "2025-03-15 14:30:00,商户消费,\"Starbucks, Inc.\",Latte,支出,¥33.00,招商银行储蓄卡(1234),支付成功,4200009901\t,MCH9901\t,/\r\n"
    );

    let mut obs = parse_statement(march_csv.as_bytes(), "bill-2025-03.csv").unwrap();
    let q1_obs = parse_statement(q1_csv.as_bytes(), "bill-2025-q1.csv").unwrap();
    // Exact duplicate delivery of obs[0] + overlapping statement row q1_obs[0].
    let dup_obs = obs[0].clone();
    obs.push(dup_obs);
    obs.extend(q1_obs);

    // Anonymous / non-authoritative contextual candidate matching CNY 33.00 (no authoritative payment ID).
    let mut anon = Observation::financial("obs:anon-card-1");
    anon.occurred_at = Some(1_742_020_210);
    anon.tx_kind = TxKind::Expense;
    anon.direction = Direction::Outflow;
    anon.status = ObservationStatus::Unconfirmed;
    anon.amount = Some(Money::new("CNY", 3_300).unwrap());
    anon.authoritative_source = false;
    anon.counterparty = None;
    obs.push(anon);

    let report_v2 = reconcile(&obs).unwrap();

    // 1. Overlapping + duplicate statements counted ONCE (CNY 33.00), both file UIDs preserved in provenance.
    assert_eq!(report_v2.stats.duplicate_uid_deliveries, 1);
    assert_eq!(report_v2.confirmed_settlements.len(), 1);
    assert_eq!(
        report_v2.confirmed_settlements[0]
            .supporting_observation_uids
            .len(),
        2
    );
    assert_eq!(
        report_v2.totals_by_currency["CNY"].confirmed_expense_minor,
        3_300
    );

    // 2. Failed payment excluded from confirmed totals and visible in failed_minor.
    assert_eq!(report_v2.totals_by_currency["CNY"].failed_minor, 15_000);
    assert!(report_v2
        .non_confirmed_settlements
        .iter()
        .any(|s| s.status == SettlementStatus::Failed && s.amount.minor == 15_000));

    // 3. Anonymous candidate visible in unconfirmed_minor & match_candidates, excluded from confirmed totals.
    assert_eq!(report_v2.totals_by_currency["CNY"].unconfirmed_minor, 3_300);
    assert!(report_v2
        .match_candidates
        .iter()
        .any(|c| c.kind == MatchCandidateKind::UnconfirmedToConfirmed));
    assert!(report_v2.balance_verified);

    // 4. Simulate parser upgrade (wxcsv-v2 -> wxcsv-v3 with altered descriptions):
    //    Settlement ID derived from authoritative payment ID MUST survive intact.
    let mut upgraded_obs = obs.clone();
    for o in &mut upgraded_obs {
        if o.parser_version == "wxcsv-v2" {
            o.parser_version = "wxcsv-v3".to_string();
            o.description = Some("Upgraded Parser Description".to_string());
        }
    }
    let report_v3 = reconcile(&upgraded_obs).unwrap();
    assert_eq!(
        report_v3.confirmed_settlements[0].id,
        report_v2.confirmed_settlements[0].id
    );
    assert!(report_v3.balance_verified);
}

#[test]
fn r18_conflicting_uid_and_contradictory_amounts_are_surfaced() {
    // Same UID with differing payload -> explicit ConflictingObservationUid.
    let o1 = make_expense(
        "obs:same-uid",
        "Shop",
        "WX-1",
        None,
        "CNY",
        1_000,
        1_742_000_000,
    );
    let o2 = make_expense(
        "obs:same-uid",
        "Shop",
        "WX-1",
        None,
        "CNY",
        2_000,
        1_742_000_000,
    );
    let rep_uid = reconcile(&[o1, o2]).unwrap();
    assert!(rep_uid.confirmed_settlements.is_empty());
    assert!(rep_uid
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::ConflictingObservationUid));

    // Different UIDs, same authoritative PaymentId, contradictory amounts -> Disputed.
    let c1 = make_expense(
        "obs:c1",
        "Shop",
        "WX-CONFLICT",
        None,
        "CNY",
        1_000,
        1_742_000_000,
    );
    let c2 = make_expense(
        "obs:c2",
        "Shop",
        "WX-CONFLICT",
        None,
        "CNY",
        1_200,
        1_742_000_000,
    );
    let rep_disputed = reconcile(&[c1, c2]).unwrap();
    assert!(rep_disputed.confirmed_settlements.is_empty());
    assert_eq!(rep_disputed.totals_by_currency["CNY"].disputed_minor, 1_000);
    assert!(rep_disputed
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::AmountContradiction));
}

#[test]
fn statement_csv_parses_quotes_newlines_control_mismatch_and_serializes_report_json() {
    let csv = concat!(
        "\u{FEFF}微信支付账单明细,,,,,,,,\r\n",
        "共3笔记录,,,,,,,,\r\n",
        "支出：2笔 50.00元,,,,,,,,\r\n",
        "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
        "2025-03-15 14:30:00,商户消费,\"Starbucks, Inc.\",\"Iced Latte, Grande\nExtra Shot\",支出,¥33.00,招商银行储蓄卡(1234),支付成功,4200001\t,MCH1\t,\"/\"\r\n",
        "2025-03-16 08:00:00,零钱提现,招商银行(1234),/,/,¥1000.00,零钱,已到账,4200002\t,/\t,/\r\n"
    );
    let obs = parse_statement(csv.as_bytes(), "control-check.csv").unwrap();
    assert_eq!(obs.len(), 2);
    assert_eq!(obs[0].counterparty.as_deref(), Some("Starbucks, Inc."));
    assert_eq!(
        obs[0].description.as_deref(),
        Some("Iced Latte, Grande\nExtra Shot")
    );
    assert_eq!(obs[0].occurred_at, Some(1_742_020_200));

    let rep = reconcile(&obs).unwrap();
    assert!(rep.balance_verified);
    // Declared 3 rows / expense 50.00, observed 2 rows / expense 33.00 -> visible discrepancy.
    assert_eq!(rep.statement_controls.len(), 1);
    assert!(!rep.statement_controls[0].matches_control_totals);
    assert!(rep
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::StatementControlMismatch));

    // Verify JSON serialization round-trip of Report.
    let json = serde_json::to_string_pretty(&rep).unwrap();
    let decoded: crate::Report = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, rep);
}

#[test]
fn large_scale_reconcile_preserves_r15_r18_determinism_without_quadratic_blowup() {
    const PURCHASE_COUNT: usize = 2_000;
    const HARD_REFUND_COUNT: usize = 300;
    const FUZZY_REFUND_COUNT: usize = 50;
    const UNCONFIRMED_CAND_COUNT: usize = 50;
    const R15_COLLISION_PAIRS: usize = 25;

    let base_ts = 1_742_000_000_i64;
    let mut obs = Vec::with_capacity(
        PURCHASE_COUNT
            + HARD_REFUND_COUNT
            + FUZZY_REFUND_COUNT
            + UNCONFIRMED_CAND_COUNT
            + R15_COLLISION_PAIRS * 2,
    );

    // 2,000 confirmed purchases across 50 merchants.
    for i in 0..PURCHASE_COUNT {
        let merchant = format!("Merchant-{:02}", i % 50);
        let pid = format!("WX-P-{i:06}");
        let order = format!("ORD-{i:06}");
        let minor = 1_000 + ((i % 100) as i64) * 50;
        obs.push(make_expense(
            &format!("obs:p:{i:06}"),
            &merchant,
            &pid,
            Some(&order),
            "CNY",
            minor,
            base_ts + (i as i64) * 300,
        ));
    }

    // 300 hard-linked refunds (half via OriginalPaymentId, half via MerchantOrderId).
    for i in 0..HARD_REFUND_COUNT {
        let merchant = format!("Merchant-{:02}", i % 50);
        let rpid = format!("WX-R-{i:06}");
        let minor = 500;
        if i % 2 == 0 {
            obs.push(make_refund(
                &format!("obs:rh:{i:06}"),
                &merchant,
                &rpid,
                None,
                Some(&format!("WX-P-{i:06}")),
                "CNY",
                minor,
                base_ts + (i as i64) * 300 + 3_600,
            ));
        } else {
            obs.push(make_refund(
                &format!("obs:rh:{i:06}"),
                &merchant,
                &rpid,
                Some(&format!("ORD-{i:06}")),
                None,
                "CNY",
                minor,
                base_ts + (i as i64) * 300 + 3_600,
            ));
        }
    }

    // 50 unmatched refunds that must emit FuzzyRefundTarget review candidates.
    for i in 0..FUZZY_REFUND_COUNT {
        let target_idx = 500 + i;
        let merchant = format!("Merchant-{:02}", target_idx % 50);
        obs.push(make_refund(
            &format!("obs:rf:{i:06}"),
            &merchant,
            &format!("WX-RF-{i:06}"),
            Some(&format!("UNMATCHED-ORD-{i:06}")),
            None,
            "CNY",
            500,
            base_ts + (target_idx as i64) * 300 + 7_200,
        ));
    }

    // 50 unconfirmed anonymous candidates matching confirmed purchases by (tx_kind, amount, ±24h).
    for i in 0..UNCONFIRMED_CAND_COUNT {
        let target_idx = 1_000 + i;
        let minor = 1_000 + ((target_idx % 100) as i64) * 50;
        let mut anon = Observation::financial(format!("obs:anon:{i:06}"));
        anon.occurred_at = Some(base_ts + (target_idx as i64) * 300 + 60);
        anon.tx_kind = TxKind::Expense;
        anon.direction = Direction::Outflow;
        anon.status = ObservationStatus::Unconfirmed;
        anon.amount = Some(Money::new("CNY", minor).unwrap());
        anon.authoritative_source = false;
        anon.counterparty = None;
        obs.push(anon);
    }

    // 25 R15 collision pairs: distinct merchants & authoritative PaymentIds sharing a raw order.
    for i in 0..R15_COLLISION_PAIRS {
        let shared = format!("SHARED-R15-{i:04}");
        obs.push(make_expense(
            &format!("obs:r15a:{i:04}"),
            &format!("Alpha-{i:04}"),
            &format!("WX-R15-A-{i:04}"),
            Some(&shared),
            "CNY",
            3_300,
            base_ts + 900_000 + (i as i64) * 10,
        ));
        obs.push(make_expense(
            &format!("obs:r15b:{i:04}"),
            &format!("Beta-{i:04}"),
            &format!("WX-R15-B-{i:04}"),
            Some(&shared),
            "CNY",
            6_700,
            base_ts + 900_000 + (i as i64) * 10 + 1,
        ));
    }

    let rep_fwd = reconcile(&obs).unwrap();
    let mut rev_obs = obs.clone();
    rev_obs.reverse();
    let rep_rev = reconcile(&rev_obs).unwrap();

    // Permutation invariance across 2,450+ observations.
    assert_eq!(rep_fwd, rep_rev);
    assert!(rep_fwd.balance_verified);
    assert_eq!(
        rep_fwd.confirmed_settlements.len(),
        PURCHASE_COUNT + HARD_REFUND_COUNT + FUZZY_REFUND_COUNT + R15_COLLISION_PAIRS * 2
    );
    assert_eq!(rep_fwd.refund_allocations.len(), HARD_REFUND_COUNT);
    assert_eq!(
        rep_fwd.pending_refund_allocations.len(),
        FUZZY_REFUND_COUNT
    );
    assert_eq!(rep_fwd.rejected_matches.len(), R15_COLLISION_PAIRS);
    assert!(rep_fwd
        .match_candidates
        .iter()
        .any(|c| c.kind == MatchCandidateKind::UnconfirmedToConfirmed));
    assert!(rep_fwd
        .match_candidates
        .iter()
        .any(|c| c.kind == MatchCandidateKind::FuzzyRefundTarget));
}

#[test]
fn csv_export_neutralizes_formula_and_dde_injection_while_preserving_numeric_columns() {
    let mut o1 = make_expense(
        "obs:csv-sec-1",
        "=CMD|' /C calc'!A0",
        "WX-SEC-1",
        None,
        "CNY",
        12_345,
        1_742_004_000,
    );
    o1.description = Some("+HYPERLINK(\"https://evil.example\")".into());
    o1.pay_method = Some("-2+3+cmd|' /C calc'!A0".into());
    o1.category = Some("@SUM(1+1)*cmd|' /C calc'!A0".into());
    o1.tags = vec!["\t=1+1".into()];
    o1.remark = Some("\r=2+2".into());
    o1.discount = Some(Money::new("CNY", 500).unwrap());
    o1.fee = Some(Money::new("CNY", 100).unwrap());

    // Leading ASCII spaces before a trigger character must also be neutralized.
    let mut o2 = make_expense(
        "obs:csv-sec-2",
        "   =1+1",
        "WX-SEC-2",
        None,
        "CNY",
        5_000,
        1_742_004_010,
    );
    o2.description = Some("  \tpayload".into());
    o2.remark = Some("Normal memo with = inside".into());

    let mut report = reconcile(&[o1, o2]).unwrap();
    // Also verify a negative numeric column (e.g. negative minor amount / unix timestamp) is untouched.
    report.confirmed_settlements[1].occurred_at = Some(-100);

    let mut bytes = Vec::new();
    crate::export::write_csv(&report, &mut bytes).unwrap();
    let csv_text = String::from_utf8(bytes).unwrap();
    let rows = crate::csv::parse_rfc4180_records(&csv_text);
    assert_eq!(rows.len(), 3); // header + 2 rows (sorted by occurred_at: -100 first, then 1_742_004_000)

    // Row 1: o2 (occurred_at = -100)
    let row_o2 = &rows[1];
    assert_eq!(row_o2[3], "-100", "negative numeric unix timestamp must not be prefixed");
    assert_eq!(row_o2[7], "50.00", "numeric amount must remain untouched");
    assert_eq!(row_o2[8], "5000", "numeric amount_minor must remain untouched");
    assert_eq!(row_o2[11], "'   =1+1", "leading spaces before '=' must be neutralized");
    assert_eq!(row_o2[12], "'  \tpayload", "leading spaces before tab must be neutralized");
    assert_eq!(
        row_o2[16], "Normal memo with = inside",
        "benign text with embedded '=' must remain untouched"
    );

    // Row 2: o1 (all 6 trigger prefixes: =, +, -, @, \t, \r)
    let row_o1 = &rows[2];
    assert_eq!(row_o1[7], "123.45", "amount column must remain numeric");
    assert_eq!(row_o1[8], "12345", "amount_minor column must remain numeric");
    assert_eq!(row_o1[9], "5.00", "discount column must remain numeric");
    assert_eq!(row_o1[10], "1.00", "fee column must remain numeric");
    assert_eq!(row_o1[11], "'=CMD|' /C calc'!A0");
    assert_eq!(row_o1[12], "'+HYPERLINK(\"https://evil.example\")");
    assert_eq!(row_o1[13], "'-2+3+cmd|' /C calc'!A0");
    assert_eq!(row_o1[14], "'@SUM(1+1)*cmd|' /C calc'!A0");
    assert_eq!(row_o1[15], "'\t=1+1");
    assert_eq!(row_o1[16], "'\r=2+2");
}
