use anyhow::Result;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{path::Path, process::Command};
use wx_db::{
    delivery,
    journal::{schema::now_unix_ms, Journal, ReceiptClass, SpaceBudget},
};

fn producer(dir: &Path, args: &[&str], success: bool) -> Result<Value> {
    let out = Command::new(env!("CARGO_BIN_EXE_wx-db"))
        .arg("--root")
        .arg(dir)
        .args(["producer", "--account", "lab", "--producer", "mac"])
        .args(args)
        .output()?;
    assert_eq!(
        out.status.success(),
        success,
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    if !success {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn acknowledged_content_stays_charged_and_budget_changes_preserve_data() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    let mut j = Journal::open(dir, "lab", "mac")?;
    let old = j.space_budget();
    producer(
        dir,
        &[
            "budget",
            "--max-fact-bytes",
            &(old.metadata_reserve_bytes + 10).to_string(),
            "--max-object-bytes",
            "4",
        ],
        true,
    )?;
    let first = j.observe("g", "message", "1", b"123456789")?.unwrap();
    let obj = j.stage_object(&first, "s", b"abcd")?;
    j.ack("d", "i", std::slice::from_ref(&first))?;
    j.ack_objects("d", "i", ReceiptClass::ObjectVerified, &[obj.obligation_id])?;
    let status = producer(dir, &["status", "--forecast"], true)?;
    assert_eq!(status["pending_items"], 0);
    assert_eq!(status["pending_objects"], 0);
    assert_eq!(status["capacity"]["facts"]["remaining_bytes"], 1);
    assert_eq!(status["capacity"]["facts"]["low"], true);
    assert_eq!(status["capacity"]["objects"]["remaining_bytes"], 0);
    assert_eq!(status["capacity"]["objects"]["low"], true);
    assert_eq!(status["capacity"]["facts"]["growth"], json!([]));
    // Reuse must remain possible even with no space for new content.
    let second = j.observe("g", "message", "2", b"123456789")?.unwrap();
    j.stage_object(&second, "s", b"abcd")?;
    j.stage_object(&second, "duplicate", b"abcd")?;
    assert_eq!(status["pending_staged_bytes"], 0);
    assert_eq!(j.diagnostics()?.pending_staged_bytes, 4);
    assert!(j.observe("g", "message", "3", b"extra").is_err());
    assert!(j.stage_object(&second, "extra", b"new").is_err());
    producer(dir, &["budget"], false)?;
    producer(dir, &["budget", "--max-fact-bytes", "1"], false)?;
    producer(dir, &["budget", "--max-object-bytes", "3"], false)?;
    producer(
        dir,
        &["budget", "--max-object-bytes", "18446744073709551615"],
        false,
    )?;
    let b = producer(dir, &["budget", "--max-object-bytes", "7"], true)?;
    assert_eq!(b["max_fact_bytes"], old.metadata_reserve_bytes + 10);
    j.update_space_budget(Some(old.max_fact_bytes), None, None)?;
    assert_eq!(j.space_budget().max_object_bytes, 7);
    assert!(j.observe("g", "message", "3", b"extra")?.is_some());
    j.stage_object(&second, "extra", b"new")?;
    assert_eq!(j.diagnostics()?.retained_payload_bytes, 14);
    assert_eq!(j.diagnostics()?.staged_object_bytes, 7);
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn physical_pressure_refuses_capture_and_stage_without_moving_cursor_or_blocking_receipts(
) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut j = Journal::open(tmp.path(), "lab", "mac")?;
    let mut other = Journal::open(tmp.path(), "lab", "mac")?;
    let id = j.observe("g", "message", "1", b"first")?.unwrap();
    let normal = j.space_budget();
    // Simulate exhaustion without consuming or changing the real volume.
    j.set_space_budget(SpaceBudget {
        max_fact_bytes: i64::MAX as u64,
        metadata_reserve_bytes: i64::MAX as u64 - normal.max_fact_bytes,
        ..normal
    })?;
    let scan = serde_json::to_vec(
        &json!({"source_namespace":"default","schema_version":"v1","generation":"g","relation":"message","range_start":"1","range_end":"2","coverage_state":"complete","policy_version":"p","cursor_value":"2","detect_replacement":false,"records":[]}),
    )?;
    let err = other.observe("g", "message", "1", b"second").unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::StorageFull
    );
    assert!(delivery::inventory(&mut other, &scan).is_err());
    assert!(other.stage_object(&id, "s", b"staged").is_err());
    assert!(other.extraction_cursor("g", "message")?.is_none());
    assert!(other.coverage_ranges(None)?.is_empty());
    assert_eq!(
        other
            .record_head("g", "message", "1")?
            .unwrap()
            .last_observation_uid,
        id
    );
    other.ack("d", "i", std::slice::from_ref(&id))?;
    let status = other.diagnostics()?;
    assert_eq!(status.capacity.journal_headroom_bytes, Some(0));
    assert_eq!(status.capacity.staging_headroom_bytes, Some(0));
    assert_eq!(
        (
            status.pending_items,
            status.staging_intents,
            status.total_observations
        ),
        (0, 0, 1)
    );
    j.set_space_budget(normal)?;
    assert!(other.observe("g", "message", "1", b"second")?.is_some());
    assert!(delivery::inventory(&mut other, &scan)?.cursor_advanced);
    other.stage_object(&id, "s", b"staged")?;
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn outstanding_stage_reservation_cannot_be_undercut() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut j = Journal::open(tmp.path(), "lab", "mac")?;
    let id = j.observe("g", "message", "1", b"fact")?.unwrap();
    let db = Connection::open(j.db_path())?;
    db.execute(
        "INSERT INTO stage_intents VALUES(?,?,'s',?,12,0)",
        rusqlite::params!["1".repeat(32), id, "a".repeat(64)],
    )?;
    j.update_space_budget(None, Some(12), None)?;
    assert!(j.update_space_budget(None, Some(11), None).is_err());
    let status = j.diagnostics()?;
    assert_eq!(status.space_budget.max_object_bytes, 12);
    assert_eq!(status.reserved_object_bytes, 12);
    assert_eq!(status.capacity.objects.remaining_bytes, 0);
    Ok(())
}

#[test]
fn growth_uses_distinct_bytes_and_full_windows_only() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut j = Journal::open(d.path(), "lab", "mac")?;
    j.set_space_budget(SpaceBudget {
        max_fact_bytes: 110,
        metadata_reserve_bytes: 10,
        max_object_bytes: 100,
    })?;
    let a = j.observe("g", "message", "1", b"1234567890")?.unwrap();
    let b = j.observe("g", "message", "2", b"1234567890")?.unwrap();
    j.stage_object(&a, "s", b"abcd")?;
    j.stage_object(&b, "s", b"abcd")?;
    let now = now_unix_ms();
    let day = 86_400_000;
    let db = Connection::open(j.db_path())?;
    db.execute(
        "UPDATE journal_metadata SET created_at_ms=?",
        [now - 31 * day],
    )?;
    db.execute(
        "UPDATE object_obligations SET updated_at_ms=? WHERE observation_uid=?",
        rusqlite::params![now - 8 * day, a],
    )?;
    assert!(j.diagnostics()?.capacity.facts.growth.is_empty());
    let c = j.diagnostics_with_forecast(true)?.capacity;
    assert_eq!(c.facts.growth[0].retained_additions_bytes, 10);
    assert_eq!(c.facts.growth[0].estimated_remaining_days, Some(63));
    assert_eq!(c.objects.growth[0].estimated_remaining_days, None);
    assert_eq!(c.objects.growth[1].retained_additions_bytes, 4);
    assert_eq!(c.objects.growth[1].estimated_remaining_days, Some(720));
    db.execute("UPDATE payloads SET created_at_ms=?", [now + day])?;
    assert!(j
        .diagnostics_with_forecast(true)?
        .capacity
        .facts
        .growth
        .is_empty());
    Ok(())
}
