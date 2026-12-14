//! Unit and regression tests for the V2 producer journal (R08-R11, R19 and core contract).

use std::collections::{BTreeMap, HashMap};
use std::fs;

use tempfile::TempDir;

use super::*;
use crate::journal::schema::sha256_hex;

/// Minimal in-memory destination archive mock verifying idempotent retry and conflict rejection.
#[derive(Default)]
struct MockArchive {
    accepted: HashMap<String, (String, Vec<u8>, String, i64)>, // uid -> (sha256, payload, record_uid, record_seq)
}

impl MockArchive {
    fn append(&mut self, items: &[Item]) -> anyhow::Result<Vec<String>> {
        let mut accepted_ids = Vec::with_capacity(items.len());
        for item in items {
            let sha = sha256_hex(&item.payload);
            anyhow::ensure!(sha == item.payload_sha256, "corrupt payload digest on wire");
            if let Some((existing_sha, _, _, _)) = self.accepted.get(&item.uid) {
                anyhow::ensure!(
                    existing_sha == &sha,
                    "conflict: same uid {} with different payload bytes",
                    item.uid
                );
            } else {
                self.accepted.insert(
                    item.uid.clone(),
                    (
                        sha,
                        item.payload.clone(),
                        item.record_uid.clone(),
                        item.record_seq,
                    ),
                );
            }
            accepted_ids.push(item.uid.clone());
        }
        Ok(accepted_ids)
    }

    fn canonical_facts(&self) -> BTreeMap<(String, i64), String> {
        self.accepted
            .values()
            .map(|(sha, _, record_uid, record_seq)| {
                ((record_uid.clone(), *record_seq), sha.clone())
            })
            .collect()
    }
}

#[test]
fn open_validates_format_and_bindings_without_modifying_refused_files() {
    let tmp = TempDir::new().unwrap();

    // 1. Refuse unknown non-SQLite journal.db without modifying a single byte.
    let foreign_dir = tmp.path().join("foreign");
    fs::create_dir_all(&foreign_dir).unwrap();
    let foreign_db = foreign_dir.join("journal.db");
    let sentinel = b"not-a-sqlite-journal-file-sentinel";
    fs::write(&foreign_db, sentinel).unwrap();

    let err = Journal::open(&foreign_dir, "acct-1", "prod-1")
        .err()
        .expect("must refuse unknown journal.db");
    assert!(
        err.to_string().contains("unreadable")
            || err.to_string().contains("unrecognized")
            || err.to_string().contains("failed to open"),
        "unexpected error: {err:#}"
    );
    assert_eq!(fs::read(&foreign_db).unwrap(), sentinel);

    // 2. Refuse partial SQLite DB (missing tables) without modifying it.
    let partial_dir = tmp.path().join("partial");
    fs::create_dir_all(&partial_dir).unwrap();
    let partial_db = partial_dir.join("journal.db");
    {
        let conn = rusqlite::Connection::open(&partial_db).unwrap();
        conn.execute("CREATE TABLE stray(id INTEGER PRIMARY KEY)", [])
            .unwrap();
    }
    let before = fs::read(&partial_db).unwrap();
    assert!(Journal::open(&partial_dir, "acct-1", "prod-1").is_err());
    assert_eq!(fs::read(&partial_db).unwrap(), before);

    // 3. Refuse orphaned WAL sidecar without journal.db.
    let orphan_dir = tmp.path().join("orphan");
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("journal.db-wal"), b"orphan").unwrap();
    let err = Journal::open(&orphan_dir, "acct-1", "prod-1")
        .err()
        .expect("must refuse orphaned sidecar");
    assert!(err.to_string().contains("orphaned sidecar"));

    // 4. Account and producer binding enforcement.
    let ok_dir = tmp.path().join("valid");
    {
        let mut j = Journal::open(&ok_dir, "acct-alpha", "mac-collector").unwrap();
        assert!(j.observe("g1", "messages", "1", b"hi").unwrap().is_some());
    }
    assert!(Journal::open(&ok_dir, "acct-beta", "mac-collector").is_err());
    assert!(Journal::open(&ok_dir, "acct-alpha", "other-collector").is_err());
    let j = Journal::open(&ok_dir, "acct-alpha", "mac-collector").unwrap();
    assert_eq!(j.pending(10).unwrap().len(), 1);
}

#[test]
fn observe_transitions_recurrence_and_item_serde_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();

    // R02-style recurrence: A -> unchanged A -> B -> A yields 3 observations, 2 reusable payloads.
    let id1 = j
        .observe("g1", "contacts", "u1", b"Alice")
        .unwrap()
        .unwrap();
    assert_eq!(j.observe("g1", "contacts", "u1", b"Alice").unwrap(), None);
    assert_eq!(j.observe("g1", "contacts", "u1", b"Alice").unwrap(), None);
    let id2 = j
        .observe("g1", "contacts", "u1", b"Alicia")
        .unwrap()
        .unwrap();
    let id3 = j
        .observe("g1", "contacts", "u1", b"Alice")
        .unwrap()
        .unwrap();

    assert_ne!(id1, id2);
    assert_ne!(id2, id3);
    assert_ne!(id1, id3);
    assert_eq!(j.observation_count().unwrap(), 3);
    assert_eq!(j.payload_count().unwrap(), 2);

    assert!(j.pending(0).unwrap().is_empty());
    let first_two = j.pending(2).unwrap();
    assert_eq!(first_two.len(), 2);
    assert_eq!(first_two[0].uid, id1);
    assert_eq!(first_two[1].uid, id2);

    let items = j.pending(10).unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].producer_seq, 1);
    assert_eq!(items[0].record_seq, 1);
    assert_eq!(items[0].prior_uid, None);
    assert_eq!(items[0].payload, b"Alice");

    assert_eq!(items[1].producer_seq, 2);
    assert_eq!(items[1].record_seq, 2);
    assert_eq!(items[1].prior_uid.as_deref(), Some(id1.as_str()));
    assert_eq!(items[1].payload, b"Alicia");

    assert_eq!(items[2].producer_seq, 3);
    assert_eq!(items[2].record_seq, 3);
    assert_eq!(items[2].prior_uid.as_deref(), Some(id2.as_str()));
    assert_eq!(items[2].payload, b"Alice");
    assert_eq!(items[0].record_uid, items[2].record_uid);

    // Verify Item serde round-trip.
    let json = serde_json::to_string(&items[2]).unwrap();
    let decoded: Item = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, items[2]);
}

