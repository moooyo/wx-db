use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog, Fact,
};

fn row(stream: &str, id: usize, version: usize, payload: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"uid":format!("{stream}:{id}:{version}"),"account":"demo","producer":"source","generation":"one","stream":stream,"record":id.to_string(),"version":version,"observed":version,"payload":payload})).unwrap()
}
fn msg(id: usize, v: usize, server: usize) -> Vec<u8> {
    row(
        "message",
        id,
        v,
        json!({"room":"r","time":id,"order":id,"sender":"peer","text":format!("meeting {id} revision {v}"),"server_id":server}),
    )
}
fn anchor(id: usize) -> String {
    Fact::parse(&msg(id, 1, id)).unwrap().anchor()
}
fn f(text: &str) -> Filter {
    Filter {
        text: text.into(),
        ..Default::default()
    }
}
fn check(a: &Archive, c: &Catalog, s: &Search) -> Result<()> {
    for room in ["r", "other"] {
        c.audit_room(a, room)?;
    }
    let rebuilt = Catalog::rebuild(a)?;
    let fresh = Search::open(a, &rebuilt)?;
    assert_eq!(c.issues()?, rebuilt.issues()?);
    for text in ["meeting", "evidence"] {
        let p = s.run(c, &f(text))?;
        let q = fresh.run(&rebuilt, &f(text))?;
        assert_eq!(
            (p.total, p.facets, json!(p.hits)),
            (q.total, q.facets, json!(q.hits))
        );
    }
    Ok(())
}

#[test]
fn both_sides_of_detached_links_survive_retargeting_and_splits() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    let hash = a.put_object(&b"synthetic"[..])?.hash;
    let attachment = |v, id| {
        row(
            "attachment",
            1,
            v,
            json!({"room":"r","target":anchor(id),"hash":hash,"role":"original","slot":"one","media_kind":"image"}),
        )
    };
    let note = |v, id| {
        row(
            "decision",
            1,
            v,
            json!({"room":"r","op":"note","target":anchor(id),"value":"owner"}),
        )
    };
    let merge = |v, left, right| {
        row(
            "decision",
            2,
            v,
            json!({"room":"r","op":"merge","targets":[anchor(left),anchor(right)]}),
        )
    };
    let recall = |v, id: usize| {
        row(
            "message",
            4,
            v,
            json!({"room":"r","sender":"p","time":4,"order":4,"text":"meeting","recall":id}),
        )
    };
    a.append(&[
        msg(1, 1, 1),
        msg(2, 1, 2),
        msg(3, 1, 3),
        attachment(1, 1),
        note(1, 1),
        merge(1, 1, 2),
        recall(1, 1),
        row(
            "derivation",
            1,
            1,
            json!({"kind":"ocr","hash":hash,"model":"test","text":"evidence"}),
        ),
    ])?;
    let mut c = Catalog::open(&a)?;
    let mut s = Search::open(&a, &c)?;
    for batch in [
        vec![merge(2, 2, 3), recall(2, 3), attachment(2, 2), note(2, 3)],
        vec![merge(3, 2, 9), attachment(3, 9), note(3, 9), recall(3, 9)],
        vec![msg(9, 1, 9)],
        vec![
            msg(2, 2, 9),
            row(
                "decision",
                3,
                1,
                json!({"room":"r","op":"distinct","left":anchor(2),"right":anchor(9)}),
            ),
        ],
        vec![
            msg(2, 3, 2),
            merge(4, 1, 3),
            merge(5, 1, 9),
            note(4, 2),
            attachment(4, 3),
        ],
        vec![row(
            "message",
            9,
            2,
            json!({"room":"other","sender":"peer","order":0,"time":0,"text":"meeting"}),
        )],
    ] {
        a.append(&batch)?;
        c.advance(&a)?;
        s.sync(&c)?;
        check(&a, &c, &s)?;
    }
    Ok(())
}

#[test]
fn shuffled_revisions_agree_with_replay_at_every_cut() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    a.append(&[msg(101, 1, 101)])?;
    let mut c = Catalog::open(&a)?;
    let mut seed = 9987_u64;
    let mut random = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as usize % n
    };
    let mut input = vec![];
    for v in 1..=5 {
        for i in 1..=20 {
            let mut p = json!({"room":if random(8)==0 {"other"}else{"r"},"sender":"p","order":i,"time":v,"text":"meeting","server_id":random(23)});
            if random(3) == 0 {
                p["reply"] = json!(1 + random(22));
            }
            if random(4) == 0 {
                p["recall"] = json!(1 + random(22));
            }
            input.push(row("message", i, v, p));
        }
        for i in 1..=12 {
            let (left, right) = (anchor(1 + random(10)), anchor(11 + random(12)));
            let mut p = match random(3) {
                0 => json!({"op":"distinct","left":left,"right":right}),
                1 => json!({"op":"merge","targets":[left,right]}),
                _ => json!({"op":"note","target":right,"value":"new"}),
            };
            p["room"] = json!("r");
            input.push(row("decision", i, v, p));
            input.push(row("attachment",i,v,json!({"room":"r","target":anchor(1+random(22)),"hash":"a".repeat(64),"slot":i.to_string(),"role":"original"})));
        }
    }
    for i in (1..input.len()).rev() {
        input.swap(i, random(i + 1));
    }
    let mut step = 0;
    while !input.is_empty() {
        let n = (1 + random(6)).min(input.len());
        let batch = input.split_off(input.len() - n);
        a.append(&batch)?;
        if step % 9 == 0 {
            drop(c);
            c = Catalog::open(&a)?;
        } else {
            c.advance(&a)?;
        }
        for room in ["r", "other"] {
            c.audit_room(&a, room)
                .with_context(|| format!("step {step} room {room}"))?;
        }
        step += 1;
    }
    let s = Search::open(&a, &c)?;
    check(&a, &c, &s)
}

