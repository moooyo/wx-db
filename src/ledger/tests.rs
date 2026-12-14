//! Regression tests for M5 Ledger (R15–R18), statement CSV parsing, precision rejection,
//! multi-currency posting balance, and permutation invariance.

use crate::ledger::{
    parse_statement, reconcile, AnchorRef, DecisionStatus, Direction, FxLeg, IdKind, IssueKind,
    ManualRevisionOp, MatchCandidateKind, Money, MoneyError, Observation, ObservationStatus,
    ParseIssueCode, PendingRefundStatus, Posting, RejectedMatchReason, ScopedId, SettlementStatus,
    TxKind, WECHAT_PAY_PROVIDER,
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

    // Explicit manual LinkRefund can allocate refund1 (60) and partial 40 of refund2,
    // while a manual attempt to allocate 50 of refund2 is rejected by cumulative limit.
    let link1 = Observation::manual_revision(
        "rev:link1",
        ManualRevisionOp::LinkRefund {
            refund_target: AnchorRef::ObservationUid("obs:r1".into()),
            purchase_target: AnchorRef::ObservationUid("obs:p1".into()),
            amount_minor: Some(6_000),
        },
        None,
    );
    let link2_excess = Observation::manual_revision(
        "rev:link2",
        ManualRevisionOp::LinkRefund {
            refund_target: AnchorRef::ObservationUid("obs:r2".into()),
            purchase_target: AnchorRef::ObservationUid("obs:p1".into()),
            amount_minor: Some(5_000),
        },
        None,
    );
    let rep_manual = reconcile(&[purchase, refund1, refund2, link1, link2_excess]).unwrap();
    assert_eq!(rep_manual.refund_allocations.len(), 1);
    assert_eq!(rep_manual.refund_allocations[0].allocated.minor, 6_000);
    assert_eq!(
        rep_manual
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:link1")
            .unwrap()
            .status,
        DecisionStatus::Applied
    );
    assert_eq!(
        rep_manual
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:link2")
            .unwrap()
            .status,
        DecisionStatus::Rejected
    );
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

    // Explicit FX leg balances independently in both currencies.
    let mut fx_obs = make_expense(
        "obs:fx",
        "FxDesk",
        "WX-FX-1",
        None,
        "CNY",
        72_500,
        1_742_000_500,
    );
    fx_obs.fx_leg = Some(FxLeg {
        target_amount: Money::new("USD", 10_000).unwrap(),
        target_account: Some("Assets:Bank:USD".into()),
        rate: "7.2500".into(),
        rate_date: "2025-03-15".into(),
        rate_source: "wechat_fx".into(),
        rounding_policy: Some("half_even".into()),
    });
    let rep_fx = reconcile(&[fx_obs]).unwrap();
    assert!(rep_fx.balance_verified);
    assert_eq!(
        rep_fx.journal_entries[0].balance_by_currency.get("CNY"),
        Some(&0)
    );
    assert_eq!(
        rep_fx.journal_entries[0].balance_by_currency.get("USD"),
        Some(&0)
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
// contradictory evidence, and manual revisions surviving parser upgrades.
// =============================================================================
#[test]
fn r18_overlapping_statements_failed_anonymous_and_revisions_surviving_parser_upgrade() {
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

    // Manual category override anchored by stable ScopedId (NOT parser version or row index).
    let set_cat_v1 = Observation::manual_revision(
        "rev:cat1",
        ManualRevisionOp::SetCategory {
            target: AnchorRef::ScopedId(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "4200009901")),
            category: Some("Food:Drinks".into()),
            tags: vec!["old".into()],
        },
        None,
    );
    let set_cat_v2 = Observation::manual_revision(
        "rev:cat2",
        ManualRevisionOp::SetCategory {
            target: AnchorRef::ScopedId(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "4200009901")),
            category: Some("Food:Coffee".into()),
            tags: vec!["work".into(), "morning".into()],
        },
        Some("rev:cat1".into()),
    );
    // Pending manual revision whose target does not exist yet.
    let pending_rev = Observation::manual_revision(
        "rev:future",
        ManualRevisionOp::SetCategory {
            target: AnchorRef::ScopedId(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "NONEXISTENT")),
            category: Some("Travel".into()),
            tags: vec![],
        },
        None,
    );
    // Unbalanced manual adjustment must be rejected visibly (never auto-balanced).
    let bad_adj = Observation::manual_revision(
        "rev:bad-adj",
        ManualRevisionOp::PostAdjustment {
            description: "Unbalanced edit".into(),
            occurred_at: 1_742_030_000,
            source_tz_offset: 28_800,
            postings: vec![
                Posting {
                    account: "Expenses:Misc".into(),
                    amount: Money::new("CNY", 500).unwrap(),
                },
                Posting {
                    account: "Assets:WeChat:Wallet".into(),
                    amount: Money::new("CNY", -400).unwrap(),
                },
            ],
        },
        None,
    );

    obs.push(set_cat_v1);
    obs.push(set_cat_v2);
    obs.push(pending_rev);
    obs.push(bad_adj);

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

    // 4. Manual revision lifecycle: superseded, applied, pending, unbalanced rejected.
    assert_eq!(
        report_v2.confirmed_settlements[0].category.as_deref(),
        Some("Food:Coffee")
    );
    assert_eq!(
        report_v2.confirmed_settlements[0].tags,
        vec!["morning".to_string(), "work".to_string()]
    );
    assert_eq!(
        report_v2
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:cat1")
            .unwrap()
            .status,
        DecisionStatus::Superseded
    );
    assert_eq!(
        report_v2
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:cat2")
            .unwrap()
            .status,
        DecisionStatus::Applied
    );
    assert_eq!(
        report_v2
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:future")
            .unwrap()
            .status,
        DecisionStatus::Pending
    );
    assert_eq!(
        report_v2
            .decisions
            .iter()
            .find(|d| d.revision_uid == "rev:bad-adj")
            .unwrap()
            .status,
        DecisionStatus::Rejected
    );
    assert!(report_v2
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::UnbalancedManualEntry));
    assert!(report_v2.balance_verified);

    // 5. Simulate parser upgrade (wxcsv-v2 -> wxcsv-v3 with altered default descriptions/categories):
    //    Settlement ID and applied manual revisions MUST survive intact!
    let mut upgraded_obs = obs.clone();
    for o in &mut upgraded_obs {
        if o.parser_version == "wxcsv-v2" {
            o.parser_version = "wxcsv-v3".to_string();
            o.description = Some("Upgraded Parser Description".to_string());
            o.category = Some("AutoGuessed:Other".to_string());
        }
    }
    let report_v3 = reconcile(&upgraded_obs).unwrap();
    assert_eq!(
        report_v3.confirmed_settlements[0].id,
        report_v2.confirmed_settlements[0].id
    );
    assert_eq!(
        report_v3.confirmed_settlements[0].category.as_deref(),
        Some("Food:Coffee")
    );
    assert_eq!(
        report_v3.confirmed_settlements[0].applied_revision_uids,
        vec!["rev:cat2".to_string()]
    );
    assert!(report_v3.balance_verified);
}

