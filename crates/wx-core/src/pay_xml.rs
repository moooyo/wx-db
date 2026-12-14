use std::collections::BTreeMap;

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};

use crate::model::TxKind;

/// Version string stamped on every financial observation and DLQ entry.
pub const PAY_PARSER_VERSION: &str = "wxpay-v1";

/// Normalized financial observation ready to persist into `financial_observations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentObservationDraft {
    pub parser_version: String,
    pub tx_kind: TxKind,
    pub currency: String,
    pub gross_amount_minor: i64,
    pub net_amount_minor: i64,
    pub discount_minor: i64,
    pub external_tx_id: Option<String>,
    pub counterparty: Option<String>,
    pub pay_method: Option<String>,
    pub title: String,
    pub item_desc: Option<String>,
    pub pay_sub_type: Option<i32>,
    pub all_fields: BTreeMap<String, String>,
}

/// Failure record routed to `unparsed_notifications` (DLQ) so no payment signal is silently dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnparsedPaymentDetail {
    pub parser_version: String,
    pub failure_reason: String,
    pub unknown_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedPaymentOutcome {
    Parsed(PaymentObservationDraft),
    Unparsed(UnparsedPaymentDetail),
}

/// Sanitize stray unescaped `&` characters frequently found in WeChat merchant names.
pub fn sanitize_wechat_xml(raw_xml: &str) -> String {
    let bytes = raw_xml.as_bytes();
    let mut out = String::with_capacity(raw_xml.len() + 16);
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'&' {
            let rest = &raw_xml[i..];
            let is_entity = rest.starts_with("&amp;")
                || rest.starts_with("&lt;")
                || rest.starts_with("&gt;")
                || rest.starts_with("&quot;")
                || rest.starts_with("&apos;")
                || is_numeric_entity(rest);
            if is_entity {
                out.push('&');
            } else {
                out.push_str("&amp;");
            }
            i += 1;
        } else {
            let ch = raw_xml[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

fn is_numeric_entity(s: &str) -> bool {
    let Some(after_hash) = s.strip_prefix("&#") else {
        return false;
    };
    let Some(semi) = after_hash.find(';') else {
        return false;
    };
    if semi == 0 || semi > 8 {
        return false;
    }
    let body = &after_hash[..semi];
    if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit())
    } else {
        body.chars().all(|c| c.is_ascii_digit())
    }
}

/// Parse a WeChat Pay notification XML (from `gh_3dfda90e39d6` or `notifymessage`).
pub fn parse_wxpay_notification_xml(raw_xml: &str) -> ParsedPaymentOutcome {
    let sanitized = sanitize_wechat_xml(raw_xml);
    let mut reader = Reader::from_str(&sanitized);
    reader.config_mut().trim_text(true);

    let mut path: Vec<String> = Vec::new();
    let mut title = String::new();
    let mut des = String::new();
    let mut topline_key = String::new();
    let mut topline_val = String::new();
    let mut cur_line_key = String::new();
    let mut cur_line_val = String::new();
    let mut fields = BTreeMap::<String, String>::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "line" {
                    cur_line_key.clear();
                    cur_line_val.clear();
                }
                path.push(name);
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).into_owned();
                if name == "line" && !cur_line_key.is_empty() {
                    fields.insert(cur_line_key.trim().to_string(), cur_line_val.trim().to_string());
                }
                path.pop();
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().unwrap_or_default().into_owned();
                capture_text(
                    &path,
                    &text,
                    &mut title,
                    &mut des,
                    &mut topline_key,
                    &mut topline_val,
                    &mut cur_line_key,
                    &mut cur_line_val,
                );
            }
            Ok(Event::CData(e)) => {
                let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                capture_text(
                    &path,
                    &text,
                    &mut title,
                    &mut des,
                    &mut topline_key,
                    &mut topline_val,
                    &mut cur_line_key,
                    &mut cur_line_val,
                );
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return ParsedPaymentOutcome::Unparsed(UnparsedPaymentDetail {
                    parser_version: PAY_PARSER_VERSION.to_string(),
                    failure_reason: format!("xml_parse_error: {err}"),
                    unknown_keys: Vec::new(),
                });
            }
            _ => {}
        }
        buf.clear();
    }

    if !topline_key.is_empty() && !topline_val.is_empty() {
        fields.insert(topline_key.trim().to_string(), topline_val.trim().to_string());
    }

    // Fallback: parse Key：Value lines from <appmsg><des> when <line_content> is absent.
    if fields.is_empty() && !des.is_empty() {
        for line in des.lines() {
            if let Some((k, v)) = line.split_once('：').or_else(|| line.split_once(':')) {
                let k = k.trim();
                let v = v.trim();
                if !k.is_empty() && !v.is_empty() {
                    fields.insert(k.to_string(), v.to_string());
                }
            }
        }
    }

    if title.is_empty() {
        return ParsedPaymentOutcome::Unparsed(UnparsedPaymentDetail {
            parser_version: PAY_PARSER_VERSION.to_string(),
            failure_reason: "missing <appmsg><title>".to_string(),
            unknown_keys: fields.keys().cloned().collect(),
        });
    }

    let amount_str = (!topline_val.is_empty())
        .then_some(topline_val.as_str())
        .or_else(|| first_field(&fields, &["付款金额", "退款金额", "收款金额", "扣费金额", "提现金额", "金额"]));

    let Some((currency, headline_minor)) = amount_str.and_then(parse_currency_and_minor) else {
        return ParsedPaymentOutcome::Unparsed(UnparsedPaymentDetail {
            parser_version: PAY_PARSER_VERSION.to_string(),
            failure_reason: format!("missing or unparseable amount for title '{title}'"),
            unknown_keys: fields.keys().cloned().collect(),
        });
    };

    let discount_minor = first_field(&fields, &["优惠信息", "立减优惠", "已优惠", "立减金"])
        .and_then(extract_discount_minor)
        .unwrap_or(0);

    let tx_kind = classify_tx_kind(&title, &fields);
    let counterparty = first_field(
        &fields,
        &["收款方", "商户名称", "扣费项目", "退款商户", "收款商户", "付款方", "对方账户"],
    )
    .map(str::to_string);
    let pay_method = first_field(&fields, &["付款方式", "支付方式", "扣费方式", "退款方式", "退回方式"])
        .map(str::to_string);
    let item_desc = first_field(&fields, &["商品详情", "商品说明", "备注", "扣费内容"])
        .map(str::to_string);
    let external_tx_id = first_field(&fields, &["交易单号", "商户单号", "订单号"]).map(str::to_string);

    // Headline amount in WeChat Pay vouchers is typically actual paid (net) when discount is listed separately.
    let net_amount_minor = headline_minor;
    let gross_amount_minor = headline_minor.saturating_add(discount_minor);

    ParsedPaymentOutcome::Parsed(PaymentObservationDraft {
        parser_version: PAY_PARSER_VERSION.to_string(),
        tx_kind,
        currency,
        gross_amount_minor,
        net_amount_minor,
        discount_minor,
        external_tx_id,
        counterparty,
        pay_method,
        title,
        item_desc,
        pay_sub_type: None,
        all_fields: fields,
    })
}

