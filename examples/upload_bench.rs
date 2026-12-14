//! Measure active scheduler reads, not bulk setup, CLI startup or transfer speed.
//! Seed historical positions directly in one transaction, using the real schema,
//! triggers and receipts. All positions share one staged byte string.
use anyhow::{ensure, Result};
use rusqlite::{params, Connection};
use std::time::Instant;
use wx_db::journal::{Journal, ReceiptClass};

fn sample(j: &Journal, count: usize, ready: bool) -> Result<()> {
    let mut micros = Vec::new();
    for _ in 0..501 {
        let now = Instant::now();
        let p = j.outbound_plan_at("target", "one", i64::MAX)?;
        let item = j.next_upload_at("target", "one", i64::MAX)?;
        micros.push(now.elapsed().as_secs_f64() * 1e6);
        ensure!(p.ready_object == ready && item.is_some() == ready && !p.pending_facts);
    }
    micros.sort_by(f64::total_cmp);
    println!(
        "retained={count} ready={ready} plan+next_us p50={:.2} p95={:.2}",
        micros[250], micros[475]
    );
    Ok(())
}

fn main() -> Result<()> {
    for count in [1_000, 100_000] {
        let temp = tempfile::tempdir()?;
        let mut j = Journal::open(temp.path(), "test", "producer")?;
        let obs = j.observe("test", "fixture", "one", b"{}")?.unwrap();
        j.ack("target", "one", std::slice::from_ref(&obs))?;
        let seed = j.stage_object(&obs, "first", b"shared")?;
        j.ack_objects(
            "target",
            "one",
            ReceiptClass::ObjectVerified,
            &[seed.obligation_id],
        )?;
        let mut db = Connection::open(j.db_path())?;
        let tx = db.transaction()?;
        tx.execute("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i+1<?1)
            INSERT INTO object_obligations(obligation_id,observation_uid,slot,object_sha256,byte_len,state,created_at_ms,updated_at_ms)
            SELECT 'id-'||i, ?2, 'slot-'||i, ?3, 6, 'staged', i, i FROM seq",params![count,obs,seed.object_sha256])?;
        tx.execute("INSERT INTO object_receipts SELECT 'target','one',obligation_id,'object_verified',1 FROM object_obligations WHERE obligation_id LIKE 'id-%'", [])?;
        tx.commit()?;
        ensure!(
            db.query_row("SELECT count(*) FROM object_obligations", [], |r| r
                .get::<_, usize>(0))?
                == count
        );
        sample(&j, count, false)?;
        j.stage_object(&obs, "last", b"shared")?;
        sample(&j, count, true)?;
        ensure!(j.audit()?.issues.is_empty());
    }
    Ok(())
}