#[test]
fn exact_ack_preserves_gaps_is_idempotent_and_rejects_unknown_ids_atomically() {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();

    let mut ids = Vec::new();
    for i in 1..=5 {
        let uid = j
            .observe(
                "g1",
                "messages",
                &format!("m{i}"),
                format!("msg-{i}").as_bytes(),
            )
            .unwrap()
            .unwrap();
        ids.push(uid);
    }

    // Unknown UID in ack must fail atomically without acknowledging valid IDs in the same slice.
    assert!(j
        .ack(
            "linux-host",
            "inc-1",
            &[ids[0].clone(), "obs_nonexistent".to_string()]
        )
        .is_err());
    assert_eq!(j.pending(10).unwrap().len(), 5);

    // Exact out-of-order receipt: accept [1, 2, 4] leaving 3 as an explicit gap and 5 trailing.
    j.ack(
        "linux-host",
        "inc-1",
        &[ids[0].clone(), ids[1].clone(), ids[3].clone()],
    )
    .unwrap();

    // Idempotent duplicate ack succeeds with no side effects.
    j.ack("linux-host", "inc-1", &[ids[0].clone(), ids[3].clone()])
        .unwrap();

    let remaining: Vec<String> = j.pending(10).unwrap().into_iter().map(|i| i.uid).collect();
    assert_eq!(remaining, vec![ids[2].clone(), ids[4].clone()]);

    let status = j.destination_status("linux-host").unwrap().unwrap();
    assert_eq!(status.acked_count, 3);
    assert_eq!(status.contiguous_watermark_seq, 2);
    assert_eq!(status.highest_acked_seq, Some(4));
    assert_eq!(status.pending_gaps.len(), 1);
    assert_eq!(status.pending_gaps[0].uid, ids[2]);
    assert_eq!(status.pending_gaps[0].producer_seq, 3);
    assert_eq!(status.trailing_pending_count, 1);

    // Close the gap and trailing item.
    j.ack("linux-host", "inc-1", &[ids[2].clone(), ids[4].clone()])
        .unwrap();
    assert!(j.pending(10).unwrap().is_empty());
    let status = j.destination_status("linux-host").unwrap().unwrap();
    assert_eq!(status.contiguous_watermark_seq, 5);
    assert!(status.pending_gaps.is_empty());
    assert_eq!(status.trailing_pending_count, 0);
}

#[test]
fn r08_same_name_500_row_replacement_produces_1000_observations_and_generation_transition() {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();

    let make_batch = |tag: &str| -> Vec<SourceRecordInput> {
        (1..=500)
            .map(|i| SourceRecordInput {
                local_key: format!("{i:04}"),
                payload: format!("{tag}-message-{i}").into_bytes(),
            })
            .collect()
    };

    // Initial 500-row scan in gen-1.
    let first = j
        .ingest_inventory(&InventoryScan {
            source_namespace: "chat-db".into(),
            generation: "gen-1".into(),
            schema_version: "v1".into(),
            relation: "messages".into(),
            range_start: "0001".into(),
            range_end: "0500".into(),
            cursor_value: Some("0500".into()),
            coverage_state: CoverageState::Complete,
            policy_version: "p1".into(),
            diagnostics: None,
            detect_replacement: true,
            records: make_batch("dbA"),
        })
        .unwrap();
    assert_eq!(first.effective_generation, "gen-1");
    assert!(!first.generation_branched);
    assert_eq!(first.mutated_count, 500);
    assert!(first.cursor_advanced);
    assert_eq!(
        j.extraction_cursor("gen-1", "messages").unwrap().as_deref(),
        Some("0500")
    );

    // Same-name 500-row replacement with identical keys 0001..=0500 and identical row count 500.
    let second = j
        .ingest_inventory(&InventoryScan {
            source_namespace: "chat-db".into(),
            generation: "gen-1".into(),
            schema_version: "v1".into(),
            relation: "messages".into(),
            range_start: "0001".into(),
            range_end: "0500".into(),
            cursor_value: Some("0500".into()),
            coverage_state: CoverageState::Complete,
            policy_version: "p1".into(),
            diagnostics: None,
            detect_replacement: true,
            records: make_batch("dbB"),
        })
        .unwrap();

    assert!(second.generation_branched);
    assert_eq!(second.effective_generation, "gen-1#2");
    assert_eq!(
        second.continuity_reason,
        Some(ContinuityReason::Replacement)
    );
    assert_eq!(second.mutated_count, 500);

    // Total 1,000 distinct observations, both generations' 500 heads preserved, zero missing range.
    assert_eq!(j.observation_count().unwrap(), 1_000);
    assert_eq!(j.pending(2_000).unwrap().len(), 1_000);
    assert_eq!(j.record_head_count(Some("gen-1")).unwrap(), 500);
    assert_eq!(j.record_head_count(Some("gen-1#2")).unwrap(), 500);

    let gens = j.generations().unwrap();
    assert_eq!(gens.len(), 2);
    assert_eq!(gens[1].predecessor.as_deref(), Some("gen-1"));
    assert!(gens[1].provisional);

    // Failed range must NOT advance cursor and must record explicit failed coverage.
    let failed = j
        .ingest_inventory(&InventoryScan {
            source_namespace: "chat-db".into(),
            generation: "gen-1#2".into(),
            schema_version: "v1".into(),
            relation: "messages".into(),
            range_start: "0501".into(),
            range_end: "0600".into(),
            cursor_value: Some("0600".into()),
            coverage_state: CoverageState::Failed,
            policy_version: "p1".into(),
            diagnostics: Some("read error at page 42".into()),
            detect_replacement: false,
            records: Vec::new(),
        })
        .unwrap();
    assert!(!failed.cursor_advanced);
    assert_eq!(
        j.extraction_cursor("gen-1#2", "messages")
            .unwrap()
            .as_deref(),
        Some("0500")
    );
    assert_eq!(j.diagnostics().unwrap().incomplete_coverage_ranges, 1);
}

