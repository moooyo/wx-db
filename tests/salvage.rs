use age::{secrecy::ExposeSecret, x25519};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use wx_db::{
    journal::schema::sha256_hex,
    protection::{self, GapCounts, Profile},
    Archive, Fact,
};

fn key(d: &Path) -> Result<PathBuf> {
    let path = d.join("key");
    fs::write(
        &path,
        x25519::Identity::generate().to_string().expose_secret(),
    )?;
    Ok(path)
}
fn fact(uid: &str, stream: &str, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&Fact {
        uid: uid.into(),
        record: uid.into(),
        account: "lab".into(),
        producer: "test".into(),
        generation: "one".into(),
        stream: stream.into(),
        version: 1,
        observed: 100,
        payload,
    })
    .unwrap()
}
fn file(root: &Path, hash: &str) -> PathBuf {
    root.join("objects").join(&hash[..2]).join(hash)
}
fn item(slot: &str, hash: Option<&str>) -> Value {
    let mut item = json!({"node":"root","slot":slot,"role":"file","representation":"original"});
    if let Some(h) = hash {
        item["hash"] = json!(h);
    }
    item
}

#[test]
fn salvage_keeps_the_new_cut_without_certifying_it_and_late_bytes_allow_strict_again() -> Result<()>
{
    let t = tempfile::tempdir()?;
    let d = t.path();
    let id = key(d)?;
    let repo = d.join("repo");
    let mut a = Archive::init(&d.join("a"), "lab")?;
    let old = a.protect(&repo, &id)?;
    let reader = a.reader()?;
    assert!(old.complete && old.profile == Profile::Strict);
    assert!(reader.protect_as(&repo, &id, Profile::Salvage).is_err());
    assert!(protection::verify_salvage(&repo, &old.point, &id, None).is_err());
    let hash = sha256_hex(b"late");
    a.append(&[fact("f","custom",json!({"resources":{"version":1,"complete":true,"items":[item("a",Some(&hash)),item("b",Some(&hash)),item("c",None)]}})),
        fact("chat","message",json!({"room":"r","sender":"x","order":1,"time":1,"text":"new"}))])?;
    assert!(a.protect(&repo, &id).is_err());
    let cut = reader.protect_as(&repo, &id, Profile::Salvage)?;
    assert_eq!(
        (cut.cut, cut.resource_positions, cut.verified_objects),
        (2, 3, 0)
    );
    assert_eq!(
        cut.gaps,
        GapCounts {
            missing_objects: 1,
            resource_gaps: 1,
            omitted_publications: 0
        }
    );
    assert!(!cut.complete && !cut.authorizes_reclamation);
    let report = d.join("exceptions");
    let checked = protection::verify_salvage(&repo, &cut.point, &id, Some(&report))?;
    assert_eq!(checked.gaps, cut.gaps);
    let raw = fs::read_to_string(&report)?;
    let gaps: Vec<Value> = raw
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(gaps.len(), 2);
    assert_eq!(
        gaps[0],
        json!({"point":cut.point,"kind":"resource","owner":"f","observation":"f","slot":"c","reason":"unknown_content"})
    );
    assert_eq!(
        gaps[1],
        json!({"point":cut.point,"kind":"unpublished","hash":hash})
    );
    assert!(protection::verify_salvage(&repo, &cut.point, &id, Some(&report)).is_err());
    assert_eq!(fs::read_to_string(&report)?, raw);
    assert!(protection::verify(&repo, &cut.point, &id).is_err());
    assert!(protection::drill(&repo, &cut.point, &id, "lab", 30).is_err());
    assert!(protection::diff(&repo, &old.point, &cut.point, &id).is_err());
    let target = d.join("restored");
    assert!(protection::restore(&repo, &cut.point, &id, &target).is_err());
    assert!(!target.exists());
    let (mut restored, r) =
        protection::restore_as(&repo, &cut.point, &id, &target, Profile::Salvage)?;
    assert!(!r.complete);
    assert_eq!(restored.audit()?, a.audit()?);
    assert_eq!(restored.raw("chat")?, a.raw("chat")?);
    restored.append(&[fact(
        "binding",
        "resource_binding",
        json!({"owner":"f","slot":"c","hash":hash}),
    )])?;
    let before = restored
        .reader()?
        .protect_as(&repo, &id, Profile::Salvage)?;
    assert_eq!(
        (before.gaps.missing_objects, before.gaps.resource_gaps),
        (1, 0)
    );
    restored.put_object(&b"late"[..])?;
    let complete = restored.protect(&repo, &id)?;
    assert!(complete.complete && complete.gaps == GapCounts::default());
    assert_eq!(before.cut, complete.cut);
    assert_eq!(complete.object_revision, before.object_revision + 1);
    assert_eq!(protection::verify(&repo, &old.point, &id)?.cut, 0);
    assert_eq!(
        protection::verify_salvage(&repo, &cut.point, &id, None)?.gaps,
        cut.gaps
    );
    Ok(())
}

