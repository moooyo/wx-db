use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    fs,
    io::{Cursor, Read},
};
use wx_db::{snapshots::Origin, Archive, Catalog};

fn origin(id: &str) -> Origin {
    Origin {
        publisher: "press".into(),
        publication: "post".into(),
        capture: id.into(),
        observed_ms: 100,
        editorial_order: Some(1),
        attested_full: true,
        push_uid: None,
        item: None,
    }
}
fn png(value: u8) -> Result<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    image::GrayImage::from_pixel(2, 2, image::Luma([value]))
        .write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}
fn package(html: &str, parts: &[(&str, &str, &[u8])]) -> Vec<u8> {
    let mut text=String::from("MIME-Version: 1.0\r\nContent-Type: multipart/related; type=\"text/html\";\r\n boundary=\"sample-boundary\"\r\n\r\n");
    for (location, mime, bytes) in std::iter::once((
        "https://example.invalid/post",
        "text/html; charset=utf-8",
        html.as_bytes(),
    ))
    .chain(parts.iter().copied())
    {
        text.push_str(&format!("--sample-boundary\r\nContent-Type: {mime}\r\nContent-Location: {location}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",STANDARD.encode(bytes)));
    }
    text.push_str("--sample-boundary--\r\n");
    text.into_bytes()
}
const IMAGE: &str = "https://example.invalid/image?size=original";
fn article() -> String {
    format!("<h1 id='activity-name'>Offline</h1><div id='js_content'><p>归档 savedpost</p><img data-src='{IMAGE}' src='https://example.invalid/thumb'><img src='{IMAGE}'></div>")
}

#[test]
fn repeated_positions_share_one_original_and_conflicting_manual_evidence_stays_local() -> Result<()>
{
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "demo")?;
    let picture = png(1)?;
    let other = png(2)?;
    let html = article();
    let bytes = package(
        &html,
        &[
            (IMAGE, "image/png", &picture),
            ("https://example.invalid/style", "text/css", b"unused"),
        ],
    );
    let result = a.capture_mhtml(origin("one"), &bytes)?;
    let cap = &result.capture;
    assert_eq!(result.parts, 2);
    assert_eq!(result.positions.len(), 2);
    assert!(result
        .positions
        .iter()
        .all(|p| p.part == Some(1) && p.status == "matched"));
    assert_eq!(a.head()?, 1);
    assert_eq!(a.object_revision()?, 4);
    let inv = a.audit()?;
    assert!(inv.is_complete());
    assert_eq!(inv.resource_positions, 5);
    let r = a.reading(&cap.uid)?;
    assert!(r.resources_available);
    let digest = r.illustrations[0].hash.as_deref().unwrap();
    for (n, pos) in r.illustrations.iter().enumerate() {
        assert_eq!(pos.hash.as_deref(), Some(digest));
        assert_eq!(pos.slot, format!("img:{n}"));
        assert_eq!(
            a.reader()?.article_image(&cap.uid, &pos.slot, digest)?.1,
            picture
        );
    }
    let mut saved = Vec::new();
    a.object(cap.container_hash.as_deref().unwrap())?
        .read_to_end(&mut saved)?;
    assert_eq!(saved, bytes);
    assert_eq!(a.capture_mhtml(origin("one"), &bytes)?.capture.uid, cap.uid);
    assert!(a.capture_html(origin("one"), html.as_bytes()).is_err());
    let changed = package(&html, &[(IMAGE, "image/png", &other)]);
    assert!(a.capture_mhtml(origin("one"), &changed).is_err());
    assert_eq!((a.head()?, a.object_revision()?), (1, 4));
    assert!(Catalog::open(&a)?.issues()?.is_empty());
    let bundle = t.path().join("bundle");
    a.backup(&bundle)?;
    let restored = Archive::restore(&bundle, &t.path().join("restored"))?;
    assert!(restored.reading(&cap.uid)?.resources_available);
    assert_eq!(
        restored
            .reader()?
            .article_image(&cap.uid, "img:0", digest)?
            .1,
        picture
    );
    a.capture_mhtml(origin("two"), &changed)?;
    let history = a.article_history("press", "post")?;
    assert!(history.conflict && history.selected.is_none());
    a.bind_illustration(&cap.uid, "img:0", 200, &other)?;
    let view = a.reading(&cap.uid)?;
    assert_eq!(view.illustrations[0].status, "conflict");
    assert!(a
        .reader()?
        .article_image(&cap.uid, "img:0", digest)
        .is_err());
    assert_eq!(
        a.reader()?.article_image(&cap.uid, "img:1", digest)?.1,
        picture
    );
    assert_eq!(a.audit()?.resource_gaps[0].reason, "binding_conflict");
    Ok(())
}

