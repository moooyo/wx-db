use anyhow::Result;
use serde_json::json;
use std::fs;
use std::io::Read;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use wx_db::{
    delivery,
    journal::{
        schema::{now_unix_ms, sha256_hex},
        Journal,
    },
    transfer, Archive, Fact,
};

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
    // Old protocol versions are rejected immediately before sending any content.
    let old_greeting = serde_json::to_string(&json!(["wx-delivery-3", target]))? + "\n";
    let mut old_output = Vec::new();
    assert!(
        transfer::send(&mut j, &target, old_greeting.as_bytes(), &mut old_output)
            .await
            .is_err()
    );
    assert!(old_output.is_empty());

    let mut other = target.clone();
    other.incarnation = "different".into();
    let greeting = serde_json::to_string(&json!([transfer::PROTOCOL, other]))? + "\n";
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
        let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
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
    ] {
        let r = transfer::receive(target.clone(), raw.as_bytes(), tokio::io::sink(), |req| {
            std::future::ready(transfer::apply(&mut a, req))
        })
        .await;
        assert!(r.is_err());
        assert_eq!(a.head()?, 1);
        assert!(a.audit()?.objects.is_empty());
    }
    // A valid frame with bad content gets an exact negative reply, not a transport error.
    let bad = frame(
        json!({"op":"chunk","offer":offer,"offset":0,"length":3}),
        "bad",
    );
    let mut replies = Vec::new();
    transfer::receive(target.clone(), bad.as_bytes(), &mut replies, |req| {
        std::future::ready(transfer::apply(&mut a, req))
    })
    .await?;
    let result: serde_json::Value =
        serde_json::from_slice(replies.split(|b| *b == b'\n').nth(1).unwrap())?;
    assert_eq!(result[1], json!({"result":"partial_reset", "offer":offer}));
    assert_eq!(a.head()?, 1);
    assert!(a.audit()?.objects.is_empty());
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

async fn run_round_at(
    j: &mut Journal,
    a: &mut Archive,
    now_ms: i64,
) -> (Result<transfer::Progress>, Result<()>) {
    let target = a.identity().clone();
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let receiver = transfer::receive(target.clone(), BufReader::new(sr), sw, |req| {
        std::future::ready(transfer::apply(a, req))
    });
    let sender = transfer::send_at(j, &target, BufReader::new(cr), cw, now_ms);
    tokio::join!(sender, receiver)
}

fn observe_attachment(
    j: &mut Journal,
    record: &str,
    slot: &str,
    data: &[u8],
) -> Result<(String, String, String)> {
    let hash = sha256_hex(data);
    let uid = j
        .observe(
            "one",
            "attachment",
            record,
            &serde_json::to_vec(&json!({
                "room": "r",
                "target": "h",
                "slot": slot,
                "role": "original",
                "hash": hash
            }))?,
        )?
        .unwrap();
    let staged = j.stage_object(&uid, slot, data)?;
    Ok((uid, staged.obligation_id, hash))
}

#[tokio::test]
async fn missing_registered_copy_needs_full_verification_before_reuse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("vault");
    let mut a = Archive::init(&root, "demo")?;
    let mut j = Journal::open(&tmp.path().join("queue"), "demo", "mac")?;
    let bytes = b"lost after publication";
    let (_, _, h) = observe_attachment(&mut j, "a", "s", bytes)?;
    a.put_object(&bytes[..])?;
    let path = root.join("objects").join(&h[..2]).join(&h);
    let saved = tmp.path().join("saved");
    fs::rename(&path, &saved)?;
    let t = now_unix_ms() + 10_000;
    let (sent, recv) = run_round_at(&mut j, &mut a, t).await;
    recv?;
    assert_eq!(sent?.failed_objects, 1);
    assert_eq!(a.quarantined_count()?, 1);
    fs::rename(saved, path)?;
    assert!(a.object(&h).is_err());
    let (sent, recv) = run_round_at(&mut j, &mut a, t + 2_000).await;
    recv?;
    let result = sent?;
    assert_eq!((result.verified, result.sent_bytes), (1, 0));
    assert_eq!(a.quarantined_count()?, 0);
    assert_eq!(a.object_revision()?, 1);
    Ok(())
}

#[tokio::test]
async fn an_unowned_partial_is_not_adopted_truncated_or_included_in_backup() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path().join("a");
    let mut a = Archive::init(&root, "demo")?;
    let mut j = Journal::open(&t.path().join("q"), "demo", "mac")?;
    let (_, _, h) = observe_attachment(&mut j, "a", "x", b"full")?;
    let (_, _, good) = observe_attachment(&mut j, "b", "x", b"healthy")?;
    fs::create_dir(root.join("incoming"))?;
    let path = root.join("incoming").join(format!("{h}.part"));
    fs::write(&path, b"full")?;
    let time = now_unix_ms() + 100;
    let (sent, recv) = run_round_at(&mut j, &mut a, time).await;
    recv?;
    assert_eq!(sent?.failed_objects, 1);
    let (sent, recv) = run_round_at(&mut j, &mut a, time + 1).await;
    recv?;
    assert_eq!(sent?.verified, 1);
    assert!(a.object(&good).is_ok());
    assert!(a.object(&h).is_err());
    assert_eq!(a.custody()?.unregistered, 1);
    assert!(a.backup(&t.path().join("bundle")).is_err());
    assert_eq!(fs::read(&path)?, b"full");
    Ok(())
}

#[tokio::test]
async fn damaged_remote_partials_do_not_block_other_media() -> Result<()> {
    for prefix in [b"oversized".as_slice(), b"x", b"bad"] {
        check_bad_partial(prefix).await?;
    }
    Ok(())
}

