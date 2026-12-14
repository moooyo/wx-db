use super::*;
use age::{secrecy::ExposeSecret, x25519};
use std::path::PathBuf;

fn identity(dir: &Path) -> Result<PathBuf> {
    let path = dir.join("key");
    fs::write(
        &path,
        x25519::Identity::generate().to_string().expose_secret(),
    )?;
    Ok(path)
}

#[test]
fn append_after_freeze_is_in_next_point_only_and_repairs_are_fenced() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let d = temp.path();
    let repo = d.join("repo");
    let key = identity(d)?;
    let mut a = Archive::init(&d.join("source"), "lab")?;
    a.put_object(&b"one"[..])?;
    let reader = a.reader()?;
    let row=br#"{"account":"lab","producer":"mac","generation":"test","record":"row","uid":"late","stream":"message","observed":1,"version":1,"payload":{}}"#;
    let before = reader.protect_inner(&repo, &key, Profile::Strict, Progress::default(), || {
        a.append(&[row.to_vec()])?;
        a.put_object(&b"two"[..])?;
        assert!(a.copy_fence.try_write().is_err());
        Ok(())
    })?;
    assert_eq!((before.cut, before.object_revision), (0, 1));
    assert!(a.copy_fence.try_write().is_ok());
    let after = a.protect(&repo, &key)?;
    assert_eq!((after.cut, after.object_revision), (1, 2));
    let delta = diff(&repo, &before.point, &after.point, &key)?;
    assert_eq!((delta.facts_added, delta.objects_added), (1, 1));
    let (old, _) = restore(&repo, &before.point, &key, &d.join("old"))?;
    assert!(old.raw("late")?.is_none());
    assert_eq!(old.audit()?.objects.len(), 1);
    Ok(())
}

#[test]
fn recheck_drill_needs_every_member_but_never_changes_evidence_or_repairs_the_repo() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let d = temp.path();
    let source = d.join("source");
    let repo = d.join("repo");
    let key = identity(d)?;
    let mut a = Archive::init(&source, "lab")?;
    let h = a.put_object(&b"first"[..])?.hash;
    a.put_object(&b"second"[..])?;
    let pin = a.protect(&repo, &key)?.point;
    let drill = a.record_drill(&repo, &pin, &key, "test", 300)?;
    let id = &drill.drill_id;
    let head = a.head()?;
    drop(a);

    let full = Archive::open_owner(&source, u64::MAX)?;
    let err = full
        .reader()?
        .recheck_drill(id, &repo, &pin, &key)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::StorageFull
    );
    drop(full);

    let a = Archive::open_owner(&source, 0)?;
    let reader = a.reader()?;
    let check = || reader.recheck_drill(id, &repo, &pin, &key);
    let store = Store::open(&repo, &key, false)?;
    assert!(check().is_err()); // Non-blocking repository lock.
    let root = store.root(&pin)?;
    let second = member::locate(&store, &root.index, 2, 2)?.stored.id;
    let path = repo
        .join("data")
        .join(&second[..2])
        .join(&second[2..4])
        .join(format!("{second}.age"));
    drop(store);
    fs::rename(&repo, d.join("offline"))?;
    assert!(check().is_err());
    assert!(!repo.exists());
    fs::rename(d.join("offline"), &repo)?;
    let original = fs::read(&path)?;
    let mut damaged = original.clone();
    *damaged.last_mut().unwrap() ^= 1;
    fs::write(&path, &damaged)?;
    assert!(a.check_drill_member(id, &repo, &pin, &key, &h).is_ok());
    assert!(check().is_err());
    assert_eq!(fs::read(&path)?, damaged);
    assert_eq!(a.space_status()?.in_flight_bytes, 0);
    fs::write(path, original)?;
    let cancelled = reader
        .recheck_drill_with_progress(id, &repo, &pin, &key, || false)
        .unwrap_err();
    assert!(cancelled.to_string().contains("cancelled"));
    assert_eq!(a.space_status()?.in_flight_bytes, 0);
    assert_eq!(check()?, drill.point);
    assert_eq!(a.space_status()?.in_flight_bytes, 0);
    assert_eq!(a.head()?, head);
    let evidence = a.drill_status(id)?;
    assert_eq!(evidence.state, EvidenceState::Current);
    assert_eq!(evidence.drill.expires_ms, drill.expires_ms);
    assert!(!evidence.authorizes_reclamation && !evidence.independent_domain_verified);
    Ok(())
}

