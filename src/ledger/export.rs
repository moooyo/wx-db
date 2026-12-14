//! Checked owner-local accounting exports (RFC-4180 CSV and Beancount) for V2 [`super::Report`].
//!
//! Design invariants:
//! - **Exact integer money formatting:** never uses floating-point arithmetic; validates ISO-4217
//!   currency codes and decimal scales before emitting any output.
//! - **No silent drops:** every confirmed settlement (for CSV) and every journal entry (for
//!   Beancount) is either exported completely or causes an explicit error with zero partial output.
//! - **Checked balance:** Beancount export independently verifies per-currency posting balance and
//!   Beancount syntax constraints, failing with clear diagnostics on unsupported inputs.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Result};

use super::model::{
    Direction, JournalEntry, RefundAllocation, Report, Settlement, SettlementStatus,
};
use super::money::{format_minor_amount, Money};

/// RFC-4180 CSV column headers emitted by [`write_csv`].
pub const CSV_HEADERS: &[&str] = &[
    "settlement_id",
    "journal_entry_id",
    "occurred_at",
    "occurred_at_unix",
    "tx_kind",
    "direction",
    "currency",
    "amount",
    "amount_minor",
    "discount",
    "fee",
    "fx_target_currency",
    "fx_target_amount",
    "fx_rate",
    "counterparty",
    "description",
    "pay_method",
    "category",
    "tags",
    "remark",
    "identifiers",
    "refund_links",
    "observation_uids",
    "revision_uids",
];

/// Export all confirmed settlements from `report` as strictly quoted RFC-4180 CSV.
///
/// Behavior:
/// - Exports only `report.confirmed_settlements` (never mixes in non-confirmed settlements).
/// - Emits stable replay-safe IDs, exact currency amounts, scoped identifiers, provenance UIDs,
///   linked journal entry IDs, and bidirectional purchase/refund allocation links.
/// - Encloses every field in double quotes with `""` escaping and CRLF (`\r\n`) record endings.
/// - Validates all rows before writing to `out`, so errors never produce partial output.
pub fn write_csv(report: &super::Report, mut out: impl std::io::Write) -> anyhow::Result<()> {
    let mut confirmed: Vec<&Settlement> = report.confirmed_settlements.iter().collect();
    confirmed.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));

    let je_by_settlement = index_journal_entries_by_settlement(&report.journal_entries);
    let refund_links = index_refund_links(&report.refund_allocations)?;

    let mut buf = String::new();
    write_csv_record(&mut buf, CSV_HEADERS.iter().copied());

    for s in confirmed {
        if s.status != SettlementStatus::Confirmed {
            bail!(
                "cannot export settlement '{}' to CSV: expected confirmed status, found {:?}",
                s.id,
                s.status
            );
        }
        validate_canonical_money(&s.amount, &format!("settlement '{}' amount", s.id))?;
        if let Some(ref discount) = s.discount {
            validate_canonical_money(discount, &format!("settlement '{}' discount", s.id))?;
            if !discount.is_compatible(&s.amount) {
                bail!(
                    "settlement '{}' discount currency {} does not match settlement currency {}",
                    s.id,
                    discount.currency,
                    s.amount.currency
                );
            }
        }
        if let Some(ref fee) = s.fee {
            validate_canonical_money(fee, &format!("settlement '{}' fee", s.id))?;
            if !fee.is_compatible(&s.amount) {
                bail!(
                    "settlement '{}' fee currency {} does not match settlement currency {}",
                    s.id,
                    fee.currency,
                    s.amount.currency
                );
            }
        }
        if let Some(ref fx) = s.fx_leg {
            validate_canonical_money(
                &fx.target_amount,
                &format!("settlement '{}' fx target amount", s.id),
            )?;
        }

        let occurred_at_iso = match s.occurred_at {
            Some(ts) => format_iso8601(ts, s.source_tz_offset)
                .map_err(|e| anyhow!("settlement '{}' timestamp error: {e}", s.id))?,
            None => String::new(),
        };
        let occurred_at_unix = s.occurred_at.map(|ts| ts.to_string()).unwrap_or_default();

        let journal_entry_id = je_by_settlement
            .get(s.id.as_str())
            .map(|ids| ids.join(";"))
            .unwrap_or_default();

        let amount_str = format_minor_amount(s.amount.minor, s.amount.scale);
        let amount_minor_str = s.amount.minor.to_string();
        let discount_str = s
            .discount
            .as_ref()
            .map(|m| format_minor_amount(m.minor, m.scale))
            .unwrap_or_default();
        let fee_str = s
            .fee
            .as_ref()
            .map(|m| format_minor_amount(m.minor, m.scale))
            .unwrap_or_default();
        let (fx_target_currency, fx_target_amount, fx_rate) = match &s.fx_leg {
            Some(fx) => (
                fx.target_amount.currency.as_str(),
                format_minor_amount(fx.target_amount.minor, fx.target_amount.scale),
                fx.rate.as_str(),
            ),
            None => ("", String::new(), ""),
        };

        let tags = join_sorted_unique(&s.tags);
        let identifiers = format_identifiers(s);
        let links = refund_links
            .get(s.id.as_str())
            .map(|v| v.join(";"))
            .unwrap_or_default();
        let obs_uids = join_sorted_unique(&s.supporting_observation_uids);
        let rev_uids = join_sorted_unique(&s.applied_revision_uids);

        let fields: [&str; 24] = [
            s.id.as_str(),
            journal_entry_id.as_str(),
            occurred_at_iso.as_str(),
            occurred_at_unix.as_str(),
            s.tx_kind.as_str(),
            direction_str(s.direction),
            s.amount.currency.as_str(),
            amount_str.as_str(),
            amount_minor_str.as_str(),
            discount_str.as_str(),
            fee_str.as_str(),
            fx_target_currency,
            fx_target_amount.as_str(),
            fx_rate,
            s.counterparty.as_deref().unwrap_or(""),
            s.description.as_deref().unwrap_or(""),
            s.pay_method.as_deref().unwrap_or(""),
            s.category.as_deref().unwrap_or(""),
            tags.as_str(),
            s.remark.as_deref().unwrap_or(""),
            identifiers.as_str(),
            links.as_str(),
            obs_uids.as_str(),
            rev_uids.as_str(),
        ];
        write_csv_record(&mut buf, fields);
    }

    out.write_all(buf.as_bytes())?;
    Ok(())
}

