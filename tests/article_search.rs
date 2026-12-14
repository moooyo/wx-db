use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::Parser;
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, io::Cursor};
use wx_db::{
    article::Completeness,
    article_search::{ArticleQuery, ArticleSearch},
    snapshots::Origin,
    Archive, Fact,
};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    query: ArticleQuery,
}

fn origin(
    publisher: &str,
    publication: &str,
    capture: &str,
    order: i64,
    observed_ms: i64,
) -> Origin {
    Origin {
        publisher: publisher.into(),
        publication: publication.into(),
        capture: capture.into(),
        observed_ms,
        editorial_order: Some(order),
        attested_full: true,
        push_uid: None,
        item: None,
    }
}

fn html(title: &str, body: &str) -> Vec<u8> {
    format!(
        r#"<html><body><h1 id="activity-name">{title}</h1><div id="js_content">{body}</div></body></html>"#
    )
    .into_bytes()
}

fn message_fact(uid: &str, text: &str) -> Vec<u8> {
    serde_json::to_vec(&Fact {
        uid: uid.into(),
        account: "lab".into(),
        producer: "mac".into(),
        generation: "g1".into(),
        stream: "message".into(),
        record: uid.into(),
        version: 1,
        observed: 5000,
        payload: json!({
            "room": "chat-1",
            "sender": "alice",
            "time": 5000,
            "order": 1,
            "text": text,
        }),
    })
    .unwrap()
}

#[test]
fn query_defaults_deserialize_clap_and_exact_page_shape() -> Result<()> {
    let empty: ArticleQuery = serde_json::from_str("{}")?;
    assert_eq!(empty.text, "");
    assert_eq!(empty.publisher, None);
    assert_eq!(empty.limit, 20);
    assert_eq!(empty.cursor, None);
    assert!(serde_json::from_str::<ArticleQuery>(r#"{"unknown":1}"#).is_err());

    let parsed = Cli::try_parse_from(["bin"])?;
    assert_eq!(parsed.query.text, "");
    assert_eq!(parsed.query.limit, 20);
    let parsed2 = Cli::try_parse_from([
        "bin",
        "Rust 语言",
        "--publisher",
        "tech",
        "--limit",
        "5",
        "--cursor",
        "abc",
    ])?;
    assert_eq!(parsed2.query.text, "Rust 语言");
    assert_eq!(parsed2.query.publisher.as_deref(), Some("tech"));
    assert_eq!(parsed2.query.limit, 5);
    assert_eq!(parsed2.query.cursor.as_deref(), Some("abc"));

    let t = tempfile::tempdir()?;
    let mut a = Archive::init(&t.path().join("a"), "lab")?;
    let cap = a.capture_html(
        origin("tech", "p1", "c1", 1, 2000),
        &html(
            "<b>标题\n第一行</b>",
            "<p>正文包含 <em>Rust 语言</em> 与中文摘要。</p>",
        ),
    )?;
    let search = ArticleSearch::open(&a)?;
    let reader = a.reader()?;
    let page = search.run(&reader, &ArticleQuery::default())?;
    let v: Value = serde_json::to_value(&page)?;
    let top_keys: BTreeSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        top_keys,
        BTreeSet::from(["archive_cut", "excluded", "hits", "next_cursor", "total"])
    );
    let hit = &v["hits"][0];
    let hit_keys: BTreeSet<&str> = hit
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        hit_keys,
        BTreeSet::from([
            "article",
            "observed_ms",
            "publication",
            "publisher",
            "snippet",
            "title",
            "uid",
        ])
    );
    assert_eq!(hit["uid"], cap.uid);
    assert_eq!(hit["title"], "标题 第一行");
    assert!(!hit["snippet"].as_str().unwrap().contains('<'));
    assert!(!hit["snippet"].as_str().unwrap().contains('\n'));
    Ok(())
}

