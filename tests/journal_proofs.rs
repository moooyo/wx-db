use std::fs;

use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::json;
use tempfile::TempDir;
use wx_db::journal::{
    schema::{sha256_hex, JOURNAL_FORMAT_VERSION},
    Journal, ObjectObligationEventKind, ObjectState, ReceiptClass,
};

#[test]
fn oi06_repeated_missing_declarations_are_idempotent_and_reject_contradictions() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;
    let obs = j
        .observe("g1", "message", "m1", br#"{"text":"missing-media"}"#)?
        .unwrap();

    // Unknown digest (None) is valid and repeated declarations on the same (obs, slot) are idempotent.
    let id1 = j.declare_missing_object(&obs, "slot:0", None, "source purged")?;
    let id2 = j.declare_missing_object(&obs, "slot:0", None, "source purged")?;
    assert_eq!(id1, id2);
    assert_eq!(j.diagnostics()?.missing_objects, 1);
    assert_eq!(j.missing_objects(10)?.len(), 1);
    assert_eq!(j.object_obligation_events(&id1)?.len(), 1);

    // Invalid digest syntax is rejected.
    assert!(j
        .declare_missing_object(&obs, "slot:bad", Some("NOT_A_SHA256"), "bad")
        .is_err());
    let expected_hash = sha256_hex(b"eventual-bytes");
    assert!(j
        .declare_missing_object(
            &obs,
            "slot:upper",
            Some(&expected_hash.to_ascii_uppercase()),
            "upper"
        )
        .is_err());

    // Refining unknown digest/length -> known digest/length preserves the single obligation ID.
    let id3 = j.declare_missing_object_with_len(
        &obs,
        "slot:0",
        Some(&expected_hash),
        Some(14),
        "discovered manifest hash",
    )?;
    assert_eq!(id3, id1);
    assert_eq!(j.diagnostics()?.missing_objects, 1);

    // Repeating with None preserves the already-known expected digest and expected length.
    let id4 = j.declare_missing_object(&obs, "slot:0", None, "discovered manifest hash")?;
    assert_eq!(id4, id1);
    let obl = j.object_obligation(&obs, "slot:0")?.unwrap();
    assert_eq!(obl.object_sha256.as_deref(), Some(expected_hash.as_str()));
    assert_eq!(obl.expected_byte_len, Some(14));
    assert_eq!(obl.measured_byte_len, None);
    assert_eq!(obl.state, ObjectState::Missing);

    // Contradictory expected digest or expected length fails without creating a duplicate gap.
    let other_hash = sha256_hex(b"contradictory-bytes");
    assert!(j
        .declare_missing_object(&obs, "slot:0", Some(&other_hash), "conflict")
        .is_err());
    assert!(j
        .declare_missing_object_with_len(&obs, "slot:0", Some(&expected_hash), Some(99), "conflict")
        .is_err());
    assert_eq!(j.diagnostics()?.missing_objects, 1);

    // Self-contradictory empty digest vs. length declarations fail.
    let empty_hash = sha256_hex(b"");
    assert!(j
        .declare_missing_object_with_len(&obs, "slot:zero_bad1", Some(&other_hash), Some(0), "bad")
        .is_err());
    assert!(j
        .declare_missing_object_with_len(&obs, "slot:zero_bad2", Some(&empty_hash), Some(5), "bad")
        .is_err());

    // Declaring missing on an already-staged slot fails without reopening a gap.
    j.stage_object(&obs, "slot:staged", b"already-here")?;
    assert!(j
        .declare_missing_object(&obs, "slot:staged", None, "late false missing")
        .is_err());
    assert_eq!(
        j.object_obligation(&obs, "slot:staged")?.unwrap().state,
        ObjectState::Staged
    );

    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn oi07_oi09_late_staging_closes_only_matching_gap_and_rejects_wrong_digest_or_length() -> Result<()>
{
    let tmp = TempDir::new()?;
    let mut j = Journal::open(&tmp.path().join("journal"), "acct-1", "prod-1")?;

    let good_bytes = b"exact-missing-payload";
    let good_hash = sha256_hex(good_bytes);
    let wrong_bytes = b"wrong-missing-payload";
    let wrong_hash = sha256_hex(wrong_bytes);

    let obs1 = j
        .observe("g1", "message", "m1", br#"{"text":"one"}"#)?
        .unwrap();
    let obs2 = j
        .observe("g1", "message", "m2", br#"{"text":"two"}"#)?
        .unwrap();

    // Declare three distinct missing gaps across slots and observations.
    let gap_1a = j.declare_missing_object(&obs1, "slot:a", Some(&good_hash), "missing 1a")?;
    let gap_1b = j.declare_missing_object(&obs1, "slot:b", None, "missing 1b unknown hash")?;
    let gap_2a = j.declare_missing_object_with_len(
        &obs2,
        "slot:a",
        Some(&good_hash),
        Some(good_bytes.len() as u64),
        "missing 2a",
    )?;
    let gap_2len =
        j.declare_missing_object_with_len(&obs2, "slot:len_only", None, Some(5), "expected 5B")?;
    assert_eq!(j.diagnostics()?.missing_objects, 4);

    // Wrong digest cannot satisfy gap_1a and writes no staged file.
    assert!(j.stage_object(&obs1, "slot:a", wrong_bytes).is_err());
    assert!(!j.dir().join("staged").join(&wrong_hash).exists());
    assert_eq!(
        j.object_obligation(&obs1, "slot:a")?.unwrap().state,
        ObjectState::Missing
    );
    assert_eq!(j.diagnostics()?.missing_objects, 4);

    // Wrong length cannot satisfy gap_2len even when expected digest is unknown.
    assert!(j.stage_object(&obs2, "slot:len_only", b"123456").is_err());
    assert_eq!(
        j.object_obligation(&obs2, "slot:len_only")?.unwrap().state,
        ObjectState::Missing
    );

    // Staging an unrelated slot (slot:b) closes ONLY gap_1b; gap_1a, gap_2a, gap_2len remain open.
    let staged_1b = j.stage_object(&obs1, "slot:b", b"unrelated-slot-bytes")?;
    assert_eq!(staged_1b.obligation_id, gap_1b);
    assert_eq!(j.diagnostics()?.missing_objects, 3);
    assert_eq!(
        j.object_obligation(&obs1, "slot:a")?.unwrap().state,
        ObjectState::Missing
    );
    assert_eq!(
        j.object_obligation(&obs2, "slot:a")?.unwrap().state,
        ObjectState::Missing
    );

    // Staging matching bytes for (obs1, slot:a) closes ONLY gap_1a with the same obligation_id
    // and retains prior missing evidence.
    let staged_1a = j.stage_object(&obs1, "slot:a", good_bytes)?;
    assert_eq!(staged_1a.obligation_id, gap_1a);
    assert_eq!(j.diagnostics()?.missing_objects, 2);
    assert_eq!(
        j.object_obligation(&obs2, "slot:a")?.unwrap().state,
        ObjectState::Missing
    );
    let events_1a = j.object_obligation_events(&gap_1a)?;
    assert_eq!(events_1a.len(), 2);
    assert_eq!(
        events_1a[0].kind,
        ObjectObligationEventKind::DeclaredMissing
    );
    assert_eq!(events_1a[0].reason.as_deref(), Some("missing 1a"));
    assert_eq!(events_1a[1].kind, ObjectObligationEventKind::Staged);
    assert_eq!(
        events_1a[1].measured_byte_len,
        Some(good_bytes.len() as u64)
    );

    let bytes_before_shared = j.diagnostics()?.staged_object_bytes;

    // Staging matching bytes for (obs2, slot:a) closes gap_2a and deduplicates staged_bytes.
    let staged_2a = j.stage_object(&obs2, "slot:a", good_bytes)?;
    assert_eq!(staged_2a.obligation_id, gap_2a);
    assert_eq!(j.diagnostics()?.staged_object_bytes, bytes_before_shared);
    assert_eq!(j.diagnostics()?.missing_objects, 1);

    // Staging matching 5 bytes closes gap_2len.
    let staged_2len = j.stage_object(&obs2, "slot:len_only", b"12345")?;
    assert_eq!(staged_2len.obligation_id, gap_2len);
    assert_eq!(j.diagnostics()?.missing_objects, 0);

    // Re-staging with contradictory bytes on an already-staged slot fails.
    assert!(j.stage_object(&obs1, "slot:a", wrong_bytes).is_err());

    // Attachment entry point (stage_attachment) also closes a declared missing gap cleanly.
    let att_bytes = b"late-attachment-bytes";
    let att_hash = sha256_hex(att_bytes);
    let att_payload = serde_json::to_vec(&json!({
        "room": "room-1",
        "target": "msg-1",
        "slot": "main",
        "role": "original",
        "media_kind": "image",
        "hash": att_hash,
    }))?;
    let att_uid = j
        .observe("g1", "attachment", "att-late", &att_payload)?
        .unwrap();
    let att_gap =
        j.declare_missing_object(&att_uid, "main", Some(&att_hash), "not downloaded yet")?;
    assert_eq!(j.diagnostics()?.missing_objects, 1);

    let wrong_file = tmp.path().join("wrong.bin");
    fs::write(&wrong_file, wrong_bytes)?;
    assert!(j.stage_attachment(&att_uid, &wrong_file).is_err());
    assert_eq!(j.diagnostics()?.missing_objects, 1);

    let good_file = tmp.path().join("good.bin");
    fs::write(&good_file, att_bytes)?;
    let staged_att = j.stage_attachment(&att_uid, &good_file)?;
    assert_eq!(staged_att.obligation_id, att_gap);
    assert_eq!(j.diagnostics()?.missing_objects, 0);

    let audit = j.audit()?;
    assert!(audit.issues.is_empty(), "audit issues: {:?}", audit.issues);
    Ok(())
}

#[test]
fn oi04_unknown_size_asserted_zero_and_measured_empty_file_remain_distinct() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;
    let obs = j
        .observe("g1", "message", "m-zero", br#"{"text":"zero-size"}"#)?
        .unwrap();
    let empty_hash = sha256_hex(b"");

    // 1. Unknown digest and unknown size.
    let unknown_id = j.declare_missing_object(&obs, "slot:unknown", None, "unknown length")?;
    let unknown = j.object_obligation(&obs, "slot:unknown")?.unwrap();
    assert_eq!(unknown.state, ObjectState::Missing);
    assert_eq!(unknown.object_sha256, None);
    assert_eq!(unknown.expected_byte_len, None);
    assert_eq!(unknown.measured_byte_len, None);

    // 2. Asserted zero size (missing, unmeasured).
    let asserted_id = j.declare_missing_object_with_len(
        &obs,
        "slot:asserted_zero",
        None,
        Some(0),
        "asserted empty",
    )?;
    let asserted = j.object_obligation(&obs, "slot:asserted_zero")?.unwrap();
    assert_eq!(asserted.state, ObjectState::Missing);
    assert_eq!(asserted.expected_byte_len, Some(0));
    assert_eq!(asserted.measured_byte_len, None);

    // 3. Measured empty 0-byte staged file.
    let measured = j.stage_object(&obs, "slot:measured_empty", b"")?;
    assert_eq!(measured.byte_len, 0);
    assert_eq!(measured.object_sha256, empty_hash);
    let measured_obl = j.object_obligation(&obs, "slot:measured_empty")?.unwrap();
    assert_eq!(measured_obl.state, ObjectState::Staged);
    assert_eq!(measured_obl.expected_byte_len, None);
    assert_eq!(measured_obl.measured_byte_len, Some(0));

    // Verify raw SQLite storage distinguishes NULL vs. 0 directly.
    let raw = Connection::open(j.db_path())?;
    let (u_exp, u_meas): (Option<i64>, Option<i64>) = raw.query_row(
        "SELECT expected_byte_len, byte_len FROM object_obligations WHERE obligation_id = ?1",
        params![unknown_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((u_exp, u_meas), (None, None));
    let (a_exp, a_meas): (Option<i64>, Option<i64>) = raw.query_row(
        "SELECT expected_byte_len, byte_len FROM object_obligations WHERE obligation_id = ?1",
        params![asserted_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((a_exp, a_meas), (Some(0), None));
    let (m_exp, m_meas): (Option<i64>, Option<i64>) = raw.query_row(
        "SELECT expected_byte_len, byte_len FROM object_obligations WHERE obligation_id = ?1",
        params![measured.obligation_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!((m_exp, m_meas), (None, Some(0)));

    // Asserted-zero gap rejects non-empty bytes and closes only on a true 0-byte file.
    assert!(j.stage_object(&obs, "slot:asserted_zero", b"x").is_err());
    let closed = j.stage_object(&obs, "slot:asserted_zero", b"")?;
    assert_eq!(closed.obligation_id, asserted_id);
    let closed_obl = j.object_obligation(&obs, "slot:asserted_zero")?.unwrap();
    assert_eq!(closed_obl.state, ObjectState::Staged);
    assert_eq!(closed_obl.expected_byte_len, Some(0));
    assert_eq!(closed_obl.measured_byte_len, Some(0));

    // Acknowledging the measured 0-byte object succeeds while the missing unknown-size slot fails.
    j.ack("dest", "inc-1", std::slice::from_ref(&obs))?;
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        &[measured.obligation_id, closed.obligation_id],
    )?;
    assert!(j
        .ack_objects("dest", "inc-1", ReceiptClass::ObjectVerified, &[unknown_id],)
        .is_err());

    let audit = j.audit()?;
    assert!(audit.verified_staged_objects >= 1);
    assert!(audit.issues.is_empty(), "audit issues: {:?}", audit.issues);
    Ok(())
}

#[test]
fn oi11_wrong_subject_unproven_classes_and_missing_object_receipts_fail_without_mutation(
) -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    let f1 = j.observe("g1", "message", "m1", b"fact-one")?.unwrap();
    let f2 = j.observe("g1", "message", "m2", b"fact-two")?.unwrap();
    let staged = j.stage_object(&f1, "slot:staged", b"real-staged-bytes")?;
    let missing_id = j.declare_missing_object(&f1, "slot:missing", None, "never arrived")?;

    // Wrong subject and unproven higher receipt classes cannot acknowledge facts or mutate queues.
    for bad_class in [
        ReceiptClass::ObjectVerified,
        ReceiptClass::BackupCovered,
        ReceiptClass::RestoreVerified,
    ] {
        assert!(j
            .ack_with_class("dest", "inc-1", bad_class, std::slice::from_ref(&f1))
            .is_err());
        assert_eq!(j.diagnostics()?.pending_items, 2);
        assert_eq!(j.diagnostics()?.active_destination, None);
        assert!(j.compact(bad_class).is_err());
    }

    // Valid exact fact ACK closes only f1.
    j.ack("dest", "inc-1", std::slice::from_ref(&f1))?;
    assert_eq!(j.pending(10)?.len(), 1);
    assert_eq!(j.pending(10)?[0].uid, f2);

    // Wrong subject / unproven classes cannot compact facts.
    for bad_class in [
        ReceiptClass::ObjectVerified,
        ReceiptClass::BackupCovered,
        ReceiptClass::RestoreVerified,
    ] {
        assert!(j.compact(bad_class).is_err());
    }
    assert!(j.observation(&f1)?.unwrap().retained);

    // Wrong subject and unproven higher receipt classes cannot acknowledge objects.
    for bad_class in [
        ReceiptClass::FactReceived,
        ReceiptClass::BackupCovered,
        ReceiptClass::RestoreVerified,
    ] {
        assert!(j
            .ack_objects(
                "dest",
                "inc-1",
                bad_class,
                std::slice::from_ref(&staged.obligation_id),
            )
            .is_err());
        assert_eq!(j.pending_objects(10)?.len(), 1);
    }

    // Verification of a missing-only obligation fails; mixed batch fails atomically without mutating staged.
    assert!(j
        .ack_objects(
            "dest",
            "inc-1",
            ReceiptClass::ObjectVerified,
            std::slice::from_ref(&missing_id),
        )
        .is_err());
    assert!(j
        .ack_objects(
            "dest",
            "inc-1",
            ReceiptClass::ObjectVerified,
            &[staged.obligation_id.clone(), missing_id.clone()],
        )
        .is_err());
    assert_eq!(j.pending_objects(10)?.len(), 1);

    // Verify staged object cleanly.
    let staged_path = j.dir().join("staged").join(&staged.object_sha256);
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&staged.obligation_id),
    )?;
    assert!(j.pending_objects(10)?.is_empty());

    // Wrong subject / unproven classes cannot trigger staged reclamation.
    for bad_class in [
        ReceiptClass::FactReceived,
        ReceiptClass::BackupCovered,
        ReceiptClass::RestoreVerified,
    ] {
        assert!(j.reclaim_staged_objects(bad_class, 0, i64::MAX).is_err());
    }

    // No automatic reclamation happened during ack / ack_objects / compact: file remains on disk.
    j.compact(ReceiptClass::FactReceived)?;
    assert!(staged_path.exists());
    assert_eq!(
        j.object_obligation(&f1, "slot:staged")?.unwrap().state,
        ObjectState::Staged
    );
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn storage_constraints_and_audit_reject_direct_sql_subject_and_missing_tampering() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    let obs = j.observe("g1", "message", "m1", b"body")?.unwrap();
    j.ack("dest", "inc-1", std::slice::from_ref(&obs))?;
    let staged = j.stage_object(&obs, "slot:staged", b"bytes")?;
    let missing_id =
        j.declare_missing_object(&obs, "slot:missing", Some(&staged.object_sha256), "absent")?;

    let raw = Connection::open(j.db_path())?;
    raw.execute_batch("PRAGMA foreign_keys = ON;")?;

    // Subject CHECK constraints reject cross-subject and unproven receipt classes at the DB layer.
    for forbidden in ["object_verified", "backup_covered", "restore_verified"] {
        assert!(raw
            .execute(
                "INSERT INTO receipts (destination, incarnation, observation_uid, receipt_class, acked_at_ms)
                 VALUES ('dest', 'inc-1', ?1, ?2, 1)",
                params![obs, forbidden],
            )
            .is_err());
    }
    for forbidden in ["fact_received", "backup_covered", "restore_verified"] {
        assert!(raw
            .execute(
                "INSERT INTO object_receipts (destination, incarnation, obligation_id, receipt_class, acked_at_ms)
                 VALUES ('dest', 'inc-1', ?1, ?2, 1)",
                params![staged.obligation_id, forbidden],
            )
            .is_err());
    }

    // Trigger rejects object receipt on a missing obligation directly in SQL.
    assert!(raw
        .execute(
            "INSERT INTO object_receipts (destination, incarnation, obligation_id, receipt_class, acked_at_ms)
             VALUES ('dest', 'inc-1', ?1, 'object_verified', 1)",
            params![missing_id],
        )
        .is_err());

    // UNIQUE(observation_uid, slot) blocks duplicate gaps directly in SQL.
    assert!(raw
        .execute(
            "INSERT INTO object_obligations (
                obligation_id, observation_uid, slot, object_sha256, expected_byte_len,
                byte_len, state, reason, created_at_ms, updated_at_ms
             ) VALUES ('dup_oid', ?1, 'slot:missing', NULL, NULL, NULL, 'missing', 'dup', 1, 1)",
            params![obs],
        )
        .is_err());

    // Missing row cannot store byte_len = 0 (unknown size != zero).
    assert!(raw
        .execute(
            "INSERT INTO object_obligations (
                obligation_id, observation_uid, slot, object_sha256, expected_byte_len,
                byte_len, state, reason, created_at_ms, updated_at_ms
             ) VALUES ('zero_missing', ?1, 'slot:badzero', NULL, NULL, 0, 'missing', 'bad', 1, 1)",
            params![obs],
        )
        .is_err());

    // Transition guard blocks regressing staged -> missing or overwriting expected digest.
    assert!(raw
        .execute(
            "UPDATE object_obligations SET state = 'missing', byte_len = NULL WHERE obligation_id = ?1",
            params![staged.obligation_id],
        )
        .is_err());
    let other_hash = sha256_hex(b"other");
    assert!(raw
        .execute(
            "UPDATE object_obligations SET object_sha256 = ?1 WHERE obligation_id = ?2",
            params![other_hash, missing_id],
        )
        .is_err());

    assert!(j.audit()?.issues.is_empty());

    assert!(raw
        .execute(
            "UPDATE object_obligations SET slot='moved' WHERE obligation_id=?1",
            [&missing_id]
        )
        .is_err());
    let remove_event = "DELETE FROM object_obligation_events WHERE obligation_id=?1";
    assert!(raw.execute(remove_event, [&missing_id]).is_err());
    raw.execute("DROP TRIGGER obligation_event_delete", [])?;
    raw.execute(remove_event, [&missing_id])?;
    assert!(j.audit()?.issues.iter().any(|i| i.contains("latest event")));

    // If an external writer bypasses the trigger by dropping it, audit() detects the invalid
    // receipt against the missing obligation AND Journal::open refuses the tampered DB.
    raw.execute("DROP TRIGGER object_receipt_guard", [])?;
    raw.execute(
        "INSERT INTO object_receipts (destination, incarnation, obligation_id, receipt_class, acked_at_ms)
         VALUES ('dest', 'inc-1', ?1, 'object_verified', 1)",
        params![missing_id],
    )?;
    let audit = j.audit()?;
    assert!(
        audit
            .issues
            .iter()
            .any(|i| i.contains("missing or unstaged")),
        "expected audit to flag missing-obligation receipt, got: {:?}",
        audit.issues
    );
    drop((raw, j));
    assert!(Journal::open(tmp.path(), "acct-1", "prod-1").is_err());
    Ok(())
}

#[test]
fn oi12_old_incarnation_cannot_acknowledge_or_reclaim_new_incarnation_obligations() -> Result<()> {
    let tmp = TempDir::new()?;
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1")?;

    let f1 = j.observe("g1", "message", "m1", b"one")?.unwrap();
    let f2 = j.observe("g1", "message", "m2", b"two")?.unwrap();
    let obj1 = j.stage_object(&f1, "slot:0", b"payload-1")?;
    let obj2 = j.stage_object(&f2, "slot:0", b"payload-2")?;

    // Old instance inc-1 acknowledges f1 and obj1.
    j.ack("dest", "inc-1", std::slice::from_ref(&f1))?;
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obj1.obligation_id),
    )?;
    assert_eq!(j.pending_objects(10)?.len(), 1);

    // Destination is restored as a fresh incarnation inc-2 containing only f1 (no objects yet).
    j.reconcile_destination("dest", "inc-2", std::slice::from_ref(&f1))?;

    // Old instance inc-1 cannot acknowledge facts, acknowledge objects, or trigger compaction.
    assert!(j.ack("dest", "inc-1", std::slice::from_ref(&f2)).is_err());
    assert!(j
        .ack_with_class(
            "dest",
            "inc-1",
            ReceiptClass::FactReceived,
            std::slice::from_ref(&f2),
        )
        .is_err());
    assert!(j
        .ack_objects(
            "dest",
            "inc-1",
            ReceiptClass::ObjectVerified,
            std::slice::from_ref(&obj2.obligation_id),
        )
        .is_err());
    assert!(j
        .compact_for("dest", "inc-1", ReceiptClass::FactReceived)
        .is_err());

    // Old inc-1 receipts do NOT satisfy inc-2's object obligations or allow reclaiming obj1.
    assert_eq!(j.pending(10)?.len(), 1);
    assert_eq!(j.pending(10)?[0].uid, f2);
    assert_eq!(j.pending_objects(10)?.len(), 2);
    let reclaim = j.reclaim_staged_objects(ReceiptClass::ObjectVerified, 0, i64::MAX)?;
    assert_eq!(reclaim.reclaimed_obligations, 0);
    assert_eq!(reclaim.removed_files, 0);
    assert!(j.read_staged_object(&obj1.object_sha256).is_ok());

    // Active incarnation inc-2 can complete f2, obj1, and obj2.
    j.ack("dest", "inc-2", std::slice::from_ref(&f2))?;
    j.ack_objects(
        "dest",
        "inc-2",
        ReceiptClass::ObjectVerified,
        &[obj1.obligation_id.clone(), obj2.obligation_id.clone()],
    )?;
    assert!(j.pending(10)?.is_empty());
    assert!(j.pending_objects(10)?.is_empty());
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[test]
fn journal_format_v4_refuses_legacy_v3_without_modification() -> Result<()> {
    assert_eq!(JOURNAL_FORMAT_VERSION, 4);
    let tmp = TempDir::new()?;
    {
        let _j = Journal::open(tmp.path(), "acct-1", "prod-1")?;
    }
    let db_path = tmp.path().join("journal.db");
    {
        let conn = Connection::open(&db_path)?;
        conn.execute(
            "UPDATE journal_metadata SET format_version = 3 WHERE singleton = 1",
            [],
        )?;
        // Flush WAL into main DB file so exact byte comparison checks the full file.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    let before = fs::read(&db_path)?;
    let err = Journal::open(tmp.path(), "acct-1", "prod-1")
        .err()
        .expect("v4 journal must refuse v3 format");
    let msg = err.to_string();
    assert!(
        msg.contains("v3") && msg.contains("v4"),
        "expected format version mismatch error, got: {msg}"
    );
    assert_eq!(fs::read(&db_path)?, before);
    Ok(())
}
