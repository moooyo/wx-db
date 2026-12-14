use anyhow::Result;
use serde_json::{json, Value};
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog, Fact,
};
fn fact(stream: &str, key: &str, v: i64, payload: Value) -> Fact {
    Fact {
        account: "owner".into(),
        producer: "mock".into(),
        generation: "a".into(),
        stream: stream.into(),
        record: key.into(),
        uid: format!("{stream}:{key}:{v}"),
        observed: 99,
        version: v,
        payload,
    }
}
fn msg(i: i64, body: &str) -> Fact {
    fact(
        "message",
        &i.to_string(),
        1,
        json!({"room":"a","sender":"test","time":i,"order":i,"text":body}),
    )
}
fn append(a: &mut Archive, f: &Fact) -> Result<()> {
    a.append(&[serde_json::to_vec(f)?])?;
    Ok(())
}
fn filter(text: &str) -> Filter {
    Filter {
        text: text.into(),
        ..Default::default()
    }
}
#[test]
fn s01_archive_to_search_to_independent_restore() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let original = tmp.path().join("primary");
    let backup = tmp.path().join("backup");
    let mut a = Archive::init(&original, "owner")?;
    for i in [2, 3, 1, 4] {
        append(&mut a, &msg(i, "星巴克 Coffee"))?;
    }
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    let mut f = filter("星巴克");
    f.limit = 2;
    let page = s.run(&c, &f)?;
    assert_eq!(page.total, 4);
    assert_eq!(page.facets["a"], 4);
    assert_eq!(page.hits.len(), 2);
    assert_eq!(page.hits[0].root.message.time, 4);
    assert_eq!(page.hits[0].evidence[0].ranges, vec![(0, 9)]);
    let before = c.health()?.changes;
    let mut new = msg(1, "更新");
    new.version = 2;
    new.uid = "revised".into();
    append(&mut a, &new)?;
    c.advance(&a)?;
    assert_eq!(c.health()?.changes - before, 1);
    assert!(s.run(&c, &f).is_err());
    s.sync(&c)?;
    let latest = s.run(&c, &f)?;
    assert_eq!(latest.total, 3);
    assert_eq!(json!(latest.hits), json!(page.hits));
    let mut by_time = filter("星巴克");
    by_time.after = Some(3);
    by_time.before = Some(4);
    assert_eq!(s.run(&c, &by_time)?.total, 1);
    let handle = &latest.hits[0].root.handle;
    let context = c.context(handle, 2)?;
    a.backup(&backup)?;
    drop((s, c, a));
    let dest = tmp.path().join("restored");
    let restored = Archive::restore(&backup, &dest)?;
    let c = Catalog::open(&restored)?;
    let s = Search::open(&restored, &c)?;
    let again = s.run(&c, &f)?;
    assert_eq!(json!(again.hits), json!(latest.hits));
    assert_eq!(again.total, latest.total);
    assert_eq!(again.facets, latest.facets);
    assert_eq!(json!(c.context(handle, 2)?), json!(context));
    Ok(())
}
#[test]
fn rich_passages_and_replay() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "owner")?;
    let data: Value = serde_json::from_str(include_str!("../docs/search-contract-fixtures.json"))?;
    for row in data["rows"].as_array().unwrap() {
        let i = row[0].as_i64().unwrap();
        let mut f = msg(i, row[3].as_str().unwrap());
        f.payload["room"] = row[1].clone();
        f.payload["sender"] = row[2].clone();
        for (j, v) in row[4].as_array().unwrap().iter().enumerate() {
            let id = format!("{i}:{j}");
            let obj = a.put_object(id.as_bytes())?;
            append(
                &mut a,
                &fact(
                    "derivation",
                    &id,
                    1,
                    json!({"hash":obj.hash,"kind":"ocr","model":"fixture","text":v}),
                ),
            )?;
            append(
                &mut a,
                &fact(
                    "attachment",
                    &id,
                    1,
                    json!({"room":row[1],"target":f.anchor(),"hash":obj.hash,"slot":id,"role":"original","media_kind":"image"}),
                ),
            )?;
        }
        append(&mut a, &f)?;
    }
    let c = Catalog::open(&a)?;
    let s = Search::open(&a, &c)?;
    for case in data["exact_cases"].as_array().unwrap() {
        let p = &case[1];
        let text = p["all"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        let mut f = filter(&text);
        let opt = |name: &str| p[name].as_str().map(str::to_owned);
        f.kind = opt("field");
        f.exclude = opt("exclude");
        f.room = opt("room");
        f.sender = opt("sender");
        f.has_image = p["has_image"].as_bool().unwrap_or(false);
        let page = s.run(&c, &f)?;
        let got = page
            .hits
            .iter()
            .map(|h| h.root.message.time)
            .collect::<Vec<_>>();
        assert_eq!(json!(got), case[2], "{}", case[0]);
        if f.kind.as_deref() == Some("ocr") {
            for hit in &page.hits {
                assert!(!hit.evidence.is_empty());
                for evidence in &hit.evidence {
                    let hash = evidence.object_hash.as_ref().unwrap();
                    assert!(hit.root.attachments.iter().any(|a| &a.hash == hash));
                    assert_eq!(c.derivations(hash)?[0].text, evidence.text);
                }
            }
        }
        assert_eq!(page.total, got.len());
        assert_eq!(page.total, page.facets.values().sum::<usize>());
    }
    let mut query = filter("报销 发票");
    query.same_image = true;
    query.limit = 2;
    let mut results = Vec::new();
    loop {
        let page = s.run(&c, &query)?;
        assert_eq!(page.total, 5);
        assert_eq!(json!(page.facets), json!({"east":4,"west":1}));
        for hit in page.hits {
            results.push(hit.root.message.time);
            assert!(hit
                .evidence
                .iter()
                .all(|e| e.kind == "ocr" && e.ranges.len() == 2));
        }
        query.cursor = page.next_cursor;
        if query.cursor.is_none() {
            break;
        }
        let mut changed = query.clone();
        changed.same_image = false;
        changed.kind = Some("ocr".into());
        changed.has_image = true;
        assert!(s.run(&c, &changed).is_err());
    }
    assert_eq!(
        json!(results),
        data["correlation_probe"]["require_one_image"]
    );
    query.room = Some("east".into());
    query.before = Some(8);
    assert_eq!(s.run(&c, &query)?.total, 2);
    query.relevance = true;
    assert!(s.run(&c, &query).is_err());
    query.relevance = false;
    query.kind = Some("body".into());
    assert!(s.run(&c, &query).is_err());
    Ok(())
}
#[test]
fn same_image_rejects_broad_inputs_instead_of_counting_only_one_page() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "owner")?;
    let hash = a.put_object(&b"image"[..])?.hash;
    append(
        &mut a,
        &fact(
            "derivation",
            "ocr",
            1,
            json!({"hash":hash,"kind":"ocr","model":"fixture","text":"发票，报销"}),
        ),
    )?;
    for start in (1..=2049).step_by(250) {
        let mut batch = vec![];
        for i in start..(start + 250).min(2050) {
            let m = msg(i, "image");
            let mut a = fact(
                "attachment",
                &i.to_string(),
                1,
                json!({"room":"a","target":m.anchor(),"slot":"main","role":"original","hash":hash,"media_kind":"image"}),
            );
            if i == 2049 {
                a.payload["media_kind"] = json!("file");
            }
            batch.push(serde_json::to_vec(&m)?);
            batch.push(serde_json::to_vec(&a)?);
        }
        a.append(&batch)?;
    }
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    let mut q = filter("报销 发票");
    q.limit = 1;
    q.same_image = true;
    let page = s.run(&c, &q)?;
    assert_eq!(page.total, 2048);
    assert_eq!(page.hits[0].root.message.time, 2048);
    assert!(page.next_cursor.is_some());
    append(
        &mut a,
        &fact(
            "attachment",
            "2049",
            2,
            json!({"room":"a","target":msg(2049,"image").anchor(),"slot":"main","role":"original","hash":hash,"media_kind":"image"}),
        ),
    )?;
    c.advance(&a)?;
    s.sync(&c)?;
    assert!(s
        .run(&c, &q)
        .unwrap_err()
        .is::<wx_db::search::ImageQueryTooBroad>());
    q.after = Some(2049);
    assert_eq!(s.run(&c, &q)?.total, 1);
    q.exclude = Some("发票".into());
    assert_eq!(s.run(&c, &q)?.total, 0);
    Ok(())
}
#[test]
fn typed_edits_invalidate_only_the_affected_root() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut a = Archive::init(d.path(), "owner")?;
    let x = msg(1, "image");
    let hash = a.put_object(&b"file"[..])?.hash;
    append(&mut a, &x)?;
    append(&mut a, &msg(2, "second"))?;
    append(
        &mut a,
        &fact(
            "attachment",
            "s",
            1,
            json!({"room":"a","slot":"a","role":"original","hash":hash,"target":x.anchor()}),
        ),
    )?;
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    let old = s.seq();
    let f = filter("星巴克");
    assert_eq!(s.run(&c, &f)?.total, 0);
    append(
        &mut a,
        &fact(
            "derivation",
            "r",
            1,
            json!({"kind":"ocr","hash":hash,"text":"星巴克","model":"v1"}),
        ),
    )?;
    c.advance(&a)?;
    s.sync(&c)?;
    assert_eq!(s.seq(), old + 1);
    assert_eq!(s.run(&c, &f)?.total, 1);
    append(
        &mut a,
        &fact(
            "derivation",
            "r",
            2,
            json!({"kind":"ocr","hash":hash,"text":"另一条","model":"v2"}),
        ),
    )?;
    c.advance(&a)?;
    s.sync(&c)?;
    assert_eq!(s.run(&c, &f)?.total, 0);
    Ok(())
}
