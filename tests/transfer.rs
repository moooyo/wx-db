use anyhow::Result;
use serde_json::json;
use std::io::Read;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use wx_db::{delivery, journal::Journal, transfer, Archive, Fact};

#[tokio::test]
async fn disconnect_after_commit_reoffers_only_unconfirmed_work() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
    let data = b"original";
    let hash = wx_db::journal::schema::sha256_hex(data);
    let uid = j
        .observe(
            "one",
            "attachment",
            "slot",
            &serde_json::to_vec(
                &json!({"room":"r","target":"h","slot":"s","role":"original","hash":hash}),
            )?,
        )?
        .unwrap();
    j.stage_object(&uid, "s", data)?;
    let target = a.identity().clone();
    // Discard the reply after a real commit, first for metadata, then for bytes.
    for stop in [1, 3, 0] {
        let (client, server) = tokio::io::duplex(256);
        let (cr, cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server);
        let mut count = 0;
        let receiver = transfer::receive(target.clone(), BufReader::new(sr), sw, |req| {
            count += 1;
            let r = transfer::apply(&mut a, req);
            std::future::ready(if count == stop {
                Err(anyhow::anyhow!("simulate disconnect"))
            } else {
                r
            })
        });
        let sender = transfer::send(&mut j, &target, BufReader::new(cr), cw);
        let (sent, received) = tokio::join!(sender, receiver);
        assert_eq!(a.head()?, 1);
        if stop != 0 {
            assert!(sent.is_err() && received.is_err());
            assert_eq!(j.pending(1)?.len(), usize::from(stop == 1));
            assert_eq!(j.pending_objects(1)?.len(), 1);
            assert_eq!(a.object(&hash).is_ok(), stop == 3);
        } else {
            received?;
            let report = sent?;
            assert_eq!(
                (report.facts, report.sent_bytes, report.verified),
                (0, 0, 1)
            );
            assert!(j.pending_objects(1)?.is_empty());
        }
    }
    let mut bytes = Vec::new();
    a.object(&hash)?.read_to_end(&mut bytes)?;
    assert_eq!(bytes, data);
    Ok(())
}

#[tokio::test]
async fn incorrect_identity_and_object_receipts_do_not_advance() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
    let uid = j.observe("one", "message", "first", b"{}")?.unwrap();
    let target = a.identity().clone();
    let mut other = target.clone();
    other.incarnation = "different".into();
    let greeting = serde_json::to_string(&json!(["wx-delivery-1", other]))? + "\n";
    let mut output = Vec::new();
    assert!(
        transfer::send(&mut j, &target, greeting.as_bytes(), &mut output)
            .await
            .is_err()
    );
    assert!(output.is_empty());
    let receipt = a.append(&delivery::batch(&j)?)?;
    delivery::confirm(&mut j, &target.uid, &target.incarnation, &receipt)?;
    j.stage_object(&uid, "s", b"a")?;
    let (client, server) = tokio::io::duplex(256);
    let (cr, cw) = tokio::io::split(client);
    let mut server = BufReader::new(server);
    let fake = async {
        let hello = serde_json::to_string(&json!(["wx-delivery-1", target]))? + "\n";
        server.write_all(hello.as_bytes()).await?;
        let mut line = String::new();
        server.read_line(&mut line).await?;
        let mut offer =
            serde_json::from_str::<serde_json::Value>(&line)?["operation"]["offer"].take();
        offer["slot"] = json!("wrong");
        let reply =
            serde_json::to_string(&json!([target,{"result":"verified","offer":offer}]))? + "\n";
        server.write_all(reply.as_bytes()).await?;
        Ok::<_, anyhow::Error>(())
    };
    let (result, peer) = tokio::join!(
        transfer::send(&mut j, &target, BufReader::new(cr), cw),
        fake
    );
    peer?;
    assert!(result.is_err());
    assert_eq!(j.pending_objects(1)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn truncated_frames_and_wrong_bindings_leave_archive_intact() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(tmp.path(), "demo")?;
    let target = a.identity().clone();
    let hash = wx_db::journal::schema::sha256_hex(b"abc");
    let f = Fact {
        uid: "a".into(),
        account: "demo".into(),
        producer: "mac".into(),
        generation: "one".into(),
        stream: "attachment".into(),
        record: "slot".into(),
        version: 1,
        observed: 1,
        payload: json!({"room":"r","target":"h","role":"original","slot":"s","hash":hash}),
    };
    a.append(&[serde_json::to_vec(&f)?])?;
    let offer = json!({"obligation":"test","observation":"a","slot":"s","bytes":3,"hash":hash});
    let mut wrong = offer.clone();
    wrong["slot"] = json!("other");
    let frame = |op: serde_json::Value, body: &str| {
        format!("{}\n{body}", json!({"target":target,"operation":op}))
    };
    for raw in [
        frame(json!({"op":"facts","length":8}), "{}\n"),
        frame(json!({"op":"probe","offer":wrong}), ""),
        frame(
            json!({"op":"chunk","offer":offer,"offset":1,"length":2}),
            "bc",
        ),
        frame(
            json!({"op":"chunk","offer":offer,"offset":0,"length":3}),
            "ab",
        ),
        frame(
            json!({"op":"chunk","offer":offer,"offset":0,"length":3}),
            "bad",
        ),
    ] {
        let r = transfer::receive(target.clone(), raw.as_bytes(), tokio::io::sink(), |req| {
            std::future::ready(transfer::apply(&mut a, req))
        })
        .await;
        assert!(r.is_err());
        assert_eq!(a.head()?, 1);
        assert!(a.audit()?.objects.is_empty());
    }
    let raw = frame(
        json!({"op":"chunk","offer":offer,"offset":0,"length":3}),
        "abc",
    );
    transfer::receive(target, raw.as_bytes(), tokio::io::sink(), |req| {
        std::future::ready(transfer::apply(&mut a, req))
    })
    .await?;
    assert!(a.audit()?.missing.is_empty());
    Ok(())
}
