use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{path::Path, process::Command};
use wx_db::{journal::schema::sha256_hex, Archive};

fn fact(uid: &str, stream: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(
        &json!({"uid":uid,"account":"lab","producer":"p","generation":"one",
        "record":uid,"version":1,"observed":10,"stream":stream,"payload":payload}),
    )
    .unwrap()
}
fn item(slot: &str, hash: Option<&str>, bytes: Option<i64>) -> Value {
    json!({"node":"body","slot":slot,"role":"illustration","representation":"source","hash":hash,"bytes":bytes})
}
fn capture(uid: &str, items: Vec<Value>) -> Vec<u8> {
    fact(
        uid,
        "article_capture",
        json!({"resources":{"version":1,"complete":true,"items":items}}),
    )
}
fn binding(uid: &str, slot: &str, hash: &str) -> Vec<u8> {
    fact(
        uid,
        "resource_binding",
        json!({"owner":"page","slot":slot,"hash":hash}),
    )
}
fn independent(bundle: &Path, complete: bool) -> Result<()> {
    let r = Command::new("python3")
        .args([
            "-I",
            "-B",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tools/read_bundle.py"),
            "--require-complete",
        ])
        .arg(bundle)
        .output()?;
    assert_eq!(
        r.status.success(),
        complete,
        "{}",
        String::from_utf8_lossy(&r.stderr)
    );
    assert_eq!(r.stdout.is_empty(), !complete);
    if !complete {
        let r = Command::new("python3")
            .args([
                "-I",
                "-B",
                concat!(env!("CARGO_MANIFEST_DIR"), "/tools/read_bundle.py"),
            ])
            .arg(bundle)
            .output()?;
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    }
    Ok(())
}

#[test]
fn all_arrival_orders_preserve_two_positions_and_one_empty_object() -> Result<()> {
    let h = sha256_hex(b"");
    let page = capture(
        "page",
        vec![item("a", Some(&h), Some(0)), item("b", None, None)],
    );
    let late = binding("e", "b", &h);
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 1, 0],
        [2, 0, 1],
    ] {
        let dir = tempfile::tempdir()?;
        let mut a = Archive::init(&dir.path().join("vault"), "lab")?;
        for step in order {
            if step == 2 {
                a.put_object(&b""[..])?;
                a.put_object(&b""[..])?;
            } else {
                let input = if step == 0 { &page } else { &late };
                assert_eq!(a.append(std::slice::from_ref(input))?.inserted, 1);
                assert_eq!(a.append(std::slice::from_ref(input))?.inserted, 0);
            }
            let inv = a.audit()?;
            if inv.cut == 2 && inv.object_revision == 0 {
                assert_eq!(inv.missing, vec![h.clone()]);
            }
            if inv.cut == 1 {
                assert!(!inv.is_complete());
            }
        }
        let bundle = dir.path().join("b");
        let inv = a.backup(&bundle)?;
        assert!(inv.is_complete());
        assert_eq!(
            (
                inv.resource_positions,
                inv.objects.len(),
                inv.object_revision
            ),
            (2, 1, 1)
        );
        independent(&bundle, true)?;
        assert_eq!(
            Archive::restore(&bundle, &dir.path().join("copy"))?.audit()?,
            inv
        );
    }
    Ok(())
}

#[test]
fn unknown_key_does_not_close_on_unrelated_put_or_cross_slot_evidence() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut a = Archive::init(&dir.path().join("vault"), "lab")?;
    a.append(&[capture("page", vec![item("a", None, Some(1))])])?;
    let h = a.put_object(&b"a"[..])?.hash;
    assert_eq!(a.audit()?.resource_gaps[0].reason, "unknown_content");
    a.append(&[binding("wrong", "b", &h)])?;
    let dest = dir.path().join("incomplete");
    let report = a.backup_point(&dest)?;
    assert!(report.inventory.missing.is_empty());
    assert!(!report.complete);
    assert_eq!(
        report
            .inventory
            .resource_gaps
            .iter()
            .map(|g| g.reason.as_str())
            .collect::<Vec<_>>(),
        ["unknown_content", "unresolved_target"]
    );
    independent(&dest, false)?;
    let mut copy = Archive::restore(&dest, &dir.path().join("salvage"))?;
    copy.append(&[binding("late", "a", &h)])?;
    assert_eq!(copy.audit()?.resource_gaps.len(), 1);
    let other = copy.put_object(&b"b"[..])?.hash;
    copy.append(&[binding("conflict", "a", &other)])?;
    assert_eq!(copy.audit()?.resource_gaps[0].reason, "binding_conflict");
    assert!(Archive::verify_complete_bundle(&dest).is_err());
    Ok(())
}

