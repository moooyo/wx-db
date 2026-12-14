use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};
use uuid::Uuid;
use wx_db::{
    delivery,
    journal::Journal,
    recovery::{BackupPoint, BUNDLE_FORMAT},
    transfer, Archive, Fact,
};

fn fact(kind: &str, key: &str, v: i64, body: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "uid": format!("{kind}:{key}:{v}"),
        "producer": "test",
        "account": "owner",
        "generation": "one",
        "stream": kind,
        "record": key,
        "version": v,
        "observed": 100 + v,
        "payload": body
    }))
    .unwrap()
}

fn msg(key: &str, v: i64, text: &str) -> Vec<u8> {
    fact(
        "message",
        key,
        v,
        json!({"room": "r1", "sender": "peer", "time": 100 + v, "order": v, "text": text}),
    )
}

fn attachment(key: &str, target: &str, hash: &str) -> Vec<u8> {
    fact(
        "attachment",
        key,
        1,
        json!({"room": "r1", "target": target, "slot": key, "role": "original", "media_kind": "file", "hash": hash}),
    )
}

fn coverage(key: &str, start: &str, end: &str, state: &str) -> Vec<u8> {
    fact(
        "coverage",
        key,
        1,
        json!({"relation": "message", "start": start, "end": end, "policy": "owner-1", "state": state, "scanned": 1}),
    )
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn read_bundle_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/read_bundle.py")
}

fn run_read_bundle(bundle: &Path, require_complete: bool) -> std::process::Output {
    let mut cmd = Command::new("python3");
    cmd.arg("-I").arg(read_bundle_script()).arg(bundle);
    if require_complete {
        cmd.arg("--require-complete");
    }
    cmd.output().expect("python3 must run tools/read_bundle.py")
}

fn rewrite_manifest(bundle: &Path, mutate: impl FnOnce(&mut Value)) -> Result<()> {
    let path = bundle.join("manifest.json");
    let mut v: Value = serde_json::from_slice(&fs::read(&path)?)?;
    mutate(&mut v);
    fs::write(&path, serde_json::to_vec_pretty(&v)?)?;
    Ok(())
}

fn resign_database(bundle: &Path) -> Result<()> {
    let bytes = fs::read(bundle.join("facts.sqlite"))?;
    let hash = sha256_hex(&bytes);
    let len = bytes.len() as u64;
    rewrite_manifest(bundle, |m| {
        m["database"]["hash"] = json!(hash);
        m["database"]["bytes"] = json!(len);
    })
}

struct FailingReader {
    sent: bool,
}
impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.sent {
            self.sent = true;
            buf[0] = b'x';
            Ok(1)
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated read error",
            ))
        }
    }
}

