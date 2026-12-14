use anyhow::Result;
use serde_json::json;
use std::process::Command;
use wx_db::{article::Completeness, snapshots::Origin, Archive, Catalog, Fact};

fn origin(key: &str, order: i64) -> Origin {
    Origin {
        publisher: "sender".into(),
        publication: "page".into(),
        capture: key.into(),
        observed_ms: 1000 + order,
        editorial_order: Some(order),
        attested_full: true,
        push_uid: None,
        item: None,
    }
}
const A:&[u8]=br#"<html><body><h1 id="activity-name">Post</h1><div id="js_content"><p>A</p></div></body></html>"#;
const B: &[u8] = br#"<html><body><div id="js_content"><p>B</p></div></body></html>"#;
const PREVIEW: &[u8] =
    br#"<div id="js_content">Partial</div><div id="js_pay_area">Preview only</div>"#;

#[test]
fn capture_identity_and_editorial_order_are_independent_of_receipt_order() -> Result<()> {
    for order in [
        [0, 1, 2],
        [1, 0, 2],
        [1, 2, 0],
        [2, 1, 0],
        [0, 2, 1],
        [2, 0, 1],
    ] {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(&t.path().join("a"), "lab")?;
        let claims = [
            (origin("first", 1), A),
            (origin("second", 2), B),
            (origin("third", 3), A),
        ];
        for i in order {
            a.capture_html(claims[i].0.clone(), claims[i].1)?;
        }
        let latest = a.capture_html(origin("third", 3), A)?;
        assert_eq!(a.head()?, 3);
        assert_eq!(a.object_revision()?, 4);
        assert!(a.capture_html(origin("third", 3), B).is_err());
        let mut later = origin("uncertain", 9);
        later.editorial_order = None;
        a.capture_html(later, B)?;
        let mut untrusted = origin("unverified", 10);
        untrusted.attested_full = false;
        a.capture_html(untrusted, B)?;
        let preview = a.capture_html(origin("preview", 11), PREVIEW)?;
        assert_eq!(preview.completeness, Completeness::PreviewOnly);
        let history = a.article_history("sender", "page")?;
        assert_eq!(history.captures.len(), 6);
        assert_eq!(history.selected.as_ref(), Some(&latest.uid));
        assert!(!history.conflict);
        let mut reprint = origin("third", 3);
        reprint.publisher = "different".into();
        let other = a.capture_html(reprint, A)?;
        assert_ne!(latest.article, other.article);
        assert_eq!(latest.raw_hash, other.raw_hash);
        a.capture_html(origin("collision", 3), B)?;
        let conflict = a.article_history("sender", "page")?;
        assert!(conflict.conflict && conflict.selected.is_none());
        assert!(a.audit()?.is_complete());
    }
    Ok(())
}

