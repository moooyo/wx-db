use std::collections::{BTreeMap, HashMap};

use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wx_core::{
    parse_transfer_xml, parse_wechat_billing_csv, parse_wxpay_notification_xml,
    strip_group_sender_prefix, CsvRowEnvelope, EvidenceEventKind, ExportPosting, LedgerExportRow,
    MessageDirection, ParsedPaymentOutcome, PaymentObservationDraft, RawMessageEnvelope, TxKind,
    UnparsedPaymentDetail, UserOverrideEnvelope, CSV_PARSER_VERSION,
};

use crate::core_db::{append_change, CoreStore, ProjectionSummary};
use crate::error::StoreError;
use crate::evidence::{now_unix, EvidenceStore, NewEvidenceEvent};

/// Filter criteria for querying canonical ledger transactions.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct LedgerFilter {
    pub start_ts: Option<i64>,
    pub end_ts: Option<i64>,
    pub tx_kind: Option<TxKind>,
    pub category_id: Option<String>,
    pub reconciliation_status: Option<String>,
    pub merchant_query: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

/// Net-spend summary over matched transactions, strictly isolating
/// `internal_transfer` and `investment` from consumption totals.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerSummary {
    pub transaction_count: usize,
    pub total_expense_minor: i64,
    pub total_income_minor: i64,
    pub total_refund_minor: i64,
    /// True net spend (`total_expense_minor - total_refund_minor`), excluding
    /// `internal_transfer` and `investment`.
    pub net_spend_minor: i64,
    pub total_discount_minor: i64,
    pub internal_transfer_minor: i64,
    pub investment_minor: i64,
}

/// Canonical transaction row returned by `CoreStore::query_transactions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerTransactionRow {
    pub tx_id: i64,
    pub occurred_at: i64,
    pub source_tz_offset: i32,
    pub tx_kind: TxKind,
    pub currency: String,
    pub gross_amount_minor: i64,
    pub net_amount_minor: i64,
    pub discount_minor: i64,
    pub base_cny_minor: Option<i64>,
    pub merchant_normalized: Option<String>,
    pub counterparty_wxid: Option<String>,
    pub pay_method: Option<String>,
    pub title: Option<String>,
    pub item_desc: Option<String>,
    pub primary_message_id: Option<i64>,
    pub linked_original_tx_id: Option<i64>,
    pub category_id: Option<String>,
    pub tags: Vec<String>,
    pub reconciliation_status: String,
    pub obs_keys: Vec<String>,
    pub postings: Vec<ExportPosting>,
}

/// Combined query result returning paginated rows plus full-window summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LedgerQueryResult {
    pub summary: LedgerSummary,
    pub rows: Vec<LedgerTransactionRow>,
}

/// Row from `unparsed_notifications` (dead-letter queue).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DlqItem {
    pub dlq_id: i64,
    pub message_id: i64,
    pub evidence_seq: i64,
    pub parser_version: String,
    pub failure_reason: String,
    pub unknown_keys: Vec<String>,
    pub status: String,
}

/// Row from `coupon_events`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouponEventRow {
    pub coupon_event_id: i64,
    pub event_kind: String,
    pub coupon_name: Option<String>,
    pub issuer: Option<String>,
    pub discount_minor: Option<i64>,
    pub min_spend_minor: Option<i64>,
    pub expires_at: Option<i64>,
    pub tx_id: Option<i64>,
    pub message_id: Option<i64>,
    pub inference_confidence: f64,
}

/// Summary report returned after importing an official WeChat billing CSV.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CsvImportReport {
    pub file_sha256: String,
    pub filename: String,
    pub rows_parsed: usize,
    pub events_appended: usize,
    pub events_projected: usize,
}

/// Internal representation of a row from `financial_observations`.
#[derive(Debug, Clone)]
struct ObservationRecord {
    obs_id: i64,
    source_type: String,
    message_id: Option<i64>,
    external_tx_id: Option<String>,
    occurred_at: i64,
    source_tz_offset: i32,
    tx_kind: TxKind,
    currency: String,
    gross_amount_minor: i64,
    net_amount_minor: i64,
    discount_minor: i64,
    counterparty: Option<String>,
    counterparty_wxid: Option<String>,
    pay_method: Option<String>,
    title: Option<String>,
    item_desc: Option<String>,
    summary_fields: String,
}

/// Extract payment observations (or DLQ entries) from a projected `wx_msg`.
pub(crate) fn extract_observation_from_message(
    tx: &Transaction<'_>,
    message_id: i64,
    evidence_seq: i64,
    observed_at: i64,
    env: &RawMessageEnvelope,
) -> Result<(), StoreError> {
    let (msg_type, sub_type) = env.split_type();

    // 1. WeChat Pay official notification messages (`gh_3dfda90e39d6` or `notifymessage`).
    if (env.talker == "gh_3dfda90e39d6" || env.talker == "notifymessage") && msg_type == 49 {
        let (_, xml_body) = strip_group_sender_prefix(&env.talker, &env.raw_content);
        match parse_wxpay_notification_xml(xml_body) {
            ParsedPaymentOutcome::Parsed(draft) => {
                let obs_key = message_obs_key(&env.talker, env.server_id, message_id);
                let obs_id = upsert_observation_from_draft(
                    tx,
                    &obs_key,
                    "wxpay_msg",
                    evidence_seq,
                    Some(message_id),
                    env.create_time,
                    None,
                    &draft,
                )?;
                let tx_id = reconcile_observation(tx, obs_id, observed_at)?;
                if draft.discount_minor > 0 {
                    upsert_coupon_event_for_message(
                        tx,
                        message_id,
                        tx_id,
                        &draft,
                        observed_at,
                    )?;
                }
            }
            ParsedPaymentOutcome::Unparsed(detail) => {
                insert_dlq_if_absent(tx, message_id, evidence_seq, &detail)?;
            }
        }
        return Ok(());
    }

    // 2. P2P transfer messages (`msg_type == 49 && sub_type == 2000`).
    if msg_type == 49 && sub_type == 2000 {
        let (prefix_sender, xml_body) = strip_group_sender_prefix(&env.talker, &env.raw_content);
        let is_outgoing = env.direction == MessageDirection::Out;
        match parse_transfer_xml(xml_body, is_outgoing) {
            ParsedPaymentOutcome::Parsed(draft) => {
                let obs_key = message_obs_key(&env.talker, env.server_id, message_id);
                let counterparty_wxid = if env.talker.ends_with("@chatroom") {
                    prefix_sender
                        .map(str::to_string)
                        .or_else(|| Some(env.sender.clone()))
                } else {
                    Some(env.talker.clone())
                };
                let obs_id = upsert_observation_from_draft(
                    tx,
                    &obs_key,
                    "transfer_msg",
                    evidence_seq,
                    Some(message_id),
                    env.create_time,
                    counterparty_wxid.as_deref(),
                    &draft,
                )?;
                reconcile_observation(tx, obs_id, observed_at)?;
            }
            ParsedPaymentOutcome::Unparsed(detail) => {
                insert_dlq_if_absent(tx, message_id, evidence_seq, &detail)?;
            }
        }
        return Ok(());
    }

    // 3. Red-envelope chat messages (`msg_type == 49 && sub_type IN (2001, 2003)`):
    // back-link any already-imported red-envelope CSV transaction within ±300s.
    if msg_type == 49 && (sub_type == 2001 || sub_type == 2003) {
        backlink_red_envelope_for_message(tx, message_id, env.create_time, observed_at)?;
    }

    Ok(())
}

/// Project a `CsvRowEnvelope` from `evidence.db` into `financial_observations` and reconcile it.
pub(crate) fn project_csv_row(
    tx: &Transaction<'_>,
    evidence_seq: i64,
    observed_at: i64,
    row: &CsvRowEnvelope,
) -> Result<i64, StoreError> {
    let obs_key = row.obs_key();

    let mut summary = BTreeMap::<String, String>::new();
    summary.insert("filename".to_string(), row.filename.clone());
    summary.insert("raw_time".to_string(), row.raw_time.clone());
    summary.insert("income_expense".to_string(), row.income_expense.clone());
    summary.insert("status".to_string(), row.status.clone());
    if let Some(ref mch) = row.merchant_order_id {
        summary.insert("merchant_order_id".to_string(), mch.clone());
    }
    if let Some(ref rem) = row.remark {
        summary.insert("remark".to_string(), rem.clone());
    }
    let summary_json = serde_json::to_string(&summary)?;

    let counterparty = (!row.counterparty.trim().is_empty()).then(|| row.counterparty.clone());

    tx.execute(
        "INSERT INTO financial_observations (
            obs_key, source_type, evidence_seq, message_id, parser_version,
            external_tx_id, occurred_at, source_tz_offset, tx_kind, currency,
            gross_amount_minor, net_amount_minor, discount_minor,
            counterparty, counterparty_wxid, pay_method, title, item_desc, summary_fields
         ) VALUES (?1, 'official_csv', ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, ?11, NULL, ?12, ?13, ?14, ?15)
         ON CONFLICT (obs_key) DO UPDATE SET
            evidence_seq = excluded.evidence_seq,
            external_tx_id = excluded.external_tx_id,
            occurred_at = excluded.occurred_at,
            source_tz_offset = excluded.source_tz_offset,
            tx_kind = excluded.tx_kind,
            currency = excluded.currency,
            gross_amount_minor = excluded.gross_amount_minor,
            net_amount_minor = excluded.net_amount_minor,
            counterparty = excluded.counterparty,
            pay_method = excluded.pay_method,
            title = excluded.title,
            item_desc = excluded.item_desc,
            summary_fields = excluded.summary_fields",
        params![
            obs_key,
            evidence_seq,
            CSV_PARSER_VERSION,
            row.external_tx_id,
            row.occurred_at,
            row.source_tz_offset,
            row.tx_kind.as_str(),
            row.currency,
            row.amount_minor,
            row.amount_minor,
            counterparty,
            row.pay_method,
            row.tx_type,
            row.item_desc,
            summary_json,
        ],
    )?;

    let obs_id: i64 = tx.query_row(
        "SELECT obs_id FROM financial_observations WHERE obs_key = ?1",
        params![obs_key],
        |r| r.get(0),
    )?;

    reconcile_observation(tx, obs_id, observed_at)
}