/// Export all balanced double-entry journal entries from `report` in Beancount format.
///
/// Behavior:
/// - Requires `report.balance_verified` and independently re-verifies that every journal entry and
///   every currency summary balances to exact zero.
/// - Never silently drops any journal entry or confirmed settlement: fails with a clear error if
///   any entry is missing a date, has fewer than two postings, uses an unsupported account name or
///   currency, contains unsupported control characters, references a non-confirmed settlement, or
///   leaves a confirmed settlement without a journal entry.
/// - Emits deterministic `open` directives at each account's earliest usage date, followed by
///   escaped transaction directives with exact integer-derived decimal amounts and provenance
///   metadata.
/// - Buffers the entire document before writing to `out`, so errors never produce partial output.
pub fn write_beancount(report: &super::Report, mut out: impl std::io::Write) -> anyhow::Result<()> {
    verify_report_balance(report)?;

    let confirmed_by_id: BTreeMap<&str, &Settlement> = report
        .confirmed_settlements
        .iter()
        .map(|s| (s.id.as_str(), s))
        .collect();
    let non_confirmed_ids: BTreeSet<&str> = report
        .non_confirmed_settlements
        .iter()
        .map(|s| s.id.as_str())
        .collect();

    for s in &report.confirmed_settlements {
        if s.status != SettlementStatus::Confirmed {
            bail!(
                "cannot export report to Beancount: settlement '{}' in confirmed_settlements has status {:?}",
                s.id,
                s.status
            );
        }
    }

    let je_by_settlement = index_journal_entries_by_settlement(&report.journal_entries);
    for s in &report.confirmed_settlements {
        if !je_by_settlement.contains_key(s.id.as_str()) {
            bail!(
                "cannot export report to Beancount: confirmed settlement '{}' has no corresponding journal entry",
                s.id
            );
        }
    }

    let refund_links = index_refund_links(&report.refund_allocations)?;

    let mut entries: Vec<&JournalEntry> = report.journal_entries.iter().collect();
    entries.sort_by(|a, b| (a.occurred_at, &a.id).cmp(&(b.occurred_at, &b.id)));

    struct RenderedEntry {
        block: String,
    }

    let mut account_open_dates: BTreeMap<&str, String> = BTreeMap::new();
    let mut rendered_entries: Vec<RenderedEntry> = Vec::with_capacity(entries.len());

    for je in entries {
        if let Some(ref sid) = je.settlement_id {
            if non_confirmed_ids.contains(sid.as_str()) {
                bail!(
                    "journal entry '{}' references non-confirmed settlement '{}'",
                    je.id,
                    sid
                );
            }
        }

        let Some(occurred_at) = je.occurred_at else {
            bail!(
                "journal entry '{}' is missing occurred_at timestamp required for Beancount date",
                je.id
            );
        };
        let date = format_beancount_date(occurred_at, je.source_tz_offset)
            .map_err(|e| anyhow!("journal entry '{}' date error: {e}", je.id))?;
        let occurred_at_iso = format_iso8601(occurred_at, je.source_tz_offset)
            .map_err(|e| anyhow!("journal entry '{}' timestamp error: {e}", je.id))?;

        if je.postings.len() < 2 {
            bail!(
                "journal entry '{}' has {} posting(s); Beancount double-entry transactions require at least 2 postings",
                je.id,
                je.postings.len()
            );
        }

        let mut recomputed_balance: BTreeMap<String, i64> = BTreeMap::new();
        for p in &je.postings {
            validate_beancount_account(&p.account)
                .map_err(|e| anyhow!("journal entry '{}': {e}", je.id))?;
            validate_canonical_money(
                &p.amount,
                &format!("journal entry '{}' posting '{}'", je.id, p.account),
            )?;

            let sum = recomputed_balance
                .entry(p.amount.currency.clone())
                .or_insert(0);
            *sum = sum.checked_add(p.amount.minor).ok_or_else(|| {
                anyhow!(
                    "checked integer overflow computing {} balance for journal entry '{}'",
                    p.amount.currency,
                    je.id
                )
            })?;

            account_open_dates
                .entry(p.account.as_str())
                .and_modify(|existing| {
                    if date < *existing {
                        *existing = date.clone();
                    }
                })
                .or_insert_with(|| date.clone());
        }

        for (currency, &sum) in &recomputed_balance {
            if sum != 0 {
                bail!(
                    "journal entry '{}' is unbalanced in {}: net sum is {} minor units",
                    je.id,
                    currency,
                    sum
                );
            }
        }
        if je.balance_by_currency != recomputed_balance {
            bail!(
                "journal entry '{}' recorded balance_by_currency does not match posting sums",
                je.id
            );
        }

        let linked_settlement = je
            .settlement_id
            .as_deref()
            .and_then(|sid| confirmed_by_id.get(sid).copied());

        let payee = linked_settlement
            .and_then(|s| s.counterparty.as_deref())
            .filter(|s| !s.is_empty());

        let mut block = String::new();
        let narration_escaped = escape_beancount_string(&je.description)
            .map_err(|e| anyhow!("journal entry '{}' description: {e}", je.id))?;
        if let Some(payee_raw) = payee {
            let payee_escaped = escape_beancount_string(payee_raw)
                .map_err(|e| anyhow!("journal entry '{}' payee: {e}", je.id))?;
            writeln!(
                block,
                "{date} * \"{payee_escaped}\" \"{narration_escaped}\""
            )?;
        } else {
            writeln!(block, "{date} * \"{narration_escaped}\"")?;
        }

        write_beancount_meta(&mut block, "journal_entry_id", &je.id, &je.id)?;
        if let Some(ref sid) = je.settlement_id {
            write_beancount_meta(&mut block, "settlement_id", sid, &je.id)?;
        }
        write_beancount_meta(&mut block, "occurred_at", &occurred_at_iso, &je.id)?;

        if !je.supporting_observation_uids.is_empty() {
            let obs_joined = join_sorted_unique(&je.supporting_observation_uids);
            write_beancount_meta(&mut block, "observations", &obs_joined, &je.id)?;
        }
        if !je.applied_revision_uids.is_empty() {
            let rev_joined = join_sorted_unique(&je.applied_revision_uids);
            write_beancount_meta(&mut block, "revisions", &rev_joined, &je.id)?;
        }

        if let Some(s) = linked_settlement {
            if !s.tags.is_empty() {
                let tags_joined = join_sorted_unique(&s.tags);
                write_beancount_meta(&mut block, "tags", &tags_joined, &je.id)?;
            }
            if let Some(ref remark) = s.remark {
                if !remark.is_empty() {
                    write_beancount_meta(&mut block, "remark", remark, &je.id)?;
                }
            }
            if let Some(links) = refund_links.get(s.id.as_str()) {
                let links_joined = links.join(";");
                write_beancount_meta(&mut block, "refund_links", &links_joined, &je.id)?;
            }
            if let Some(ref fx) = s.fx_leg {
                write_beancount_meta(&mut block, "fx_rate", &fx.rate, &je.id)?;
                write_beancount_meta(&mut block, "fx_rate_date", &fx.rate_date, &je.id)?;
                write_beancount_meta(&mut block, "fx_rate_source", &fx.rate_source, &je.id)?;
                if let Some(ref policy) = fx.rounding_policy {
                    write_beancount_meta(&mut block, "fx_rounding_policy", policy, &je.id)?;
                }
            }
        }

        for p in &je.postings {
            let formatted = format_minor_amount(p.amount.minor, p.amount.scale);
            writeln!(
                block,
                "  {}  {} {}",
                p.account, formatted, p.amount.currency
            )?;
        }

        rendered_entries.push(RenderedEntry { block });
    }

    let mut doc = String::new();
    writeln!(doc, "; wx-db V2 ledger Beancount export")?;

    if !account_open_dates.is_empty() {
        writeln!(doc)?;
        let mut open_list: Vec<(&str, &str)> = account_open_dates
            .iter()
            .map(|(&acct, date)| (date.as_str(), acct))
            .collect();
        open_list.sort();
        for (date, account) in open_list {
            writeln!(doc, "{date} open {account}")?;
        }
    }

    for entry in rendered_entries {
        writeln!(doc)?;
        doc.push_str(&entry.block);
    }

    out.write_all(doc.as_bytes())?;
    Ok(())
}

