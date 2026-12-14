use anyhow::Result;
use serde_json::json;
use tokio::io::BufReader;
use wx_db::{delivery, journal::Journal, transfer, Archive, Catalog, Fact};

fn scan(j: &mut Journal, state: &str, key: &str) -> Result<()> {
    let input = json!({"source_namespace":"device","schema_version":"s1","generation":"one",
        "relation":"message","range_start":key,"range_end":key,"policy_version":"fixture",
        "coverage_state":state,"cursor_value":key,"diagnostics":"private operator note",
        "detect_replacement":false,"records":[{"local_key":key,"payload":{
            "room":"r","time":1,"order":1,"sender":"p","text":"fixture"}}]});
    delivery::inventory(j, &serde_json::to_vec(&input)?)?;
    Ok(())
}

async fn round(j: &mut Journal, a: &mut Archive, lose_reply: usize) -> Result<transfer::Progress> {
    let target = a.identity().clone();
    let (client, server) = tokio::io::duplex(4096);
    let (cr, cw) = tokio::io::split(client);
    let (sr, sw) = tokio::io::split(server);
    let mut frames = 0;
    let rx = transfer::receive(target.clone(), BufReader::new(sr), sw, |req| {
        frames += 1;
        let reply = transfer::apply(a, req);
        std::future::ready(if frames == lose_reply {
            Err(anyhow::anyhow!("lost reply"))
        } else {
            reply
        })
    });
    let tx = transfer::send(j, &target, BufReader::new(cr), cw);
    let (sent, received) = tokio::join!(tx, rx);
    if lose_reply > 0 {
        assert!(received.is_err() && sent.is_err())
    } else {
        received?;
    }
    sent
}

#[tokio::test]
async fn ranges_replay_after_lost_ack_and_restore_without_manufacturing_messages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("queue");
    let mut j = Journal::open(&path, "demo", "mac")?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let backup = tmp.path().join("backup");
    a.backup(&backup)?;
    scan(&mut j, "partial", "1")?;
    assert!(round(&mut j, &mut a, 2).await.is_err());
    assert_eq!(a.head()?, 2);
    assert_eq!(a.coverage_revision()?, 2);
    drop(j);
    let mut j = Journal::open(&path, "demo", "mac")?;
    let s = j.diagnostics()?;
    assert_eq!((s.pending_items, s.pending_coverage), (0, 1));
    assert!(delivery::batch(&j)?.is_empty());
    let r = round(&mut j, &mut a, 0).await?;
    assert_eq!((r.facts, r.coverage, a.head()?), (0, 1, 2));
    scan(&mut j, "complete", "1")?;
    let plan = j.outbound_plan(&a.identity().uid, &a.identity().incarnation)?;
    assert!(!plan.pending_facts && plan.pending_coverage && plan.has_ready_work());
    let r = round(&mut j, &mut a, 0).await?;
    assert_eq!((r.facts, r.coverage, a.head()?), (0, 1, 3));
    assert!(round(&mut j, &mut a, 0).await?.idle());
    let mut manual = Vec::new();
    delivery::write_coverage(&j, &mut manual)?;
    assert!(!std::str::from_utf8(&manual)?.contains("private operator note"));
    assert_eq!(a.import(manual.as_slice())?, 0);
    let report = Catalog::open(&a)?.coverage(&a)?;
    assert_eq!(report.declared_ranges.len(), 1);
    assert_eq!(
        report.declared_ranges[0].range.state,
        wx_db::journal::CoverageState::Complete
    );
    let mut restored = Archive::restore(&backup, &tmp.path().join("restored"))?;
    assert!(round(&mut j, &mut restored, 0).await.is_err());
    j.reconcile_destination(
        &restored.identity().uid,
        &restored.identity().incarnation,
        &[],
    )?;
    let s = j.diagnostics()?;
    assert_eq!((s.pending_items, s.pending_coverage), (1, 2));
    let r = round(&mut j, &mut restored, 0).await?;
    assert_eq!((r.facts, r.coverage, restored.head()?), (1, 2, 3));
    assert_eq!(restored.import(manual.as_slice())?, 0);
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[tokio::test]
async fn wrong_subject_or_target_cannot_settle_a_declaration_or_observation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut j = Journal::open(&tmp.path().join("q"), "demo", "mac")?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    let id = a.identity().clone();
    scan(&mut j, "complete", "1")?;
    let mut manual = Vec::new();
    delivery::write_coverage(&j, &mut manual)?;
    let range = Fact::parse(&manual[..manual.len() - 1])?.uid;
    let receipt = a.append(&[manual[..manual.len() - 1].to_vec()])?;
    assert!(delivery::confirm(&mut j, &id.uid, &id.incarnation, &receipt).is_err());
    let obs = a.append(&delivery::batch(&j)?)?;
    let hello = json!([transfer::PROTOCOL, id]);
    let fake = json!([id,{"result":"facts","receipt":receipt}]);
    let input = format!("{hello}\n{fake}\n");
    assert!(transfer::send(&mut j, &id, input.as_bytes(), Vec::new())
        .await
        .is_err());
    assert_eq!(j.pending(2)?.len(), 1);
    delivery::confirm(&mut j, &id.uid, &id.incarnation, &obs)?;
    for reply in [
        json!({"result":"facts","receipt":obs}),
        json!({"result":"facts","receipt":{
        "accepted":[range],"inserted":1,"head":2,"archive":id.uid,"incarnation":"wrong"}}),
        json!({"result":"fact_conflict","uid":"unrelated","code":"uid_conflict","message":"bad"}),
    ] {
        let input = format!("{hello}\n{}\n", json!([id, reply]));
        assert!(transfer::send(&mut j, &id, input.as_bytes(), Vec::new())
            .await
            .is_err());
        assert_eq!(j.pending_coverage_count()?, 1);
        assert_eq!(j.rejected_coverage_count()?, 0);
    }
    assert_eq!(round(&mut j, &mut a, 0).await?.coverage, 1);
    assert_eq!(j.requeue_coverage(&range)?, 0);
    Ok(())
}

