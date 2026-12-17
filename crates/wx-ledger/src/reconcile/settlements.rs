use super::*;

pub(super) fn has_conflicting_authoritative_ids(a: &Observation, b: &Observation) -> bool {
    let mut map_a: BTreeMap<(&str, &str, IdKind), BTreeSet<&str>> = BTreeMap::new();
    let mut map_b: BTreeMap<(&str, &str, IdKind), BTreeSet<&str>> = BTreeMap::new();

    for sid in &a.identifiers {
        if sid.is_authoritative() && !sid.value.is_empty() {
            map_a
                .entry((sid.provider.as_str(), sid.scope.as_str(), sid.kind))
                .or_default()
                .insert(sid.value.as_str());
        }
    }
    for sid in &b.identifiers {
        if sid.is_authoritative() && !sid.value.is_empty() {
            map_b
                .entry((sid.provider.as_str(), sid.scope.as_str(), sid.kind))
                .or_default()
                .insert(sid.value.as_str());
        }
    }

    for (key, vals_a) in &map_a {
        if let Some(vals_b) = map_b.get(key) {
            if vals_a.is_disjoint(vals_b) {
                return true;
            }
        }
    }
    false
}

pub(super) fn compute_settlement_id(comp_obs: &[&Observation], was_split: bool) -> String {
    if !was_split {
        let mut auth_keys: Vec<String> = comp_obs
            .iter()
            .flat_map(|o| o.identifiers.iter())
            .filter(|sid| sid.is_authoritative() && !sid.value.is_empty())
            .map(ScopedId::canonical_key)
            .collect();
        auth_keys.sort();
        auth_keys.dedup();
        if !auth_keys.is_empty() {
            let refs: Vec<&str> = auth_keys.iter().map(String::as_str).collect();
            return deterministic_id("stl", "wx-db:ledger:v2:settlement:auth_id", &refs);
        }
    }

    let mut uids: Vec<&str> = comp_obs.iter().map(|o| o.uid.as_str()).collect();
    uids.sort();
    uids.dedup();
    deterministic_id("stl", "wx-db:ledger:v2:settlement:obs", &uids)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_settlement(
    settlement_id: &str,
    comp_obs: &[&Observation],
    chosen_override: Option<&Observation>,
    confirm_revs: &[String],
    category_revs: Option<&Vec<CategoryOverride>>,
    applied_revision_uids: &mut Vec<String>,
    decision_outcomes: &mut BTreeMap<String, DecisionOutcome>,
    issues: &mut Vec<Issue>,
) -> Settlement {
    let supporting_observation_uids: Vec<String> = comp_obs.iter().map(|o| o.uid.clone()).collect();
    let status_history: Vec<StatusRecord> = comp_obs
        .iter()
        .map(|o| StatusRecord {
            observation_uid: o.uid.clone(),
            status: o.status,
            raw_status: o.raw_status.clone(),
            authoritative_source: o.authoritative_source,
        })
        .collect();

    let mut identifiers: Vec<ScopedId> = comp_obs
        .iter()
        .flat_map(|o| o.identifiers.iter().cloned())
        .collect();
    identifiers.sort();
    identifiers.dedup();

    // Determine effective evidence set (authoritative sources take precedence over contextual messages).
    let authoritative: Vec<&Observation> = comp_obs
        .iter()
        .copied()
        .filter(|o| o.authoritative_source)
        .collect();
    let has_authoritative = !authoritative.is_empty();
    let preferred: &[&Observation] = if has_authoritative {
        &authoritative
    } else {
        comp_obs
    };

    let (status, rep_obs) = if let Some(chosen) = chosen_override {
        let st = match chosen.status {
            ObservationStatus::Confirmed => SettlementStatus::Confirmed,
            ObservationStatus::Pending => SettlementStatus::Pending,
            ObservationStatus::Failed => SettlementStatus::Failed,
            ObservationStatus::Unconfirmed | ObservationStatus::Unparseable => {
                SettlementStatus::Unconfirmed
            }
        };
        (st, chosen)
    } else {
        evaluate_cluster_evidence(settlement_id, preferred, has_authoritative, issues)
    };

    // Apply ConfirmCandidate revisions if present.
    let mut final_status = status;
    if !confirm_revs.is_empty() {
        match final_status {
            SettlementStatus::Unconfirmed | SettlementStatus::Pending => {
                final_status = SettlementStatus::Confirmed;
                for rev_uid in confirm_revs {
                    applied_revision_uids.push(rev_uid.clone());
                    decision_outcomes.insert(
                        rev_uid.clone(),
                        DecisionOutcome {
                            revision_uid: rev_uid.clone(),
                            status: DecisionStatus::Applied,
                            resolved_settlement_ids: vec![settlement_id.to_string()],
                            detail: Some("candidate explicitly confirmed by owner".to_string()),
                        },
                    );
                }
            }
            SettlementStatus::Confirmed => {
                for rev_uid in confirm_revs {
                    applied_revision_uids.push(rev_uid.clone());
                    decision_outcomes.insert(
                        rev_uid.clone(),
                        DecisionOutcome {
                            revision_uid: rev_uid.clone(),
                            status: DecisionStatus::Applied,
                            resolved_settlement_ids: vec![settlement_id.to_string()],
                            detail: Some("settlement already confirmed".to_string()),
                        },
                    );
                }
            }
            SettlementStatus::Failed | SettlementStatus::Disputed => {
                for rev_uid in confirm_revs {
                    decision_outcomes.insert(
                        rev_uid.clone(),
                        DecisionOutcome {
                            revision_uid: rev_uid.clone(),
                            status: DecisionStatus::Rejected,
                            resolved_settlement_ids: vec![settlement_id.to_string()],
                            detail: Some(
                                "ConfirmCandidate cannot override a failed or disputed settlement; use ResolveConflict"
                                    .to_string(),
                            ),
                        },
                    );
                }
            }
        }
    }

    if final_status == SettlementStatus::Unconfirmed {
        issues.push(make_issue(
            IssueKind::UnconfirmedCandidate,
            format!(
                "settlement '{settlement_id}' ({}) is unconfirmed/anonymous and excluded from confirmed totals",
                rep_obs.amount.as_ref().unwrap()
            ),
            supporting_observation_uids.clone(),
            vec![settlement_id.to_string()],
            rep_obs.amount.as_ref().map(|m| m.currency.clone()),
            None,
            rep_obs.amount.as_ref().map(|m| m.minor),
        ));
    }

    // Deterministically pick earliest occurred_at from preferred observations (or all observations).
    let occurred_at = preferred
        .iter()
        .filter_map(|o| o.occurred_at)
        .min()
        .or_else(|| comp_obs.iter().filter_map(|o| o.occurred_at).min());

    let source_tz_offset = rep_obs.source_tz_offset;
    let counterparty = preferred
        .iter()
        .find_map(|o| o.counterparty.clone())
        .or_else(|| comp_obs.iter().find_map(|o| o.counterparty.clone()));
    let description = preferred
        .iter()
        .find_map(|o| o.description.clone())
        .or_else(|| comp_obs.iter().find_map(|o| o.description.clone()));
    let pay_method = preferred
        .iter()
        .find_map(|o| o.pay_method.clone())
        .or_else(|| comp_obs.iter().find_map(|o| o.pay_method.clone()));
    let remark = preferred
        .iter()
        .find_map(|o| o.remark.clone())
        .or_else(|| comp_obs.iter().find_map(|o| o.remark.clone()));

    let discount = rep_obs
        .discount
        .clone()
        .or_else(|| preferred.iter().find_map(|o| o.discount.clone()));
    let fee = rep_obs
        .fee
        .clone()
        .or_else(|| preferred.iter().find_map(|o| o.fee.clone()));
    let fx_leg = rep_obs
        .fx_leg
        .clone()
        .or_else(|| preferred.iter().find_map(|o| o.fx_leg.clone()));

    // Default category/tags from observations, then apply owner SetCategory overrides.
    let mut category = preferred
        .iter()
        .find_map(|o| o.category.clone())
        .or_else(|| comp_obs.iter().find_map(|o| o.category.clone()));
    let mut tags: Vec<String> = comp_obs
        .iter()
        .flat_map(|o| o.tags.iter().cloned())
        .collect();
    tags.sort();
    tags.dedup();

    if let Some(cat_list) = category_revs {
        let distinct_targets: BTreeSet<(&Option<String>, &Vec<String>)> =
            cat_list.iter().map(|(_, c, t)| (c, t)).collect();
        if distinct_targets.len() > 1 {
            for (rev_uid, _, _) in cat_list {
                decision_outcomes.insert(
                    rev_uid.clone(),
                    DecisionOutcome {
                        revision_uid: rev_uid.clone(),
                        status: DecisionStatus::Conflict,
                        resolved_settlement_ids: vec![settlement_id.to_string()],
                        detail: Some(
                            "contradictory SetCategory revisions on same settlement without explicit supersession"
                                .to_string(),
                        ),
                    },
                );
                issues.push(make_issue(
                    IssueKind::ConflictingDecision,
                    format!(
                        "contradictory SetCategory revision '{rev_uid}' on settlement '{settlement_id}'"
                    ),
                    vec![rev_uid.clone()],
                    vec![settlement_id.to_string()],
                    None,
                    None,
                    None,
                ));
            }
        } else if let Some((_, chosen_cat, chosen_tags)) = cat_list.first() {
            category = chosen_cat.clone();
            tags = chosen_tags.clone();
            for (rev_uid, _, _) in cat_list {
                applied_revision_uids.push(rev_uid.clone());
                decision_outcomes.insert(
                    rev_uid.clone(),
                    DecisionOutcome {
                        revision_uid: rev_uid.clone(),
                        status: DecisionStatus::Applied,
                        resolved_settlement_ids: vec![settlement_id.to_string()],
                        detail: Some(match chosen_cat {
                            Some(c) => format!("category set to '{c}'"),
                            None => "category explicitly cleared".to_string(),
                        }),
                    },
                );
            }
        }
    }

    applied_revision_uids.sort();
    applied_revision_uids.dedup();

    Settlement {
        id: settlement_id.to_string(),
        status: final_status,
        tx_kind: rep_obs.tx_kind,
        direction: rep_obs.direction,
        occurred_at,
        source_tz_offset,
        amount: rep_obs.amount.clone().unwrap(),
        discount,
        fee,
        fx_leg,
        counterparty,
        description,
        pay_method,
        category,
        tags,
        remark,
        identifiers,
        supporting_observation_uids,
        applied_revision_uids: applied_revision_uids.clone(),
        status_history,
    }
}

pub(super) fn evaluate_cluster_evidence<'a>(
    settlement_id: &str,
    preferred: &[&'a Observation],
    has_authoritative: bool,
    issues: &mut Vec<Issue>,
) -> (SettlementStatus, &'a Observation) {
    let confirmed: Vec<&Observation> = preferred
        .iter()
        .copied()
        .filter(|o| o.status == ObservationStatus::Confirmed)
        .collect();
    let failed: Vec<&Observation> = preferred
        .iter()
        .copied()
        .filter(|o| o.status == ObservationStatus::Failed)
        .collect();
    let pending: Vec<&Observation> = preferred
        .iter()
        .copied()
        .filter(|o| o.status == ObservationStatus::Pending)
        .collect();

    let all_uids: Vec<String> = preferred.iter().map(|o| o.uid.clone()).collect();

    // Contradiction: Confirmed vs Failed on the same authoritative identity.
    if !confirmed.is_empty() && !failed.is_empty() {
        issues.push(make_issue(
            IssueKind::StatusContradiction,
            format!(
                "settlement '{settlement_id}' has contradictory Confirmed and Failed observations"
            ),
            all_uids,
            vec![settlement_id.to_string()],
            confirmed[0].amount.as_ref().map(|m| m.currency.clone()),
            None,
            None,
        ));
        return (SettlementStatus::Disputed, confirmed[0]);
    }

    if !confirmed.is_empty() {
        let rep = confirmed[0];
        let rep_amount = rep.amount.as_ref().unwrap();

        let mut contradictory = false;
        let mut alt_minor = None;
        for other in confirmed.iter().skip(1) {
            let other_amount = other.amount.as_ref().unwrap();
            let discount_conflict = match (&rep.discount, &other.discount) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            let fee_conflict = match (&rep.fee, &other.fee) {
                (Some(a), Some(b)) => a != b,
                _ => false,
            };
            if other_amount != rep_amount
                || other.tx_kind != rep.tx_kind
                || other.direction != rep.direction
                || discount_conflict
                || fee_conflict
            {
                contradictory = true;
                alt_minor = Some(other_amount.minor);
                break;
            }
        }

        if contradictory {
            issues.push(make_issue(
                IssueKind::AmountContradiction,
                format!(
                    "settlement '{settlement_id}' has contradictory confirmed observations (amounts/kinds differ); requires ResolveConflict"
                ),
                all_uids,
                vec![settlement_id.to_string()],
                Some(rep_amount.currency.clone()),
                Some(rep_amount.minor),
                alt_minor,
            ));
            return (SettlementStatus::Disputed, rep);
        }

        if !has_authoritative {
            // Contextual-only observations cannot auto-confirm without owner ConfirmCandidate.
            return (SettlementStatus::Unconfirmed, rep);
        }

        return (SettlementStatus::Confirmed, rep);
    }

    if !failed.is_empty() {
        return (SettlementStatus::Failed, failed[0]);
    }

    if !pending.is_empty() {
        return (SettlementStatus::Pending, pending[0]);
    }

    (SettlementStatus::Unconfirmed, preferred[0])
}

pub(super) fn shared_raw_merchant_order(a: &Settlement, b: &Settlement) -> Option<String> {
    let orders_a: BTreeSet<&str> = a
        .identifiers
        .iter()
        .filter(|sid| sid.kind == IdKind::MerchantOrderId && !sid.value.is_empty())
        .map(|sid| sid.value.as_str())
        .collect();
    b.identifiers
        .iter()
        .filter(|sid| sid.kind == IdKind::MerchantOrderId && !sid.value.is_empty())
        .find(|sid| orders_a.contains(sid.value.as_str()))
        .map(|sid| sid.value.clone())
}

pub(super) fn settlements_have_distinct_payment_ids(a: &Settlement, b: &Settlement) -> bool {
    let mut pa: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut pb: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for sid in &a.identifiers {
        if sid.is_authoritative() && !sid.value.is_empty() {
            pa.entry(sid.provider.as_str())
                .or_default()
                .insert(sid.value.as_str());
        }
    }
    for sid in &b.identifiers {
        if sid.is_authoritative() && !sid.value.is_empty() {
            pb.entry(sid.provider.as_str())
                .or_default()
                .insert(sid.value.as_str());
        }
    }
    for (prov, vals_a) in &pa {
        if let Some(vals_b) = pb.get(prov) {
            if vals_a.is_disjoint(vals_b) {
                return true;
            }
        }
    }
    false
}

pub(super) fn maybe_push_fuzzy_settlement_candidate(
    cand: &Settlement,
    confirmed: &Settlement,
    out: &mut Vec<MatchCandidate>,
) {
    if cand.status != SettlementStatus::Unconfirmed
        || confirmed.status != SettlementStatus::Confirmed
    {
        return;
    }
    if cand.identifiers.iter().any(ScopedId::is_authoritative) {
        return;
    }
    if cand.tx_kind != confirmed.tx_kind || cand.amount != confirmed.amount {
        return;
    }
    if let (Some(t1), Some(t2)) = (cand.occurred_at, confirmed.occurred_at) {
        if (t1 - t2).abs() > 86_400 {
            return;
        }
    }
    let cp_compatible = match (&cand.counterparty, &confirmed.counterparty) {
        (None, _) => true, // Anonymous candidate
        (Some(a), Some(b)) => a == b,
        (Some(_), None) => false,
    };
    if !cp_compatible {
        return;
    }

    let id = deterministic_id(
        "cand",
        "wx-db:ledger:v2:candidate:unconfirmed_to_confirmed",
        &[&cand.id, &confirmed.id],
    );
    out.push(MatchCandidate {
        id,
        kind: MatchCandidateKind::UnconfirmedToConfirmed,
        left_settlement_id: cand.id.clone(),
        right_settlement_id: confirmed.id.clone(),
        reason: "unconfirmed or anonymous observation matches confirmed settlement amount/time; review required before merging"
            .to_string(),
    });
}

