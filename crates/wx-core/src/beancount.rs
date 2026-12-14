use serde::{Deserialize, Serialize};

use crate::csv_import::format_date_with_offset;
use crate::model::TxKind;

/// A single double-entry leg exported to Beancount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportPosting {
    pub account_name: String,
    pub amount_minor: i64,
    pub currency: String,
}

/// Canonical ledger transaction row prepared for Beancount or normalized CSV export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerExportRow {
    pub tx_id: i64,
    pub occurred_at: i64,
    pub source_tz_offset: i32,
    pub tx_kind: TxKind,
    pub currency: String,
    pub gross_amount_minor: i64,
    pub net_amount_minor: i64,
    pub discount_minor: i64,
    pub merchant_normalized: Option<String>,
    pub pay_method: Option<String>,
    pub title: Option<String>,
    pub item_desc: Option<String>,
    pub category_id: Option<String>,
    pub tags: Vec<String>,
    pub reconciliation_status: String,
    pub primary_message_id: Option<i64>,
    pub postings: Vec<ExportPosting>,
}

/// Number of minor-unit decimal places for ISO-4217 currency codes.
pub fn currency_decimals(currency: &str) -> u32 {
    match currency.to_ascii_uppercase().as_str() {
        "JPY" | "KRW" => 0,
        _ => 2,
    }
}

/// Format an integer minor-unit amount according to ISO-4217 decimal places.
pub fn format_minor_amount(amount_minor: i64, currency: &str) -> String {
    let sign = if amount_minor < 0 { "-" } else { "" };
    let abs = amount_minor.unsigned_abs();
    let decimals = currency_decimals(currency);
    if decimals == 0 {
        format!("{sign}{abs}")
    } else {
        let scale = 10_u64.pow(decimals);
        let whole = abs / scale;
        let frac = abs % scale;
        format!("{sign}{whole}.{frac:0width$}", width = decimals as usize)
    }
}

/// Export ledger rows as a valid double-entry Beancount journal.
///
/// Uses `row.postings` directly when populated (e.g. split bank +
/// `Income:Coupons:WeChatInstantDiscount` postings); otherwise synthesizes a
/// balanced double-entry posting set from the transaction fields.
pub fn export_beancount(rows: &[LedgerExportRow]) -> String {
    let mut out = String::new();
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let date = format_date_with_offset(row.occurred_at, row.source_tz_offset);
        let flag = if row.reconciliation_status == "needs_review" {
            '!'
        } else {
            '*'
        };
        let payee = escape_beancount_str(row.merchant_normalized.as_deref().unwrap_or("WeChat"));
        let narration_raw = row
            .item_desc
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| row.title.as_deref().filter(|s| !s.is_empty()))
            .unwrap_or(row.tx_kind.as_str());
        let narration = escape_beancount_str(narration_raw);

        out.push_str(&format!("{date} {flag} \"{payee}\" \"{narration}\""));
        for tag in &row.tags {
            let clean = sanitize_beancount_tag(tag);
            if !clean.is_empty() {
                out.push_str(" #");
                out.push_str(&clean);
            }
        }
        out.push('\n');

        out.push_str(&format!("  tx_id: \"{}\"\n", row.tx_id));
        out.push_str(&format!(
            "  reconciliation: \"{}\"\n",
            escape_beancount_str(&row.reconciliation_status)
        ));
        if let Some(msg_id) = row.primary_message_id {
            out.push_str(&format!("  message_id: \"{msg_id}\"\n"));
        }

        let postings = if !row.postings.is_empty() {
            row.postings.clone()
        } else {
            synthesize_default_postings(row)
        };

        for p in &postings {
            let amt = format_minor_amount(p.amount_minor, &p.currency);
            out.push_str(&format!(
                "  {}  {} {}\n",
                p.account_name,
                amt,
                p.currency.to_ascii_uppercase()
            ));
        }
    }
    out
}