fn verify_report_balance(report: &Report) -> Result<()> {
    if !report.balance_verified {
        bail!("cannot export unbalanced report to Beancount: report.balance_verified is false");
    }
    for (currency, summary) in &report.totals_by_currency {
        if !summary.journal_balance.balanced || summary.journal_balance.net_posting_sum_minor != 0 {
            bail!(
                "cannot export unbalanced report to Beancount: currency '{}' has net posting sum {} minor units",
                currency,
                summary.journal_balance.net_posting_sum_minor
            );
        }
    }
    Ok(())
}

fn validate_canonical_money(money: &Money, context: &str) -> Result<()> {
    money
        .validate()
        .map_err(|e| anyhow!("invalid money in {context}: {e}"))?;
    if money.currency.len() != 3 || !money.currency.bytes().all(|b| b.is_ascii_uppercase()) {
        bail!(
            "non-canonical ISO-4217 currency code '{}' in {context}",
            money.currency
        );
    }
    Ok(())
}

fn validate_beancount_account(account: &str) -> Result<()> {
    const VALID_ROOTS: [&str; 5] = ["Assets", "Liabilities", "Equity", "Income", "Expenses"];

    let mut parts = account.split(':');
    let Some(root) = parts.next() else {
        bail!("unsupported Beancount account name '{account}': empty account");
    };
    if !VALID_ROOTS.contains(&root) {
        bail!(
            "unsupported Beancount account name '{account}': root '{root}' must be one of Assets, Liabilities, Equity, Income, Expenses"
        );
    }

    let mut sub_count = 0usize;
    for seg in parts {
        sub_count += 1;
        if seg.is_empty() {
            bail!("unsupported Beancount account name '{account}': empty account segment");
        }
        let mut chars = seg.chars();
        let first = chars.next().unwrap();
        if !(first.is_ascii_uppercase() || first.is_ascii_digit()) {
            bail!(
                "unsupported Beancount account name '{account}': segment '{seg}' must start with an ASCII uppercase letter or digit"
            );
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-') {
            bail!(
                "unsupported Beancount account name '{account}': segment '{seg}' contains unsupported characters (only ASCII letters, digits, and '-' are permitted)"
            );
        }
    }

    if sub_count == 0 {
        bail!(
            "unsupported Beancount account name '{account}': at least one sub-account segment is required"
        );
    }

    Ok(())
}