#[test]
fn selection_isolation_mixed_queries_exact_publisher_and_message_separation() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut a = Archive::init(&t.path().join("a"), "lab")?;

    // Revision 1 superseded by revision 2: rev 1 text must never leak into search.
    a.capture_html(
        origin("alpha", "post-1", "r1", 1, 1000),
        &html("旧标题", "<p>旧版苹果专属内容</p>"),
    )?;
    let selected = a.capture_html(
        origin("alpha", "post-1", "r2", 2, 2000),
        &html("架构报告", "<p>新版香蕉与 A 座 101 室 Rust v2.1 实践</p>"),
    )?;

    // Later unselectable captures on the same article must never be promoted or mixed.
    let mut unattested = origin("alpha", "post-1", "r3", 3, 3000);
    unattested.attested_full = false;
    a.capture_html(unattested, &html("未认证", "<p>未认证草莓</p>"))?;
    let mut no_order = origin("alpha", "post-1", "r4", 4, 4000);
    no_order.editorial_order = None;
    a.capture_html(no_order, &html("无序", "<p>无序柠檬</p>"))?;
    let preview = a.capture_html(
        origin("alpha", "post-1", "r5", 5, 5000),
        r#"<div id="js_content"><p>付费预览芒果</p></div><div id="js_pay_area">Pay</div>"#
            .as_bytes(),
    )?;
    assert_eq!(preview.completeness, Completeness::PreviewOnly);

    // Distinct articles that are excluded: preview-only, partial, unattested, conflicted.
    a.capture_html(
        origin("alpha", "preview-only", "p1", 1, 2100),
        r#"<div id="js_content"><p>仅预览西瓜</p></div><div id="js_pay_area">Pay</div>"#.as_bytes(),
    )?;
    let partial = a.capture_html(
        origin("alpha", "partial-only", "p1", 1, 2200),
        r#"<div id="js_content"><p>残缺图片樱桃</p><img src="data:image/gif;base64,R0lGODlh"></div>"#.as_bytes(),
    )?;
    assert_eq!(partial.completeness, Completeness::Partial);
    let mut only_unattested = origin("alpha", "unattested-only", "p1", 1, 2300);
    only_unattested.attested_full = false;
    a.capture_html(only_unattested, &html("未认证文章", "<p>未认证桃子</p>"))?;
    a.capture_html(
        origin("alpha", "conflict-only", "c1", 1, 2400),
        &html("冲突一", "<p>冲突版本甲</p>"),
    )?;
    a.capture_html(
        origin("alpha", "conflict-only", "c2", 1, 2500),
        &html("冲突二", "<p>冲突版本乙</p>"),
    )?;

    // Reprint under a different publisher with prefix-similar name tests exact publisher filter.
    let reprint = a.capture_html(
        origin("alpha-extra", "post-1", "r2", 2, 2600),
        &html("架构报告", "<p>新版香蕉与 A 座 101 室 Rust v2.1 实践</p>"),
    )?;

    // Ordinary message must stay isolated from article search.
    a.append(&[message_fact("msg-1", "仅限聊天消息的新版香蕉")])?;

    let search = ArticleSearch::open(&a)?;
    let reader = a.reader()?;

    for forbidden in [
        "旧版苹果",
        "未认证草莓",
        "无序柠檬",
        "付费预览芒果",
        "仅预览西瓜",
        "残缺图片樱桃",
        "未认证桃子",
        "冲突版本甲",
        "仅限聊天消息",
    ] {
        let p = search.run(
            &reader,
            &ArticleQuery {
                text: forbidden.into(),
                ..Default::default()
            },
        )?;
        assert_eq!(p.total, 0, "unexpected hit for {forbidden}");
        assert_eq!(p.excluded, 4);
    }

    // Chinese + mixed + quoted bridged phrase + multi-clause across title and body.
    for q in [
        "新版香蕉",
        "\"A 座 101\"",
        "Rust",
        "v2.1",
        "架构报告 新版香蕉",
    ] {
        let p = search.run(
            &reader,
            &ArticleQuery {
                text: q.into(),
                ..Default::default()
            },
        )?;
        assert_eq!(p.total, 2, "expected 2 hits for {q}");
        assert_eq!(p.hits[0].uid, reprint.uid);
        assert_eq!(p.hits[1].uid, selected.uid);
        assert_eq!(p.excluded, 4);
    }

    // Exact publisher filtering (no prefix, no case folding, unknown returns 0).
    let exact = search.run(
        &reader,
        &ArticleQuery {
            text: "新版香蕉".into(),
            publisher: Some("alpha".into()),
            ..Default::default()
        },
    )?;
    assert_eq!(exact.total, 1);
    assert_eq!(exact.hits[0].uid, selected.uid);
    for miss in ["Alpha", "alph", "nonexistent"] {
        let p = search.run(
            &reader,
            &ArticleQuery {
                text: "新版香蕉".into(),
                publisher: Some(miss.into()),
                ..Default::default()
            },
        )?;
        assert_eq!(p.total, 0);
        assert!(p.hits.is_empty());
    }

    // Invalid query syntax fails closed.
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "\"unclosed".into(),
                ..Default::default()
            }
        )
        .is_err());
    Ok(())
}