/// Export ledger rows as normalized RFC-4180 CSV.
pub fn export_normalized_csv(rows: &[LedgerExportRow]) -> String {
    let mut out = String::from(
        "tx_id,date,occurred_at,tx_kind,currency,gross_amount,net_amount,discount_amount,merchant,pay_method,category,tags,title,item_desc,reconciliation_status,primary_message_id\n",
    );

    for row in rows {
        let date = format_date_with_offset(row.occurred_at, row.source_tz_offset);
        let gross = format_minor_amount(row.gross_amount_minor, &row.currency);
        let net = format_minor_amount(row.net_amount_minor, &row.currency);
        let discount = format_minor_amount(row.discount_minor, &row.currency);
        let tags = row.tags.join(";");
        let msg_id = row
            .primary_message_id
            .map(|id| id.to_string())
            .unwrap_or_default();

        let cols = [
            row.tx_id.to_string(),
            date,
            row.occurred_at.to_string(),
            row.tx_kind.as_str().to_string(),
            row.currency.to_ascii_uppercase(),
            gross,
            net,
            discount,
            row.merchant_normalized.clone().unwrap_or_default(),
            row.pay_method.clone().unwrap_or_default(),
            row.category_id.clone().unwrap_or_default(),
            tags,
            row.title.clone().unwrap_or_default(),
            row.item_desc.clone().unwrap_or_default(),
            row.reconciliation_status.clone(),
            msg_id,
        ];

        for (i, col) in cols.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&escape_csv_field(col));
        }
        out.push('\n');
    }

    out
}

