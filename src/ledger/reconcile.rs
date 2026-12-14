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

use crate::ledger::ids::{deterministic_id, IdKind, ScopedId};
use crate::ledger::model::{
    AllocationSource, AnchorRef, CurrencyBalanceCheck, CurrencySummary, DecisionOutcome,
    DecisionStatus, Direction, Issue, IssueKind, JournalEntry, ManualRevision, ManualRevisionOp,
    MatchCandidate, MatchCandidateKind, Observation, ObservationKind, ObservationStatus,
    ParseIssueRecord, PendingRefundAllocation, PendingRefundStatus, Posting, ReconcileStats,
    RefundAllocation, RejectedMatch, RejectedMatchReason, Report, Settlement, SettlementStatus,
    StatementControl, StatementControlBucket, StatementControlReport, StatusRecord, TxKind,
};
use crate::ledger::money::{currency_scale, Money};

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
    let mut revision_all: Vec<(&Observation, &ManualRevision)> = Vec::new();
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
            ObservationKind::ManualRevision => {
                if let Some(ref rev) = first.manual_revision {
                    revision_all.push((first, rev));
                } else {
                    issues.push(make_issue(
                        IssueKind::ConflictingDecision,
                        format!("manual revision observation '{uid}' is missing manual_revision payload"),
                        vec![(*uid).to_string()],
                        vec![],
                        None,
                        None,
                        None,
                    ));
                }
            }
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
    // Step 3: Evaluate manual revision supersession and structural decisions
    // -------------------------------------------------------------------------
    let rev_map: BTreeMap<String, (&Observation, &ManualRevision)> = revision_all
        .iter()
        .map(|&(obs, rev)| (obs.uid.clone(), (obs, rev)))
        .collect();

    let mut decision_outcomes: BTreeMap<String, DecisionOutcome> = BTreeMap::new();
    let mut superseded_uids: BTreeSet<String> = BTreeSet::new();
    let mut cycle_uids: BTreeSet<String> = BTreeSet::new();

    for (uid, (_, rev)) in &rev_map {
        if let Some(ref target_uid) = rev.supersedes {
            if !rev_map.contains_key(target_uid) {
                decision_outcomes.insert(
                    uid.clone(),
                    DecisionOutcome {
                        revision_uid: uid.clone(),
                        status: DecisionStatus::Pending,
                        resolved_settlement_ids: vec![],
                        detail: Some(format!(
                            "superseded revision '{target_uid}' not present in input"
                        )),
                    },
                );
                continue;
            }
            // Detect supersession cycle.
            let mut cursor = Some(target_uid.as_str());
            let mut visited = BTreeSet::new();
            visited.insert(uid.as_str());
            let mut has_cycle = false;
            while let Some(curr) = cursor {
                if !visited.insert(curr) {
                    has_cycle = true;
                    break;
                }
                cursor = rev_map.get(curr).and_then(|(_, r)| r.supersedes.as_deref());
            }
            if has_cycle {
                for v in visited {
                    cycle_uids.insert(v.to_string());
                }
            } else {
                superseded_uids.insert(target_uid.clone());
            }
        }
    }

    for uid in &cycle_uids {
        decision_outcomes.insert(
            uid.clone(),
            DecisionOutcome {
                revision_uid: uid.clone(),
                status: DecisionStatus::Conflict,
                resolved_settlement_ids: vec![],
                detail: Some("manual revision supersession cycle detected".to_string()),
            },
        );
        issues.push(make_issue(
            IssueKind::ConflictingDecision,
            format!("manual revision '{uid}' participates in a supersession cycle"),
            vec![uid.clone()],
            vec![],
            None,
            None,
            None,
        ));
    }

    for uid in &superseded_uids {
        if !decision_outcomes.contains_key(uid) {
            decision_outcomes.insert(
                uid.clone(),
                DecisionOutcome {
                    revision_uid: uid.clone(),
                    status: DecisionStatus::Superseded,
                    resolved_settlement_ids: vec![],
                    detail: Some("explicitly superseded by a later manual revision".to_string()),
                },
            );
        }
    }

    let active_revisions: Vec<(&str, &ManualRevision)> = rev_map
        .iter()
        .filter(|(uid, _)| !decision_outcomes.contains_key(*uid))
        .map(|(uid, (_, rev))| (uid.as_str(), *rev))
        .collect();

    // Evaluate MergeTargets and SplitTargets before clustering.
    let mut candidate_merges: Vec<(String, BTreeSet<String>)> = Vec::new();
    let mut candidate_splits: Vec<(String, Vec<BTreeSet<String>>)> = Vec::new();

    for &(rev_uid, rev) in &active_revisions {
        match &rev.op {
            ManualRevisionOp::MergeTargets { targets, .. } => {
                if targets.len() < 2 {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Rejected,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "MergeTargets requires at least two target anchors".to_string(),
                            ),
                        },
                    );
                    continue;
                }
                let mut missing = false;
                let mut resolved_obs = BTreeSet::new();
                for anchor in targets {
                    let hits = resolve_anchor_to_obs(anchor, &valid_financial);
                    if hits.is_empty() {
                        missing = true;
                        break;
                    }
                    resolved_obs.extend(hits);
                }
                if missing {
                    // Atomic rule: never partially apply a merge when any target anchor is absent.
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Pending,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "one or more target anchors not present; merge held pending atomically"
                                    .to_string(),
                            ),
                        },
                    );
                } else {
                    candidate_merges.push((rev_uid.to_string(), resolved_obs));
                }
            }
            ManualRevisionOp::SplitTargets { targets, .. } => {
                if targets.len() < 2 {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Rejected,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "SplitTargets requires at least two target anchors".to_string(),
                            ),
                        },
                    );
                    continue;
                }
                let mut missing = false;
                let mut groups = Vec::new();
                for anchor in targets {
                    let hits = resolve_anchor_to_obs(anchor, &valid_financial);
                    if hits.is_empty() {
                        missing = true;
                        break;
                    }
                    groups.push(hits);
                }
                if missing {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Pending,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "one or more target anchors not present; split held pending"
                                    .to_string(),
                            ),
                        },
                    );
                } else {
                    candidate_splits.push((rev_uid.to_string(), groups));
                }
            }
            _ => {}
        }
    }

    // Check contradictions between active MergeTargets and SplitTargets.
    let mut conflicting_struct_revs: BTreeSet<String> = BTreeSet::new();
    for (merge_uid, merge_set) in &candidate_merges {
        for (split_uid, split_groups) in &candidate_splits {
            if split_forbids_merge(split_groups, merge_set) {
                conflicting_struct_revs.insert(merge_uid.clone());
                conflicting_struct_revs.insert(split_uid.clone());
            }
        }
    }

    for uid in &conflicting_struct_revs {
        decision_outcomes.insert(
            uid.clone(),
            DecisionOutcome {
                revision_uid: uid.clone(),
                status: DecisionStatus::Conflict,
                resolved_settlement_ids: vec![],
                detail: Some(
                    "contradictory merge and split decisions on overlapping targets".to_string(),
                ),
            },
        );
        issues.push(make_issue(
            IssueKind::ConflictingDecision,
            format!("manual revision '{uid}' conflicts with an opposing merge/split decision"),
            vec![uid.clone()],
            vec![],
            None,
            None,
            None,
        ));
    }

    let mut forced_splits: BTreeSet<(String, String)> = BTreeSet::new();
    let mut applied_split_revs: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (split_uid, groups) in &candidate_splits {
        if conflicting_struct_revs.contains(split_uid) {
            continue;
        }
        let mut touched = BTreeSet::new();
        for i in 0..groups.len() {
            for j in (i + 1)..groups.len() {
                for a in &groups[i] {
                    for b in &groups[j] {
                        if a != b {
                            forced_splits.insert(ordered_pair(a, b));
                            touched.insert(a.clone());
                            touched.insert(b.clone());
                        }
                    }
                }
            }
        }
        applied_split_revs.push((split_uid.clone(), touched));
    }

    let mut applied_merge_revs: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (merge_uid, merge_set) in &candidate_merges {
        if conflicting_struct_revs.contains(merge_uid) {
            continue;
        }
        applied_merge_revs.push((merge_uid.clone(), merge_set.clone()));
    }

    // -------------------------------------------------------------------------
    // Step 4: Deterministic clustering into economic settlement components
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

    let mut owner_split_pairs: BTreeSet<(String, String)> = BTreeSet::new();

    for uids in by_auth_id.values() {
        for i in 0..uids.len() {
            for j in (i + 1)..uids.len() {
                let a = &uids[i];
                let b = &uids[j];
                if forced_splits.contains(&ordered_pair(a, b)) {
                    owner_split_pairs.insert(ordered_pair(a, b));
                    continue;
                }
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

    // Add edges from valid active MergeTargets.
    for (_, merge_set) in &applied_merge_revs {
        let members: Vec<&String> = merge_set.iter().collect();
        for i in 0..members.len() {
            for j in (i + 1)..members.len() {
                let a = members[i];
                let b = members[j];
                if !forced_splits.contains(&ordered_pair(a, b)) {
                    adjacency.entry(a.clone()).or_default().insert(b.clone());
                    adjacency.entry(b.clone()).or_default().insert(a.clone());
                }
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
    // Step 5: Project each cluster into a Settlement with evidence & revisions
    // -------------------------------------------------------------------------
    let mut obs_to_settlement: BTreeMap<String, String> = BTreeMap::new();
    let mut settlements_by_id: BTreeMap<String, Settlement> = BTreeMap::new();

    // First compute stable SettlementIds for every cluster.
    let mut cluster_entries: Vec<(String, Vec<&Observation>)> = Vec::new();
    for comp in &clusters {
        let comp_obs: Vec<&Observation> = comp.iter().map(|u| valid_financial[u]).collect();
        let was_split = comp
            .iter()
            .any(|u| forced_splits.iter().any(|(x, y)| x == u || y == u));
        let settlement_id = compute_settlement_id(&comp_obs, was_split);
        for u in comp {
            obs_to_settlement.insert(u.clone(), settlement_id.clone());
        }
        cluster_entries.push((settlement_id, comp_obs));
    }

    // Record outcomes for applied MergeTargets and SplitTargets now that SettlementIds exist.
    for (merge_uid, merge_set) in &applied_merge_revs {
        let sids: BTreeSet<String> = merge_set
            .iter()
            .filter_map(|u| obs_to_settlement.get(u).cloned())
            .collect();
        decision_outcomes.insert(
            merge_uid.clone(),
            DecisionOutcome {
                revision_uid: merge_uid.clone(),
                status: DecisionStatus::Applied,
                resolved_settlement_ids: sids.into_iter().collect(),
                detail: Some("observations atomically merged into settlement".to_string()),
            },
        );
    }
    for (split_uid, touched) in &applied_split_revs {
        let sids: BTreeSet<String> = touched
            .iter()
            .filter_map(|u| obs_to_settlement.get(u).cloned())
            .collect();
        decision_outcomes.insert(
            split_uid.clone(),
            DecisionOutcome {
                revision_uid: split_uid.clone(),
                status: DecisionStatus::Applied,
                resolved_settlement_ids: sids.into_iter().collect(),
                detail: Some("negative split assertion enforced".to_string()),
            },
        );
    }

    // Collect settlement-targeted revisions: ResolveConflict, ConfirmCandidate, SetCategory.
    let mut resolve_conflict_by_stl: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut confirm_candidate_by_stl: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut set_category_by_stl: BTreeMap<String, Vec<CategoryOverride>> = BTreeMap::new();

    for &(rev_uid, rev) in &active_revisions {
        match &rev.op {
            ManualRevisionOp::ResolveConflict {
                target,
                chosen_observation_uid,
                ..
            } => {
                let sids =
                    resolve_anchor_to_settlements(target, &valid_financial, &obs_to_settlement);
                if sids.is_empty() {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Pending,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "target anchor not found; revision held pending".to_string(),
                            ),
                        },
                    );
                } else if sids.len() > 1 {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Conflict,
                            resolved_settlement_ids: sids.into_iter().collect(),
                            detail: Some(
                                "ResolveConflict target matched multiple settlements".to_string(),
                            ),
                        },
                    );
                } else {
                    let sid = sids.into_iter().next().unwrap();
                    resolve_conflict_by_stl
                        .entry(sid)
                        .or_default()
                        .push((rev_uid.to_string(), chosen_observation_uid.clone()));
                }
            }
            ManualRevisionOp::ConfirmCandidate { target, .. } => {
                let sids =
                    resolve_anchor_to_settlements(target, &valid_financial, &obs_to_settlement);
                if sids.is_empty() {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Pending,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "target anchor not found; confirmation held pending".to_string(),
                            ),
                        },
                    );
                } else if sids.len() > 1 {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Conflict,
                            resolved_settlement_ids: sids.into_iter().collect(),
                            detail: Some(
                                "ConfirmCandidate target matched multiple settlements".to_string(),
                            ),
                        },
                    );
                } else {
                    let sid = sids.into_iter().next().unwrap();
                    confirm_candidate_by_stl
                        .entry(sid)
                        .or_default()
                        .push(rev_uid.to_string());
                }
            }
            ManualRevisionOp::SetCategory {
                target,
                category,
                tags,
            } => {
                let sids =
                    resolve_anchor_to_settlements(target, &valid_financial, &obs_to_settlement);
                if sids.is_empty() {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Pending,
                            resolved_settlement_ids: vec![],
                            detail: Some(
                                "target anchor not found; category revision held pending"
                                    .to_string(),
                            ),
                        },
                    );
                } else if sids.len() > 1 {
                    decision_outcomes.insert(
                        rev_uid.to_string(),
                        DecisionOutcome {
                            revision_uid: rev_uid.to_string(),
                            status: DecisionStatus::Conflict,
                            resolved_settlement_ids: sids.into_iter().collect(),
                            detail: Some(
                                "SetCategory target matched multiple settlements".to_string(),
                            ),
                        },
                    );
                } else {
                    let sid = sids.into_iter().next().unwrap();
                    let mut sorted_tags = tags.clone();
                    sorted_tags.sort();
                    sorted_tags.dedup();
                    set_category_by_stl.entry(sid).or_default().push((
                        rev_uid.to_string(),
                        category.clone(),
                        sorted_tags,
                    ));
                }
            }
            _ => {}
        }
    }

    for (settlement_id, comp_obs) in cluster_entries {
        let mut applied_revision_uids: Vec<String> = Vec::new();
        for (merge_uid, merge_set) in &applied_merge_revs {
            if comp_obs.iter().any(|o| merge_set.contains(&o.uid)) {
                applied_revision_uids.push(merge_uid.clone());
            }
        }

        // Check ResolveConflict overrides on this settlement.
        let mut chosen_override: Option<&Observation> = None;
        if let Some(rc_list) = resolve_conflict_by_stl.get(&settlement_id) {
            let distinct_choices: BTreeSet<&str> =
                rc_list.iter().map(|(_, c)| c.as_str()).collect();
            if distinct_choices.len() > 1 {
                for (rev_uid, _) in rc_list {
                    decision_outcomes.insert(
                        rev_uid.clone(),
                        DecisionOutcome {
                            revision_uid: rev_uid.clone(),
                            status: DecisionStatus::Conflict,
                            resolved_settlement_ids: vec![settlement_id.clone()],
                            detail: Some(
                                "contradictory ResolveConflict decisions choose different observations"
                                    .to_string(),
                            ),
                        },
                    );
                    issues.push(make_issue(
                        IssueKind::ConflictingDecision,
                        format!("contradictory ResolveConflict revision '{rev_uid}' on '{settlement_id}'"),
                        vec![rev_uid.clone()],
                        vec![settlement_id.clone()],
                        None,
                        None,
                        None,
                    ));
                }
            } else {
                let chosen_uid = distinct_choices.into_iter().next().unwrap();
                if let Some(found) = comp_obs.iter().copied().find(|o| o.uid == chosen_uid) {
                    chosen_override = Some(found);
                    for (rev_uid, _) in rc_list {
                        applied_revision_uids.push(rev_uid.clone());
                        decision_outcomes.insert(
                            rev_uid.clone(),
                            DecisionOutcome {
                                revision_uid: rev_uid.clone(),
                                status: DecisionStatus::Applied,
                                resolved_settlement_ids: vec![settlement_id.clone()],
                                detail: Some(format!(
                                    "conflict resolved using observation '{chosen_uid}'"
                                )),
                            },
                        );
                    }
                } else {
                    for (rev_uid, _) in rc_list {
                        decision_outcomes.insert(
                            rev_uid.clone(),
                            DecisionOutcome {
                                revision_uid: rev_uid.clone(),
                                status: DecisionStatus::Rejected,
                                resolved_settlement_ids: vec![settlement_id.clone()],
                                detail: Some(format!(
                                    "chosen_observation_uid '{chosen_uid}' is not a member of settlement '{settlement_id}'"
                                )),
                            },
                        );
                    }
                }
            }
        }

        let confirm_revs = confirm_candidate_by_stl
            .get(&settlement_id)
            .cloned()
            .unwrap_or_default();

        let settlement = build_settlement(
            &settlement_id,
            &comp_obs,
            chosen_override,
            &confirm_revs,
            set_category_by_stl.get(&settlement_id),
            &mut applied_revision_uids,
            &mut decision_outcomes,
            &mut issues,
        );

        settlements_by_id.insert(settlement_id, settlement);
    }

    // -------------------------------------------------------------------------
    // Step 5b: Visible rejected merges & uncertain review candidates
    // -------------------------------------------------------------------------
    let mut rejected_matches: Vec<RejectedMatch> = Vec::new();
    let mut match_candidates: Vec<MatchCandidate> = Vec::new();

    // Record explicit owner splits that actually separated shared authoritative IDs.
    let mut seen_split_stl_pairs: BTreeSet<(String, String)> = BTreeSet::new();
    for (a, b) in &owner_split_pairs {
        if let (Some(sa), Some(sb)) = (obs_to_settlement.get(a), obs_to_settlement.get(b)) {
            if sa != sb {
                let pair = ordered_pair(sa, sb);
                if seen_split_stl_pairs.insert(pair.clone()) {
                    rejected_matches.push(RejectedMatch {
                        left_settlement_id: pair.0,
                        right_settlement_id: pair.1,
                        shared_raw_order_id: None,
                        reason: RejectedMatchReason::ExplicitOwnerSplit,
                        detail: "merge prevented by durable owner SplitTargets assertion"
                            .to_string(),
                    });
                }
            }
        }
    }

    // Detect R15-style negative matches: distinct authoritative payment IDs sharing a raw merchant order value.
    let settlement_ids: Vec<String> = settlements_by_id.keys().cloned().collect();
    for i in 0..settlement_ids.len() {
        for j in (i + 1)..settlement_ids.len() {
            let s1 = &settlements_by_id[&settlement_ids[i]];
            let s2 = &settlements_by_id[&settlement_ids[j]];

            if s1.tx_kind == s2.tx_kind {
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

            // Detect uncertain fuzzy match between an Unconfirmed/Pending candidate (without authoritative ID)
            // and a Confirmed settlement.
            maybe_push_fuzzy_settlement_candidate(s1, s2, &mut match_candidates);
            maybe_push_fuzzy_settlement_candidate(s2, s1, &mut match_candidates);
        }
    }

    // -------------------------------------------------------------------------
    // Step 6: Explicit refund allocations with cumulative limits & no arrival-order bias
    // -------------------------------------------------------------------------
    let mut purchase_allocated: BTreeMap<String, i64> = BTreeMap::new();
    let mut refund_allocated: BTreeMap<String, i64> = BTreeMap::new();
    let mut raw_allocations: Vec<RawAllocation> = Vec::new();
    let mut pending_refund_allocations: Vec<PendingRefundAllocation> = Vec::new();

    for s in settlements_by_id.values() {
        if s.status == SettlementStatus::Confirmed {
            if s.tx_kind == TxKind::Expense {
                purchase_allocated.insert(s.id.clone(), 0);
            } else if s.tx_kind == TxKind::Refund {
                refund_allocated.insert(s.id.clone(), 0);
            }
        }
    }

    // Phase 6a: Explicit owner LinkRefund revisions (sorted deterministically by rev_uid).
    for &(rev_uid, rev) in &active_revisions {
        let ManualRevisionOp::LinkRefund {
            refund_target,
            purchase_target,
            amount_minor,
        } = &rev.op
        else {
            continue;
        };

        let r_sids =
            resolve_anchor_to_settlements(refund_target, &valid_financial, &obs_to_settlement);
        let p_sids =
            resolve_anchor_to_settlements(purchase_target, &valid_financial, &obs_to_settlement);

        if r_sids.is_empty() || p_sids.is_empty() {
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Pending,
                    resolved_settlement_ids: vec![],
                    detail: Some(
                        "refund or purchase target not present; link held pending".to_string(),
                    ),
                },
            );
            continue;
        }
        if r_sids.len() > 1 || p_sids.len() > 1 {
            let mut all_sids: Vec<String> = r_sids.into_iter().chain(p_sids).collect();
            all_sids.sort();
            all_sids.dedup();
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Conflict,
                    resolved_settlement_ids: all_sids,
                    detail: Some("LinkRefund anchor matched multiple settlements".to_string()),
                },
            );
            continue;
        }

        let r_id = r_sids.into_iter().next().unwrap();
        let p_id = p_sids.into_iter().next().unwrap();
        let r_stl = &settlements_by_id[&r_id];
        let p_stl = &settlements_by_id[&p_id];

        if r_stl.status != SettlementStatus::Confirmed
            || p_stl.status != SettlementStatus::Confirmed
            || r_stl.tx_kind != TxKind::Refund
            || p_stl.tx_kind != TxKind::Expense
        {
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![r_id, p_id],
                    detail: Some(
                        "LinkRefund requires a confirmed refund settlement and a confirmed expense settlement"
                            .to_string(),
                    ),
                },
            );
            continue;
        }

        if !r_stl.amount.is_compatible(&p_stl.amount) {
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![r_id.clone(), p_id.clone()],
                    detail: Some(format!(
                        "incompatible currencies: refund {} vs purchase {}",
                        r_stl.amount.currency, p_stl.amount.currency
                    )),
                },
            );
            issues.push(make_issue(
                IssueKind::CurrencyMismatchRefund,
                format!(
                    "manual refund link '{rev_uid}' rejected: refund currency {} != purchase currency {}",
                    r_stl.amount.currency, p_stl.amount.currency
                ),
                vec![rev_uid.to_string()],
                vec![r_id, p_id],
                Some(r_stl.amount.currency.clone()),
                None,
                None,
            ));
            continue;
        }

        let alloc_minor = amount_minor.unwrap_or(r_stl.amount.minor);
        if alloc_minor <= 0 {
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![r_id.clone(), p_id.clone()],
                    detail: Some(
                        "refund allocation magnitude must be strictly positive".to_string(),
                    ),
                },
            );
            issues.push(make_issue(
                IssueKind::InvalidAmount,
                format!(
                    "manual refund link '{rev_uid}' rejected: non-positive amount {alloc_minor}"
                ),
                vec![rev_uid.to_string()],
                vec![r_id, p_id],
                Some(r_stl.amount.currency.clone()),
                None,
                Some(alloc_minor),
            ));
            continue;
        }

        let cur_p = purchase_allocated[&p_id];
        let cur_r = refund_allocated[&r_id];
        let new_p = checked_add_i64(cur_p, alloc_minor, "manual refund purchase limit")?;
        let new_r = checked_add_i64(cur_r, alloc_minor, "manual refund source limit")?;

        if new_p > p_stl.amount.minor {
            let excess = checked_sub_i64(new_p, p_stl.amount.minor, "manual refund excess")?;
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![r_id.clone(), p_id.clone()],
                    detail: Some(format!(
                        "allocation of {alloc_minor} exceeds purchase limit {} (already allocated {}, excess {excess})",
                        p_stl.amount.minor, cur_p
                    )),
                },
            );
            issues.push(make_issue(
                IssueKind::ExcessRefundAllocation,
                format!(
                    "manual refund link '{rev_uid}' rejected: cumulative allocation {new_p} exceeds purchase limit {} {}",
                    p_stl.amount.minor, p_stl.amount.currency
                ),
                vec![rev_uid.to_string()],
                vec![r_id, p_id],
                Some(p_stl.amount.currency.clone()),
                Some(p_stl.amount.minor),
                Some(new_p),
            ));
            continue;
        }
        if new_r > r_stl.amount.minor {
            let excess = checked_sub_i64(new_r, r_stl.amount.minor, "manual refund own excess")?;
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![r_id.clone(), p_id.clone()],
                    detail: Some(format!(
                        "allocation of {alloc_minor} exceeds refund amount {} (already allocated {}, excess {excess})",
                        r_stl.amount.minor, cur_r
                    )),
                },
            );
            issues.push(make_issue(
                IssueKind::ExcessRefundAllocation,
                format!(
                    "manual refund link '{rev_uid}' rejected: cumulative allocation {new_r} exceeds refund amount {} {}",
                    r_stl.amount.minor, r_stl.amount.currency
                ),
                vec![rev_uid.to_string()],
                vec![r_id, p_id],
                Some(r_stl.amount.currency.clone()),
                Some(r_stl.amount.minor),
                Some(new_r),
            ));
            continue;
        }

        purchase_allocated.insert(p_id.clone(), new_p);
        refund_allocated.insert(r_id.clone(), new_r);

        let alloc_id = deterministic_id(
            "alloc",
            "wx-db:ledger:v2:allocation:manual",
            &[rev_uid, &r_id, &p_id, &alloc_minor.to_string()],
        );
        raw_allocations.push(RawAllocation {
            id: alloc_id,
            refund_settlement_id: r_id.clone(),
            purchase_settlement_id: p_id.clone(),
            allocated: Money {
                currency: r_stl.amount.currency.clone(),
                scale: r_stl.amount.scale,
                minor: alloc_minor,
            },
            source: AllocationSource::ManualRevision {
                revision_uid: rev_uid.to_string(),
            },
        });

        decision_outcomes.insert(
            rev_uid.to_string(),
            DecisionOutcome {
                revision_uid: rev_uid.to_string(),
                status: DecisionStatus::Applied,
                resolved_settlement_ids: vec![r_id, p_id],
                detail: Some(format!("allocated {alloc_minor} minor units")),
            },
        );
    }

    // Phase 6b: Automatic deterministic matching for confirmed refunds without manual allocation.
    let confirmed_purchases: Vec<&Settlement> = settlements_by_id
        .values()
        .filter(|s| s.status == SettlementStatus::Confirmed && s.tx_kind == TxKind::Expense)
        .collect();
    let confirmed_refunds: Vec<&Settlement> = settlements_by_id
        .values()
        .filter(|s| s.status == SettlementStatus::Confirmed && s.tx_kind == TxKind::Refund)
        .collect();

    // Group single-candidate automatic requests by purchase_id to enforce cumulative limits
    // without arrival-order bias.
    let mut auto_requests_by_purchase: BTreeMap<String, Vec<(&Settlement, ScopedId)>> =
        BTreeMap::new();

    for refund in &confirmed_refunds {
        let already = refund_allocated[&refund.id];
        if already >= refund.amount.minor {
            continue;
        }
        // If partially allocated by manual revision, leave remaining unallocated explicitly pending.
        if already > 0 {
            let unallocated = checked_sub_i64(refund.amount.minor, already, "refund remaining")?;
            pending_refund_allocations.push(PendingRefundAllocation {
                refund_settlement_id: refund.id.clone(),
                refund_amount: refund.amount.clone(),
                unallocated_minor: unallocated,
                status: PendingRefundStatus::PendingPurchase,
                candidate_purchase_ids: vec![],
                reason:
                    "refund partially allocated via manual revision; remainder awaits allocation"
                        .to_string(),
            });
            continue;
        }

        let hard_matches = find_hard_purchase_candidates(refund, &confirmed_purchases);

        match hard_matches.len() {
            0 => {
                // Refund is confirmed even while its purchase allocation is pending.
                let fuzzy_ids = emit_fuzzy_refund_candidates(
                    refund,
                    &confirmed_purchases,
                    &mut match_candidates,
                );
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
                // Ambiguous: multiple confirmed purchases matched! Never pick by arrival order.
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
                        "confirmed refund '{}' ({}) matched multiple purchases; requires explicit manual LinkRefund",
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

    // Resolve each purchase's automatic refund group atomically to avoid arrival-order bias.
    for (p_id, mut group) in auto_requests_by_purchase {
        group.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
        let p_stl = &settlements_by_id[&p_id];
        let already = purchase_allocated[&p_id];
        let remaining_limit =
            checked_sub_i64(p_stl.amount.minor, already, "purchase remaining limit")?;

        let mut requested_total = 0_i64;
        for (r_stl, _) in &group {
            requested_total = checked_add_i64(
                requested_total,
                r_stl.amount.minor,
                "sum automatic refund requests",
            )?;
        }

        if requested_total <= remaining_limit {
            let mut running = already;
            for (r_stl, via) in group {
                running = checked_add_i64(running, r_stl.amount.minor, "apply automatic refund")?;
                refund_allocated.insert(r_stl.id.clone(), r_stl.amount.minor);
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
            // Reject over-limit automatic batch deterministically with zero arrival-order bias!
            let excess = checked_sub_i64(requested_total, remaining_limit, "excess refund")?;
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
                        "cumulative requested refunds ({requested_total}) exceed remaining purchase limit ({remaining_limit}) by {excess} minor units"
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
                    remaining_limit,
                    p_stl.amount.currency,
                    excess
                ),
                involved_obs.into_iter().collect(),
                involved_stls,
                Some(p_stl.amount.currency.clone()),
                Some(remaining_limit),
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
    // Step 7: Generate balanced double-entry journal entries & per-currency totals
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

    // Process active ManualRevision::PostAdjustment commands.
    for &(rev_uid, rev) in &active_revisions {
        let ManualRevisionOp::PostAdjustment {
            description,
            occurred_at,
            source_tz_offset,
            postings,
        } = &rev.op
        else {
            continue;
        };

        if postings.is_empty() {
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![],
                    detail: Some(
                        "manual adjustment must contain at least two postings".to_string(),
                    ),
                },
            );
            issues.push(make_issue(
                IssueKind::UnbalancedManualEntry,
                format!("manual adjustment '{rev_uid}' rejected: empty postings"),
                vec![rev_uid.to_string()],
                vec![],
                None,
                None,
                None,
            ));
            continue;
        }

        let mut valid_money = true;
        for p in postings {
            if let Err(err) = p.amount.validate() {
                valid_money = false;
                decision_outcomes.insert(
                    rev_uid.to_string(),
                    DecisionOutcome {
                        revision_uid: rev_uid.to_string(),
                        status: DecisionStatus::Rejected,
                        resolved_settlement_ids: vec![],
                        detail: Some(format!("invalid money in manual posting: {err}")),
                    },
                );
                issues.push(make_issue(
                    IssueKind::InvalidAmount,
                    format!("manual adjustment '{rev_uid}' rejected: {err}"),
                    vec![rev_uid.to_string()],
                    vec![],
                    Some(p.amount.currency.clone()),
                    None,
                    Some(p.amount.minor),
                ));
                break;
            }
        }
        if !valid_money {
            continue;
        }

        let balance_by_currency = compute_posting_balance(postings)?;
        let unbalanced: Vec<(&String, &i64)> = balance_by_currency
            .iter()
            .filter(|(_, &sum)| sum != 0)
            .collect();

        if !unbalanced.is_empty() {
            let summary_str: Vec<String> = unbalanced
                .iter()
                .map(|(cur, sum)| format!("{cur}={sum}"))
                .collect();
            decision_outcomes.insert(
                rev_uid.to_string(),
                DecisionOutcome {
                    revision_uid: rev_uid.to_string(),
                    status: DecisionStatus::Rejected,
                    resolved_settlement_ids: vec![],
                    detail: Some(format!(
                        "unbalanced manual adjustment rejected (never auto-balanced): {}",
                        summary_str.join(", ")
                    )),
                },
            );
            issues.push(make_issue(
                IssueKind::UnbalancedManualEntry,
                format!(
                    "manual adjustment '{rev_uid}' rejected: postings do not balance to zero ({})",
                    summary_str.join(", ")
                ),
                vec![rev_uid.to_string()],
                vec![],
                unbalanced.first().map(|(c, _)| (*c).clone()),
                Some(0),
                unbalanced.first().map(|(_, s)| **s),
            ));
            continue;
        }

        let je_id = deterministic_id("je", "wx-db:ledger:v2:journal:adjustment", &[rev_uid]);
        journal_entries.push(JournalEntry {
            id: je_id,
            settlement_id: None,
            occurred_at: Some(*occurred_at),
            source_tz_offset: *source_tz_offset,
            description: description.clone(),
            supporting_observation_uids: vec![rev_uid.to_string()],
            applied_revision_uids: vec![rev_uid.to_string()],
            postings: postings.clone(),
            balance_by_currency,
        });

        decision_outcomes.insert(
            rev_uid.to_string(),
            DecisionOutcome {
                revision_uid: rev_uid.to_string(),
                status: DecisionStatus::Applied,
                resolved_settlement_ids: vec![],
                detail: Some("balanced manual adjustment posted".to_string()),
            },
        );
    }

    journal_entries.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));

    // Compute per-currency totals and journal balance checks (strictly separated by currency!).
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
        if let Some(ref fx) = s.fx_leg {
            ensure_currency_summary(
                &mut totals_by_currency,
                &fx.target_amount.currency,
                fx.target_amount.scale,
            );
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
    // Step 8: Statement control total verification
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

    let decisions: Vec<DecisionOutcome> = decision_outcomes.into_values().collect();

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
        decisions,
        parse_issues,
        statement_controls,
        issues,
        stats,
    })
}

