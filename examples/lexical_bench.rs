//! Reproducible T02 scale benchmark harness for `wx_db::lexical`.
//!
//! Exercises 100k / 1M+ synthetic root documents with realistic mixed-script vocabulary,
//! same-time ties, multi-passage roots, optional room skew, sparse room IDs, configurable
//! segment counts (1 / 10 / 100), deletions, cold reopen latency, and warm P50/P95/P99
//! comparisons across adaptive, sparse, dense, and relevance-scored collectors.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{bail, Result};
use tempfile::TempDir;
use wx_db::lexical::{Document, Hit, Lexical, Passage, Query, Results};

struct Config {
    docs: usize,
    rooms: u64,
    segments: usize,
    deletions: usize,
    sparse_rooms: bool,
    skewed_rooms: bool,
    warmup: usize,
    iters: usize,
    limit: usize,
    verify: bool,
    dir: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            docs: 100_000,
            rooms: 1_000,
            segments: 1,
            deletions: 0,
            sparse_rooms: false,
            skewed_rooms: false,
            warmup: 5,
            iters: 30,
            limit: 30,
            verify: true,
            dir: None,
        }
    }
}

fn parse_args() -> Result<Config> {
    let mut cfg = Config::default();
    let mut verify_explicit = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--docs" => {
                cfg.docs = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --docs"))?
                    .parse()?;
            }
            "--rooms" => {
                cfg.rooms = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --rooms"))?
                    .parse()?;
            }
            "--segments" => {
                cfg.segments = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --segments"))?
                    .parse()?;
            }
            "--deletions" => {
                cfg.deletions = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --deletions"))?
                    .parse()?;
            }
            "--warmup" => {
                cfg.warmup = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --warmup"))?
                    .parse()?;
            }
            "--iters" => {
                cfg.iters = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --iters"))?
                    .parse()?;
            }
            "--limit" => {
                cfg.limit = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --limit"))?
                    .parse()?;
            }
            "--sparse-rooms" => cfg.sparse_rooms = true,
            "--skewed-rooms" => cfg.skewed_rooms = true,
            "--verify" => {
                cfg.verify = true;
                verify_explicit = true;
            }
            "--no-verify" => {
                cfg.verify = false;
                verify_explicit = true;
            }
            "--dir" => {
                cfg.dir = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("missing value for --dir"))?,
                ));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: lexical_bench [--docs N] [--rooms N] [--segments N] [--deletions N] \
                     [--sparse-rooms] [--skewed-rooms] [--warmup N] [--iters N] [--limit N] \
                     [--verify|--no-verify] [--dir PATH]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }
    if !verify_explicit && cfg.docs > 200_000 {
        cfg.verify = false;
    }
    cfg.segments = cfg.segments.max(1);
    cfg.rooms = cfg.rooms.max(1);
    Ok(cfg)
}

#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total += dir_size_bytes(&p);
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

fn map_room(raw_ord: u64, sparse: bool) -> u64 {
    if sparse {
        raw_ord.wrapping_mul(1_000_003).wrapping_add(10_000_000)
    } else {
        raw_ord
    }
}

fn pick_room(rng: &mut Rng, rooms: u64, skewed: bool, sparse: bool) -> u64 {
    let raw = if skewed && rooms >= 20 {
        let bucket = rng.next_u64() % 100;
        if bucket < 50 {
            0
        } else if bucket < 75 {
            1 + (rng.next_u64() % 9)
        } else {
            10 + (rng.next_u64() % (rooms - 10))
        }
    } else {
        rng.next_u64() % rooms
    };
    map_room(raw, sparse)
}

