use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use wx_db::{
    delivery,
    journal::{Journal, ReceiptClass, SpaceBudget},
    Archive, Catalog,
};

fn scan(namespace: &str, text: &str) -> Value {
    json!({"generation":"g","source_namespace":namespace,"schema_version":"v1","relation":"message","range_start":"000","range_end":"099","cursor_value":"099","coverage_state":"complete","policy_version":"p1","detect_replacement":false,"records":[{"local_key":"001","payload":{"room":"r","sender":"p","order":1,"time":1,"text":text}}]})
}
fn ingest(j: &mut Journal, s: &Value) -> Result<wx_db::journal::InventoryOutcome> {
    delivery::inventory(j, &serde_json::to_vec(s)?)
}

#[test]
fn namespace_mismatch_never_mutates_heads_cursors_or_ranges() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "demo", "mac")?;
    let first = ingest(&mut j, &scan("A", "sample"))?;
    for text in ["sample", "changed"] {
        for detect in [true, false] {
            let mut wrong = scan("B", text);
            wrong["detect_replacement"] = json!(detect);
            wrong["cursor_value"] = json!("999");
            assert!(ingest(&mut j, &wrong).is_err());
        }
    }
    assert!(j.observe("g", "message", "001", b"{}").is_err());
    assert_eq!(j.extraction_cursor("g", "message")?.as_deref(), Some("099"));
    assert_eq!(j.coverage_ranges(None)?.len(), 1);
    assert_eq!(j.generations()?.len(), 1);
    assert_eq!(
        j.record_head("g", "message", "001")?
            .unwrap()
            .last_observation_uid,
        first.minted_uids[0]
    );
    let mut changed = scan("A", "sample");
    changed["schema_version"] = json!("v2");
    assert!(ingest(&mut j, &changed).is_err());
    changed["detect_replacement"] = json!(true);
    let branch = ingest(&mut j, &changed)?;
    assert!(branch.generation_branched);
    assert_eq!(branch.effective_generation, "g#2");
    assert_eq!(j.pending(2)?[1].source_schema_version, "v2");
    Ok(())
}

#[test]
fn complete_shrunken_range_outside_anchor_sample_branches_without_erasing_history() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "demo", "mac")?;
    let mut input = scan("A", "sample");
    input["records"] = Value::Array(
        (0..40)
            .map(|key| json!({"local_key":format!("{key:03}"),"payload":{"text":"x"}}))
            .collect(),
    );
    ingest(&mut j, &input)?;
    input["range_start"] = json!("030");
    input["range_end"] = json!("039");
    input["detect_replacement"] = json!(true);
    input["records"] = json!([]);
    input["coverage_state"] = json!("partial");
    assert!(!ingest(&mut j, &input)?.generation_branched);
    input["coverage_state"] = json!("complete");
    assert!(ingest(&mut j, &input)?.generation_branched);
    assert_eq!(j.record_head_count(Some("g"))?, 40);
    Ok(())
}

#[test]
fn source_binding_and_lineage_survive_delivery_and_restore() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(&d.path().join("q"), "demo", "mac")?;
    let mut a = Archive::init(&d.path().join("a"), "demo")?;
    let first = ingest(&mut j, &scan("A", "first"))?;
    ingest(&mut j, &scan("A", "second"))?;
    let batch = delivery::batch(&j)?;
    let second: Value = serde_json::from_slice(&batch[1])?;
    assert_eq!(second["producer_seq"], 2);
    assert_eq!(second["prior_uid"], first.minted_uids[0]);
    assert_eq!(second["source_namespace"], "A");
    let mut conflicting = second.clone();
    conflicting["source_namespace"] = json!("B");
    assert!(a
        .append(&[batch[0].clone(), serde_json::to_vec(&conflicting)?])
        .is_err());
    assert_eq!(a.head()?, 0);
    let mut ranges = vec![];
    delivery::write_coverage(&j, &mut ranges)?;
    a.import(ranges.as_slice())?;
    assert!(a.append(&[serde_json::to_vec(&conflicting)?]).is_err());
    assert_eq!(a.append(&batch)?.inserted, 2);
    assert_eq!(a.append(&delivery::batch(&j)?)?.inserted, 0);
    let b = d.path().join("b");
    a.backup(&b)?;
    let mut copy = Archive::restore(&b, &d.path().join("restore"))?;
    let report = Catalog::open(&copy)?.coverage(&copy)?;
    assert_eq!(report.declared_ranges[0].source_namespace, "A");
    assert_eq!(
        copy.raw(second["uid"].as_str().unwrap())?.unwrap(),
        batch[1]
    );
    conflicting["uid"] = json!("elsewhere");
    conflicting["record"] = json!("other");
    assert!(copy.append(&[serde_json::to_vec(&conflicting)?]).is_err());
    Ok(())
}

