use anyhow::Result;
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
fn call(root: &Path, args: &[&str], bytes: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if !bytes.is_empty() {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    child.wait_with_output().unwrap()
}
fn ok(root: &Path, args: &[&str], bytes: &[u8]) -> Vec<u8> {
    let o = call(root, args, bytes);
    assert!(
        o.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}
fn read(root: &Path, args: &[&str]) -> Value {
    serde_json::from_slice(&ok(root, args, &[])).unwrap()
}
#[test]
fn fresh_archive_cli_to_restore() -> Result<()> {
    let d = tempfile::tempdir()?;
    let p = d.path().join("archive");
    let bundle = d.path().join("bundle");
    let dst = d.path().join("restored");
    let b = bundle.to_str().unwrap();
    read(&p, &["init", "--account", "sample"]);
    let raw = include_bytes!("fixtures/demo.jsonl");
    for n in [3, 0] {
        let res: Value = serde_json::from_slice(&ok(&p, &["import", "-"], raw))?;
        assert_eq!(res["inserted"], n);
    }
    let r = read(&p, &["search", "iPhone手"]);
    assert_eq!(r["total"], 1);
    let h = r["hits"][0]["root"]["handle"].as_str().unwrap();
    let ctx = read(&p, &["context", h]);
    assert_eq!(ctx.as_array().unwrap().len(), 2);
    let names = read(&p, &["names", "zhangming"]);
    assert_eq!(names["exact"][0]["handle"], "peer");
    assert_eq!(ok(&p, &["export"], &[]), raw);
    let inv = read(&p, &["backup", b]);
    assert_eq!(inv["cut"], 3);
    fs::rename(&p, d.path().join("unavailable"))?;
    assert_eq!(read(&p, &["verify-restore", b])["head"], 3);
    assert!(!p.exists());
    read(&dst, &["restore", b]);
    assert_eq!(read(&dst, &["context", h]), ctx);
    assert_eq!(read(&dst, &["search", "iPhone手"])["hits"], r["hits"]);
    assert_eq!(ok(&dst, &["export"], &[]), raw);
    assert!(!call(&dst, &["restore", b], &[]).status.success());
    Ok(())
}
#[test]
fn failure_pages_only_show_unconfirmed_uploads_for_the_active_instance() -> Result<()> {
    use wx_db::journal::{Journal, ReceiptClass};
    let dir = tempfile::tempdir()?;
    let mut j = Journal::open(dir.path(), "sample", "laptop")?;
    let cmd = [
        "producer",
        "--account",
        "sample",
        "--producer",
        "laptop",
        "failures",
    ];
    let page = |args: &[&str]| read(dir.path(), &[cmd.as_slice(), args].concat());
    assert_eq!(page(&[]), json!([]));
    for i in 0..2 {
        let key = i.to_string();
        let uid = j.observe("g", "attachment", &key, b"{}")?.unwrap();
        let obj = j.stage_object(&uid, &key, key.as_bytes())?;
        j.ack("target", "first", &[uid])?;
        j.record_object_failure_at("target", "first", &obj.obligation_id, "not found", 100)?;
    }
    let first = page(&["--limit", "1"]);
    assert_eq!(first.as_array().unwrap().len(), 1);
    let cursor = first[0]["obligation_id"].as_str().unwrap();
    let next = page(&["--after", cursor]);
    assert_eq!(next.as_array().unwrap().len(), 1);
    assert_ne!(next[0]["slot"], first[0]["slot"]);
    j.ack_objects(
        "target",
        "first",
        ReceiptClass::ObjectVerified,
        &[cursor.into()],
    )?;
    assert_eq!(page(&[]), next);
    j.reconcile_destination("target", "second", &[])?;
    assert_eq!(page(&[]), json!([]));
    Ok(())
}

#[test]
fn lost_ack_and_retry() -> Result<()> {
    let d = tempfile::tempdir()?;
    let producer = d.path().join("journal");
    let root = d.path().join("archive");
    let input = d.path().join("snapshot.jsonl");
    let info = read(&root, &["init", "--account", "sample"]);
    let mut args = vec!["producer", "--account", "sample", "--producer", "laptop"];
    let rows=include_str!("fixtures/demo.jsonl").lines().map(|line|{let v:Value=serde_json::from_str(line).unwrap();json!({"stream":v["stream"],"generation":v["generation"],"record":v["record"],"payload":v["payload"]}).to_string()}).collect::<Vec<_>>().join("\n");
    fs::write(&input, rows)?;
    let scan = [args.as_slice(), &["observe", input.to_str().unwrap()]].concat();
    assert_eq!(read(&producer, &scan)["captured"], 3);
    args.push("batch");
    let batch = ok(&producer, &args, &[]);
    let r1: Value = serde_json::from_slice(&ok(&root, &["receive"], &batch))?;
    assert_eq!(r1["inserted"], 3);
    assert_eq!(ok(&producer, &args, &[]), batch);
    let bytes = ok(&root, &["receive"], &batch);
    let r2: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(r2["inserted"], 0);
    let mut ack = args[..5].to_vec();
    ack.extend([
        "confirm",
        "--destination",
        info["uid"].as_str().unwrap(),
        "--incarnation",
        "wrong",
    ]);
    assert!(!call(&producer, &ack, &bytes).status.success());
    assert_eq!(ok(&producer, &args, &[]), batch);
    *ack.last_mut().unwrap() = info["incarnation"].as_str().unwrap();
    ok(&producer, &ack, &bytes);
    assert_eq!(read(&producer, &scan)["captured"], 0);
    assert!(ok(&producer, &args, &[]).is_empty());
    assert_eq!(read(&root, &["search", "iPhone手"])["total"], 1);
    Ok(())
}
