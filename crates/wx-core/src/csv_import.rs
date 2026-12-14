use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::TxKind;
use crate::pay_xml::parse_currency_and_minor;

/// Parser version stamped on CSV-derived financial observations.
pub const CSV_PARSER_VERSION: &str = "wxcsv-v1";

/// Default timezone offset for official WeChat Pay billing CSVs (`+08:00`, Asia/Shanghai).
pub const WECHAT_CSV_TZ_OFFSET_SECS: i32 = 8 * 3600;

/// Error returned when parsing an official WeChat Pay billing CSV fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CsvParseError {
    InvalidUtf8(String),
    MissingHeader,
    InvalidRow { row_no: usize, reason: String },
}

impl fmt::Display for CsvParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8(msg) => write!(f, "invalid UTF-8 in CSV: {msg}"),
            Self::MissingHeader => {
                write!(f, "missing WeChat billing CSV header containing '交易时间' and '金额(元)'")
            }
            Self::InvalidRow { row_no, reason } => {
                write!(f, "invalid CSV row {row_no}: {reason}")
            }
        }
    }
}

impl std::error::Error for CsvParseError {}

/// Canonical envelope for a single row from a mobile-exported WeChat Pay billing CSV,
/// persisted in `evidence.db` as an `EvidenceEventKind::CsvRow` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CsvRowEnvelope {
    pub file_sha256: String,
    pub filename: String,
    pub row_no: usize,
    pub occurred_at: i64,
    pub source_tz_offset: i32,
    pub raw_time: String,
    pub tx_type: String,
    pub counterparty: String,
    pub item_desc: Option<String>,
    pub income_expense: String,
    pub tx_kind: TxKind,
    pub currency: String,
    pub amount_minor: i64,
    pub pay_method: Option<String>,
    pub status: String,
    pub external_tx_id: Option<String>,
    pub merchant_order_id: Option<String>,
    pub remark: Option<String>,
}

impl CsvRowEnvelope {
    /// Deterministic natural key for `evidence.db` deduplication (`csv:<file_sha256>:<row_no>`).
    pub fn evidence_natural_key(&self) -> String {
        format!("csv:{}:{}", self.file_sha256, self.row_no)
    }

    /// Stable observation key in `core.db`'s `financial_observations` table.
    pub fn obs_key(&self) -> String {
        format!("obs:csv:{}:{}", self.file_sha256, self.row_no)
    }
}

/// User-authored ledger correction persisted in `evidence.db` as `EvidenceEventKind::UserOverride`.
///
/// Every variant binds to stable natural anchors (`obs_key` or `dlq_id`) rather than ephemeral
/// `tx_id`s so overrides deterministically survive full `core.db` rebuilds and replays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum UserOverrideEnvelope {
    SetCategory {
        obs_key: String,
        category_id: Option<String>,
        tags: Vec<String>,
    },
    MergeObservations {
        obs_keys: Vec<String>,
    },
    SplitObservation {
        obs_key: String,
    },
    ResolveDlq {
        dlq_id: i64,
        status: String,
    },
}

impl UserOverrideEnvelope {
    /// Deterministic natural key for append-only `evidence.db` deduplication.
    pub fn evidence_natural_key(&self, observed_at: i64) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&observed_at.to_le_bytes());
        match self {
            Self::SetCategory {
                obs_key,
                category_id,
                tags,
            } => {
                hasher.update(b"set_category\0");
                hasher.update(obs_key.as_bytes());
                hasher.update(b"\0");
                if let Some(cat) = category_id {
                    hasher.update(cat.as_bytes());
                }
                for tag in tags {
                    hasher.update(b"\0");
                    hasher.update(tag.as_bytes());
                }
            }
            Self::MergeObservations { obs_keys } => {
                hasher.update(b"merge_observations\0");
                for key in obs_keys {
                    hasher.update(key.as_bytes());
                    hasher.update(b"\0");
                }
            }
            Self::SplitObservation { obs_key } => {
                hasher.update(b"split_observation\0");
                hasher.update(obs_key.as_bytes());
            }
            Self::ResolveDlq { dlq_id, status } => {
                hasher.update(b"resolve_dlq\0");
                hasher.update(&dlq_id.to_le_bytes());
                hasher.update(b"\0");
                hasher.update(status.as_bytes());
            }
        }
        format!("ovr:{}", &hasher.finalize().to_hex()[..24])
    }
}

