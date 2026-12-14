#![cfg(feature = "ledger")]
use anyhow::Result;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
fn cmd(root: &Path, args: &[&str]) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
#[test]
fn statement_objects_and_decisions_survive_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("active");
    let bundle = tmp.path().join("copy");
    let dst = tmp.path().join("restored");
    let csv = tmp.path().join("statement.csv");
    fs::write(&csv,concat!("交易时间,交易类型,交易对方,商品,收/支,金额(元),支付方式,当前状态,交易单号,商户单号,备注\n",
 "2025-03-15 10:00:00,商户消费,Cafe Alpha,Coffee,支出,¥33.00,零钱,支付成功,42000001,ORDER-1,/\n",
 "2025-03-15 10:00:05,商户消费,Bookstore Beta,Book,支出,¥67.00,零钱,支付成功,42000002,ORDER-1,/\n"))?;
    cmd(&src, &["init", "--account", "sample"])?;
    for n in [1, 0] {
        assert_eq!(
            cmd(&src, &["import-csv", csv.to_str().unwrap()])?["inserted"],
            n
        );
    }
    let report = cmd(&src, &["ledger"])?;
    assert_eq!(
        report["totals_by_currency"]["CNY"]["confirmed_expense_minor"],
        10000
    );
    let obs = &report["confirmed_settlements"][0]["supporting_observation_uids"][0];
    let decision = json!({"uid":"my-choice","producer":"owner","account":"sample","stream":"ledger_decision","record":"cmd1","generation":"v1","version":1,"observed":1,"payload":{"op":{"op":"set_category","target":{"anchor_type":"observation_uid","value":obs},"category":"personal","tags":["confirmed"]}}});
    let input = tmp.path().join("actions.jsonl");
    fs::write(&input, decision.to_string())?;
    cmd(&src, &["import", input.to_str().unwrap()])?;
    let corrected = cmd(&src, &["ledger"])?;
    assert_eq!(
        corrected["confirmed_settlements"][0]["category"],
        "personal"
    );
    cmd(&src, &["backup", bundle.to_str().unwrap()])?;
    fs::remove_file(csv)?;
    cmd(&dst, &["restore", bundle.to_str().unwrap()])?;
    assert_eq!(cmd(&dst, &["ledger"])?, corrected);
    Ok(())
}