/// Apply a `UserOverrideEnvelope` event from `evidence.db` deterministically using natural keys.
pub(crate) fn project_user_override(
    tx: &Transaction<'_>,
    _evidence_seq: i64,
    observed_at: i64,
    ovr: &UserOverrideEnvelope,
) -> Result<(), StoreError> {
    match ovr {
        UserOverrideEnvelope::SetCategory {
            obs_key,
            category_id,
            tags,
        } => {
            let Some(tx_id) = find_tx_id_by_obs_key(tx, obs_key)? else {
                return Ok(());
            };
            let tags_json = serde_json::to_string(tags)?;
            let cseq = append_change(tx, "ledger_tx", &tx_id.to_string(), "upsert", observed_at)?;
            tx.execute(
                "UPDATE ledger_transactions
                 SET category_id = COALESCE(?1, category_id),
                     tags_json = ?2,
                     change_seq = ?3
                 WHERE tx_id = ?4",
                params![category_id, tags_json, cseq, tx_id],
            )?;
            rebuild_postings_for_tx(tx, tx_id)?;
        }
        UserOverrideEnvelope::MergeObservations { obs_keys } => {
            let mut resolved: Vec<(i64, i64)> = Vec::new();
            for key in obs_keys {
                if let Some((obs_id, tx_id)) = find_obs_and_tx_by_obs_key(tx, key)? {
                    if !resolved.iter().any(|&(o, _)| o == obs_id) {
                        resolved.push((obs_id, tx_id));
                    }
                }
            }
            if resolved.len() < 2 {
                return Ok(());
            }

            let keep_tx_id = resolved[0].1;
            let mut merged_from_txs: Vec<i64> = Vec::new();

            for &(obs_id, old_tx_id) in &resolved[1..] {
                if old_tx_id == keep_tx_id {
                    continue;
                }
                tx.execute(
                    "DELETE FROM transaction_evidence_links WHERE tx_id = ?1 AND obs_id = ?2",
                    params![old_tx_id, obs_id],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO transaction_evidence_links (tx_id, obs_id, match_rule, confidence)
                     VALUES (?1, ?2, 'user_merge', 1.0)",
                    params![keep_tx_id, obs_id],
                )?;
                if !merged_from_txs.contains(&old_tx_id) {
                    merged_from_txs.push(old_tx_id);
                }
            }

            for old_tx_id in merged_from_txs {
                let remaining: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM transaction_evidence_links WHERE tx_id = ?1",
                    params![old_tx_id],
                    |r| r.get(0),
                )?;
                if remaining == 0 {
                    tx.execute(
                        "UPDATE coupon_events SET tx_id = ?1 WHERE tx_id = ?2",
                        params![keep_tx_id, old_tx_id],
                    )?;
                    tx.execute(
                        "UPDATE ledger_transactions SET linked_original_tx_id = ?1 WHERE linked_original_tx_id = ?2",
                        params![keep_tx_id, old_tx_id],
                    )?;
                    tx.execute(
                        "DELETE FROM ledger_transactions WHERE tx_id = ?1",
                        params![old_tx_id],
                    )?;
                    append_change(tx, "ledger_tx", &old_tx_id.to_string(), "delete", observed_at)?;
                } else {
                    recompute_transaction_from_links(tx, old_tx_id, None, observed_at)?;
                }
            }

            recompute_transaction_from_links(tx, keep_tx_id, Some("verified"), observed_at)?;
        }
        UserOverrideEnvelope::SplitObservation { obs_key } => {
            let Some((obs_id, old_tx_id)) = find_obs_and_tx_by_obs_key(tx, obs_key)? else {
                return Ok(());
            };
            let link_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM transaction_evidence_links WHERE tx_id = ?1",
                params![old_tx_id],
                |r| r.get(0),
            )?;
            if link_count <= 1 {
                return Ok(());
            }

            tx.execute(
                "DELETE FROM transaction_evidence_links WHERE tx_id = ?1 AND obs_id = ?2",
                params![old_tx_id, obs_id],
            )?;

            let obs = load_observation(tx, obs_id)?;
            let new_tx_id = create_transaction_from_observation(
                tx,
                &obs,
                "user_split",
                1.0,
                "verified",
                observed_at,
            )?;
            if let Some(msg_id) = obs.message_id {
                tx.execute(
                    "UPDATE coupon_events SET tx_id = ?1 WHERE message_id = ?2",
                    params![new_tx_id, msg_id],
                )?;
            }
            recompute_transaction_from_links(tx, old_tx_id, None, observed_at)?;
        }
        UserOverrideEnvelope::ResolveDlq { dlq_id, status } => {
            tx.execute(
                "UPDATE unparsed_notifications SET status = ?1 WHERE dlq_id = ?2",
                params![status, dlq_id],
            )?;
        }
    }
    Ok(())
}