#[test]
fn known_identity_is_not_publication_and_bad_length_is_local_to_a_slot() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("vault");
    let mut a = Archive::init(&root, "lab")?;
    let h = sha256_hex(b"x");
    a.append(&[capture(
        "page",
        vec![item("a", Some(&h), Some(0)), item("b", Some(&h), Some(1))],
    )])?;
    assert_eq!(a.object_revision()?, 0);
    assert!(a.object(&h).is_err());
    let c = Connection::open(root.join("archive.db"))?;
    assert_eq!(
        c.query_row(
            "SELECT count(*) FROM blob_identities WHERE length(digest)=32",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        1
    );
    assert_eq!(a.audit()?.missing, std::slice::from_ref(&h));
    a.put_object(&b"x"[..])?;
    let inv = a.audit()?;
    assert_eq!(inv.resource_gaps.len(), 1);
    assert_eq!(inv.resource_gaps[0].slot.as_deref(), Some("a"));
    assert_eq!(inv.resource_gaps[0].reason, "length_conflict");
    let alt = a.put_object(&b"y"[..])?.hash;
    a.append(&[binding("other", "b", &alt)])?;
    let bundle = dir.path().join("mismatch");
    let inv = a.backup(&bundle)?;
    assert_eq!(inv.resource_gaps[1].reason, "binding_conflict");
    independent(&bundle, false)?;
    assert!(c
        .execute("UPDATE resource_declarations SET expected_bytes=1", [])
        .is_err());
    assert!(c.execute("DELETE FROM blob_publications", []).is_err());
    Ok(())
}

#[test]
fn invalid_contract_rolls_back_identity_and_fact_but_opaque_evidence_survives() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut a = Archive::init(&dir.path().join("a"), "lab")?;
    let good = capture("page", vec![item("a", Some(&"a".repeat(64)), None)]);
    for bad in [
        capture("bad", vec![item("a", None, None), item("a", None, None)]),
        capture("bad", vec![item("b", Some("bad"), None)]),
        capture("bad", vec![item("b", None, Some(-1))]),
        fact(
            "bad",
            "future",
            json!({"resources":{"version":2,"complete":true,"items":[]}}),
        ),
        fact(
            "bad",
            "statement",
            json!({"resources":{"version":1,"complete":true,"items":[]}}),
        ),
    ] {
        assert!(a.append(&[good.clone(), bad]).is_err());
        assert_eq!(a.head()?, 0);
    }
    let c = Connection::open(dir.path().join("a/archive.db"))?;
    assert_eq!(
        c.query_row("SELECT count(*) FROM blob_identities", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    a.append(&[
        fact("opaque", "future", json!({"hash":"b".repeat(64)})),
        fact(
            "partial",
            "future",
            json!({"resources":{"version":1,"complete":false,"items":[]}}),
        ),
        capture("none", vec![]),
        fact("broken", "attachment", json!({})),
    ])?;
    let bundle = dir.path().join("b");
    let inv = a.backup(&bundle)?;
    assert_eq!(inv.resource_gaps.len(), 3);
    assert!(inv
        .resource_gaps
        .iter()
        .all(|g| g.reason == "incomplete_inventory"));
    independent(&bundle, false)?;
    Ok(())
}

#[test]
fn full_checks_withhold_damaged_bytes_across_reopens_until_verified() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("vault");
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"original"[..])?.hash;
    let other = a.put_object(&b"healthy"[..])?.hash;
    let src = root.join("objects").join(&h[..2]).join(&h);
    let baseline = t.path().join("healthy");
    a.backup(&baseline)?;
    let reader = a.reader()?;
    assert_eq!(std::fs::read(&src)?, b"original");
    std::fs::write(&src, b"damaged!")?;
    assert!(a.audit().is_err());
    assert_eq!(a.quarantined_count()?, 1);
    assert!(reader.object(&h).is_err());
    assert!(reader.object(&other).is_ok());
    drop((reader, a));
    let mut a = Archive::open(&root)?;
    assert!(a.object(&h).is_err());
    assert!(a.backup(&t.path().join("bad")).is_err());
    assert!(Archive::verify_complete_bundle(&baseline).is_ok());
    assert_eq!(std::fs::read(&src)?, b"damaged!");
    std::fs::write(&src, b"original")?;
    assert!(a.object(&h).is_err());
    assert!(a.audit()?.is_complete());
    assert_eq!(a.quarantined_count()?, 0);
    assert!(a.object(&h).is_ok());
    std::fs::write(&src, b"damaged!")?;
    assert!(a.backup(&t.path().join("detected-by-backup")).is_err());
    assert!(a.object(&h).is_err());
    assert!(a.put_object(&b"original"[..]).is_err());
    assert_eq!(std::fs::read(&src)?, b"damaged!");
    std::fs::rename(&src, t.path().join("suspect"))?;
    assert!(a.audit().is_err());
    assert_eq!(a.put_object(&b"original"[..])?.hash, h);
    assert!(a.object(&h).is_ok());
    assert_eq!(a.object_revision()?, 2);
    Ok(())
}