async fn check_bad_partial(prefix: &[u8]) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("vault");
    let mut a = Archive::init(&root, "demo")?;
    let mut j = Journal::open(&tmp.path().join("queue"), "demo", "mac")?;
    let (uid, bad, h) = observe_attachment(&mut j, "a", "s", b"abc")?;
    let (_, _, ok) = observe_attachment(&mut j, "b", "s", b"good")?;
    // Establish legitimate resumable work before corrupting its saved prefix.
    let batch = delivery::batch(&j)?;
    a.append(&batch)?;
    let db = rusqlite::Connection::open(root.join("archive.db"))?;
    db.execute(
        "INSERT INTO incoming_claims VALUES(?,3,?,'s')",
        rusqlite::params![hex::decode(&h)?, uid],
    )?;
    fs::create_dir(root.join("incoming"))?;
    let partial = root.join("incoming").join(format!("{h}.part"));
    fs::write(&partial, prefix)?;
    let t = now_unix_ms() + 10_000;
    let (sent, recv) = run_round_at(&mut j, &mut a, t).await;
    recv?;
    let r = sent?;
    assert_eq!((r.facts, r.failed_objects, r.verified), (2, 1, 0));
    let id = a.identity();
    let state = j
        .object_retry_state(&id.uid, &id.incarnation, &bad)?
        .unwrap();
    assert!(state.last_error.contains("remote partial"));
    let (sent, recv) = run_round_at(&mut j, &mut a, t + 1).await;
    recv?;
    assert_eq!(sent?.verified, 1);
    assert!(a.object(&ok).is_ok());
    assert!(a.object(&h).is_err());
    assert_eq!(
        fs::read(&partial)?,
        if prefix.len() > 3 { prefix } else { b"" }
    );
    fs::rename(partial, tmp.path().join("isolated"))?;
    let (sent, recv) = run_round_at(&mut j, &mut a, t + 2_000).await;
    recv?;
    assert_eq!(sent?.verified, 1);
    assert!(a.audit()?.is_complete());
    Ok(())
}

#[tokio::test]
async fn missing_and_corrupt_staged_media_are_isolated_while_facts_and_good_media_deliver(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let jdir = tmp.path().join("j");
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j = Journal::open(&jdir, "demo", "mac")?;
    let target = a.identity().clone();

    let msg_uid = j
        .observe("one", "message", "m1", br#"{"text":"first"}"#)?
        .unwrap();
    let missing_data = b"missing-staged-bytes";
    let corrupt_data = b"corrupt-staged-bytes";
    let good_data = b"healthy-staged-bytes";

    let (_, missing_ob, missing_hash) = observe_attachment(&mut j, "a1", "s1", missing_data)?;
    let (_, corrupt_ob, corrupt_hash) = observe_attachment(&mut j, "a2", "s2", corrupt_data)?;
    let (_, good_ob, good_hash) = observe_attachment(&mut j, "a3", "s3", good_data)?;

    // Break two staged files: one deleted, one bit-flipped with identical length.
    fs::remove_file(jdir.join("staged").join(&missing_hash))?;
    let mut flipped = corrupt_data.to_vec();
    flipped[0] ^= 0xff;
    fs::write(jdir.join("staged").join(&corrupt_hash), &flipped)?;

    let t0 = now_unix_ms() + 10_000;

    // Round 1: all 4 facts deliver; oldest bad media fails without false ack.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0).await;
    recv?;
    let r1 = sent?;
    assert_eq!(
        (r1.facts, r1.verified, r1.sent_bytes, r1.failed_objects),
        (4, 0, 0, 1)
    );
    assert!(a.raw(&msg_uid)?.is_some());
    assert!(a.object(&missing_hash).is_err());
    assert_eq!(j.pending_objects(10)?.len(), 3);
    let state_missing = j
        .object_retry_state(&target.uid, &target.incarnation, &missing_ob)?
        .expect("missing obligation retry state persisted");
    assert_eq!(state_missing.consecutive_failures, 1);
    assert_eq!(state_missing.next_attempt_at_ms, t0 + 2_000);

    // Round 2: missing item is in backoff; same-length corrupt item fails locally.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 100).await;
    recv?;
    let r2 = sent?;
    assert_eq!(
        (r2.facts, r2.verified, r2.sent_bytes, r2.failed_objects),
        (0, 0, 0, 1)
    );
    assert!(a.object(&corrupt_hash).is_err());
    let state_corrupt = j
        .object_retry_state(&target.uid, &target.incarnation, &corrupt_ob)?
        .expect("corrupt obligation retry state persisted");
    assert_eq!(state_corrupt.consecutive_failures, 1);
    assert_eq!(state_corrupt.next_attempt_at_ms, t0 + 2_100);

    // Round 3: healthy media is not blocked by older broken obligations.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 200).await;
    recv?;
    let r3 = sent?;
    assert_eq!(
        (r3.facts, r3.verified, r3.sent_bytes, r3.failed_objects),
        (0, 1, good_data.len() as u64, 0)
    );
    let mut delivered = Vec::new();
    a.object(&good_hash)?.read_to_end(&mut delivered)?;
    assert_eq!(delivered, good_data);
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &good_ob)?
        .is_none());

    // New message fact still delivers immediately while broken media wait in backoff.
    let msg2_uid = j
        .observe("one", "message", "m2", br#"{"text":"second"}"#)?
        .unwrap();
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 300).await;
    recv?;
    let r4 = sent?;
    assert_eq!(
        (r4.facts, r4.verified, r4.sent_bytes, r4.failed_objects),
        (1, 0, 0, 0)
    );
    assert!(a.raw(&msg2_uid)?.is_some());

    let plan = j.outbound_plan_at(&target.uid, &target.incarnation, t0 + 300)?;
    assert!(!plan.has_ready_work());
    assert_eq!((plan.failed_objects, plan.waiting_objects), (2, 2));
    assert_eq!(plan.next_retry_at_ms, Some(t0 + 2_000));

    // Reopen journal to confirm retry state persists across restarts.
    drop(j);
    let mut j = Journal::open(&jdir, "demo", "mac")?;
    assert!(j
        .next_upload_at(&target.uid, &target.incarnation, t0 + 1_999)?
        .is_none());
    let reopened_plan = j.outbound_plan_at(&target.uid, &target.incarnation, t0 + 1_999)?;
    assert_eq!(
        (reopened_plan.failed_objects, reopened_plan.waiting_objects),
        (2, 2)
    );

    // Repair both staged files; they recover once due and clear retry state.
    fs::write(jdir.join("staged").join(&missing_hash), missing_data)?;
    fs::write(jdir.join("staged").join(&corrupt_hash), corrupt_data)?;

    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 2_000).await;
    recv?;
    let r5 = sent?;
    assert_eq!(
        (r5.verified, r5.sent_bytes, r5.failed_objects),
        (1, missing_data.len() as u64, 0)
    );
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &missing_ob)?
        .is_none());

    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 2_100).await;
    recv?;
    let r6 = sent?;
    assert_eq!(
        (r6.verified, r6.sent_bytes, r6.failed_objects),
        (1, corrupt_data.len() as u64, 0)
    );
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &corrupt_ob)?
        .is_none());

    let diag = j.diagnostics()?;
    assert_eq!(
        (
            diag.pending_objects,
            diag.failed_objects,
            diag.waiting_objects,
            diag.next_object_retry_at_ms
        ),
        (0, 0, 0, None)
    );
    assert!(j.audit()?.issues.is_empty());
    assert!(a.audit()?.missing.is_empty());
    Ok(())
}

