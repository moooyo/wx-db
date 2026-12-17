use super::*;

// ============================================================================

#[derive(Deserialize)]
pub(super) struct TransferParams {
    pub(super) kind: Option<String>,
    pub(super) direction: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
    pub(super) q: Option<String>,
    pub(super) cursor: Option<usize>,
    pub(super) limit: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct WebTransferRow {
    #[serde(flatten)]
    pub(super) transfer: crate::db::TransferRow,
    pub(super) amount_cents: Option<i64>,
    pub(super) currency: String,
    pub(super) room_title: Option<String>,
    pub(super) payer_name: Option<String>,
    pub(super) receiver_name: Option<String>,
    pub(super) payer_is_self: bool,
    pub(super) receiver_is_self: bool,
    pub(super) counterpart_name: Option<String>,
    pub(super) status_text: String,
    pub(super) direction: &'static str,
    pub(super) is_mine: bool,
}

pub(super) fn parse_amount_cents(amount: Option<&str>) -> (Option<i64>, String) {
    let Some(raw) = amount.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, "CNY".to_string());
    };
    let (currency, rest) = if let Some(s) = raw.strip_prefix('$') {
        ("USD", s)
    } else if let Some(s) = raw.strip_prefix("HK$") {
        ("HKD", s)
    } else if let Some(s) = raw.strip_prefix('¥').or_else(|| raw.strip_prefix('￥')) {
        ("CNY", s)
    } else {
        ("CNY", raw)
    };
    let clean: String = rest
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if clean.is_empty() {
        return (None, currency.to_string());
    }
    let cents = if let Some((whole, frac)) = clean.split_once('.') {
        let w = whole.parse::<i64>().ok();
        let f2 = match frac.len() {
            0 => Some(0i64),
            1 => frac.parse::<i64>().ok().map(|v| v * 10),
            _ => frac[..2].parse::<i64>().ok(),
        };
        match (w, f2) {
            (Some(wv), Some(fv)) => wv.checked_mul(100).and_then(|x| x.checked_add(fv)),
            _ => None,
        }
    } else {
        clean.parse::<i64>().ok().and_then(|w| w.checked_mul(100))
    };
    (cents, currency.to_string())
}

pub(super) async fn api_transfers(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<TransferParams>,
) -> Response {
    run_read(st, move |st, db| {
        let kind_filter = p.kind.as_deref().map(str::trim).and_then(|k| match k {
            "" | "all" => None,
            "red_packet" | "red_envelope" => Some("red_envelope"),
            other => Some(other),
        });
        let dir_filter = p
            .direction
            .as_deref()
            .map(str::trim)
            .filter(|s| matches!(*s, "in" | "out"));
        let q_low = p
            .q
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let offset = p.cursor.unwrap_or(0);
        let limit = p.limit.unwrap_or(100).clamp(1, 500);

        let res = (|| -> Result<serde_json::Value> {
            let entries = st.cached_transfers(db)?;
            let mut total = 0usize;
            let mut in_count = 0usize;
            let mut in_sum_cents = 0i64;
            let mut out_count = 0usize;
            let mut out_sum_cents = 0i64;
            let mut items: Vec<WebTransferRow> = Vec::with_capacity(limit);

            for e in entries.iter() {
                if e.direction == "other" {
                    continue;
                }
                if let Some(kf) = kind_filter {
                    if e.row.kind != kf {
                        continue;
                    }
                }
                let ts = e.row.begin_ts.unwrap_or(0);
                if let Some(a) = p.after {
                    if ts < a {
                        continue;
                    }
                }
                if let Some(b) = p.before {
                    if ts >= b {
                        continue;
                    }
                }
                if let Some(df) = dir_filter {
                    if e.direction != df {
                        continue;
                    }
                }
                if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
                    continue;
                }

                if e.direction == "in" {
                    in_count += 1;
                    in_sum_cents += e.amount_cents.unwrap_or(0);
                } else if e.direction == "out" {
                    out_count += 1;
                    out_sum_cents += e.amount_cents.unwrap_or(0);
                }

                if total >= offset && items.len() < limit {
                    items.push(WebTransferRow {
                        transfer: e.row.clone(),
                        amount_cents: e.amount_cents,
                        currency: e.currency.clone(),
                        room_title: e.room_title.clone(),
                        payer_name: e.payer_name.clone(),
                        receiver_name: e.receiver_name.clone(),
                        payer_is_self: e.payer_is_self,
                        receiver_is_self: e.receiver_is_self,
                        counterpart_name: e.counterpart_name.clone(),
                        status_text: e.status_text.clone(),
                        direction: e.direction,
                        is_mine: e.direction == "out",
                    });
                }
                total += 1;
            }

            let next_cursor = if offset + items.len() < total {
                Some((offset + items.len()).to_string())
            } else {
                None
            };
            Ok(serde_json::json!({
                "total": total,
                "items": items,
                "summary": {
                    "in_count": in_count,
                    "in_sum_cents": in_sum_cents,
                    "out_count": out_count,
                    "out_sum_cents": out_sum_cents,
                },
                "next_cursor": next_cursor,
            }))
        })();
        match res {
            Ok(v) => Json(v).into_response(),
            Err(e) => err_resp(e),
        }
    })
    .await
}