#[test]
fn capture_policy_excludes_blocked_scope_before_persisting_payloads() {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
    j.set_capture_policy(CapturePolicy {
        excluded_relations: vec!["private_notes".into()],
    })
    .unwrap();

    assert_eq!(
        j.observe("g1", "private_notes", "1", b"secret").unwrap(),
        None
    );
    assert_eq!(j.observation_count().unwrap(), 0);
    assert_eq!(j.payload_count().unwrap(), 0);
    assert_eq!(j.record_head_count(None).unwrap(), 0);

    let outcome = j
        .ingest_inventory(&InventoryScan {
            source_namespace: "local".into(),
            generation: "g1".into(),
            schema_version: "v1".into(),
            relation: "private_notes".into(),
            range_start: "1".into(),
            range_end: "2".into(),
            cursor_value: Some("2".into()),
            coverage_state: CoverageState::Complete,
            policy_version: "p1".into(),
            diagnostics: None,
            detect_replacement: false,
            records: vec![
                SourceRecordInput {
                    local_key: "1".into(),
                    payload: b"secret-1".to_vec(),
                },
                SourceRecordInput {
                    local_key: "2".into(),
                    payload: b"secret-2".to_vec(),
                },
            ],
        })
        .unwrap();
    assert_eq!(outcome.coverage_state, CoverageState::Excluded);
    assert_eq!(outcome.excluded_count, 2);
    assert_eq!(outcome.mutated_count, 0);
    assert!(!outcome.cursor_advanced);
    assert_eq!(j.payload_count().unwrap(), 0);
}

#[test]
fn r09_drain_then_scan_unchanged_source_twice_produces_zero_requeues() {
    let tmp = TempDir::new().unwrap();
    let rows: Vec<SourceRecordInput> = (1..=200)
        .map(|i| SourceRecordInput {
            local_key: format!("k{i:03}"),
            payload: format!("stable-payload-{i}").into_bytes(),
        })
        .collect();

    let scan_spec = |records: Vec<SourceRecordInput>| InventoryScan {
        source_namespace: "src".into(),
        generation: "g1".into(),
        schema_version: "v1".into(),
        relation: "messages".into(),
        range_start: "k001".into(),
        range_end: "k200".into(),
        cursor_value: Some("k200".into()),
        coverage_state: CoverageState::Complete,
        policy_version: "p1".into(),
        diagnostics: None,
        detect_replacement: true,
        records,
    };

    {
        let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
        let initial = j.ingest_inventory(&scan_spec(rows.clone())).unwrap();
        assert_eq!(initial.mutated_count, 200);

        // Drain delivery queue completely and compact payloads while retaining heads.
        let pending_ids: Vec<String> = j.pending(500).unwrap().into_iter().map(|i| i.uid).collect();
        assert_eq!(pending_ids.len(), 200);
        j.ack("dest-1", "inc-1", &pending_ids).unwrap();
        let report = j.compact(ReceiptClass::FactReceived).unwrap();
        assert_eq!(report.compacted_observations, 200);
        assert_eq!(report.removed_payloads, 200);
        assert_eq!(report.retained_heads, 200);
        assert!(j.pending(500).unwrap().is_empty());
        assert_eq!(j.payload_count().unwrap(), 0);

        // Scan unchanged source first time after drain.
        let rescan1 = j.ingest_inventory(&scan_spec(rows.clone())).unwrap();
        assert_eq!(rescan1.mutated_count, 0);
        assert_eq!(rescan1.unchanged_count, 200);
        assert!(!rescan1.generation_branched);
        assert!(j.pending(500).unwrap().is_empty());

        // Scan unchanged source second time.
        let rescan2 = j.ingest_inventory(&scan_spec(rows.clone())).unwrap();
        assert_eq!(rescan2.mutated_count, 0);
        assert_eq!(rescan2.unchanged_count, 200);
        assert!(j.pending(500).unwrap().is_empty());
    }

    // Reopen after restart and confirm heads are still retained.
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
    assert_eq!(
        j.observe_source("src", "v1", "g1", "messages", "k042", b"stable-payload-42")
            .unwrap(),
        None
    );
    assert!(j.pending(10).unwrap().is_empty());

    // Genuine mutation on one record mints exactly 1 transition linked to its prior head.
    let prior = j
        .record_head("g1", "messages", "k042")
        .unwrap()
        .unwrap()
        .last_observation_uid;
    let new_uid = j
        .observe_source("src", "v1", "g1", "messages", "k042", b"edited-payload-42")
        .unwrap()
        .unwrap();
    let pending = j.pending(10).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].uid, new_uid);
    assert_eq!(pending[0].prior_uid.as_deref(), Some(prior.as_str()));
    assert_eq!(pending[0].record_seq, 2);
}