#[test]
fn pagination_cursor_binding_no_rebuild_on_messages_and_safe_cleanup() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;

    let mut expected_uids = Vec::new();
    for i in 1..=5i64 {
        // Articles 3 and 4 share observed_ms to exercise deterministic tie-breaking.
        let ts = if i == 4 { 3000 } else { i * 1000 };
        let cap = a.capture_html(
            origin("pub", &format!("art-{i}"), "c1", 1, ts),
            &html(
                &format!("第{i}篇"),
                &format!("<p>共同关键词 内容编号{i}</p>"),
            ),
        )?;
        expected_uids.push(cap.uid);
    }

    let search = ArticleSearch::open(&a)?;
    assert!(search.is_current(&a)?);
    let reader = a.reader()?;
    assert!(search.is_current_reader(&reader)?);

    // Find the active generation directory and place both an internal marker and unknown siblings.
    let base = root.join("indexes/articles");
    let gens: Vec<_> = fs::read_dir(&base)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    assert_eq!(gens.len(), 1);
    let gen1 = gens[0].clone();
    let reopen_marker = gen1.join("no_rebuild_marker");
    fs::write(&reopen_marker, b"keep")?;
    let unknown_file = base.join("user-note.txt");
    let unknown_dir = base.join("custom-folder");
    fs::write(&unknown_file, b"untouched")?;
    fs::create_dir(&unknown_dir)?;

    // Paginate through all 5 hits with limit=2.
    let mut seen = Vec::new();
    let mut cursor = None;
    let mut first_cursor = None;
    loop {
        let page = search.run(
            &reader,
            &ArticleQuery {
                text: "共同关键词".into(),
                limit: 2,
                cursor: cursor.clone(),
                ..Default::default()
            },
        )?;
        assert_eq!(page.total, 5);
        for hit in page.hits {
            seen.push(hit.uid);
        }
        if first_cursor.is_none() {
            first_cursor = page.next_cursor.clone();
        }
        if page.next_cursor.is_none() {
            break;
        }
        cursor = page.next_cursor;
    }
    assert_eq!(seen.len(), 5);
    assert_eq!(
        seen.iter().cloned().collect::<BTreeSet<_>>(),
        expected_uids.iter().cloned().collect::<BTreeSet<_>>()
    );

    // Cursor is strictly bound to query parameters.
    let c1 = first_cursor.unwrap();
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "".into(),
                limit: 2,
                cursor: Some(c1.clone()),
                ..Default::default()
            }
        )
        .is_err());
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "共同关键词".into(),
                publisher: Some("pub".into()),
                limit: 2,
                cursor: Some(c1.clone()),
            }
        )
        .is_err());
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "共同关键词".into(),
                limit: 3,
                cursor: Some(c1.clone()),
                ..Default::default()
            }
        )
        .is_err());
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "共同关键词".into(),
                limit: 2,
                cursor: Some("not-hex".into()),
                ..Default::default()
            }
        )
        .is_err());

    // Appending ordinary messages and non-article blobs must NOT invalidate or rebuild the index.
    a.append(&[message_fact("m-extra", "普通聊天记录")])?;
    a.put_object(&b"unrelated-attachment-bytes"[..])?;
    assert!(search.is_current(&a)?);
    assert!(search.is_current_reader(&reader)?);
    let page_after_msg = search.run(&reader, &ArticleQuery::default())?;
    assert_eq!(page_after_msg.total, 5);
    assert_eq!(page_after_msg.archive_cut, a.head()?);

    drop(search);
    let reopened = ArticleSearch::open(&a)?;
    assert!(
        reopen_marker.exists(),
        "reopen on same article cut must not rebuild"
    );

    // Capturing a new article invalidates old instance, builds a new generation, cleans only
    // confirmed prior generations, preserves unknown entries, and rejects old cursors.
    a.capture_html(
        origin("pub", "art-6", "c1", 1, 6000),
        &html("第6篇", "<p>共同关键词 新增文章</p>"),
    )?;
    assert!(!reopened.is_current(&a)?);
    assert!(!reopened.is_current_reader(&reader)?);
    assert!(reopened.run(&reader, &ArticleQuery::default()).is_err());

    let rebuilt = ArticleSearch::open(&a)?;
    assert!(rebuilt.is_current(&a)?);
    assert!(
        !gen1.exists(),
        "prior confirmed generation should be cleaned up"
    );
    assert!(unknown_file.exists(), "unknown file must never be deleted");
    assert!(
        unknown_dir.exists(),
        "unknown directory must never be deleted"
    );
    assert_eq!(rebuilt.run(&reader, &ArticleQuery::default())?.total, 6);
    assert!(rebuilt
        .run(
            &reader,
            &ArticleQuery {
                text: "共同关键词".into(),
                limit: 2,
                cursor: Some(c1),
                ..Default::default()
            }
        )
        .is_err());
    drop(reopened);
    Ok(())
}