#[test]
fn r18_conflicting_uid_contradictory_amounts_atomic_merge_and_split() {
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

    // Different UIDs, same authoritative PaymentId, contradictory amounts -> Disputed until ResolveConflict.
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
    let rep_disputed = reconcile(&[c1.clone(), c2.clone()]).unwrap();
    assert!(rep_disputed.confirmed_settlements.is_empty());
    assert_eq!(rep_disputed.totals_by_currency["CNY"].disputed_minor, 1_000);
    assert!(rep_disputed
        .issues
        .iter()
        .any(|i| i.kind == IssueKind::AmountContradiction));

    let resolve = Observation::manual_revision(
        "rev:resolve",
        ManualRevisionOp::ResolveConflict {
            target: AnchorRef::ScopedId(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "WX-CONFLICT")),
            chosen_observation_uid: "obs:c2".into(),
            note: Some("verified against bank receipt".into()),
        },
        None,
    );
    let rep_resolved = reconcile(&[c1, c2, resolve]).unwrap();
    assert_eq!(rep_resolved.confirmed_settlements.len(), 1);
    assert_eq!(rep_resolved.confirmed_settlements[0].amount.minor, 1_200);

    // Atomic MergeTargets: 3 anchors with 1 missing stays Pending, never partially merges 2.
    let m1 = make_expense("obs:m1", "Shop", "WX-M1", None, "CNY", 500, 1_742_000_000);
    let m2 = make_expense("obs:m2", "Shop", "WX-M2", None, "CNY", 500, 1_742_000_001);
    let partial_merge = Observation::manual_revision(
        "rev:merge3",
        ManualRevisionOp::MergeTargets {
            targets: vec![
                AnchorRef::ObservationUid("obs:m1".into()),
                AnchorRef::ObservationUid("obs:m2".into()),
                AnchorRef::ObservationUid("obs:m3-missing".into()),
            ],
            note: None,
        },
        None,
    );
    let rep_merge = reconcile(&[m1, m2, partial_merge]).unwrap();
    assert_eq!(rep_merge.confirmed_settlements.len(), 2);
    assert_eq!(rep_merge.decisions[0].status, DecisionStatus::Pending);

    // Durable SplitTargets prevents merging observations that share an authoritative PaymentId.
    let s1 = make_expense(
        "obs:s1",
        "Shop",
        "WX-SHARED",
        None,
        "CNY",
        500,
        1_742_000_000,
    );
    let s2 = make_expense(
        "obs:s2",
        "Shop",
        "WX-SHARED",
        None,
        "CNY",
        500,
        1_742_000_001,
    );
    let split = Observation::manual_revision(
        "rev:split",
        ManualRevisionOp::SplitTargets {
            targets: vec![
                AnchorRef::ObservationUid("obs:s1".into()),
                AnchorRef::ObservationUid("obs:s2".into()),
            ],
            note: Some("two separate charges sharing reused ID".into()),
        },
        None,
    );
    let rep_split = reconcile(&[s1, s2, split]).unwrap();
    assert_eq!(rep_split.confirmed_settlements.len(), 2);
    assert_eq!(
        rep_split.totals_by_currency["CNY"].confirmed_expense_minor,
        1_000
    );
    assert!(rep_split
        .rejected_matches
        .iter()
        .any(|r| r.reason == RejectedMatchReason::ExplicitOwnerSplit));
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
    let decoded: crate::ledger::Report = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, rep);
}
