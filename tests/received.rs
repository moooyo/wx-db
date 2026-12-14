use anyhow::{ensure, Result};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

const BIN: &str = env!("CARGO_BIN_EXE_wx-db");
const PUSH: &str = concat!(
    "<msg><appmsg><type>5</type><title>First</title>",
    "<url>https://mp.weixin.qq.com/s/first</url>\r\n",
    "<mmreader><category count=\"2\"><item><title>First</title>",
    "<url>https://mp.weixin.qq.com/s/first</url></item>",
    "<item><title>Second</title><url>https://mp.weixin.qq.com/s/second</url></item>",
    "</category></mmreader></appmsg></msg>\n"
);

fn call(root: &Path, args: &[&str], ok: bool) -> Result<Value> {
    let output = Command::new(BIN)
        .arg("--root")
        .arg(root)
        .args(args)
        .output()?;
    ensure!(
        output.status.success() == ok,
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    if !ok {
        return Ok(Value::Null);
    }
    Ok(serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .next()
        .unwrap()?)
}

#[test]
fn push_is_archived_before_interpretation_and_replayed_offline() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("a");
    let q = tmp.path().join("q");
    let file = tmp.path().join("push.xml");
    let path = file.to_str().unwrap();
    fs::write(&file, PUSH)?;
    let source = call(&root, &["parse-push", path], true)?;
    assert!(!root.exists());
    assert_eq!(source["counts"]["observed_nested_items"], 2);
    let a = call(&root, &["init", "--account", "lab"], true)?;
    let prod = |args: &[&str], ok| {
        call(
            &q,
            &[
                &["producer", "--account", "lab", "--producer", "mac"][..],
                args,
            ]
            .concat(),
            ok,
        )
    };
    let args = [
        "capture-push",
        path,
        "--namespace",
        "offline",
        "--schema",
        "xml1",
        "--generation",
        "g",
        "--record",
        "msg1",
    ];
    prod(&["policy", "--exclude", "received_push"], true)?;
    prod(&args, false)?;
    assert_eq!(prod(&["status"], true)?["total_observations"], 0);
    prod(&["policy", "--clear"], true)?;
    let captured = prod(&args, true)?;
    let uid = captured["uid"].as_str().unwrap();
    assert_eq!(prod(&args, true)?["captured"], false);
    fs::write(&file, "<msg><broken>")?;
    let bad = prod(&args, true)?;
    let bad_uid = bad["uid"].as_str().unwrap();
    prod(
        &[
            "push",
            "--destination",
            a["uid"].as_str().unwrap(),
            "--incarnation",
            a["incarnation"].as_str().unwrap(),
            "--",
            BIN,
            "--root",
            root.to_str().unwrap(),
            "receive-stream",
        ],
        true,
    )?;
    assert_eq!(
        call(&root, &["fact", uid], true)?["fact"]["payload"]["xml"],
        PUSH
    );
    let page = call(&root, &["push-items", uid], true)?;
    assert_eq!(page["push"], source);
    call(&root, &["push-items", bad_uid], false)?;
    let issues = call(&root, &["issues"], true)?;
    assert!(issues
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x[0] == bad_uid && x[1] == "invalid_push"));
    let b = tmp.path().join("bundle");
    let report = call(&root, &["backup", b.to_str().unwrap()], true)?;
    assert_eq!(report["complete"], true); // Inline source, not a page acquisition claim.
    let copy = tmp.path().join("copy");
    call(&copy, &["restore", b.to_str().unwrap()], true)?;
    assert_eq!(call(&copy, &["push-items", uid], true)?, page);
    assert_eq!(call(&copy, &["issues"], true)?, issues);
    Ok(())
}