#[tokio::test]
async fn short_upload_finishes_on_second_round_even_across_restart() -> Result<()> {
    let t = tempfile::tempdir()?;
    let dir = t.path().join("producer");
    let mut a = Archive::init(&t.path().join("archive"), "lab")?;
    let mut j = Journal::open(&dir, "lab", "mac")?;
    let chunk = 4 * 1024 * 1024;
    let (_, _, large) = observe_attachment(&mut j, "large", "slot", &vec![11u8; 4 * chunk + 1])?;
    let (_, _, small) = observe_attachment(&mut j, "small", "slot", &[42u8; 20])?;
    let now = now_unix_ms() + 500;
    let (s, r) = run_round_at(&mut j, &mut a, now).await;
    r?;
    assert_eq!(s?.sent_bytes, chunk as u64);
    drop(j);
    let mut j = Journal::open(&dir, "lab", "mac")?;
    let (s, r) = run_round_at(&mut j, &mut a, now + 1).await;
    r?;
    let result = s?;
    assert_eq!((result.sent_bytes, result.verified), (20, 1));
    assert!(a.object(&small).is_ok());
    assert!(a.object(&large).is_err());
    for i in 2..=5 {
        let (s, r) = run_round_at(&mut j, &mut a, now + i).await;
        r?;
        s?;
    }
    assert!(a.audit()?.is_complete());
    assert_eq!(j.diagnostics()?.pending_objects, 0);
    Ok(())
}

#[tokio::test]
async fn multichunk_corruption_isolation_and_checkpoint_preservation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let jdir = tmp.path().join("j");
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j = Journal::open(&jdir, "demo", "mac")?;
    let target = a.identity().clone();

    let chunk = 4 * 1024 * 1024usize;
    let mut bad_big = vec![0x3au8; chunk + 17];
    bad_big[0] = 0x11;
    let mut good_big = vec![0x7bu8; chunk + 23];
    good_big[0] = 0x22;

    let (_, bad_ob, bad_hash) = observe_attachment(&mut j, "big-bad", "sb", &bad_big)?;
    let (_, _, good_hash) = observe_attachment(&mut j, "big-good", "sg", &good_big)?;

    // Corrupt byte 0 of bad_big on disk while keeping length identical.
    let mut bad_corrupt = bad_big.clone();
    bad_corrupt[0] ^= 0xff;
    fs::write(jdir.join("staged").join(&bad_hash), &bad_corrupt)?;

    let t0 = now_unix_ms() + 10_000;

    // Round 1: facts + first 4 MiB chunk of bad_big.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0).await;
    recv?;
    let r1 = sent?;
    assert_eq!(
        (r1.facts, r1.sent_bytes, r1.verified, r1.failed_objects),
        (2, chunk as u64, 0, 0)
    );

    // Round 2: rotation lets good_big upload its first chunk before bad_big finishes.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 100).await;
    recv?;
    let r2 = sent?;
    assert_eq!(
        (r2.resumed_at, r2.sent_bytes, r2.verified, r2.failed_objects),
        (0, chunk as u64, 0, 0)
    );

    // Round 3: final chunk of bad_big fails receiver digest verification; receiver resets
    // partial and sender classifies the local corruption and backs off bad_big.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 200).await;
    recv?;
    let r3 = sent?;
    assert_eq!((r3.verified, r3.sent_bytes, r3.failed_objects), (0, 0, 1));
    assert!(a.object(&bad_hash).is_err());
    let bad_state = j
        .object_retry_state(&target.uid, &target.incarnation, &bad_ob)?
        .expect("multichunk failure recorded");
    assert_eq!(bad_state.consecutive_failures, 1);

    // Temporarily hide good_big's staged file before chunk 2 to confirm checkpoint survives failure.
    let good_staged = jdir.join("staged").join(&good_hash);
    fs::remove_file(&good_staged)?;
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 300).await;
    recv?;
    let r4 = sent?;
    assert_eq!((r4.verified, r4.sent_bytes, r4.failed_objects), (0, 0, 1));

    // Restore both staged files. bad_big becomes due at t0+2200 and uploads from offset 0;
    // good_big becomes due at t0+2300 and resumes at its preserved 4 MiB checkpoint.
    fs::write(&good_staged, &good_big)?;
    fs::write(jdir.join("staged").join(&bad_hash), &bad_big)?;

    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 3_000).await;
    recv?;
    let r5 = sent?;
    assert_eq!(
        (r5.resumed_at, r5.sent_bytes, r5.verified),
        (0, chunk as u64, 0)
    );
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 3_001).await;
    recv?;
    let r6 = sent?;
    // good_big resumes first from its preserved checkpoint after the rotation.
    assert_eq!(
        (r6.resumed_at, r6.sent_bytes, r6.verified),
        (chunk as u64, 23, 1)
    );
    assert!(a.object(&good_hash).is_ok());
    assert!(a.object(&bad_hash).is_err());
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 3_002).await;
    recv?;
    let r7 = sent?;
    assert_eq!(
        (r7.resumed_at, r7.sent_bytes, r7.verified, r7.failed_objects),
        (chunk as u64, 17, 1, 0)
    );
    assert!(a.audit()?.missing.is_empty());
    assert_eq!(j.diagnostics()?.pending_objects, 0);
    assert_eq!(j.diagnostics()?.failed_objects, 0);
    Ok(())
}