#[test]
fn incremental_usage_is_atomic_deduplicated_and_auditable() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "demo", "mac")?;
    let mut concurrent = Journal::open(d.path(), "demo", "mac")?;
    j.set_space_budget(SpaceBudget {
        max_fact_bytes: 10,
        metadata_reserve_bytes: 4,
        max_object_bytes: 8,
    })?;
    let a = j.observe("g", "message", "a", b"abc")?.unwrap();
    let b = j.observe("g", "message", "b", b"abc")?.unwrap();
    assert_eq!(j.diagnostics()?.retained_payload_bytes, 3);
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 6);
    assert!(concurrent.observe("g", "message", "c", b"abcd").is_err());
    j.stage_object(&a, "slot", b"1234")?;
    j.stage_object(&b, "slot", b"1234")?;
    assert_eq!(j.diagnostics()?.staged_object_bytes, 4);
    j.ack("d", "i", std::slice::from_ref(&a))?;
    j.compact(ReceiptClass::FactReceived)?;
    assert_eq!(j.diagnostics()?.retained_payload_bytes, 3);
    j.ack("d", "i", std::slice::from_ref(&b))?;
    j.compact(ReceiptClass::FactReceived)?;
    let ids = j
        .pending_objects(2)?
        .into_iter()
        .map(|i| i.obligation_id)
        .collect::<Vec<_>>();
    j.ack_objects("d", "i", ReceiptClass::ObjectVerified, &ids)?;
    j.reclaim_staged_objects(ReceiptClass::ObjectVerified, 0, i64::MAX)?;
    drop((concurrent, j));
    let j = Journal::open(d.path(), "demo", "mac")?;
    let s = j.diagnostics()?;
    assert_eq!((s.retained_payload_bytes, s.staged_object_bytes), (0, 0));
    assert!(j.audit()?.issues.is_empty());
    let probe = Connection::open(j.db_path())?;
    probe.execute(
        "UPDATE journal_metadata SET retained_payload_bytes=1,staged_bytes=1",
        [],
    )?;
    assert_eq!(j.audit()?.issues.len(), 2);
    Ok(())
}

#[test]
fn pending_queue_tracks_exact_receipts_rejection_and_rebinding() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "demo", "mac")?;
    let a = j.observe("g", "message", "a", b"a")?.unwrap();
    let b = j.observe("g", "message", "b", b"bb")?.unwrap();
    let c = j.observe("g", "message", "a", b"ccc")?.unwrap();
    for _ in 0..2 {
        j.ack("d", "first", std::slice::from_ref(&b))?;
        assert_eq!(j.diagnostics()?.pending_payload_bytes, 4);
    }
    j.record_rejection("d", "first", &a, "conflict", "conflict", true)?;
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 3);
    assert!(j.pending(3)?.is_empty());
    assert!(j.audit()?.issues.is_empty());
    j.requeue_rejected(std::slice::from_ref(&a))?;
    assert_eq!(j.pending(3)?[0].uid, a);
    j.reconcile_destination("d", "restored", std::slice::from_ref(&c))?;
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 3);
    // Low-level ack() against another destination or a stale incarnation fails without rebinding (OI12).
    assert!(j
        .ack("other", "instance", std::slice::from_ref(&a))
        .is_err());
    assert!(j.ack("d", "first", std::slice::from_ref(&a)).is_err());
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 3);
    j.reconcile_destination("other", "instance", std::slice::from_ref(&a))?;
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 5);
    assert_eq!(j.pending_for("unknown", 5)?.len(), 3);
    assert_eq!(j.pending_for("d", 5)?[0].uid, a);
    j.reconcile_destination("d", "first", &[])?;
    assert_eq!(j.diagnostics()?.pending_payload_bytes, 4);
    drop(j);
    let j = Journal::open(d.path(), "demo", "mac")?;
    assert_eq!(j.pending(3)?[1].uid, c);
    assert!(j.audit()?.issues.is_empty());
    let probe = Connection::open(j.db_path())?;
    probe.execute(
        "UPDATE live_pending SET observed_at_ms=0 WHERE producer_seq=1",
        [],
    )?;
    assert!(j
        .audit()?
        .issues
        .iter()
        .any(|i| i.contains("pending queue")));
    probe.execute("DROP TRIGGER pending_receipt", [])?;
    drop((probe, j));
    assert!(Journal::open(d.path(), "demo", "mac").is_err());
    Ok(())
}

#[test]
fn failed_inventory_rolls_back_byte_charge_and_generation() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "demo", "mac")?;
    j.set_space_budget(SpaceBudget {
        max_fact_bytes: 90,
        metadata_reserve_bytes: 1,
        max_object_bytes: 0,
    })?;
    let mut input = scan("namespace", "ok");
    input["records"]
        .as_array_mut()
        .unwrap()
        .push(json!({"local_key":"002","payload":{"text":"x".repeat(120)}}));
    assert!(ingest(&mut j, &input).is_err());
    let status = j.diagnostics()?;
    assert_eq!(
        (status.retained_payload_bytes, status.total_observations),
        (0, 0)
    );
    assert!(j.coverage_ranges(None)?.is_empty());
    assert!(j.generations()?.is_empty());
    assert!(j.extraction_cursor("g", "message")?.is_none());
    ingest(&mut j, &scan("other", "ok"))?;
    assert_eq!(j.pending(1)?[0].producer_seq, 1);
    Ok(())
}