#[test]
fn ambiguous_invalid_and_alternate_parts_do_not_claim_closure() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(t.path(), "demo")?;
    let p = png(1)?;
    let other = png(2)?;
    let html="<div id='js_content'><p>Text</p><img data-src='https://e.invalid/original' src='https://e.invalid/thumb'><img src='https://e.invalid/a'><img src='https://e.invalid/b'><img src='https://e.invalid/c'><img src='https://e.invalid/d'><img src='local.png'></div>";
    let raw = package(
        html,
        &[
            ("https://e.invalid/thumb", "image/png", &p),
            ("https://e.invalid/a", "image/png", &p),
            ("https://e.invalid/a", "image/png", &other),
            ("https://e.invalid/b", "image/png", b"<html>"),
            ("https://e.invalid/c", "image/jpeg", &p),
            ("https://e.invalid/d", "image/svg+xml", b"svg"),
            ("local.png", "image/png", &p),
        ],
    );
    let imported = a.capture_mhtml(origin("gap"), &raw)?;
    assert_eq!(
        imported
            .positions
            .iter()
            .map(|r| r.status)
            .collect::<Vec<_>>(),
        [
            "missing",
            "ambiguous",
            "invalid_image",
            "type_mismatch",
            "unsupported_type",
            "unsupported_reference"
        ]
    );
    assert_eq!(a.object_revision()?, 3);
    let uid = &imported.capture.uid;
    let view = a.reading(uid)?;
    assert!(!view.resources_available);
    assert!(view.illustrations.iter().all(|p| p.status == "unbound"));
    assert_eq!(a.audit()?.resource_gaps.len(), 6);
    a.bind_illustration(uid, "img:0", 110, &p)?;
    assert_eq!(a.audit()?.resource_gaps.len(), 5);
    Ok(())
}

#[test]
fn interrupted_package_reuses_the_declaration_and_all_prior_publications() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let mut a = Archive::init(root, "demo")?;
    let p = png(12)?;
    let raw = package(&article(), &[(IMAGE, "image/png", &p)]);
    assert!(a
        .capture_mhtml(origin("one"), &raw[..raw.len() - 24])
        .is_err());
    assert_eq!((a.head()?, a.object_revision()?), (0, 0));
    let db = rusqlite::Connection::open(root.join("archive.db"))?;
    db.execute_batch("CREATE TRIGGER injected BEFORE INSERT ON blob_publications WHEN NEW.revision=2 BEGIN SELECT RAISE(ABORT,'interrupted'); END;")?;
    assert!(a.capture_mhtml(origin("one"), &raw).is_err());
    assert_eq!((a.head()?, a.object_revision()?), (1, 1));
    drop(a);
    db.execute_batch("DROP TRIGGER injected")?;
    let mut a = Archive::open(root)?;
    assert_eq!(a.audit()?.missing.len(), 2);
    let cap = a.capture_mhtml(origin("one"), &raw)?.capture;
    assert_eq!((a.head()?, a.object_revision()?), (1, 4));
    assert!(a.reading(&cap.uid)?.resources_available);
    let h = cap.container_hash.unwrap();
    fs::remove_file(root.join("objects").join(&h[..2]).join(&h))?;
    let view = a.reading(&cap.uid)?;
    assert!(!view.resources_available);
    assert_eq!(view.document.title.as_deref(), Some("Offline"));
    Ok(())
}