/// Parse a P2P transfer XML (`msg_type=49, sub_type=2000`) extracting `<wcpayinfo>`.
pub fn parse_transfer_xml(raw_xml: &str, is_outgoing: bool) -> ParsedPaymentOutcome {
    let sanitized = sanitize_wechat_xml(raw_xml);
    let mut reader = Reader::from_str(&sanitized);
    reader.config_mut().trim_text(true);

    let mut path: Vec<String> = Vec::new();
    let mut transfer_id = String::new();
    let mut fee_desc = String::new();
    let mut pay_memo = String::new();
    let mut pay_sub_type_str = String::new();
    let mut title = String::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                path.push(String::from_utf8_lossy(e.name().as_ref()).into_owned());
            }
            Ok(Event::End(_)) => {
                path.pop();
            }
            Ok(Event::Text(e)) => {
                let text = e.unescape().unwrap_or_default().into_owned();
                capture_transfer_text(
                    &path,
                    &text,
                    &mut title,
                    &mut transfer_id,
                    &mut fee_desc,
                    &mut pay_memo,
                    &mut pay_sub_type_str,
                );
            }
            Ok(Event::CData(e)) => {
                let text = String::from_utf8_lossy(e.as_ref()).into_owned();
                capture_transfer_text(
                    &path,
                    &text,
                    &mut title,
                    &mut transfer_id,
                    &mut fee_desc,
                    &mut pay_memo,
                    &mut pay_sub_type_str,
                );
            }
            Ok(Event::Eof) => break,
            Err(err) => {
                return ParsedPaymentOutcome::Unparsed(UnparsedPaymentDetail {
                    parser_version: PAY_PARSER_VERSION.to_string(),
                    failure_reason: format!("transfer_xml_parse_error: {err}"),
                    unknown_keys: Vec::new(),
                });
            }
            _ => {}
        }
        buf.clear();
    }

    let Some((currency, amount_minor)) = parse_currency_and_minor(&fee_desc) else {
        return ParsedPaymentOutcome::Unparsed(UnparsedPaymentDetail {
            parser_version: PAY_PARSER_VERSION.to_string(),
            failure_reason: "missing or unparseable <feedesc> in transfer XML".to_string(),
            unknown_keys: Vec::new(),
        });
    };

    let pay_sub_type = pay_sub_type_str.trim().parse::<i32>().ok();
    let tx_kind = match pay_sub_type {
        Some(4) | Some(5) => TxKind::Refund,
        _ if is_outgoing => TxKind::Expense,
        _ => TxKind::Income,
    };

    let mut all_fields = BTreeMap::new();
    if !fee_desc.is_empty() {
        all_fields.insert("feedesc".to_string(), fee_desc);
    }
    if !pay_memo.is_empty() {
        all_fields.insert("pay_memo".to_string(), pay_memo.clone());
    }
    if let Some(st) = pay_sub_type {
        all_fields.insert("paysubtype".to_string(), st.to_string());
    }

    ParsedPaymentOutcome::Parsed(PaymentObservationDraft {
        parser_version: PAY_PARSER_VERSION.to_string(),
        tx_kind,
        currency,
        gross_amount_minor: amount_minor,
        net_amount_minor: amount_minor,
        discount_minor: 0,
        external_tx_id: (!transfer_id.is_empty()).then(|| format!("transfer:{transfer_id}")),
        counterparty: None,
        pay_method: Some("微信转账".to_string()),
        title: if title.is_empty() { "微信转账".to_string() } else { title },
        item_desc: (!pay_memo.is_empty()).then_some(pay_memo),
        pay_sub_type,
        all_fields,
    })
}

