use super::*;

// ============================================================================

#[derive(Deserialize)]
pub(super) struct TransferParams {
    pub(super) kind: Option<String>,
    pub(super) direction: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
    pub(super) tz: Option<i32>,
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

impl CachedTransferEntry {
    pub(super) fn to_web_row(&self) -> WebTransferRow {
        WebTransferRow {
            transfer: self.row.clone(),
            amount_cents: self.amount_cents,
            currency: self.currency.clone(),
            room_title: self.room_title.clone(),
            payer_name: self.payer_name.clone(),
            receiver_name: self.receiver_name.clone(),
            payer_is_self: self.payer_is_self,
            receiver_is_self: self.receiver_is_self,
            counterpart_name: self.counterpart_name.clone(),
            status_text: self.status_text.clone(),
            direction: self.direction,
            is_mine: self.direction == "out",
        }
    }
}

#[cfg(feature = "ledger")]
pub(super) fn parse_amount_cents(amount: Option<&str>) -> (Option<i64>, String) {
    let Some(raw) = amount.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, "CNY".to_string());
    };
    match wx_ledger::money::parse_money(raw) {
        Ok(m) => {
            let cents = match m.scale {
                2 => Some(m.minor),
                0 => m.minor.checked_mul(100),
                1 => m.minor.checked_mul(10),
                s => 10_i64.checked_pow((s - 2) as u32).map(|div| m.minor / div),
            };
            (cents, m.currency)
        }
        Err(_) => (None, "CNY".to_string()),
    }
}