#[test]
fn r10_crash_before_ack_recovers_on_restart_with_idempotent_retry() {
    let tmp = TempDir::new().unwrap();
    let mut archive = MockArchive::default();

    let (id1, id2);
    {
        let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
        id1 = j.observe("g1", "messages", "1", b"one").unwrap().unwrap();
        id2 = j.observe("g1", "messages", "2", b"two").unwrap().unwrap();

        // Claim batch in short transaction, deliver to destination, then simulate crash before ack!
        let lease = j.claim_batch_at(10, 5_000, 1_000).unwrap();
        assert_eq!(lease.items.len(), 2);
        assert_eq!(lease.items[0].attempts, 1);

        // Destination durably commits, but ACK response is lost and producer restarts.
        let accepted = archive.append(&lease.items).unwrap();
        assert_eq!(accepted, vec![id1.clone(), id2.clone()]);
        // drop(j) without calling ack!
    }

    // Restart without any new source input.
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
    let pending = j.pending(10).unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].uid, id1);
    assert_eq!(pending[1].uid, id2);

    // Before lease expiry, another concurrent worker cannot double-claim the same batch.
    assert!(j.claim_batch_at(10, 5_000, 3_000).unwrap().items.is_empty());

    // After lease expiry, worker re-claims exact same immutable UIDs and retries idempotently.
    let retry_lease = j.claim_batch_at(10, 5_000, 6_500).unwrap();
    assert_eq!(retry_lease.items.len(), 2);
    assert_eq!(retry_lease.items[0].uid, id1);
    assert_eq!(retry_lease.items[0].attempts, 2);
    assert_eq!(retry_lease.items[1].uid, id2);

    let accepted = archive.append(&retry_lease.items).unwrap();
    assert_eq!(archive.accepted.len(), 2); // No double application.
    j.ack("archive-1", "inc-1", &accepted).unwrap();

    // Restart again: acknowledged items stay drained.
    drop(j);
    let j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
    assert!(j.pending(10).unwrap().is_empty());
}

#[test]
fn r11_space_budget_invalid_item_disconnect_and_independent_media_progress() {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();

    // 1. Space budget with protected metadata reserve.
    j.set_space_budget(SpaceBudget {
        max_fact_bytes: 256,
        max_object_bytes: 128,
        metadata_reserve_bytes: 128, // Effective fact payload limit = 128 bytes.
    })
    .unwrap();

    let id1 = j
        .observe("g1", "messages", "1", &[b'a'; 60])
        .unwrap()
        .unwrap();
    let id2 = j
        .observe("g1", "messages", "2", &[b'b'; 60])
        .unwrap()
        .unwrap();
    // 120 + 20 = 140 > 128 -> rejected before touching metadata reserve.
    let budget_err = j
        .observe("g1", "messages", "3", &[b'c'; 20])
        .expect_err("must enforce effective fact space budget");
    assert!(budget_err.to_string().contains("space budget"));

    // Metadata operations (ack, compact, coverage, diagnostics) STILL work under payload pressure!
    j.ack("dest", "inc-1", &[id1.clone(), id2.clone()]).unwrap();
    let compact = j.compact(ReceiptClass::FactReceived).unwrap();
    assert_eq!(compact.freed_bytes, 120);

    // After freeing space, new observations succeed.
    let id3 = j
        .observe("g1", "messages", "3", &[b'c'; 40])
        .unwrap()
        .unwrap();
    let id4 = j
        .observe("g1", "messages", "4", &[b'd'; 40])
        .unwrap()
        .unwrap();
    let id5 = j
        .observe("g1", "messages", "5", &[b'e'; 40])
        .unwrap()
        .unwrap();

    // 2. Invalid batch item: accept id3 & id5, permanently reject id4 (never deleted!).
    j.ack("dest", "inc-1", &[id3.clone(), id5.clone()]).unwrap();
    j.record_rejection(
        "dest",
        "inc-1",
        &id4,
        "invalid_envelope",
        "unsupported codec v99",
        true,
    )
    .unwrap();

    // Rejected item does not head-of-line block unrelated items.
    assert!(j.pending(10).unwrap().is_empty());
    let rejected = j.rejected_items().unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0].uid, id4);
    assert!(rejected[0].permanent);
    // Still durable in observations and visible as an explicit gap in destination_status!
    assert!(j.observation(&id4).unwrap().unwrap().retained);
    let status = j.destination_status("dest").unwrap().unwrap();
    assert_eq!(status.pending_gaps.len(), 1);
    assert_eq!(status.pending_gaps[0].uid, id4);
    assert!(status.pending_gaps[0].rejected);

    // Explicit requeue restores id4 to pending after fix.
    assert_eq!(j.requeue_rejected(std::slice::from_ref(&id4)).unwrap(), 1);
    assert_eq!(j.pending(10).unwrap().len(), 1);
    j.ack("dest", "inc-1", std::slice::from_ref(&id4)).unwrap();
    j.compact(ReceiptClass::FactReceived).unwrap();

    // 3. Slow/unavailable media & separate object obligations never block facts.
    let id6 = j
        .observe("g1", "messages", "6", b"voice-msg")
        .unwrap()
        .unwrap();
    let id7 = j
        .observe("g1", "messages", "7", b"shared-img")
        .unwrap()
        .unwrap();

    // Stage shared media bytes referenced by two observations (100 bytes <= 128 object budget).
    let media_bytes = vec![0x5Au8; 100];
    let obj1 = j.stage_object(&id6, "slot:0", &media_bytes).unwrap();
    // Deduplicated staged object adds 0 bytes against budget.
    let obj2 = j.stage_object(&id7, "slot:0", &media_bytes).unwrap();
    assert_eq!(obj1.object_sha256, obj2.object_sha256);
    assert_eq!(
        j.read_staged_object(&obj1.object_sha256).unwrap(),
        media_bytes
    );

    // Exceeding object budget pauses bulk media without blocking fact capture!
    assert!(j.stage_object(&id6, "slot:1", &[0x11u8; 64]).is_err());
    let id8 = j
        .observe("g1", "messages", "8", b"plain-text-still-captures")
        .unwrap()
        .unwrap();
    let missing_id = j
        .declare_missing_object(&id6, "slot:1", None, "source attachment purged")
        .unwrap();
    assert!(!missing_id.is_empty());

    // Fact receipt does NOT satisfy object obligations.
    j.ack("dest", "inc-1", &[id6.clone(), id7.clone(), id8.clone()])
        .unwrap();
    assert!(j.pending(10).unwrap().is_empty());
    assert_eq!(j.pending_objects(10).unwrap().len(), 2);

    // Verify only obj1 -> shared file MUST NOT be reclaimed while obj2 is unverified.
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obj1.obligation_id),
    )
    .unwrap();
    let future_ms = schema::now_unix_ms() + 120_000;
    let r1 = j
        .reclaim_staged_objects(ReceiptClass::ObjectVerified, 60_000, future_ms)
        .unwrap();
    assert_eq!(r1.reclaimed_obligations, 0);
    assert_eq!(r1.removed_files, 0);
    assert!(j.read_staged_object(&obj1.object_sha256).is_ok());

    // Verify obj2, but before grace period elapses -> still retained.
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&obj2.obligation_id),
    )
    .unwrap();
    let too_early = j
        .reclaim_staged_objects(ReceiptClass::ObjectVerified, 60_000, schema::now_unix_ms())
        .unwrap();
    assert_eq!(too_early.removed_files, 0);

    // Drop an orphan file in staged/ and reclaim after grace period.
    fs::write(j.dir().join("staged").join("orphan_blob"), b"junk").unwrap();
    let r2 = j
        .reclaim_staged_objects(ReceiptClass::ObjectVerified, 60_000, future_ms)
        .unwrap();
    assert_eq!(r2.reclaimed_obligations, 2);
    assert_eq!(r2.removed_files, 1);
    assert_eq!(r2.removed_orphan_files, 0);
    let orphan = j.dir().join("staged/orphan_blob");
    assert_eq!(fs::read(&orphan).unwrap(), b"junk");
    assert!(!j.audit().unwrap().issues.is_empty());
    fs::remove_file(orphan).unwrap();
    assert!(j.pending_objects(10).unwrap().is_empty());

    let diag = j.diagnostics().unwrap();
    assert_eq!(diag.missing_objects, 1);
    assert_eq!(diag.staged_object_bytes, 0);

    let audit = j.audit().unwrap();
    assert!(audit.sqlite_integrity_ok);
    assert!(audit.foreign_keys_ok);
    assert!(audit.issues.is_empty(), "audit issues: {:?}", audit.issues);
}

