//! Exercise the public producer and receiver commands, including generic resources.
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};
use wx_db::journal::schema::sha256_hex;

const BIN: &str = env!("CARGO_BIN_EXE_wx-db");
fn invoke(root: &Path, args: &[&str], expect_ok: bool) -> Result<Vec<Value>> {
    let out = Command::new(BIN)
        .arg("--root")
        .arg(root)
        .args(args)
        .output()?;
    ensure!(
        out.status.success() == expect_ok,
        "command {:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::Deserializer::from_slice(&out.stdout)
        .into_iter::<Value>()
        .collect::<Result<_, _>>()?)
}

#[test]
fn two_positions_one_transfer_and_no_guessed_content() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let q = tmp.path().join("q");
    let a = tmp.path().join("a");
    let input = tmp.path().join("source");
    let data = tmp.path().join("original");
    let uid = invoke(&a, &["init", "--account", "lab"], true)?.remove(0);
    let prod = |args: &[&str], success| {
        invoke(
            &q,
            &[
                &["producer", "--account", "lab", "--producer", "mac"][..],
                args,
            ]
            .concat(),
            success,
        )
    };
    let bytes = b"shared content";
    fs::write(&data, bytes)?;
    let h = sha256_hex(bytes);
    let slot = |key: &str, hash: Option<&str>, length: usize| json!({"node":"n","slot":key,"role":"figure","representation":"raw","hash":hash,"bytes":length});
    let row = |items: Vec<Value>| json!({"generation":"g","stream":"article_capture","record":"k","payload":{"resources":{"version":1,"complete":true,"items":items}}});
    let figure = slot("fig1", Some(&h), bytes.len());
    fs::write(
        &input,
        serde_json::to_vec(&row(vec![figure.clone(), figure.clone()]))?,
    )?;
    prod(&["observe", input.to_str().unwrap()], false)?;
    assert_eq!(prod(&["status"], true)?[0]["total_observations"], 0);
    fs::write(
        &input,
        serde_json::to_vec(&row(vec![
            figure,
            slot("fig2", Some(&h), bytes.len()),
            slot("fig3", None, bytes.len()),
            slot("fig4", Some(&h), 0),
        ]))?,
    )?;
    prod(&["observe", input.to_str().unwrap()], true)?;
    let head = prod(&["head", "g", "article_capture", "k"], true)?.remove(0);
    let obs = head["last_observation_uid"].as_str().unwrap();
    for (key, ok) in [
        ("fig1", true),
        ("fig2", true),
        ("fig3", false),
        ("fig4", false),
        ("absent", false),
    ] {
        prod(&["stage", obs, data.to_str().unwrap(), "--slot", key], ok)?;
    }
    let result = prod(
        &[
            "push",
            "--destination",
            uid["uid"].as_str().unwrap(),
            "--incarnation",
            uid["incarnation"].as_str().unwrap(),
            "--",
            BIN,
            "--root",
            a.to_str().unwrap(),
            "receive-stream",
        ],
        true,
    )?;
    assert_eq!(
        result
            .iter()
            .map(|v| v["verified"].as_u64().unwrap())
            .sum::<u64>(),
        2
    );
    assert_eq!(
        result
            .iter()
            .map(|v| v["sent_bytes"].as_u64().unwrap())
            .sum::<u64>(),
        bytes.len() as u64
    );
    let report = invoke(&a, &["audit"], false)?.remove(0);
    assert_eq!(report["object_revision"], 1);
    assert_eq!(report["resource_positions"], 4);
    assert_eq!(report["resource_gaps"].as_array().unwrap().len(), 2);
    assert_eq!(report["resource_gaps"][0]["reason"], "unknown_content");
    assert_eq!(report["resource_gaps"][1]["reason"], "length_conflict");
    Ok(())
}
