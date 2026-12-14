use age::{secrecy::ExposeSecret, x25519};
use anyhow::Result;
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
};
use wx_db::{protection, scrub::Progress, Archive};

fn path(root: &Path, h: &str) -> PathBuf {
    root.join("objects").join(&h[..2]).join(h)
}

#[test]
fn frozen_cut_restarts_and_one_large_original_makes_progress() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    for (n, b) in [(0, 1), (257, 1), (1, 0)] {
        assert!(a.plan_scrub(n, b).is_err());
    }
    let empty = a.scrub(1, 1)?;
    assert_eq!(empty.status.progress, Progress::default());
    assert!(!empty.cycle_finished);
    for item in ["oversize", "bb", "c"] {
        a.put_object(item.as_bytes())?;
    }
    let r = a.scrub(32, 3)?;
    assert_eq!(
        (r.checked, r.bytes_read, r.status.progress.through),
        (1, 8, 3)
    );
    assert!(!r.cycle_finished);
    a.put_object(&b"new"[..])?;
    drop(a);
    let mut a = Archive::open(&root)?;
    let r = a.scrub(32, 3)?;
    assert!(r.cycle_finished);
    let p = r.status.progress;
    assert_eq!(
        (r.checked, r.bytes_read, p.cycle, p.cursor, p.through),
        (2, 3, 1, 3, 3)
    );
    assert!(p.checked_ms > 0);
    let r = a.scrub(2, 64)?;
    let p = r.status.progress;
    assert_eq!((r.checked, p.cycle, p.cursor, p.through), (2, 2, 2, 4));
    assert_eq!(a.health_revision()?, 0);
    Ok(())
}

#[test]
fn damage_is_persistent_and_only_explicit_reverification_clears_it() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let x = a.put_object(&b"123"[..])?.hash;
    let y = a.put_object(&b"two"[..])?.hash;
    let z = a.put_object(&b"three"[..])?.hash;
    fs::write(path(&root, &x), b"321")?;
    fs::write(path(&root, &y), b"t")?;
    fs::remove_file(path(&root, &z))?;
    let r = a.scrub(32, 99)?;
    assert_eq!(r.damaged, [x.clone(), y.clone()]);
    assert_eq!(r.missing, std::slice::from_ref(&z));
    assert_eq!(r.status.progress.faults, 3);
    assert_eq!(r.status.health_revision, 3);
    assert_eq!(r.bytes_read, 3);
    assert_eq!(a.scrub(32, 99)?.status.health_revision, 3);
    drop(a);
    let mut a = Archive::open(&root)?;
    for (h, bytes) in [(&x, "123"), (&y, "two"), (&z, "three")] {
        fs::write(path(&root, h), bytes)?;
        assert!(a.object(h).is_err());
        assert!(a.reader()?.object(h).is_err());
    }
    let r = a.scrub(32, 99)?;
    assert_eq!(r.status.progress.faults, 0);
    assert_eq!(r.status.quarantined, 3);
    a.audit()?;
    assert_eq!(a.health_revision()?, 6);
    assert_eq!(a.quarantined_count()?, 0);
    Ok(())
}

#[test]
fn wrong_or_absent_volume_never_creates_a_replacement_or_records_loss() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"hello"[..])?.hash;
    let ready = a.plan_scrub(1, 1)?.check()?;
    let dir = root.join("objects");
    let original = t.path().join("unmounted");
    fs::rename(&dir, &original)?;
    assert!(a.apply_scrub(ready).is_err());
    drop(a);
    let mut a = Archive::open(&root)?;
    assert!(!a.scrub_status()?.store_available);
    assert_eq!(a.head()?, 0);
    assert!(a.audit().is_err());
    assert!(a.put_object(&b"hello"[..]).is_err());
    assert!(!dir.exists());
    fs::create_dir(&dir)?;
    fs::write(dir.join(".store"), "wrong")?;
    assert!(a.scrub(1, 4).is_err());
    assert!(a.backup(&t.path().join("bundle")).is_err());
    assert!(a.object(&h).is_err());
    assert_eq!(a.quarantined_count()?, 0);
    assert_eq!(a.scrub_status()?.progress, Progress::default());
    fs::rename(dir.clone(), t.path().join("wrong"))?;
    fs::rename(original, dir)?;
    assert!(a.scrub(1, 1)?.cycle_finished);
    Ok(())
}