#[test]
fn r19_destination_restore_to_older_cut_reoffers_available_and_reports_unrecoverable_gaps() {
    let tmp = TempDir::new().unwrap();
    let mut uids = Vec::new();

    {
        let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
        for i in 1..=10 {
            let uid = j
                .observe(
                    "g1",
                    "messages",
                    &format!("k{i}"),
                    format!("body-{i}").as_bytes(),
                )
                .unwrap()
                .unwrap();
            uids.push(uid);
        }

        // Items 1..=6 are acknowledged and explicitly compacted at FactReceived;
        // 7..=10 are acknowledged afterwards and remain retained locally.
        j.ack("linux-archive", "inc-1", &uids[0..6]).unwrap();
        // Unproven higher receipt classes cannot confirm or compact facts.
        assert!(j
            .ack_with_class(
                "linux-archive",
                "inc-1",
                ReceiptClass::BackupCovered,
                &uids[0..6]
            )
            .is_err());
        assert!(j
            .ack_with_class(
                "linux-archive",
                "inc-1",
                ReceiptClass::RestoreVerified,
                &uids[0..6]
            )
            .is_err());
        assert!(j.compact(ReceiptClass::BackupCovered).is_err());
        assert!(j.compact(ReceiptClass::ObjectVerified).is_err());

        let compact = j.compact(ReceiptClass::FactReceived).unwrap();
        assert_eq!(compact.compacted_observations, 6);
        assert_eq!(compact.retained_heads, 10);

        j.ack("linux-archive", "inc-1", &uids[6..10]).unwrap();
        assert!(j.pending(20).unwrap().is_empty());

        // Destination is restored to an older cut containing only 1..=4 with fresh incarnation inc-2!
        let report = j
            .reconcile_destination("linux-archive", "inc-2", &uids[0..4])
            .unwrap();

        assert!(report.incarnation_changed);
        assert_eq!(report.previous_incarnation.as_deref(), Some("inc-1"));
        assert_eq!(report.new_incarnation, "inc-2");
        assert_eq!(report.already_present_count, 4);
        // Retained copies 7..=10 are automatically re-offered!
        assert_eq!(report.reoffered_uids, uids[6..10].to_vec());
        // Compacted copies 5..=6 missing from inc-2 are reported as unrecoverable gaps!
        let gap_uids: Vec<String> = report
            .unrecoverable_gaps
            .iter()
            .map(|g| g.uid.clone())
            .collect();
        assert_eq!(gap_uids, vec![uids[4].clone(), uids[5].clone()]);
        assert_eq!(report.unrecoverable_gaps[0].producer_seq, 5);
        assert_eq!(report.unrecoverable_gaps[1].producer_seq, 6);
        assert_eq!(report.unrecoverable_gaps[0].previous_incarnation, "inc-1");

        // pending() immediately serves the re-offered retained items 7..=10 with original UIDs!
        let pending_uids: Vec<String> = j.pending(20).unwrap().into_iter().map(|i| i.uid).collect();
        assert_eq!(pending_uids, uids[6..10].to_vec());
    }

    // Restart and confirm unrecoverable gaps and re-offered items persist durably.
    let mut j = Journal::open(tmp.path(), "acct-1", "prod-1").unwrap();
    let gaps = j.unrecoverable_gaps("linux-archive").unwrap();
    assert_eq!(gaps.len(), 2);
    assert_eq!(gaps[0].uid, uids[4]);
    assert_eq!(gaps[1].uid, uids[5]);

    let diag = j.diagnostics().unwrap();
    assert_eq!(diag.unrecoverable_gap_count, 2);
    assert_eq!(diag.pending_items, 4);

    // Deliver and ack the re-offered items 7..=10 on inc-2.
    j.ack("linux-archive", "inc-2", &uids[6..10]).unwrap();
    assert!(j.pending(20).unwrap().is_empty());

    // Unrecoverable gaps 5..=6 remain visible until explicitly resolved by an incarnation that has them.
    let status = j.destination_status("linux-archive").unwrap().unwrap();
    assert_eq!(status.active_incarnation, "inc-2");
    assert_eq!(status.acked_count, 8);
    assert_eq!(status.contiguous_watermark_seq, 4);
    assert_eq!(status.unrecoverable_gaps.len(), 2);
}