type CategoryOverride = (String, Option<String>, Vec<String>);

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
    if let Some(ref fx) = obs.fx_leg {
        fx.target_amount
            .validate()
            .map_err(|e| format!("observation '{}' invalid fx target amount: {e}", obs.uid))?;
        if fx.target_amount.minor <= 0 {
            return Err(format!(
                "observation '{}' fx target amount must be positive",
                obs.uid
            ));
        }
    }
    Ok(())
}

fn resolve_anchor_to_obs(
    anchor: &AnchorRef,
    valid_financial: &BTreeMap<String, &Observation>,
) -> BTreeSet<String> {
    let mut hits = BTreeSet::new();
    match anchor {
        AnchorRef::ObservationUid(uid) => {
            if valid_financial.contains_key(uid) {
                hits.insert(uid.clone());
            }
        }
        AnchorRef::ScopedId(target_sid) => {
            for (uid, obs) in valid_financial {
                if obs.identifiers.iter().any(|sid| sid == target_sid) {
                    hits.insert(uid.clone());
                }
            }
        }
        AnchorRef::SourceLocator(target_loc) => {
            for (uid, obs) in valid_financial {
                if obs.locator.as_ref() == Some(target_loc) {
                    hits.insert(uid.clone());
                }
            }
        }
    }
    hits
}

