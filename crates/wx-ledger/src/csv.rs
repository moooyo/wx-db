//! Original WeChat Pay billing CSV statement parser (`微信支付账单明细`).
//!
//! Produces deterministic V2 [`Observation`] values with typed scoped identifiers,
//! preserved raw coordinates and values, strict currency precision checking, and
//! optional file-level preamble control totals.

use std::sync::OnceLock;

use anyhow::{anyhow, Result};
use regex::Regex;

use crate::ids::{deterministic_id, ScopedId};
use crate::model::{
    Direction, Observation, ObservationKind, ObservationStatus, ParseIssue, ParseIssueCode,
    SourceLocator, StatementControl, StatementControlBucket, TxKind,
};
use crate::money::{Money, MoneyError};

/// Parser version stamped on CSV-derived financial observations.
pub const PARSER_VERSION: &str = "wxcsv-v2";

/// Default timezone offset for official WeChat Pay billing CSVs (`+08:00`, Asia/Shanghai).
pub const WECHAT_CSV_TZ_OFFSET_SECS: i32 = 8 * 3600;

/// Provider namespace constant for WeChat Pay identifiers.
pub const WECHAT_PAY_PROVIDER: &str = "wechat_pay";

/// Parse an original WeChat Pay billing CSV (`微信支付账单明细`) into V2 [`Observation`] records.
///
/// Behavior:
/// - Rejects non-UTF-8 input or files missing the required header (`交易时间` and `金额(元)`/`金额（元）`).
/// - Strips UTF-8 BOM and parses RFC-4180 quoted fields (embedded commas, `""` escapes, newlines).
/// - Extracts optional preamble control totals (e.g. `共5笔记录`, `收入：...`, `支出：...`, `中性交易：...`).
/// - Emits one [`Observation`] per non-empty data row with deterministic `uid` derived from `(file_id, row_no)`.
/// - Retains unparseable rows (e.g. unsupported currency precision or invalid timestamps) visibly as
///   `ObservationStatus::Unparseable` with `parse_issue: Some(...)` and original raw strings intact,
///   never silently truncating or dropping them.
pub fn parse_statement(bytes: &[u8], file_id: &str) -> Result<Vec<Observation>> {
    if file_id.trim().is_empty() {
        return Err(anyhow!("file_id must not be empty"));
    }

    let raw_text = std::str::from_utf8(bytes)
        .map_err(|e| anyhow!("invalid UTF-8 in statement '{file_id}': {e}"))?;
    let text = raw_text.strip_prefix('\u{FEFF}').unwrap_or(raw_text);

    let records = parse_rfc4180_records(text);
    let Some((header_idx, col_map)) = find_wechat_header(&records) else {
        return Err(anyhow!(
            "missing WeChat billing CSV header containing '交易时间' and '金额(元)' in '{file_id}'"
        ));
    };

    let control = parse_preamble_control(&records[..header_idx], file_id);

    let mut observations = Vec::new();
    for (offset, fields) in records.iter().skip(header_idx + 1).enumerate() {
        let row_no = offset + 1;

        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }

        let raw_time = get_clean_field(fields, col_map.time);
        let raw_amount = get_clean_field(fields, col_map.amount);
        if raw_time.is_empty() && raw_amount.is_empty() {
            continue;
        }

        let tx_type = get_clean_field(fields, col_map.tx_type);
        let counterparty = get_clean_field(fields, col_map.counterparty);
        let item_desc = get_optional_field(fields, col_map.item_desc);
        let income_expense = get_clean_field(fields, col_map.income_expense);
        let pay_method = get_optional_field(fields, col_map.pay_method);
        let raw_status = get_clean_field(fields, col_map.status);
        let external_tx_id = get_order_id_field(fields, col_map.external_tx_id);
        let merchant_order_id = get_order_id_field(fields, col_map.merchant_order_id);
        let orig_tx_id = get_order_id_field(fields, col_map.original_tx_id);
        let orig_merchant_order_id = get_order_id_field(fields, col_map.original_merchant_order_id);
        let remark = get_optional_field(fields, col_map.remark);
        let row_currency = get_optional_field(fields, col_map.currency);
        let raw_discount = get_optional_field(fields, col_map.discount);
        let raw_fee = get_optional_field(fields, col_map.fee);

        let default_currency = row_currency.as_deref().unwrap_or("CNY");

        let mut identifiers = Vec::new();
        identifiers.push(ScopedId::row_locator(file_id, row_no));
        if let Some(ref pid) = external_tx_id {
            identifiers.push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, pid));
        }
        if let Some(ref mid) = merchant_order_id {
            identifiers.push(ScopedId::merchant_order_id(
                WECHAT_PAY_PROVIDER,
                &counterparty,
                mid,
            ));
        }
        if let Some(ref opid) = orig_tx_id {
            identifiers.push(ScopedId::original_payment_id(WECHAT_PAY_PROVIDER, opid));
        }
        if let Some(ref omid) = orig_merchant_order_id {
            identifiers.push(ScopedId::original_merchant_order_id(
                WECHAT_PAY_PROVIDER,
                &counterparty,
                omid,
            ));
        }

        let tx_kind = classify_csv_tx_kind(
            &tx_type,
            &income_expense,
            &raw_status,
            &counterparty,
            item_desc.as_deref().unwrap_or(""),
        );
        let direction = classify_direction(&income_expense, tx_kind);
        let uid = deterministic_id(
            "obs",
            "wx-db:ledger:v2:csv_row",
            &[file_id, &row_no.to_string()],
        );

        let mut parse_issue: Option<ParseIssue> = None;

        let occurred_at = match parse_datetime_with_offset(&raw_time, WECHAT_CSV_TZ_OFFSET_SECS) {
            Some(ts) => Some(ts),
            None => {
                parse_issue = Some(ParseIssue {
                    code: ParseIssueCode::InvalidTimestamp,
                    raw_value: raw_time.clone(),
                    message: format!("row {row_no}: unparseable timestamp '{raw_time}'"),
                });
                None
            }
        };

        let amount = match Money::parse_nonnegative(&raw_amount, default_currency) {
            Ok(money) => Some(money),
            Err(err) => {
                if parse_issue.is_none() {
                    parse_issue = Some(money_err_to_parse_issue(row_no, &raw_amount, &err));
                }
                None
            }
        };

        let discount = match raw_discount.as_deref() {
            Some(raw_d) => match Money::parse_nonnegative(raw_d, default_currency) {
                Ok(m) if m.minor > 0 => Some(m),
                Ok(_) => None,
                Err(err) => {
                    if parse_issue.is_none() {
                        parse_issue = Some(money_err_to_parse_issue(row_no, raw_d, &err));
                    }
                    None
                }
            },
            None => None,
        };

        let fee = match raw_fee.as_deref() {
            Some(raw_f) => match Money::parse_nonnegative(raw_f, default_currency) {
                Ok(m) if m.minor > 0 => Some(m),
                Ok(_) => None,
                Err(err) => {
                    if parse_issue.is_none() {
                        parse_issue = Some(money_err_to_parse_issue(row_no, raw_f, &err));
                    }
                    None
                }
            },
            None => None,
        };

        let status = if parse_issue.is_some() {
            ObservationStatus::Unparseable
        } else {
            classify_status(&raw_status)
        };

        let mut obs = Observation::financial(uid);
        obs.parser_version = PARSER_VERSION.to_string();
        obs.locator = Some(SourceLocator {
            file_id: file_id.to_string(),
            row_no,
        });
        obs.occurred_at = occurred_at;
        obs.source_tz_offset = WECHAT_CSV_TZ_OFFSET_SECS;
        obs.raw_time = Some(raw_time);
        obs.tx_kind = tx_kind;
        obs.direction = direction;
        obs.status = status;
        obs.raw_status = (!raw_status.is_empty()).then_some(raw_status);
        obs.amount = if parse_issue.is_some() { None } else { amount };
        obs.raw_amount = Some(raw_amount);
        obs.discount = discount;
        obs.fee = fee;
        obs.identifiers = identifiers;
        obs.counterparty =
            (!counterparty.is_empty() && counterparty != "/").then_some(counterparty);
        obs.description = item_desc.or_else(|| (!tx_type.is_empty()).then_some(tx_type));
        obs.pay_method = pay_method;
        obs.remark = remark;
        obs.authoritative_source = true;
        obs.parse_issue = parse_issue;
        obs.statement_control = control.clone();

        observations.push(obs);
    }

    // If a statement declared non-zero control totals but had zero data rows, preserve
    // the control metadata visibly so reconciliation reports the discrepancy.
    if observations.is_empty() {
        if let Some(ctrl) = control {
            if ctrl.declared_total_rows.unwrap_or(0) > 0 {
                let mut ctrl_obs = Observation::financial(deterministic_id(
                    "obs",
                    "wx-db:ledger:v2:csv_control",
                    &[file_id],
                ));
                ctrl_obs.kind = ObservationKind::StatementControl;
                ctrl_obs.parser_version = PARSER_VERSION.to_string();
                ctrl_obs.statement_control = Some(ctrl);
                observations.push(ctrl_obs);
            }
        }
    }

    Ok(observations)
}