#[allow(clippy::too_many_arguments)]
fn capture_text(
    path: &[String],
    text: &str,
    title: &mut String,
    des: &mut String,
    topline_key: &mut String,
    topline_val: &mut String,
    cur_line_key: &mut String,
    cur_line_val: &mut String,
) {
    if text.is_empty() {
        return;
    }
    if ends_with(path, &["appmsg", "title"]) {
        title.push_str(text);
    } else if ends_with(path, &["appmsg", "des"]) {
        des.push_str(text);
    } else if ends_with(path, &["topline", "key", "word"]) {
        topline_key.push_str(text);
    } else if ends_with(path, &["topline", "value", "word"]) {
        topline_val.push_str(text);
    } else if ends_with(path, &["line", "key", "word"]) {
        cur_line_key.push_str(text);
    } else if ends_with(path, &["line", "value", "word"]) {
        cur_line_val.push_str(text);
    }
}

fn capture_transfer_text(
    path: &[String],
    text: &str,
    title: &mut String,
    transfer_id: &mut String,
    fee_desc: &mut String,
    pay_memo: &mut String,
    pay_sub_type: &mut String,
) {
    if text.is_empty() {
        return;
    }
    if ends_with(path, &["appmsg", "title"]) {
        title.push_str(text);
    } else if ends_with(path, &["wcpayinfo", "transferid"]) {
        transfer_id.push_str(text);
    } else if ends_with(path, &["wcpayinfo", "feedesc"]) {
        fee_desc.push_str(text);
    } else if ends_with(path, &["wcpayinfo", "pay_memo"]) {
        pay_memo.push_str(text);
    } else if ends_with(path, &["wcpayinfo", "paysubtype"]) {
        pay_sub_type.push_str(text);
    }
}

