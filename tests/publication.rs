use anyhow::Result;
use serde_json::json;
use wx_db::{
    publication::Candidate,
    search::{Filter, Search},
    Archive, Catalog, Fact,
};
fn fact(kind: &str, key: &str, v: i64, payload: serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(&Fact {
        uid: format!("{kind}_{key}_{v}"),
        producer: "demo".into(),
        account: "test".into(),
        generation: "first".into(),
        stream: kind.into(),
        record: key.into(),
        version: v,
        observed: 100,
        payload,
    })
    .unwrap()
}
fn message(key: &str) -> Vec<u8> {
    fact(
        "message",
        key,
        1,
        json!({"room":"friends","sender":"peer","time":20,"order":4,"text":"meeting"}),
    )
}
fn q(s: &str) -> Filter {
    Filter {
        text: s.into(),
        ..Default::default()
    }
}
#[test]
fn staged_rebuild_catches_up_without_overwriting_old_view() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut archive = Archive::init(dir.path(), "test")?;
    archive.append(&[message("one")])?;
    let old = Catalog::open(&archive)?;
    let reader = Search::open(&archive, &old)?;
    let build = Candidate::build(archive.reader()?)?;
    assert_eq!(Catalog::open(&archive)?.epoch, old.epoch);
    archive.append(&[message("two")])?;
    let (new, index, _) = build.publish(&archive)?;
    assert_ne!(old.epoch, new.epoch);
    assert_eq!(Catalog::open(&archive)?.epoch, new.epoch);
    assert_eq!(reader.run(&old, &q("meeting"))?.total, 1);
    assert_eq!(index.run(&new, &q("meeting"))?.total, 2);
    assert!(reader.run(&new, &q("meeting")).is_err());
    let other = tempfile::tempdir()?;
    let incompatible = Archive::init(other.path(), "test")?;
    assert!(Candidate::build(incompatible.reader()?)?
        .publish(&archive)
        .is_err());
    assert_eq!(Catalog::open(&archive)?.epoch, new.epoch);
    Ok(())
}
#[test]
fn staged_generation_cannot_be_published_into_a_restored_copy() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut source = Archive::init(&tmp.path().join("source"), "test")?;
    source.append(&[message("original")])?;
    let staged = Candidate::build(source.reader()?)?;
    let bundle = tmp.path().join("bundle");
    source.backup(&bundle)?;
    let copy = Archive::restore(&bundle, &tmp.path().join("copy"))?;
    let current = Catalog::open(&copy)?;
    assert_eq!(source.identity().uid, copy.identity().uid);
    assert_ne!(source.identity().incarnation, copy.identity().incarnation);
    assert!(staged.publish(&copy).is_err());
    assert_eq!(Catalog::open(&copy)?.epoch, current.epoch);
    Ok(())
}

#[test]
fn choices_restore_and_only_one_version_is_searchable() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(&tmp.path().join("origin"), "test")?;
    let msg = message("a");
    let target = Fact::parse(&msg)?.anchor();
    let hash = a.put_object(&b"sample audio"[..])?.hash;
    let slot = |i| {
        fact(
            "attachment",
            i,
            1,
            json!({"room":"friends","target":target,"slot":i,"role":"original","media_kind":"voice","hash":hash}),
        )
    };
    let transcript = |model: &str, text: &str| {
        fact(
            "derivation",
            model,
            1,
            json!({"kind":"voice","model":model,"hash":hash,"text":text,"segments":[{"start_ms":700,"end_ms":1400,"text":text}]}),
        )
    };
    let select = |v: i64, uid: &str| {
        fact(
            "selection",
            "chosen",
            v,
            json!({"observation":uid,"hash":hash,"kind":"voice"}),
        )
    };
    a.append(&[msg, slot("x"), slot("y")])?;
    let mut c = Catalog::open(&a)?;
    let coverage = c.coverage(&a)?;
    assert_eq!(coverage.current_placements, 2);
    assert_eq!(coverage.referenced_objects, 1);
    assert_eq!(coverage.pending_by_kind["voice"], 1);
    a.append(&[transcript("first", "early"), transcript("second", "later")])?;
    c.advance(&a)?;
    assert_eq!(c.coverage(&a)?.unresolved_selections, 1);
    let media = c.media(&a.reader()?, &target)?;
    assert_eq!(media[0].candidates.len(), 2);
    assert!(media[0].candidates.iter().all(|d| !d.selected));
    let mut search = Search::open(&a, &c)?;
    assert_eq!(search.run(&c, &q("later"))?.total, 0);
    a.append(&[select(1, "derivation_second_1")])?;
    c.advance(&a)?;
    search.sync(&c)?;
    assert_eq!(search.run(&c, &q("later"))?.total, 1);
    assert!(c.coverage(&a)?.pending_by_kind.is_empty());
    a.append(&[select(2, "derivation_first_1")])?;
    c.advance(&a)?;
    search.sync(&c)?;
    assert_eq!(search.run(&c, &q("later"))?.total, 0);
    assert_eq!(search.run(&c, &q("early"))?.total, 1);
    let bundle = tmp.path().join("bundle");
    a.backup(&bundle)?;
    let copy = Archive::restore(&bundle, &tmp.path().join("copy"))?;
    let view = Catalog::open(&copy)?;
    let choices = view.media(&copy.reader()?, &target)?;
    assert_eq!(choices.len(), 2);
    let pick = choices[0].candidates.iter().find(|d| d.selected).unwrap();
    assert_eq!(pick.observation, "derivation_first_1");
    assert_eq!(choices[0].selected[0].model, "first");
    assert_eq!(choices[0].selected[0].segments[0].start_ms, 700);
    assert_eq!(view.derivations(&hash)?.len(), 2);
    Ok(())
}
#[test]
fn pending_selection_never_falls_back_to_another_object() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "test")?;
    let msg = message("a");
    let h = Fact::parse(&msg)?.anchor();
    let hash = "b".repeat(64);
    a.append(&[msg,fact("selection","one",1,json!({"kind":"ocr","hash":hash,"observation":"unavailable"})),fact("attachment","img",1,json!({"room":"friends","target":h,"slot":"a","role":"original","media_kind":"image","hash":hash}))])?;
    let c = Catalog::open(&a)?;
    let report = c.coverage(&a)?;
    assert_eq!(report.unavailable_objects, 1);
    assert_eq!(report.unresolved_selections, 1);
    assert_eq!(report.pending_by_kind["ocr"], 1);
    assert!(!c.media(&a.reader()?, &h)?[0].available);
    Ok(())
}
