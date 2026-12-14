//! Single-room incremental projection workload, excluding archive append and indexing time.
use anyhow::{ensure, Result};
use serde_json::json;
use std::time::Instant;
use wx_db::{Archive, Catalog, Fact};

fn message(id: usize, version: usize, relationship: bool) -> Vec<u8> {
    let mut payload = json!({"room":"large","sender":"peer","server_id":id,"order":id,"time":id,"text":format!("meeting revision {version}")});
    if relationship {
        payload["reply"] = json!(id - 1);
    }
    serde_json::to_vec(&json!({"account":"fixture","producer":"demo","generation":"one","stream":"message","record":id.to_string(),"uid":format!("m{id}:{version}"),"version":version,"observed":version,"payload":payload})).unwrap()
}
fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let count = args.next().as_deref().unwrap_or("10000").parse::<usize>()?;
    let samples = args.next().as_deref().unwrap_or("30").parse::<usize>()?;
    ensure!(count >= 10 && samples > 0);
    let dir = tempfile::tempdir()?;
    let mut archive = Archive::init(dir.path(), "fixture")?;
    for start in (1..=count).step_by(512) {
        let batch = (start..(start + 512).min(count + 1))
            .map(|i| message(i, 1, i % 10 == 0))
            .collect::<Vec<_>>();
        archive.append(&batch)?;
    }
    let mut c = Catalog::open(&archive)?;
    let mut times = Vec::new();
    let changes = c.health()?.changes;
    let handle = Fact::parse(&message(10, 1, true))?.anchor();
    for version in 2..samples + 5 {
        let linked = version % 2 == 0;
        archive.append(&[message(10, version, linked)])?;
        let start = Instant::now();
        c.advance(&archive)?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.;
        if version >= 5 {
            times.push(elapsed)
        }
        let root = c.get(&handle)?;
        ensure!(root.reply_to.is_some() == linked && root.selected == format!("m10:{version}"));
    }
    ensure!(c.health()?.changes - changes == (samples + 3) as i64);
    times.sort_by(f64::total_cmp);
    let percentile = |p: usize| times[(p * samples).div_ceil(100) - 1];
    println!(
        "{}",
        json!({"messages":count,"samples":samples,"warmups":3,"catalog_p50_ms":percentile(50),"catalog_p95_ms":percentile(95),"catalog_p99_ms":percentile(99)})
    );
    Ok(())
}