fn money_err_to_parse_issue(row_no: usize, raw: &str, err: &MoneyError) -> ParseIssue {
    let code = match err {
        MoneyError::UnsupportedPrecision { .. } => ParseIssueCode::UnsupportedPrecision,
        MoneyError::UnknownCurrency { .. } => ParseIssueCode::UnknownCurrency,
        _ => ParseIssueCode::MalformedAmount,
    };
    ParseIssue {
        code,
        raw_value: raw.to_string(),
        message: format!("row {row_no}: {err}"),
    }
}

#[derive(Debug, Clone, Copy)]
struct HeaderColumns {
    time: usize,
    tx_type: Option<usize>,
    counterparty: Option<usize>,
    item_desc: Option<usize>,
    income_expense: Option<usize>,
    amount: usize,
    pay_method: Option<usize>,
    status: Option<usize>,
    external_tx_id: Option<usize>,
    merchant_order_id: Option<usize>,
    original_tx_id: Option<usize>,
    original_merchant_order_id: Option<usize>,
    remark: Option<usize>,
    currency: Option<usize>,
    discount: Option<usize>,
    fee: Option<usize>,
}

fn find_wechat_header(records: &[Vec<String>]) -> Option<(usize, HeaderColumns)> {
    for (idx, row) in records.iter().enumerate() {
        let mut time = None;
        let mut tx_type = None;
        let mut counterparty = None;
        let mut item_desc = None;
        let mut income_expense = None;
        let mut amount = None;
        let mut pay_method = None;
        let mut status = None;
        let mut external_tx_id = None;
        let mut merchant_order_id = None;
        let mut original_tx_id = None;
        let mut original_merchant_order_id = None;
        let mut remark = None;
        let mut currency = None;
        let mut discount = None;
        let mut fee = None;

        for (col_idx, raw_col) in row.iter().enumerate() {
            let col = raw_col.trim().trim_start_matches('\u{FEFF}');
            match col {
                "交易时间" => time = Some(col_idx),
                "交易类型" => tx_type = Some(col_idx),
                "交易对方" => counterparty = Some(col_idx),
                "商品" | "商品说明" => item_desc = Some(col_idx),
                "收/支" => income_expense = Some(col_idx),
                "金额(元)" | "金额（元）" | "金额" => amount = Some(col_idx),
                "支付方式" => pay_method = Some(col_idx),
                "当前状态" => status = Some(col_idx),
                "交易单号" => external_tx_id = Some(col_idx),
                "商户单号" => merchant_order_id = Some(col_idx),
                "原交易单号" => original_tx_id = Some(col_idx),
                "原商户单号" => original_merchant_order_id = Some(col_idx),
                "备注" => remark = Some(col_idx),
                "币种" => currency = Some(col_idx),
                "优惠" | "优惠金额" => discount = Some(col_idx),
                "手续费" => fee = Some(col_idx),
                _ => {}
            }
        }

        if let (Some(time), Some(amount)) = (time, amount) {
            return Some((
                idx,
                HeaderColumns {
                    time,
                    tx_type,
                    counterparty,
                    item_desc,
                    income_expense,
                    amount,
                    pay_method,
                    status,
                    external_tx_id,
                    merchant_order_id,
                    original_tx_id,
                    original_merchant_order_id,
                    remark,
                    currency,
                    discount,
                    fee,
                },
            ));
        }
    }
    None
}