#[test]
fn segment_boundary_reuses_full_group_and_freezes_different_tails() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let store = Store::open(&temp.path().join("repo"), &identity(temp.path())?, true)?;
    let archive = Uuid::new_v4().to_string();
    let record = Member {
        revision: 1,
        hash: "a".repeat(64),
        bytes: 0,
        codec: "raw".into(),
        stored: Ref {
            id: "b".repeat(64),
            hash: "a".repeat(64),
            bytes: 0,
            cipher: Object {
                hash: "c".repeat(64),
                bytes: 222,
            },
        },
    };
    let mut record = record;
    let mut first = None;
    let mut previous_tail = None;
    for count in [SEGMENT, SEGMENT + 1, SEGMENT + 2] {
        let mut segments = Segments::new(&store, &archive)?;
        record.revision = 2;
        assert!(segments.push(&record).is_err());
        for n in 1..=count {
            record.revision = n;
            segments.push(&record)?;
            assert!(segments.buffer.len() < (SEGMENT * LINE) as usize);
        }
        let index = segments.finish()?;
        assert_eq!(
            member::locate(&store, &index, count, count)?.revision,
            count
        );
        assert!(member::locate(&store, &index, count, count + 1).is_err());
        let mut bytes = vec![];
        store.read(&index, 2 * LINE, &mut bytes)?;
        let mut rows = bytes.as_slice();
        let full: Ref = read_line(&mut rows)?;
        if let Some(prior) = &first {
            assert_eq!(prior, &full);
        }
        let mut data = vec![];
        store.read(&full, SEGMENT * LINE, &mut data)?;
        let mut lines = data.as_slice();
        for n in 1..=SEGMENT {
            assert_eq!(read_line::<Member>(&mut lines)?.revision, n);
        }
        assert!(lines.is_empty());
        first = Some(full);
        if count > SEGMENT {
            let tail: Ref = read_line(&mut rows)?;
            assert_ne!(previous_tail.as_ref(), Some(&tail));
            previous_tail = Some(tail);
        }
        assert!(rows.is_empty());
    }
    Ok(())
}

#[test]
fn interrupted_index_publication_does_not_replace_prior_root() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let d = temp.path();
    let repo = d.join("repo");
    let id = identity(d)?;
    let mut a = Archive::init(&d.join("source"), "lab")?;
    let old = a.protect(&repo, &id)?;
    let h = a.put_object(&b"first"[..])?.hash;
    let reader = a.reader()?;
    let file = object_path(&a.root, &h)?;
    assert!(reader
        .protect_inner(&repo, &id, Profile::Strict, Progress::default(), || {
            fs::write(&file, b"wrong")?;
            Ok(())
        })
        .is_err());
    assert_eq!(fs::read_dir(repo.join("roots"))?.count(), 1);
    assert_eq!(verify(&repo, &old.point, &id)?.verified_objects, 0);
    fs::write(&file, b"first")?;
    assert_eq!(a.protect(&repo, &id)?.new_objects, 1);
    Ok(())
}