fn generate_doc(idx: usize, rng: &mut Rng, cfg: &Config) -> Document {
    const FILLERS: [&str; 8] = [
        "今天下午开会讨论项目进度",
        "周末一起去公园散步聊天",
        "已经把资料发到邮箱查收",
        "明天上午九点准时集合",
        "快递单号刚才已经同步更新",
        "这个版本的接口文档写得很清楚",
        "财务那边确认过本月对账单",
        "晚上聚餐地点定在地铁站附近",
    ];

    let room = pick_room(rng, cfg.rooms, cfg.skewed_rooms, cfg.sparse_rooms);
    let sender = rng.next_u64() % 500;
    // Deliberate same-time ties (~4 docs per timestamp bucket at 100k, ~40 at 1M).
    let time_bucket = (rng.next_u64() % ((cfg.docs as u64 / 4).max(1))) as i64;
    let time = 1_700_000_000 + time_bucket * 60;
    let order = (rng.next_u64() % 16) as i64;

    let mut body = String::with_capacity(96);
    body.push_str(FILLERS[(rng.next_u64() as usize) % FILLERS.len()]);

    // Controlled selectivity bands for repeatable T02 measurements:
    // - ~40% single-unit "会"
    if idx % 5 < 2 {
        body.push_str(" 会准时参加");
    }
    // - 10% "星巴克" (and 0.1% rare "星巴克咖啡")
    if idx.is_multiple_of(10) {
        if idx.is_multiple_of(1000) {
            body.push_str(" 买杯星巴克咖啡提神");
        } else {
            body.push_str(" 在星巴克门口等你");
        }
    }
    // - 10% mixed-script model name "iPhone15Pro手机壳" (with full-width/space variations)
    if idx % 10 == 3 {
        if idx % 20 == 3 {
            body.push_str(" 买了iPhone １５ Pro 手机壳");
        } else {
            body.push_str(" 推荐iPhone15Pro手机壳");
        }
    }
    // - 5% mixed connector ID "订单AB-0012"
    if idx % 20 == 7 {
        body.push_str(" 订单AB-0012已签收");
    }
    // - 1% version string "微信4.2.1"
    if idx % 100 == 11 {
        body.push_str(" 微信 ４．２．１ 已更新");
    }
    // - Long-tail unique numeric identifier to exercise realistic term dictionary growth
    body.push_str(&format!(" ref{}id", idx));

    let has_image = idx.is_multiple_of(12);
    let mut passages = vec![Passage {
        kind: "body".to_string(),
        text: body,
    }];

    if has_image {
        let ocr_text = if idx.is_multiple_of(60) {
            "电子发票 报销凭证 作废".to_string()
        } else if idx.is_multiple_of(24) {
            "差旅报销 电子发票 金额101".to_string()
        } else {
            format!("截图内容 A座{}室", 100 + (idx % 900))
        };
        passages.push(Passage {
            kind: "ocr".to_string(),
            text: ocr_text,
        });
    }

    if idx.is_multiple_of(50) {
        passages.push(Passage {
            kind: "forward".to_string(),
            text: "转发消息 会议纪要与报销说明".to_string(),
        });
    }

    Document {
        key: (idx as u64) + 1,
        version: 1,
        room,
        sender,
        time,
        order,
        has_image,
        passages,
    }
}

fn percentile_ms(sorted_ns: &[u128], p: f64) -> f64 {
    if sorted_ns.is_empty() {
        return 0.0;
    }
    let idx = ((sorted_ns.len() as f64 - 1.0) * p).round() as usize;
    sorted_ns[idx.min(sorted_ns.len() - 1)] as f64 / 1_000_000.0
}

struct BenchQuery {
    name: &'static str,
    query: Query,
}