/// Parse an official mobile-exported WeChat Pay billing CSV (`微信支付账单明细`).
///
/// Strips UTF-8 BOM, skips summary preamble lines until the header containing
/// `交易时间` and `金额(元)`, parses RFC-4180 quoted fields (including embedded commas
/// and newlines), strips trailing tabs/quotes from order IDs, converts `+08:00` timestamps
/// into UTC Unix seconds, and classifies each row's `TxKind`.
pub fn parse_wechat_billing_csv(
    file_sha256: &str,
    filename: &str,
    csv_bytes: &[u8],
) -> Result<Vec<CsvRowEnvelope>, CsvParseError> {
    let raw_text = std::str::from_utf8(csv_bytes)
        .map_err(|e| CsvParseError::InvalidUtf8(e.to_string()))?;
    let text = raw_text.strip_prefix('\u{FEFF}').unwrap_or(raw_text);

    let records = parse_rfc4180_records(text);

    let Some((header_idx, col_map)) = find_wechat_header(&records) else {
        return Err(CsvParseError::MissingHeader);
    };

    let mut out = Vec::new();
    for (offset, fields) in records.iter().skip(header_idx + 1).enumerate() {
        // 1-based data row index below the header row.
        let row_no = offset + 1;

        if fields.iter().all(|f| f.trim().is_empty()) {
            continue;
        }

        let raw_time = get_clean_field(fields, col_map.time);
        if raw_time.is_empty() {
            continue;
        }

        let occurred_at = parse_datetime_with_offset(&raw_time, WECHAT_CSV_TZ_OFFSET_SECS)
            .ok_or_else(|| CsvParseError::InvalidRow {
                row_no,
                reason: format!("unparseable timestamp '{raw_time}'"),
            })?;

        let raw_amount = get_clean_field(fields, col_map.amount);
        let (currency, amount_minor) = parse_currency_and_minor(&raw_amount).ok_or_else(|| {
            CsvParseError::InvalidRow {
                row_no,
                reason: format!("unparseable amount '{raw_amount}'"),
            }
        })?;

        let tx_type = get_clean_field(fields, col_map.tx_type);
        let counterparty = get_clean_field(fields, col_map.counterparty);
        let item_desc = get_optional_field(fields, col_map.item_desc);
        let income_expense = get_clean_field(fields, col_map.income_expense);
        let pay_method = get_optional_field(fields, col_map.pay_method);
        let status = get_clean_field(fields, col_map.status);
        let external_tx_id = get_order_id_field(fields, col_map.external_tx_id);
        let merchant_order_id = get_order_id_field(fields, col_map.merchant_order_id);
        let remark = get_optional_field(fields, col_map.remark);

        let tx_kind = classify_csv_tx_kind(
            &tx_type,
            &income_expense,
            &status,
            &counterparty,
            item_desc.as_deref().unwrap_or(""),
        );

        out.push(CsvRowEnvelope {
            file_sha256: file_sha256.to_string(),
            filename: filename.to_string(),
            row_no,
            occurred_at,
            source_tz_offset: WECHAT_CSV_TZ_OFFSET_SECS,
            raw_time,
            tx_type,
            counterparty,
            item_desc,
            income_expense,
            tx_kind,
            currency,
            amount_minor,
            pay_method,
            status,
            external_tx_id,
            merchant_order_id,
            remark,
        });
    }

    Ok(out)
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
    remark: Option<usize>,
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
        let mut remark = None;

        for (col_idx, raw_col) in row.iter().enumerate() {
            let col = raw_col.trim().trim_start_matches('\u{FEFF}');
            match col {
                "交易时间" => time = Some(col_idx),
                "交易类型" => tx_type = Some(col_idx),
                "交易对方" => counterparty = Some(col_idx),
                "商品" | "商品说明" => item_desc = Some(col_idx),
                "收/支" => income_expense = Some(col_idx),
                "金额(元)" | "金额（元）" => amount = Some(col_idx),
                "支付方式" => pay_method = Some(col_idx),
                "当前状态" => status = Some(col_idx),
                "交易单号" => external_tx_id = Some(col_idx),
                "商户单号" => merchant_order_id = Some(col_idx),
                "备注" => remark = Some(col_idx),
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
                    remark,
                },
            ));
        }
    }
    None
}

