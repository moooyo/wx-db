use anyhow::Result;
use serde_json::json;
use std::fs;
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog,
};

fn message(i: usize, v: i64, text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({"uid":format!("m{i}:{v}"),"account":"sample","producer":"test","generation":"a","stream":"message","record":i.to_string(),"observed":0,"version":v,"payload":{"room":"demo","sender":"peer","time":i,"order":i,"text":text}})).unwrap()
}
#[test]
fn oversized_term_removes_obsolete_hit_without_blocking_search() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "sample")?;
    a.append(&[message(1, 1, "旧记录")])?;
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    a.append(&[message(1, 2, &"A".repeat(3000)), message(2, 1, "其他记录")])?;
    c.advance(&a)?;
    s.sync(&c)?;
    let f = Filter {
        text: "记录".into(),
        ..Default::default()
    };
    let r = s.run(&c, &f)?;
    assert_eq!(r.total, 1);
    assert_eq!(r.coverage, "partial");
    assert_eq!(c.issues()?[0].1, "unsupported_search_document");
    assert_eq!(c.health()?.messages, 2);
    a.append(&[message(1, 3, "新记录")])?;
    c.advance(&a)?;
    s.sync(&c)?;
    assert_eq!(s.run(&c, &f)?.total, 2);
    assert!(c.issues()?.is_empty());
    Ok(())
}
#[test]
fn bad_batch_rolls_back_and_missing_objects_are_visible() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("owner");
    let mut a = Archive::init(&root, "sample")?;
    assert!(a
        .append(&[message(1, 1, "note"), b"not json".to_vec()])
        .is_err());
    assert_eq!(a.head()?, 0);
    let f = message(1, 1, "note");
    let target = wx_db::Fact::parse(&f)?.anchor();
    let digest = "a".repeat(64);
    a.append(&[f,serde_json::to_vec(&json!({"uid":"a","account":"sample","producer":"test","generation":"a","stream":"attachment","record":"a","observed":0,"version":1,"payload":{"room":"demo","target":target,"slot":"one","role":"original","hash":digest}}))?])?;
    let inv = a.audit()?;
    assert_eq!(inv.missing, vec![digest]);
    let copy = tmp.path().join("backup");
    assert_eq!(a.backup(&copy)?, inv);
    let old = fs::read(copy.join("manifest.json"))?;
    assert!(a.backup(&copy).is_err());
    assert_eq!(fs::read(copy.join("manifest.json"))?, old);
    Ok(())
}