fn verify_against_oracle(
    docs: &[Document],
    deleted: &HashSet<u64>,
    q: &Query,
    got: &Results,
) -> Result<()> {
    let mut matched: Vec<&Document> = Vec::new();
    for doc in docs {
        if deleted.contains(&doc.key) {
            continue;
        }
        if let Some(r) = q.room {
            if doc.room != r {
                continue;
            }
        }
        if let Some(s) = q.sender {
            if doc.sender != s {
                continue;
            }
        }
        if q.has_image && !doc.has_image {
            continue;
        }
        if let Some(a) = q.after {
            if doc.time < a || doc.time == i64::MIN {
                continue;
            }
        }
        if let Some(b) = q.before {
            if doc.time >= b || doc.time == i64::MIN {
                continue;
            }
        }

        let eligible_passages: Vec<&Passage> = doc
            .passages
            .iter()
            .filter(|p| q.kind.as_deref().is_none_or(|k| p.kind == k))
            .collect();

        // Check every positive clause (split by whitespace; all bench queries are unquoted).
        let pos_ok = q.text.split_whitespace().all(|clause| {
            eligible_passages
                .iter()
                .any(|p| !wx_db::lexical::spans(&p.text, clause).unwrap().is_empty())
        });
        if !pos_ok {
            continue;
        }

        if let Some(ex) = q.exclude.as_deref() {
            let ex_hit = ex.split_whitespace().any(|clause| {
                eligible_passages
                    .iter()
                    .any(|p| !wx_db::lexical::spans(&p.text, clause).unwrap().is_empty())
            });
            if ex_hit {
                continue;
            }
        }

        matched.push(doc);
    }

    let mut exp_facets: BTreeMap<u64, usize> = BTreeMap::new();
    for d in &matched {
        *exp_facets.entry(d.room).or_insert(0) += 1;
    }
    matched.sort_unstable_by(|a, b| {
        b.time
            .cmp(&a.time)
            .then_with(|| b.order.cmp(&a.order))
            .then_with(|| b.key.cmp(&a.key))
    });
    let exp_hits: Vec<Hit> = matched
        .iter()
        .take(q.limit)
        .map(|d| Hit {
            key: d.key,
            version: d.version,
        })
        .collect();

    if got.total != matched.len() {
        bail!(
            "oracle total mismatch for {:?}: got {}, expected {}",
            q.text,
            got.total,
            matched.len()
        );
    }
    if got.facets != exp_facets {
        bail!("oracle facets mismatch for {:?}", q.text);
    }
    if !q.relevance && got.hits != exp_hits {
        bail!(
            "oracle chronological hits mismatch for {:?}: got {:?}, expected {:?}",
            q.text,
            got.hits.get(0..5),
            exp_hits.get(0..5)
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let cfg = parse_args()?;
    let tmp_guard;
    let index_dir = if let Some(ref d) = cfg.dir {
        fs::create_dir_all(d)?;
        d.clone()
    } else {
        tmp_guard = TempDir::new()?;
        tmp_guard.path().to_path_buf()
    };

    let epoch = "t02-bench-v1";
    let mut rng = Rng(0x2026_1214_cafe_babe);

    println!(
        "=== T02 Lexical Benchmark ===\ndocs={} rooms={} segments={} deletions={} sparse_rooms={} skewed_rooms={} warmup={} iters={} limit={} verify={}",
        cfg.docs,
        cfg.rooms,
        cfg.segments,
        cfg.deletions,
        cfg.sparse_rooms,
        cfg.skewed_rooms,
        cfg.warmup,
        cfg.iters,
        cfg.limit,
        cfg.verify
    );

    let build_start = Instant::now();
    let mut lex = Lexical::open_with_writer_config(&index_dir, epoch, 2, 128 * 1024 * 1024)?;

    // Keep docs in memory only if verification is enabled to avoid unnecessary RAM at 1M scale.
    let mut kept_docs: Vec<Document> = if cfg.verify {
        Vec::with_capacity(cfg.docs)
    } else {
        Vec::new()
    };

    let chunk_size = cfg.docs.div_ceil(cfg.segments);
    let mut seq = 0u64;
    let mut idx = 0usize;
    while idx < cfg.docs {
        let end = (idx + chunk_size).min(cfg.docs);
        let mut batch = Vec::with_capacity(end - idx);
        for i in idx..end {
            batch.push(generate_doc(i, &mut rng, &cfg));
        }
        seq += 1;
        lex.apply(&batch, &[], seq)?;
        if cfg.verify {
            kept_docs.extend(batch);
        }
        idx = end;
    }

    let mut deleted_keys: HashSet<u64> = HashSet::new();
    if cfg.deletions > 0 {
        let del_count = cfg.deletions.min(cfg.docs);
        // Use a stride not divisible by 2 or 5 when possible so deletions sample evenly across
        // all synthetic selectivity bands rather than aligning with mod-10/mod-1000 templates.
        let mut step = (cfg.docs / del_count).max(1);
        if step > 1 && (step % 2 == 0 || step % 5 == 0) {
            step = step.saturating_sub(1);
            while step > 1 && (step % 2 == 0 || step % 5 == 0) {
                step -= 1;
            }
        }
        let mut to_remove = Vec::with_capacity(del_count);
        for i in 0..del_count {
            let key = (((i * step) % cfg.docs) as u64) + 1;
            if deleted_keys.insert(key) {
                to_remove.push(key);
            }
        }
        seq += 1;
        lex.apply(&[], &to_remove, seq)?;
    }

    let build_elapsed = build_start.elapsed();
    let index_bytes = dir_size_bytes(&index_dir);
    let num_segments = lex.num_segments();
    let num_docs = lex.num_docs();
    println!(
        "Build: {:.2}s ({:.0} docs/s) | live_docs={} | segments={} | index_size={:.2} MiB ({} bytes)",
        build_elapsed.as_secs_f64(),
        cfg.docs as f64 / build_elapsed.as_secs_f64().max(1e-6),
        num_docs,
        num_segments,
        index_bytes as f64 / (1024.0 * 1024.0),
        index_bytes
    );

    // Drop and reopen from disk to measure cold reopen + first-query latency.
    drop(lex);
    let reopen_start = Instant::now();
    let lex = Lexical::open(&index_dir, epoch)?;
    let reopen_ms = reopen_start.elapsed().as_secs_f64() * 1000.0;
    println!(
        "Cold reopen: {:.3} ms | seq={} | segments={}",
        reopen_ms,
        lex.seq(),
        lex.num_segments()
    );

    let hot_room = map_room(0, cfg.sparse_rooms);
    let mid_time = 1_700_000_000 + ((cfg.docs as i64 / 8).max(1)) * 60;
    let queries = vec![
        BenchQuery {
            name: "rare_phrase(星巴克咖啡)",
            query: Query {
                text: "星巴克咖啡".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "broad_phrase(星巴克)",
            query: Query {
                text: "星巴克".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "broad_pair(星巴)",
            query: Query {
                text: "星巴".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "broad_unit(会)",
            query: Query {
                text: "会".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "mixed_model(iPhone15Pro手)",
            query: Query {
                text: "iPhone15Pro手".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "mixed_conn(AB-0012)",
            query: Query {
                text: "AB-0012".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "mixed_ver(微信4.2.1)",
            query: Query {
                text: "微信4.2.1".into(),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "ocr_and_excl(报销 发票 -作废)",
            query: Query {
                text: "报销 发票".into(),
                kind: Some("ocr".into()),
                has_image: true,
                exclude: Some("作废".into()),
                limit: cfg.limit,
                ..Default::default()
            },
        },
        BenchQuery {
            name: "room_time_filter(星巴克)",
            query: Query {
                text: "星巴克".into(),
                room: Some(hot_room),
                after: Some(mid_time),
                limit: cfg.limit,
                ..Default::default()
            },
        },
    ];

    // Cold first pass (one measurement per query right after reopen).
    let mut cold_ms = Vec::with_capacity(queries.len());
    let mut baselines: Vec<Results> = Vec::with_capacity(queries.len());
    for bq in &queries {
        let t0 = Instant::now();
        let res = lex.search(&bq.query)?;
        cold_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        if cfg.verify {
            verify_against_oracle(&kept_docs, &deleted_keys, &bq.query, &res)?;
        }
        baselines.push(res);
    }

    // Warm rotated measurements across 4 variants:
    // 0: time+auto (default 256 KiB budget)
    // 1: time+sparse (budget = 0)
    // 2: time+dense (budget = 16 MiB)
    // 3: score+auto (relevance = true)
    let mut times_ns: Vec<[Vec<u128>; 4]> = (0..queries.len())
        .map(|_| [Vec::new(), Vec::new(), Vec::new(), Vec::new()])
        .collect();

    let total_rounds = cfg.warmup + cfg.iters;
    for round in 0..total_rounds {
        for qi in 0..queries.len() {
            let bq = &queries[qi];
            for step in 0..4 {
                let variant = (round + qi + step) % 4;
                let t0 = Instant::now();
                let res = match variant {
                    0 => lex.search(&bq.query)?,
                    1 => lex.search_with_dense_budget(&bq.query, 0)?,
                    2 => lex.search_with_dense_budget(&bq.query, 16 * 1024 * 1024)?,
                    3 => {
                        let mut rq = bq.query.clone();
                        rq.relevance = true;
                        lex.search(&rq)?
                    }
                    _ => unreachable!(),
                };
                let dt = t0.elapsed().as_nanos();

                // Verify exact strategy equivalence on first round.
                if round == 0 {
                    let base = &baselines[qi];
                    if variant < 3 {
                        if &res != base {
                            bail!(
                                "strategy {variant} diverged from baseline on query {}",
                                bq.name
                            );
                        }
                    } else if res.total != base.total || res.facets != base.facets {
                        bail!(
                            "relevance total/facets diverged from baseline on query {}",
                            bq.name
                        );
                    }
                }

                if round >= cfg.warmup {
                    times_ns[qi][variant].push(dt);
                }
            }
        }
    }

    println!(
        "\n{:<32} {:>8} {:>7} | {:>19} | {:>19} | {:>19} | {:>19}",
        "Query",
        "Total",
        "Coldms",
        "Time+Auto P50/95/99",
        "Time+Sprs P50/95/99",
        "Time+Dens P50/95/99",
        "Score+Aut P50/95/99"
    );
    println!("{}", "-".repeat(134));

    for (qi, bq) in queries.iter().enumerate() {
        let mut cells = Vec::with_capacity(4);
        for arr in &mut times_ns[qi] {
            arr.sort_unstable();
            cells.push(format!(
                "{:>5.2}/{:>5.2}/{:>5.2}",
                percentile_ms(arr, 0.50),
                percentile_ms(arr, 0.95),
                percentile_ms(arr, 0.99)
            ));
        }
        println!(
            "{:<32} {:>8} {:>7.2} | {:>19} | {:>19} | {:>19} | {:>19}",
            bq.name, baselines[qi].total, cold_ms[qi], cells[0], cells[1], cells[2], cells[3]
        );
    }

    if cfg.verify {
        println!("\nVerification: PASS (all queries matched independent oracle & all strategies identical)");
    } else {
        println!("\nStrategy equivalence: PASS (auto == sparse == dense; relevance totals/facets identical)");
    }

    Ok(())
}