#[tokio::test]
async fn bounded_backoff_fair_rotation_and_target_switch_isolation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let jdir = tmp.path().join("j");
    let mut a1 = Archive::init(&tmp.path().join("a1"), "demo")?;
    let mut j = Journal::open(&jdir, "demo", "mac")?;
    let id1 = a1.identity().clone();

    let d1 = b"broken-one";
    let d2 = b"broken-two";
    let (_, ob1, h1) = observe_attachment(&mut j, "b1", "s1", d1)?;
    let (_, ob2, h2) = observe_attachment(&mut j, "b2", "s2", d2)?;

    fs::remove_file(jdir.join("staged").join(&h1))?;
    fs::remove_file(jdir.join("staged").join(&h2))?;

    let t0 = now_unix_ms() - 5_000;

    // Deliver facts and fail ob1 once, then fail ob2 once.
    let (sent, recv) = run_round_at(&mut j, &mut a1, t0).await;
    recv?;
    assert_eq!(sent?.failed_objects, 1);

    let (sent, recv) = run_round_at(&mut j, &mut a1, t0 + 100).await;
    recv?;
    assert_eq!(sent?.failed_objects, 1);

    // Stage a brand-new healthy obligation created AFTER ob2's retry due time (t0 + 2100).
    // Fair ordering by COALESCE(next_attempt_at_ms, created_at_ms) ensures due retries
    // are not starved by a continuous stream of newer obligations.
    let d_new = b"newer-arrival";
    let (_, _, h_new) = observe_attachment(&mut j, "b3", "s3", d_new)?;

    // Repair ob2 while ob1 remains missing. When both are due:
    // ob1 (due t0+2000) fails and backs off to t0+6200, then ob2 (due t0+2100) runs BEFORE b3!
    fs::write(jdir.join("staged").join(&h2), d2)?;
    let due_now = now_unix_ms() + 1_000;
    let (sent, recv) = run_round_at(&mut j, &mut a1, due_now).await;
    recv?;
    let r_ob1 = sent?;
    assert_eq!((r_ob1.facts, r_ob1.failed_objects), (1, 1)); // b3 fact delivered; ob1 fails (attempt 2)

    let (sent, recv) = run_round_at(&mut j, &mut a1, due_now + 1).await;
    recv?;
    let r_ob2 = sent?;
    assert_eq!((r_ob2.verified, r_ob2.failed_objects), (1, 0));
    assert!(a1.object(&h2).is_ok()); // ob2 recovered ahead of newer b3!
    assert!(a1.object(&h_new).is_err());

    let (sent, recv) = run_round_at(&mut j, &mut a1, due_now + 2).await;
    recv?;
    assert_eq!(sent?.verified, 1); // b3 delivers next
    assert!(a1.object(&h_new).is_ok());

    // Verify bounded exponential backoff progression up to the 300s cap.
    let expected_backoffs = [
        8_000_i64, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000, 300_000,
    ];
    let mut now = j
        .object_retry_state(&id1.uid, &id1.incarnation, &ob1)?
        .expect("ob1 retry state")
        .next_attempt_at_ms;
    for expected_delay in expected_backoffs {
        let (sent, recv) = run_round_at(&mut j, &mut a1, now).await;
        recv?;
        assert_eq!(sent?.failed_objects, 1);
        let state = j
            .object_retry_state(&id1.uid, &id1.incarnation, &ob1)?
            .expect("retry state exists");
        assert_eq!(state.next_attempt_at_ms - now, expected_delay);
        now = state.next_attempt_at_ms;
    }

    // Switch to a brand-new archive instance via explicit reoffer.
    // Old retry backoff for id1 must NOT be misused on id2.
    let mut a2 = Archive::init(&tmp.path().join("a2"), "demo")?;
    let id2 = a2.identity().clone();
    j.reconcile_destination(&id2.uid, &id2.incarnation, &[])?;

    let diag_after_switch = j.diagnostics()?;
    assert_eq!(diag_after_switch.pending_objects, 3);
    assert_eq!(diag_after_switch.failed_objects, 0);
    assert_eq!(diag_after_switch.waiting_objects, 0);
    assert_eq!(diag_after_switch.next_object_retry_at_ms, None);

    // Repair ob1 and deliver all 3 objects to id2 at an earlier timestamp than id1's 300s backoff.
    let before_id1_due = now - 250_000;
    fs::write(jdir.join("staged").join(&h1), d1)?;

    let (sent, recv) = run_round_at(&mut j, &mut a2, before_id1_due).await;
    recv?;
    let first_on_new = sent?;
    assert_eq!((first_on_new.facts, first_on_new.verified), (3, 1));

    for step in 1..=2 {
        let (sent, recv) = run_round_at(&mut j, &mut a2, before_id1_due + step).await;
        recv?;
        assert_eq!(sent?.verified, 1);
    }

    assert!(a2.audit()?.missing.is_empty());
    assert_eq!(j.diagnostics()?.pending_objects, 0);
    // Original destination's retry record remains isolated under id1.
    assert!(j
        .object_retry_state(&id1.uid, &id1.incarnation, &ob1)?
        .is_some());
    assert!(j
        .object_retry_state(&id2.uid, &id2.incarnation, &ob1)?
        .is_none());
    assert!(j
        .object_retry_state(&id2.uid, &id2.incarnation, &ob2)?
        .is_none());
    Ok(())
}