struct PreambleRegexes {
    total: Regex,
    income: Regex,
    expense: Regex,
    neutral: Regex,
}

fn preamble_regexes() -> &'static PreambleRegexes {
    static REGEXES: OnceLock<PreambleRegexes> = OnceLock::new();
    REGEXES.get_or_init(|| PreambleRegexes {
        total: Regex::new(r"共\s*(\d+)\s*笔记录").expect("valid preamble total regex"),
        income: Regex::new(r"收入[：:]\s*(\d+)\s*笔\s*([^\s,，]+)")
            .expect("valid preamble income regex"),
        expense: Regex::new(r"支出[：:]\s*(\d+)\s*笔\s*([^\s,，]+)")
            .expect("valid preamble expense regex"),
        neutral: Regex::new(r"中性交易[：:]\s*(\d+)\s*笔\s*([^\s,，]+)")
            .expect("valid preamble neutral regex"),
    })
}

fn parse_preamble_control(preamble: &[Vec<String>], file_id: &str) -> Option<StatementControl> {
    if preamble.is_empty() {
        return None;
    }
    let res = preamble_regexes();
    let re_total = &res.total;
    let re_income = &res.income;
    let re_expense = &res.expense;
    let re_neutral = &res.neutral;

    let mut declared_total_rows = None;
    let mut declared_income = None;
    let mut declared_expense = None;
    let mut declared_neutral = None;

    for row in preamble {
        let joined = row.join(" ");
        if let Some(cap) = re_total.captures(&joined) {
            if let Ok(n) = cap[1].parse::<usize>() {
                declared_total_rows = Some(n);
            }
        }
        if let Some(cap) = re_income.captures(&joined) {
            if let (Ok(count), Ok(total)) = (
                cap[1].parse::<usize>(),
                Money::parse_nonnegative(&cap[2], "CNY"),
            ) {
                declared_income = Some(StatementControlBucket { count, total });
            }
        }
        if let Some(cap) = re_expense.captures(&joined) {
            if let (Ok(count), Ok(total)) = (
                cap[1].parse::<usize>(),
                Money::parse_nonnegative(&cap[2], "CNY"),
            ) {
                declared_expense = Some(StatementControlBucket { count, total });
            }
        }
        if let Some(cap) = re_neutral.captures(&joined) {
            if let (Ok(count), Ok(total)) = (
                cap[1].parse::<usize>(),
                Money::parse_nonnegative(&cap[2], "CNY"),
            ) {
                declared_neutral = Some(StatementControlBucket { count, total });
            }
        }
    }

    if declared_total_rows.is_some()
        || declared_income.is_some()
        || declared_expense.is_some()
        || declared_neutral.is_some()
    {
        Some(StatementControl {
            file_id: file_id.to_string(),
            declared_total_rows,
            declared_income,
            declared_expense,
            declared_neutral,
        })
    } else {
        None
    }
}