#[test]
fn late_object_and_coverage_advance_distinct_revisions_at_same_fact_cut() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("archive");
    let mut a = Archive::init(&root, "owner")?;
    assert_eq!(a.head()?, 0);
    assert_eq!(a.object_revision()?, 0);
    assert_eq!(a.coverage_revision()?, 0);

    let m1 = msg("m1", 1, "first");
    let m1_anchor = Fact::parse(&m1)?.anchor();
    let payload1 = b"late arriving original one";
    let h1 = sha256_hex(payload1);
    let payload2 = b"second original";
    let h2 = sha256_hex(payload2);

    a.append(&[m1, attachment("s1", &m1_anchor, &h1)])?;
    assert_eq!(a.head()?, 2);
    assert_eq!(a.object_revision()?, 0);
    assert_eq!(a.coverage_revision()?, 0);

    // Backup 1: incomplete snapshot at fact cut 2, object_revision 0.
    let b1 = tmp.path().join("b1");
    let p1 = a.backup_point(&b1)?;
    assert_eq!(p1.source_incarnation, a.identity().incarnation);
    assert_eq!(p1.inventory.archive, a.identity().uid);
    assert!(p1.created_at_ms > 0);
    assert!(!p1.complete);
    assert!(!p1.is_complete());
    assert!(p1.require_complete().is_err());
    assert_eq!(p1.inventory.cut, 2);
    assert_eq!(p1.inventory.object_revision, 0);
    assert_eq!(p1.inventory.coverage_revision, 0);
    assert!(p1.inventory.objects.is_empty());
    assert_eq!(p1.inventory.missing, vec![h1.clone()]);
    assert_eq!(Archive::verify_bundle(&b1)?, p1);
    assert!(Archive::verify_complete_bundle(&b1).is_err());

    // Serialized BackupPoint keeps flattened Inventory keys and omits any false recovery_proof key.
    let p1_json = serde_json::to_value(&p1)?;
    assert_eq!(p1_json["cut"], 2);
    assert_eq!(p1_json["object_revision"], 0);
    assert_eq!(p1_json["coverage_revision"], 0);
    assert_eq!(p1_json["missing"], json!([h1]));
    assert_eq!(p1_json["complete"], false);
    assert!(p1_json["manifest_id"].is_string());
    assert!(p1_json.get("recovery_proof").is_none());

    // Failed object read must not advance object_revision.
    assert!(a.put_object(FailingReader { sent: false }).is_err());
    assert_eq!(a.object_revision()?, 0);

    // Late-arriving original advances object_revision under the exact same fact cut.
    let obj1 = a.put_object(&payload1[..])?;
    assert_eq!(obj1.hash, h1);
    assert_eq!(a.head()?, 2);
    assert_eq!(a.object_revision()?, 1);

    // Duplicate registration of the same object must NOT advance object_revision.
    assert_eq!(a.put_object(&payload1[..])?, obj1);
    assert_eq!(a.object_revision()?, 1);

    // Backup 2: same fact cut (2), now object_revision 1 and complete.
    let b2 = tmp.path().join("b2");
    let p2 = a.backup_point(&b2)?;
    assert_ne!(p2.manifest_id, p1.manifest_id);
    assert_eq!(p2.source_incarnation, a.identity().incarnation);
    assert_eq!(p2.inventory.cut, p1.inventory.cut);
    assert_eq!(p2.inventory.object_revision, 1);
    assert_eq!(p2.inventory.coverage_revision, 0);
    assert!(p2.complete);
    assert!(p2.is_complete());
    p2.require_complete()?;
    assert_eq!(p2.inventory.objects, vec![obj1.clone()]);
    assert!(p2.inventory.missing.is_empty());
    assert_eq!(Archive::verify_complete_bundle(&b2)?, p2);

    // Appending attachment (seq 3), coverage fact (seq 4), then regular message (seq 5):
    // coverage_revision must pin to seq 4 and stay at 4 after seq 5.
    a.append(&[
        attachment("s2", &m1_anchor, &h2),
        coverage("c1", "1", "10", "complete"),
        msg("m2", 1, "after coverage"),
    ])?;
    assert_eq!(a.head()?, 5);
    assert_eq!(a.object_revision()?, 1);
    assert_eq!(a.coverage_revision()?, 4);

    let obj2 = a.put_object(&payload2[..])?;
    assert_eq!(obj2.hash, h2);
    assert_eq!(a.object_revision()?, 2);

    let b3 = tmp.path().join("b3");
    let p3 = a.backup_point(&b3)?;
    assert_ne!(p3.manifest_id, p2.manifest_id);
    assert_eq!(p3.inventory.cut, 5);
    assert_eq!(p3.inventory.object_revision, 2);
    assert_eq!(p3.inventory.coverage_revision, 4);
    assert!(p3.complete);
    let mut expected_objs = vec![obj1, obj2];
    expected_objs.sort_by(|a, b| a.hash.cmp(&b.hash));
    assert_eq!(p3.inventory.objects, expected_objs);
    assert!(p3.inventory.missing.is_empty());

    // Archive::backup keeps returning Inventory equal to audit() while publishing a distinct manifest_id.
    let b4 = tmp.path().join("b4");
    let inv4 = a.backup(&b4)?;
    assert_eq!(inv4, p3.inventory);
    assert_eq!(inv4, a.audit()?);
    let p4 = Archive::verify_complete_bundle(&b4)?;
    assert_ne!(p4.manifest_id, p3.manifest_id);
    assert_eq!(p4.inventory, inv4);
    Ok(())
}