#[test]
fn failed_delta_rolls_back_cursor_and_audit_detects_drift() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    a.append(&[msg(1, 1, 1), msg(2, 1, 2)])?;
    let mut c = Catalog::open(&a)?;
    let path = tmp.path().join("catalog").join(&c.epoch).join("catalog.db");
    let probe = Connection::open(path)?;
    probe.execute_batch("CREATE TRIGGER interrupt BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    a.append(&[msg(1, 2, 2)])?;
    assert!(c.advance(&a).is_err());
    assert_eq!(c.health()?.consumed, 2);
    assert_eq!(c.health()?.messages, 2);
    probe.execute_batch("DROP TRIGGER interrupt;")?;
    drop(c);
    let c = Catalog::open(&a)?;
    assert_eq!(c.audit_room(&a, "r")?.messages, 1);
    probe.execute_batch("BEGIN;DELETE FROM server_refs;")?;
    assert!(c.audit_room(&a, "r").is_ok());
    probe.execute_batch("COMMIT;")?;
    assert!(c.audit_room(&a, "r").is_err());
    probe.execute("INSERT INTO server_refs VALUES(?, 'r', 2)", [anchor(1)])?;
    probe.execute("INSERT INTO server_refs VALUES(?, 'r', 2)", [anchor(2)])?;
    c.audit_room(&a, "r")?;
    probe.execute("DELETE FROM handles WHERE alias=?", [anchor(2)])?;
    assert!(c.audit_room(&a, "r").is_err());
    let rebuilt = Catalog::rebuild(&a)?;
    rebuilt.audit_room(&a, "r")?;
    assert_eq!(rebuilt.epoch, Catalog::open(&a)?.epoch);
    Ok(())
}

#[test]
fn shared_media_refresh_reindexes_every_binding_and_releases_quarantine() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    let hash = a.put_object(&b"shared image"[..])?.hash;
    let mut batch = vec![msg(0, 1, 0)];
    for i in 1..=520 {
        batch.push(msg(i, 1, i));
        batch.push(row("attachment",i,1,json!({"room":"r","hash":hash,"role":"original","media_kind":"image","slot":"one","target":anchor(i)})));
    }
    for part in batch.chunks(512) {
        a.append(part)?;
    }
    let mut c = Catalog::open(&a)?;
    let mut index = Search::open(&a, &c)?;
    let probe = Connection::open(tmp.path().join("catalog").join(&c.epoch).join("catalog.db"))?;
    probe.execute_batch("CREATE TRIGGER no_replay BEFORE DELETE ON messages BEGIN SELECT RAISE(ABORT,'unexpected rewrite'); END;")?;
    for (v, text) in [(1, "x".repeat(3000)), (2, "evidence".to_string())] {
        let before = index.seq();
        a.append(&[row(
            "derivation",
            1,
            v,
            json!({"model":"fixture","kind":"ocr","hash":hash,"text":text}),
        )])?;
        c.advance(&a)?;
        assert!(index.run(&c, &f("meeting")).is_err());
        index.sync(&c)?;
        assert_eq!(index.seq(), before + 520);
        assert_eq!(
            index.run(&c, &f("meeting"))?.total,
            if v == 1 { 1 } else { 521 }
        );
        assert_eq!(c.issues()?.len(), if v == 1 { 520 } else { 0 });
    }
    assert_eq!(index.run(&c, &f("evidence"))?.total, 520);
    check(&a, &c, &index)
}

#[test]
fn oversized_component_falls_back_without_truncating_the_tail() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    for start in (1..=2050).step_by(500) {
        let batch = (start..(start + 500).min(2051))
            .map(|i| msg(i, 1, i))
            .collect::<Vec<_>>();
        a.append(&batch)?;
    }
    let mut c = Catalog::open(&a)?;
    let search = Search::open(&a, &c)?;
    let probe = Connection::open(tmp.path().join("catalog").join(&c.epoch).join("catalog.db"))?;
    probe.execute_batch("CREATE TRIGGER interrupt BEFORE DELETE ON messages BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
    a.append(&[row(
        "decision",
        1,
        1,
        json!({"room":"r","op":"merge","targets":(1..=2050).map(anchor).collect::<Vec<_>>()}),
    )])?;
    assert!(c.advance(&a).is_err());
    assert_eq!(c.health()?.dirty_rooms, 1);
    assert_eq!(c.health()?.changes as u64, search.seq());
    assert!(search.run(&c, &f("meeting")).is_err());
    assert!(c.coverage(&a).is_err());
    assert!(c.timeline("r", 30).is_err());
    assert!(c.get(&anchor(1)).is_err());
    probe.execute_batch("DROP TRIGGER interrupt;")?;
    drop((search, c));
    let mut c = Catalog::open(&a)?;
    assert_eq!(c.get(&anchor(2050))?.anchors.len(), 2050);
    assert_eq!(c.audit_room(&a, "r")?.messages, 1);
    a.append(&[row(
        "decision",
        1,
        2,
        json!({"room":"r","op":"merge","targets":[anchor(1),anchor(2)]}),
    )])?;
    c.advance(&a)?;
    assert_eq!(c.audit_room(&a, "r")?.messages, 2049);
    Ok(())
}
