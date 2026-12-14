use age::{secrecy::ExposeSecret, x25519};
use anyhow::Result;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use wx_db::{
    protection::{self, verify_member},
    snapshots::Origin,
    Archive,
};

fn key(path: &Path) -> Result<PathBuf> {
    fs::write(
        path,
        x25519::Identity::generate().to_string().expose_secret(),
    )?;
    Ok(path.to_owned())
}
fn object(root: &Path, h: &str) -> PathBuf {
    root.join("objects").join(&h[..2]).join(h)
}

#[test]
fn only_the_pinned_member_and_current_destination_ticket_can_repair() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let repo = d.join("repo");
    let root = d.join("source");
    let id = key(&d.join("id"))?;
    let mut a = Archive::init(&root, "demo")?;
    let empty = a.protect(&repo, &id)?;
    let obj = a.put_object(&b"original"[..])?;
    let point = a.protect(&repo, &id)?.point;
    let mut other = Archive::init(&d.join("other"), "demo")?;
    other.put_object(&b"original"[..])?;
    let foreign = other.protect(&repo, &id)?.point;
    fs::write(object(&root, &obj.hash), "damaged!")?;
    a.scrub(1, 1)?;
    let req = a.repair_request(&obj.hash)?;
    assert!(verify_member(&repo, &empty.point, &id, &obj.hash).is_err());
    let verified = verify_member(&repo, &point, &id, &obj.hash)?;
    assert_eq!(verified.object, obj);
    assert_eq!(verified.codec, "raw");
    assert!(!verified.authorizes_reclamation);
    let wrong_key = key(&d.join("wrong"))?;
    for (pin, secret) in [
        (&foreign, &id),
        (&empty.point, &id),
        (&point, &wrong_key),
        (&"f".repeat(64), &id),
    ] {
        assert!(a.repair_from_point(&req, &repo, pin, secret).is_err());
        assert_eq!(a.repair_request(&obj.hash)?, req);
        assert_eq!(fs::read(object(&root, &obj.hash))?, b"damaged!");
        assert_eq!(a.pending_installs()?, 0);
    }
    let mut forged = req.clone();
    forged.version += 1;
    assert!(a.repair_from_point(&forged, &repo, &point, &id).is_err());
    let result = a.repair_from_point(&req, &repo, &point, &id)?;
    assert_eq!(result.source.object, obj);
    assert_eq!(result.installed_generation, req.generation + 1);
    assert_eq!(a.object_revision()?, 1);
    assert_eq!(a.head()?, 0);
    assert_eq!(a.custody()?.preserved_suspects, 1);
    assert_eq!(fs::read(object(&root, &obj.hash))?, b"original");
    fs::remove_file(object(&root, &obj.hash))?;
    a.scrub(1, 1)?;
    assert!(a.repair_from_point(&req, &repo, &point, &id).is_err());
    let current = a.repair_request(&obj.hash)?;
    a.repair_from_point(&current, &repo, &point, &id)?;
    assert_eq!(a.quarantined_count()?, 0);
    assert_eq!(a.object_revision()?, 1);
    Ok(())
}

#[test]
fn restored_incarnation_uses_a_new_ticket_for_a_compressed_historical_member() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let id = key(&d.join("key"))?;
    let repo = d.join("repo");
    let mut a = Archive::init(&d.join("a"), "demo")?;
    let html = format!(
        "<div id='js_content'><p>{}</p></div>",
        "read again ".repeat(2000)
    );
    let capture = a.capture_html(
        Origin {
            publisher: "press".into(),
            publication: "story".into(),
            capture: "c1".into(),
            observed_ms: 1,
            editorial_order: Some(1),
            attested_full: true,
            push_uid: None,
            item: None,
        },
        html.as_bytes(),
    )?;
    let empty = a.put_object(&b""[..])?;
    let pin = a.protect(&repo, &id)?.point;
    let dst = d.join("dst");
    let (mut restored, _) = protection::restore(&repo, &pin, &id, &dst)?;
    fs::remove_file(repo.join("repository"))?;
    let hash = &capture.raw_hash;
    fs::remove_file(object(&d.join("a"), hash))?;
    a.scrub(32, 1000000)?;
    let stale = a.repair_request(hash)?;
    fs::remove_file(object(&dst, hash))?;
    fs::remove_file(object(&dst, &empty.hash))?;
    restored.scrub(32, 1000000)?;
    assert!(restored
        .repair_from_point(&stale, &repo, &pin, &id)
        .is_err());
    let valid = restored.repair_request(hash)?;
    let r = restored.repair_from_point(&valid, &repo, &pin, &id)?;
    assert_eq!(r.source.codec, "zstd");
    assert_ne!(r.destination_incarnation, r.source.source_incarnation);
    assert_eq!(r.source.source_incarnation, a.identity().incarnation);
    let mut text = String::new();
    restored.object(hash)?.read_to_string(&mut text)?;
    assert_eq!(text, html);
    assert!(restored.reading(&capture.uid)?.resources_available);
    let zero = restored.repair_request(&empty.hash)?;
    restored.repair_from_point(&zero, &repo, &pin, &id)?;
    assert_eq!(restored.object(&empty.hash)?.metadata()?.len(), 0);
    assert!(restored.audit()?.is_complete());
    Ok(())
}