#[test]
fn standalone_and_two_stage_modes_converge_to_identical_facts() {
    let tmp = TempDir::new().unwrap();
    let mut local_sink = MockArchive::default();
    let mut remote_sink = MockArchive::default();

    let mut local_journal = Journal::open(&tmp.path().join("local"), "acct-1", "prod-1").unwrap();
    let mut remote_journal = Journal::open(&tmp.path().join("remote"), "acct-1", "prod-1").unwrap();

    // Shared synthetic workload: initial capture, unchanged scan, A -> B -> A edit, generation switch.
    let steps: Vec<(&str, &str, &str, &[u8])> = vec![
        ("g1", "messages", "1", b"hello"),
        ("g1", "messages", "2", b"world"),
        ("g1", "messages", "1", b"hello"), // unchanged
        ("g1", "messages", "1", b"hello-edited"),
        ("g1", "messages", "1", b"hello"), // recurrence A -> B -> A
        ("g2", "messages", "1", b"replacement-row-1"),
        ("g2", "messages", "2", b"replacement-row-2"),
    ];

    for (gen, rel, key, payload) in &steps {
        // Standalone mode: observe and append immediately in-order.
        if local_journal
            .observe(gen, rel, key, payload)
            .unwrap()
            .is_some()
        {
            let items = local_journal.pending(10).unwrap();
            let acked = local_sink.append(&items).unwrap();
            local_journal.ack("local", "inc-local", &acked).unwrap();
        }
        // Two-stage mode: capture into journal while disconnected.
        let _ = remote_journal.observe(gen, rel, key, payload).unwrap();
    }

    // Two-stage delivery with bounded batches, simulated lost ACK on batch 1, and partial ACK.
    let batch1 = remote_journal.claim_batch_at(2, 1_000, 100).unwrap();
    let _lost = remote_sink.append(&batch1.items).unwrap();
    // Simulate lost ACK + lease expiry.
    remote_journal.expire_leases(2_000).unwrap();

    // Drain all batches to remote sink.
    loop {
        let lease = remote_journal.claim_batch_at(2, 5_000, 3_000).unwrap();
        if lease.items.is_empty() {
            break;
        }
        let accepted = remote_sink.append(&lease.items).unwrap();
        // Acknowledge first item, then second item (partial acks).
        for id in accepted {
            remote_journal.ack("linux-host", "inc-1", &[id]).unwrap();
        }
    }

    assert!(remote_journal.pending(10).unwrap().is_empty());
    assert_eq!(local_sink.canonical_facts(), remote_sink.canonical_facts());
    assert_eq!(local_sink.canonical_facts().len(), 6);
}

fn attachment_payload(room: &str, target: &str, slot: &str, hash: &str) -> Vec<u8> {
    serde_json::to_vec(&crate::model::Attachment {
        room: room.into(),
        target: target.into(),
        slot: slot.into(),
        role: "original".into(),
        media_kind: Some("image".into()),
        hash: hash.into(),
    })
    .unwrap()
}

fn staged_dir_entries(journal_dir: &std::path::Path) -> Vec<String> {
    let dir = journal_dir.join("staged");
    if !dir.exists() {
        return Vec::new();
    }
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn stage_attachment_streams_idempotently_and_shares_file_across_independent_obligations() {
    use std::io::Read;

    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(&tmp.path().join("journal"), "acct-1", "prod-1").unwrap();

    // Multi-chunk synthetic payload (> 64 KiB transfer buffer) plus an empty payload.
    let large_bytes: Vec<u8> = (0..(160 * 1024usize))
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let large_hash = sha256_hex(&large_bytes);
    let large_file = tmp.path().join("photo.bin");
    fs::write(&large_file, &large_bytes).unwrap();

    let empty_hash = sha256_hex(b"");
    let empty_file = tmp.path().join("empty.bin");
    fs::write(&empty_file, b"").unwrap();

    let att1 = j
        .observe(
            "g1",
            "attachment",
            "att-1",
            &attachment_payload("room-a", "msg-1", "main", &large_hash),
        )
        .unwrap()
        .unwrap();
    let att2 = j
        .observe(
            "g1",
            "attachment",
            "att-2",
            &attachment_payload("room-a", "msg-2", "main", &large_hash),
        )
        .unwrap()
        .unwrap();
    let att_empty = j
        .observe(
            "g1",
            "attachment",
            "att-empty",
            &attachment_payload("room-a", "msg-3", "empty", &empty_hash),
        )
        .unwrap()
        .unwrap();

    let staged1 = j.stage_attachment(&att1, &large_file).unwrap();
    assert_eq!(staged1.observation_uid, att1);
    assert_eq!(staged1.slot, "main");
    assert_eq!(staged1.object_sha256, large_hash);
    assert_eq!(staged1.byte_len, large_bytes.len() as u64);
    assert_eq!(staged_dir_entries(j.dir()), vec![large_hash.clone()]);

    // Re-staging the same observation + slot + hash is idempotent.
    let staged1_again = j.stage_attachment(&att1, &large_file).unwrap();
    assert_eq!(staged1_again, staged1);
    assert_eq!(j.pending_objects(10).unwrap().len(), 1);

    // Distinct observation with the same content shares the staged file with an independent obligation.
    let staged2 = j.stage_attachment(&att2, &large_file).unwrap();
    assert_ne!(staged2.obligation_id, staged1.obligation_id);
    assert_eq!(staged2.object_sha256, large_hash);
    assert_eq!(staged2.staged_path, staged1.staged_path);
    assert_eq!(j.pending_objects(10).unwrap().len(), 2);
    assert_eq!(
        j.diagnostics().unwrap().staged_object_bytes,
        large_bytes.len() as u64
    );

    // Empty regular file also stages cleanly.
    let staged_empty = j.stage_attachment(&att_empty, &empty_file).unwrap();
    assert_eq!(staged_empty.byte_len, 0);
    assert_eq!(staged_empty.object_sha256, empty_hash);

    // Verify open_staged streams exact content.
    let mut f = j
        .open_staged(&large_hash, large_bytes.len() as u64)
        .unwrap();
    let mut roundtrip = Vec::new();
    f.read_to_end(&mut roundtrip).unwrap();
    assert_eq!(roundtrip, large_bytes);

    // Legacy stage_object is also idempotent for same (obs, slot, hash) and distinct per slot.
    let raw_obs = j
        .observe("g1", "messages", "m-legacy", b"legacy")
        .unwrap()
        .unwrap();
    let s_a = j.stage_object(&raw_obs, "slot:a", b"inline-blob").unwrap();
    let s_a2 = j.stage_object(&raw_obs, "slot:a", b"inline-blob").unwrap();
    let s_b = j.stage_object(&raw_obs, "slot:b", b"inline-blob").unwrap();
    assert_eq!(s_a, s_a2);
    assert_ne!(s_a.obligation_id, s_b.obligation_id);

    // Reclaiming after verifying only staged1 must keep the shared file until staged2 is verified.
    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&staged1.obligation_id),
    )
    .unwrap();
    let future_ms = schema::now_unix_ms() + 120_000;
    let r1 = j
        .reclaim_staged_objects(ReceiptClass::ObjectVerified, 60_000, future_ms)
        .unwrap();
    assert_eq!(r1.removed_files, 0);
    assert!(j.open_staged(&large_hash, large_bytes.len() as u64).is_ok());

    j.ack_objects(
        "dest",
        "inc-1",
        ReceiptClass::ObjectVerified,
        std::slice::from_ref(&staged2.obligation_id),
    )
    .unwrap();
    let r2 = j
        .reclaim_staged_objects(ReceiptClass::ObjectVerified, 60_000, future_ms)
        .unwrap();
    assert_eq!(r2.reclaimed_obligations, 2);
    assert_eq!(r2.removed_files, 1);
    assert!(j
        .open_staged(&large_hash, large_bytes.len() as u64)
        .is_err());

    let audit = j.audit().unwrap();
    assert!(audit.sqlite_integrity_ok);
    assert!(audit.foreign_keys_ok);
    assert!(audit.issues.is_empty(), "audit issues: {:?}", audit.issues);
}