#[tokio::test]
async fn restore_preserves_archive_uid_and_journal_uids_with_new_incarnation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let queue_dir = tmp.path().join("queue");
    let origin_dir = tmp.path().join("origin");
    let partial_bundle = tmp.path().join("partial-bundle");
    let restored_dir = tmp.path().join("restored");
    let repaired_bundle = tmp.path().join("repaired-bundle");

    let mut journal = Journal::open(&queue_dir, "owner", "laptop")?;
    let mut origin = Archive::init(&origin_dir, "owner")?;
    let origin_id = origin.identity().clone();

    let msg_uid = journal
        .observe(
            "gen1",
            "message",
            "k1",
            &serde_json::to_vec(
                &json!({"room": "r1", "sender": "peer", "time": 10, "order": 1, "text": "hello"}),
            )?,
        )?
        .unwrap();
    let mut batch = Vec::new();
    delivery::write_batch(&journal, &mut batch)?;
    let receipt = delivery::receive(&mut origin, batch.as_slice())?;
    delivery::confirm(
        &mut journal,
        &origin_id.uid,
        &origin_id.incarnation,
        &receipt,
    )?;
    let anchor = Fact::parse(&origin.raw(&msg_uid)?.unwrap())?.anchor();

    let file_bytes = b"resumable journal original payload";
    let file_hash = sha256_hex(file_bytes);
    let att_uid = journal
        .observe(
            "gen1",
            "attachment",
            "a1",
            &serde_json::to_vec(&json!({
                "room": "r1",
                "target": anchor,
                "slot": "a1",
                "role": "original",
                "media_kind": "file",
                "hash": file_hash
            }))?,
        )?
        .unwrap();
    journal.stage_object(&att_uid, "a1", file_bytes)?;

    // Deliver only the attachment fact so the object is still missing at this cut.
    batch.clear();
    delivery::write_batch(&journal, &mut batch)?;
    let receipt = delivery::receive(&mut origin, batch.as_slice())?;
    delivery::confirm(
        &mut journal,
        &origin_id.uid,
        &origin_id.incarnation,
        &receipt,
    )?;

    let partial_point = origin.backup_point(&partial_bundle)?;
    assert!(!partial_point.complete);
    assert_eq!(partial_point.inventory.cut, 2);
    assert_eq!(partial_point.inventory.object_revision, 0);
    assert_eq!(partial_point.inventory.missing, vec![file_hash.clone()]);
    assert_eq!(partial_point.source_incarnation, origin_id.incarnation);

    // Restore preserves archive UID and exact journal observation UIDs while issuing a new incarnation.
    let mut restored = Archive::restore(&partial_bundle, &restored_dir)?;
    let restored_id = restored.identity().clone();
    assert_eq!(restored_id.uid, origin_id.uid);
    assert_ne!(restored_id.incarnation, origin_id.incarnation);
    assert_eq!(restored.audit()?, partial_point.inventory);
    assert_eq!(restored.raw(&msg_uid)?, origin.raw(&msg_uid)?);
    assert_eq!(restored.raw(&att_uid)?, origin.raw(&att_uid)?);

    // Producer reconciles to the restored incarnation and delivers the late original.
    let reoffer = journal.reconcile_destination(&restored_id.uid, &restored_id.incarnation, &[])?;
    assert_eq!(reoffer.reoffered_uids.len(), 2);

    for _ in 0..4 {
        let (a_side, b_side) = tokio::io::duplex(64 * 1024);
        let (a_read, a_write) = tokio::io::split(a_side);
        let (b_read, b_write) = tokio::io::split(b_side);
        let recv_id = restored_id.clone();
        let receiver =
            transfer::receive(recv_id, tokio::io::BufReader::new(b_read), b_write, |req| {
                let res = transfer::apply(&mut restored, req);
                async move { res }
            });
        let sender = transfer::send(
            &mut journal,
            &restored_id,
            tokio::io::BufReader::new(a_read),
            a_write,
        );
        let (sent, received) = tokio::join!(sender, receiver);
        received?;
        let progress = sent?;
        if progress.idle() {
            break;
        }
    }

    // Replayed facts deduplicated cleanly by original journal UID; late object advanced object_revision.
    assert_eq!(restored.head()?, 2);
    assert_eq!(restored.object_revision()?, 1);
    assert!(restored.audit()?.missing.is_empty());

    let repaired_point = restored.backup_point(&repaired_bundle)?;
    assert_eq!(repaired_point.inventory.archive, origin_id.uid);
    assert_eq!(repaired_point.source_incarnation, restored_id.incarnation);
    assert_ne!(
        repaired_point.source_incarnation,
        partial_point.source_incarnation
    );
    assert_ne!(repaired_point.manifest_id, partial_point.manifest_id);
    assert!(repaired_point.complete);
    assert_eq!(repaired_point.inventory.cut, 2);
    assert_eq!(repaired_point.inventory.object_revision, 1);
    assert_eq!(
        Archive::verify_complete_bundle(&repaired_bundle)?,
        repaired_point
    );
    Ok(())
}