#[test]
fn failed_authentication_never_seals_partial_bytes_and_does_not_block_a_healthy_sibling(
) -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let root = d.join("a");
    let repo = d.join("repo");
    let id = key(&d.join("key"))?;
    let mut a = Archive::init(&root, "demo")?;
    let large = vec![33u8; 2 * 1024 * 1024];
    let x = a.put_object(&large[..])?;
    let y = a.put_object(&b"healthy"[..])?;
    let pin = a.protect(&repo, &id)?.point;
    let alternate = d.join("other-repo");
    let other = a.protect(&alternate, &id)?.point;
    let mut found = 0;
    for shard in fs::read_dir(repo.join("data"))? {
        for dir in fs::read_dir(shard?.path())? {
            for entry in fs::read_dir(dir?.path())? {
                let p = entry?.path();
                if p.metadata()?.len() > large.len() as u64 {
                    let mut v = fs::read(&p)?;
                    *v.last_mut().unwrap() ^= 1;
                    fs::write(p, v)?;
                    found += 1;
                }
            }
        }
    }
    assert_eq!(found, 1);
    fs::write(object(&root, &x.hash), "keep this evidence")?;
    fs::remove_file(object(&root, &y.hash))?;
    a.scrub(2, u64::MAX)?;
    assert!(protection::verify(&repo, &pin, &id).is_err());
    assert!(verify_member(&repo, &pin, &id, &x.hash).is_err());
    let req = a.repair_request(&x.hash)?;
    assert!(a.repair_from_point(&req, &repo, &pin, &id).is_err());
    assert_eq!(a.pending_installs()?, 0);
    assert_eq!(fs::read_dir(root.join("pending"))?.count(), 0);
    assert_eq!(fs::read(object(&root, &x.hash))?, b"keep this evidence");
    let sibling = a.repair_request(&y.hash)?;
    a.repair_from_point(&sibling, &repo, &pin, &id)?;
    assert_eq!(a.quarantined_count()?, 1);
    drop(a);
    let mut a = Archive::open(&root)?;
    a.repair_from_point(&req, &alternate, &other, &id)?;
    assert_eq!(fs::read(object(&root, &x.hash))?, large);
    assert!(a.audit()?.is_complete());
    Ok(())
}

#[test]
fn crash_after_switch_replays_the_sealed_ticket_without_repository_access() -> Result<()> {
    let t = tempfile::tempdir()?;
    let d = t.path();
    let repo = d.join("repo");
    let root = d.join("archive");
    let id = key(&d.join("id"))?;
    let mut a = Archive::init(&root, "lab")?;
    let h = a.put_object(&b"correct"[..])?.hash;
    let pin = a.protect(&repo, &id)?.point;
    fs::write(object(&root, &h), "invalid")?;
    a.scrub(1, 100)?;
    let req = a.repair_request(&h)?;
    let db = rusqlite::Connection::open(root.join("archive.db"))?;
    db.execute_batch("CREATE TRIGGER fault BEFORE DELETE ON quarantined_objects BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    assert!(a.repair_from_point(&req, &repo, &pin, &id).is_err());
    assert_eq!(a.pending_installs()?, 1);
    assert!(a.object(&h).is_err());
    assert_eq!(fs::read(object(&root, &h))?, b"correct");
    drop(a);
    fs::rename(&repo, d.join("offline"))?;
    db.execute_batch("DROP TRIGGER fault")?;
    drop(db);
    let a = Archive::open(&root)?;
    assert_eq!(a.pending_installs()?, 0);
    assert_eq!(a.quarantined_count()?, 0);
    assert_eq!(a.custody()?.preserved_suspects, 1);
    assert!(a.repair_request(&h).is_err());
    assert_eq!(a.audit()?.object_revision, 1);
    Ok(())
}
