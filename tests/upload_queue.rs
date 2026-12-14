use anyhow::Result;
use rusqlite::{params, Connection};
use tempfile::TempDir;
use wx_db::journal::{schema::now_unix_ms, Journal, ReceiptClass};

#[test]
fn ov12_exact_fact_prerequisite_and_per_position_verification() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    let obs1 = j.observe("g1", "attachment", "a1", b"{}")?.unwrap();
    let obs2 = j.observe("g1", "attachment", "a2", b"{}")?.unwrap();
    let shared = b"identical-staged-content";

    // Stage one obligation directly and one via missing -> staged transition on obs1,
    // plus an identical-content obligation on obs2.
    let obl1_a = j.stage_object(&obs1, "slot:a", shared)?;
    let gap1_b = j.declare_missing_object(&obs1, "slot:b", None, "late")?;
    let obl1_b = j.stage_object(&obs1, "slot:b", shared)?;
    assert_eq!(obl1_b.obligation_id, gap1_b);
    let obl2_a = j.stage_object(&obs2, "slot:a", shared)?;

    let t = now_unix_ms() + 10_000;
    // Before destination binding and fact receipt, nothing is ready to upload.
    assert!(j.next_upload_at("dest-1", "inc-1", t)?.is_none());
    let plan = j.outbound_plan_at("dest-1", "inc-1", t)?;
    assert!(plan.pending_facts);
    assert!(!plan.ready_object);
    assert!(j
        .rotate_upload("dest-1", "inc-1", &obl1_a.obligation_id, t)
        .is_err());

    // Ack only obs1: only obs1's positions become ready; obs2 remains blocked on its exact fact.
    j.ack("dest-1", "inc-1", std::slice::from_ref(&obs1))?;
    assert!(j
        .rotate_upload("dest-1", "inc-1", &obl2_a.obligation_id, t)
        .is_err());
    // Clock skew (now_ms earlier than created_at_ms) must not hide non-failed ready obligations.
    let first = j.next_upload_at("dest-1", "inc-1", 0)?.unwrap();
    assert!(
        first.obligation_id == obl1_a.obligation_id || first.obligation_id == obl1_b.obligation_id,
        "unexpected first obligation: {}",
        first.obligation_id
    );
    let remaining_obs1 = if first.obligation_id == obl1_a.obligation_id {
        &obl1_b.obligation_id
    } else {
        &obl1_a.obligation_id
    };

    // Per-position verification removes only the verified slot; the sibling slot (same hash, same obs) stays ready.
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&first.obligation_id),
    )?;
    assert!(j
        .rotate_upload("dest-1", "inc-1", &first.obligation_id, t)
        .is_err());
    let second = j.next_upload_at("dest-1", "inc-1", t)?.unwrap();
    assert_eq!(second.obligation_id, *remaining_obs1);

    // Verifying the second slot leaves obs2 still blocked until obs2's fact receipt arrives.
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&second.obligation_id),
    )?;
    assert!(j.next_upload_at("dest-1", "inc-1", t)?.is_none());
    assert!(!j.outbound_plan_at("dest-1", "inc-1", t)?.ready_object);

    // Acking obs2 makes obs2's obligation ready; late staging after fact ack is immediately ready.
    j.ack("dest-1", "inc-1", std::slice::from_ref(&obs2))?;
    let third = j.next_upload_at("dest-1", "inc-1", t)?.unwrap();
    assert_eq!(third.obligation_id, obl2_a.obligation_id);
    let obl2_late = j.stage_object(&obs2, "slot:late", b"late-after-ack")?;
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obl2_a.obligation_id),
    )?;
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", t)?
            .unwrap()
            .obligation_id,
        obl2_late.obligation_id
    );

    // Staged bytes are never auto-deleted on verification.
    assert!(j.dir().join("staged").join(&obl1_a.object_sha256).exists());
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn ov13_fair_rotation_and_due_retry_ordering_persist_without_starvation() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    let obs_a = j.observe("g1", "attachment", "a", b"{}")?.unwrap();
    let obs_b = j.observe("g1", "attachment", "b", b"{}")?.unwrap();
    let obs_c = j.observe("g1", "attachment", "c", b"{}")?.unwrap();
    let obl_a = j.stage_object(&obs_a, "s", b"aaa")?.obligation_id;
    let obl_b = j.stage_object(&obs_b, "s", b"bbb")?.obligation_id;
    let obl_c = j.stage_object(&obs_c, "s", b"ccc")?.obligation_id;
    j.ack("dest-1", "inc-1", &[obs_a, obs_b, obs_c])?;

    // Pin created_at_ms / ready_at_ms to test exact same-millisecond round-robin deterministically.
    {
        let raw = Connection::open(j.db_path())?;
        raw.execute_batch(
            "UPDATE object_obligations SET created_at_ms = 1000;
             UPDATE live_uploads SET created_at_ms = 1000, ready_at_ms = 1000;",
        )?;
    }

    // Same-millisecond rotation alternates A -> B -> C -> A -> B -> C.
    let mut order = Vec::new();
    for _ in 0..6 {
        let next = j.next_upload_at("dest-1", "inc-1", 1000)?.unwrap();
        order.push(next.obligation_id.clone());
        j.rotate_upload("dest-1", "inc-1", &next.obligation_id, 1000)?;
    }
    assert_eq!(
        order,
        vec![
            obl_a.clone(),
            obl_b.clone(),
            obl_c.clone(),
            obl_a.clone(),
            obl_b.clone(),
            obl_c.clone()
        ]
    );

    // Rotation state persists across journal restart.
    drop(j);
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 1000)?
            .unwrap()
            .obligation_id,
        obl_a
    );

    // Wrong destination is rejected by both next_upload_at and rotate_upload.
    assert!(j.next_upload_at("dest-other", "inc-1", 1000).is_err());
    assert!(j
        .rotate_upload("dest-other", "inc-1", &obl_a, 1000)
        .is_err());

    // Advancing clock + new arrival: A rotates at 2000, B and C (ready_at 1000) run ahead of A,
    // while a brand-new arrival D (created_at 2500) does NOT starve A (ready_at 2000).
    j.rotate_upload("dest-1", "inc-1", &obl_a, 2000)?;
    let obs_d = j.observe("g1", "attachment", "d", b"{}")?.unwrap();
    let obl_d = j.stage_object(&obs_d, "s", b"ddd")?.obligation_id;
    j.ack("dest-1", "inc-1", std::slice::from_ref(&obs_d))?;
    {
        let raw = Connection::open(j.db_path())?;
        raw.execute(
            "UPDATE object_obligations SET created_at_ms = 2500 WHERE obligation_id = ?1",
            params![obl_d],
        )?;
        raw.execute(
            "UPDATE live_uploads SET created_at_ms = 2500, ready_at_ms = 2500 WHERE obligation_id = ?1",
            params![obl_d],
        )?;
    }

    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 3000)?
            .unwrap()
            .obligation_id,
        obl_b
    );
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obl_b),
    )?;
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 3000)?
            .unwrap()
            .obligation_id,
        obl_c
    );
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obl_c),
    )?;
    // A (ready_at=2000) beats newer D (created_at=2500).
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 3000)?
            .unwrap()
            .obligation_id,
        obl_a
    );

    // Failed obligation that recovers and makes verified partial progress clears retry state
    // and remains immediately ready when it is the sole remaining item.
    j.record_object_failure_at("dest-1", "inc-1", &obl_a, "transient", 3000)?;
    let plan_backoff = j.outbound_plan_at("dest-1", "inc-1", 3500)?;
    assert_eq!(
        (
            plan_backoff.ready_object,
            plan_backoff.failed_objects,
            plan_backoff.waiting_objects,
            plan_backoff.next_retry_at_ms
        ),
        (true, 1, 1, Some(5000))
    );
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 3500)?
            .unwrap()
            .obligation_id,
        obl_d
    );
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obl_d),
    )?;
    assert!(j.next_upload_at("dest-1", "inc-1", 4999)?.is_none());
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 5000)?
            .unwrap()
            .obligation_id,
        obl_a
    );

    // Partial progress rotation clears failure state and keeps sole item immediately ready.
    j.rotate_upload("dest-1", "inc-1", &obl_a, 5000)?;
    assert!(j.object_retry_state("dest-1", "inc-1", &obl_a)?.is_none());
    assert!(j.failed_uploads(None, 10)?.is_empty());
    let plan_after = j.outbound_plan_at("dest-1", "inc-1", 5000)?;
    assert_eq!(
        (
            plan_after.ready_object,
            plan_after.failed_objects,
            plan_after.waiting_objects,
            plan_after.next_retry_at_ms
        ),
        (true, 0, 0, None)
    );
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", 5000)?
            .unwrap()
            .obligation_id,
        obl_a
    );
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn ov12_destination_rebind_and_indexed_plans_avoid_historical_scans() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    // Seed verified + reclaimed historical obligations so historical tables are non-trivial.
    let mut historical_obs = Vec::new();
    let mut historical_obls = Vec::new();
    for i in 0..24 {
        let key = format!("hist-{i}");
        let obs = j.observe("g1", "attachment", &key, b"{}")?.unwrap();
        let obl = j
            .stage_object(&obs, "s", format!("hist-bytes-{i}").as_bytes())?
            .obligation_id;
        historical_obs.push(obs);
        historical_obls.push(obl);
    }
    j.ack("dest-1", "inc-1", &historical_obs)?;
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        &historical_obls,
    )?;
    let reclaimed = j.reclaim_staged_objects(ReceiptClass::ObjectVerified, 0, i64::MAX)?;
    assert_eq!(reclaimed.reclaimed_obligations, 24);

    // Add 1 verified-but-still-staged, 1 active ready, and 1 active failed obligation on dest-1.
    let obs_verified = j
        .observe("g1", "attachment", "still-staged", b"{}")?
        .unwrap();
    let obl_verified = j.stage_object(&obs_verified, "s", b"kept-on-disk")?;
    let obs_ready = j
        .observe("g1", "attachment", "active-ready", b"{}")?
        .unwrap();
    let obl_ready = j.stage_object(&obs_ready, "s", b"ready-bytes")?;
    let obs_fail = j
        .observe("g1", "attachment", "active-fail", b"{}")?
        .unwrap();
    let obl_fail = j.stage_object(&obs_fail, "s", b"fail-bytes")?;
    j.ack(
        "dest-1",
        "inc-1",
        &[obs_verified.clone(), obs_ready.clone(), obs_fail.clone()],
    )?;
    j.ack_objects(
        "dest-1",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obl_verified.obligation_id),
    )?;
    let t = now_unix_ms() + 10_000;
    j.record_object_failure_at("dest-1", "inc-1", &obl_fail.obligation_id, "broken", t)?;

    // Inspect SQLite query plans directly to guarantee active subset indexes are used
    // without scanning historical obligations, receipts, or delivery_state.
    let raw = Connection::open(j.db_path())?;
    let explain = |sql: &str| -> Result<Vec<String>> {
        let mut stmt = raw.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(3))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    };

    let ready_plan = explain(
        "SELECT ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id
           FROM live_uploads
          WHERE fact_ready = 1 AND failed = 0
          ORDER BY ready_at_ms ASC, turn_seq ASC, created_at_ms ASC,
                   producer_seq ASC, obligation_id ASC
          LIMIT 1",
    )?;
    assert!(
        ready_plan
            .iter()
            .any(|p| p.contains("idx_live_uploads_ready")),
        "expected idx_live_uploads_ready, got: {ready_plan:?}"
    );
    assert!(
        !ready_plan
            .iter()
            .any(|p| p.contains("SCAN object_obligations") || p.contains("USE TEMP B-TREE")),
        "unexpected full scan or sort in ready candidate plan: {ready_plan:?}"
    );

    let due_retry_plan = explain(
        "SELECT ready_at_ms, turn_seq, created_at_ms, producer_seq, obligation_id
           FROM live_uploads
          WHERE fact_ready = 1 AND failed = 1 AND ready_at_ms <= 9999999999999
          ORDER BY ready_at_ms ASC, turn_seq ASC, created_at_ms ASC,
                   producer_seq ASC, obligation_id ASC
          LIMIT 1",
    )?;
    assert!(
        due_retry_plan
            .iter()
            .any(|p| p.contains("idx_live_uploads_due_retry")),
        "expected idx_live_uploads_due_retry, got: {due_retry_plan:?}"
    );
    assert!(
        !due_retry_plan.iter().any(|p| p.contains("USE TEMP B-TREE")),
        "unexpected sort in due retry candidate plan: {due_retry_plan:?}"
    );

    let retry_plan = explain(
        "SELECT COUNT(*), MIN(next_attempt_at_ms)
           FROM live_uploads
          WHERE failed = 1 AND next_attempt_at_ms > 100",
    )?;
    assert!(
        retry_plan
            .iter()
            .any(|p| p.contains("idx_live_uploads_failed")),
        "expected idx_live_uploads_failed, got: {retry_plan:?}"
    );

    let failures_plan = explain(
        "SELECT u.obligation_id
           FROM live_uploads u
           CROSS JOIN journal_metadata m ON m.singleton = 1
           CROSS JOIN object_delivery_state s
             ON s.destination = m.active_destination
            AND s.incarnation = m.active_incarnation
            AND s.obligation_id = u.obligation_id
           CROSS JOIN object_obligations o ON o.obligation_id = u.obligation_id
          WHERE u.failed = 1 AND u.obligation_id > ''
          ORDER BY u.obligation_id ASC
          LIMIT 10",
    )?;
    assert!(
        failures_plan
            .iter()
            .any(|p| p.contains("idx_live_uploads_failed_id")),
        "expected idx_live_uploads_failed_id, got: {failures_plan:?}"
    );
    assert!(
        !failures_plan
            .iter()
            .any(|p| p.contains("SCAN object_delivery_state") || p.contains("USE TEMP B-TREE")),
        "unexpected full scan or sort in failed_uploads plan: {failures_plan:?}"
    );

    // Rebind to dest-2 with only obs_verified pre-acknowledged: dest-1's failure and object receipt
    // must not leak, and only obs_verified is fact-ready on dest-2.
    j.reconcile_destination("dest-2", "inc-1", std::slice::from_ref(&obs_verified))?;
    let plan_d2 = j.outbound_plan_at("dest-2", "inc-1", t)?;
    assert_eq!(
        (
            plan_d2.ready_object,
            plan_d2.failed_objects,
            plan_d2.waiting_objects,
            plan_d2.next_retry_at_ms
        ),
        (true, 0, 0, None)
    );
    assert!(j.failed_uploads(None, 10)?.is_empty());
    assert_eq!(
        j.next_upload_at("dest-2", "inc-1", t)?
            .unwrap()
            .obligation_id,
        obl_verified.obligation_id
    );

    // Rebind back to dest-1/inc-1: restores exact dest-1 unverified subset and failure state.
    j.reconcile_destination("dest-1", "inc-1", &[])?;
    let plan_d1 = j.outbound_plan_at("dest-1", "inc-1", t)?;
    assert_eq!(
        (
            plan_d1.ready_object,
            plan_d1.failed_objects,
            plan_d1.waiting_objects,
            plan_d1.next_retry_at_ms
        ),
        (true, 1, 1, Some(t + 2_000))
    );
    assert_eq!(j.failed_uploads(None, 10)?.len(), 1);
    assert_eq!(
        j.failed_uploads(None, 10)?[0].obligation_id,
        obl_fail.obligation_id
    );
    assert_eq!(
        j.next_upload_at("dest-1", "inc-1", t)?
            .unwrap()
            .obligation_id,
        obl_ready.obligation_id
    );

    // Staged files remain intact on disk.
    for obl in [&obl_verified, &obl_ready, &obl_fail] {
        assert!(j.dir().join("staged").join(&obl.object_sha256).exists());
    }
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}