#[test]
fn pending_repair_cannot_switch_pinned_bytes_or_leave_a_permanent_lock() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let d = temp.path();
    let repo = d.join("repo");
    let key = identity(d)?;
    let mut a = Archive::init(&d.join("a"), "lab")?;
    let hash = a.put_object(&b"original"[..])?.hash;
    let file = object_path(&a.root, &hash)?;
    let reader = a.reader()?;
    let result = reader.protect_inner(&repo, &key, Profile::Strict, Progress::default(), || {
        fs::write(&file, b"damaged!")?;
        assert!(a.audit().is_err());
        let request = a.repair_request(&hash)?;
        let err = a.repair(&request, &b"original"[..]).unwrap_err();
        assert!(err.to_string().contains("pinned"));
        assert_eq!(fs::read(&file)?, b"damaged!");
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read_dir(repo.join("roots"))?.count(), 0);
    a.repair(&a.repair_request(&hash)?, &b"original"[..])?;
    assert_eq!(a.protect(&repo, &key)?.verified_objects, 1);
    Ok(())
}

#[test]
fn a_new_root_pin_cannot_substitute_member_revision_or_contents() -> Result<()> {
    let t = tempfile::tempdir()?;
    let dir = t.path();
    let repo = dir.join("repo");
    let id = identity(dir)?;
    let mut a = Archive::init(&dir.join("a"), "lab")?;
    let x = a.put_object(&b"first"[..])?;
    let y = a.put_object(&b"other"[..])?;
    let point = a.protect(&repo, &id)?.point;
    let store = Store::open(&repo, &id, true)?;
    let mut root = store.root(&point)?;
    let mut first = member::locate(&store, &root.index, 2, 1)?;
    let mut second = member::locate(&store, &root.index, 2, 2)?;
    let mut pins = Vec::new();
    for case in 0..3 {
        match case {
            0 => std::mem::swap(&mut first.stored, &mut second.stored),
            1 => std::mem::swap(&mut first.hash, &mut second.hash),
            _ => {
                std::mem::swap(&mut first.stored, &mut second.stored);
                std::mem::swap(&mut first.hash, &mut second.hash);
                second.revision = 1;
            }
        }
        let mut buffer = vec![];
        write_line(&mut buffer, &first)?;
        write_line(&mut buffer, &second)?;
        let segment = store.segment(&root.archive, &buffer)?;
        let mut file = tempfile::tempfile()?;
        write_line(&mut file, &segment)?;
        root.index = store.metadata("index", &root.archive, file)?;
        pins.push(store.publish(&root)?);
    }
    drop(store);
    assert_eq!(verify_member(&repo, &point, &id, &y.hash)?.revision, 2);
    for pin in pins {
        assert!(verify_member(&repo, &pin, &id, &x.hash).is_err());
    }
    Ok(())
}

#[test]
fn late_binding_cannot_close_a_frozen_exception_or_mix_source_cuts() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let repo = d.join("repo");
    let id = identity(d)?;
    let mut a = Archive::init(&d.join("source"), "lab")?;
    let h = crate::journal::schema::sha256_hex(b"late");
    let row = serde_json::json!({"account":"lab","producer":"mac","generation":"one","stream":"custom","record":"one","uid":"first","version":1,"observed":1,"payload":{"resources":{"version":1,"complete":true,"items":[{"node":"root","slot":"file","role":"data","representation":"source","hash":h}]}}});
    a.append(&[serde_json::to_vec(&row)?])?;
    let before =
        a.reader()?
            .protect_inner(&repo, &id, Profile::Salvage, Progress::default(), || {
                a.put_object(&b"late"[..])?;
                Ok(())
            })?;
    let after = a.protect(&repo, &id)?;
    assert_eq!(before.cut, after.cut);
    assert_eq!(before.gaps.missing_objects, 1);
    assert_eq!(before.verified_objects, 0);
    assert_eq!(after.gaps, GapCounts::default());
    let delta = diff_as(
        &repo,
        (&before.point, Profile::Salvage),
        (&after.point, Profile::Strict),
        &id,
    )?;
    assert_eq!(
        (
            delta.facts_added,
            delta.recoverable_added,
            delta.objects_added
        ),
        (0, 1, 1)
    );
    let (restored, _) = restore_as(&repo, &before.point, &id, &d.join("new"), Profile::Salvage)?;
    assert!(restored.object(&h).is_err());
    assert_eq!(restored.audit()?.missing, [h]);
    Ok(())
}