#[test]
fn fail_closed_on_quarantine_tampering_and_offline_store() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;

    // Two revisions for one article + one healthy sibling article.
    a.capture_html(
        origin("pub", "doc-1", "r1", 1, 1000),
        &html("旧版", "<p>旧版保留文本</p>"),
    )?;
    let rev2 = a.capture_html(
        origin("pub", "doc-1", "r2", 2, 2000),
        &html("新版", "<p>新版关键内容</p>"),
    )?;
    let healthy = a.capture_html(
        origin("pub", "doc-2", "r1", 1, 3000),
        &html("健康文章", "<p>完好无损的正文</p>"),
    )?;

    let search = ArticleSearch::open(&a)?;
    let reader = a.reader()?;
    assert_eq!(search.run(&reader, &ArticleQuery::default())?.total, 2);

    // Tampering with document bytes on disk fails closed even before audit runs.
    let doc_path = root
        .join("objects")
        .join(&rev2.document_hash[..2])
        .join(&rev2.document_hash);
    fs::write(&doc_path, b"corrupted")?;
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "新版关键内容".into(),
                ..Default::default()
            }
        )
        .is_err());

    // After audit detects and quarantines the damaged object, health_revision advances:
    // the old search snapshot fails closed even when querying the healthy article.
    assert!(a.audit().is_err());
    assert!(!search.is_current(&a)?);
    assert!(!search.is_current_reader(&reader)?);
    assert!(search
        .run(
            &reader,
            &ArticleQuery {
                text: "完好无损".into(),
                ..Default::default()
            }
        )
        .is_err());

    // Rebuilding excludes the quarantined article and never demotes to revision 1.
    let rebuilt = ArticleSearch::open(&a)?;
    let browse = rebuilt.run(&reader, &ArticleQuery::default())?;
    assert_eq!(browse.total, 1);
    assert_eq!(browse.excluded, 1);
    assert_eq!(browse.hits[0].uid, healthy.uid);
    assert_eq!(
        rebuilt
            .run(
                &reader,
                &ArticleQuery {
                    text: "旧版保留文本".into(),
                    ..Default::default()
                }
            )?
            .total,
        0
    );

    // Offline object store must be rejected by both run() and open() without polluting generation.
    let marker = root.join("objects/.store");
    let backup_marker = t.path().join("store.marker");
    fs::rename(&marker, &backup_marker)?;
    assert!(rebuilt.run(&reader, &ArticleQuery::default()).is_err());
    drop(rebuilt);
    fs::remove_dir_all(root.join("indexes/articles"))?;
    assert!(ArticleSearch::open(&a).is_err());
    assert!(
        !root.join("indexes/articles").exists()
            || fs::read_dir(root.join("indexes/articles"))?
                .next()
                .is_none(),
        "offline open must never persist a polluted empty generation"
    );

    // Once the store is back online, open() builds cleanly with the healthy article.
    fs::rename(&backup_marker, &marker)?;
    let online = ArticleSearch::open(&a)?;
    let page = online.run(&reader, &ArticleQuery::default())?;
    assert_eq!(page.total, 1);
    assert_eq!(page.excluded, 1);
    assert_eq!(page.hits[0].uid, healthy.uid);
    Ok(())
}