#[tokio::test]
async fn coverage_refusal_is_scoped_and_other_declarations_continue() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut j = Journal::open(&tmp.path().join("q"), "demo", "mac")?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    scan(&mut j, "excluded", "1")?;
    scan(&mut j, "failed", "2")?;
    let mut manual = Vec::new();
    delivery::write_coverage(&j, &mut manual)?;
    let mut wrong: serde_json::Value =
        serde_json::from_slice(manual.split(|c| *c == b'\n').next().unwrap())?;
    wrong["payload"]["policy"] = json!("different");
    a.append(&[serde_json::to_vec(&wrong)?])?;
    let r = round(&mut j, &mut a, 0).await?;
    assert_eq!((r.facts, r.coverage, r.rejected_coverage), (0, 0, 1));
    assert_eq!(j.unresolved_rejection_count()?, 0);
    assert_eq!(j.pending_coverage_count()?, 1);
    assert_eq!(
        j.coverage_rejections()?,
        vec![wrong["uid"].as_str().unwrap()]
    );
    assert_eq!(round(&mut j, &mut a, 0).await?.coverage, 1);
    assert!(j.audit()?.issues.is_empty());
    assert_eq!(j.requeue_coverage(wrong["uid"].as_str().unwrap())?, 1);
    assert_eq!(j.pending_coverage_count()?, 1);
    let db = rusqlite::Connection::open(j.db_path())?;
    let valid: String = db.query_row("SELECT uid FROM coverage_outcomes", [], |r| r.get(0))?;
    db.execute("UPDATE coverage_outcomes SET uid='wrong'", [])?;
    assert!(j.audit()?.issues.iter().any(|s| s.contains("coverage")));
    db.execute("UPDATE coverage_outcomes SET uid=?", [valid])?;
    assert!(j.audit()?.issues.is_empty());
    db.execute("DELETE FROM live_coverage", [])?;
    assert!(j.audit()?.issues.iter().any(|s| s.contains("coverage")));
    Ok(())
}

#[test]
fn follow_wakes_on_declaration_only_input() -> Result<()> {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let tmp = tempfile::tempdir()?;
    let queue = tmp.path().join("q");
    let root = tmp.path().join("a");
    let mut j = Journal::open(&queue, "demo", "mac")?;
    let id = Archive::init(&root, "demo")?.identity().clone();
    scan(&mut j, "failed", "1")?;
    let bin = env!("CARGO_BIN_EXE_wx-db");
    let mut child = Command::new(bin)
        .arg("--root")
        .arg(&queue)
        .args([
            "producer",
            "--account",
            "demo",
            "--producer",
            "mac",
            "push",
            "--follow",
            "--destination",
            &id.uid,
            "--incarnation",
            &id.incarnation,
            "--",
            bin,
            "--root",
        ])
        .arg(&root)
        .arg("receive-stream")
        .stdout(Stdio::null())
        .spawn()?;
    let result = (|| -> Result<()> {
        for turn in 0..2 {
            if turn == 1 {
                scan(&mut j, "excluded", "2")?;
            }
            let deadline = Instant::now() + Duration::from_secs(12);
            while j.pending_coverage_count()? != 0 {
                anyhow::ensure!(
                    child.try_wait()?.is_none() && Instant::now() < deadline,
                    "sender did not deliver range"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Ok(())
    })();
    let _ = child.kill();
    child.wait()?;
    result?;
    assert_eq!(j.diagnostics()?.total_observations, 0);
    assert_eq!(j.rejected_coverage_count()?, 0);
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}

#[tokio::test]
async fn coverage_and_observations_share_round_limit_without_starvation() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut j = Journal::open(&tmp.path().join("q"), "demo", "mac")?;
    let mut a = Archive::init(&tmp.path().join("a"), "demo")?;
    for key in 0..65 {
        scan(&mut j, "complete", &key.to_string())?;
    }
    for key in 65..260 {
        j.observe_source("device", "s1", "one", "message", &key.to_string(), b"{}")?;
    }
    let r = round(&mut j, &mut a, 0).await?;
    assert_eq!((r.coverage, r.facts, a.head()?), (64, 192, 256));
    let r = round(&mut j, &mut a, 0).await?;
    assert_eq!((r.coverage, r.facts, a.head()?), (1, 68, 325));
    assert!(j.audit()?.issues.is_empty());
    Ok(())
}