fn ends_with(path: &[String], suffix: &[&str]) -> bool {
    if path.len() < suffix.len() {
        return false;
    }
    let start = path.len() - suffix.len();
    path[start..].iter().zip(suffix).all(|(a, b)| a == b)
}

fn first_field<'a>(fields: &'a BTreeMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(val) = fields.get(*key) {
            if !val.is_empty() {
                return Some(val.as_str());
            }
        }
    }
    None
}

fn classify_tx_kind(title: &str, fields: &BTreeMap<String, String>) -> TxKind {
    if title.contains("退款") || title.contains("退回") {
        TxKind::Refund
    } else if title.contains("零钱通") || title.contains("理财") {
        TxKind::Investment
    } else if title.contains("提现")
        || title.contains("充值")
        || title.contains("信用卡还款")
        || fields.get("当前状态").is_some_and(|s| s.contains("提现"))
    {
        TxKind::InternalTransfer
    } else if title.contains("收款") || title.contains("到账") || title.contains("入账") {
        TxKind::Income
    } else {
        TxKind::Expense
    }
}

/// Parse currency symbol/code and integer minor units from strings like `￥32.50`, `¥1,200.00`, `USD 12.99`, `JPY 1500`.
pub fn parse_currency_and_minor(raw: &str) -> Option<(String, i64)> {
    let trimmed = raw.trim();
    let (currency, decimals) = if trimmed.contains("USD") || trimmed.starts_with('$') {
        ("USD", 2)
    } else if trimmed.contains("HKD") || trimmed.starts_with("HK$") {
        ("HKD", 2)
    } else if trimmed.contains("EUR") || trimmed.starts_with('€') {
        ("EUR", 2)
    } else if trimmed.contains("JPY") {
        ("JPY", 0)
    } else {
        ("CNY", 2)
    };

    let num_token = extract_first_number(trimmed)?;
    let minor = decimal_str_to_minor(&num_token, decimals)?;
    Some((currency.to_string(), minor))
}

fn extract_discount_minor(raw: &str) -> Option<i64> {
    let num = extract_first_number(raw)?;
    decimal_str_to_minor(&num, 2)
}

fn extract_first_number(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut seen_digit = false;
    let mut seen_dot = false;

    for ch in s.chars() {
        if ch.is_ascii_digit() {
            seen_digit = true;
            out.push(ch);
        } else if ch == ',' && seen_digit {
            continue;
        } else if ch == '.' && seen_digit && !seen_dot {
            seen_dot = true;
            out.push(ch);
        } else if seen_digit {
            break;
        }
    }

    seen_digit.then_some(out)
}

fn decimal_str_to_minor(num: &str, decimals: usize) -> Option<i64> {
    let (whole_s, frac_s) = match num.split_once('.') {
        Some((w, f)) => (w, f),
        None => (num, ""),
    };
    let whole: i64 = whole_s.parse().ok()?;
    if decimals == 0 {
        return Some(whole);
    }
    let scale = 10_i64.pow(decimals as u32);
    let mut frac_padded = String::with_capacity(decimals);
    for ch in frac_s.chars().take(decimals) {
        frac_padded.push(ch);
    }
    while frac_padded.len() < decimals {
        frac_padded.push('0');
    }
    let frac: i64 = frac_padded.parse().ok()?;
    whole.checked_mul(scale)?.checked_add(frac)
}