#[test]
fn cross_validation_rejects_tampered_manifests_and_snapshots_in_rust_and_python() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("archive");
    let mut a = Archive::init(&root, "owner")?;

    let m1 = msg("m1", 1, "verified");
    let anchor = Fact::parse(&m1)?.anchor();
    let bytes = b"complete object payload";
    let obj = a.put_object(&bytes[..])?;
    let missing_hash = "d".repeat(64);
    a.append(&[
        m1,
        attachment("ok", &anchor, &obj.hash),
        coverage("cov", "1", "2", "complete"),
    ])?;

    let complete_bundle = tmp.path().join("complete");
    let complete_point: BackupPoint = a.backup_point(&complete_bundle)?;
    let mut expected_jsonl = Vec::new();
    a.export(&mut expected_jsonl)?;

    // Python independent reader accepts valid complete bundle with --require-complete.
    let py_ok = run_read_bundle(&complete_bundle, true);
    assert!(
        py_ok.status.success(),
        "read_bundle.py failed: {}",
        String::from_utf8_lossy(&py_ok.stderr)
    );
    assert_eq!(py_ok.stdout, expected_jsonl);

    // Create an honestly incomplete bundle at the next cut.
    a.append(&[attachment("missing", &anchor, &missing_hash)])?;
    let incomplete_bundle = tmp.path().join("incomplete");
    let incomplete_point = a.backup_point(&incomplete_bundle)?;
    assert!(!incomplete_point.complete);
    assert_eq!(incomplete_point.inventory.missing, vec![missing_hash]);
    let mut expected_incomplete_jsonl = Vec::new();
    a.export(&mut expected_incomplete_jsonl)?;

    // Python reader exports honestly incomplete bundle with stderr warning,
    // but refuses it under --require-complete without emitting stdout.
    let py_warn = run_read_bundle(&incomplete_bundle, false);
    assert!(
        py_warn.status.success(),
        "{}",
        String::from_utf8_lossy(&py_warn.stderr)
    );
    assert_eq!(py_warn.stdout, expected_incomplete_jsonl);
    assert!(String::from_utf8_lossy(&py_warn.stderr).contains("incomplete snapshot"));

    let py_strict = run_read_bundle(&incomplete_bundle, true);
    assert!(!py_strict.status.success());
    assert!(py_strict.stdout.is_empty());

    // Verify a matrix of tampered bundles fail BOTH Rust (verify_bundle + restore) and Python.
    let assert_rejected = |case_name: &str, bundle: &Path| {
        assert!(
            Archive::verify_bundle(bundle).is_err(),
            "Rust verify_bundle unexpectedly accepted: {case_name}"
        );
        let dest = tmp.path().join(format!("restore-{case_name}"));
        assert!(
            Archive::restore(bundle, &dest).is_err(),
            "Rust restore unexpectedly accepted: {case_name}"
        );
        assert!(
            !dest.exists(),
            "failed restore left destination behind: {case_name}"
        );
        let py = run_read_bundle(bundle, false);
        assert!(
            !py.status.success(),
            "Python read_bundle.py unexpectedly accepted: {case_name}"
        );
        assert!(
            py.stdout.is_empty(),
            "Python read_bundle.py emitted stdout on invalid bundle: {case_name}"
        );
    };

    type TamperMutator = Box<dyn Fn(&Path) -> Result<()>>;
    let tamper_cases: Vec<(&str, &Path, TamperMutator)> = vec![
        (
            "old_format_v2",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["format"] = json!("wx-archive-bundle-2");
                })
            }),
        ),
        (
            "invalid_manifest_id",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["manifest_id"] = json!("not-a-uuid");
                })
            }),
        ),
        (
            "wrong_source_incarnation",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["source_incarnation"] = json!(Uuid::new_v4().to_string());
                })
            }),
        ),
        (
            "zero_created_at",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["created_at_ms"] = json!(0);
                })
            }),
        ),
        (
            "wrong_object_revision",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["inventory"]["object_revision"] = json!(2);
                })
            }),
        ),
        (
            "wrong_coverage_revision",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["inventory"]["coverage_revision"] = json!(0);
                })
            }),
        ),
        (
            "wrong_cut",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["inventory"]["cut"] = json!(99);
                })
            }),
        ),
        (
            "unknown_extra_field",
            &complete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["recovery_proof"] = json!(Uuid::new_v4().to_string());
                })
            }),
        ),
        (
            "incomplete_marked_complete",
            &incomplete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["complete"] = json!(true);
                })
            }),
        ),
        (
            "incomplete_hides_missing",
            &incomplete_bundle,
            Box::new(|b| {
                rewrite_manifest(b, |m| {
                    m["complete"] = json!(true);
                    m["inventory"]["missing"] = json!([]);
                })
            }),
        ),
        (
            "missing_manifest",
            &complete_bundle,
            Box::new(|b| {
                fs::remove_file(b.join("manifest.json"))?;
                Ok(())
            }),
        ),
        (
            "corrupted_object_bytes",
            &complete_bundle,
            Box::new({
                let hash = obj.hash.clone();
                move |b| {
                    fs::write(b.join("objects").join(&hash[..2]).join(&hash), b"tampered")?;
                    Ok(())
                }
            }),
        ),
        (
            "missing_object_file",
            &complete_bundle,
            Box::new({
                let hash = obj.hash.clone();
                move |b| {
                    fs::remove_file(b.join("objects").join(&hash[..2]).join(&hash))?;
                    Ok(())
                }
            }),
        ),
        (
            "quarantined_member",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute("INSERT INTO quarantined_objects(blob_id,reason) SELECT blob_id,'damaged' FROM blob_publications", [])?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "declaration_dropped_after_snapshot",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute_batch(
                    "DROP TRIGGER resource_declarations_delete; DELETE FROM resource_declarations;",
                )?;
                drop(db);
                rewrite_manifest(b, |m| m["inventory"]["resource_positions"] = json!(0))?;
                resign_database(b)
            }),
        ),
        (
            "changed_resource_slot",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                let guard: String = db.query_row(
                    "SELECT sql FROM sqlite_schema WHERE name='resource_declarations_update'",
                    [],
                    |r| r.get(0),
                )?;
                db.execute_batch("DROP TRIGGER resource_declarations_update; UPDATE resource_declarations SET slot='other';")?;
                db.execute_batch(&guard)?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "db_object_revision_counter_drift",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute(
                    "UPDATE object_revisions SET revision=2 WHERE singleton=1",
                    [],
                )?;
                drop(db);
                rewrite_manifest(b, |m| {
                    m["inventory"]["object_revision"] = json!(2);
                })?;
                resign_database(b)
            }),
        ),
        (
            "db_source_maintenance",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute_batch("UPDATE maintenance SET cycle=1")?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "db_source_generation",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute_batch("UPDATE local_copies SET generation=2")?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "db_source_version",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute_batch(
                    "UPDATE local_copies SET version=2; UPDATE maintenance SET health_revision=0",
                )?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "db_schema_v2_rejected",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.pragma_update(None, "user_version", 2)?;
                drop(db);
                resign_database(b)
            }),
        ),
        (
            "db_source_binding_mismatch",
            &complete_bundle,
            Box::new(|b| {
                let db = Connection::open(b.join("facts.sqlite"))?;
                db.execute(
                    "UPDATE source_bindings SET namespace='tampered' WHERE producer='test' AND generation='one'",
                    [],
                )?;
                drop(db);
                resign_database(b)
            }),
        ),
    ];

    for (name, base, mutate) in tamper_cases {
        let dir = tmp.path().join(format!("tamper-{name}"));
        copy_dir_all(base, &dir)?;
        mutate(&dir)?;
        assert_rejected(name, &dir);
    }

    // Confirm the original untouched bundle still verifies cleanly.
    let manifest_text = fs::read_to_string(complete_bundle.join("manifest.json"))?;
    let manifest_json: Value = serde_json::from_str(&manifest_text)?;
    assert_eq!(manifest_json["format"], BUNDLE_FORMAT);
    assert_eq!(manifest_json["manifest_id"], complete_point.manifest_id);
    assert_eq!(
        Archive::verify_complete_bundle(&complete_bundle)?,
        complete_point
    );
    Ok(())
}

