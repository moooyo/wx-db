use anyhow::Result;
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
fn call(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input)?;
    let out = child.wait_with_output()?;
    anyhow::ensure!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out.stdout)
}
#[test]
fn declared_ranges_and_exclusion_survive_transfer_and_rebuild() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("archive");
    let queue = dir.path().join("queue");
    let input = dir.path().join("sample.json");
    let producer = |args: &[&str]| {
        call(
            &queue,
            &[
                &["producer", "--account", "owner", "--producer", "test"][..],
                args,
            ]
            .concat(),
            &[],
        )
    };
    let arch = |args: &[&str], data: &[u8]| -> Result<Value> {
        Ok(serde_json::from_slice(&call(&root, args, data)?)?)
    };
    arch(&["init", "--account", "owner"], &[])?;
    let large = json!({"account":"owner","uid":"bad-term","producer":"local","generation":"one","record":"x","stream":"message","version":1,"observed":1,"payload":{"room":"r","time":1,"order":1,"sender":"p","text":"X".repeat(3000)}});
    arch(&["import", "-"], &serde_json::to_vec(&large)?)?;
    assert_eq!(arch(&["coverage"], &[])?["unsupported_documents"], 1);
    producer(&["policy", "--exclude", "name"])?;
    let mut snapshot = json!({"generation":"one","source_namespace":"mock","schema_version":"v1","relation":"name","range_start":"1","range_end":"99","coverage_state":"complete","policy_version":"owner-policy","cursor_value":"99","detect_replacement":false,"records":[{"local_key":"1","payload":{"name":"excluded label"}}]});
    let scan = |s: &Value| -> Result<Value> {
        std::fs::write(&input, serde_json::to_vec(s)?)?;
        let data = producer(&["inventory", input.to_str().unwrap()])?;
        Ok(serde_json::from_slice(&data)?)
    };
    let mut invalid = snapshot.clone();
    invalid["range_start"] = json!("");
    assert!(scan(&invalid).is_err());
    assert_eq!(producer(&["coverage"])?, b"[]\n");
    let r = scan(&snapshot)?;
    assert_eq!(r["coverage_state"], "excluded");
    assert_eq!(r["cursor_advanced"], false);
    assert!(producer(&["batch"])?.is_empty());
    snapshot["relation"] = json!("message");
    snapshot["coverage_state"] = json!("partial");
    snapshot["records"][0]["payload"] =
        json!({"room":"one","time":1,"sender":"me","order":1,"text":"sample"});
    let r = scan(&snapshot)?;
    assert_eq!(r["cursor_advanced"], false);
    assert_eq!(r["mutated_count"], 1);
    arch(&["receive"], &producer(&["batch"])?)?;
    let status = || -> Result<Value> { Ok(serde_json::from_slice(&producer(&["status"])?)?) };
    assert_eq!(status()?["incomplete_coverage_ranges"], 1);
    let facts = producer(&["coverage", "--facts"])?;
    assert!(!String::from_utf8_lossy(&facts).contains("excluded label"));
    arch(&["import", "-"], &facts)?;
    let report = arch(&["coverage"], &[])?;
    let ranges = report["declared_ranges"].as_array().unwrap();
    assert_eq!(ranges.len(), 2);
    assert!(ranges.iter().any(|r| r["range"]["state"] == "partial"));
    snapshot["coverage_state"] = json!("complete");
    let r = scan(&snapshot)?;
    assert_eq!(r["cursor_advanced"], true);
    assert_eq!(r["unchanged_count"], 1);
    assert_eq!(status()?["incomplete_coverage_ranges"], 0);
    assert_eq!(
        serde_json::from_slice::<Value>(&producer(&["coverage"])?)?
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(ranges
        .iter()
        .all(|r| r["source_namespace"] == "mock" && r["source_schema_version"] == "v1"));
    assert_eq!(
        arch(&["import", "-"], &producer(&["coverage", "--facts"])?)?["inserted"],
        1
    );
    arch(&["rebuild"], &[])?;
    let report = arch(&["coverage"], &[])?;
    let ranges = report["declared_ranges"].as_array().unwrap();
    assert_eq!(ranges.len(), 2);
    assert!(ranges.iter().any(|r| r["range"]["state"] == "complete"));
    assert!(ranges.iter().any(|r| r["range"]["state"] == "excluded"));
    Ok(())
}
