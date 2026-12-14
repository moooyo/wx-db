use anyhow::Result;
use serde_json::json;
use std::collections::BTreeSet;
use wx_db::{
    search::{Filter, Search},
    suggestions::alternatives,
    Archive, Catalog,
};

#[test]
fn cursor_preserves_totals_on_ties_and_expires_on_publication() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "owner")?;
    let make = |i: usize| {
        serde_json::to_vec(&json!({"uid":format!("id{i}"),"account":"owner","producer":"demo","stream":"message","generation":"g","record":format!("m{i}"),"version":1,"observed":1,"payload":{"room":format!("r{}",i%2),"sender":"p","time":1,"order":1,"text":if i==100{"星巴客"}else{"星巴克"}}})).unwrap()
    };
    a.append(&(0..=100).map(make).collect::<Vec<_>>())?;
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    let mut f = Filter {
        text: "星巴克".into(),
        limit: 7,
        ..Default::default()
    };
    let alt = alternatives(&s, &c, &f, &[("星巴克".into(), "星巴客".into())])?;
    assert_eq!(alt[0].examples.len(), 1);
    let mut seen = BTreeSet::new();
    let first = s.run(&c, &f)?.next_cursor;
    loop {
        let p = s.run(&c, &f)?;
        assert_eq!(p.total, 100);
        assert_eq!(p.facets["r0"], 50);
        for hit in p.hits {
            assert!(seen.insert(hit.root.handle));
        }
        f.cursor = p.next_cursor;
        if f.cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 100);
    f.cursor = first;
    f.room = Some("r1".into());
    assert!(s.run(&c, &f).is_err());
    f.room = None;
    a.append(&[make(101)])?;
    c.advance(&a)?;
    s.sync(&c)?;
    assert!(s.run(&c, &f).is_err());
    Ok(())
}