#[test]
fn stage_attachment_rejects_wrong_files_policy_exclusions_and_invalid_observations_without_obligations(
) {
    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(&tmp.path().join("journal"), "acct-1", "prod-1").unwrap();

    let good_bytes = b"synthetic-good-attachment-bytes";
    let good_hash = sha256_hex(good_bytes);
    let good_file = tmp.path().join("good.bin");
    fs::write(&good_file, good_bytes).unwrap();

    let wrong_file = tmp.path().join("wrong.bin");
    fs::write(&wrong_file, b"synthetic-wrong-attachment-bytes").unwrap();

    let att1 = j
        .observe(
            "g1",
            "attachment",
            "att-1",
            &attachment_payload("room-1", "m1", "main", &good_hash),
        )
        .unwrap()
        .unwrap();
    let att2 = j
        .observe(
            "g1",
            "attachment",
            "att-2",
            &attachment_payload("room-1", "m2", "main", &good_hash),
        )
        .unwrap()
        .unwrap();

    // 1. Wrong file digest leaves zero obligations and zero staged/temp files.
    let err = j
        .stage_attachment(&att1, &wrong_file)
        .expect_err("must reject wrong file digest");
    assert!(err.to_string().contains("digest mismatch"));
    assert!(j.pending_objects(10).unwrap().is_empty());
    assert_eq!(j.diagnostics().unwrap().staged_object_bytes, 0);
    assert!(staged_dir_entries(j.dir()).is_empty());

    // 2. Non-regular inputs (missing file, directory, symlink) leave zero obligations.
    assert!(j
        .stage_attachment(&att1, &tmp.path().join("does-not-exist.bin"))
        .is_err());
    let dir_input = tmp.path().join("a-dir");
    fs::create_dir(&dir_input).unwrap();
    assert!(j.stage_attachment(&att1, &dir_input).is_err());

    #[cfg(unix)]
    {
        let link_input = tmp.path().join("good-link.bin");
        std::os::unix::fs::symlink(&good_file, &link_input).unwrap();
        let err = j
            .stage_attachment(&att1, &link_input)
            .expect_err("must reject symlink input");
        assert!(err.to_string().contains("regular file"));
    }
    assert!(j.pending_objects(10).unwrap().is_empty());
    assert!(staged_dir_entries(j.dir()).is_empty());

    // 3. Policy exclusion added after capture blocks staging and leaves zero obligations.
    j.set_capture_policy(CapturePolicy {
        excluded_relations: vec!["attachment".into()],
    })
    .unwrap();
    let err = j
        .stage_attachment(&att1, &good_file)
        .expect_err("must reject policy-excluded attachment");
    assert!(err.to_string().contains("capture policy"));
    assert!(j.pending_objects(10).unwrap().is_empty());
    assert!(staged_dir_entries(j.dir()).is_empty());

    // Restore policy to allow attachment staging again.
    j.set_capture_policy(CapturePolicy::default()).unwrap();

    // 4. Invalid observations: unknown, non-attachment, malformed payload, rejected, compacted.
    assert!(j.stage_attachment("obs_missing", &good_file).is_err());

    let msg_uid = j
        .observe("g1", "message", "m-not-att", b"{\"text\":\"hi\"}")
        .unwrap()
        .unwrap();
    assert!(j.stage_attachment(&msg_uid, &good_file).is_err());

    let bad_json_att = j
        .observe("g1", "attachment", "att-bad-json", b"not-json")
        .unwrap()
        .unwrap();
    assert!(j.stage_attachment(&bad_json_att, &good_file).is_err());

    let bad_claim_att = j
        .observe(
            "g1",
            "attachment",
            "att-bad-claim",
            br#"{"room":"r1","target":"t1","slot":"main","role":"original","hash":"NOT_A_HASH"}"#,
        )
        .unwrap()
        .unwrap();
    assert!(j.stage_attachment(&bad_claim_att, &good_file).is_err());

    let rejected_att = j
        .observe(
            "g1",
            "attachment",
            "att-rejected",
            &attachment_payload("room-1", "m-rej", "main", &good_hash),
        )
        .unwrap()
        .unwrap();
    j.record_rejection("dest", "inc-1", &rejected_att, "bad", "rejected", true)
        .unwrap();
    assert!(j.stage_attachment(&rejected_att, &good_file).is_err());

    let compacted_att = j
        .observe(
            "g1",
            "attachment",
            "att-compacted",
            &attachment_payload("room-1", "m-cmp", "main", &good_hash),
        )
        .unwrap()
        .unwrap();
    j.ack("dest", "inc-1", std::slice::from_ref(&compacted_att))
        .unwrap();
    j.compact(ReceiptClass::FactReceived).unwrap();
    assert!(j.stage_attachment(&compacted_att, &good_file).is_err());

    assert!(j.pending_objects(10).unwrap().is_empty());
    assert!(staged_dir_entries(j.dir()).is_empty());

    // 5. Wrong file MUST still fail even when the claimed hash is already staged by another obs.
    let staged1 = j.stage_attachment(&att1, &good_file).unwrap();
    assert_eq!(j.pending_objects(10).unwrap().len(), 1);
    let err = j
        .stage_attachment(&att2, &wrong_file)
        .expect_err("wrong file must be rejected even if claimed hash is already staged");
    assert!(err.to_string().contains("digest mismatch"));
    assert_eq!(j.pending_objects(10).unwrap().len(), 1);
    assert_eq!(
        j.pending_objects(10).unwrap()[0].obligation_id,
        staged1.obligation_id
    );

    // 6. Object space budget enforcement leaves no obligations and no temp/staged files.
    let mut budget = j.space_budget();
    budget.max_object_bytes = good_bytes.len() as u64 + 10;
    j.set_space_budget(budget).unwrap();

    // Sharing an already-staged hash still succeeds under tight remaining budget.
    let staged2 = j.stage_attachment(&att2, &good_file).unwrap();
    assert_ne!(staged2.obligation_id, staged1.obligation_id);

    let big_bytes = vec![0x42u8; 64];
    let big_hash = sha256_hex(&big_bytes);
    let big_file = tmp.path().join("big.bin");
    fs::write(&big_file, &big_bytes).unwrap();
    let att_big = j
        .observe(
            "g1",
            "attachment",
            "att-big",
            &attachment_payload("room-1", "m-big", "main", &big_hash),
        )
        .unwrap()
        .unwrap();

    let err = j
        .stage_attachment(&att_big, &big_file)
        .expect_err("must enforce max_object_bytes budget");
    assert!(err.to_string().contains("space budget"));
    assert_eq!(j.pending_objects(10).unwrap().len(), 2);
    assert_eq!(staged_dir_entries(j.dir()), vec![good_hash]);
}