/// Four-stage deterministic multi-source reconciler for a single observation.
///
/// - Stage 1: Exact match by `external_tx_id` (or `merchant_order_id` cross-match).
/// - Stage 2: Fuzzy time-window match (±300s, same `tx_kind` & `currency`, net or
///   gross-minus-discount amount match, counterparty similarity). Confidence >= 0.85
///   auto-merges (`auto_matched`); 0.50..0.85 flags `needs_review`.
/// - Stage 3: Red-envelope back-linking to chat messages (`msg_type=49, sub_type IN (2001, 2003)`).
/// - Stage 4: Refund linking (`linked_original_tx_id`) + declarative categorization.
pub(crate) fn reconcile_observation(
    tx: &Transaction<'_>,
    obs_id: i64,
    observed_at: i64,
) -> Result<i64, StoreError> {
    // Idempotency guard: if this observation is already linked, refresh its transaction.
    if let Some(existing_tx_id) = tx
        .query_row(
            "SELECT tx_id FROM transaction_evidence_links WHERE obs_id = ?1 LIMIT 1",
            params![obs_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        recompute_transaction_from_links(tx, existing_tx_id, None, observed_at)?;
        run_post_link_stages(tx, existing_tx_id, observed_at)?;
        return Ok(existing_tx_id);
    }

    let obs = load_observation(tx, obs_id)?;

    // Stage 1: Exact match by external_tx_id (official order ID, transfer:<id>, or merchant_order_id).
    if let Some(matched_tx_id) = find_exact_external_id_match(tx, &obs)? {
        tx.execute(
            "INSERT OR IGNORE INTO transaction_evidence_links (tx_id, obs_id, match_rule, confidence)
             VALUES (?1, ?2, 'exact_external_id', 1.0)",
            params![matched_tx_id, obs.obs_id],
        )?;
        recompute_transaction_from_links(tx, matched_tx_id, Some("auto_matched"), observed_at)?;
        run_post_link_stages(tx, matched_tx_id, observed_at)?;
        return Ok(matched_tx_id);
    }

    // Stage 2: Fuzzy window match within ±300 seconds across distinct source types.
    let fuzzy = find_fuzzy_window_match(tx, &obs)?;
    let tx_id = match fuzzy {
        Some((matched_tx_id, confidence)) if confidence >= 0.85 => {
            tx.execute(
                "INSERT OR IGNORE INTO transaction_evidence_links (tx_id, obs_id, match_rule, confidence)
                 VALUES (?1, ?2, 'fuzzy_window', ?3)",
                params![matched_tx_id, obs.obs_id, confidence],
            )?;
            recompute_transaction_from_links(tx, matched_tx_id, Some("auto_matched"), observed_at)?;
            matched_tx_id
        }
        Some((ambiguous_tx_id, _confidence)) => {
            // Medium confidence (0.50..0.85): do not silently merge; mark needs_review.
            tx.execute(
                "UPDATE ledger_transactions
                 SET reconciliation_status = 'needs_review'
                 WHERE tx_id = ?1 AND reconciliation_status = 'single_source'",
                params![ambiguous_tx_id],
            )?;
            create_transaction_from_observation(
                tx,
                &obs,
                "single_source",
                1.0,
                "needs_review",
                observed_at,
            )?
        }
        None => create_transaction_from_observation(
            tx,
            &obs,
            "single_source",
            1.0,
            "single_source",
            observed_at,
        )?,
    };

    run_post_link_stages(tx, tx_id, observed_at)?;
    Ok(tx_id)
}

/// Declarative rule-based merchant categorization helper.
pub fn categorize_merchant(
    merchant: Option<&str>,
    title: Option<&str>,
    item_desc: Option<&str>,
    tx_kind: TxKind,
) -> Option<String> {
    if tx_kind == TxKind::InternalTransfer {
        return Some("internal_transfer".to_string());
    }
    if tx_kind == TxKind::Investment {
        return Some("investment".to_string());
    }

    let combined = format!(
        "{} {} {}",
        merchant.unwrap_or(""),
        title.unwrap_or(""),
        item_desc.unwrap_or("")
    )
    .to_lowercase();

    let rules: &[(&[&str], &str)] = &[
        (
            &["星巴克", "starbucks", "瑞幸", "luckin", "manner", "库迪", "cotti", "咖啡", "coffee"],
            "coffee",
        ),
        (
            &[
                "美团", "饿了么", "麦当劳", "肯德基", "海底捞", "喜茶", "霸王茶姬", "餐饮",
                "外卖", "食堂", "便利店", "全家", "7-11", "罗森", "面馆", "火锅", "烧烤",
            ],
            "food",
        ),
        (
            &[
                "滴滴", "高德", "地铁", "公交", "铁路", "12306", "停车", "中石化", "中石油",
                "加油", "打车", "出行", "高铁",
            ],
            "transport",
        ),
        (
            &["京东", "拼多多", "淘宝", "天猫", "山姆", "盒马", "超市", "apple", "苹果", "百货"],
            "shopping",
        ),
        (
            &["电费", "水费", "燃气", "中国移动", "中国联通", "中国电信", "宽带", "话费"],
            "utilities",
        ),
        (&["房租", "物业", "链家", "自如"], "housing"),
        (
            &["电影", "猫眼", "腾讯视频", "爱奇艺", "网易云", "steam", "游戏", "bilibili"],
            "entertainment",
        ),
        (&["医院", "药房", "药店", "诊所", "体检"], "medical"),
        (&["携程", "去哪儿", "飞猪", "酒店", "航空", "机票"], "travel"),
        (&["红包"], "red_packet"),
        (&["转账"], "transfer"),
    ];

    for (keywords, cat) in rules {
        if keywords.iter().any(|kw| combined.contains(kw)) {
            return Some((*cat).to_string());
        }
    }

    None
}

impl CoreStore {
    /// Query canonical ledger transactions with optional filters and net-spend summary.
    pub fn query_transactions(
        &self,
        filter: &LedgerFilter,
    ) -> Result<LedgerQueryResult, StoreError> {
        let mut clauses: Vec<String> = Vec::new();
        let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(start) = filter.start_ts {
            sql_params.push(start.into());
            clauses.push(format!("occurred_at >= ?{}", sql_params.len()));
        }
        if let Some(end) = filter.end_ts {
            sql_params.push(end.into());
            clauses.push(format!("occurred_at <= ?{}", sql_params.len()));
        }
        if let Some(kind) = filter.tx_kind {
            sql_params.push(kind.as_str().to_string().into());
            clauses.push(format!("tx_kind = ?{}", sql_params.len()));
        }
        if let Some(ref cat) = filter.category_id {
            sql_params.push(cat.clone().into());
            clauses.push(format!("category_id = ?{}", sql_params.len()));
        }
        if let Some(ref status) = filter.reconciliation_status {
            sql_params.push(status.clone().into());
            clauses.push(format!("reconciliation_status = ?{}", sql_params.len()));
        }
        if let Some(ref mq) = filter.merchant_query {
            let pattern = format!("%{mq}%");
            sql_params.push(pattern.into());
            let idx = sql_params.len();
            clauses.push(format!(
                "(COALESCE(merchant_normalized, '') LIKE ?{idx} OR COALESCE(title, '') LIKE ?{idx} OR COALESCE(item_desc, '') LIKE ?{idx})"
            ));
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };

        let query_sql = format!(
            "SELECT tx_id, occurred_at, source_tz_offset, tx_kind, currency,
                    gross_amount_minor, net_amount_minor, discount_minor, base_cny_minor,
                    merchant_normalized, counterparty_wxid, pay_method, title, item_desc,
                    primary_message_id, linked_original_tx_id, category_id, tags_json,
                    reconciliation_status
             FROM ledger_transactions
             {where_sql}
             ORDER BY occurred_at DESC, tx_id DESC"
        );

        let mut stmt = self.conn().prepare(&query_sql)?;
        let mut all_rows: Vec<LedgerTransactionRow> = stmt
            .query_map(rusqlite::params_from_iter(sql_params.iter()), |r| {
                let tx_kind_s: String = r.get(3)?;
                let tags_raw: Option<String> = r.get(17)?;
                let tags: Vec<String> = tags_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                Ok(LedgerTransactionRow {
                    tx_id: r.get(0)?,
                    occurred_at: r.get(1)?,
                    source_tz_offset: r.get(2)?,
                    tx_kind: tx_kind_from_str(&tx_kind_s),
                    currency: r.get(4)?,
                    gross_amount_minor: r.get(5)?,
                    net_amount_minor: r.get(6)?,
                    discount_minor: r.get(7)?,
                    base_cny_minor: r.get(8)?,
                    merchant_normalized: r.get(9)?,
                    counterparty_wxid: r.get(10)?,
                    pay_method: r.get(11)?,
                    title: r.get(12)?,
                    item_desc: r.get(13)?,
                    primary_message_id: r.get(14)?,
                    linked_original_tx_id: r.get(15)?,
                    category_id: r.get(16)?,
                    tags,
                    reconciliation_status: r.get(18)?,
                    obs_keys: Vec::new(),
                    postings: Vec::new(),
                })
            })?
            .collect::<Result<_, _>>()?;

        let mut summary = LedgerSummary {
            transaction_count: all_rows.len(),
            ..Default::default()
        };
        for row in &all_rows {
            match row.tx_kind {
                TxKind::Expense => {
                    summary.total_expense_minor += row.net_amount_minor;
                    summary.total_discount_minor += row.discount_minor;
                }
                TxKind::Income => {
                    summary.total_income_minor += row.net_amount_minor;
                }
                TxKind::Refund => {
                    summary.total_refund_minor += row.net_amount_minor;
                }
                TxKind::InternalTransfer => {
                    summary.internal_transfer_minor += row.net_amount_minor;
                }
                TxKind::Investment => {
                    summary.investment_minor += row.net_amount_minor;
                }
            }
        }
        summary.net_spend_minor = summary.total_expense_minor - summary.total_refund_minor;

        let offset = filter.offset.unwrap_or(0);
        let page: Vec<LedgerTransactionRow> = if offset >= all_rows.len() {
            Vec::new()
        } else {
            let drained = all_rows.split_off(offset);
            match filter.limit {
                Some(lim) => drained.into_iter().take(lim).collect(),
                None => drained,
            }
        };

        let mut enriched = Vec::with_capacity(page.len());
        for mut row in page {
            row.postings = self.fetch_postings_for_tx(row.tx_id)?;
            row.obs_keys = self.fetch_obs_keys_for_tx(row.tx_id)?;
            enriched.push(row);
        }

        Ok(LedgerQueryResult {
            summary,
            rows: enriched,
        })
    }

    /// Query `unparsed_notifications` DLQ entries, optionally filtered by `status`.
    pub fn query_dlq(&self, status: Option<&str>) -> Result<Vec<DlqItem>, StoreError> {
        let mut out = Vec::new();
        if let Some(st) = status {
            let mut stmt = self.conn().prepare(
                "SELECT dlq_id, message_id, evidence_seq, parser_version, failure_reason, unknown_keys, status
                 FROM unparsed_notifications
                 WHERE status = ?1
                 ORDER BY dlq_id DESC",
            )?;
            let rows = stmt.query_map(params![st], map_dlq_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn().prepare(
                "SELECT dlq_id, message_id, evidence_seq, parser_version, failure_reason, unknown_keys, status
                 FROM unparsed_notifications
                 ORDER BY dlq_id DESC",
            )?;
            let rows = stmt.query_map([], map_dlq_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Query recent `coupon_events` ordered newest-first.
    pub fn query_coupons(&self, limit: usize) -> Result<Vec<CouponEventRow>, StoreError> {
        let mut stmt = self.conn().prepare(
            "SELECT coupon_event_id, event_kind, coupon_name, issuer, discount_minor,
                    min_spend_minor, expires_at, tx_id, message_id, inference_confidence
             FROM coupon_events
             ORDER BY coupon_event_id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(CouponEventRow {
                coupon_event_id: r.get(0)?,
                event_kind: r.get(1)?,
                coupon_name: r.get(2)?,
                issuer: r.get(3)?,
                discount_minor: r.get(4)?,
                min_spend_minor: r.get(5)?,
                expires_at: r.get(6)?,
                tx_id: r.get(7)?,
                message_id: r.get(8)?,
                inference_confidence: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Export ledger rows in `wx_core::LedgerExportRow` format for Beancount or normalized CSV.
    pub fn export_ledger_rows(
        &self,
        filter: &LedgerFilter,
    ) -> Result<Vec<LedgerExportRow>, StoreError> {
        let result = self.query_transactions(filter)?;
        Ok(result
            .rows
            .into_iter()
            .map(|r| LedgerExportRow {
                tx_id: r.tx_id,
                occurred_at: r.occurred_at,
                source_tz_offset: r.source_tz_offset,
                tx_kind: r.tx_kind,
                currency: r.currency,
                gross_amount_minor: r.gross_amount_minor,
                net_amount_minor: r.net_amount_minor,
                discount_minor: r.discount_minor,
                merchant_normalized: r.merchant_normalized,
                pay_method: r.pay_method,
                title: r.title,
                item_desc: r.item_desc,
                category_id: r.category_id,
                tags: r.tags,
                reconciliation_status: r.reconciliation_status,
                primary_message_id: r.primary_message_id,
                postings: r.postings,
            })
            .collect())
    }

    /// Import an official mobile-exported WeChat Pay billing CSV into `evidence.db`
    /// and immediately project + reconcile all newly appended rows into `core.db`.
    pub fn import_official_csv(
        &mut self,
        evidence: &mut EvidenceStore,
        filename: &str,
        csv_bytes: &[u8],
    ) -> Result<CsvImportReport, StoreError> {
        let file_sha256 = hex::encode(Sha256::digest(csv_bytes));
        let rows = parse_wechat_billing_csv(&file_sha256, filename, csv_bytes)
            .map_err(|e| StoreError::InvalidData(e.to_string()))?;
        let rows_parsed = rows.len();

        let observed_at = now_unix();
        let mut events = Vec::with_capacity(rows_parsed);
        for row in &rows {
            events.push(NewEvidenceEvent {
                event_kind: EvidenceEventKind::CsvRow,
                natural_key: row.evidence_natural_key(),
                source_device: Some("csv_import".to_string()),
                observed_at,
                raw_payload: serde_json::to_vec(row)?,
            });
        }

        let (events_appended, _) = evidence.append_events(&events)?;
        let summary = self.project_all_from_evidence(evidence, 500)?;

        Ok(CsvImportReport {
            file_sha256,
            filename: filename.to_string(),
            rows_parsed,
            events_appended,
            events_projected: summary.events_processed,
        })
    }

    /// Append a `UserOverrideEnvelope` to `evidence.db` and project it into `core.db`.
    pub fn apply_user_override(
        &mut self,
        evidence: &mut EvidenceStore,
        override_ev: &UserOverrideEnvelope,
    ) -> Result<ProjectionSummary, StoreError> {
        let observed_at = now_unix();
        let event = NewEvidenceEvent {
            event_kind: EvidenceEventKind::UserOverride,
            natural_key: override_ev.evidence_natural_key(observed_at),
            source_device: Some("user".to_string()),
            observed_at,
            raw_payload: serde_json::to_vec(override_ev)?,
        };
        evidence.append_events(&[event])?;
        self.project_all_from_evidence(evidence, 500)
    }

    fn fetch_postings_for_tx(&self, tx_id: i64) -> Result<Vec<ExportPosting>, StoreError> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT account_name, amount_minor, currency
             FROM ledger_postings
             WHERE tx_id = ?1
             ORDER BY posting_id ASC",
        )?;
        let rows = stmt.query_map(params![tx_id], |r| {
            Ok(ExportPosting {
                account_name: r.get(0)?,
                amount_minor: r.get(1)?,
                currency: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    fn fetch_obs_keys_for_tx(&self, tx_id: i64) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT o.obs_key
             FROM transaction_evidence_links l
             JOIN financial_observations o ON o.obs_id = l.obs_id
             WHERE l.tx_id = ?1
             ORDER BY o.obs_id ASC",
        )?;
        let rows = stmt.query_map(params![tx_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

fn map_dlq_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DlqItem> {
    let raw_keys: Option<String> = r.get(5)?;
    let unknown_keys: Vec<String> = raw_keys
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(DlqItem {
        dlq_id: r.get(0)?,
        message_id: r.get(1)?,
        evidence_seq: r.get(2)?,
        parser_version: r.get(3)?,
        failure_reason: r.get(4)?,
        unknown_keys,
        status: r.get(6)?,
    })
}

fn message_obs_key(talker: &str, server_id: i64, message_id: i64) -> String {
    if server_id > 0 {
        format!("obs:msg:{talker}:{server_id}")
    } else {
        format!("obs:msg:{talker}:id:{message_id}")
    }
}

#[allow(clippy::too_many_arguments)]
fn upsert_observation_from_draft(
    tx: &Transaction<'_>,
    obs_key: &str,
    source_type: &str,
    evidence_seq: i64,
    message_id: Option<i64>,
    occurred_at: i64,
    counterparty_wxid: Option<&str>,
    draft: &PaymentObservationDraft,
) -> Result<i64, StoreError> {
    let summary_json = serde_json::to_string(&draft.all_fields)?;

    // Handle server_id backfill cleanly: if an observation already exists for this message_id
    // under a temporary key, update it in place instead of creating a duplicate.
    if let Some(msg_id) = message_id {
        if let Some(existing_obs_id) = tx
            .query_row(
                "SELECT obs_id FROM financial_observations WHERE message_id = ?1 LIMIT 1",
                params![msg_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            tx.execute(
                "UPDATE financial_observations
                 SET obs_key = ?1,
                     evidence_seq = ?2,
                     parser_version = ?3,
                     external_tx_id = ?4,
                     occurred_at = ?5,
                     tx_kind = ?6,
                     currency = ?7,
                     gross_amount_minor = ?8,
                     net_amount_minor = ?9,
                     discount_minor = ?10,
                     counterparty = ?11,
                     counterparty_wxid = ?12,
                     pay_method = ?13,
                     title = ?14,
                     item_desc = ?15,
                     summary_fields = ?16
                 WHERE obs_id = ?17",
                params![
                    obs_key,
                    evidence_seq,
                    draft.parser_version,
                    draft.external_tx_id,
                    occurred_at,
                    draft.tx_kind.as_str(),
                    draft.currency,
                    draft.gross_amount_minor,
                    draft.net_amount_minor,
                    draft.discount_minor,
                    draft.counterparty,
                    counterparty_wxid,
                    draft.pay_method,
                    draft.title,
                    draft.item_desc,
                    summary_json,
                    existing_obs_id,
                ],
            )?;
            return Ok(existing_obs_id);
        }
    }

    tx.execute(
        "INSERT INTO financial_observations (
            obs_key, source_type, evidence_seq, message_id, parser_version,
            external_tx_id, occurred_at, source_tz_offset, tx_kind, currency,
            gross_amount_minor, net_amount_minor, discount_minor,
            counterparty, counterparty_wxid, pay_method, title, item_desc, summary_fields
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 28800, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT (obs_key) DO UPDATE SET
            evidence_seq = excluded.evidence_seq,
            message_id = COALESCE(excluded.message_id, financial_observations.message_id),
            parser_version = excluded.parser_version,
            external_tx_id = excluded.external_tx_id,
            occurred_at = excluded.occurred_at,
            tx_kind = excluded.tx_kind,
            currency = excluded.currency,
            gross_amount_minor = excluded.gross_amount_minor,
            net_amount_minor = excluded.net_amount_minor,
            discount_minor = excluded.discount_minor,
            counterparty = excluded.counterparty,
            counterparty_wxid = excluded.counterparty_wxid,
            pay_method = excluded.pay_method,
            title = excluded.title,
            item_desc = excluded.item_desc,
            summary_fields = excluded.summary_fields",
        params![
            obs_key,
            source_type,
            evidence_seq,
            message_id,
            draft.parser_version,
            draft.external_tx_id,
            occurred_at,
            draft.tx_kind.as_str(),
            draft.currency,
            draft.gross_amount_minor,
            draft.net_amount_minor,
            draft.discount_minor,
            draft.counterparty,
            counterparty_wxid,
            draft.pay_method,
            draft.title,
            draft.item_desc,
            summary_json,
        ],
    )?;

    let obs_id: i64 = tx.query_row(
        "SELECT obs_id FROM financial_observations WHERE obs_key = ?1",
        params![obs_key],
        |r| r.get(0),
    )?;
    Ok(obs_id)
}

fn insert_dlq_if_absent(
    tx: &Transaction<'_>,
    message_id: i64,
    evidence_seq: i64,
    detail: &UnparsedPaymentDetail,
) -> Result<(), StoreError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT dlq_id FROM unparsed_notifications WHERE message_id = ?1 LIMIT 1",
            params![message_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(());
    }

    let unknown_json = serde_json::to_string(&detail.unknown_keys)?;
    tx.execute(
        "INSERT INTO unparsed_notifications
         (message_id, evidence_seq, parser_version, failure_reason, unknown_keys, status)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending')",
        params![
            message_id,
            evidence_seq,
            detail.parser_version,
            detail.failure_reason,
            unknown_json,
        ],
    )?;
    Ok(())
}

fn upsert_coupon_event_for_message(
    tx: &Transaction<'_>,
    message_id: i64,
    tx_id: i64,
    draft: &PaymentObservationDraft,
    observed_at: i64,
) -> Result<(), StoreError> {
    let coupon_name = ["优惠信息", "立减优惠", "立减金", "已优惠"]
        .iter()
        .find_map(|k| draft.all_fields.get(*k))
        .cloned()
        .unwrap_or_else(|| "微信立减金".to_string());
    let issuer = draft
        .pay_method
        .clone()
        .unwrap_or_else(|| "微信支付".to_string());

    if let Some(existing_id) = tx
        .query_row(
            "SELECT coupon_event_id FROM coupon_events WHERE message_id = ?1 LIMIT 1",
            params![message_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        let cseq = append_change(
            tx,
            "coupon_event",
            &existing_id.to_string(),
            "upsert",
            observed_at,
        )?;
        tx.execute(
            "UPDATE coupon_events
             SET coupon_name = ?1,
                 issuer = ?2,
                 discount_minor = ?3,
                 tx_id = ?4,
                 change_seq = ?5
             WHERE coupon_event_id = ?6",
            params![
                coupon_name,
                issuer,
                draft.discount_minor,
                tx_id,
                cseq,
                existing_id,
            ],
        )?;
        return Ok(());
    }

    let cseq = append_change(tx, "coupon_event", "pending", "upsert", observed_at)?;
    tx.execute(
        "INSERT INTO coupon_events (
            event_kind, coupon_name, issuer, discount_minor, min_spend_minor,
            expires_at, tx_id, message_id, inference_confidence, change_seq
         ) VALUES ('instant_discount', ?1, ?2, ?3, NULL, NULL, ?4, ?5, 1.0, ?6)",
        params![
            coupon_name,
            issuer,
            draft.discount_minor,
            tx_id,
            message_id,
            cseq,
        ],
    )?;
    let coupon_id = tx.last_insert_rowid();
    tx.execute(
        "UPDATE change_log SET entity_id = ?1 WHERE seq = ?2",
        params![coupon_id.to_string(), cseq],
    )?;
    Ok(())
}

fn load_observation(tx: &Transaction<'_>, obs_id: i64) -> Result<ObservationRecord, StoreError> {
    let rec = tx.query_row(
        "SELECT obs_id, source_type, message_id, external_tx_id, occurred_at, source_tz_offset,
                tx_kind, currency, gross_amount_minor, net_amount_minor, discount_minor,
                counterparty, counterparty_wxid, pay_method, title, item_desc, summary_fields
         FROM financial_observations
         WHERE obs_id = ?1",
        params![obs_id],
        map_observation_record,
    )?;
    Ok(rec)
}

fn map_observation_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<ObservationRecord> {
    let tx_kind_s: String = r.get(6)?;
    Ok(ObservationRecord {
        obs_id: r.get(0)?,
        source_type: r.get(1)?,
        message_id: r.get(2)?,
        external_tx_id: r.get(3)?,
        occurred_at: r.get(4)?,
        source_tz_offset: r.get(5)?,
        tx_kind: tx_kind_from_str(&tx_kind_s),
        currency: r.get(7)?,
        gross_amount_minor: r.get(8)?,
        net_amount_minor: r.get(9)?,
        discount_minor: r.get(10)?,
        counterparty: r.get(11)?,
        counterparty_wxid: r.get(12)?,
        pay_method: r.get(13)?,
        title: r.get(14)?,
        item_desc: r.get(15)?,
        summary_fields: r.get(16)?,
    })
}

fn extract_merchant_order_id(summary_fields: &str) -> Option<String> {
    let map: HashMap<String, String> = serde_json::from_str(summary_fields).ok()?;
    for key in ["merchant_order_id", "商户单号"] {
        if let Some(v) = map.get(key) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed != "/" {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn find_exact_external_id_match(
    tx: &Transaction<'_>,
    obs: &ObservationRecord,
) -> Result<Option<i64>, StoreError> {
    let mut candidate_ids: Vec<String> = Vec::new();
    if let Some(ref ext) = obs.external_tx_id {
        if !ext.is_empty() {
            candidate_ids.push(ext.clone());
        }
    }
    if let Some(mch) = extract_merchant_order_id(&obs.summary_fields) {
        if !candidate_ids.contains(&mch) {
            candidate_ids.push(mch);
        }
    }

    for cid in &candidate_ids {
        if let Some(tx_id) = tx
            .query_row(
                "SELECT l.tx_id
                 FROM financial_observations o
                 JOIN transaction_evidence_links l ON l.obs_id = o.obs_id
                 WHERE o.obs_id != ?1 AND o.external_tx_id = ?2
                 LIMIT 1",
                params![obs.obs_id, cid],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(Some(tx_id));
        }

        // Also match against merchant_order_id stored inside summary_fields of existing CSV rows.
        let like_pat = format!("%\"{cid}\"%");
        if let Some(tx_id) = tx
            .query_row(
                "SELECT l.tx_id
                 FROM financial_observations o
                 JOIN transaction_evidence_links l ON l.obs_id = o.obs_id
                 WHERE o.obs_id != ?1 AND o.summary_fields LIKE ?2
                 LIMIT 1",
                params![obs.obs_id, like_pat],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(Some(tx_id));
        }
    }
    Ok(None)
}

fn find_fuzzy_window_match(
    tx: &Transaction<'_>,
    obs: &ObservationRecord,
) -> Result<Option<(i64, f64)>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT t.tx_id, t.occurred_at, t.gross_amount_minor, t.net_amount_minor,
                t.discount_minor, t.merchant_normalized
         FROM ledger_transactions t
         WHERE t.tx_kind = ?1
           AND t.currency = ?2
           AND ABS(t.occurred_at - ?3) <= 300
           AND NOT EXISTS (
               SELECT 1
               FROM transaction_evidence_links l
               JOIN financial_observations o ON o.obs_id = l.obs_id
               WHERE l.tx_id = t.tx_id AND o.source_type = ?4
           )
         ORDER BY ABS(t.occurred_at - ?3) ASC, t.tx_id ASC",
    )?;

    let candidates: Vec<(i64, i64, i64, i64, i64, Option<String>)> = stmt
        .query_map(
            params![
                obs.tx_kind.as_str(),
                obs.currency,
                obs.occurred_at,
                obs.source_type,
            ],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?
        .collect::<Result<_, _>>()?;

    let mut best: Option<(i64, f64, i64)> = None;

    for (cand_tx_id, cand_time, cand_gross, cand_net, cand_disc, cand_merchant) in candidates {
        let amount_matches = cand_net == obs.net_amount_minor
            || (cand_gross - cand_disc) == obs.net_amount_minor
            || (obs.gross_amount_minor - obs.discount_minor) == cand_net
            || (obs.discount_minor > 0 && cand_gross == obs.gross_amount_minor)
            || (cand_disc > 0 && obs.gross_amount_minor == cand_gross);

        if !amount_matches {
            continue;
        }

        let dt = (cand_time - obs.occurred_at).abs();
        let time_score = if dt <= 5 {
            0.50
        } else if dt <= 60 {
            0.45
        } else {
            0.35
        };

        let cp_score = match counterparty_similarity(
            cand_merchant.as_deref(),
            obs.counterparty.as_deref(),
        ) {
            Some(sim) if sim >= 0.8 => 0.50 * sim,
            Some(sim) if sim >= 0.5 => 0.50 * sim,
            Some(_) => 0.15,
            // One side lacks a counterparty name (e.g. P2P transfer XML has wxid only).
            None => 0.40,
        };

        let confidence = (time_score + cp_score).min(1.0);
        if confidence < 0.50 {
            continue;
        }

        let replace = match best {
            None => true,
            Some((best_id, best_conf, best_dt)) => {
                confidence > best_conf + 1e-6
                    || ((confidence - best_conf).abs() <= 1e-6
                        && (dt < best_dt || (dt == best_dt && cand_tx_id < best_id)))
            }
        };
        if replace {
            best = Some((cand_tx_id, confidence, dt));
        }
    }

    Ok(best.map(|(id, conf, _)| (id, conf)))
}

fn create_transaction_from_observation(
    tx: &Transaction<'_>,
    obs: &ObservationRecord,
    match_rule: &str,
    confidence: f64,
    reconciliation_status: &str,
    observed_at: i64,
) -> Result<i64, StoreError> {
    let merchant_normalized = obs
        .counterparty
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let category_id = categorize_merchant(
        merchant_normalized.as_deref(),
        obs.title.as_deref(),
        obs.item_desc.as_deref(),
        obs.tx_kind,
    );
    let base_cny_minor = (obs.currency == "CNY").then_some(obs.net_amount_minor);
    let cseq = append_change(tx, "ledger_tx", "pending", "upsert", observed_at)?;

    tx.execute(
        "INSERT INTO ledger_transactions (
            occurred_at, source_tz_offset, tx_kind, currency,
            gross_amount_minor, net_amount_minor, discount_minor, base_cny_minor,
            merchant_normalized, counterparty_wxid, pay_method, title, item_desc,
            primary_message_id, linked_original_tx_id, category_id, tags_json,
            reconciliation_status, change_seq
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL, ?15, NULL, ?16, ?17)",
        params![
            obs.occurred_at,
            obs.source_tz_offset,
            obs.tx_kind.as_str(),
            obs.currency,
            obs.gross_amount_minor,
            obs.net_amount_minor,
            obs.discount_minor,
            base_cny_minor,
            merchant_normalized,
            obs.counterparty_wxid,
            obs.pay_method,
            obs.title,
            obs.item_desc,
            obs.message_id,
            category_id,
            reconciliation_status,
            cseq,
        ],
    )?;
    let tx_id = tx.last_insert_rowid();

    tx.execute(
        "UPDATE change_log SET entity_id = ?1 WHERE seq = ?2",
        params![tx_id.to_string(), cseq],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO transaction_evidence_links (tx_id, obs_id, match_rule, confidence)
         VALUES (?1, ?2, ?3, ?4)",
        params![tx_id, obs.obs_id, match_rule, confidence],
    )?;

    rebuild_postings_for_tx(tx, tx_id)?;
    Ok(tx_id)
}

/// Recompute a canonical `ledger_transactions` row deterministically from all linked
/// `financial_observations` so merge outcome is order-independent.
fn recompute_transaction_from_links(
    tx: &Transaction<'_>,
    tx_id: i64,
    target_status: Option<&str>,
    observed_at: i64,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare(
        "SELECT o.obs_id, o.source_type, o.message_id, o.external_tx_id, o.occurred_at,
                o.source_tz_offset, o.tx_kind, o.currency, o.gross_amount_minor,
                o.net_amount_minor, o.discount_minor, o.counterparty, o.counterparty_wxid,
                o.pay_method, o.title, o.item_desc, o.summary_fields
         FROM transaction_evidence_links l
         JOIN financial_observations o ON o.obs_id = l.obs_id
         WHERE l.tx_id = ?1
         ORDER BY o.obs_id ASC",
    )?;
    let obs_list: Vec<ObservationRecord> = stmt
        .query_map(params![tx_id], map_observation_record)?
        .collect::<Result<_, _>>()?;
    if obs_list.is_empty() {
        return Ok(());
    }

    let (existing_category, existing_status, existing_primary_msg): (
        Option<String>,
        String,
        Option<i64>,
    ) = tx.query_row(
        "SELECT category_id, reconciliation_status, primary_message_id
         FROM ledger_transactions
         WHERE tx_id = ?1",
        params![tx_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;

    let csv_obs = obs_list.iter().find(|o| o.source_type == "official_csv");
    let msg_obs = obs_list
        .iter()
        .find(|o| o.source_type == "wxpay_msg" || o.source_type == "transfer_msg");
    let primary_ref = csv_obs.unwrap_or(&obs_list[0]);

    let occurred_at = primary_ref.occurred_at;
    let source_tz_offset = primary_ref.source_tz_offset;
    let tx_kind = primary_ref.tx_kind;
    let currency = primary_ref.currency.clone();

    let discount_minor = obs_list
        .iter()
        .map(|o| o.discount_minor)
        .max()
        .unwrap_or(0);

    let net_amount_minor = if let Some(with_disc) = obs_list.iter().find(|o| o.discount_minor > 0) {
        with_disc.net_amount_minor
    } else {
        primary_ref.net_amount_minor
    };
    let gross_amount_minor = net_amount_minor.saturating_add(discount_minor);
    let base_cny_minor = (currency == "CNY").then_some(net_amount_minor);

    let merchant_normalized = csv_obs
        .and_then(|o| o.counterparty.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            msg_obs
                .and_then(|o| o.counterparty.as_deref())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            obs_list
                .iter()
                .find_map(|o| o.counterparty.as_deref().filter(|s| !s.trim().is_empty()))
        })
        .map(|s| s.trim().to_string());

    let counterparty_wxid = obs_list
        .iter()
        .find_map(|o| o.counterparty_wxid.clone());

    let pay_method = csv_obs
        .and_then(|o| o.pay_method.clone())
        .or_else(|| msg_obs.and_then(|o| o.pay_method.clone()))
        .or_else(|| obs_list.iter().find_map(|o| o.pay_method.clone()));

    let title = msg_obs
        .and_then(|o| o.title.clone())
        .or_else(|| csv_obs.and_then(|o| o.title.clone()))
        .or_else(|| obs_list.iter().find_map(|o| o.title.clone()));

    let item_desc = obs_list
        .iter()
        .filter_map(|o| o.item_desc.as_deref().filter(|s| !s.trim().is_empty()))
        .max_by_key(|s| s.len())
        .map(str::to_string);

    let primary_message_id = msg_obs
        .and_then(|o| o.message_id)
        .or_else(|| obs_list.iter().find_map(|o| o.message_id))
        .or(existing_primary_msg);

    let category_id = existing_category.or_else(|| {
        categorize_merchant(
            merchant_normalized.as_deref(),
            title.as_deref(),
            item_desc.as_deref(),
            tx_kind,
        )
    });

    let reconciliation_status = if existing_status == "verified" {
        "verified".to_string()
    } else if let Some(st) = target_status {
        st.to_string()
    } else if obs_list.len() > 1 {
        "auto_matched".to_string()
    } else {
        existing_status
    };

    let cseq = append_change(tx, "ledger_tx", &tx_id.to_string(), "upsert", observed_at)?;
    tx.execute(
        "UPDATE ledger_transactions
         SET occurred_at = ?1,
             source_tz_offset = ?2,
             tx_kind = ?3,
             currency = ?4,
             gross_amount_minor = ?5,
             net_amount_minor = ?6,
             discount_minor = ?7,
             base_cny_minor = ?8,
             merchant_normalized = ?9,
             counterparty_wxid = ?10,
             pay_method = ?11,
             title = ?12,
             item_desc = ?13,
             primary_message_id = ?14,
             category_id = ?15,
             reconciliation_status = ?16,
             change_seq = ?17
         WHERE tx_id = ?18",
        params![
            occurred_at,
            source_tz_offset,
            tx_kind.as_str(),
            currency,
            gross_amount_minor,
            net_amount_minor,
            discount_minor,
            base_cny_minor,
            merchant_normalized,
            counterparty_wxid,
            pay_method,
            title,
            item_desc,
            primary_message_id,
            category_id,
            reconciliation_status,
            cseq,
            tx_id,
        ],
    )?;

    // Keep any coupon events linked to constituent messages pointed at this merged tx_id.
    for obs in &obs_list {
        if let Some(msg_id) = obs.message_id {
            tx.execute(
                "UPDATE coupon_events SET tx_id = ?1 WHERE message_id = ?2",
                params![tx_id, msg_id],
            )?;
        }
    }

    rebuild_postings_for_tx(tx, tx_id)?;
    Ok(())
}

/// Run Stage 3 (red-envelope back-linking) and Stage 4 (refund linking).
fn run_post_link_stages(
    tx: &Transaction<'_>,
    tx_id: i64,
    observed_at: i64,
) -> Result<(), StoreError> {
    let (occurred_at, tx_kind_s, currency, net_minor, merchant, title, item_desc, primary_msg, linked_orig): (
        i64,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<i64>,
    ) = tx.query_row(
        "SELECT occurred_at, tx_kind, currency, net_amount_minor, merchant_normalized,
                title, item_desc, primary_message_id, linked_original_tx_id
         FROM ledger_transactions
         WHERE tx_id = ?1",
        params![tx_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        },
    )?;

    // Stage 3: Red-envelope back-linking.
    let is_red_envelope = title.as_deref().is_some_and(|t| t.contains("红包"))
        || item_desc.as_deref().is_some_and(|d| d.contains("红包"));
    if is_red_envelope && primary_msg.is_none() {
        if let Some(msg_id) = tx
            .query_row(
                "SELECT id
                 FROM messages
                 WHERE msg_type = 49
                   AND sub_type IN (2001, 2003)
                   AND ABS(create_time - ?1) <= 300
                 ORDER BY ABS(create_time - ?1) ASC, id ASC
                 LIMIT 1",
                params![occurred_at],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            let cseq = append_change(tx, "ledger_tx", &tx_id.to_string(), "upsert", observed_at)?;
            tx.execute(
                "UPDATE ledger_transactions
                 SET primary_message_id = ?1, change_seq = ?2
                 WHERE tx_id = ?3",
                params![msg_id, cseq, tx_id],
            )?;
        }
    }

    // Stage 4: Refund linking (`linked_original_tx_id`).
    if tx_kind_s == TxKind::Refund.as_str() && linked_orig.is_none() {
        let mut stmt = tx.prepare(
            "SELECT tx_id, merchant_normalized
             FROM ledger_transactions
             WHERE tx_kind = 'expense'
               AND currency = ?1
               AND occurred_at <= ?2
               AND net_amount_minor >= ?3
               AND tx_id != ?4
             ORDER BY occurred_at DESC, tx_id DESC
             LIMIT 25",
        )?;
        let candidates: Vec<(i64, Option<String>)> = stmt
            .query_map(params![currency, occurred_at, net_minor, tx_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_, _>>()?;

        if let Some((orig_tx_id, _)) = candidates.into_iter().find(|(_, cand_merchant)| {
            counterparty_similarity(merchant.as_deref(), cand_merchant.as_deref())
                .is_some_and(|sim| sim >= 0.60)
        }) {
            let cseq = append_change(tx, "ledger_tx", &tx_id.to_string(), "upsert", observed_at)?;
            tx.execute(
                "UPDATE ledger_transactions
                 SET linked_original_tx_id = ?1, change_seq = ?2
                 WHERE tx_id = ?3",
                params![orig_tx_id, cseq, tx_id],
            )?;
        }
    }

    Ok(())
}

fn backlink_red_envelope_for_message(
    tx: &Transaction<'_>,
    message_id: i64,
    create_time: i64,
    observed_at: i64,
) -> Result<(), StoreError> {
    if let Some(tx_id) = tx
        .query_row(
            "SELECT tx_id
             FROM ledger_transactions
             WHERE primary_message_id IS NULL
               AND (COALESCE(title, '') LIKE '%红包%' OR COALESCE(item_desc, '') LIKE '%红包%')
               AND ABS(occurred_at - ?1) <= 300
             ORDER BY ABS(occurred_at - ?1) ASC, tx_id ASC
             LIMIT 1",
            params![create_time],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
    {
        let cseq = append_change(tx, "ledger_tx", &tx_id.to_string(), "upsert", observed_at)?;
        tx.execute(
            "UPDATE ledger_transactions
             SET primary_message_id = ?1, change_seq = ?2
             WHERE tx_id = ?3",
            params![message_id, cseq, tx_id],
        )?;
    }
    Ok(())
}

fn rebuild_postings_for_tx(tx: &Transaction<'_>, tx_id: i64) -> Result<(), StoreError> {
    let (tx_kind_s, currency, gross_minor, net_minor, discount_minor, category_id, pay_method): (
        String,
        String,
        i64,
        i64,
        i64,
        Option<String>,
        Option<String>,
    ) = tx.query_row(
        "SELECT tx_kind, currency, gross_amount_minor, net_amount_minor,
                discount_minor, category_id, pay_method
         FROM ledger_transactions
         WHERE tx_id = ?1",
        params![tx_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;

    tx.execute("DELETE FROM ledger_postings WHERE tx_id = ?1", params![tx_id])?;

    let tx_kind = tx_kind_from_str(&tx_kind_s);
    let asset_account = pay_method_to_account(pay_method.as_deref());
    let expense_account = category_to_expense_account(category_id.as_deref());
    let income_account = category_to_income_account(category_id.as_deref());

    let legs: Vec<(String, i64)> = match tx_kind {
        TxKind::Expense => {
            if discount_minor > 0 {
                let effective_gross = if gross_minor == net_minor + discount_minor {
                    gross_minor
                } else {
                    net_minor.saturating_add(discount_minor)
                };
                vec![
                    (expense_account, effective_gross),
                    (
                        "Income:Coupons:WeChatInstantDiscount".to_string(),
                        -discount_minor,
                    ),
                    (asset_account, -net_minor),
                ]
            } else {
                vec![(expense_account, net_minor), (asset_account, -net_minor)]
            }
        }
        TxKind::Income => vec![(asset_account, net_minor), (income_account, -net_minor)],
        TxKind::Refund => vec![(asset_account, net_minor), (expense_account, -net_minor)],
        TxKind::InternalTransfer => vec![
            ("Assets:WeChat:InternalTransfer".to_string(), net_minor),
            (asset_account, -net_minor),
        ],
        TxKind::Investment => vec![
            ("Assets:Investments:WeChat".to_string(), net_minor),
            (asset_account, -net_minor),
        ],
    };

    for (acct, amount) in legs {
        tx.execute(
            "INSERT INTO ledger_postings (tx_id, account_name, amount_minor, currency)
             VALUES (?1, ?2, ?3, ?4)",
            params![tx_id, acct, amount, currency],
        )?;
    }

    Ok(())
}

fn find_tx_id_by_obs_key(tx: &Transaction<'_>, obs_key: &str) -> Result<Option<i64>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT l.tx_id
             FROM financial_observations o
             JOIN transaction_evidence_links l ON l.obs_id = o.obs_id
             WHERE o.obs_key = ?1
             LIMIT 1",
            params![obs_key],
            |r| r.get(0),
        )
        .optional()?)
}

fn find_obs_and_tx_by_obs_key(
    tx: &Transaction<'_>,
    obs_key: &str,
) -> Result<Option<(i64, i64)>, StoreError> {
    Ok(tx
        .query_row(
            "SELECT o.obs_id, l.tx_id
             FROM financial_observations o
             JOIN transaction_evidence_links l ON l.obs_id = o.obs_id
             WHERE o.obs_key = ?1
             LIMIT 1",
            params![obs_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn tx_kind_from_str(s: &str) -> TxKind {
    match s {
        "expense" => TxKind::Expense,
        "income" => TxKind::Income,
        "refund" => TxKind::Refund,
        "internal_transfer" => TxKind::InternalTransfer,
        "investment" => TxKind::Investment,
        _ => TxKind::Expense,
    }
}

fn pay_method_to_account(pay_method: Option<&str>) -> String {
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

fn category_to_expense_account(category_id: Option<&str>) -> String {
    match category_id {
        None => "Expenses:Uncategorized".to_string(),
        Some(c) if c.starts_with("Expenses:") => c.to_string(),
        Some("coffee") => "Expenses:Food:Coffee".to_string(),
        Some("food") => "Expenses:Food".to_string(),
        Some("transport") => "Expenses:Transport".to_string(),
        Some("shopping") => "Expenses:Shopping".to_string(),
        Some("housing") => "Expenses:Housing".to_string(),
        Some("utilities") => "Expenses:Utilities".to_string(),
        Some("entertainment") => "Expenses:Entertainment".to_string(),
        Some("medical") => "Expenses:Medical".to_string(),
        Some("travel") => "Expenses:Travel".to_string(),
        Some("red_packet") => "Expenses:Social:RedPacket".to_string(),
        Some("transfer") => "Expenses:Transfer".to_string(),
        Some(other) => format!("Expenses:{}", to_pascal_segment(other)),
    }
}

fn category_to_income_account(category_id: Option<&str>) -> String {
    match category_id {
        None => "Income:WeChat".to_string(),
        Some(c) if c.starts_with("Income:") => c.to_string(),
        Some("red_packet") => "Income:Social:RedPacket".to_string(),
        Some("transfer") => "Income:Transfer".to_string(),
        Some(other) => format!("Income:{}", to_pascal_segment(other)),
    }
}

fn to_pascal_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut cap = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if cap {
                out.push(ch.to_ascii_uppercase());
                cap = false;
            } else {
                out.push(ch);
            }
        } else {
            cap = true;
        }
    }
    if out.is_empty() || !out.chars().next().unwrap().is_ascii_uppercase() {
        "Uncategorized".to_string()
    } else {
        out
    }
}

fn normalize_counterparty(raw: &str) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '(' | ')' | '（' | '）' | ',' | '.' | '-' | '_' | '/' | '"' | '\'' | '，' | '。'
                )
        })
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Similarity in `[0.0, 1.0]` between two optional counterparty names.
/// Returns `None` when either name is missing/empty.
fn counterparty_similarity(a: Option<&str>, b: Option<&str>) -> Option<f64> {
    let na = normalize_counterparty(a?);
    let nb = normalize_counterparty(b?);
    if na.is_empty() || nb.is_empty() {
        return None;
    }
    if na == nb {
        return Some(1.0);
    }
    if na.contains(&nb) || nb.contains(&na) {
        return Some(0.95);
    }

    let ca: Vec<char> = na.chars().collect();
    let cb: Vec<char> = nb.chars().collect();
    if ca.len() < 2 || cb.len() < 2 {
        let overlap = ca.iter().filter(|c| cb.contains(c)).count();
        return Some((2.0 * overlap as f64) / (ca.len() + cb.len()) as f64);
    }

    let mut bigrams_a: HashMap<(char, char), usize> = HashMap::new();
    for w in ca.windows(2) {
        *bigrams_a.entry((w[0], w[1])).or_insert(0) += 1;
    }
    let mut intersection = 0usize;
    for w in cb.windows(2) {
        if let Some(cnt) = bigrams_a.get_mut(&(w[0], w[1])) {
            if *cnt > 0 {
                *cnt -= 1;
                intersection += 1;
            }
        }
    }
    let total = (ca.len() - 1) + (cb.len() - 1);
    Some((2.0 * intersection as f64) / total as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wx_core::export_beancount;

    fn wxpay_msg_event(server_id: i64, create_time: i64, xml: &str) -> NewEvidenceEvent {
        let env = RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: server_id,
            talker: "gh_3dfda90e39d6".into(),
            server_id,
            sort_seq: create_time * 1000,
            create_time,
            local_type: 49,
            sender: "gh_3dfda90e39d6".into(),
            direction: MessageDirection::In,
            status: 3,
            raw_content: xml.into(),
            packed_info_hex: None,
        };
        NewEvidenceEvent {
            event_kind: EvidenceEventKind::WxMsg,
            natural_key: env.evidence_natural_key(),
            source_device: Some("mac-1".into()),
            observed_at: create_time + 1,
            raw_payload: serde_json::to_vec(&env).unwrap(),
        }
    }

    #[test]
    fn wxpay_xml_and_official_csv_reconcile_without_double_counting() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        // 2025-03-15 14:30:00 +08:00 == 1742020200 UTC
        let purchase_ts = 1_742_020_200_i64;
        let wxpay_xml = r#"<msg><appmsg><title>微信支付凭证</title><mmreader><template_detail><line_content>
            <topline><key><word>付款金额</word></key><value><word>¥33.00</word></value></topline>
            <lines>
                <line><key><word>收款方</word></key><value><word>星巴克</word></value></line>
                <line><key><word>付款方式</word></key><value><word>招商银行储蓄卡(1234)</word></value></line>
                <line><key><word>优惠信息</word></key><value><word>立减金已优惠¥5.00</word></value></line>
                <line><key><word>商品详情</word></key><value><word>冰美式大杯</word></value></line>
            </lines>
        </line_content></template_detail></mmreader></appmsg></msg>"#;

        // 1. Ingest WeChat Pay notification XML first (arriving 8 seconds after settlement).
        ev_store
            .append_events(&[wxpay_msg_event(7001, purchase_ts + 8, wxpay_xml)])
            .unwrap();
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        // 2. Import official WeChat billing CSV for the SAME purchase (plus an internal transfer & investment).
        let csv = concat!(
            "\u{FEFF}微信支付账单明细,,,,,,,,\n",
            "----------------------微信支付账单明细列表--------------------,,,,,,,,\n",
            "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n",
            "2025-03-15 14:30:00,商户消费,星巴克咖啡(上海)有限公司,冰美式大杯,支出,¥33.00,招商银行储蓄卡(1234),支付成功,4200002100202503150001\t,MCH001\t,/\n",
            "2025-03-15 15:00:00,零钱提现,招商银行(1234),/,/,¥1000.00,零钱,已到账,1000050001202503150002\t,/\t,/\n",
            "2025-03-15 16:00:00,零钱通转入,零钱通,零钱通充值,/,¥500.00,招商银行储蓄卡(1234),支付成功,1000060001202503150003\t,/\t,/\n"
        );
        let report = core_store
            .import_official_csv(&mut ev_store, "2025-03.csv", csv.as_bytes())
            .unwrap();
        assert_eq!(report.rows_parsed, 3);
        assert_eq!(report.events_appended, 3);

        // Verify Expense row: EXACTLY 1 expense row (zero double-counting!)
        let expense_res = core_store
            .query_transactions(&LedgerFilter {
                tx_kind: Some(TxKind::Expense),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            expense_res.rows.len(),
            1,
            "XML + CSV for the same purchase must produce exactly 1 ledger_transactions row"
        );
        let tx = &expense_res.rows[0];
        assert_eq!(tx.reconciliation_status, "auto_matched");
        assert_eq!(tx.net_amount_minor, 3300);
        assert_eq!(tx.discount_minor, 500);
        assert_eq!(tx.gross_amount_minor, 3800);
        assert!(tx.primary_message_id.is_some());
        assert_eq!(tx.obs_keys.len(), 2);
        assert_eq!(tx.category_id.as_deref(), Some("coffee"));

        // Verify double-entry postings populated and balanced (3800 - 500 - 3300 == 0).
        assert_eq!(tx.postings.len(), 3);
        assert_eq!(tx.postings.iter().map(|p| p.amount_minor).sum::<i64>(), 0);
        assert!(tx
            .postings
            .iter()
            .any(|p| p.account_name == "Income:Coupons:WeChatInstantDiscount" && p.amount_minor == -500));

        // Verify coupon event recorded and linked to the canonical tx_id.
        let coupons = core_store.query_coupons(10).unwrap();
        assert_eq!(coupons.len(), 1);
        assert_eq!(coupons[0].discount_minor, Some(500));
        assert_eq!(coupons[0].tx_id, Some(tx.tx_id));

        // Verify net-spend summary strictly isolates internal_transfer and investment.
        let all_res = core_store
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(all_res.summary.transaction_count, 3);
        assert_eq!(all_res.summary.total_expense_minor, 3300);
        assert_eq!(all_res.summary.net_spend_minor, 3300);
        assert_eq!(all_res.summary.total_discount_minor, 500);
        assert_eq!(all_res.summary.internal_transfer_minor, 100_000);
        assert_eq!(all_res.summary.investment_minor, 50_000);

        // Verify Beancount export emits the split coupon posting cleanly.
        let export_rows = core_store
            .export_ledger_rows(&LedgerFilter {
                tx_kind: Some(TxKind::Expense),
                ..Default::default()
            })
            .unwrap();
        let bc = export_beancount(&export_rows);
        assert!(bc.contains("Income:Coupons:WeChatInstantDiscount  -5.00 CNY"));
        assert!(bc.contains("Assets:Bank:CMB  -33.00 CNY"));
    }

    #[test]
    fn unknown_notification_xml_lands_in_dlq_without_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        let unknown_xml = r#"<msg><appmsg><title>未知营销卡片</title><mmreader><template_detail><line_content>
            <lines><line><key><word>活动名称</word></key><value><word>春季打卡</word></value></line></lines>
        </line_content></template_detail></mmreader></appmsg></msg>"#;

        ev_store
            .append_events(&[wxpay_msg_event(8001, 1_742_030_000, unknown_xml)])
            .unwrap();
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        let pending = core_store.query_dlq(Some("pending")).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].failure_reason.contains("missing or unparseable amount"));
        assert_eq!(pending[0].unknown_keys, vec!["活动名称".to_string()]);

        // Resolve via UserOverride and verify status update.
        core_store
            .apply_user_override(
                &mut ev_store,
                &UserOverrideEnvelope::ResolveDlq {
                    dlq_id: pending[0].dlq_id,
                    status: "ignored".into(),
                },
            )
            .unwrap();
        assert!(core_store.query_dlq(Some("pending")).unwrap().is_empty());
        assert_eq!(core_store.query_dlq(Some("ignored")).unwrap().len(), 1);
    }

    #[test]
    fn user_override_survives_full_core_db_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let core_path_1 = dir.path().join("core_v1.db");
        let mut core_v1 = CoreStore::open(&core_path_1, "wxid_owner").unwrap();

        let csv = concat!(
            "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n",
            "2025-03-20 11:00:00,商户消费,楼下小店,午餐便当,支出,¥28.00,零钱,支付成功,42000099990001\t,/\t,/\n"
        );
        core_v1
            .import_official_csv(&mut ev_store, "march.csv", csv.as_bytes())
            .unwrap();

        let res1 = core_v1
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(res1.rows.len(), 1);
        let stable_obs_key = res1.rows[0].obs_keys[0].clone();
        assert_eq!(res1.rows[0].category_id, None);

        // Apply UserOverride bound to stable obs_key (never tx_id).
        core_v1
            .apply_user_override(
                &mut ev_store,
                &UserOverrideEnvelope::SetCategory {
                    obs_key: stable_obs_key.clone(),
                    category_id: Some("food".into()),
                    tags: vec!["lunch".into(), "reimbursable".into()],
                },
            )
            .unwrap();

        let after_ovr = core_v1
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(after_ovr.rows[0].category_id.as_deref(), Some("food"));
        assert_eq!(after_ovr.rows[0].tags, vec!["lunch", "reimbursable"]);

        // Wipe and replay into a brand-new core.db purely from evidence.db.
        let core_path_2 = dir.path().join("core_replayed.db");
        let mut core_v2 = CoreStore::open(&core_path_2, "wxid_owner").unwrap();
        core_v2.project_all_from_evidence(&ev_store, 100).unwrap();

        let replayed = core_v2
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(replayed.rows.len(), 1);
        assert_eq!(replayed.rows[0].category_id.as_deref(), Some("food"));
        assert_eq!(replayed.rows[0].tags, vec!["lunch", "reimbursable"]);
        assert!(replayed.rows[0]
            .postings
            .iter()
            .any(|p| p.account_name == "Expenses:Food" && p.amount_minor == 2800));
    }

    #[test]
    fn red_envelope_backlinking_and_refund_linking_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        // 2025-03-21 10:00:00 +08:00 == 1742522400 UTC
        let rp_ts = 1_742_522_400_i64;
        let rp_env = RawMessageEnvelope {
            account_wxid: "wxid_owner".into(),
            source_device: "mac-1".into(),
            source_shard: "message_0.db".into(),
            source_local_id: 50,
            talker: "wxid_friend".into(),
            server_id: 9500,
            sort_seq: rp_ts * 1000,
            create_time: rp_ts + 5,
            local_type: (2001_i64 << 32) | 49_i64,
            sender: "wxid_owner".into(),
            direction: MessageDirection::Out,
            status: 3,
            raw_content: "<msg><appmsg><title>恭喜发财</title></appmsg></msg>".into(),
            packed_info_hex: None,
        };
        ev_store
            .append_events(&[NewEvidenceEvent {
                event_kind: EvidenceEventKind::WxMsg,
                natural_key: rp_env.evidence_natural_key(),
                source_device: Some("mac-1".into()),
                observed_at: rp_ts + 6,
                raw_payload: serde_json::to_vec(&rp_env).unwrap(),
            }])
            .unwrap();
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        let csv = concat!(
            "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n",
            "2025-03-21 10:00:00,微信红包（单发）,好友A,恭喜发财,支出,¥88.00,零钱,已存入对方零钱,420000880001\t,/\t,/\n",
            "2025-03-21 12:00:00,商户消费,山姆会员店,牛奶,支出,¥120.00,零钱,已全额退款,420000880002\t,/\t,/\n",
            "2025-03-21 13:00:00,商户消费-退款,山姆会员店,牛奶,收入,¥120.00,零钱,已全额退款,420000880003\t,/\t,/\n"
        );
        core_store
            .import_official_csv(&mut ev_store, "rp_refund.csv", csv.as_bytes())
            .unwrap();

        let all = core_store
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(all.rows.len(), 3);

        let rp_tx = all
            .rows
            .iter()
            .find(|r| r.title.as_deref() == Some("微信红包（单发）"))
            .unwrap();
        assert!(rp_tx.primary_message_id.is_some());

        let orig_tx = all
            .rows
            .iter()
            .find(|r| r.tx_kind == TxKind::Expense && r.merchant_normalized.as_deref() == Some("山姆会员店"))
            .unwrap();
        let refund_tx = all
            .rows
            .iter()
            .find(|r| r.tx_kind == TxKind::Refund)
            .unwrap();
        assert_eq!(refund_tx.linked_original_tx_id, Some(orig_tx.tx_id));
        // Net spend: 88.00 + 120.00 - 120.00 = 88.00 (8800 minor)
        assert_eq!(all.summary.net_spend_minor, 8800);
    }

    #[test]
    fn csv_before_xml_reconciles_identically_and_supports_merge_split_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let mut ev_store = EvidenceStore::open(&dir.path().join("evidence.db")).unwrap();
        let mut core_store = CoreStore::open(&dir.path().join("core.db"), "wxid_owner").unwrap();

        let purchase_ts = 1_742_020_200_i64; // 2025-03-15 14:30:00 +08:00
        let csv = concat!(
            "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n",
            "2025-03-15 14:30:00,商户消费,星巴克,拿铁,支出,¥33.00,招商银行储蓄卡(1234),支付成功,420000770001\t,/\t,/\n"
        );
        core_store
            .import_official_csv(&mut ev_store, "rev.csv", csv.as_bytes())
            .unwrap();

        // Now XML arrives AFTER CSV.
        let wxpay_xml = r#"<msg><appmsg><title>微信支付凭证</title><mmreader><template_detail><line_content>
            <topline><key><word>付款金额</word></key><value><word>¥33.00</word></value></topline>
            <lines>
                <line><key><word>收款方</word></key><value><word>星巴克</word></value></line>
                <line><key><word>优惠信息</word></key><value><word>已优惠¥5.00</word></value></line>
            </lines>
        </line_content></template_detail></mmreader></appmsg></msg>"#;
        ev_store
            .append_events(&[wxpay_msg_event(7002, purchase_ts + 3, wxpay_xml)])
            .unwrap();
        core_store.project_all_from_evidence(&ev_store, 100).unwrap();

        let res = core_store
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].reconciliation_status, "auto_matched");
        assert_eq!(res.rows[0].discount_minor, 500);
        assert_eq!(res.rows[0].gross_amount_minor, 3800);
        assert!(res.rows[0].primary_message_id.is_some());
        assert_eq!(res.rows[0].obs_keys.len(), 2);

        // Split one observation via UserOverride, then merge them back.
        let obs_a = res.rows[0].obs_keys[0].clone();
        let obs_b = res.rows[0].obs_keys[1].clone();
        core_store
            .apply_user_override(
                &mut ev_store,
                &UserOverrideEnvelope::SplitObservation {
                    obs_key: obs_b.clone(),
                },
            )
            .unwrap();
        assert_eq!(
            core_store
                .query_transactions(&LedgerFilter::default())
                .unwrap()
                .rows
                .len(),
            2
        );

        core_store
            .apply_user_override(
                &mut ev_store,
                &UserOverrideEnvelope::MergeObservations {
                    obs_keys: vec![obs_a, obs_b],
                },
            )
            .unwrap();
        let merged = core_store
            .query_transactions(&LedgerFilter::default())
            .unwrap();
        assert_eq!(merged.rows.len(), 1);
        assert_eq!(merged.rows[0].reconciliation_status, "verified");
        assert_eq!(merged.rows[0].discount_minor, 500);
    }
}
