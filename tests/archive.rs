use anyhow::Result;
use serde_json::{json, Value};
use std::fs;
use wx_db::{Archive, Catalog, Fact};
fn fact(kind: &str, key: &str, v: i64, body: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"uid":format!("{kind}:{key}:{v}"),"producer":"test","account":"owner","generation":"one","stream":kind,"record":key,"version":v,"observed":100+v,"payload":body})).unwrap()
}
fn msg(key: &str, v: i64, body: &str, srv: u64) -> Vec<u8> {
    fact(
        "message",
        key,
        v,
        json!({"room":"one","sender":"peer","time":100,"order":5,"server_id":srv,"text":body}),
    )
}
fn uid(raw: &[u8]) -> String {
    Fact::parse(raw).unwrap().anchor()
}
#[test]
fn r01_durable_retry_conflict_and_invalid_roots() -> Result<()> {
    let d = tempfile::tempdir()?;
    let p = d.path().join("db");
    assert!(Archive::open(&p).is_err());
    assert!(!p.exists());
    let mut a = Archive::init(&p, "owner")?;
    assert!(Archive::init(&p, "owner").is_err());
    assert!(Archive::open(&p).is_err());
    let items = [
        msg("a", 1, "ok", 0),
        msg("b", 1, "ok", 0),
        msg("c", 1, "ok", 0),
    ];
    assert_eq!(a.append(&items)?.inserted, 3);
    assert_eq!(a.append(&items)?.inserted, 0);
    assert!(a
        .append(&[msg("d", 1, "ok", 0), msg("a", 1, "other", 0)])
        .is_err());
    assert_eq!(a.head()?, 3);
    let mut bad: Value = serde_json::from_slice(&items[0])?;
    bad["account"] = json!("wrong");
    assert!(a.append(&[serde_json::to_vec(&bad)?]).is_err());
    let mut raw = vec![];
    a.export(&mut raw)?;
    assert_eq!(a.import(raw.as_slice())?, 0);
    drop(a);
    let a = Archive::open(&p)?;
    assert_eq!(Catalog::open(&a)?.health()?.messages, 3);
    Ok(())
}
#[test]
fn r02_r03_metadata_and_recurrence() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut a = Archive::init(d.path(), "owner")?;
    let mut rows = vec![];
    for (v, name) in [(1, "A"), (2, "B"), (3, "A")] {
        rows.push(fact(
            "name",
            "peer",
            v,
            json!({"handle":"peer","kind":"nick","scope":"global","name":name}),
        ));
    }
    let orig = msg("a", 1, "same", 0);
    rows.push(fact("message","a",2,json!({"room":"one","sender":"corrected","time":107,"order":900,"outgoing":true,"text":"same","status":"sent"})));
    rows.push(orig.clone());
    rows.push(fact("future", "u", 1, json!({"unknown":null})));
    a.append(&rows)?;
    let c = Catalog::open(&a)?;
    let names = c.names()?;
    assert_eq!(names.len(), 3);
    assert!(names[2].current);
    assert_eq!(names[2].name.name, "A");
    let r = c.get(&uid(&orig))?;
    assert_eq!(r.message.sender, "corrected");
    assert_eq!(r.message.order, 900);
    assert_eq!(c.health()?.unresolved, 1);
    assert_eq!(a.raw("future:u:1")?, Some(rows.last().unwrap().clone()));
    Ok(())
}
#[test]
fn r04_backfill_by_source_anchor_only() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut a = Archive::init(d.path(), "owner")?;
    let x = msg("x", 1, "first", 0);
    let y = msg("y", 1, "second", 0);
    a.append(&[x.clone(), y.clone()])?;
    let mut c = Catalog::open(&a)?;
    a.append(&[msg("y", 2, "second", 15)])?;
    c.advance(&a)?;
    assert_eq!(c.get(&uid(&x))?.message.text, "first");
    assert_eq!(c.get(&uid(&y))?.message.server_id, Some(15));
    assert_eq!(c.timeline("one", 50)?.len(), 2);
    Ok(())
}
#[test]
fn r05_six_permutations_eighteen_prefixes() -> Result<()> {
    let items = [
        msg("x", 1, "text", 15),
        fact(
            "message",
            "y",
            1,
            json!({"room":"one","sender":"peer","time":105,"order":10,"text":"yes","reply":15}),
        ),
        fact(
            "message",
            "z",
            1,
            json!({"room":"one","sender":"peer","time":109,"order":12,"text":"notice","recall":15}),
        ),
    ];
    let mut oracle = None;
    for perm in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let d = tempfile::tempdir()?;
        let mut a = Archive::init(d.path(), "owner")?;
        let mut c = Catalog::open(&a)?;
        for i in perm {
            let batch = std::slice::from_ref(&items[i]);
            a.append(batch)?;
            c.advance(&a)?;
            assert_eq!(a.append(batch)?.inserted, 0);
            let fresh = Catalog::rebuild(&a)?;
            assert_eq!(
                json!(c.timeline("one", 30)?),
                json!(fresh.timeline("one", 30)?)
            );
            assert_eq!(c.issues()?, fresh.issues()?);
            c = fresh;
        }
        let root = uid(&items[0]);
        assert_eq!(c.get(&uid(&items[1]))?.reply_to, Some(root.clone()));
        assert_eq!(c.get(&root)?.recalled_by, vec![uid(&items[2])]);
        assert_eq!(c.health()?.unresolved, 0);
        let actual = json!(c.context(&root, 5)?);
        assert_eq!(*oracle.get_or_insert(actual.clone()), actual);
    }
    Ok(())
}
#[test]
fn server_id_deltas_match_rebuild_for_late_targets_duplicates_and_edits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut a = Archive::init(dir.path(), "owner")?;
    a.append(&[msg("seed", 1, "first", 1)])?;
    let mut c = Catalog::open(&a)?;
    let quote = |v: i64, id: u64| {
        fact(
            "message",
            "quote",
            v,
            json!({"room":"one","sender":"peer","time":101,"order":6,"text":"reply","reply":id}),
        )
    };
    let last = u64::MAX;
    let target = msg("target", 1, "late", last);
    for changes in [
        vec![msg("a", 1, "second", 2), msg("b", 1, "third", 3)],
        vec![quote(1, last)],
        vec![target.clone()],
        vec![msg("other", 1, "disagree", last)],
        vec![quote(2, 4), msg("other", 2, "moved", 5)],
        vec![msg("new", 1, "fourth", 4)],
    ] {
        a.append(&changes)?;
        c.advance(&a)?;
        let rebuilt = Catalog::rebuild(&a)?;
        assert_eq!(
            json!(c.timeline("one", 30)?),
            json!(rebuilt.timeline("one", 30)?)
        );
        assert_eq!(c.issues()?, rebuilt.issues()?);
    }
    assert!(c.issues()?.is_empty());
    assert_eq!(
        c.get(&uid(&quote(2, 4)))?.reply_to,
        Some(uid(&msg("new", 1, "fourth", 4)))
    );
    Ok(())
}