#[test]
fn frozen_quarantines_become_fresh_missing_tickets_and_never_suppress_a_healthy_member(
) -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let id = key(d)?;
    let repo = d.join("repo");
    let root = d.join("a");
    let mut a = Archive::init(&root, "lab")?;
    let first = a.put_object(&b"first"[..])?;
    let second = a.put_object(&b"second"[..])?;
    let strict = a.protect(&repo, &id)?;
    fs::write(file(&root, &first.hash), b"wrong")?;
    fs::remove_file(file(&root, &second.hash))?;
    // Even explicit salvage does not swallow an unexpected read failure.
    assert!(a
        .reader()?
        .protect_as(&repo, &id, Profile::Salvage)
        .is_err());
    a.scrub(2, 100)?;
    let old = a.repair_request(&first.hash)?;
    let all = a.reader()?.protect_as(&repo, &id, Profile::Salvage)?;
    assert_eq!(all.verified_objects, 0);
    let (empty, _) =
        protection::restore_as(&repo, &all.point, &id, &d.join("empty"), Profile::Salvage)?;
    assert!(empty.store_available());
    assert_eq!(empty.quarantined_count()?, 2);
    let healthy = a.put_object(&b"third"[..])?;
    assert!(a.protect(&repo, &id).is_err());
    let r = a.reader()?.protect_as(&repo, &id, Profile::Salvage)?;
    assert_eq!(
        (
            r.object_revision,
            r.gaps.omitted_publications,
            r.new_objects,
            r.verified_objects
        ),
        (3, 2, 1, 1)
    );
    assert_eq!(a.repair_request(&first.hash)?, old);
    let report = d.join("report");
    protection::verify_salvage(&repo, &r.point, &id, Some(&report))?;
    let lines = fs::read_to_string(report)?;
    assert!(lines.contains("damaged") && lines.contains("missing") && !lines.contains(&old.ticket));
    assert!(protection::verify_member(&repo, &r.point, &id, &healthy.hash).is_err());
    let (mut b, _) =
        protection::restore_as(&repo, &r.point, &id, &d.join("new"), Profile::Salvage)?;
    assert_eq!(b.quarantined_count()?, 2);
    assert!(b.object(&first.hash).is_err());
    let mut text = String::new();
    b.object(&healthy.hash)?.read_to_string(&mut text)?;
    assert_eq!(text, "third");
    assert!(b
        .repair_from_point(&old, &repo, &strict.point, &id)
        .is_err());
    for obj in [first, second] {
        let req = b.repair_request(&obj.hash)?;
        assert_ne!(req.ticket, old.ticket);
        assert_eq!(req.ticket.len(), 32);
        b.repair_from_point(&req, &repo, &strict.point, &id)?;
    }
    assert_eq!(b.audit()?.object_revision, 3);
    assert!(b.protect(&repo, &id)?.complete);
    Ok(())
}

#[test]
fn no_salvage_downgrade_for_bad_storage_or_broken_fact_evidence() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let id = key(d)?;
    let repo = d.join("repo");
    let root = d.join("a");
    let mut a = Archive::init(&root, "lab")?;
    let obj = a.put_object(&b"original"[..])?;
    a.append(&[fact("open", "custom", json!({}))])?;
    let reader = a.reader()?;
    let protect = || reader.protect_as(&repo, &id, Profile::Salvage);
    fs::write(file(&root, &obj.hash), "tampered")?;
    assert!(protect().is_err());
    fs::write(file(&root, &obj.hash), "original")?;
    let marker = root.join("objects/.store");
    fs::rename(&marker, d.join("marker"))?;
    assert!(protect().is_err());
    fs::rename(d.join("marker"), marker)?;
    fs::write(root.join("objects/unknown"), "orphan")?;
    assert!(protect().is_err());
    fs::rename(root.join("objects/unknown"), d.join("saved"))?;
    let point = protect()?;
    assert_eq!(point.gaps.resource_gaps, 1);
    let db = rusqlite::Connection::open(root.join("archive.db"))?;
    db.execute("UPDATE source_bindings SET namespace='changed'", [])?;
    assert!(protect().is_err());
    assert_eq!(fs::read_dir(repo.join("roots"))?.count(), 1);
    Ok(())
}

#[test]
fn repeated_unresolved_bindings_keep_observation_identity_and_deduplicate_missing_keys(
) -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let id = key(d)?;
    let repo = d.join("repo");
    let mut a = Archive::init(&d.join("a"), "lab")?;
    let existing = a.put_object(&b"known"[..])?.hash;
    let absent = sha256_hex(b"other");
    let mut length = item("bad-size", Some(&existing));
    length["bytes"] = json!(100);
    let conflicting = item("conflict", Some(&existing));
    let bind = |uid: &str, owner: &str, slot: &str| {
        fact(
            uid,
            "resource_binding",
            json!({"owner":owner,"slot":slot,"hash":absent}),
        )
    };
    a.append(&[
        fact(
            "declared",
            "custom",
            json!({"resources":{"version":1,"complete":false,"items":[length,conflicting]}}),
        ),
        bind("different", "declared", "conflict"),
        bind("first", "future", "unknown"),
        bind("second", "future", "unknown"),
    ])?;
    let point = a.reader()?.protect_as(&repo, &id, Profile::Salvage)?;
    assert_eq!(
        point.gaps,
        GapCounts {
            missing_objects: 1,
            resource_gaps: 5,
            omitted_publications: 0
        }
    );
    let report = d.join("ledger");
    protection::verify_salvage(&repo, &point.point, &id, Some(&report))?;
    let rows: Vec<Value> = fs::read_to_string(report)?
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(rows.len(), 6);
    assert!(rows.iter().all(|r| r["point"] == point.point));
    assert_eq!(rows[0]["reason"], "incomplete_inventory");
    assert_eq!(rows[1]["reason"], "length_conflict");
    assert_eq!(rows[2]["reason"], "binding_conflict");
    assert_eq!(rows[3]["observation"], "first");
    assert_eq!(rows[4]["observation"], "second");
    assert_eq!(rows[5]["hash"], absent);
    Ok(())
}