#[test]
fn late_body_publications_invalidate_without_another_fact() -> Result<()> {
    let t = tempfile::tempdir()?;
    let mut source = Archive::init(&t.path().join("source"), "lab")?;
    let c = source.capture_html(
        origin("pub", "post", "one", 1, 1),
        &html("Title", "<p>late text</p>"),
    )?;
    let mut a = Archive::init(&t.path().join("dest"), "lab")?;
    a.append(&[source.raw(&c.uid)?.unwrap()])?;
    let before = ArticleSearch::open(&a)?;
    let reader = a.reader()?;
    assert_eq!(before.run(&reader, &Default::default())?.excluded, 1);
    a.put_object(&b"unrelated"[..])?;
    assert!(before.is_current(&a)?);
    a.put_object(source.object(&c.raw_hash)?)?;
    assert!(!before.is_current(&a)?);
    let partial = ArticleSearch::open(&a)?;
    assert_eq!(partial.run(&reader, &Default::default())?.total, 0);
    a.put_object(source.object(&c.document_hash)?)?;
    assert!(!partial.is_current(&a)?);
    let ready = ArticleSearch::open(&a)?.run(&reader, &Default::default())?;
    assert_eq!(ready.archive_cut, 1);
    assert_eq!(ready.hits[0].uid, c.uid);
    Ok(())
}

fn png(value: u8) -> Result<Vec<u8>> {
    let mut out = Cursor::new(Vec::new());
    image::GrayImage::from_pixel(2, 2, image::Luma([value]))
        .write_to(&mut out, image::ImageFormat::Png)?;
    Ok(out.into_inner())
}

