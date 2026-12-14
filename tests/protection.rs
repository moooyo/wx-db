use age::{secrecy::ExposeSecret, x25519};
use anyhow::Result;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use wx_db::{protection, snapshots::Origin, Archive, Fact};

fn key(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    fs::write(
        &path,
        x25519::Identity::generate().to_string().expose_secret(),
    )?;
    Ok(path)
}
fn files(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut all = BTreeMap::new();
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            all.extend(files(&p)?);
        } else {
            let raw = fs::read(&p)?;
            assert!(raw.starts_with(b"age-encryption.org/v1\n"));
            all.insert(p, raw);
        }
    }
    Ok(all)
}

#[test]
fn fresh_recovery_from_each_cut_without_parent_or_primary() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let source = d.join("a");
    let repo = d.join("repo");
    let id = key(d, "id")?;
    let mut a = Archive::init(&source, "lab")?;
    let empty = a.protect(&repo, &id)?;
    assert_eq!((empty.object_revision, empty.segments), (0, 0));
    protection::verify(&repo, &empty.point, &id)?;
    let original = a.put_object(&b""[..])?;
    let page = format!(
        "<div id='js_content'><p>{}</p></div>",
        "known private text ".repeat(1024)
    );
    let c = a.capture_html(
        Origin {
            publisher: "lab".into(),
            publication: "post".into(),
            capture: "first".into(),
            observed_ms: 10,
            editorial_order: Some(1),
            attested_full: true,
            push_uid: None,
            item: None,
        },
        page.as_bytes(),
    )?;
    let doc = a.read_capture(&c.uid)?;
    let first = a.protect(&repo, &id)?;
    assert_eq!(
        (
            first.new_objects,
            first.verified_objects,
            first.compressed_objects
        ),
        (3, 3, 2)
    );
    let initial = files(&repo.join("data"))?;
    let same = a.protect(&repo, &id)?;
    assert_ne!(same.point, first.point);
    assert_eq!((same.new_objects, same.new_logical_bytes), (0, 0));
    assert_eq!(files(&repo.join("data"))?, initial);
    let late = a.put_object(&b"late"[..])?;
    let next = a.protect(&repo, &id)?;
    assert_eq!((next.new_objects, next.new_logical_bytes), (1, 4));
    assert_eq!(first.cut, next.cut);
    assert_eq!(next.object_revision, first.object_revision + 1);
    for (p, data) in initial {
        assert_eq!(fs::read(p)?, data);
    }
    drop(a);
    fs::rename(&source, d.join("unavailable"))?;
    let (old, _) = protection::restore(&repo, &first.point, &id, &d.join("old"))?;
    assert!(old.object(&late.hash).is_err());
    assert_eq!(old.object(&original.hash)?.metadata()?.len(), 0);
    assert_eq!(old.read_capture(&c.uid)?, doc);
    assert_ne!(old.identity().incarnation, first.source_incarnation);
    for p in [first, same, empty] {
        fs::remove_file(repo.join("roots").join(format!("{}.age", p.point)))?;
    }
    fs::remove_file(repo.join("repository"))?;
    let (restored, checked) = protection::restore(&repo, &next.point, &id, &d.join("next"))?;
    assert_eq!(checked.verified_objects, 4);
    assert_eq!(restored.identity().uid, next.archive);
    let mut text = String::new();
    restored.object(&c.raw_hash)?.read_to_string(&mut text)?;
    assert_eq!(text, page);
    assert_eq!(restored.audit()?.object_revision, 4);
    Ok(())
}

#[test]
fn strict_publication_preserves_previous_point_on_gaps_or_wrong_identity() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let root = d.join("a");
    let repo = d.join("repo");
    let id = key(d, "key")?;
    let other = key(d, "other")?;
    let mut a = Archive::init(&root, "lab")?;
    assert!(a.protect(&root.join("unsafe"), &id).is_err());
    let p = a.protect(&repo, &id)?;
    assert!(a.protect(&repo, &other).is_err());
    assert!(protection::verify(&repo, &p.point, &other).is_err());
    let f = Fact {
        uid: "f".into(),
        account: "lab".into(),
        producer: "mac".into(),
        generation: "g".into(),
        stream: "unknown".into(),
        record: "one".into(),
        version: 1,
        observed: 1,
        payload: json!({}),
    };
    a.append(&[serde_json::to_vec(&f)?])?;
    assert!(a.protect(&repo, &id).is_err());
    assert_eq!(fs::read_dir(repo.join("roots"))?.count(), 1);
    assert_eq!(protection::verify(&repo, &p.point, &id)?.cut, 0);
    assert!(protection::verify(&repo, "../anything", &id).is_err());
    Ok(())
}

#[test]
fn every_corrupt_member_blocks_activation_and_is_never_overwritten() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let repo = d.join("repo");
    let id = key(d, "id")?;
    let mut a = Archive::init(&d.join("a"), "lab")?;
    a.put_object(&b"payload"[..])?;
    let p = a.protect(&repo, &id)?;
    let target = d.join("empty");
    let data = files(&repo.join("data"))?;
    assert_eq!(data.len(), 4);
    for (path, good) in data {
        let mut bad = good.clone();
        *bad.last_mut().unwrap() ^= 1;
        fs::write(&path, &bad)?;
        assert!(protection::verify(&repo, &p.point, &id).is_err());
        assert!(protection::restore(&repo, &p.point, &id, &target).is_err());
        assert!(!target.exists());
        assert!(a.protect(&repo, &id).is_err());
        assert_eq!(fs::read(&path)?, bad);
        assert_eq!(fs::read_dir(repo.join("roots"))?.count(), 1);
        fs::write(path, good)?;
    }
    let point = repo.join("roots").join(format!("{}.age", p.point));
    let raw = fs::read(&point)?;
    fs::write(point, &raw[..raw.len() - 1])?;
    assert!(protection::verify(&repo, &p.point, &id).is_err());
    Ok(())
}

#[test]
fn branches_with_equal_counters_have_different_evidence() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let repo = d.join("repo");
    let id = key(d, "id")?;
    let mut a = Archive::init(&d.join("source"), "lab")?;
    let seed = a.protect(&repo, &id)?;
    let (mut b, _) = protection::restore(&repo, &seed.point, &id, &d.join("branch"))?;
    for (branch, value) in [(&mut a, "alpha"), (&mut b, "bravo")] {
        branch.put_object(value.as_bytes())?;
        let row = json!({"account":"lab","uid":"same","producer":"mac","generation":"one","stream":"message","record":"m","observed":2,"version":1,"payload":{"text":value}});
        let other = json!({"account":"lab","uid":value,"producer":"mac","generation":"one","stream":"message","record":"n","observed":3,"version":1,"payload":{}});
        branch.append(&[serde_json::to_vec(&row)?, serde_json::to_vec(&other)?])?;
    }
    let x = a.protect(&repo, &id)?;
    let y = b.protect(&repo, &id)?;
    assert_eq!((x.cut, x.object_revision), (y.cut, y.object_revision));
    let delta = protection::diff(&repo, &x.point, &y.point, &id)?;
    assert_eq!(
        (delta.facts_added, delta.facts_removed, delta.uid_conflicts),
        (1, 1, 1)
    );
    assert_eq!((delta.objects_added, delta.objects_removed), (1, 1));
    Ok(())
}