fn synthesize_default_postings(row: &LedgerExportRow) -> Vec<ExportPosting> {
    let currency = row.currency.to_ascii_uppercase();
    let asset = default_asset_account(row.pay_method.as_deref());
    let category_seg = row
        .category_id
        .as_deref()
        .map(to_account_segment)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Uncategorized".to_string());

    match row.tx_kind {
        TxKind::Expense => {
            let expense_account = format!("Expenses:{category_seg}");
            if row.discount_minor > 0 {
                let gross = row.net_amount_minor.saturating_add(row.discount_minor);
                vec![
                    ExportPosting {
                        account_name: expense_account,
                        amount_minor: gross,
                        currency: currency.clone(),
                    },
                    ExportPosting {
                        account_name: "Income:Coupons:WeChatInstantDiscount".to_string(),
                        amount_minor: -row.discount_minor,
                        currency: currency.clone(),
                    },
                    ExportPosting {
                        account_name: asset,
                        amount_minor: -row.net_amount_minor,
                        currency,
                    },
                ]
            } else {
                vec![
                    ExportPosting {
                        account_name: expense_account,
                        amount_minor: row.net_amount_minor,
                        currency: currency.clone(),
                    },
                    ExportPosting {
                        account_name: asset,
                        amount_minor: -row.net_amount_minor,
                        currency,
                    },
                ]
            }
        }
        TxKind::Income => vec![
            ExportPosting {
                account_name: asset,
                amount_minor: row.net_amount_minor,
                currency: currency.clone(),
            },
            ExportPosting {
                account_name: format!("Income:{category_seg}"),
                amount_minor: -row.net_amount_minor,
                currency,
            },
        ],
        TxKind::Refund => vec![
            ExportPosting {
                account_name: asset,
                amount_minor: row.net_amount_minor,
                currency: currency.clone(),
            },
            ExportPosting {
                account_name: format!("Expenses:{category_seg}"),
                amount_minor: -row.net_amount_minor,
                currency,
            },
        ],
        TxKind::InternalTransfer => vec![
            ExportPosting {
                account_name: "Assets:WeChat:InternalTransfer".to_string(),
                amount_minor: row.net_amount_minor,
                currency: currency.clone(),
            },
            ExportPosting {
                account_name: asset,
                amount_minor: -row.net_amount_minor,
                currency,
            },
        ],
        TxKind::Investment => vec![
            ExportPosting {
                account_name: "Assets:Investments:WeChat".to_string(),
                amount_minor: row.net_amount_minor,
                currency: currency.clone(),
            },
            ExportPosting {
                account_name: asset,
                amount_minor: -row.net_amount_minor,
                currency,
            },
        ],
    }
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
    let mut out = String::new();
    let mut capitalize_next = true;
    for ch in raw.chars() {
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
    if out.is_empty() || !out.chars().next().unwrap().is_ascii_uppercase() {
        "Uncategorized".to_string()
    } else {
        out
    }
}

fn escape_beancount_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn sanitize_beancount_tag(tag: &str) -> String {
    tag.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
        .collect()
}

fn escape_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        let escaped = field.replace('"', "\"\"");
        format!("\"{escaped}\"")
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_iso4217_minor_units_for_two_and_zero_decimal_currencies() {
        assert_eq!(format_minor_amount(3300, "CNY"), "33.00");
        assert_eq!(format_minor_amount(-50, "CNY"), "-0.50");
        assert_eq!(format_minor_amount(0, "USD"), "0.00");
        assert_eq!(format_minor_amount(1500, "JPY"), "1500");
        assert_eq!(format_minor_amount(-25000, "KRW"), "-25000");
    }

    #[test]
    fn exports_beancount_with_bank_and_instant_discount_coupon_split() {
        let rows = vec![
            LedgerExportRow {
                tx_id: 42,
                occurred_at: 1_742_020_200, // 2025-03-15 14:30:00 +08:00
                source_tz_offset: 28_800,
                tx_kind: TxKind::Expense,
                currency: "CNY".into(),
                gross_amount_minor: 3800,
                net_amount_minor: 3300,
                discount_minor: 500,
                merchant_normalized: Some("Starbucks \"Reserve\"".into()),
                pay_method: Some("招商银行储蓄卡(1234)".into()),
                title: Some("微信支付凭证".into()),
                item_desc: Some("Iced Latte".into()),
                category_id: Some("coffee".into()),
                tags: vec!["work".into(), "coupon".into()],
                reconciliation_status: "auto_matched".into(),
                primary_message_id: Some(7),
                postings: vec![
                    ExportPosting {
                        account_name: "Expenses:Food:Coffee".into(),
                        amount_minor: 3800,
                        currency: "CNY".into(),
                    },
                    ExportPosting {
                        account_name: "Income:Coupons:WeChatInstantDiscount".into(),
                        amount_minor: -500,
                        currency: "CNY".into(),
                    },
                    ExportPosting {
                        account_name: "Assets:Bank:CMB".into(),
                        amount_minor: -3300,
                        currency: "CNY".into(),
                    },
                ],
            },
            LedgerExportRow {
                tx_id: 43,
                occurred_at: 1_742_106_600,
                source_tz_offset: 28_800,
                tx_kind: TxKind::Expense,
                currency: "JPY".into(),
                gross_amount_minor: 1200,
                net_amount_minor: 1200,
                discount_minor: 0,
                merchant_normalized: Some("Tokyo Ramen".into()),
                pay_method: Some("零钱".into()),
                title: Some("商户消费".into()),
                item_desc: None,
                category_id: Some("food".into()),
                tags: vec![],
                reconciliation_status: "needs_review".into(),
                primary_message_id: None,
                postings: vec![],
            },
        ];

        let journal = export_beancount(&rows);
        assert!(journal.contains("2025-03-15 * \"Starbucks \\\"Reserve\\\"\" \"Iced Latte\" #work #coupon"));
        assert!(journal.contains("  Expenses:Food:Coffee  38.00 CNY"));
        assert!(journal.contains("  Income:Coupons:WeChatInstantDiscount  -5.00 CNY"));
        assert!(journal.contains("  Assets:Bank:CMB  -33.00 CNY"));
        assert!(journal.contains("2025-03-16 ! \"Tokyo Ramen\" \"商户消费\""));
        assert!(journal.contains("  Expenses:Food  1200 JPY"));
        assert!(journal.contains("  Assets:WeChat:Wallet  -1200 JPY"));

        // Double-entry balance verification on split row
        let sum: i64 = rows[0].postings.iter().map(|p| p.amount_minor).sum();
        assert_eq!(sum, 0);
    }

    #[test]
    fn exports_rfc4180_normalized_csv() {
        let rows = vec![LedgerExportRow {
            tx_id: 1,
            occurred_at: 1_742_020_200,
            source_tz_offset: 28_800,
            tx_kind: TxKind::Expense,
            currency: "CNY".into(),
            gross_amount_minor: 3800,
            net_amount_minor: 3300,
            discount_minor: 500,
            merchant_normalized: Some("Starbucks, \"Main\"".into()),
            pay_method: Some("招商银行".into()),
            title: Some("商户消费".into()),
            item_desc: Some("Latte, Grande".into()),
            category_id: Some("coffee".into()),
            tags: vec!["work".into(), "morning".into()],
            reconciliation_status: "auto_matched".into(),
            primary_message_id: Some(9),
            postings: vec![],
        }];

        let csv = export_normalized_csv(&rows);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("tx_id,date,occurred_at,tx_kind,currency,"));
        assert!(lines[1].contains("38.00,33.00,5.00"));
        assert!(lines[1].contains("\"Starbucks, \"\"Main\"\"\""));
        assert!(lines[1].contains("\"Latte, Grande\""));
        assert!(lines[1].contains("work;morning"));
        assert!(lines[1].ends_with(",auto_matched,9"));
    }
}
