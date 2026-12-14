//! End-to-end synthetic text workload (no source application or network).
use anyhow::{ensure, Result};
use serde_json::json;
use std::time::Instant;
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog,
};
fn main() -> Result<()> {
    let count: usize = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "10000".into())
        .parse()?;
    ensure!(
        count >= 1000 && count.is_multiple_of(1000),
        "use multiples of 1000"
    );
    let dir = tempfile::tempdir()?;
    let mut a = Archive::init(dir.path(), "bench")?;
    let start = Instant::now();
    let mut expected = vec![];
    for off in (0..count).step_by(512) {
        let mut rows = Vec::new();
        for i in off..(off + 512).min(count) {
            let t = ((i as u64 * 314159) % 100003) as i64;
            let room = (i * 97 + i / 10) % 1000;
            let text = if i % 1000 == 0 {
                "星巴克咖啡"
            } else if i % 10 == 0 {
                "星巴克"
            } else {
                "收到通知"
            };
            if i % 10 == 0 {
                expected.push((t, i));
            }
            rows.push(serde_json::to_vec(&json!({"uid":format!("m{i}"),"account":"bench","producer":"offline","generation":"1","stream":"message","record":i.to_string(),"version":1,"observed":i,"payload":{"room":room.to_string(),"sender":"team","time":t,"order":i,"text":format!("今天下午{text}在A座{}室",i%2000)}}))?);
        }
        a.append(&rows)?;
    }
    let append = start.elapsed();
    eprintln!("append: {append:?}");
    let c = Catalog::open(&a)?;
    let project = start.elapsed() - append;
    eprintln!("project: {project:?}");
    let search = Search::open(&a, &c)?;
    let index = start.elapsed() - append - project;
    eprintln!("index: {index:?}");
    expected.sort_unstable_by(|a, b| b.cmp(a));
    let f = Filter {
        text: "星巴克".into(),
        limit: 30,
        ..Default::default()
    };
    let mut times = Vec::new();
    let mut context = Vec::new();
    for rep in 0..33 {
        let t = Instant::now();
        let page = search.run(&c, &f)?;
        let ms = t.elapsed().as_secs_f64() * 1000.;
        ensure!(
            page.total == count / 10 && page.facets.values().sum::<usize>() == page.total,
            "incorrect facets"
        );
        ensure!(
            page.hits.len() == 30
                && page
                    .hits
                    .iter()
                    .zip(&expected)
                    .all(|(r, (time, order))| r.root.message.time == *time
                        && r.root.message.order == *order as i64
                        && !r.evidence.is_empty()),
            "wrong order or missing evidence"
        );
        let t = Instant::now();
        let rows = c.context(&page.hits[rep % 30].root.handle, 25)?;
        ensure!(!rows.is_empty());
        if rep >= 3 {
            times.push(ms);
            context.push(t.elapsed().as_secs_f64() * 1000.);
        }
    }
    times.sort_by(f64::total_cmp);
    context.sort_by(f64::total_cmp);
    println!(
        "{}",
        json!({"messages":count,"hits":expected.len(),"append_s":append.as_secs_f64(),"catalog_s":project.as_secs_f64(),"index_s":index.as_secs_f64(),"warm_p50_ms":times[14],"warm_p95_ms":times[28],"context_p95_ms":context[28]})
    );
    Ok(())
}