#[test]
fn v2_archive_database_is_rejected_without_modification() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("legacy-v2");
    fs::create_dir_all(&root)?;
    let db_path = root.join("archive.db");
    let db = Connection::open(&db_path)?;
    db.pragma_update(None, "application_id", 0x57584442i64)?;
    db.pragma_update(None, "user_version", 2i64)?;
    db.execute_batch(
        "CREATE TABLE identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), uid TEXT NOT NULL, account TEXT NOT NULL, incarnation TEXT NOT NULL) STRICT;\
         CREATE TABLE facts(seq INTEGER PRIMARY KEY, uid TEXT NOT NULL UNIQUE, producer TEXT NOT NULL, generation TEXT NOT NULL, stream TEXT NOT NULL, record TEXT NOT NULL, version INTEGER NOT NULL CHECK(version>0), observed INTEGER NOT NULL, raw BLOB NOT NULL) STRICT;\
         CREATE TABLE objects(hash TEXT PRIMARY KEY, bytes INTEGER NOT NULL CHECK(bytes>=0)) STRICT;",
    )?;
    db.execute(
        "INSERT INTO identity VALUES(1,?1,'owner',?2)",
        [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()],
    )?;
    drop(db);

    assert!(Archive::open(&root).is_err());

    // Database must remain unmodified at user_version = 2.
    let check = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let version: i64 = check.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert_eq!(version, 2);
    Ok(())
}