fn mhtml(boundary: &str, date: &str, html: &str, parts: &[(&str, &str, &[u8])]) -> Vec<u8> {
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
fn mhtml_equivalence_late_binding_invalidation_chat_isolation_and_health() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "lab")?;
    let pic1 = png(5)?;
    let pic2 = png(6)?;
    let img_url = "https://example.invalid/pic.png";

    // Article 1: two equivalent MHTML captures differing in boundary, Date, unrelated CSS, and chrome.
    let body1_a = format!(
        "<html><head><title>T1 A</title></head><body><div>Reads 1</div><h1 id='activity-name'>封装一致</h1><div id='js_content'><p>同版检索词 alpha</p><img data-src='{img_url}'></div></body></html>"
    );
    let body1_b = format!(
        "<html><head><title>T1 B</title></head><body><div>Reads 9</div><h1 id='activity-name'>封装一致</h1><div id='js_content'><p>同版检索词 alpha</p><img src='{img_url}'></div></body></html>"
    );
    let a1_c1 = a
        .capture_mhtml(
            origin("press", "art-eq", "c1", 1, 1000),
            &mhtml(
                "b-one",
                "Mon, 15 Dec 2026 01:00:00 +0000",
                &body1_a,
                &[
                    (img_url, "image/png", &pic1),
                    ("https://example.invalid/a.css", "text/css", b".a{}"),
                ],
            ),
        )?
        .capture;
    let a1_c2 = a
        .capture_mhtml(
            origin("press", "art-eq", "c2", 1, 1500),
            &mhtml(
                "b-two",
                "Tue, 16 Dec 2026 02:00:00 +0000",
                &body1_b,
                &[(img_url, "image/png", &pic1)],
            ),
        )?
        .capture;

    // Article 2: one MHTML with image, one MHTML missing the image part (conflicts until late binding).
    let body2_a = format!(
        "<html><head><title>Late A</title></head><body><h1 id='activity-name'>迟到绑定</h1><div id='js_content'><p>迟到检索词 beta</p><img src='{img_url}'></div></body></html>"
    );
    let body2_b = format!(
        "<html><head><title>Late B</title></head><body><h1 id='activity-name'>迟到绑定</h1><div id='js_content'><p>迟到检索词 beta</p><img src='{img_url}'></div></body></html>"
    );
    let a2_c1 = a
        .capture_mhtml(
            origin("press", "art-late", "c1", 1, 2000),
            &mhtml(
                "b-three",
                "Mon, 15 Dec 2026 03:00:00 +0000",
                &body2_a,
                &[(img_url, "image/png", &pic1)],
            ),
        )?
        .capture;
    let a2_c2 = a
        .capture_mhtml(
            origin("press", "art-late", "c2", 1, 2500),
            &mhtml("b-four", "Tue, 16 Dec 2026 04:00:00 +0000", &body2_b, &[]),
        )?
        .capture;
    assert_ne!(a2_c1.document_hash, a2_c2.document_hash);

    let search = ArticleSearch::open(&a)?;
    let reader = a.reader()?;
    let page = search.run(&reader, &ArticleQuery::default())?;
    assert_eq!(page.total, 1);
    assert_eq!(page.excluded, 1);
    assert_eq!(page.hits[0].publication, "art-eq");

    // Mark the current index generation to prove unrelated chat writes + chat bindings do not rebuild.
    let base = root.join("indexes/articles");
    let gen_dir = fs::read_dir(&base)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .next()
        .expect("active generation");
    let marker = gen_dir.join("keep_without_rebuild");
    fs::write(&marker, b"1")?;

    a.append(&[message_fact("chat-msg-1", "unrelated chat text")])?;
    let chat_blob_hash = a.put_object(&b"chat-attachment-bytes"[..])?.hash;
    let chat_binding = Fact {
        uid: "chat-binding-1".into(),
        account: "lab".into(),
        producer: "mac".into(),
        generation: "g1".into(),
        stream: "resource_binding".into(),
        record: "chat-binding-1".into(),
        version: 1,
        observed: 5100,
        payload: json!({"owner":"chat-msg-1","slot":"att:0","hash":chat_blob_hash}),
    };
    a.append(&[serde_json::to_vec(&chat_binding)?])?;
    assert!(search.is_current(&a)?);
    assert!(search.is_current_reader(&reader)?);
    assert_eq!(search.run(&reader, &ArticleQuery::default())?.total, 1);
    drop(search);
    let reopened = ArticleSearch::open(&a)?;
    assert!(
        marker.exists(),
        "chat message and chat binding must not rebuild article index"
    );

    // Late matching binding on art-late/c2 invalidates the index and makes art-late searchable.
    a.bind_illustration(&a2_c2.uid, "img:0", 3000, &pic1)?;
    assert!(!reopened.is_current(&a)?);
    assert!(!reopened.is_current_reader(&reader)?);
    assert!(reopened.run(&reader, &ArticleQuery::default()).is_err());

    let after_bind = ArticleSearch::open(&a)?;
    let both = after_bind.run(&reader, &ArticleQuery::default())?;
    assert_eq!(both.total, 2);
    assert_eq!(both.excluded, 0);
    let beta_hit = after_bind.run(
        &reader,
        &ArticleQuery {
            text: "迟到检索词".into(),
            ..Default::default()
        },
    )?;
    assert_eq!(beta_hit.total, 1);
    assert_eq!(beta_hit.hits[0].publication, "art-late");

    // Late conflicting binding on the non-selected equivalent capture of art-eq invalidates and excludes it.
    let eq_selected = a.article_history("press", "art-eq")?.selected.unwrap();
    let eq_other = if eq_selected == a1_c1.uid {
        &a1_c2.uid
    } else {
        &a1_c1.uid
    };
    a.bind_illustration(eq_other, "img:0", 4000, &pic2)?;
    assert!(!after_bind.is_current(&a)?);
    let after_conflict = ArticleSearch::open(&a)?;
    let one_left = after_conflict.run(&reader, &ArticleQuery::default())?;
    assert_eq!(one_left.total, 1);
    assert_eq!(one_left.excluded, 1);
    assert_eq!(one_left.hits[0].publication, "art-late");

    // Quarantining the document blob of a competing capture fails closed even if the sibling capture is intact.
    let late_selected = a.article_history("press", "art-late")?.selected.unwrap();
    let late_other = if late_selected == a2_c1.uid {
        &a2_c2
    } else {
        &a2_c1
    };
    let doc_path = root
        .join("objects")
        .join(&late_other.document_hash[..2])
        .join(&late_other.document_hash);
    fs::write(&doc_path, b"damaged")?;
    assert!(a.audit().is_err());
    assert!(!after_conflict.is_current(&a)?);
    assert!(a.article_history("press", "art-late")?.selected.is_none());
    let after_quarantine = ArticleSearch::open(&a)?;
    let empty = after_quarantine.run(&reader, &ArticleQuery::default())?;
    assert_eq!(empty.total, 0);
    assert_eq!(empty.excluded, 2);
    Ok(())
}