#[test]
fn query_parameters_are_part_of_the_location_and_two_captures_do_not_share_bindings() -> Result<()>
{
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(t.path(), "demo")?;
    let original = png(11)?;
    let changed = png(12)?;
    let html = article();
    let first = a
        .capture_mhtml(
            origin("one"),
            &package(&html, &[(IMAGE, "image/png", &original)]),
        )?
        .capture;
    let mut second = origin("two");
    second.editorial_order = Some(2);
    let second = a
        .capture_mhtml(
            second,
            &package(
                &html,
                &[(
                    "https://example.invalid/image?size=thumb",
                    "image/png",
                    &changed,
                )],
            ),
        )?
        .capture;
    assert_eq!(first.raw_hash, second.raw_hash);
    assert_eq!(first.document_hash, second.document_hash);
    assert_ne!(first.container_hash, second.container_hash);
    let history = a.article_history("press", "post")?;
    assert_eq!(history.selected.as_deref(), Some(second.uid.as_str()));
    let view = a.reading(&first.uid)?;
    assert!(view.resources_available);
    let h = view.illustrations[0].hash.as_deref().unwrap();
    assert!(a.reader()?.article_image(&second.uid, "img:0", h).is_err());
    assert!(a
        .reading(&second.uid)?
        .illustrations
        .iter()
        .all(|i| i.status == "unbound"));
    Ok(())
}

fn package_with_headers(
    boundary: &str,
    date: &str,
    html: &str,
    parts: &[(&str, &str, &[u8])],
) -> Vec<u8> {
    let mut text = format!(
        "Date: {date}\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; type=\"text/html\";\r\n boundary=\"{boundary}\"\r\n\r\n"
    );
    for (location, mime, bytes) in std::iter::once((
        "https://example.invalid/post",
        "text/html; charset=utf-8",
        html.as_bytes(),
    ))
    .chain(parts.iter().copied())
    {
        text.push_str(&format!(
            "--{boundary}\r\nContent-Type: {mime}\r\nContent-Location: {location}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            STANDARD.encode(bytes)
        ));
    }
    text.push_str(&format!("--{boundary}--\r\n"));
    text.into_bytes()
}

#[test]
fn mhtml_equivalent_repackaging_and_chrome_differences_do_not_conflict() -> Result<()> {
    let picture = png(7)?;
    let img_a = "https://example.invalid/image?size=original&token=aaa";
    let img_b = "https://example.invalid/image?size=original&token=bbb";
    let html_a = format!(
        "<html><head><title>Offline - Chrome A</title><meta property='og:url' content='https://example.invalid/post?scene=1'><style>.ad{{display:none}}</style></head><body><div class='counter'>Reads: 12</div><h1 id='activity-name'>Offline</h1><div id='js_content'><p>归档 savedpost</p><img data-src='{img_a}' src='https://example.invalid/thumb-a'><img src='{img_a}'></div><footer>Saved A</footer></body></html>"
    );
    let html_b = format!(
        "<html><head><title>Offline - Chrome B</title><meta property='og:url' content='https://example.invalid/post?scene=2'><script>window.x=1;</script></head><body><nav>Banner</nav><h1 id='activity-name'>Offline</h1><div id='js_content'><div class='wrap'><p data-v='2'>归档   savedpost</p></div><img src='{img_b}'><img data-src='{img_b}'></div><div class='counter'>Reads: 999</div></body></html>"
    );
    let pkg_a = package_with_headers(
        "boundary-alpha",
        "Mon, 15 Dec 2026 10:00:00 +0000",
        &html_a,
        &[
            (img_a, "image/png", &picture),
            ("https://example.invalid/style.css", "text/css", b"body{}"),
        ],
    );
    let pkg_b = package_with_headers(
        "boundary-beta",
        "Tue, 16 Dec 2026 12:34:56 +0000",
        &html_b,
        &[
            ("https://example.invalid/app.js", "text/javascript", b"1;"),
            (img_b, "image/png", &picture),
            ("https://example.invalid/unused.png", "image/png", &png(99)?),
        ],
    );

    let mut chosen = Vec::new();
    for pair in [
        [("one", &pkg_a), ("two", &pkg_b)],
        [("two", &pkg_b), ("one", &pkg_a)],
    ] {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "demo")?;
        let first = a.capture_mhtml(origin(pair[0].0), pair[0].1)?.capture;
        let second = a.capture_mhtml(origin(pair[1].0), pair[1].1)?.capture;
        assert_ne!(first.raw_hash, second.raw_hash);
        assert_ne!(first.document_hash, second.document_hash);
        assert_ne!(first.container_hash, second.container_hash);

        let history = a.article_history("press", "post")?;
        assert!(!history.conflict);
        let selected = history.selected.expect("equivalent MHTML must select");
        chosen.push(selected.clone());

        let view = a.reading(&selected)?;
        assert!(view.resources_available);
        let digest = view.illustrations[0].hash.as_deref().unwrap();
        assert_eq!(
            a.reader()?.article_image(&selected, "img:0", digest)?.1,
            picture
        );
        assert_eq!(
            a.reader()?.article_image(&selected, "img:1", digest)?.1,
            picture
        );

        let search = wx_db::article_search::ArticleSearch::open(&a)?;
        let page = search.run(
            &a.reader()?,
            &wx_db::article_search::ArticleQuery {
                text: "savedpost".into(),
                ..Default::default()
            },
        )?;
        assert_eq!(page.total, 1);
        assert_eq!(page.excluded, 0);
        assert_eq!(page.hits[0].uid, selected);
    }
    assert_eq!(chosen[0], chosen[1]);
    Ok(())
}