fn escape_beancount_string(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                bail!(
                    "unsupported control character U+{:04X} in Beancount string",
                    c as u32
                );
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

fn write_beancount_meta(buf: &mut String, key: &str, value: &str, je_id: &str) -> Result<()> {
    let escaped = escape_beancount_string(value)
        .map_err(|e| anyhow!("journal entry '{je_id}' metadata '{key}': {e}"))?;
    writeln!(buf, "  {key}: \"{escaped}\"")?;
    Ok(())
}

fn write_csv_record<'a>(buf: &mut String, fields: impl IntoIterator<Item = &'a str>) {
    for (idx, field) in fields.into_iter().enumerate() {
        if idx > 0 {
            buf.push(',');
        }
        buf.push('"');
        for ch in field.chars() {
            if ch == '"' {
                buf.push('"');
                buf.push('"');
            } else {
                buf.push(ch);
            }
        }
        buf.push('"');
    }
    buf.push_str("\r\n");
}

fn index_journal_entries_by_settlement(entries: &[JournalEntry]) -> BTreeMap<&str, Vec<&str>> {
    let mut map: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for je in entries {
        if let Some(ref sid) = je.settlement_id {
            map.entry(sid.as_str()).or_default().insert(je.id.as_str());
        }
    }
    map.into_iter()
        .map(|(sid, ids)| (sid, ids.into_iter().collect()))
        .collect()
}

fn index_refund_links(allocations: &[RefundAllocation]) -> Result<BTreeMap<&str, Vec<String>>> {
    let mut map: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for alloc in allocations {
        validate_canonical_money(
            &alloc.allocated,
            &format!("refund allocation '{}'", alloc.id),
        )?;
        let amt = alloc.allocated.display_amount();
        map.entry(alloc.refund_settlement_id.as_str())
            .or_default()
            .insert(format!(
                "purchase:{}:{}:{}",
                alloc.purchase_settlement_id, alloc.id, amt
            ));
        map.entry(alloc.purchase_settlement_id.as_str())
            .or_default()
            .insert(format!(
                "refund:{}:{}:{}",
                alloc.refund_settlement_id, alloc.id, amt
            ));
    }
    Ok(map
        .into_iter()
        .map(|(k, v)| (k, v.into_iter().collect()))
        .collect())
}