fn resolve_anchor_to_settlements(
    anchor: &AnchorRef,
    valid_financial: &BTreeMap<String, &Observation>,
    obs_to_settlement: &BTreeMap<String, String>,
) -> BTreeSet<String> {
    resolve_anchor_to_obs(anchor, valid_financial)
        .into_iter()
        .filter_map(|uid| obs_to_settlement.get(&uid).cloned())
        .collect()
}

fn split_forbids_merge(split_groups: &[BTreeSet<String>], merge_set: &BTreeSet<String>) -> bool {
    let mut matched_groups = 0usize;
    for group in split_groups {
        if group.iter().any(|u| merge_set.contains(u)) {
            matched_groups += 1;
            if matched_groups >= 2 {
                return true;
            }
        }
    }
    false
}

fn ordered_pair(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

fn has_conflicting_authoritative_ids(a: &Observation, b: &Observation) -> bool {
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

fn compute_settlement_id(comp_obs: &[&Observation], was_split: bool) -> String {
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
fn build_settlement(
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

fn evaluate_cluster_evidence<'a>(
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

fn shared_raw_merchant_order(a: &Settlement, b: &Settlement) -> Option<String> {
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

fn settlements_have_distinct_payment_ids(a: &Settlement, b: &Settlement) -> bool {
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

fn maybe_push_fuzzy_settlement_candidate(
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

fn find_hard_purchase_candidates<'a>(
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

fn emit_fuzzy_refund_candidates(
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

fn build_journal_entry_for_settlement(
    s: &Settlement,
    inherited_category: Option<&str>,
) -> Result<JournalEntry> {
    let asset = default_asset_account(s.pay_method.as_deref());
    let category_seg = s
        .category
        .as_deref()
        .or(inherited_category)
        .map(to_account_segment)
        .filter(|seg| !seg.is_empty())
        .unwrap_or_else(|| "Uncategorized".to_string());

    let currency = &s.amount.currency;
    let scale = s.amount.scale;
    let net = s.amount.minor;
    let discount = s.discount.as_ref().map(|d| d.minor).unwrap_or(0);
    let fee = s.fee.as_ref().map(|f| f.minor).unwrap_or(0);

    let mut postings: Vec<Posting> = Vec::new();

    if let Some(ref fx) = s.fx_leg {
        // Explicit multi-currency exchange balanced independently per currency via Equity:CurrencyConversion.
        let total_out = checked_add_i64(net, fee, "fx total outflow")?;
        let neg_out = total_out
            .checked_neg()
            .ok_or_else(|| anyhow!("overflow negating fx outflow"))?;
        let neg_target = fx
            .target_amount
            .minor
            .checked_neg()
            .ok_or_else(|| anyhow!("overflow negating fx target"))?;

        postings.push(Posting {
            account: "Equity:CurrencyConversion".to_string(),
            amount: Money {
                currency: currency.clone(),
                scale,
                minor: net,
            },
        });
        if fee > 0 {
            postings.push(Posting {
                account: "Expenses:Fees".to_string(),
                amount: Money {
                    currency: currency.clone(),
                    scale,
                    minor: fee,
                },
            });
        }
        postings.push(Posting {
            account: asset,
            amount: Money {
                currency: currency.clone(),
                scale,
                minor: neg_out,
            },
        });
        postings.push(Posting {
            account: fx
                .target_account
                .clone()
                .unwrap_or_else(|| format!("Assets:Fx:{}", fx.target_amount.currency)),
            amount: fx.target_amount.clone(),
        });
        postings.push(Posting {
            account: "Equity:CurrencyConversion".to_string(),
            amount: Money {
                currency: fx.target_amount.currency.clone(),
                scale: fx.target_amount.scale,
                minor: neg_target,
            },
        });
    } else {
        match s.tx_kind {
            TxKind::Expense => {
                let gross = checked_add_i64(net, discount, "expense gross")?;
                let total_out = checked_add_i64(net, fee, "expense asset outflow")?;
                let neg_out = total_out
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating expense outflow"))?;

                postings.push(Posting {
                    account: format!("Expenses:{category_seg}"),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: gross,
                    },
                });
                if discount > 0 {
                    let neg_disc = discount
                        .checked_neg()
                        .ok_or_else(|| anyhow!("overflow negating discount"))?;
                    postings.push(Posting {
                        account: "Income:Coupons:InstantDiscount".to_string(),
                        amount: Money {
                            currency: currency.clone(),
                            scale,
                            minor: neg_disc,
                        },
                    });
                }
                if fee > 0 {
                    postings.push(Posting {
                        account: "Expenses:Fees".to_string(),
                        amount: Money {
                            currency: currency.clone(),
                            scale,
                            minor: fee,
                        },
                    });
                }
                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_out,
                    },
                });
            }
            TxKind::Income => {
                let gross_income = checked_add_i64(net, fee, "income gross")?;
                let neg_income = gross_income
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating income"))?;

                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: net,
                    },
                });
                if fee > 0 {
                    postings.push(Posting {
                        account: "Expenses:Fees".to_string(),
                        amount: Money {
                            currency: currency.clone(),
                            scale,
                            minor: fee,
                        },
                    });
                }
                postings.push(Posting {
                    account: format!("Income:{category_seg}"),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_income,
                    },
                });
            }
            TxKind::Refund => {
                let neg_net = net
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating refund"))?;
                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: net,
                    },
                });
                postings.push(Posting {
                    account: format!("Expenses:{category_seg}"),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_net,
                    },
                });
            }
            TxKind::InternalTransfer => {
                let total_out = checked_add_i64(net, fee, "transfer outflow")?;
                let neg_out = total_out
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating transfer"))?;
                postings.push(Posting {
                    account: "Assets:InternalTransfer".to_string(),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: net,
                    },
                });
                if fee > 0 {
                    postings.push(Posting {
                        account: "Expenses:Fees".to_string(),
                        amount: Money {
                            currency: currency.clone(),
                            scale,
                            minor: fee,
                        },
                    });
                }
                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_out,
                    },
                });
            }
            TxKind::Investment => {
                let total_out = checked_add_i64(net, fee, "investment outflow")?;
                let neg_out = total_out
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating investment"))?;
                postings.push(Posting {
                    account: "Assets:Investments".to_string(),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: net,
                    },
                });
                if fee > 0 {
                    postings.push(Posting {
                        account: "Expenses:Fees".to_string(),
                        amount: Money {
                            currency: currency.clone(),
                            scale,
                            minor: fee,
                        },
                    });
                }
                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_out,
                    },
                });
            }
            TxKind::Reversal => {
                let neg_net = net
                    .checked_neg()
                    .ok_or_else(|| anyhow!("overflow negating reversal"))?;
                postings.push(Posting {
                    account: asset,
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: net,
                    },
                });
                postings.push(Posting {
                    account: "Expenses:Reversals".to_string(),
                    amount: Money {
                        currency: currency.clone(),
                        scale,
                        minor: neg_net,
                    },
                });
            }
        }
    }

    let balance_by_currency = compute_posting_balance(&postings)?;
    let je_id = deterministic_id("je", "wx-db:ledger:v2:journal:settlement", &[&s.id]);
    let description = s
        .description
        .clone()
        .or_else(|| s.counterparty.clone())
        .unwrap_or_else(|| s.tx_kind.as_str().to_string());

    Ok(JournalEntry {
        id: je_id,
        settlement_id: Some(s.id.clone()),
        occurred_at: s.occurred_at,
        source_tz_offset: s.source_tz_offset,
        description,
        supporting_observation_uids: s.supporting_observation_uids.clone(),
        applied_revision_uids: s.applied_revision_uids.clone(),
        postings,
        balance_by_currency,
    })
}

