use super::*;

pub(super) fn build_journal_entry_for_settlement(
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

pub(super) fn compute_posting_balance(postings: &[Posting]) -> Result<BTreeMap<String, i64>> {
    let mut sums: BTreeMap<String, i64> = BTreeMap::new();
    for p in postings {
        let entry = sums.entry(p.amount.currency.clone()).or_insert(0);
        *entry = checked_add_i64(*entry, p.amount.minor, "posting currency balance")?;
    }
    Ok(sums)
}

pub(super) fn ensure_currency_summary<'a>(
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

pub(super) fn verify_statement_control(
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

pub(super) fn check_control_bucket(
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

pub(super) fn default_asset_account(pay_method: Option<&str>) -> String {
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

pub(super) fn to_account_segment(raw: &str) -> String {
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