fn format_identifiers(s: &Settlement) -> String {
    let mut keys: Vec<String> = s
        .identifiers
        .iter()
        .map(|sid| {
            format!(
                "{}|{}|{}|{}",
                sid.provider,
                sid.scope,
                sid.kind.as_str(),
                sid.value
            )
        })
        .collect();
    keys.sort();
    keys.dedup();
    keys.join(";")
}

fn join_sorted_unique(items: &[String]) -> String {
    let mut sorted: Vec<&str> = items.iter().map(String::as_str).collect();
    sorted.sort();
    sorted.dedup();
    sorted.join(";")
}

fn direction_str(direction: Direction) -> &'static str {
    match direction {
        Direction::Outflow => "outflow",
        Direction::Inflow => "inflow",
        Direction::Neutral => "neutral",
    }
}

fn validate_tz_offset(tz_offset_secs: i32) -> Result<()> {
    if !(-86_340..=86_340).contains(&tz_offset_secs) {
        bail!("timezone offset {tz_offset_secs}s is out of supported range [-86340, 86340]");
    }
    if tz_offset_secs % 60 != 0 {
        bail!("timezone offset {tz_offset_secs}s must be a whole number of minutes");
    }
    Ok(())
}

fn decompose_local_datetime(
    occurred_at: i64,
    tz_offset_secs: i32,
) -> Result<(i64, u32, u32, u32, u32, u32)> {
    validate_tz_offset(tz_offset_secs)?;
    let local_secs = occurred_at
        .checked_add(tz_offset_secs as i64)
        .ok_or_else(|| anyhow!("timestamp overflow applying timezone offset"))?;
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    if !(1..=9999).contains(&year) {
        bail!("year {year} is outside supported 4-digit range 0001..=9999");
    }
    Ok((year, month, day, hour, minute, second))
}

fn format_beancount_date(occurred_at: i64, tz_offset_secs: i32) -> Result<String> {
    let (year, month, day, _, _, _) = decompose_local_datetime(occurred_at, tz_offset_secs)?;
    Ok(format!("{year:04}-{month:02}-{day:02}"))
}

fn format_iso8601(occurred_at: i64, tz_offset_secs: i32) -> Result<String> {
    let (year, month, day, hour, minute, second) =
        decompose_local_datetime(occurred_at, tz_offset_secs)?;
    if tz_offset_secs == 0 {
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
        ))
    } else {
        let sign = if tz_offset_secs < 0 { '-' } else { '+' };
        let abs_mins = tz_offset_secs.unsigned_abs() / 60;
        let off_h = abs_mins / 60;
        let off_m = abs_mins % 60;
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{sign}{off_h:02}:{off_m:02}"
        ))
    }
}