#[test]
fn open_staged_validates_hash_format_path_and_length_without_rehashing() {
    use std::io::{Read, Seek, SeekFrom};

    let tmp = TempDir::new().unwrap();
    let mut j = Journal::open(&tmp.path().join("journal"), "acct-1", "prod-1").unwrap();

    let data = b"chunked-staged-media-payload-0123456789abc";
    let hash = sha256_hex(data);
    let input = tmp.path().join("media.bin");
    fs::write(&input, data).unwrap();

    let att = j
        .observe(
            "g1",
            "attachment",
            "att-open",
            &attachment_payload("room-1", "m1", "main", &hash),
        )
        .unwrap()
        .unwrap();
    let staged = j.stage_attachment(&att, &input).unwrap();

    // Valid open and chunked seek/read.
    let mut file = j.open_staged(&hash, staged.byte_len).unwrap();
    file.seek(SeekFrom::Start(8)).unwrap();
    let mut chunk = [0u8; 6];
    file.read_exact(&mut chunk).unwrap();
    assert_eq!(&chunk, b"staged");

    // Hash format checks.
    assert!(j.open_staged("", staged.byte_len).is_err());
    assert!(j.open_staged(&hash[..63], staged.byte_len).is_err());
    assert!(j
        .open_staged(&hash.to_ascii_uppercase(), staged.byte_len)
        .is_err());
    assert!(j.open_staged("../journal.db", 1).is_err());
    assert!(j.open_staged(&"g".repeat(64), staged.byte_len).is_err());

    // Length checks.
    assert!(j.open_staged(&hash, staged.byte_len - 1).is_err());
    assert!(j.open_staged(&hash, staged.byte_len + 1).is_err());

    // Missing hash fails.
    let missing_hash = "0".repeat(64);
    assert!(j.open_staged(&missing_hash, 0).is_err());

    // Directory at staged/<hash> fails.
    let dir_hash = "1".repeat(64);
    fs::create_dir(j.dir().join("staged").join(&dir_hash)).unwrap();
    assert!(j.open_staged(&dir_hash, 0).is_err());

    // Symlink at staged/<hash> fails.
    #[cfg(unix)]
    {
        let link_hash = "2".repeat(64);
        std::os::unix::fs::symlink(&input, j.dir().join("staged").join(&link_hash)).unwrap();
        assert!(j.open_staged(&link_hash, staged.byte_len).is_err());
    }

    // Same-length byte flip still opens via open_staged (no per-chunk full-file hash),
    // while deep audit() detects the digest mismatch.
    let mut tampered = data.to_vec();
    tampered[0] ^= 0xff;
    fs::write(&staged.staged_path, &tampered).unwrap();
    assert!(j.open_staged(&hash, staged.byte_len).is_ok());
    let audit = j.audit().unwrap();
    assert!(!audit.issues.is_empty());
}