#[tokio::test]
async fn permanent_fact_conflict_isolates_record_blocks_same_key_successors_and_allows_unrelated_facts(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
    let target = a.identity().clone();

    // Pre-populate archive with a conflicting coordinate at (mac, one, message, k_ver, v1).
    let pre = Fact {
        uid: "obs_preexisting_coord".into(),
        account: "demo".into(),
        producer: "mac".into(),
        generation: "one".into(),
        stream: "message".into(),
        record: "k_ver".into(),
        version: 1,
        observed: 1,
        payload: json!({"text": "preexisting"}),
    };
    a.append(&[serde_json::to_vec(&pre)?])?;
    assert_eq!(a.head()?, 1);

    // One batch containing: unrelated before, conflicting v1, same-key successor v2, unrelated after.
    let good_before = j
        .observe("one", "message", "good_before", br#"{"text":"before"}"#)?
        .unwrap();
    let conflict_v1 = j
        .observe("one", "message", "k_ver", br#"{"text":"v1"}"#)?
        .unwrap();
    let successor_v2 = j
        .observe("one", "message", "k_ver", br#"{"text":"v2"}"#)?
        .unwrap();
    let good_after = j
        .observe("one", "message", "good_after", br#"{"text":"after"}"#)?
        .unwrap();

    let t0 = now_unix_ms();

    // Round 1: atomic batch rolls back; receiver reports FactConflict for conflict_v1.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0).await;
    recv?;
    let r1 = sent?;
    assert_eq!((r1.facts, r1.rejected_facts), (0, 1));
    assert!(j.outbound_plan(&target.uid, "other").is_err());
    assert_eq!(a.head()?, 1, "conflicting batch must roll back atomically");
    assert!(a.raw(&good_before)?.is_none());
    assert!(a.raw(&good_after)?.is_none());
    assert!(a.raw(&conflict_v1)?.is_none());
    assert!(a.raw(&successor_v2)?.is_none());

    let rejected = j.rejected_items()?;
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].uid, conflict_v1);
    assert_eq!(rejected[0].code, "version_conflict");
    assert_eq!(rejected[0].destination, target.uid);
    assert_eq!(rejected[0].incarnation, target.incarnation);
    assert!(rejected[0].permanent);
    assert!(j.observation(&conflict_v1)?.unwrap().retained);
    assert_eq!(j.unresolved_rejection_count()?, 1);

    // Round 2: unrelated keys deliver atomically; same-key successor_v2 MUST NOT overtake conflict_v1.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 10).await;
    recv?;
    let r2 = sent?;
    assert_eq!((r2.facts, r2.rejected_facts), (2, 0));
    assert_eq!(a.head()?, 3);
    assert!(a.raw(&good_before)?.is_some());
    assert!(a.raw(&good_after)?.is_some());
    assert!(a.raw(&conflict_v1)?.is_none());
    assert!(a.raw(&successor_v2)?.is_none());

    // Further same-key successor v3 stays blocked and leaves outbound plan idle (no busy-poll).
    let successor_v3 = j
        .observe("one", "message", "k_ver", br#"{"text":"v3"}"#)?
        .unwrap();
    let plan = j.outbound_plan_at(&target.uid, &target.incarnation, t0 + 20)?;
    assert!(!plan.pending_facts);
    assert!(!plan.has_ready_work());
    assert!(delivery::batch(&j)?.is_empty());

    // New unrelated record still delivers immediately.
    let good_later = j
        .observe("one", "message", "good_later", br#"{"text":"later"}"#)?
        .unwrap();
    assert!(
        j.outbound_plan_at(&target.uid, &target.incarnation, t0 + 30)?
            .pending_facts
    );
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 30).await;
    recv?;
    let r3 = sent?;
    assert_eq!((r3.facts, r3.rejected_facts), (1, 0));
    assert!(a.raw(&good_later)?.is_some());

    // Disconnect right after receiver commits a new batch must NOT classify as permanent rejection.
    let disc_uid = j
        .observe("one", "message", "disc_key", br#"{"text":"disconnect"}"#)?
        .unwrap();
    {
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server);
        let receiver = transfer::receive(target.clone(), BufReader::new(sr), sw, |req| {
            let _ = transfer::apply(&mut a, req);
            std::future::ready(Err(anyhow::anyhow!("drop reply after commit")))
        });
        let sender = transfer::send_at(&mut j, &target, BufReader::new(cr), cw, t0 + 40);
        let (sent, recv) = tokio::join!(sender, receiver);
        assert!(sent.is_err() && recv.is_err());
    }
    assert_eq!(j.unresolved_rejection_count()?, 1);
    assert!(a.raw(&disc_uid)?.is_some());
    // Retry deduplicates and confirms cleanly without inserting a duplicate.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 50).await;
    recv?;
    assert_eq!(sent?.facts, 1);

    // UID conflict: archive already has the exact UID with different bytes.
    let uid_conflict = j
        .observe("one", "message", "k_uid", br#"{"text":"journal-bytes"}"#)?
        .unwrap();
    let conflicting_same_uid = Fact {
        uid: uid_conflict.clone(),
        account: "demo".into(),
        producer: "mac".into(),
        generation: "one".into(),
        stream: "message".into(),
        record: "other_record".into(),
        version: 1,
        observed: 2,
        payload: json!({"text": "archive-bytes"}),
    };
    a.append(&[serde_json::to_vec(&conflicting_same_uid)?])?;
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 60).await;
    recv?;
    let r_uid = sent?;
    assert_eq!((r_uid.facts, r_uid.rejected_facts), (0, 1));
    let rejected = j.rejected_items()?;
    assert_eq!(rejected.len(), 2);
    assert_eq!(rejected[1].uid, uid_conflict);
    assert_eq!(rejected[1].code, "uid_conflict");
    assert!(rejected[1].permanent);

    // Explicit requeue on a fresh archive delivers conflict_v1, successor_v2, successor_v3,
    // and uid_conflict in order without data loss.
    let mut a2 = Archive::init(&tmp.path().join("a2"), "demo")?;
    let id2 = a2.identity().clone();
    j.reconcile_destination(&id2.uid, &id2.incarnation, &[])?;
    assert_eq!(
        j.requeue_rejected(&[conflict_v1.clone(), uid_conflict.clone()])?,
        2
    );
    assert_eq!(j.unresolved_rejection_count()?, 0);
    let (sent, recv) = run_round_at(&mut j, &mut a2, t0 + 70).await;
    recv?;
    assert_eq!(sent?.facts, 8);
    for uid in [
        &good_before,
        &conflict_v1,
        &successor_v2,
        &successor_v3,
        &good_after,
        &good_later,
        &disc_uid,
        &uid_conflict,
    ] {
        assert!(a2.raw(uid)?.is_some());
    }
    Ok(())
}

#[tokio::test]
async fn source_binding_conflict_closes_channel_without_isolating_or_confirming() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let mut j_bind = Journal::open(&tmp.path().join("j_bind"), "demo", "mac")?;
    let mut j_wrong = Journal::open(&tmp.path().join("j_wrong"), "demo", "mac")?;

    // Bind (producer="mac", generation="shared") to ("ns_a", "v1") in archive.
    j_bind.observe_source("ns_a", "v1", "shared", "message", "m0", br#"{"text":"a"}"#)?;
    let (sent, recv) = run_round_at(&mut j_bind, &mut a, now_unix_ms()).await;
    recv?;
    assert_eq!(sent?.facts, 1);
    assert_eq!(a.head()?, 1);

    // Another journal attempts to reuse generation="shared" under a different namespace "ns_b".
    j_wrong.observe_source("ns_b", "v1", "shared", "message", "m1", br#"{"text":"b"}"#)?;
    j_wrong.observe_source("ns_b", "v1", "other", "message", "m2", br#"{"text":"c"}"#)?;

    let (sent, recv) = run_round_at(&mut j_wrong, &mut a, now_unix_ms() + 10).await;
    assert!(
        recv.is_err(),
        "source binding conflict must close receiver channel"
    );
    assert!(
        sent.is_err(),
        "source binding conflict must fail sender round"
    );
    assert_eq!(a.head()?, 1, "archive must not partially commit");
    assert!(
        j_wrong.rejected_items()?.is_empty(),
        "source binding conflict must not be isolated as a single-record rejection"
    );
    assert_eq!(j_wrong.unresolved_rejection_count()?, 0);
    assert_eq!(j_wrong.pending(10)?.len(), 2);
    Ok(())
}

#[tokio::test]
async fn remote_preexisting_corrupt_object_backs_off_without_overwriting_while_good_media_delivers(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a_dir = tmp.path().join("a");
    let mut a = Archive::init(&a_dir, "demo")?;
    let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
    let target = a.identity().clone();

    let flipped_data = b"remote-flipped-original";
    let trunc_data = b"remote-truncated-original";
    let unrec_data = b"remote-unrecorded-corrupt-original";
    let good_data = b"healthy-original-bytes";

    let (_, flipped_ob, flipped_hash) = observe_attachment(&mut j, "r1", "s1", flipped_data)?;
    let (_, trunc_ob, trunc_hash) = observe_attachment(&mut j, "r2", "s2", trunc_data)?;
    let (_, unrec_ob, unrec_hash) = observe_attachment(&mut j, "r3", "s3", unrec_data)?;
    let (_, good_ob, good_hash) = observe_attachment(&mut j, "r4", "s4", good_data)?;

    // Pre-populate archive with two DB-recorded objects and corrupt both on disk.
    a.put_object(&flipped_data[..])?;
    a.put_object(&trunc_data[..])?;

    let flipped_path = a_dir
        .join("objects")
        .join(&flipped_hash[..2])
        .join(&flipped_hash);
    let mut flipped_corrupt = flipped_data.to_vec();
    flipped_corrupt[0] ^= 0xff;
    fs::write(&flipped_path, &flipped_corrupt)?;

    let trunc_path = a_dir
        .join("objects")
        .join(&trunc_hash[..2])
        .join(&trunc_hash);
    let trunc_corrupt = b"short".to_vec();
    fs::write(&trunc_path, &trunc_corrupt)?;

    // Create a pre-existing corrupt file on disk WITHOUT a DB row in `objects`.
    let unrec_shard = a_dir.join("objects").join(&unrec_hash[..2]);
    fs::create_dir_all(&unrec_shard)?;
    let unrec_path = unrec_shard.join(&unrec_hash);
    let unrec_corrupt = b"corrupt-unrecorded-bytes".to_vec();
    fs::write(&unrec_path, &unrec_corrupt)?;

    let t0 = now_unix_ms() + 10_000;

    // Round 1: all 4 facts deliver; flipped remote object backs off cleanly without overwrite.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0).await;
    recv?;
    let r1 = sent?;
    assert_eq!(
        (r1.facts, r1.verified, r1.sent_bytes, r1.failed_objects),
        (4, 0, 0, 1)
    );
    assert_eq!(fs::read(&flipped_path)?, flipped_corrupt);
    let st_flip = j
        .object_retry_state(&target.uid, &target.incarnation, &flipped_ob)?
        .expect("flipped retry state");
    assert_eq!(st_flip.consecutive_failures, 1);
    assert_eq!(st_flip.next_attempt_at_ms, t0 + 2_000);
    assert!(st_flip
        .last_error
        .contains("remote existing object corrupt"));

    // Round 2: truncated remote object backs off cleanly without overwrite.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 100).await;
    recv?;
    let r2 = sent?;
    assert_eq!((r2.verified, r2.sent_bytes, r2.failed_objects), (0, 0, 1));
    assert_eq!(fs::read(&trunc_path)?, trunc_corrupt);

    // Round 3: unrecorded pre-existing corrupt file backs off cleanly without overwrite.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 200).await;
    recv?;
    let r3 = sent?;
    assert_eq!((r3.verified, r3.sent_bytes, r3.failed_objects), (0, 0, 1));
    assert_eq!(fs::read(&unrec_path)?, unrec_corrupt);

    // Round 4: good media delivers without being blocked by remote corruption.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 300).await;
    recv?;
    let r4 = sent?;
    assert_eq!(
        (r4.verified, r4.sent_bytes, r4.failed_objects),
        (1, good_data.len() as u64, 0)
    );
    let mut delivered = Vec::new();
    a.object(&good_hash)?.read_to_end(&mut delivered)?;
    assert_eq!(delivered, good_data);
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &good_ob)?
        .is_none());

    // New message fact still delivers immediately while 3 remote-corrupt objects wait in backoff.
    let msg_uid = j
        .observe("one", "message", "m_live", br#"{"text":"ok"}"#)?
        .unwrap();
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 400).await;
    recv?;
    assert_eq!(sent?.facts, 1);
    assert!(a.raw(&msg_uid)?.is_some());

    let plan = j.outbound_plan_at(&target.uid, &target.incarnation, t0 + 400)?;
    assert!(!plan.has_ready_work());
    assert_eq!((plan.failed_objects, plan.waiting_objects), (3, 3));
    assert_eq!(plan.next_retry_at_ms, Some(t0 + 2_000));

    // Retry while still corrupt backs off to 4s and STILL never overwrites the remote file.
    let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 2_000).await;
    recv?;
    assert_eq!(sent?.failed_objects, 1);
    assert_eq!(fs::read(&flipped_path)?, flipped_corrupt);
    let st_flip2 = j
        .object_retry_state(&target.uid, &target.incarnation, &flipped_ob)?
        .unwrap();
    assert_eq!(st_flip2.consecutive_failures, 2);
    assert_eq!(st_flip2.next_attempt_at_ms, t0 + 6_000);

    // Operator repairs all 3 remote files; scheduled retries recover and clear retry state.
    fs::write(&flipped_path, flipped_data)?;
    fs::write(&trunc_path, trunc_data)?;
    fs::write(&unrec_path, unrec_data)?;

    for step in 0..3 {
        let (sent, recv) = run_round_at(&mut j, &mut a, t0 + 6_000 + step).await;
        recv?;
        let r = sent?;
        assert_eq!((r.verified, r.failed_objects), (1, 0));
    }
    for ob in [&flipped_ob, &trunc_ob, &unrec_ob] {
        assert!(j
            .object_retry_state(&target.uid, &target.incarnation, ob)?
            .is_none());
    }
    assert!(a.audit()?.missing.is_empty());
    assert_eq!(j.diagnostics()?.pending_objects, 0);
    assert_eq!(j.diagnostics()?.failed_objects, 0);
    Ok(())
}

#[tokio::test]
async fn target_mismatch_missing_receipt_and_transient_io_are_never_classified_as_permanent_failures(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let a_dir = tmp.path().join("a");
    let mut a = Archive::init(&a_dir, "demo")?;
    let mut j = Journal::open(&tmp.path().join("j"), "demo", "mac")?;
    let target = a.identity().clone();
    let mut wrong_target = target.clone();
    wrong_target.incarnation = "other-incarnation".into();

    let msg_uid = j
        .observe("one", "message", "m1", br#"{"text":"t"}"#)?
        .unwrap();

    // 1. Wire transient_error on Facts -> sender fails without recording permanent rejection.
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let mut server = BufReader::new(server);
        let peer = async {
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            let len = serde_json::from_str::<serde_json::Value>(&hdr)?["operation"]["length"]
                .as_u64()
                .unwrap() as usize;
            let mut body = vec![0u8; len];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut body).await?;
            let reply = serde_json::to_string(&json!([
                target,
                {"result": "transient_error", "message": "disk temporarily busy"}
            ]))? + "\n";
            server.write_all(reply.as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j.rejected_items()?.is_empty());
        assert_eq!(j.pending(10)?.len(), 1);
    }

    // 2. Missing receipt (premature EOF after Facts) -> never permanent rejection.
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let target_clone = target.clone();
        let peer = async move {
            let mut server = BufReader::new(server);
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target_clone]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j.rejected_items()?.is_empty());
        assert_eq!(j.pending(10)?.len(), 1);
    }

    // 3. Target mismatch on FactConflict reply -> never records rejection.
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let mut server = BufReader::new(server);
        let peer = async {
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            let len = serde_json::from_str::<serde_json::Value>(&hdr)?["operation"]["length"]
                .as_u64()
                .unwrap() as usize;
            let mut body = vec![0u8; len];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut body).await?;
            let reply = serde_json::to_string(&json!([
                wrong_target,
                {"result": "fact_conflict", "uid": msg_uid, "code": "version_conflict", "message": "forged"}
            ]))? + "\n";
            server.write_all(reply.as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j.rejected_items()?.is_empty());
    }

    // 4. Forged FactConflict referring to a UID outside the sent batch -> rejected as protocol error.
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let mut server = BufReader::new(server);
        let peer = async {
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            let len = serde_json::from_str::<serde_json::Value>(&hdr)?["operation"]["length"]
                .as_u64()
                .unwrap() as usize;
            let mut body = vec![0u8; len];
            tokio::io::AsyncReadExt::read_exact(&mut server, &mut body).await?;
            let reply = serde_json::to_string(&json!([
                target,
                {"result": "fact_conflict", "uid": "obs_not_in_batch", "code": "uid_conflict", "message": "wrong uid"}
            ]))? + "\n";
            server.write_all(reply.as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j.rejected_items()?.is_empty());
    }

    // Deliver the message fact and stage an attachment for object-level checks.
    let (sent, recv) = run_round_at(&mut j, &mut a, now_unix_ms()).await;
    recv?;
    assert_eq!(sent?.facts, 1);

    let obj_data = b"transient-check-object";
    let (_, ob_id, obj_hash) = observe_attachment(&mut j, "att1", "s1", obj_data)?;
    // Deliver attachment fact first by putting object in archive? No, run one round to deliver fact
    // and then test wire replies on a second staged attachment.
    let (_, ob2_id, obj2_hash) = observe_attachment(&mut j, "att2", "s2", b"second-object")?;
    let (sent, recv) = run_round_at(&mut j, &mut a, now_unix_ms() + 10).await;
    recv?;
    assert_eq!((sent?.facts, a.object(&obj_hash).is_ok()), (2, true));

    // 5. Wire transient_error on Probe for ob2 -> no object_retry_state recorded.
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let mut server = BufReader::new(server);
        let peer = async {
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            let reply = serde_json::to_string(&json!([
                target,
                {"result": "transient_error", "message": "storage IO error"}
            ]))? + "\n";
            server.write_all(reply.as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j
            .object_retry_state(&target.uid, &target.incarnation, &ob2_id)?
            .is_none());
    }

    // 6. Target mismatch on Probe reply -> never records object failure even if local file is missing!
    let staged2 = tmp.path().join("j").join("staged").join(&obj2_hash);
    fs::remove_file(&staged2)?;
    {
        let (client, server) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client);
        let mut server = BufReader::new(server);
        let peer = async {
            let hello = serde_json::to_string(&json!([transfer::PROTOCOL, target]))? + "\n";
            server.write_all(hello.as_bytes()).await?;
            let mut hdr = String::new();
            server.read_line(&mut hdr).await?;
            let mut offer =
                serde_json::from_str::<serde_json::Value>(&hdr)?["operation"]["offer"].take();
            let reply = serde_json::to_string(&json!([
                wrong_target,
                {"result": "remote_object_corrupt", "offer": offer.take(), "message": "wrong target"}
            ]))? + "\n";
            server.write_all(reply.as_bytes()).await?;
            Ok::<_, anyhow::Error>(())
        };
        let (sent, peer_res) = tokio::join!(
            transfer::send(&mut j, &target, BufReader::new(cr), cw),
            peer
        );
        peer_res?;
        assert!(sent.is_err());
        assert!(j
            .object_retry_state(&target.uid, &target.incarnation, &ob2_id)?
            .is_none());
    }
    fs::write(&staged2, b"second-object")?;

    // 7. Real OS permission error on existing remote object -> TransientError, NOT RemoteObjectCorrupt.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        a.put_object(&b"second-object"[..])?;
        let remote_path = a_dir.join("objects").join(&obj2_hash[..2]).join(&obj2_hash);
        fs::set_permissions(&remote_path, fs::Permissions::from_mode(0o000))?;
        let unreadable = fs::File::open(&remote_path).is_err();
        if unreadable {
            let (sent, recv) = run_round_at(&mut j, &mut a, now_unix_ms() + 20).await;
            recv?;
            assert!(sent.is_err());
            assert!(
                j.object_retry_state(&target.uid, &target.incarnation, &ob2_id)?
                    .is_none(),
                "transient OS read error must not be classified as remote object corruption"
            );
        }
        fs::set_permissions(&remote_path, fs::Permissions::from_mode(0o644))?;
    }

    // Once readable again, ob2 verifies cleanly.
    let (sent, recv) = run_round_at(&mut j, &mut a, now_unix_ms() + 30).await;
    recv?;
    assert_eq!(sent?.verified, 1);
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &ob_id)?
        .is_none());
    assert!(j
        .object_retry_state(&target.uid, &target.incarnation, &ob2_id)?
        .is_none());
    Ok(())
}