#[cfg(not(feature = "ledger"))]
pub(super) fn parse_amount_cents(amount: Option<&str>) -> (Option<i64>, String) {
    let Some(raw) = amount.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, "CNY".to_string());
    };
    let (currency, rest) = if let Some(s) = raw.strip_prefix("HK$") {
        ("HKD", s)
    } else if let Some(s) = raw.strip_prefix('$') {
        ("USD", s)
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
            #[derive(Default, Serialize)]
            struct CurrencySummary {
                in_count: usize,
                in_sum_cents: i64,
                out_count: usize,
                out_sum_cents: i64,
                settled_in_sum_cents: i64,
                settled_out_sum_cents: i64,
            }

            #[derive(Default, Serialize)]
            struct TransferMonthSummary {
                in_count: usize,
                out_count: usize,
                total_count: usize,
                in_sum_cents: i64,
                out_sum_cents: i64,
                settled_sum_cents: i64,
            }

            let tz_secs = (p.tz.unwrap_or(0).clamp(-840, 840) as i64) * 60;
            let ts_to_month = |ts: i64| -> Option<String> {
                crate::lexical::unix_secs_to_month_string(ts.saturating_add(tz_secs))
            };

            let entries = st.cached_transfers(db)?;
            let mut total = 0usize;
            let mut in_count = 0usize;
            let mut out_count = 0usize;
            let mut unsettled_count = 0usize;
            let mut expired_count = 0usize;
            let mut by_currency: std::collections::BTreeMap<String, CurrencySummary> =
                std::collections::BTreeMap::new();
            let mut by_month: std::collections::BTreeMap<String, TransferMonthSummary> =
                std::collections::BTreeMap::new();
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
                if let Some(df) = dir_filter {
                    if e.direction != df {
                        continue;
                    }
                }
                if !q_low.is_empty() && !e.search_haystack.contains(&q_low) {
                    continue;
                }
                let ts = e.row.begin_ts.unwrap_or(0);
                let is_settled = if e.row.kind == "red_envelope" {
                    matches!(e.row.status_code, Some(2) | Some(3))
                } else {
                    matches!(e.row.status_code, Some(3) | None | Some(0))
                };
                if ts > 0 {
                    if let Some(ym) = ts_to_month(ts) {
                        let mb = by_month.entry(ym).or_default();
                        mb.total_count += 1;
                        let cents = e.amount_cents.unwrap_or(0);
                        if e.direction == "in" {
                            mb.in_count += 1;
                            mb.in_sum_cents += cents;
                        } else if e.direction == "out" {
                            mb.out_count += 1;
                            mb.out_sum_cents += cents;
                        }
                        if is_settled {
                            mb.settled_sum_cents += cents;
                        }
                    }
                }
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

                if e.row.kind == "red_envelope" {
                    if e.row.status_code == Some(4) {
                        expired_count += 1;
                    }
                } else if e.row.status_code == Some(1) {
                    unsettled_count += 1;
                } else if e.row.status_code == Some(5) {
                    expired_count += 1;
                }

                if e.direction == "in" {
                    in_count += 1;
                    let bucket = by_currency.entry(e.currency.clone()).or_default();
                    bucket.in_count += 1;
                    let c = e.amount_cents.unwrap_or(0);
                    bucket.in_sum_cents += c;
                    if is_settled {
                        bucket.settled_in_sum_cents += c;
                    }
                } else if e.direction == "out" {
                    out_count += 1;
                    let bucket = by_currency.entry(e.currency.clone()).or_default();
                    bucket.out_count += 1;
                    let c = e.amount_cents.unwrap_or(0);
                    bucket.out_sum_cents += c;
                    if is_settled {
                        bucket.settled_out_sum_cents += c;
                    }
                }

                if total >= offset && items.len() < limit {
                    items.push(e.to_web_row());
                }
                total += 1;
            }

            let cny = by_currency.get("CNY");
            let in_sum_cents = cny.map_or(0, |b| b.in_sum_cents);
            let out_sum_cents = cny.map_or(0, |b| b.out_sum_cents);
            let settled_in_sum_cents = cny.map_or(0, |b| b.settled_in_sum_cents);
            let settled_out_sum_cents = cny.map_or(0, |b| b.settled_out_sum_cents);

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
                    "settled_in_sum_cents": settled_in_sum_cents,
                    "settled_out_sum_cents": settled_out_sum_cents,
                    "unsettled_count": unsettled_count,
                    "expired_count": expired_count,
                    "by_currency": by_currency,
                    "by_month": by_month,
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
#[cfg_attr(not(feature = "ledger"), allow(dead_code))]
pub(super) struct LedgerQueryParams {
    pub(super) month: Option<String>,
    pub(super) currency: Option<String>,
    pub(super) q: Option<String>,
    pub(super) after: Option<i64>,
    pub(super) before: Option<i64>,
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
                    if e.direction == "other" {
                        continue;
                    }
                    if e.row.kind == "red_envelope" {
                        red_packets_count += 1;
                    } else if e.row.kind == "transfer" {
                        transfers_count += 1;
                    }
                }

                let summary = report.period_summary_in_range(
                    p.month.as_deref(),
                    p.currency.as_deref(),
                    p.after,
                    p.before,
                );

                Ok(serde_json::json!({
                    "enabled": true,
                    "currency": summary.currency,
                    "scale": summary.scale,
                    "month": summary.month,
                    "months": summary.months,
                    "currencies": summary.currencies,
                    "expense_minor": summary.expense_minor,
                    "income_minor": summary.income_minor,
                    "refund_minor": summary.refund_minor,
                    "net_expense_minor": summary.net_expense_minor,
                    "matched_count": summary.matched_count,
                    "by_month": summary.by_month,
                    "counts": {
                        "entries": summary.total_confirmed,
                        "transfers": transfers_count,
                        "red_packets": red_packets_count,
                        "issues": summary.issue_count,
                    },
                    "balance_verified": summary.balance_verified,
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
                let matched = report.filter_settlements_in_range(
                    p.month.as_deref(),
                    p.currency.as_deref(),
                    p.q.as_deref(),
                    p.after,
                    p.before,
                );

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
                let month_facets = if offset == 0 {
                    let mut mf: std::collections::BTreeMap<String, usize> =
                        std::collections::BTreeMap::new();
                    let all_for_q = report.filter_settlements_in_range(
                        None,
                        p.currency.as_deref(),
                        p.q.as_deref(),
                        None,
                        None,
                    );
                    for s in all_for_q {
                        if let Some(ts) = s.occurred_at {
                            if let Some(m) =
                                wx_ledger::unix_secs_to_month_with_offset(ts, s.source_tz_offset)
                            {
                                *mf.entry(m).or_default() += 1;
                            }
                        }
                    }
                    mf
                } else {
                    Default::default()
                };
                Ok(serde_json::json!({
                    "total": total,
                    "items": items,
                    "month_facets": month_facets,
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
        Json(serde_json::json!({ "total": 0, "items": [], "month_facets": {}, "next_cursor": null })).into_response()
    }
}

pub(super) async fn api_ledger_issues(State(st): State<Arc<WebState>>) -> Response {
    #[cfg(feature = "ledger")]
    {
        run_read(st, move |st, db| match st.cached_ledger_report(db) {
            Ok(report) => {
                let by_id: HashMap<&str, &wx_ledger::Settlement> = report
                    .confirmed_settlements
                    .iter()
                    .map(|s| (s.id.as_str(), s))
                    .collect();
                let entry_ref_json = |s: &wx_ledger::Settlement| {
                    let month = s.occurred_at.and_then(|ts| {
                        wx_ledger::unix_secs_to_month_with_offset(ts, s.source_tz_offset)
                    });
                    serde_json::json!({
                        "entry_id": s.id,
                        "occurred_at": s.occurred_at,
                        "month": month,
                        "counterparty": s.counterparty,
                        "amount_formatted": wx_ledger::format_minor_amount(s.amount.minor, s.amount.scale),
                        "currency": s.amount.currency,
                    })
                };
                let issues: Vec<serde_json::Value> = report
                    .issues
                    .iter()
                    .map(|iss| {
                        let mut v = serde_json::to_value(iss).unwrap_or_default();
                        if let Some(s) = iss
                            .settlement_ids
                            .iter()
                            .find_map(|id| by_id.get(id.as_str()).copied())
                        {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("entry_ref".to_string(), entry_ref_json(s));
                            }
                        }
                        v
                    })
                    .collect();
                let pending_refunds: Vec<serde_json::Value> = report
                    .pending_refund_allocations
                    .iter()
                    .map(|pr| {
                        let mut v = serde_json::to_value(pr).unwrap_or_default();
                        if let Some(s) = by_id.get(pr.refund_settlement_id.as_str()).copied() {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("entry_ref".to_string(), entry_ref_json(s));
                            }
                        }
                        v
                    })
                    .collect();
                let match_candidates: Vec<serde_json::Value> = report
                    .match_candidates
                    .iter()
                    .map(|mc| {
                        let mut v = serde_json::to_value(mc).unwrap_or_default();
                        if let Some(s) = by_id
                            .get(mc.right_settlement_id.as_str())
                            .or_else(|| by_id.get(mc.left_settlement_id.as_str()))
                            .copied()
                        {
                            if let Some(obj) = v.as_object_mut() {
                                obj.insert("entry_ref".to_string(), entry_ref_json(s));
                            }
                        }
                        v
                    })
                    .collect();
                Json(serde_json::json!({
                    "issues": issues,
                    "pending_refunds": pending_refunds,
                    "match_candidates": match_candidates,
                    "parse_issues": report.parse_issues,
                }))
                .into_response()
            }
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
#[cfg_attr(not(feature = "ledger"), allow(dead_code))]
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
                    filtered_report = cached.slice_time_range(p.from, p.to);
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

#[cfg(test)]
mod tests {
    use super::parse_amount_cents;

    #[test]
    fn parse_amount_cents_handles_currencies_and_empty_inputs() {
        assert_eq!(parse_amount_cents(None), (None, "CNY".to_string()));
        assert_eq!(parse_amount_cents(Some("  ")), (None, "CNY".to_string()));
        assert_eq!(parse_amount_cents(Some("¥86.00")), (Some(8600), "CNY".to_string()));
        assert_eq!(parse_amount_cents(Some("￥1,234.5")), (Some(123_450), "CNY".to_string()));
        assert_eq!(parse_amount_cents(Some("$12.34")), (Some(1234), "USD".to_string()));
        assert_eq!(parse_amount_cents(Some("HK$50.00")), (Some(5000), "HKD".to_string()));
        assert_eq!(parse_amount_cents(Some("100")), (Some(10_000), "CNY".to_string()));
    }
}
