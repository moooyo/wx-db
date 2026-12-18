use std::cell::OnceCell;

use super::*;

struct FuzzyPurchaseBucket {
    timed: Vec<(i64, usize)>,
    untimed: Vec<usize>,
}

/// Deterministic BTreeMap indexes over confirmed purchases for O(log P) hard and fuzzy
/// refund target lookups without arrival-order bias.
pub(super) struct PurchaseIndex<'a, 'b> {
    purchases: &'b [&'a Settlement],
    /// `(provider, scope, value)` -> ascending indices into `purchases`.
    by_payment_id: BTreeMap<(&'a str, &'a str, &'a str), Vec<usize>>,
    /// `(provider, scope, value)` -> ascending indices into `purchases`.
    by_merchant_order_id: BTreeMap<(&'a str, &'a str, &'a str), Vec<usize>>,
    /// Lazily constructed `(counterparty, currency, scale)` -> time-partitioned purchase indices.
    fuzzy_by_cp_currency: OnceCell<BTreeMap<(&'a str, &'a str, u8), FuzzyPurchaseBucket>>,
}

impl<'a, 'b> PurchaseIndex<'a, 'b> {
    pub(super) fn build(purchases: &'b [&'a Settlement]) -> Self {
        let mut by_payment_id: BTreeMap<(&'a str, &'a str, &'a str), Vec<usize>> = BTreeMap::new();
        let mut by_merchant_order_id: BTreeMap<(&'a str, &'a str, &'a str), Vec<usize>> =
            BTreeMap::new();

        for (idx, p) in purchases.iter().enumerate() {
            for sid in &p.identifiers {
                if sid.value.is_empty() {
                    continue;
                }
                let key = (sid.provider.as_str(), sid.scope.as_str(), sid.value.as_str());
                match sid.kind {
                    IdKind::PaymentId => {
                        by_payment_id.entry(key).or_default().push(idx);
                    }
                    IdKind::MerchantOrderId => {
                        by_merchant_order_id.entry(key).or_default().push(idx);
                    }
                    _ => {}
                }
            }
        }

        Self {
            purchases,
            by_payment_id,
            by_merchant_order_id,
            fuzzy_by_cp_currency: OnceCell::new(),
        }
    }

    fn lookup_refs(
        &self,
        index: &BTreeMap<(&'a str, &'a str, &'a str), Vec<usize>>,
        refs: &[&'a ScopedId],
    ) -> Vec<(&'a Settlement, ScopedId)> {
        if refs.len() == 1 {
            let r = refs[0];
            let key = (r.provider.as_str(), r.scope.as_str(), r.value.as_str());
            return index
                .get(&key)
                .map(|indices| {
                    indices
                        .iter()
                        .map(|&idx| (self.purchases[idx], r.clone()))
                        .collect()
                })
                .unwrap_or_default();
        }

        // Preserve exact first-matching-ref semantics per purchase in ascending purchase order.
        let mut matched: BTreeMap<usize, &'a ScopedId> = BTreeMap::new();
        for &r in refs {
            let key = (r.provider.as_str(), r.scope.as_str(), r.value.as_str());
            if let Some(indices) = index.get(&key) {
                for &idx in indices {
                    matched.entry(idx).or_insert(r);
                }
            }
        }
        matched
            .into_iter()
            .map(|(idx, r)| (self.purchases[idx], r.clone()))
            .collect()
    }

    pub(super) fn find_hard_candidates(
        &self,
        refund: &'a Settlement,
    ) -> Vec<(&'a Settlement, ScopedId)> {
        // Priority 1: Explicit OriginalPaymentId -> purchase PaymentId.
        let orig_pids: Vec<&'a ScopedId> = refund
            .identifiers
            .iter()
            .filter(|sid| sid.kind == IdKind::OriginalPaymentId && !sid.value.is_empty())
            .collect();

        if !orig_pids.is_empty() {
            return self.lookup_refs(&self.by_payment_id, &orig_pids);
        }

        // Priority 2: Explicit OriginalMerchantOrderId or merchant-scoped MerchantOrderId -> purchase MerchantOrderId.
        let order_refs: Vec<&'a ScopedId> = refund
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

        self.lookup_refs(&self.by_merchant_order_id, &order_refs)
    }

    fn fuzzy_index(&self) -> &BTreeMap<(&'a str, &'a str, u8), FuzzyPurchaseBucket> {
        self.fuzzy_by_cp_currency.get_or_init(|| {
            let mut map: BTreeMap<(&'a str, &'a str, u8), FuzzyPurchaseBucket> = BTreeMap::new();
            for (idx, p) in self.purchases.iter().enumerate() {
                let Some(cp) = p.counterparty.as_deref() else {
                    continue;
                };
                let bucket = map
                    .entry((cp, p.amount.currency.as_str(), p.amount.scale))
                    .or_insert_with(|| FuzzyPurchaseBucket {
                        timed: Vec::new(),
                        untimed: Vec::new(),
                    });
                if let Some(pt) = p.occurred_at {
                    bucket.timed.push((pt, idx));
                } else {
                    bucket.untimed.push(idx);
                }
            }
            for bucket in map.values_mut() {
                bucket.timed.sort_unstable();
            }
            map
        })
    }

    pub(super) fn emit_fuzzy_candidates(
        &self,
        refund: &'a Settlement,
        out: &mut Vec<MatchCandidate>,
    ) -> Vec<String> {
        let Some(cp) = refund.counterparty.as_deref() else {
            return Vec::new();
        };
        let key = (cp, refund.amount.currency.as_str(), refund.amount.scale);
        let Some(bucket) = self.fuzzy_index().get(&key) else {
            return Vec::new();
        };

        let mut cand_ids = Vec::new();
        let mut consider = |p: &Settlement| {
            if !refund.amount.is_compatible(&p.amount) || refund.amount.minor > p.amount.minor {
                return;
            }
            if let (Some(rt), Some(pt)) = (refund.occurred_at, p.occurred_at) {
                let delta = rt - pt;
                if !(-86_400..=90 * 86_400).contains(&delta) {
                    return;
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
        };

        if let Some(rt) = refund.occurred_at {
            let min_pt = rt.saturating_sub(90 * 86_400);
            let max_pt = rt.saturating_add(86_400);
            let lo = bucket.timed.partition_point(|(pt, _)| *pt < min_pt);
            let hi = bucket.timed.partition_point(|(pt, _)| *pt <= max_pt);
            for &(_, idx) in &bucket.timed[lo..hi] {
                consider(self.purchases[idx]);
            }
        } else {
            for &(_, idx) in &bucket.timed {
                consider(self.purchases[idx]);
            }
        }
        for &idx in &bucket.untimed {
            consider(self.purchases[idx]);
        }

        cand_ids.sort();
        cand_ids
    }
}