#[test]
fn stale_file_version_and_cursor_results_roll_back_the_entire_batch() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"xyz"[..])?.hash;
    let other = a.put_object(&b"abc"[..])?.hash;
    fs::write(path(&root, &h), "bad")?;
    let reader = a.reader()?;
    let check = || reader.plan_scrub(2, 20)?.check();
    let stale = check()?;
    let p = path(&root, &other);
    fs::rename(&p, t.path().join("old"))?;
    fs::write(&p, "abc")?;
    assert!(a.apply_scrub(stale).is_err());
    let stale = check()?;
    let db = Connection::open(root.join("archive.db"))?;
    db.execute("UPDATE local_copies SET version=version+1 WHERE blob_id=(SELECT blob_id FROM blob_publications WHERE revision=2)",[])?;
    assert!(a.apply_scrub(stale).is_err());
    db.execute_batch("CREATE TRIGGER fail BEFORE UPDATE OF cursor ON maintenance BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    assert!(a.scrub(2, 20).is_err());
    assert_eq!(a.quarantined_count()?, 0);
    assert_eq!(a.health_revision()?, 1);
    assert_eq!(a.scrub_status()?.progress, Progress::default());
    db.execute_batch("DROP TRIGGER fail;")?;
    let stale = check()?;
    assert_eq!(a.apply_scrub(check()?)?.status.quarantined, 1);
    assert!(a.apply_scrub(stale).is_err());
    Ok(())
}

#[test]
fn io_failure_is_not_proof_of_loss() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"file"[..])?.hash;
    let shard = root.join("objects").join(&h[..2]);
    fs::rename(&shard, t.path().join("old"))?;
    fs::write(shard, "not a directory")?;
    let r = a.scrub(1, 1)?;
    assert_eq!(r.inconclusive, [h]);
    assert_eq!(r.status.progress.errors, 1);
    assert_eq!(r.status.quarantined, 0);
    Ok(())
}

#[test]
fn both_restores_reset_local_state_and_bind_a_new_store() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let root = d.join("a");
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"123"[..])?.hash;
    fs::write(path(&root, &h), "321")?;
    a.scrub(1, 1)?;
    let stale = a.plan_scrub(1, 1)?.check()?;
    let ticket = a.repair_request(&h)?;
    a.repair(&ticket, &b"123"[..])?;
    assert!(a.apply_scrub(stale).is_err());
    assert_eq!(a.quarantined_count()?, 0);
    assert!(a.health_revision()? > 0);
    let bundle = d.join("bundle");
    a.backup(&bundle)?;
    let repo = d.join("repo");
    let key = d.join("key");
    fs::write(
        &key,
        x25519::Identity::generate().to_string().expose_secret(),
    )?;
    let point = a.protect(&repo, &key)?.point;
    for (name, mut restored) in [
        ("plain", Archive::restore(&bundle, &d.join("plain"))?),
        (
            "protected",
            protection::restore(&repo, &point, &key, &d.join("protected"))?.0,
        ),
    ] {
        let marker = fs::read_to_string(d.join(name).join("objects/.store"))?;
        assert_eq!(marker, restored.identity().incarnation);
        assert_ne!(marker, a.identity().incarnation);
        assert_eq!(restored.scrub_status()?.progress, Progress::default());
        assert_eq!(restored.health_revision()?, 0);
        assert!(restored.apply_scrub(a.plan_scrub(1, 1)?.check()?).is_err());
        assert!(restored.scrub(1, 1)?.cycle_finished);
    }
    assert_eq!(a.scrub_status()?.progress.faults, 1);
    Ok(())
}