fn get_clean_field(fields: &[String], col: impl Into<Option<usize>>) -> String {
    col.into()
        .and_then(|i| fields.get(i))
        .map(|s| {
            s.trim_matches(|c: char| c.is_whitespace() || c == '\t')
                .to_string()
        })
        .unwrap_or_default()
}

fn get_optional_field(fields: &[String], col: Option<usize>) -> Option<String> {
    let v = get_clean_field(fields, col);
    if v.is_empty() || v == "/" {
        None
    } else {
        Some(v)
    }
}

fn get_order_id_field(fields: &[String], col: Option<usize>) -> Option<String> {
    let raw = col.and_then(|i| fields.get(i))?;
    let trimmed =
        raw.trim_matches(|c: char| c.is_whitespace() || c == '\t' || c == '"' || c == '\'');
    if trimmed.is_empty() || trimmed == "/" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn classify_csv_tx_kind(
    tx_type: &str,
    income_expense: &str,
    status: &str,
    counterparty: &str,
    item_desc: &str,
) -> TxKind {
    if tx_type.contains("零钱通")
        || tx_type.contains("理财")
        || counterparty.contains("零钱通")
        || counterparty.contains("理财通")
    {
        return TxKind::Investment;
    }

    if tx_type.contains("提现")
        || tx_type.contains("充值")
        || tx_type.contains("信用卡还款")
        || tx_type.contains("零钱提现")
        || item_desc.contains("零钱提现")
    {
        return TxKind::InternalTransfer;
    }

    if tx_type.contains("冲正") || tx_type.contains("撤销") {
        return TxKind::Reversal;
    }

    if tx_type.contains("退款")
        || tx_type.contains("退回")
        || (income_expense == "收入" && (status.contains("退款") || status.contains("退回")))
    {
        return TxKind::Refund;
    }

    match income_expense {
        "收入" => TxKind::Income,
        "支出" => TxKind::Expense,
        _ => TxKind::InternalTransfer,
    }
}

fn classify_direction(income_expense: &str, tx_kind: TxKind) -> Direction {
    match income_expense {
        "支出" => Direction::Outflow,
        "收入" => Direction::Inflow,
        "/" | "" | "不计收支" | "中性交易" => Direction::Neutral,
        _ => match tx_kind {
            TxKind::Expense => Direction::Outflow,
            TxKind::Income | TxKind::Refund | TxKind::Reversal => Direction::Inflow,
            TxKind::InternalTransfer | TxKind::Investment => Direction::Neutral,
        },
    }
}

fn classify_status(raw_status: &str) -> ObservationStatus {
    let s = raw_status.trim();
    if s.is_empty() {
        return ObservationStatus::Unconfirmed;
    }

    if s.contains("失败")
        || s.contains("取消")
        || s.contains("关闭")
        || s.contains("未支付")
        || s.contains("已撤销")
        || s.contains("拒绝")
    {
        return ObservationStatus::Failed;
    }

    if s.contains("处理中")
        || s.contains("待确认")
        || s.contains("待收款")
        || s.contains("等待")
        || s.contains("进行中")
        || s.contains("退款中")
        || s.contains("审核中")
    {
        return ObservationStatus::Pending;
    }

    if s.contains("支付成功")
        || s.contains("已收钱")
        || s.contains("对方已收钱")
        || s.contains("已转账")
        || s.contains("已到账")
        || s.contains("已存入零钱")
        || s.contains("已全额退款")
        || s.contains("已退款")
        || s.contains("退款成功")
        || s.contains("已退回")
        || s.contains("入账成功")
        || s.contains("交易成功")
        || s.contains("已确认")
        || s.contains("充值成功")
        || s.contains("提现成功")
        || s.contains("还款成功")
    {
        return ObservationStatus::Confirmed;
    }

    // Never silently promote an unrecognized status to Confirmed.
    ObservationStatus::Unconfirmed
}

/// Parse RFC-4180 CSV text into rows of fields, preserving embedded commas,
/// escaped double-quotes (`""`), and embedded newlines inside quoted fields.
pub(crate) fn parse_rfc4180_records(input: &str) -> Vec<Vec<String>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else {
            match ch {
                '"' if field.is_empty() => {
                    in_quotes = true;
                }
                ',' => {
                    row.push(std::mem::take(&mut field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                }
                other => {
                    field.push(other);
                }
            }
        }
    }

    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        records.push(row);
    }

    records
}