#[test]
fn offline_snapshot_round_trip_keeps_raw_push_and_repeated_illustration_slots() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(&t.path().join("a"), "lab")?;
    let push = Fact {
        uid: "push".into(),
        account: "lab".into(),
        producer: "mac".into(),
        generation: "g".into(),
        stream: "received_push".into(),
        record: "p".into(),
        version: 1,
        observed: 1000,
        payload: json!({"xml":"<appmsg><url>https://mp.weixin.qq.com/s/test</url></appmsg>","resources":{"version":1,"complete":true,"items":[]}}),
    };
    a.append(&[serde_json::to_vec(&push)?])?;
    let html=br#"<div id="js_content"><p>Example</p><img data-src="https://example.invalid/a"><img data-src="https://example.invalid/a"></div>"#;
    let mut o = origin("copy", 1);
    o.push_uid = Some("push".into());
    o.item = Some(12);
    assert!(a.capture_html(o.clone(), html).is_err());
    assert_eq!(a.object_revision()?, 0);
    o.item = Some(0);
    let c = a.capture_html(o.clone(), html)?;
    let doc = a.read_capture(&c.uid)?;
    assert_eq!(doc.images.len(), 2);
    assert_eq!(doc.images[0].url, doc.images[1].url);
    assert!(!a.reading(&c.uid)?.resources_available);
    let before = a.audit()?;
    assert_eq!(
        (before.resource_positions, before.resource_gaps.len()),
        (4, 2)
    );
    assert!(a
        .bind_illustration(&c.uid, "html", 2000, b"illustration")
        .is_err());
    assert!(a
        .bind_illustration(&c.uid, &doc.images[0].slot, 2000, b"not an image")
        .is_err());
    assert_eq!(a.audit()?.resource_gaps.len(), 2);
    let png = |value: u8| -> Result<Vec<u8>> {
        let mut out = std::io::Cursor::new(Vec::new());
        image::GrayImage::from_pixel(2, 2, image::Luma([value]))
            .write_to(&mut out, image::ImageFormat::Png)?;
        Ok(out.into_inner())
    };
    let original = png(42)?;
    for (pos, image) in doc.images.iter().enumerate() {
        a.bind_illustration(&c.uid, &image.slot, 2000, &original)?;
        a.bind_illustration(&c.uid, &image.slot, 2000, &original)?;
        assert_eq!(a.audit()?.resource_gaps.len(), 1 - pos);
    }
    assert_eq!(a.head()?, 4);
    assert_eq!(a.object_revision()?, 3);
    assert!(Catalog::open(&a)?.issues()?.is_empty());
    let bundle = t.path().join("copy");
    assert!(a.backup(&bundle)?.is_complete());
    let out = Command::new("python3")
        .args(["-I", "-B", "tools/read_bundle.py", "--require-complete"])
        .arg(&bundle)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let restored = Archive::restore(&bundle, &t.path().join("restored"))?;
    assert_eq!(restored.read_capture(&c.uid)?, doc);
    let reading = restored.reading(&c.uid)?;
    assert!(reading.resources_available);
    assert_eq!(reading.illustrations[0].hash, reading.illustrations[1].hash);
    assert_eq!(
        restored.article_history("sender", "page")?.selected,
        Some(c.uid.clone())
    );
    a.bind_illustration(&c.uid, &doc.images[0].slot, 3000, &png(56)?)?;
    assert_eq!(a.audit()?.resource_gaps[0].reason, "binding_conflict");
    assert_eq!(a.reading(&c.uid)?.illustrations[0].status, "conflict");
    let hash = reading.illustrations[0].hash.as_deref().unwrap();
    let reader = a.reader()?;
    assert!(reader
        .article_image(&c.uid, &doc.images[0].slot, hash)
        .is_err());
    assert_eq!(
        reader.article_image(&c.uid, &doc.images[1].slot, hash)?.1,
        original
    );
    assert!(!a.reading(&c.uid)?.resources_available);
    assert!(restored.audit()?.is_complete());
    Ok(())
}

#[test]
fn interrupted_capture_retries_only_missing_publications() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(t.path(), "lab")?;
    let db = rusqlite::Connection::open(t.path().join("archive.db"))?;
    db.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON blob_publications BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    assert!(a.capture_html(origin("first", 1), A).is_err());
    assert_eq!(a.head()?, 1);
    drop(a);
    db.execute_batch("DROP TRIGGER fail")?;
    let mut a = Archive::open(t.path())?;
    assert_eq!(a.audit()?.missing.len(), 1);
    let cap = a.capture_html(origin("first", 1), A)?;
    assert_eq!(a.head()?, 1);
    assert_eq!(
        a.read_capture(&cap.uid)?.completeness,
        Completeness::Extracted
    );
    assert!(a.audit()?.is_complete());
    Ok(())
}

#[test]
fn nested_unsupported_media_prevents_false_closure_even_after_restore() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(&t.path().join("a"), "lab")?;
    for (i, markup) in [
        "<figure><video src='a'></video></figure>",
        "<table><tr><td><video src='a'></video></td></tr></table>",
        "<span style='background:url(x)'>text</span>",
    ]
    .iter()
    .enumerate()
    {
        let page = format!("<div id='js_content'><p>Post</p>{markup}</div>");
        let cap = a.capture_html(origin(&format!("test-{i}"), 1), page.as_bytes())?;
        assert_eq!(cap.completeness, Completeness::Partial);
        assert!(!a.reading(&cap.uid)?.resources_available);
    }
    assert!(a.article_history("sender", "page")?.selected.is_none());
    let bundle = t.path().join("b");
    assert!(!a.backup(&bundle)?.is_complete());
    let other = Archive::restore(&bundle, &t.path().join("copy"))?;
    assert_eq!(other.audit()?.resource_gaps.len(), 3);
    let duplicate = a.capture_html(
        origin("duplicate", 2),
        br#"<div id="js_content">A</div><div id="js_content">B</div>"#,
    )?;
    assert_eq!(duplicate.completeness, Completeness::Partial);
    assert!(a.article_history("sender", "page")?.selected.is_none());
    Ok(())
}

