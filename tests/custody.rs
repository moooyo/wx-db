use anyhow::Result;
use rusqlite::Connection;
use std::{fs, io::Read};
use wx_db::{
    journal::{schema::sha256_hex, Journal, ReceiptClass},
    Archive,
};

#[test]
fn installed_bytes_survive_registration_rollback_without_false_success() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let db = Connection::open(root.join("archive.db"))?;
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON blob_publications BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    let data = b"verified but unregistered";
    let h = sha256_hex(data);
    assert!(a.put_object(&data[..]).is_err());
    assert!(root.join("objects").join(&h[..2]).join(&h).exists());
    assert_eq!(a.object_revision()?, 0);
    assert_eq!(a.pending_installs()?, 1);
    assert!(a.object(&h).is_err());
    assert!(a.backup(&t.path().join("unfinished")).is_err());
    drop(a);
    db.execute_batch("DROP TRIGGER fail;")?;
    let a = Archive::open(&root)?;
    assert_eq!(a.pending_installs()?, 0);
    assert_eq!(a.object_revision()?, 1);
    assert!(a.custody()?.clean());
    drop(a);
    let mut a = Archive::open(&root)?;
    a.put_object(&data[..])?;
    assert_eq!(a.audit()?.object_revision, 1);
    Ok(())
}

#[test]
fn sealed_prefix_and_unowned_files_never_count_as_publications() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    drop(Archive::init(&root, "lab")?);
    let db = Connection::open(root.join("archive.db"))?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let h = sha256_hex(b"complete");
    fs::create_dir(root.join("pending"))?;
    let scratch = root.join("pending").join(format!("{token}.tmp"));
    fs::write(&scratch, b"comp")?;
    db.execute(
        "INSERT INTO install_intents(token,source,digest,bytes) VALUES(?,'put',?,8)",
        rusqlite::params![token, hex::decode(&h)?],
    )?;
    let a = Archive::open(&root)?;
    assert!(a.object(&h).is_err());
    assert_eq!(a.pending_installs()?, 1);
    assert_eq!(a.object_revision()?, 0);
    assert!(!a.custody()?.clean());
    drop(a);
    fs::write(scratch, b"complete")?;
    let a = Archive::open(&root)?;
    assert_eq!(a.object_revision()?, 1);
    let unknown = sha256_hex(b"orphan");
    let dir = root.join("objects").join(&unknown[..2]);
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(&unknown), b"orphan")?;
    let report = a.custody()?;
    assert_eq!((report.unregistered, report.unregistered_bytes), (1, 6));
    assert!(a.object(&unknown).is_err());
    assert!(a.audit().is_err());
    assert!(a.backup(&t.path().join("b")).is_err());
    assert_eq!(fs::read(dir.join(&unknown))?, b"orphan");
    Ok(())
}

#[test]
fn journal_recovers_only_the_committed_staging_intent() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut j = Journal::open(t.path(), "lab", "mac")?;
    let obs = j.observe("one", "file", "one", b"source")?.unwrap();
    let db = Connection::open(j.db_path())?;
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON object_obligations BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    assert!(j.stage_object(&obs, "slot", b"data").is_err());
    assert_eq!(j.diagnostics()?.staged_object_bytes, 0);
    assert_eq!(j.diagnostics()?.reserved_object_bytes, 4);
    assert_eq!(j.diagnostics()?.staging_intents, 1);
    assert!(j.pending_objects(1)?.is_empty());
    assert!(!j.audit()?.issues.is_empty());
    drop(j);
    db.execute_batch("DROP TRIGGER fail;")?;
    for _ in 0..2 {
        let j = Journal::open(t.path(), "lab", "mac")?;
        assert_eq!(j.diagnostics()?.staged_object_bytes, 4);
        assert_eq!(j.diagnostics()?.reserved_object_bytes, 0);
        assert_eq!(j.diagnostics()?.staging_intents, 0);
        let staged = j.pending_objects(2)?;
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].observation_uid, obs);
        assert_eq!(staged[0].slot, "slot");
        assert_eq!(
            j.object_obligation_events(&staged[0].obligation_id)?.len(),
            1
        );
        assert!(j.audit()?.issues.is_empty());
    }
    Ok(())
}

#[test]
fn same_instance_repair_requires_verified_source_and_current_ticket() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let id = a.identity().clone();
    let mut j = Journal::open(&t.path().join("mac"), "lab", "mac")?;
    let data = b"original";
    let h = a.put_object(&data[..])?.hash;
    let path = root.join("objects").join(&h[..2]).join(&h);
    let obs = j.observe("g", "file", "row", b"test")?.unwrap();
    let staged = j.stage_object(&obs, "slot", data)?;
    j.ack(&id.uid, &id.incarnation, &[obs])?;
    fs::write(&path, b"damaged!")?;
    assert!(a.audit().is_err());
    let request = a.repair_request(&h)?;
    assert!(j.repair_source(&request, &id.uid, &id.incarnation).is_err());
    j.ack_objects(
        &id.uid,
        &id.incarnation,
        ReceiptClass::ObjectVerified,
        &[staged.obligation_id],
    )?;
    assert!(j.repair_source(&request, &id.uid, "other").is_err());
    assert!(a.repair(&request, &b"bad"[..]).is_err());
    assert_eq!(fs::read(&path)?, b"damaged!");
    let src = j.repair_source(&request, &id.uid, &id.incarnation)?;
    let db = Connection::open(root.join("archive.db"))?;
    db.execute_batch("CREATE TRIGGER fail BEFORE DELETE ON quarantined_objects BEGIN SELECT RAISE(ABORT,'repair commit'); END;")?;
    assert!(a.repair(&request, src).is_err());
    assert!(a.object(&h).is_err());
    drop(a);
    db.execute_batch("DROP TRIGGER fail;")?;
    let mut a = Archive::open(&root)?;
    assert_eq!(a.pending_installs()?, 0);
    assert_eq!(a.custody()?.preserved_suspects, 1);
    let saved = fs::read_dir(root.join("suspect"))?.next().unwrap()?.path();
    assert_eq!(fs::read(saved)?, b"damaged!");
    assert_eq!(a.identity(), &id);
    assert_eq!(a.object_revision()?, 1);
    let mut got = Vec::new();
    a.object(&h)?.read_to_end(&mut got)?;
    assert_eq!(got, data);
    fs::remove_file(path)?;
    assert!(a.audit().is_err());
    let second = a.repair_request(&h)?;
    assert!(second.generation > request.generation && second.version > request.version);
    assert!(a.repair(&request, &data[..]).is_err());
    a.repair(&second, j.repair_source(&second, &id.uid, &id.incarnation)?)?;
    assert!(a.audit()?.is_complete());
    assert_eq!(a.object_revision()?, 1);
    assert!(j.pending_objects(2)?.is_empty());
    assert_eq!(j.diagnostics()?.pending_items, 0);
    Ok(())
}