/// Parse `YYYY-MM-DD HH:MM:SS` (or `YYYY/M/D H:MM:SS`) in the given fixed UTC offset
/// (in seconds, e.g. `28_800` for `+08:00`) into UTC Unix seconds.
pub fn parse_datetime_with_offset(raw: &str, tz_offset_secs: i32) -> Option<i64> {
    let trimmed = raw.trim();
    let (date_part, time_part) = trimmed
        .split_once(' ')
        .or_else(|| trimmed.split_once('T'))?;

    let mut date_iter = date_part.split(['-', '/']);
    let year: i64 = date_iter.next()?.parse().ok()?;
    let month: u32 = date_iter.next()?.parse().ok()?;
    let day: u32 = date_iter.next()?.parse().ok()?;
    if date_iter.next().is_some() {
        return None;
    }

    let mut time_iter = time_part.split(':');
    let hour: u32 = time_iter.next()?.parse().ok()?;
    let minute: u32 = time_iter.next()?.parse().ok()?;
    let second: u32 = match time_iter.next() {
        Some(s) => s.parse().ok()?,
        None => 0,
    };
    if time_iter.next().is_some() {
        return None;
    }

    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let local_secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3_600 + (minute as i64) * 60 + (second as i64))?;
    local_secs.checked_sub(tz_offset_secs as i64)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}