#[test]
fn a_replayed_capture_cannot_bypass_editorial_order_checks() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut source = Archive::init(&t.path().join("source"), "lab")?;
    let cap = source.capture_html(origin("one", 1), A)?;
    let mut f = Fact::parse(&source.raw(&cap.uid)?.unwrap())?;
    f.payload["capture"]["origin"]["editorial_order"] = json!(0);
    let mut a = Archive::init(&t.path().join("received"), "lab")?;
    a.append(&[serde_json::to_vec(&f)?])?;
    a.put_object(source.object(&cap.raw_hash)?)?;
    a.put_object(source.object(&cap.document_hash)?)?;
    assert!(a.reader()?.article_read(&cap.uid).is_err());
    assert!(a.article_history("sender", "page").is_err());
    Ok(())
}

#[test]
fn generic_binding_evidence_cannot_serve_html_as_an_image() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(&t.path().join("a"), "lab")?;
    let cap = a.capture_html(
        origin("one", 1),
        br#"<div id="js_content"><p>body</p><img data-src="https://example.invalid/a"></div>"#,
    )?;
    let f = Fact {
        uid: "evidence".into(),
        account: "lab".into(),
        producer: "other".into(),
        generation: "one".into(),
        stream: "resource_binding".into(),
        record: "r".into(),
        version: 1,
        observed: 3,
        payload: json!({"owner":cap.uid,"slot":"img:0","hash":cap.raw_hash}),
    };
    a.append(&[serde_json::to_vec(&f)?])?;
    assert_eq!(a.reading(&cap.uid)?.illustrations[0].status, "available");
    assert!(a
        .reader()?
        .article_image(&cap.uid, "img:0", &cap.raw_hash)
        .is_err());
    Ok(())
}

#[test]
fn chrome_only_differences_agree_and_unreadable_competing_body_fails_closed() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut source = Archive::init(&t.path().join("source"), "lab")?;
    let page_a = br#"<html><head><title>Post A</title><meta property="og:url" content="https://example.invalid/p?v=1"></head><body><div class="reads">10</div><h1 id="activity-name">Post</h1><div id="js_content"><p>Canonical body</p></div></body></html>"#;
    let page_b = br#"<html><head><title>Post B</title><meta property="og:url" content="https://example.invalid/p?v=2"></head><body><div class="reads">200</div><h1 id="activity-name">Post</h1><div id="js_content"><p>Canonical   body</p></div><footer>Chrome</footer></body></html>"#;
    let c1 = source.capture_html(origin("cap-a", 1), page_a)?;
    let c2 = source.capture_html(origin("cap-b", 1), page_b)?;
    assert_ne!(c1.raw_hash, c2.raw_hash);
    assert_ne!(c1.document_hash, c2.document_hash);
    let h = source.article_history("sender", "page")?;
    assert!(!h.conflict && h.selected.is_some());

    // Replicate both facts to a destination archive with c2's document missing:
    // must not silently select c1 while c2's canonical body cannot be verified.
    let mut dest = Archive::init(&t.path().join("dest"), "lab")?;
    dest.append(&[source.raw(&c1.uid)?.unwrap(), source.raw(&c2.uid)?.unwrap()])?;
    dest.put_object(source.object(&c1.raw_hash)?)?;
    dest.put_object(source.object(&c1.document_hash)?)?;
    let partial = dest.article_history("sender", "page")?;
    assert!(!partial.conflict && partial.selected.is_none());

    // Once c2's document arrives, canonical equivalence can be proven and c1 is selectable.
    dest.put_object(source.object(&c2.document_hash)?)?;
    let ready = dest.article_history("sender", "page")?;
    assert!(!ready.conflict && ready.selected.as_deref() == Some(c1.uid.as_str()));
    Ok(())
}