// ============================================================================
// Read-Only Ledger P2 (cached Report; CSV import is CLI-only)
// ============================================================================

pub(super) async fn api_ledger(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let statements = db.list_statements()?;
                let report = st.cached_ledger_report(db)?;
                Ok(serde_json::json!({
                    "enabled": true,
                    "report": report.as_ref(),
                    "statements": statements,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!({ "enabled": false })).into_response()
    }
}

#[derive(Deserialize)]
pub(super) struct LedgerQueryParams {
    pub(super) month: Option<String>,
    pub(super) currency: Option<String>,
    pub(super) q: Option<String>,
    pub(super) cursor: Option<usize>,
    pub(super) limit: Option<usize>,
}

pub(super) async fn api_ledger_summary(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerQueryParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let report = st.cached_ledger_report(db)?;
                let cached_tr = st.cached_transfers(db)?;
                let mut transfers_count: i64 = 0;
                let mut red_packets_count: i64 = 0;
                for e in cached_tr.iter() {
                    if e.row.kind == "red_envelope" {
                        red_packets_count += 1;
                    } else if e.row.kind == "transfer" && e.direction != "other" {
                        transfers_count += 1;
                    }
                }

                let mut months_set: BTreeSet<String> = BTreeSet::new();
                let mut currencies_set: BTreeSet<String> = BTreeSet::new();
                for s in &report.confirmed_settlements {
                    if let Some(m) = s.occurred_at.and_then(lexical::unix_secs_to_month_string) {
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

                let target_currency = p
                    .currency
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_uppercase)
                    .unwrap_or_else(|| currencies[0].clone());
                let target_month = p
                    .month
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all");

                let mut expense_minor = 0i64;
                let mut income_minor = 0i64;
                let mut refund_minor = 0i64;
                let mut scale = 2u8;
                let mut matched_count = 0usize;

                for s in &report.confirmed_settlements {
                    if s.amount.currency != target_currency {
                        continue;
                    }
                    if let Some(tm) = target_month {
                        if s.occurred_at
                            .and_then(lexical::unix_secs_to_month_string)
                            .as_deref()
                            != Some(tm)
                        {
                            continue;
                        }
                    }
                    scale = s.amount.scale;
                    matched_count += 1;
                    match s.tx_kind {
                        wx_ledger::TxKind::Expense => expense_minor += s.amount.minor,
                        wx_ledger::TxKind::Income => income_minor += s.amount.minor,
                        wx_ledger::TxKind::Refund => refund_minor += s.amount.minor,
                        _ => {}
                    }
                }

                Ok(serde_json::json!({
                    "enabled": true,
                    "currency": target_currency,
                    "scale": scale,
                    "month": target_month,
                    "months": months,
                    "currencies": currencies,
                    "expense_minor": expense_minor,
                    "income_minor": income_minor,
                    "refund_minor": refund_minor,
                    "net_expense_minor": expense_minor - refund_minor,
                    "matched_count": matched_count,
                    "counts": {
                        "entries": report.confirmed_settlements.len(),
                        "transfers": transfers_count,
                        "red_packets": red_packets_count,
                        "issues": report.issues.len()
                            + report.pending_refund_allocations.len()
                            + report.match_candidates.len()
                            + report.parse_issues.len(),
                    },
                    "balance_verified": report.balance_verified,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        Json(serde_json::json!({ "enabled": false })).into_response()
    }
}

pub(super) async fn api_ledger_entries(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerQueryParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<serde_json::Value> {
                let report = st.cached_ledger_report(db)?;
                let target_month = p
                    .month
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all");
                let target_currency = p
                    .currency
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "all")
                    .map(str::to_uppercase);
                let q_low = p
                    .q
                    .as_deref()
                    .map(|s| s.trim().to_lowercase())
                    .unwrap_or_default();

                let mut matched: Vec<&wx_ledger::Settlement> = report
                    .confirmed_settlements
                    .iter()
                    .filter(|s| {
                        if let Some(ref cur) = target_currency {
                            if &s.amount.currency != cur {
                                return false;
                            }
                        }
                        if let Some(tm) = target_month {
                            if s.occurred_at
                                .and_then(lexical::unix_secs_to_month_string)
                                .as_deref()
                                != Some(tm)
                            {
                                return false;
                            }
                        }
                        if !q_low.is_empty() {
                            let amt = wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale);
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

                let total = matched.len();
                let offset = p.cursor.unwrap_or(0);
                let limit = p.limit.unwrap_or(100).clamp(1, 500);
                let items: Vec<serde_json::Value> = matched
                    .into_iter()
                    .skip(offset)
                    .take(limit)
                    .map(|s| {
                        let source = s
                            .status_history
                            .first()
                            .map(|h| {
                                if h.authoritative_source {
                                    "statement"
                                } else {
                                    "wechat"
                                }
                            })
                            .unwrap_or("statement");
                        serde_json::json!({
                            "id": s.id,
                            "occurred_at": s.occurred_at,
                            "tx_kind": s.tx_kind,
                            "direction": s.direction,
                            "status": s.status,
                            "amount": s.amount,
                            "amount_formatted": wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale),
                            "counterparty": s.counterparty,
                            "category": s.category,
                            "tags": s.tags,
                            "source": source,
                            "raw_status": s.status_history.last().and_then(|h| h.raw_status.as_deref()),
                        })
                    })
                    .collect();
                let next_cursor = if offset + items.len() < total {
                    Some((offset + items.len()).to_string())
                } else {
                    None
                };
                Ok(serde_json::json!({
                    "total": total,
                    "items": items,
                    "next_cursor": next_cursor,
                }))
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        Json(serde_json::json!({ "total": 0, "items": [], "next_cursor": null })).into_response()
    }
}

pub(super) async fn api_ledger_issues(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| match st.cached_ledger_report(db) {
            Ok(report) => Json(serde_json::json!({
                "issues": report.issues,
                "pending_refunds": report.pending_refund_allocations,
                "match_candidates": report.match_candidates,
                "parse_issues": report.parse_issues,
            }))
            .into_response(),
            Err(e) => err_resp(e),
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!({
            "issues": [],
            "pending_refunds": [],
            "match_candidates": [],
            "parse_issues": [],
        }))
        .into_response()
    }
}

pub(super) async fn api_ledger_statements(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let res = (|| -> Result<Vec<serde_json::Value>> {
                let statements = db.list_statements()?;
                let report = st.cached_ledger_report(db)?;
                let controls: HashMap<&str, &wx_ledger::StatementControlReport> = report
                    .statement_controls
                    .iter()
                    .map(|c| (c.file_id.as_str(), c))
                    .collect();
                let out: Vec<serde_json::Value> = statements
                    .into_iter()
                    .map(|s| {
                        let ctrl = controls.get(s.blob_sha256.as_str()).copied();
                        serde_json::json!({
                            "id": s.id,
                            "blob_sha256": s.blob_sha256,
                            "source": s.source,
                            "period_start": s.period_start,
                            "period_end": s.period_end,
                            "filename": s.filename,
                            "imported_ms": s.imported_ms,
                            "note": s.note,
                            "control": ctrl,
                        })
                    })
                    .collect();
                Ok(out)
            })();
            match res {
                Ok(v) => Json(v).into_response(),
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = st;
        Json(serde_json::json!([])).into_response()
    }
}

#[derive(Deserialize)]
pub(super) struct LedgerExportParams {
    pub(super) format: Option<String>,
    pub(super) from: Option<i64>,
    pub(super) to: Option<i64>,
}

pub(super) async fn api_ledger_export(
    State(st): State<Arc<WebState>>,
    AxumQuery(p): AxumQuery<LedgerExportParams>,
) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| {
            let fmt = p.format.as_deref().unwrap_or("beancount");
            let res = (|| -> Result<(String, &'static str, &'static str)> {
                let cached = st.cached_ledger_report(db)?;
                let filtered_report: wx_ledger::Report;
                let report_ref: &wx_ledger::Report = if p.from.is_some() || p.to.is_some() {
                    let mut r = (*cached).clone();
                    let mut keep_ids = BTreeSet::new();
                    r.confirmed_settlements.retain(|s| {
                        let ok_from = p.from.is_none_or(|f| s.occurred_at.is_some_and(|ts| ts >= f));
                        let ok_to = p.to.is_none_or(|t| s.occurred_at.is_some_and(|ts| ts < t));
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
                    filtered_report = r;
                    &filtered_report
                } else {
                    cached.as_ref()
                };
                let mut buf: Vec<u8> = Vec::new();
                let (ct, fname) = match fmt {
                    "csv" => {
                        wx_ledger::export::write_csv(report_ref, &mut buf)?;
                        ("text/csv; charset=utf-8", "wx-db-ledger.csv")
                    }
                    _ => {
                        wx_ledger::export::write_beancount(report_ref, &mut buf)?;
                        ("text/plain; charset=utf-8", "wx-db-ledger.beancount")
                    }
                };
                let text = String::from_utf8(buf)?;
                Ok((text, ct, fname))
            })();
            match res {
                Ok((body, ct, fname)) => {
                    let mut resp = (StatusCode::OK, body).into_response();
                    if let Ok(v) = HeaderValue::from_str(ct) {
                        resp.headers_mut().insert(header::CONTENT_TYPE, v);
                    }
                    if let Ok(v) =
                        HeaderValue::from_str(&format!("attachment; filename=\"{fname}\""))
                    {
                        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
                    }
                    resp
                }
                Err(e) => err_resp(e),
            }
        })
        .await
    }
    #[cfg(not(feature = "ledger"))]
    {
        let _ = (&st, &p);
        (StatusCode::NOT_IMPLEMENTED, "ledger feature disabled").into_response()
    }
}

// ============================================================================
// Blobs & Owner Mutations (B-9)