fn compute_posting_balance(postings: &[Posting]) -> Result<BTreeMap<String, i64>> {
    let mut sums: BTreeMap<String, i64> = BTreeMap::new();
    for p in postings {
        let entry = sums.entry(p.amount.currency.clone()).or_insert(0);
        *entry = checked_add_i64(*entry, p.amount.minor, "posting currency balance")?;
    }
    Ok(sums)
}

fn ensure_currency_summary<'a>(
    map: &'a mut BTreeMap<String, CurrencySummary>,
    currency: &str,
    scale: u8,
) -> &'a mut CurrencySummary {
    map.entry(currency.to_string())
        .or_insert_with(|| CurrencySummary {
            currency: currency.to_string(),
            scale: currency_scale(currency).unwrap_or(scale),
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
                scale: currency_scale(currency).unwrap_or(scale),
                posting_count: 0,
                net_posting_sum_minor: 0,
                balanced: true,
            },
        })
}

fn verify_statement_control(
    ctrl: &StatementControl,
    rows: &[&Observation],
    had_control_conflict: bool,
    issues: &mut Vec<Issue>,
) -> Result<StatementControlReport> {
    let observed_total_rows = rows.len();
    let unparseable_rows = rows
        .iter()
        .filter(|o| o.status == ObservationStatus::Unparseable || o.parse_issue.is_some())
        .count();

    let mut discrepancies: Vec<String> = Vec::new();

    if had_control_conflict {
        discrepancies.push(
            "conflicting StatementControl metadata attached to rows of the same file_id"
                .to_string(),
        );
    }

    if let Some(declared_total) = ctrl.declared_total_rows {
        if declared_total != observed_total_rows {
            discrepancies.push(format!(
                "total row count mismatch: declared {declared_total}, observed {observed_total_rows}"
            ));
        }
    }

    check_control_bucket(
        "income",
        ctrl.declared_income.as_ref(),
        rows,
        Direction::Inflow,
        &mut discrepancies,
    )?;
    check_control_bucket(
        "expense",
        ctrl.declared_expense.as_ref(),
        rows,
        Direction::Outflow,
        &mut discrepancies,
    )?;
    check_control_bucket(
        "neutral",
        ctrl.declared_neutral.as_ref(),
        rows,
        Direction::Neutral,
        &mut discrepancies,
    )?;

    if unparseable_rows > 0 {
        discrepancies.push(format!(
            "{unparseable_rows} row(s) could not be parsed validly"
        ));
    }

    let matches_control_totals = discrepancies.is_empty();
    if !matches_control_totals {
        let obs_uids: Vec<String> = rows.iter().map(|o| o.uid.clone()).collect();
        issues.push(make_issue(
            IssueKind::StatementControlMismatch,
            format!(
                "statement '{}' control total mismatch: {}",
                ctrl.file_id,
                discrepancies.join("; ")
            ),
            obs_uids,
            vec![],
            None,
            ctrl.declared_total_rows.map(|v| v as i64),
            Some(observed_total_rows as i64),
        ));
    }

    Ok(StatementControlReport {
        file_id: ctrl.file_id.clone(),
        declared_total_rows: ctrl.declared_total_rows,
        observed_total_rows,
        unparseable_rows,
        matches_control_totals,
        discrepancies,
    })
}