#[test]
fn unknown_different_and_split_images_never_merge_or_splice_and_late_binding_resolves() -> Result<()>
{
    let img1 = "https://example.invalid/img1";
    let img2 = "https://example.invalid/img2";
    let p1 = png(11)?;
    let p2 = png(22)?;
    let p3 = png(33)?;
    let html = format!(
        "<h1 id='activity-name'>TwoPics</h1><div id='js_content'><p>Body</p><img src='{img1}'><img src='{img2}'></div>"
    );

    // Swapped image positions at the same editorial order must conflict.
    {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "demo")?;
        a.capture_mhtml(
            origin("one"),
            &package(&html, &[(img1, "image/png", &p1), (img2, "image/png", &p2)]),
        )?;
        a.capture_mhtml(
            origin("two"),
            &package(&html, &[(img1, "image/png", &p2), (img2, "image/png", &p1)]),
        )?;
        let history = a.article_history("press", "post")?;
        assert!(history.conflict && history.selected.is_none());
    }

    // Two captures that each miss a different image slot must never splice across versions.
    {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "demo")?;
        let c1 = a
            .capture_mhtml(origin("one"), &package(&html, &[(img1, "image/png", &p1)]))?
            .capture;
        let c2 = a
            .capture_mhtml(origin("two"), &package(&html, &[(img2, "image/png", &p2)]))?
            .capture;
        let history = a.article_history("press", "post")?;
        assert!(history.conflict && history.selected.is_none());
        assert_eq!(a.reading(&c1.uid)?.illustrations[1].status, "unbound");
        assert_eq!(a.reading(&c2.uid)?.illustrations[0].status, "unbound");
    }

    // Two captures that both leave an image unknown must not falsely merge.
    {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "demo")?;
        a.capture_mhtml(origin("one"), &package(&html, &[]))?;
        a.capture_mhtml(
            origin("two"),
            &package_with_headers("b2", "Tue, 16 Dec 2026 00:00:00 +0000", &html, &[]),
        )?;
        let history = a.article_history("press", "post")?;
        assert!(history.conflict && history.selected.is_none());
    }

    // One complete capture + one capture missing img:1 conflicts until late binding proves equality,
    // and a later contradictory binding on either capture re-introduces conflict.
    {
        let t = tempfile::tempdir()?;
        let mut a = Archive::init(t.path(), "demo")?;
        let c1 = a
            .capture_mhtml(
                origin("one"),
                &package(&html, &[(img1, "image/png", &p1), (img2, "image/png", &p2)]),
            )?
            .capture;
        let c2 = a
            .capture_mhtml(origin("two"), &package(&html, &[(img1, "image/png", &p1)]))?
            .capture;
        let before = a.article_history("press", "post")?;
        assert!(before.conflict && before.selected.is_none());

        a.bind_illustration(&c2.uid, "img:1", 200, &p2)?;
        let resolved = a.article_history("press", "post")?;
        assert!(!resolved.conflict);
        let selected = resolved.selected.expect("matching late binding resolves");
        let non_selected = if selected == c1.uid { &c2.uid } else { &c1.uid };

        a.bind_illustration(non_selected, "img:0", 300, &p3)?;
        let conflicted = a.article_history("press", "post")?;
        assert!(conflicted.conflict && conflicted.selected.is_none());
    }
    Ok(())
}