#[test]
fn cli_backup_and_encrypted_wrapper_expose_manifest_id_and_reject_incomplete_cuts() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("archive");
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&scratch)?;

    let mut a = Archive::init(&root, "owner")?;
    let origin_id = a.identity().clone();
    let m1 = msg("m1", 1, "cli check");
    let anchor = Fact::parse(&m1)?.anchor();
    let payload = b"cli object bytes";
    let hash = sha256_hex(payload);
    a.append(&[
        m1,
        attachment("a1", &anchor, &hash),
        coverage("c1", "1", "1", "complete"),
    ])?;
    drop(a);

    // CLI backup on incomplete cut returns manifest_id + complete=false + missing list.
    let cli_partial = tmp.path().join("cli-partial");
    let out = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(&root)
        .arg("backup")
        .arg(&cli_partial)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let partial_json: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(partial_json["cut"], 3);
    assert_eq!(partial_json["object_revision"], 0);
    assert_eq!(partial_json["coverage_revision"], 3);
    assert_eq!(partial_json["complete"], false);
    assert_eq!(partial_json["missing"], json!([hash]));
    assert_eq!(partial_json["source_incarnation"], origin_id.incarnation);
    assert!(partial_json["manifest_id"].is_string());
    assert!(partial_json.get("recovery_proof").is_none());

    // encrypted_backup.py must refuse an incomplete cut without creating the destination file.
    let encrypted_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/encrypted_backup.py");
    let rejected_copy = tmp.path().join("rejected.tar.age");
    let enc_fail = Command::new("python3")
        .arg("-I")
        .arg(&encrypted_script)
        .arg("--binary")
        .arg(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--work-dir")
        .arg(&scratch)
        .arg("backup")
        .arg(&rejected_copy)
        .arg("--root")
        .arg(&root)
        .arg("--recipient")
        .arg("age1syntheticrecipient")
        .output()?;
    assert!(!enc_fail.status.success());
    assert!(!rejected_copy.exists());

    // Publish the late original without adding facts, then verify CLI backup + encrypted wrapper.
    let mut a = Archive::open(&root)?;
    a.put_object(&payload[..])?;
    drop(a);

    let cli_complete = tmp.path().join("cli-complete");
    let out = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(&root)
        .arg("backup")
        .arg(&cli_complete)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let complete_json: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(complete_json["cut"], 3);
    assert_eq!(complete_json["object_revision"], 1);
    assert_eq!(complete_json["coverage_revision"], 3);
    assert_eq!(complete_json["complete"], true);
    assert_eq!(complete_json["missing"], json!([]));
    assert_ne!(complete_json["manifest_id"], partial_json["manifest_id"]);

    // Exercise encrypted_backup.py backup -> verify -> restore using a local synthetic age stub.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_bin = tmp.path().join("fake-bin");
        fs::create_dir_all(&fake_bin)?;
        let stub = fake_bin.join("age");
        fs::write(
            &stub,
            r#"#!/usr/bin/env python3
import sys
args = sys.argv[1:]
if args == ['-r', 'age1syntheticrecipient']:
    sys.stdout.buffer.write(b'FAKEAGE1' + sys.stdin.buffer.read())
elif len(args) == 4 and args[0] == '-d' and args[1] == '-i':
    with open(args[3], 'rb') as f:
        data = f.read()
    assert data.startswith(b'FAKEAGE1')
    sys.stdout.buffer.write(data[8:])
else:
    sys.exit(2)
"#,
        )?;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o700))?;
        let path_env = format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let identity_file = tmp.path().join("identity.txt");
        fs::write(&identity_file, b"synthetic-identity\n")?;
        let archive_copy = tmp.path().join("complete.tar.age");

        let enc_ok = Command::new("python3")
            .arg("-I")
            .arg(&encrypted_script)
            .arg("--binary")
            .arg(env!("CARGO_BIN_EXE_wx-db"))
            .arg("--work-dir")
            .arg(&scratch)
            .arg("backup")
            .arg(&archive_copy)
            .arg("--root")
            .arg(&root)
            .arg("--recipient")
            .arg("age1syntheticrecipient")
            .env("PATH", &path_env)
            .output()?;
        assert!(
            enc_ok.status.success(),
            "{}",
            String::from_utf8_lossy(&enc_ok.stderr)
        );
        let enc_report: Value = serde_json::from_slice(&enc_ok.stdout)?;
        assert_eq!(enc_report["encrypted_cut"], 3);
        assert_eq!(enc_report["object_revision"], 1);
        assert_eq!(enc_report["coverage_revision"], 3);
        assert_eq!(enc_report["complete"], true);
        assert_eq!(enc_report["objects"], 1);
        assert_eq!(enc_report["source_incarnation"], origin_id.incarnation);
        assert!(enc_report.get("recovery_proof").is_none());

        let ver_ok = Command::new("python3")
            .arg("-I")
            .arg(&encrypted_script)
            .arg("--binary")
            .arg(env!("CARGO_BIN_EXE_wx-db"))
            .arg("--work-dir")
            .arg(&scratch)
            .arg("verify")
            .arg(&archive_copy)
            .arg("--identity")
            .arg(&identity_file)
            .env("PATH", &path_env)
            .output()?;
        assert!(
            ver_ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ver_ok.stderr)
        );
        let ver_report: Value = serde_json::from_slice(&ver_ok.stdout)?;
        assert_eq!(
            ver_report["manifest"]["manifest_id"],
            enc_report["manifest_id"]
        );
        assert_eq!(ver_report["manifest"]["object_revision"], 1);
        assert_eq!(ver_report["manifest"]["coverage_revision"], 3);
        assert_ne!(ver_report["archive"]["incarnation"], origin_id.incarnation);
        assert_eq!(ver_report["archive"]["uid"], origin_id.uid);

        let restored_root = tmp.path().join("enc-restored");
        let res_ok = Command::new("python3")
            .arg("-I")
            .arg(&encrypted_script)
            .arg("--binary")
            .arg(env!("CARGO_BIN_EXE_wx-db"))
            .arg("--work-dir")
            .arg(&scratch)
            .arg("restore")
            .arg(&archive_copy)
            .arg("--identity")
            .arg(&identity_file)
            .arg("--root")
            .arg(&restored_root)
            .env("PATH", &path_env)
            .output()?;
        assert!(
            res_ok.status.success(),
            "{}",
            String::from_utf8_lossy(&res_ok.stderr)
        );
        let restored = Archive::open(&restored_root)?;
        assert_eq!(restored.identity().uid, origin_id.uid);
        assert_ne!(restored.identity().incarnation, origin_id.incarnation);
        assert_eq!(restored.object_revision()?, 1);
        assert_eq!(restored.coverage_revision()?, 3);
    }

    Ok(())
}