#[test]
fn r06_r07_pending_actions_and_negative_decisions() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut a = Archive::init(d.path(), "owner")?;
    let x = msg("x", 1, "first", 9);
    let y = msg("y", 1, "other", 9);
    let left = uid(&x);
    let right = uid(&y);
    a.append(&[fact(
        "decision",
        "note",
        1,
        json!({"room":"one","op":"note","target":left,"value":"keep"}),
    )])?;
    let mut c = Catalog::open(&a)?;
    assert_eq!(c.health()?.unresolved, 1);
    a.append(&[x, y])?;
    c.advance(&a)?;
    assert!(c.get(&left)?.conflict);
    assert_eq!(c.get(&left)?.notes.len(), 1);
    a.append(&[
        fact(
            "decision",
            "split",
            1,
            json!({"room":"one","op":"distinct","left":left,"right":right}),
        ),
        fact(
            "decision",
            "note",
            2,
            json!({"room":"one","op":"note","target":left,"value":null}),
        ),
    ])?;
    let c = Catalog::rebuild(&a)?;
    assert_eq!(c.health()?.messages, 2);
    assert_eq!(c.get(&left)?.message.text, "first");
    assert!(c.get(&left)?.notes.is_empty());
    assert_ne!(c.get(&left)?.handle, c.get(&right)?.handle);
    Ok(())
}
#[test]
fn r10_r12_to_r14_r20_restore_without_catalog() -> Result<()> {
    let d = tempfile::tempdir()?;
    let root = d.path().join("source");
    let mut a = Archive::init(&root, "owner")?;
    let bundle = d.path().join("bundle");
    let x = msg("x", 1, "voice", 10);
    let h = uid(&x);
    let obj = a.put_object(&b"one"[..])?;
    assert_eq!(a.put_object(&b"one"[..])?, obj);
    let mut items = vec![fact(
        "derivation",
        "d",
        1,
        json!({"hash":obj.hash,"kind":"voice","model":"fixture","text":"meeting","segments":[{"start_ms":500,"end_ms":1000,"text":"meeting"}]}),
    )];
    for k in ["first", "second"] {
        items.push(fact(
            "attachment",
            k,
            1,
            json!({"room":"one","target":h,"slot":k,"role":"original","hash":obj.hash}),
        ));
    }
    a.append(&items)?;
    let c = Catalog::open(&a)?;
    assert_eq!(c.health()?.unresolved, 2);
    drop(c);
    a.append(&[x])?;
    let inv = a.backup(&bundle)?;
    assert!(!bundle.join("catalog").exists());
    assert_eq!(inv.objects.len(), 1);
    assert!(inv.missing.is_empty());
    let incarnation = a.identity().incarnation.clone();
    drop(a);
    let copy = Archive::restore(&bundle, &d.path().join("restored"))?;
    assert_ne!(copy.identity().incarnation, incarnation);
    assert_eq!(copy.audit()?, inv);
    let c = Catalog::open(&copy)?;
    assert_eq!(c.health()?.unresolved, 0);
    assert_eq!(c.get(&h)?.attachments.len(), 2);
    assert_eq!(c.derivations(&obj.hash)?[0].segments[0].start_ms, 500);
    fs::write(
        bundle.join("objects").join(&obj.hash[..2]).join(&obj.hash),
        b"bad",
    )?;
    assert!(Archive::restore(&bundle, &d.path().join("bad")).is_err());
    assert!(!d.path().join("bad").exists());
    Ok(())
}