fn get_clean_field(fields: &[String], col: impl Into<Option<usize>>) -> String {
    col.into()
        .and_then(|i| fields.get(i))
        .map(|s| s.trim_matches(|c: char| c.is_whitespace() || c == '\t').to_string())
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
    let trimmed = raw.trim_matches(|c: char| {
        c.is_whitespace() || c == '\t' || c == '"' || c == '\''
    });
    if trimmed.is_empty() || trimmed == "/" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Classify a WeChat CSV row into its canonical `TxKind`.
pub fn classify_csv_tx_kind(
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

/// Parse RFC-4180 CSV text into rows of fields, preserving embedded commas,
/// escaped double-quotes (`""`), and embedded newlines inside quoted fields.
pub fn parse_rfc4180_records(input: &str) -> Vec<Vec<String>> {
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
/// (in seconds, e.g. `28800` for `+08:00`) into UTC Unix seconds.
pub fn parse_datetime_with_offset(raw: &str, tz_offset_secs: i32) -> Option<i64> {
    let trimmed = raw.trim();
    let (date_part, time_part) = trimmed.split_once(' ').or_else(|| trimmed.split_once('T'))?;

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

/// Pure-Rust civil date to Unix days (Howard Hinnant algorithm).
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Pure-Rust Unix days to civil date `(year, month, day)` (Howard Hinnant algorithm).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Format a UTC Unix timestamp as `YYYY-MM-DD` in the specified fixed timezone offset.
pub fn format_date_with_offset(unix_secs: i64, tz_offset_secs: i32) -> String {
    let local_secs = unix_secs.saturating_add(tz_offset_secs as i64);
    let days = local_secs.div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bom_preamble_quoted_commas_tab_padded_ids_and_classifications() {
        let csv = concat!(
            "\u{FEFF}微信支付账单明细,,,,,,,,\r\n",
            "微信昵称：[Tester],,,,,,,,\r\n",
            "起始时间：[2025-03-01 00:00:00] 终止时间：[2025-03-31 23:59:59],,,,,,,,\r\n",
            "----------------------微信支付账单明细列表--------------------,,,,,,,,\r\n",
            "交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\r\n",
            "2025-03-15 14:30:00,商户消费,\"Starbucks, Inc.\",\"Iced Latte, Grande\nExtra Shot\",支出,¥33.00,招商银行储蓄卡(1234),支付成功,4200002100202503150001\t,MCH202503150001\t,\"/\"\r\n",
            "2025-03-16 08:00:00,零钱提现,招商银行(1234),/,/,¥1000.00,零钱,已到账,1000050001202503160002\t,/\t,/\r\n",
            "2025-03-17 09:15:00,零钱通转入,零钱通,零钱通充值,/,¥500.00,招商银行储蓄卡(1234),支付成功,1000060001202503170003\t,/\t,/\r\n",
            "2025-03-18 12:00:00,商户消费-退款,\"Starbucks, Inc.\",Iced Latte,收入,¥33.00,招商银行储蓄卡(1234),已全额退款,4200002100202503180004\t,MCH202503150001\t,/\r\n",
            "2025-03-19 20:00:00,信用卡还款,招商银行信用卡,/,支出,¥2500.00,零钱,支付成功,4200002100202503190005\t,/\t,/\r\n"
        );

        let rows = parse_wechat_billing_csv("abc123", "bill.csv", csv.as_bytes()).unwrap();
        assert_eq!(rows.len(), 5);

        // Row 1: quoted commas + embedded newline + \t-padded order IDs + UTC+8 timestamp
        let r0 = &rows[0];
        assert_eq!(r0.row_no, 1);
        assert_eq!(r0.evidence_natural_key(), "csv:abc123:1");
        assert_eq!(r0.obs_key(), "obs:csv:abc123:1");
        assert_eq!(r0.counterparty, "Starbucks, Inc.");
        assert_eq!(r0.item_desc.as_deref(), Some("Iced Latte, Grande\nExtra Shot"));
        assert_eq!(r0.tx_kind, TxKind::Expense);
        assert_eq!(r0.currency, "CNY");
        assert_eq!(r0.amount_minor, 3300);
        assert_eq!(r0.external_tx_id.as_deref(), Some("4200002100202503150001"));
        assert_eq!(r0.merchant_order_id.as_deref(), Some("MCH202503150001"));
        assert_eq!(r0.remark, None);
        assert_eq!(r0.source_tz_offset, 28_800);
        // 2025-03-15 14:30:00 +08:00 == 2025-03-15 06:30:00 UTC == 1742020200
        assert_eq!(r0.occurred_at, 1_742_020_200);
        assert_eq!(format_date_with_offset(r0.occurred_at, r0.source_tz_offset), "2025-03-15");

        // Row 2: InternalTransfer (零钱提现)
        assert_eq!(rows[1].tx_kind, TxKind::InternalTransfer);
        assert_eq!(rows[1].amount_minor, 100_000);
        assert_eq!(rows[1].external_tx_id.as_deref(), Some("1000050001202503160002"));
        assert_eq!(rows[1].merchant_order_id, None);

        // Row 3: Investment (零钱通)
        assert_eq!(rows[2].tx_kind, TxKind::Investment);
        assert_eq!(rows[2].amount_minor, 50_000);

        // Row 4: Refund
        assert_eq!(rows[3].tx_kind, TxKind::Refund);
        assert_eq!(rows[3].amount_minor, 3300);

        // Row 5: Credit card repayment -> InternalTransfer even when marked 支出
        assert_eq!(rows[4].tx_kind, TxKind::InternalTransfer);
        assert_eq!(rows[4].amount_minor, 250_000);
    }

    #[test]
    fn utc8_timestamp_conversion_handles_epoch_leap_year_and_day_rollover() {
        // 1970-01-01 08:00:00 +08:00 == 0 UTC
        assert_eq!(parse_datetime_with_offset("1970-01-01 08:00:00", 28_800), Some(0));
        // 2024-02-29 00:30:00 +08:00 == 2024-02-28 16:30:00 UTC
        let ts = parse_datetime_with_offset("2024-02-29 00:30:00", 28_800).unwrap();
        assert_eq!(format_date_with_offset(ts, 0), "2024-02-28");
        assert_eq!(format_date_with_offset(ts, 28_800), "2024-02-29");
        // Non-leap year Feb 29 rejected
        assert_eq!(parse_datetime_with_offset("2025-02-29 12:00:00", 28_800), None);
    }

    #[test]
    fn user_override_natural_key_is_deterministic() {
        let ovr = UserOverrideEnvelope::SetCategory {
            obs_key: "obs:csv:abc:1".into(),
            category_id: Some("coffee".into()),
            tags: vec!["work".into(), "latte".into()],
        };
        let k1 = ovr.evidence_natural_key(1_742_020_200);
        let k2 = ovr.evidence_natural_key(1_742_020_200);
        let k3 = ovr.evidence_natural_key(1_742_020_201);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(k1.starts_with("ovr:"));
    }
}