fn check_control_bucket(
    label: &str,
    declared: Option<&StatementControlBucket>,
    rows: &[&Observation],
    dir: Direction,
    discrepancies: &mut Vec<String>,
) -> Result<()> {
    let Some(bucket) = declared else {
        return Ok(());
    };
    let mut count = 0usize;
    let mut sum_minor = 0_i64;
    for obs in rows {
        if obs.direction != dir {
            continue;
        }
        if let Some(ref amt) = obs.amount {
            if amt.is_compatible(&bucket.total) {
                count += 1;
                sum_minor = checked_add_i64(sum_minor, amt.minor, "statement control bucket sum")?;
            }
        }
    }
    if count != bucket.count || sum_minor != bucket.total.minor {
        discrepancies.push(format!(
            "{label} mismatch: declared {} rows / {} {}, observed {} rows / {} {}",
            bucket.count,
            bucket.total.minor,
            bucket.total.currency,
            count,
            sum_minor,
            bucket.total.currency
        ));
    }
    Ok(())
}

fn default_asset_account(pay_method: Option<&str>) -> String {
    let Some(pm) = pay_method else {
        return "Assets:WeChat:Wallet".to_string();
    };
    if pm.contains("零钱通") {
        "Assets:WeChat:LingQianTong".to_string()
    } else if pm.contains("零钱") {
        "Assets:WeChat:Wallet".to_string()
    } else if pm.contains("信用卡") {
        "Liabilities:CreditCard".to_string()
    } else if pm.contains("招商") {
        "Assets:Bank:CMB".to_string()
    } else if pm.contains("工商") {
        "Assets:Bank:ICBC".to_string()
    } else if pm.contains("建设") {
        "Assets:Bank:CCB".to_string()
    } else if pm.contains("农业") {
        "Assets:Bank:ABC".to_string()
    } else if pm.contains("中国银行") {
        "Assets:Bank:BOC".to_string()
    } else if pm.contains("银行") || pm.contains("储蓄卡") {
        "Assets:Bank:Card".to_string()
    } else {
        "Assets:WeChat:Wallet".to_string()
    }
}

fn to_account_segment(raw: &str) -> String {
    let mut segments = Vec::new();
    for part in raw.split(':') {
        let mut out = String::new();
        let mut capitalize_next = true;
        for ch in part.chars() {
            if ch.is_ascii_alphanumeric() {
                if capitalize_next {
                    out.push(ch.to_ascii_uppercase());
                    capitalize_next = false;
                } else {
                    out.push(ch);
                }
            } else {
                capitalize_next = true;
            }
        }
        if !out.is_empty() && out.chars().next().unwrap().is_ascii_uppercase() {
            segments.push(out);
        }
    }
    if segments.is_empty() {
        "Uncategorized".to_string()
    } else {
        segments.join(":")
    }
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