/// Inverse of Howard Hinnant's `days_from_civil`: maps Unix day count to proleptic Gregorian `(year, month, day)`.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{
        reconcile, AnchorRef, FxLeg, ManualRevisionOp, Observation, ObservationStatus, Posting,
        ScopedId, TxKind, WECHAT_PAY_PROVIDER,
    };

    /// Minimal strict RFC-4180 parser for round-trip verification in tests.
    fn parse_rfc4180(input: &str) -> Vec<Vec<String>> {
        let mut records = Vec::new();
        let mut row = Vec::new();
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
                    '"' if field.is_empty() => in_quotes = true,
                    ',' => row.push(std::mem::take(&mut field)),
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
                    other => field.push(other),
                }
            }
        }
        assert!(!in_quotes, "unterminated quoted field in CSV output");
        if !field.is_empty() || !row.is_empty() {
            row.push(field);
            records.push(row);
        }
        records
    }

    #[allow(clippy::too_many_arguments)]
    fn make_obs(
        uid: &str,
        tx_kind: TxKind,
        direction: Direction,
        merchant: &str,
        payment_id: &str,
        merchant_order: Option<&str>,
        currency: &str,
        minor: i64,
        occurred_at: i64,
    ) -> Observation {
        let mut obs = Observation::financial(uid);
        obs.parser_version = "wxcsv-v2".to_string();
        obs.occurred_at = Some(occurred_at);
        obs.source_tz_offset = 28_800; // +08:00
        obs.tx_kind = tx_kind;
        obs.direction = direction;
        obs.status = ObservationStatus::Confirmed;
        obs.amount = Some(Money::new(currency, minor).unwrap());
        obs.counterparty = Some(merchant.to_string());
        obs.description = Some(format!("{merchant} item"));
        obs.pay_method = Some("零钱".to_string());
        obs.identifiers
            .push(ScopedId::payment_id(WECHAT_PAY_PROVIDER, payment_id));
        if let Some(order) = merchant_order {
            obs.identifiers.push(ScopedId::merchant_order_id(
                WECHAT_PAY_PROVIDER,
                merchant,
                order,
            ));
        }
        obs
    }

    #[test]
    fn csv_exports_confirmed_settlements_with_rfc4180_quoting_currency_and_links() {
        // 2025-03-15 10:00:00 +08:00 == 2025-03-15 02:00:00 UTC == 1_742_004_000
        let mut purchase = make_obs(
            "obs:p1",
            TxKind::Expense,
            Direction::Outflow,
            "Cafe \"Alpha\", Inc.",
            "WX-P-1",
            Some("ORD-1"),
            "CNY",
            10_000,
            1_742_004_000,
        );
        purchase.description = Some("Latte,\n\"Large\" cup".to_string());
        purchase.discount = Some(Money::new("CNY", 500).unwrap());
        purchase.fee = Some(Money::new("CNY", 100).unwrap());
        purchase.remark = Some("client, \"VIP\"".to_string());

        let refund = make_obs(
            "obs:r1",
            TxKind::Refund,
            Direction::Inflow,
            "Cafe \"Alpha\", Inc.",
            "WX-R-1",
            Some("ORD-1"),
            "CNY",
            3_000,
            1_742_010_000,
        );

        let jpy_expense = make_obs(
            "obs:jpy",
            TxKind::Expense,
            Direction::Outflow,
            "Tokyo Ramen",
            "WX-JPY-1",
            None,
            "JPY",
            1_250,
            1_742_020_000,
        );

        // Non-confirmed failed payment must NOT appear in CSV.
        let mut failed = make_obs(
            "obs:fail",
            TxKind::Expense,
            Direction::Outflow,
            "Cancelled Shop",
            "WX-FAIL-1",
            None,
            "CNY",
            9_900,
            1_742_005_000,
        );
        failed.status = ObservationStatus::Failed;

        let cat_rev = Observation::manual_revision(
            "rev:cat-1",
            ManualRevisionOp::SetCategory {
                target: AnchorRef::ScopedId(ScopedId::payment_id(WECHAT_PAY_PROVIDER, "WX-P-1")),
                category: Some("Food:Coffee".into()),
                tags: vec!["work".into(), "morning".into()],
            },
            None,
        );

        let report = reconcile(&[purchase, refund, jpy_expense, failed, cat_rev]).unwrap();
        assert_eq!(report.confirmed_settlements.len(), 3);
        assert_eq!(report.non_confirmed_settlements.len(), 1);

        let mut bytes = Vec::new();
        write_csv(&report, &mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();

        // Strictly RFC-4180 CRLF line endings and quoted fields.
        assert!(text.ends_with("\r\n"));
        assert!(text.starts_with("\"settlement_id\",\"journal_entry_id\","));
        assert!(!text.contains("Cancelled Shop"));

        let rows = parse_rfc4180(&text);
        assert_eq!(rows.len(), 4); // header + 3 confirmed settlements
        assert_eq!(rows[0].len(), CSV_HEADERS.len());
        for (i, h) in CSV_HEADERS.iter().enumerate() {
            assert_eq!(rows[0][i], *h);
        }

        // Row 1: purchase with special characters, discount, fee, category, tags, revision & refund link.
        let p_row = &rows[1];
        assert!(p_row[0].starts_with("stl:"));
        assert!(p_row[1].starts_with("je:"));
        assert_eq!(p_row[2], "2025-03-15T10:00:00+08:00");
        assert_eq!(p_row[3], "1742004000");
        assert_eq!(p_row[4], "expense");
        assert_eq!(p_row[5], "outflow");
        assert_eq!(p_row[6], "CNY");
        assert_eq!(p_row[7], "100.00");
        assert_eq!(p_row[8], "10000");
        assert_eq!(p_row[9], "5.00");
        assert_eq!(p_row[10], "1.00");
        assert_eq!(p_row[14], "Cafe \"Alpha\", Inc.");
        assert_eq!(p_row[15], "Latte,\n\"Large\" cup");
        assert_eq!(p_row[17], "Food:Coffee");
        assert_eq!(p_row[18], "morning;work");
        assert_eq!(p_row[19], "client, \"VIP\"");
        assert!(p_row[20].contains("wechat_pay|provider|payment_id|WX-P-1"));
        assert!(p_row[21].starts_with("refund:stl:"));
        assert!(p_row[21].ends_with(":30.00 CNY"));
        assert_eq!(p_row[22], "obs:p1");
        assert_eq!(p_row[23], "rev:cat-1");

        // Row 2: refund links back to purchase settlement ID.
        let r_row = &rows[2];
        assert_eq!(r_row[4], "refund");
        assert_eq!(r_row[6], "CNY");
        assert_eq!(r_row[7], "30.00");
        assert!(r_row[21].starts_with(&format!("purchase:{}:alloc:", p_row[0])));
        assert!(r_row[21].ends_with(":30.00 CNY"));

        // Row 3: 0-decimal JPY exact formatting.
        let jpy_row = &rows[3];
        assert_eq!(jpy_row[6], "JPY");
        assert_eq!(jpy_row[7], "1250");
        assert_eq!(jpy_row[8], "1250");
    }

    #[test]
    fn beancount_exports_balanced_entries_fx_escaping_and_manual_adjustment() {
        // 2025-03-14 23:30:00 UTC == 2025-03-15 07:30:00 +08:00 (verifies local date boundary)
        let mut fx_obs = make_obs(
            "obs:fx",
            TxKind::Expense,
            Direction::Outflow,
            "FX \"Desk\" \\ Ltd",
            "WX-FX-1",
            None,
            "CNY",
            72_500,
            1_741_995_000,
        );
        fx_obs.description = Some("Buy USD\n\"spot\"\tsettlement".to_string());
        fx_obs.fee = Some(Money::new("CNY", 500).unwrap());
        fx_obs.pay_method = Some("招商银行储蓄卡".to_string());
        fx_obs.fx_leg = Some(FxLeg {
            target_amount: Money::new("USD", 10_000).unwrap(),
            target_account: Some("Assets:Bank:USD".to_string()),
            rate: "7.2500".to_string(),
            rate_date: "2025-03-15".to_string(),
            rate_source: "wechat_fx".to_string(),
            rounding_policy: Some("half_even".to_string()),
        });

        let kwd_obs = make_obs(
            "obs:kwd",
            TxKind::Expense,
            Direction::Outflow,
            "Kuwait Bistro",
            "WX-KWD-1",
            None,
            "KWD",
            1_250,
            1_742_004_000,
        );

        let adj = Observation::manual_revision(
            "rev:adj-1",
            ManualRevisionOp::PostAdjustment {
                description: "Reclassify cash \"float\"".to_string(),
                occurred_at: 1_742_090_400, // 2025-03-16 10:00:00 +08:00
                source_tz_offset: 28_800,
                postings: vec![
                    Posting {
                        account: "Assets:Cash:Petty-Cash".to_string(),
                        amount: Money::new("JPY", 5_000).unwrap(),
                    },
                    Posting {
                        account: "Assets:WeChat:Wallet".to_string(),
                        amount: Money::new("JPY", -5_000).unwrap(),
                    },
                ],
            },
            None,
        );

        let report = reconcile(&[fx_obs, kwd_obs, adj]).unwrap();
        assert!(report.balance_verified);
        assert_eq!(report.journal_entries.len(), 3);

        let mut bytes = Vec::new();
        write_beancount(&report, &mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();

        // Open directives emitted for every used account at earliest date.
        assert!(text.contains("2025-03-15 open Assets:Bank:CMB\n"));
        assert!(text.contains("2025-03-15 open Assets:Bank:USD\n"));
        assert!(text.contains("2025-03-15 open Equity:CurrencyConversion\n"));
        assert!(text.contains("2025-03-15 open Expenses:Fees\n"));
        assert!(text.contains("2025-03-15 open Expenses:Uncategorized\n"));
        assert!(text.contains("2025-03-15 open Assets:WeChat:Wallet\n"));
        assert!(text.contains("2025-03-16 open Assets:Cash:Petty-Cash\n"));

        // Local date boundary + escaped payee & narration + FX metadata + exact postings.
        assert!(text.contains(
            "2025-03-15 * \"FX \\\"Desk\\\" \\\\ Ltd\" \"Buy USD\\n\\\"spot\\\"\\tsettlement\"\n"
        ));
        assert!(text.contains("  fx_rate: \"7.2500\"\n"));
        assert!(text.contains("  fx_rounding_policy: \"half_even\"\n"));
        assert!(text.contains("  Equity:CurrencyConversion  725.00 CNY\n"));
        assert!(text.contains("  Expenses:Fees  5.00 CNY\n"));
        assert!(text.contains("  Assets:Bank:CMB  -730.00 CNY\n"));
        assert!(text.contains("  Assets:Bank:USD  100.00 USD\n"));
        assert!(text.contains("  Equity:CurrencyConversion  -100.00 USD\n"));

        // 3-decimal KWD exact formatting.
        assert!(text.contains("  Expenses:Uncategorized  1.250 KWD\n"));
        assert!(text.contains("  Assets:WeChat:Wallet  -1.250 KWD\n"));

        // Standalone manual adjustment (narration only, 0-decimal JPY).
        assert!(text.contains("2025-03-16 * \"Reclassify cash \\\"float\\\"\"\n"));
        assert!(text.contains("  Assets:Cash:Petty-Cash  5000 JPY\n"));
        assert!(text.contains("  Assets:WeChat:Wallet  -5000 JPY\n"));
    }

    #[test]
    fn beancount_rejects_unbalanced_and_unsupported_inputs_without_partial_output() {
        let obs = make_obs(
            "obs:ok",
            TxKind::Expense,
            Direction::Outflow,
            "Coffee",
            "WX-OK-1",
            None,
            "CNY",
            3_300,
            1_742_004_000,
        );
        let base = reconcile(&[obs]).unwrap();

        // 1. report.balance_verified == false
        let mut r_unverified = base.clone();
        r_unverified.balance_verified = false;
        let mut out = Vec::new();
        let err = write_beancount(&r_unverified, &mut out).unwrap_err();
        assert!(err.to_string().contains("balance_verified"));
        assert!(out.is_empty());

        // 2. Unbalanced postings inside a JournalEntry (even if balance_verified is true)
        let mut r_unbalanced = base.clone();
        r_unbalanced.journal_entries[0].postings[1].amount.minor = -3_200;
        let mut out = Vec::new();
        let err = write_beancount(&r_unbalanced, &mut out).unwrap_err();
        assert!(err.to_string().contains("unbalanced"));
        assert!(out.is_empty());

        // 3. Missing occurred_at date
        let mut r_nodate = base.clone();
        r_nodate.journal_entries[0].occurred_at = None;
        let mut out = Vec::new();
        let err = write_beancount(&r_nodate, &mut out).unwrap_err();
        assert!(err.to_string().contains("occurred_at"));
        assert!(out.is_empty());

        // 4. Unsupported Beancount account name (space, invalid root, underscore, non-ASCII)
        for bad_acct in [
            "Cash",
            "Other:Misc",
            "Assets:My Wallet",
            "Expenses:food",
            "Expenses:Food_Drink",
            "Expenses:餐饮",
            "Assets::Double",
        ] {
            let mut r_bad_acct = base.clone();
            r_bad_acct.journal_entries[0].postings[0].account = bad_acct.to_string();
            let mut out = Vec::new();
            let err = write_beancount(&r_bad_acct, &mut out).unwrap_err();
            assert!(
                err.to_string()
                    .contains("unsupported Beancount account name"),
                "expected account error for '{bad_acct}', got: {err}"
            );
            assert!(out.is_empty());
        }

        // 5. Unsupported control character in description
        let mut r_ctrl = base.clone();
        r_ctrl.journal_entries[0].description = "bad\0string".to_string();
        let mut out = Vec::new();
        let err = write_beancount(&r_ctrl, &mut out).unwrap_err();
        assert!(err.to_string().contains("control character"));
        assert!(out.is_empty());

        // 6. Confirmed settlement missing a journal entry (never silently dropped)
        let mut r_missing_je = base.clone();
        r_missing_je.journal_entries.clear();
        let mut out = Vec::new();
        let err = write_beancount(&r_missing_je, &mut out).unwrap_err();
        assert!(err.to_string().contains("no corresponding journal entry"));
        assert!(out.is_empty());

        // 7. Non-canonical currency / scale mismatch
        let mut r_bad_cur = base.clone();
        r_bad_cur.journal_entries[0].postings[0].amount.currency = "cny".to_string();
        let mut out = Vec::new();
        let err = write_beancount(&r_bad_cur, &mut out).unwrap_err();
        assert!(err.to_string().contains("non-canonical ISO-4217"));
        assert!(out.is_empty());
    }

    #[test]
    fn csv_rejects_non_confirmed_or_invalid_money_without_partial_output() {
        let obs = make_obs(
            "obs:ok",
            TxKind::Expense,
            Direction::Outflow,
            "Shop",
            "WX-OK-2",
            None,
            "CNY",
            1_000,
            1_742_004_000,
        );
        let base = reconcile(&[obs]).unwrap();

        let mut r_bad_status = base.clone();
        r_bad_status.confirmed_settlements[0].status = SettlementStatus::Pending;
        let mut out = Vec::new();
        let err = write_csv(&r_bad_status, &mut out).unwrap_err();
        assert!(err.to_string().contains("expected confirmed status"));
        assert!(out.is_empty());

        let mut r_bad_scale = base.clone();
        r_bad_scale.confirmed_settlements[0].amount.scale = 3;
        let mut out = Vec::new();
        let err = write_csv(&r_bad_scale, &mut out).unwrap_err();
        assert!(err.to_string().contains("scale mismatch"));
        assert!(out.is_empty());
    }

    #[test]
    fn datetime_formatting_roundtrips_with_csv_parser() {
        use crate::ledger::csv::parse_datetime_with_offset;

        let cases = [
            (
                "1970-01-01 00:00:00",
                0,
                "1970-01-01T00:00:00Z",
                "1970-01-01",
            ),
            (
                "2024-02-29 23:59:59",
                28_800,
                "2024-02-29T23:59:59+08:00",
                "2024-02-29",
            ),
            (
                "2025-03-15 08:30:45",
                -18_000,
                "2025-03-15T08:30:45-05:00",
                "2025-03-15",
            ),
            (
                "2025-03-15 14:15:00",
                19_800, // +05:30
                "2025-03-15T14:15:00+05:30",
                "2025-03-15",
            ),
        ];

        for (raw, offset, expected_iso, expected_date) in cases {
            let ts = parse_datetime_with_offset(raw, offset).unwrap();
            assert_eq!(format_iso8601(ts, offset).unwrap(), expected_iso);
            assert_eq!(format_beancount_date(ts, offset).unwrap(), expected_date);
        }
    }
}
