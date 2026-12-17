use super::*;

pub(super) fn find_hard_purchase_candidates<'a>(
    refund: &Settlement,
    purchases: &[&'a Settlement],
) -> Vec<(&'a Settlement, ScopedId)> {
    // Priority 1: Explicit OriginalPaymentId -> purchase PaymentId.
    let orig_pids: Vec<&ScopedId> = refund
        .identifiers
        .iter()
        .filter(|sid| sid.kind == IdKind::OriginalPaymentId && !sid.value.is_empty())
        .collect();

    if !orig_pids.is_empty() {
        let mut matched = Vec::new();
        for p in purchases {
            for opid in &orig_pids {
                let target = ScopedId {
                    provider: opid.provider.clone(),
                    scope: opid.scope.clone(),
                    kind: IdKind::PaymentId,
                    value: opid.value.clone(),
                };
                if p.identifiers.iter().any(|sid| sid == &target) {
                    matched.push((*p, (*opid).clone()));
                    break;
                }
            }
        }
        return matched;
    }

    // Priority 2: Explicit OriginalMerchantOrderId or merchant-scoped MerchantOrderId -> purchase MerchantOrderId.
    let order_refs: Vec<&ScopedId> = refund
        .identifiers
        .iter()
        .filter(|sid| {
            matches!(
                sid.kind,
                IdKind::OriginalMerchantOrderId | IdKind::MerchantOrderId
            ) && !sid.value.is_empty()
        })
        .collect();

    if order_refs.is_empty() {
        return Vec::new();
    }

    let mut matched = Vec::new();
    for p in purchases {
        for oref in &order_refs {
            let target = ScopedId {
                provider: oref.provider.clone(),
                scope: oref.scope.clone(),
                kind: IdKind::MerchantOrderId,
                value: oref.value.clone(),
            };
            if p.identifiers.iter().any(|sid| sid == &target) {
                matched.push((*p, (*oref).clone()));
                break;
            }
        }
    }
    matched
}

pub(super) fn emit_fuzzy_refund_candidates(
    refund: &Settlement,
    purchases: &[&Settlement],
    out: &mut Vec<MatchCandidate>,
) -> Vec<String> {
    let mut cand_ids = Vec::new();
    for p in purchases {
        if !refund.amount.is_compatible(&p.amount) || refund.amount.minor > p.amount.minor {
            continue;
        }
        let same_cp = match (&refund.counterparty, &p.counterparty) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if !same_cp {
            continue;
        }
        if let (Some(rt), Some(pt)) = (refund.occurred_at, p.occurred_at) {
            let delta = rt - pt;
            if !(-86_400..=90 * 86_400).contains(&delta) {
                continue;
            }
        }
        let cid = deterministic_id(
            "cand",
            "wx-db:ledger:v2:candidate:fuzzy_refund",
            &[&refund.id, &p.id],
        );
        out.push(MatchCandidate {
            id: cid,
            kind: MatchCandidateKind::FuzzyRefundTarget,
            left_settlement_id: refund.id.clone(),
            right_settlement_id: p.id.clone(),
            reason:
                "fuzzy counterparty/currency/amount match without hard order link; review required"
                    .to_string(),
        });
        cand_ids.push(p.id.clone());
    }
    cand_ids.sort();
    cand_ids
}

