use super::analyzer::{
    parse_single_clause, MAX_ENCODED_TERM_BYTES, MAX_PASSAGES_PER_DOC, MAX_QUERY_CLAUSES,
    MAX_UNITS_PER_CLAUSE,
};
use super::*;
use regex::Regex;
use tempfile::TempDir;

#[test]
fn segment_stats_use_compaction_boundaries() {
    let stats = SegmentStats::from_doc_counts([31, 32, 199_999, 200_000]);
    assert_eq!(stats.total_segments, 4);
    assert_eq!(stats.base_segments, 1);
    assert_eq!(stats.mergeable_segments, 3);
    assert_eq!(stats.tiny_segments, 1);
    assert_eq!(stats.documents, 400_062);
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn lexical_is_send_and_sync() {
    assert_send_sync::<Lexical>();
    assert_send_sync::<Document>();
    assert_send_sync::<Query>();
    assert_send_sync::<Results>();
}

// ========================================================================
// Independent regex-based sliding-window oracle (T01 requirement)
// ========================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
enum OracleClass {
    Han,
    Letter,
    Digit,
    Conn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OracleUnit {
    class: OracleClass,
    text: String,
}

fn oracle_fold_char(c: char) -> char {
    let cp = c as u32;
    if (0xFF01..=0xFF5E).contains(&cp) {
        char::from_u32(cp - 0xFEE0).unwrap()
    } else {
        c
    }
}

fn oracle_runs(input: &str) -> Vec<Vec<OracleUnit>> {
    // Independent regex tokenizer over folded string (does not share code with analyzer.rs).
    let folded: String = input.chars().map(oracle_fold_char).collect();
    let re = Regex::new(
        r"(?x)
          (?P<han>[\u{3400}-\u{4DBF}\u{4E00}-\u{9FFF}\u{F900}-\u{FA6D}\u{FA70}-\u{FAD9}\u{20000}-\u{2A6DF}\u{2A700}-\u{2B739}\u{2B740}-\u{2B81D}\u{2B820}-\u{2CEA1}\u{2CEB0}-\u{2EBE0}\u{2EBF0}-\u{2EE5D}\u{2F800}-\u{2FA1D}\u{30000}-\u{3134A}\u{31350}-\u{323AF}\u{323B0}-\u{3347F}])
        | (?P<letter>[A-Za-z]+)
        | (?P<digit>[0-9]+)
        | (?P<conn>[.\-_])
        | (?P<hspace>[\x20\t\u{00A0}\u{3000}]+)
        | (?P<other>.)
        ",
    )
    .unwrap();

    #[derive(Debug, Clone)]
    enum Tok {
        Unit(OracleUnit),
        Conn(String),
        HSpace,
        Hard,
    }

    let mut raw = Vec::new();
    let mut cursor = 0;
    for m in re.captures_iter(&folded) {
        let full = m.get(0).unwrap();
        if full.start() > cursor {
            // Newlines are not matched by `.` without (?s)
            raw.push(Tok::Hard);
        }
        cursor = full.end();
        if let Some(h) = m.name("han") {
            raw.push(Tok::Unit(OracleUnit {
                class: OracleClass::Han,
                text: h.as_str().to_string(),
            }));
        } else if let Some(l) = m.name("letter") {
            raw.push(Tok::Unit(OracleUnit {
                class: OracleClass::Letter,
                text: l.as_str().to_ascii_lowercase(),
            }));
        } else if let Some(d) = m.name("digit") {
            raw.push(Tok::Unit(OracleUnit {
                class: OracleClass::Digit,
                text: d.as_str().to_string(),
            }));
        } else if let Some(c) = m.name("conn") {
            raw.push(Tok::Conn(c.as_str().to_string()));
        } else if m.name("hspace").is_some() {
            raw.push(Tok::HSpace);
        } else {
            raw.push(Tok::Hard);
        }
    }
    if cursor < folded.len() {
        raw.push(Tok::Hard);
    }

    let is_alnum = |t: Option<&Tok>| {
        matches!(
            t,
            Some(Tok::Unit(OracleUnit {
                class: OracleClass::Letter | OracleClass::Digit,
                ..
            }))
        )
    };

    let mut runs: Vec<Vec<OracleUnit>> = Vec::new();
    let mut cur: Vec<OracleUnit> = Vec::new();
    let mut saw_space = false;

    for i in 0..raw.len() {
        match &raw[i] {
            Tok::HSpace => {
                saw_space = true;
            }
            Tok::Hard => {
                if !cur.is_empty() {
                    runs.push(std::mem::take(&mut cur));
                }
                saw_space = false;
            }
            Tok::Conn(s) => {
                let prev_ok = i > 0 && is_alnum(raw.get(i - 1));
                let next_ok = is_alnum(raw.get(i + 1));
                if prev_ok && next_ok && !saw_space {
                    cur.push(OracleUnit {
                        class: OracleClass::Conn,
                        text: s.clone(),
                    });
                } else {
                    if !cur.is_empty() {
                        runs.push(std::mem::take(&mut cur));
                    }
                    saw_space = false;
                }
            }
            Tok::Unit(u) => {
                if saw_space {
                    let bridge = cur.last().is_some_and(|prev| {
                        prev.class != OracleClass::Conn && prev.class != u.class
                    });
                    if !bridge && !cur.is_empty() {
                        runs.push(std::mem::take(&mut cur));
                    }
                    saw_space = false;
                }
                cur.push(u.clone());
            }
        }
    }
    if !cur.is_empty() {
        runs.push(cur);
    }
    runs
}

fn oracle_matches_clause(passage: &str, clause: &str) -> bool {
    let q_runs = oracle_runs(clause);
    assert_eq!(q_runs.len(), 1, "expected single run for clause {clause:?}");
    let q = &q_runs[0];
    let p_runs = oracle_runs(passage);
    p_runs
        .iter()
        .any(|run| run.len() >= q.len() && run.windows(q.len()).any(|w| w == q.as_slice()))
}

// ========================================================================
// T01: Golden mixed-script fixtures + independent oracle + spans + rejects
// ========================================================================

#[test]
fn t01_mixed_script_golden_fixtures_and_oracle() {
    #[derive(Deserialize)]
    struct MixedFixture {
        passages: Vec<String>,
        clauses: Vec<(String, Vec<usize>)>,
        spans: Vec<(usize, String, [usize; 2], String)>,
        reject_as_single_clause: Vec<String>,
    }

    let fixture_json = include_str!("../../../../docs/tantivy-mixed-fixtures.json");
    let fixture: MixedFixture = serde_json::from_str(fixture_json).unwrap();

    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "t01-epoch").unwrap();

    let docs: Vec<Document> = fixture
        .passages
        .iter()
        .enumerate()
        .map(|(idx, text)| Document {
            key: idx as u64,
            version: 1,
            room: (idx % 5) as u64,
            sender: 1,
            time: 10_000 - idx as i64,
            order: idx as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".to_string(),
                text: text.clone(),
            }],
        })
        .collect();

    lex.apply(&docs, &[], 1).unwrap();
    assert_eq!(lex.seq(), 1);
    assert_eq!(lex.num_docs(), fixture.passages.len() as u64);

    // 1. Verify all 35 clauses against both Tantivy and the independent regex oracle.
    for (clause, expected_ids) in &fixture.clauses {
        let q = Query {
            text: clause.clone(),
            limit: 100,
            ..Default::default()
        };
        let res = lex.search(&q).unwrap();
        let mut got_ids: Vec<usize> = res.hits.iter().map(|h| h.key as usize).collect();
        got_ids.sort_unstable();
        assert_eq!(
            &got_ids, expected_ids,
            "Tantivy mismatch for clause {clause:?}"
        );
        assert_eq!(res.total, expected_ids.len());

        // Verify exact facets match expected IDs.
        let mut expected_facets: BTreeMap<u64, usize> = BTreeMap::new();
        for &id in expected_ids {
            *expected_facets.entry((id % 5) as u64).or_insert(0) += 1;
        }
        assert_eq!(res.facets, expected_facets);

        // Verify independent regex oracle agrees on every passage.
        let oracle_ids: Vec<usize> = fixture
            .passages
            .iter()
            .enumerate()
            .filter(|(_, p)| oracle_matches_clause(p, clause))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            &oracle_ids, expected_ids,
            "Independent oracle mismatch for clause {clause:?}"
        );

        // Verify spans() agrees on match presence for every passage.
        for (pid, p) in fixture.passages.iter().enumerate() {
            let sp = spans(p, clause).unwrap();
            let expected_hit = expected_ids.contains(&pid);
            assert_eq!(
                !sp.is_empty(),
                expected_hit,
                "spans() presence mismatch for passage {pid} ({p:?}) and clause {clause:?}"
            );
        }
    }

    // 2. Verify all golden span assertions (including unioning overlaps & keeping touching separate).
    type SliceExpectation = (usize, usize, String);
    let mut expected_spans_by_pair: HashMap<(usize, String), Vec<SliceExpectation>> =
        HashMap::new();
    for (pid, clause, [s, e], slice) in &fixture.spans {
        expected_spans_by_pair
            .entry((*pid, clause.clone()))
            .or_default()
            .push((*s, *e, slice.clone()));
    }
    for ((pid, clause), expected_list) in expected_spans_by_pair {
        let text = &fixture.passages[pid];
        let got = spans(text, &clause).unwrap();
        let expected_coords: Vec<(usize, usize)> =
            expected_list.iter().map(|(s, e, _)| (*s, *e)).collect();
        assert_eq!(
            got, expected_coords,
            "span coordinates mismatch for passage {pid} ({text:?}) clause {clause:?}"
        );
        for ((s, e), (_, _, expected_slice)) in got.iter().zip(expected_list.iter()) {
            assert_eq!(&text[*s..*e], expected_slice.as_str());
        }
    }

    // 3. Verify all 11 rejected single clauses.
    for bad in &fixture.reject_as_single_clause {
        assert!(
            parse_single_clause(bad).is_err(),
            "expected single clause {bad:?} to be rejected"
        );
        // Inside quotes, a rejected single clause must also fail full query parsing.
        let quoted = format!("\"{bad}\"");
        let q = Query {
            text: quoted,
            limit: 10,
            ..Default::default()
        };
        assert!(
            lex.search(&q).is_err(),
            "expected quoted query for {bad:?} to be rejected"
        );
    }

    // 4. Verify unquoted `优 惠券` parses as TWO independent Boolean clauses (NOT contiguous `优惠券`).
    let split_res = lex
        .search(&Query {
            text: "优 惠券".to_string(),
            limit: 100,
            ..Default::default()
        })
        .unwrap();
    let mut split_ids: Vec<usize> = split_res.hits.iter().map(|h| h.key as usize).collect();
    split_ids.sort_unstable();
    assert_eq!(split_ids, vec![19, 20, 21, 22]);
}

#[test]
fn t01_extended_unicode_combining_quotes_and_budgets() {
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "t01-unicode").unwrap();

    let docs = vec![
        // Han Ext A (㐀 U+3400), Ext B (𠮷 U+20BB7), Ext C (𪜀 U+2A700), Ext G (𰀀 U+30000), Ext H (𱍐 U+31350)
        Document {
            key: 1,
            version: 1,
            room: 1,
            sender: 1,
            time: 100,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "㐀𠮷𪜀𰀀𱍐".into(),
            }],
        },
        // NFD accented `cafe\u{0301}` vs NFC `caf\u{00E9}` and IVS `葛\u{E0100}饰`
        Document {
            key: 2,
            version: 1,
            room: 1,
            sender: 1,
            time: 101,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "cafe\u{0301} 葛\u{E0100}饰".into(),
            }],
        },
        // NFC `café`
        Document {
            key: 3,
            version: 1,
            room: 1,
            sender: 1,
            time: 102,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "caf\u{00E9} plain cafe".into(),
            }],
        },
        // Quoted phrase bridging test
        Document {
            key: 4,
            version: 1,
            room: 1,
            sender: 1,
            time: 103,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "在 A 座 101 室".into(),
            }],
        },
    ];
    lex.apply(&docs, &[], 1).unwrap();

    // All Han extensions match cleanly.
    let r = lex
        .search(&Query {
            text: "㐀𠮷𪜀𰀀𱍐".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r.total, 1);
    assert_eq!(r.hits[0].key, 1);

    // NFD `cafe\u{0301}` must NOT falsely match `cafe` (no accent stripping!).
    let r_cafe = lex
        .search(&Query {
            text: "cafe".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        r_cafe.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
        vec![3]
    );

    // Both NFD and NFC match `caf` without cutting combining mark from `e`.
    let sp_nfd = spans("cafe\u{0301}", "caf").unwrap();
    assert_eq!(sp_nfd, vec![(0, 3)]);
    assert_eq!(&"cafe\u{0301}"[0..3], "caf");

    // IVS `葛\u{E0100}` must not match bare `葛` or cut the variation selector.
    let r_ivs = lex
        .search(&Query {
            text: "葛".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(r_ivs.total, 0);
    // Query containing combining mark / IVS is explicitly rejected.
    assert!(lex
        .search(&Query {
            text: "cafe\u{0301}".into(),
            limit: 10,
            ..Default::default()
        })
        .is_err());
    assert!(lex
        .search(&Query {
            text: "葛\u{E0100}".into(),
            limit: 10,
            ..Default::default()
        })
        .is_err());

    // Quoted bridged phrase `"A 座 101"` matches doc 4.
    let r_quoted = lex
        .search(&Query {
            text: "\"A 座 101\"".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        r_quoted.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
        vec![4]
    );

    // Full-width quotes must NOT turn into query syntax operators.
    assert!(lex
        .search(&Query {
            text: "＂A座101＂".into(),
            limit: 10,
            ..Default::default()
        })
        .is_err());

    // Unclosed quote, empty quote, unsupported scripts (kana / hangul / cyrillic) rejected.
    for bad in [
        "\"A座101",
        "\"\"",
        "\"A\"B",
        "こんにちは",
        "안녕하세요",
        "привет",
    ] {
        assert!(
            lex.search(&Query {
                text: bad.into(),
                limit: 10,
                ..Default::default()
            })
            .is_err(),
            "expected query {bad:?} to be rejected"
        );
    }

    // Budget enforcement: overlong term, too many units, too many clauses, too many passages.
    let long_word = "a".repeat(MAX_ENCODED_TERM_BYTES + 1);
    assert!(parse_single_clause(&long_word).is_err());

    let too_many_units = "汉".repeat(MAX_UNITS_PER_CLAUSE + 1);
    assert!(parse_single_clause(&too_many_units).is_err());

    let too_many_clauses = (0..=MAX_QUERY_CLAUSES)
        .map(|_| "汉")
        .collect::<Vec<_>>()
        .join(" ");
    assert!(lex
        .search(&Query {
            text: too_many_clauses,
            limit: 10,
            ..Default::default()
        })
        .is_err());

    let oversize_doc = Document {
        key: 999,
        version: 1,
        room: 1,
        sender: 1,
        time: 1,
        order: 1,
        has_image: false,
        passages: (0..=MAX_PASSAGES_PER_DOC)
            .map(|_| Passage {
                kind: "body".into(),
                text: "汉".into(),
            })
            .collect(),
    };
    assert!(lex.apply(&[oversize_doc], &[], 2).is_err());
    // Failed apply must not advance seq or corrupt index.
    assert_eq!(lex.seq(), 1);
}

// ========================================================================
// Search contract fixtures (`docs/search-contract-fixtures.json`)
// ========================================================================

#[test]
fn search_contract_fixtures_exact_plans_and_has_image() {
    #[derive(Deserialize)]
    struct Plan {
        all: Vec<String>,
        field: Option<String>,
        has_image: Option<bool>,
        room: Option<String>,
        sender: Option<String>,
        exclude: Option<String>,
    }
    #[derive(Deserialize)]
    struct ContractFixture {
        rows: Vec<(u64, String, String, String, Vec<String>)>,
        exact_cases: Vec<(String, Plan, Vec<u64>)>,
    }

    let json = include_str!("../../../../docs/search-contract-fixtures.json");
    let fixture: ContractFixture = serde_json::from_str(json).unwrap();

    let room_id = |r: &str| match r {
        "east" => 1u64,
        "west" => 2u64,
        other => panic!("unexpected room {other}"),
    };
    let sender_id = |s: &str| match s {
        "a" => 10u64,
        "b" => 20u64,
        other => panic!("unexpected sender {other}"),
    };

    let docs: Vec<Document> = fixture
        .rows
        .iter()
        .map(|(root, room, sender, body, ocr_list)| {
            let mut passages = vec![Passage {
                kind: "body".into(),
                text: body.clone(),
            }];
            for ocr in ocr_list {
                passages.push(Passage {
                    kind: "ocr".into(),
                    text: ocr.clone(),
                });
            }
            Document {
                key: *root,
                version: 1,
                room: room_id(room),
                sender: sender_id(sender),
                time: *root as i64,
                order: 0,
                has_image: !ocr_list.is_empty(),
                passages,
            }
        })
        .collect();

    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "contract-v1").unwrap();
    lex.apply(&docs, &[], 1).unwrap();

    for (name, plan, expected) in &fixture.exact_cases {
        let q = Query {
            text: plan.all.join(" "),
            room: plan.room.as_deref().map(room_id),
            sender: plan.sender.as_deref().map(sender_id),
            kind: plan.field.clone(),
            has_image: plan.has_image.unwrap_or(false),
            exclude: plan.exclude.clone(),
            limit: 50,
            ..Default::default()
        };
        let res = lex.search(&q).unwrap();
        let got: Vec<u64> = res.hits.iter().map(|h| h.key).collect();
        assert_eq!(&got, expected, "contract case {name:?} failed");
        assert_eq!(res.total, expected.len(), "total mismatch in {name:?}");
    }

    // Snapshot probe: delete non-page root 4 -> page 1 [9, 8] unchanged, total drops 7 -> 6.
    let before = lex
        .search(&Query {
            text: "报销发票".into(),
            limit: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(before.total, 7);
    assert_eq!(
        before.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
        vec![9, 8]
    );

    lex.apply(&[], &[4], 2).unwrap();
    let after = lex
        .search(&Query {
            text: "报销发票".into(),
            limit: 2,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(after.total, 6);
    assert_eq!(
        after.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
        vec![9, 8]
    );

    // Verify `has_image` is distinct from OCR presence (pending OCR image root).
    let pending_ocr_root = Document {
        key: 100,
        version: 1,
        room: 1,
        sender: 10,
        time: 100,
        order: 0,
        has_image: true,
        passages: vec![Passage {
            kind: "body".into(),
            text: "报销发票".into(),
        }],
    };
    lex.apply(&[pending_ocr_root], &[], 3).unwrap();

    // Matches body + has_image: true even with zero OCR passages.
    let body_img = lex
        .search(&Query {
            text: "报销发票".into(),
            kind: Some("body".into()),
            has_image: true,
            limit: 20,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        body_img.hits.iter().map(|h| h.key).collect::<Vec<_>>(),
        vec![100, 6, 5]
    );
    // Does NOT match OCR-only query because it has no OCR passage.
    let ocr_only = lex
        .search(&Query {
            text: "报销发票".into(),
            kind: Some("ocr".into()),
            has_image: true,
            limit: 20,
            ..Default::default()
        })
        .unwrap();
    assert!(!ocr_only.hits.iter().any(|h| h.key == 100));
}

// ========================================================================
// T04 & T05: Persistence, epoch check, replay, 31-fragment root, tie-breaks
// ========================================================================

#[test]
fn t04_persistence_epoch_validation_and_idempotent_replay() {
    let dir = TempDir::new().unwrap();

    {
        let mut lex = Lexical::open(dir.path(), "epoch-alpha").unwrap();
        assert_eq!(lex.seq(), 0);
        let doc = Document {
            key: 42,
            version: 1,
            room: 7,
            sender: 3,
            time: 1_700_000_000,
            order: 1,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "星巴克咖啡".into(),
            }],
        };
        lex.apply(std::slice::from_ref(&doc), &[], 10).unwrap();
        assert_eq!(lex.seq(), 10);

        // Idempotent replay at same seq with updated version.
        let doc_v2 = Document { version: 2, ..doc };
        lex.apply(&[doc_v2], &[], 10).unwrap();
        assert_eq!(lex.seq(), 10);

        // Regressing seq must fail.
        assert!(lex.apply(&[], &[], 9).is_err());
    }

    // Reopening with wrong epoch must fail closed.
    assert!(Lexical::open(dir.path(), "epoch-beta").is_err());

    // Reopening with matching epoch restores seq and data without new writes.
    let mut lex = Lexical::open(dir.path(), "epoch-alpha").unwrap();
    assert_eq!(lex.seq(), 10);
    let res = lex
        .search(&Query {
            text: "星巴克咖啡".into(),
            limit: 10,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.total, 1);
    assert_eq!(
        res.hits,
        vec![Hit {
            key: 42,
            version: 2
        }]
    );

    // Invalid passage kind leaves published snapshot untouched.
    let bad_doc = Document {
        key: 43,
        version: 1,
        room: 7,
        sender: 3,
        time: 1_700_000_001,
        order: 1,
        has_image: false,
        passages: vec![Passage {
            kind: "unknown_kind".into(),
            text: "星巴克咖啡".into(),
        }],
    };
    assert!(lex.apply(&[bad_doc], &[42], 11).is_err());
    assert_eq!(lex.seq(), 10);
    assert_eq!(lex.num_docs(), 1);
}

#[test]
fn t05_multi_passage_31_fragments_replacement_filters_and_ties() {
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "t05-epoch").unwrap();

    // 1 root with 31 matching passages + 29 roots with 1 matching passage each = 30 distinct roots.
    let mut docs = Vec::with_capacity(30);
    docs.push(Document {
        key: 1000,
        version: 1,
        room: 1,
        sender: 1,
        time: 500,
        order: 10,
        has_image: false,
        passages: (0..31)
            .map(|i| Passage {
                kind: if i == 0 { "body" } else { "forward" }.into(),
                text: format!("星巴克第{i}条"),
            })
            .collect(),
    });
    for i in 1..30u64 {
        docs.push(Document {
            key: i,
            version: 1,
            room: (i % 3) + 1,
            sender: 1,
            time: 400, // intentional same-time ties!
            order: (i % 5) as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: "星巴克".into(),
            }],
        });
    }
    lex.apply(&docs, &[], 1).unwrap();

    let q = Query {
        text: "星巴克".into(),
        limit: 30,
        ..Default::default()
    };
    let res_dense = lex.search(&q).unwrap();
    assert_eq!(res_dense.total, 30);
    assert_eq!(res_dense.hits.len(), 30);
    assert_eq!(
        res_dense.hits[0],
        Hit {
            key: 1000,
            version: 1
        }
    );
    // Among time=400 ties, order=4 comes first, then descending key (29, 24, 19, 14, 9, 4).
    let tie_keys: Vec<u64> = res_dense.hits[1..7].iter().map(|h| h.key).collect();
    assert_eq!(tie_keys, vec![29, 24, 19, 14, 9, 4]);

    // Replace root 1000 removing all forward passages -> old children vanish automatically.
    let replaced = Document {
        key: 1000,
        version: 2,
        room: 1,
        sender: 1,
        time: 500,
        order: 10,
        has_image: false,
        passages: vec![Passage {
            kind: "body".into(),
            text: "瑞幸咖啡".into(),
        }],
    };
    lex.apply(&[replaced], &[], 2).unwrap();
    let after = lex.search(&q).unwrap();
    assert_eq!(after.total, 29);
    assert!(!after.hits.iter().any(|h| h.key == 1000));

    // Verify half-open [after, before) time bounds and i64::MIN unknown-time exclusion.
    let unknown_time_doc = Document {
        key: 2000,
        version: 1,
        room: 1,
        sender: 1,
        time: i64::MIN,
        order: 0,
        has_image: false,
        passages: vec![Passage {
            kind: "voice".into(),
            text: "星巴克".into(),
        }],
    };
    lex.apply(&[unknown_time_doc], &[], 3).unwrap();

    // Unbounded query includes unknown-time doc last.
    let all = lex
        .search(&Query {
            text: "星巴克".into(),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.total, 30);
    assert_eq!(all.hits.last().unwrap().key, 2000);

    // Bounded `before: Some(401)` excludes i64::MIN and includes time=400.
    let bounded = lex
        .search(&Query {
            text: "星巴克".into(),
            before: Some(401),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(bounded.total, 29);
    assert!(!bounded.hits.iter().any(|h| h.key == 2000));

    // Exclusive upper bound `before: Some(400)` excludes time=400.
    let excl = lex
        .search(&Query {
            text: "星巴克".into(),
            before: Some(400),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(excl.total, 0);

    // Inclusive lower bound `after: Some(400)` includes time=400.
    let incl = lex
        .search(&Query {
            text: "星巴克".into(),
            after: Some(400),
            before: Some(401),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(incl.total, 29);

    // Separate passages in same kind block zero-slop phrase but match AND.
    let split_doc = Document {
        key: 3000,
        version: 1,
        room: 9,
        sender: 9,
        time: 900,
        order: 0,
        has_image: false,
        passages: vec![
            Passage {
                kind: "file".into(),
                text: "星巴".into(),
            },
            Passage {
                kind: "file".into(),
                text: "巴克".into(),
            },
        ],
    };
    lex.apply(&[split_doc], &[], 4).unwrap();
    assert_eq!(
        lex.search(&Query {
            text: "星巴克".into(),
            kind: Some("file".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap()
        .total,
        0
    );
    assert_eq!(
        lex.search(&Query {
            text: "星巴 巴克".into(),
            kind: Some("file".into()),
            limit: 10,
            ..Default::default()
        })
        .unwrap()
        .total,
        1
    );

    // Relevance mode produces exact same total/facets and valid deterministic hits.
    let rel = lex
        .search(&Query {
            text: "星巴克".into(),
            limit: 10,
            relevance: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(rel.total, 30);
    assert_eq!(rel.hits.len(), 10);
    assert_eq!(rel.facets, all.facets);

    // limit == 0 returns empty hits but exact total and facets.
    let count_only = lex
        .search(&Query {
            text: "星巴克".into(),
            limit: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(count_only.total, 30);
    assert_eq!(count_only.facets, all.facets);
    assert!(count_only.hits.is_empty());
}

#[test]
fn t01_t04_t05_edge_cases_spans_all_kinds_and_rebuild_stability() {
    // 1. Spans: `101` must NOT highlight prefix of `1010`; multi-clause & overlapping union.
    let text = "在A座1010室和A座101室";
    let sp = spans(text, "101").unwrap();
    assert_eq!(sp.len(), 1);
    assert_eq!(&text[sp[0].0..sp[0].1], "101");
    assert!(sp[0].0 > text.find("1010").unwrap());

    let text2 = "差旅报销与电子发票";
    let sp2 = spans(text2, "报销 发票").unwrap();
    assert_eq!(sp2.len(), 2);
    assert_eq!(&text2[sp2[0].0..sp2[0].1], "报销");
    assert_eq!(&text2[sp2[1].0..sp2[1].1], "发票");

    let sp3 = spans("星巴克", "星巴 巴克").unwrap();
    assert_eq!(sp3, vec![(0, 9)]);

    // 2. All 5 passage kinds + multi-clause exclude + sparse room IDs + batch coalescing.
    let dir_a = TempDir::new().unwrap();
    let mut lex_a = Lexical::open(dir_a.path(), "edge-epoch").unwrap();
    let kinds = ["body", "ocr", "forward", "voice", "file"];
    let sparse_rooms = [10u64, 1_000_000_000, 2_500_000_000, u64::MAX - 5, 42];

    let mut surviving = Vec::new();
    for (i, (&kind, &room)) in kinds.iter().zip(sparse_rooms.iter()).enumerate() {
        let key = (i as u64) + 1;
        let old_doc = Document {
            key,
            version: 1,
            room,
            sender: 100 + key,
            time: 5000,
            order: (i % 2) as i64,
            has_image: i % 2 == 0,
            passages: vec![Passage {
                kind: kind.into(),
                text: "旧文本".into(),
            }],
        };
        let new_doc = Document {
            version: 2,
            passages: vec![Passage {
                kind: kind.into(),
                text: format!("发票测试{kind}"),
            }],
            ..old_doc
        };
        // Duplicate key within same batch -> must coalesce to version 2 without duplication.
        lex_a.apply(&[old_doc, new_doc.clone()], &[], key).unwrap();
        surviving.push(new_doc);
    }
    // Add and then delete a root with multi-clause exclude target; replay tombstone idempotently.
    let doomed = Document {
        key: 99,
        version: 1,
        room: 10,
        sender: 1,
        time: 9999,
        order: 9,
        has_image: true,
        passages: vec![Passage {
            kind: "body".into(),
            text: "发票测试 草稿".into(),
        }],
    };
    lex_a.apply(&[doomed], &[], 10).unwrap();
    assert_eq!(
        lex_a
            .search(&Query {
                text: "发票测试".into(),
                exclude: Some("作废 草稿".into()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .total,
        5
    );
    lex_a.apply(&[], &[99], 11).unwrap();
    lex_a.apply(&[], &[99], 11).unwrap(); // idempotent tombstone replay
    assert_eq!(lex_a.num_docs(), 5);

    // Verify each kind individually and single-room fast path.
    for (i, (&kind, &room)) in kinds.iter().zip(sparse_rooms.iter()).enumerate() {
        let r = lex_a
            .search(&Query {
                text: "发票测试".into(),
                kind: Some(kind.into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(r.total, 1);
        assert_eq!(
            r.hits,
            vec![Hit {
                key: (i as u64) + 1,
                version: 2
            }]
        );
        assert_eq!(r.facets.get(&room).copied(), Some(1));

        let single_room = lex_a
            .search(&Query {
                text: "发票测试".into(),
                room: Some(room),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(single_room.total, 1);
        assert_eq!(single_room.facets.len(), 1);
        assert_eq!(single_room.facets.get(&room).copied(), Some(1));
    }

    // 3. Rebuild stability: reverse insertion order in a single segment must yield identical
    // exact totals, facets, and chronological hit ordering.
    let dir_b = TempDir::new().unwrap();
    let mut lex_b = Lexical::open(dir_b.path(), "edge-epoch").unwrap();
    surviving.reverse();
    lex_b.apply(&surviving, &[], 11).unwrap();

    let q = Query {
        text: "发票测试".into(),
        limit: 10,
        ..Default::default()
    };
    assert_eq!(lex_a.search(&q).unwrap(), lex_b.search(&q).unwrap());
}

#[test]
fn no_merge_policy_and_small_segment_compaction() {
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "compact-epoch").unwrap();
    let n = (COMPACT_SEGMENT_THRESHOLD + 3) as u64;
    for i in 1..=n {
        let doc = Document {
            key: i,
            version: 1,
            room: 1,
            sender: 1,
            time: 1_700_000_000 + i as i64,
            order: i as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: format!("测试紧凑段合并文档 {i}"),
            }],
        };
        lex.apply(&[doc], &[], i).unwrap();
    }
    // NoMergePolicy ensures small commits never spawn uncontrolled background merges.
    assert_eq!(lex.num_segments(), n as usize);
    assert_eq!(lex.num_docs(), n);

    // Explicit synchronous compaction collapses all small segments cleanly into one.
    let merged = lex.compact_small_segments().unwrap();
    assert_eq!(merged, n as usize);
    assert_eq!(lex.num_segments(), 1);
    assert_eq!(lex.num_docs(), n);
    assert_eq!(lex.seq(), n);

    // Reopen verifies authoritative CommitMeta payload survived compaction intact.
    drop(lex);
    let reopened = Lexical::open(dir.path(), "compact-epoch").unwrap();
    assert_eq!(reopened.num_segments(), 1);
    assert_eq!(reopened.num_docs(), n);
    assert_eq!(reopened.seq(), n);
    let hits = reopened
        .search(&Query {
            text: "紧凑段合并".into(),
            limit: 50,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hits.total, n as usize);
}

#[test]
fn compact_small_segments_does_not_snowball_larger_band_with_tiny_segments() {
    let dir = tempfile::tempdir().unwrap();
    let mut lex = Lexical::open(dir.path(), "no-snowball-epoch").unwrap();

    // Create 1 Band-1 segment (160 docs -> merge initial per-thread segments into a single
    // 160-doc Band-1 segment in [32, 1_024)).
    let batch: Vec<Document> = (1..=160u64)
        .map(|i| Document {
            key: i,
            version: 1,
            room: 1,
            sender: 1,
            time: 1_700_000_000 + i as i64,
            order: i as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: format!("中段批量文档 {i}"),
            }],
        })
        .collect();
    lex.apply(&batch, &[], 160).unwrap();
    let initial_ids: Vec<SegmentId> = lex
        .index
        .searchable_segment_metas()
        .unwrap()
        .into_iter()
        .map(|m| m.id())
        .collect();
    if initial_ids.len() > 1 {
        let w = lex.writer.get_mut().unwrap();
        let _ = w.merge(&initial_ids).wait().unwrap();
        let _ = w.garbage_collect_files().wait().unwrap();
        lex.reader.reload().unwrap();
        lex.published.searcher = lex.reader.searcher();
    }
    assert_eq!(lex.num_segments(), 1);
    let band1_seg_id = lex.index.searchable_segment_metas().unwrap()[0].id();

    // Add 31 tiny 1-doc Band-0 segments (total segments = 32, but Band-0 has only 31 < 32).
    for i in 161..=191u64 {
        let doc = Document {
            key: i,
            version: 1,
            room: 1,
            sender: 1,
            time: 1_700_000_000 + i as i64,
            order: i as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: format!("实时小段 {i}"),
            }],
        };
        lex.apply(&[doc], &[], i).unwrap();
    }
    assert_eq!(lex.num_segments(), 32);

    // Disjoint bands must NOT drag the 160-doc Band-1 segment into a merge with 31 tiny segments.
    let merged = lex.compact_small_segments().unwrap();
    assert_eq!(merged, 0);
    assert_eq!(lex.num_segments(), 32);
    assert!(
        lex.index
            .searchable_segment_metas()
            .unwrap()
            .iter()
            .any(|m| m.id() == band1_seg_id),
        "Band-1 segment must remain untouched"
    );

    // One more tiny commit brings Band-0 to 32 -> merges ONLY the 32 tiny segments, still
    // leaving the 160-doc Band-1 segment completely untouched.
    let doc = Document {
        key: 192,
        version: 1,
        room: 1,
        sender: 1,
        time: 1_700_000_192,
        order: 192,
        has_image: false,
        passages: vec![Passage {
            kind: "body".into(),
            text: "实时小段 192".into(),
        }],
    };
    lex.apply(&[doc], &[], 192).unwrap();
    let merged2 = lex.compact_small_segments().unwrap();
    assert_eq!(merged2, 32);
    assert_eq!(lex.num_segments(), 2);
    assert!(
        lex.index
            .searchable_segment_metas()
            .unwrap()
            .iter()
            .any(|m| m.id() == band1_seg_id),
        "Band-1 segment must not be rewritten when Band-0 compacts"
    );
}

#[test]
fn kind_mask_single_pass_faceting_across_segments_and_writer() {
    let dir = TempDir::new().unwrap();
    {
        // Commit across multiple segments via LexicalWriter::apply to exercise both
        // apply_ops_with_writer deduplication and cross-segment kind_mask merging.
        let mut writer = Lexical::open_incremental(dir.path(), "kind-mask-epoch").unwrap();
        let seg1 = vec![
            // Single-kind Body (plus punctuation-only OCR passage that emits zero tokens ->
            // must STILL be counted as single-kind Body only!).
            Document {
                key: 1,
                version: 1,
                room: 1,
                sender: 1,
                time: 100,
                order: 1,
                has_image: true,
                passages: vec![
                    Passage {
                        kind: "body".into(),
                        text: "报销发票".into(),
                    },
                    Passage {
                        kind: "ocr".into(),
                        text: "   ...!!!   ".into(),
                    },
                ],
            },
            // Single-kind OCR
            Document {
                key: 2,
                version: 1,
                room: 1,
                sender: 2,
                time: 101,
                order: 1,
                has_image: true,
                passages: vec![Passage {
                    kind: "ocr".into(),
                    text: "电子报销发票".into(),
                }],
            },
        ];
        writer.apply(&seg1, &[], 1).unwrap();

        let seg2 = vec![
            // Single-kind Voice
            Document {
                key: 3,
                version: 1,
                room: 2,
                sender: 1,
                time: 102,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "voice".into(),
                    text: "记得提交报销发票".into(),
                }],
            },
            // Single-kind File
            Document {
                key: 4,
                version: 1,
                room: 2,
                sender: 2,
                time: 103,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "file".into(),
                    text: "2026报销发票.pdf".into(),
                }],
            },
        ];
        writer.apply(&seg2, &[], 2).unwrap();

        let seg3 = vec![
            // Multi-kind Body + Forward
            Document {
                key: 5,
                version: 1,
                room: 3,
                sender: 3,
                time: 104,
                order: 1,
                has_image: false,
                passages: vec![
                    Passage {
                        kind: "body".into(),
                        text: "转发记录".into(),
                    },
                    Passage {
                        kind: "forward".into(),
                        text: "请查收报销发票".into(),
                    },
                ],
            },
            // Single-kind Body (second body-only doc)
            Document {
                key: 6,
                version: 1,
                room: 3,
                sender: 3,
                time: 105,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "报销发票已收到".into(),
                }],
            },
        ];
        writer.apply(&seg3, &[], 3).unwrap();
        assert_eq!(writer.seq(), 3);
    }

    let ro = LexicalReadOnly::open(dir.path(), "kind-mask-epoch").unwrap();
    assert_eq!(ro.seq(), 3);
    assert_eq!(ro.num_docs(), 6);

    let q = Query {
        text: "报销发票".into(),
        limit: 20,
        ..Default::default()
    };
    let res = ro.search(&q).unwrap();
    assert_eq!(res.total, 6);
    // Body=0 (docs 1, 6), Ocr=1 (doc 2), Forward=2 (none single-kind), Voice=3 (doc 3), File=4 (doc 4).
    assert_eq!(res.single_kind_counts, [2, 1, 0, 1, 1]);
    // Only doc 5 is multi-kind (Body bit 0 | Forward bit 2 = 0b00101).
    let expected_multi =
        (1u8 << (SourceKind::Body as u8)) | (1u8 << (SourceKind::Forward as u8));
    assert_eq!(res.multi_kind_mask, expected_multi);

    // Relevance mode produces identical kind facets.
    let rel = ro
        .search(&Query {
            relevance: true,
            ..q.clone()
        })
        .unwrap();
    assert_eq!(rel.single_kind_counts, res.single_kind_counts);
    assert_eq!(rel.multi_kind_mask, res.multi_kind_mask);

    // FACET_NONE skips reading kind_mask and leaves defaults.
    let no_facets = ro.search_with_facets(&q, FACET_NONE).unwrap();
    assert_eq!(no_facets.total, 6);
    assert!(no_facets.day_facets.is_empty());
    assert_eq!(no_facets.single_kind_counts, [0; 5]);
    assert_eq!(no_facets.multi_kind_mask, 0);

    // FACET_KIND alone computes kind facets without room/sender/month/day facets.
    let kind_only = ro.search_with_facets(&q, FACET_KIND).unwrap();
    assert_eq!(kind_only.total, 6);
    assert!(kind_only.facets.is_empty());
    assert!(kind_only.sender_facets.is_empty());
    assert!(kind_only.month_facets.is_empty());
    assert!(kind_only.day_facets.is_empty());
    assert_eq!(kind_only.single_kind_counts, [2, 1, 0, 1, 1]);
    assert_eq!(kind_only.multi_kind_mask, expected_multi);
}

#[test]
fn fts5_mixed_clause_v1_codec_and_sqlite_matching() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE t USING fts5(body_pair, body_unit, tokenize='ascii');",
    )
    .unwrap();

    let passages = [
        "星巴克咖啡热拿铁",                 // rowid 1: Chinese multi-char phrase
        "喝茶聊天",                         // rowid 2: single-char Han unit `茶`
        "在 A 座 101 室讨论 v2.1 发布草稿", // rowid 3: ASCII/number mixed + exclude target `草稿`
        "在A座1010室讨论v2.1正式发布",      // rowid 4: `1010` must NOT match `101`
        "星巴，巴克分离测试",               // rowid 5: hard boundary between `星巴` and `巴克`
        "星巴克咖啡作废订单",               // rowid 6: exclude target `作废`
    ];
    for (idx, text) in passages.iter().enumerate() {
        let (pair_s, unit_s) = fts5_encode_passage(text);
        // Every encoded token must be pure lowercase ASCII alphanumeric.
        for tok in pair_s.split_whitespace().chain(unit_s.split_whitespace()) {
            assert!(
                tok.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
                "unexpected non-alnum FTS5 token {tok:?}"
            );
        }
        conn.execute(
            "INSERT INTO t(rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
            rusqlite::params![(idx + 1) as i64, pair_s, unit_s],
        )
        .unwrap();
    }

    let query_ids = |text: &str, exclude: Option<&str>| -> Vec<i64> {
        let expr =
            fts5_compile_match_expr(text, exclude, &["body_pair"], &["body_unit"]).unwrap();
        let mut stmt = conn
            .prepare("SELECT rowid FROM t WHERE t MATCH ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([expr], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };

    // 1. Multi-char Chinese phrase
    assert_eq!(query_ids("星巴克咖啡", None), vec![1, 6]);
    // 2. Single-char Han unit
    assert_eq!(query_ids("茶", None), vec![2]);
    // 3. Mixed ASCII + Han + digit bridged phrase and connector token `v2.1`
    assert_eq!(query_ids("\"A 座 101\"", None), vec![3]);
    assert_eq!(query_ids("101", None), vec![3]); // must NOT match 1010 in rowid 4!
    assert_eq!(query_ids("v2.1", None), vec![3, 4]);
    // 4. Hard boundary blocks cross-punctuation phrase but allows AND of separate clauses
    assert_eq!(query_ids("星巴克", None), vec![1, 6]); // NOT rowid 5!
    assert_eq!(query_ids("星巴 巴克", None), vec![1, 5, 6]);
    // 5. NOT exclusions (single and multi-clause)
    assert_eq!(query_ids("星巴克咖啡", Some("作废")), vec![1]);
    assert_eq!(query_ids("v2.1", Some("作废 草稿")), vec![4]);
    assert_eq!(query_ids("v2.1", Some("   ")), vec![3, 4]);

    // 6. Multi-column filter `{title_pair body_pair}` / `{title_unit body_unit}`
    conn.execute_batch(
        "CREATE VIRTUAL TABLE tm USING fts5(title_pair, body_pair, title_unit, body_unit, tokenize='ascii');",
    )
    .unwrap();
    let multi_rows = [
        (1i64, "报销指南", "电子发票说明"),
        (2i64, "星巴", "巴克"), // split across columns: must NOT match phrase `星巴克`!
        (3i64, "杂项", "星巴克作废"),
    ];
    for (id, title, body) in multi_rows {
        let (tp, tu) = fts5_encode_passage(title);
        let (bp, bu) = fts5_encode_passage(body);
        conn.execute(
            "INSERT INTO tm(rowid, title_pair, body_pair, title_unit, body_unit) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, tp, bp, tu, bu],
        )
        .unwrap();
    }
    let query_multi = |text: &str, exclude: Option<&str>| -> Vec<i64> {
        let expr = fts5_compile_match_expr(
            text,
            exclude,
            &["title_pair", "body_pair"],
            &["title_unit", "body_unit"],
        )
        .unwrap();
        let mut stmt = conn
            .prepare("SELECT rowid FROM tm WHERE tm MATCH ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([expr], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(query_multi("报销 发票", None), vec![1]);
    assert_eq!(query_multi("星巴克", None), vec![3]);
    assert_eq!(query_multi("星巴克", Some("作废")), Vec::<i64>::new());
    assert_eq!(query_multi("杂", None), vec![3]);

    // 7. Golden mixed-script fixture parity: every single clause in tantivy-mixed-fixtures.json
    // must match the exact same document IDs in SQLite FTS5 as in Tantivy!
    #[derive(Deserialize)]
    struct MixedFixture {
        passages: Vec<String>,
        clauses: Vec<(String, Vec<usize>)>,
    }
    let fixture_json = include_str!("../../../../docs/tantivy-mixed-fixtures.json");
    let fixture: MixedFixture = serde_json::from_str(fixture_json).unwrap();
    conn.execute_batch(
        "CREATE VIRTUAL TABLE golden USING fts5(body_pair, body_unit, tokenize='ascii');",
    )
    .unwrap();
    for (idx, p) in fixture.passages.iter().enumerate() {
        let (pair_s, unit_s) = fts5_encode_passage(p);
        conn.execute(
            "INSERT INTO golden(rowid, body_pair, body_unit) VALUES (?1, ?2, ?3)",
            rusqlite::params![idx as i64, pair_s, unit_s],
        )
        .unwrap();
    }
    for (clause, expected_ids) in &fixture.clauses {
        let expr =
            fts5_compile_match_expr(clause, None, &["body_pair"], &["body_unit"]).unwrap();
        let mut stmt = conn
            .prepare("SELECT rowid FROM golden WHERE golden MATCH ?1 ORDER BY rowid")
            .unwrap();
        let got: Vec<usize> = stmt
            .query_map([expr], |row| row.get::<_, i64>(0))
            .unwrap()
            .map(|r| r.unwrap() as usize)
            .collect();
        assert_eq!(
            &got, expected_ids,
            "SQLite FTS5 mismatch vs golden fixture for clause {clause:?}"
        );
    }

    // 8. Oversized token fallback keeps normal terms searchable.
    let huge = format!(
        "前缀报销 {} 后缀发票",
        "x".repeat(MAX_ENCODED_TERM_BYTES + 200)
    );
    let (hp, hu) = fts5_encode_passage(&huge);
    assert!(!hp.is_empty());
    assert!(!hu.is_empty());
}

#[test]
fn relevance_cursor_parses_hex_bits_and_paginates_without_overlap() {
    // Direct round-trip for float bits with hex letters (0x3fc00000 == 1.5f32)
    // and numeric-only hex digits (0x40000000 == 2.0f32, which differs from decimal 40_000_000).
    let cur_hex = format!("r:{:08x}:100:2:3", 1.5_f32.to_bits());
    assert_eq!(parse_rel_cursor(&cur_hex).unwrap(), (0x3fc0_0000, 100, 2, 3));

    let cur_num = format!("r:{:08x}:200:4:5", 2.0_f32.to_bits());
    assert_eq!(cur_num, "r:40000000:200:4:5");
    assert_eq!(parse_rel_cursor(&cur_num).unwrap(), (0x4000_0000, 200, 4, 5));

    assert!(parse_rel_cursor("r:3fc0:100:2:3").is_err());
    assert!(parse_rel_cursor("r:+0000001:100:2:3").is_err());
    assert!(parse_rel_cursor("r:zzzzzzzz:100:2:3").is_err());

    // End-to-end relevance pagination across multiple pages.
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "rel-cursor-epoch").unwrap();
    let mut docs = Vec::new();
    for i in 1..=12u64 {
        let reps = ((i - 1) % 4) + 1;
        let filler = "噪声".repeat((i as usize % 5) * 3);
        let text = format!("{}{filler}", "星巴克 ".repeat(reps as usize));
        docs.push(Document {
            key: i,
            version: 1,
            room: 1,
            sender: 10,
            time: 1_700_000_000 + (i as i64) * 10,
            order: i as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text,
            }],
        });
    }
    lex.apply(&docs, &[], 1).unwrap();
    drop(lex);

    let ro = LexicalReadOnly::open(dir.path(), "rel-cursor-epoch").unwrap();
    let all = ro
        .search(&Query {
            text: "星巴克".into(),
            limit: 50,
            relevance: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(all.total, 12);
    assert_eq!(all.hits.len(), 12);

    let page_query = Query {
        text: "星巴克".into(),
        limit: 3,
        relevance: true,
        ..Default::default()
    };
    let mut cursor: Option<String> = None;
    let mut seen_keys = std::collections::HashSet::new();
    let mut paginated_hits = Vec::new();
    let mut saw_hex_letter_cursor = false;
    loop {
        let page = ro.search_cursor(&page_query, cursor.as_deref()).unwrap();
        assert_eq!(page.total, 12);
        for h in &page.hits {
            assert!(
                seen_keys.insert(h.key),
                "duplicate key {} returned across relevance pages",
                h.key
            );
        }
        paginated_hits.extend(page.hits);
        if let Some(ref c) = page.next_cursor {
            let score_hex = c.split(':').nth(1).unwrap();
            assert_eq!(score_hex.len(), 8);
            if score_hex
                .bytes()
                .any(|b| matches!(b, b'a'..=b'f' | b'A'..=b'F'))
            {
                saw_hex_letter_cursor = true;
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert!(
        saw_hex_letter_cursor,
        "expected at least one BM25 score cursor containing hex letters a-f"
    );
    assert_eq!(paginated_hits, all.hits);
}

#[test]
fn smart_mode_tolerates_insertions_reordering_typos_st_variants_and_punctuation() {
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "smart-lexical-epoch").unwrap();
    let doc = |key: u64, room: u64, text: &str| Document {
        key,
        version: 1,
        room,
        sender: 1,
        time: 1_700_000_000 + key as i64,
        order: key as i64,
        has_image: false,
        passages: vec![Passage {
            kind: "body".into(),
            text: text.into(),
        }],
    };

    let docs = vec![
        doc(1, 10, "请把报销发票发我一下"),
        doc(2, 10, "报销的发票已经寄出了"),
        doc(3, 10, "发票报销流程在哪看"),
        doc(4, 10, "报销发飘是识别错字"),
        doc(5, 10, "保销发票开头错字"),
        doc(6, 10, "报消发票中间错字"),
        doc(7, 10, "那张发票先放桌子上"),
        doc(8, 20, "我的身份证号码记一下"),
        doc(9, 20, "这个软件非常顺手"),
        doc(10, 20, "昨天去北京吃了四季民福烤鸭"),
        doc(11, 20, "东京新宿 Hyatt 酒店订好了 Docker 也在跑"),
        doc(12, 20, "订单号 2025 已经确认 ai 接口正常"),
        doc(13, 30, "喝了一杯星巴克美式"),
        doc(14, 30, "北京烤鸭真好吃"),
        doc(15, 30, "北京旅游烤鸭攻略全集"),
    ];
    lex.apply(&docs, &[], 1).unwrap();

    // 1. 4-char smart query catches exact, inserted char, reordered, start/end/middle 1-char typo,
    //    ranks exact #1, and rejects unrelated single-word `那张发票` (doc 7).
    let res = lex
        .search(&Query {
            text: "报销发票".into(),
            limit: 20,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    let keys: Vec<u64> = res.hits.iter().map(|h| h.key).collect();
    assert_eq!(keys[0], 1, "exact match must rank first");
    for expected in [1, 2, 3, 4, 5, 6] {
        assert!(keys.contains(&expected), "expected doc {expected} in {keys:?}");
    }
    assert!(!keys.contains(&7), "unrelated single-word doc 7 must not match");

    // 2. Quoted `"报销发票"` stays strictly exact even in Smart mode.
    let quoted = lex
        .search(&Query {
            text: "\"报销发票\"".into(),
            limit: 20,
            relevance: false,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(quoted.hits.iter().map(|h| h.key).collect::<Vec<_>>(), vec![1]);

    // 3. Simplified <-> Traditional query-time folding (zero index rebuild).
    let trad = lex
        .search(&Query {
            text: "軟件".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(trad.hits.iter().map(|h| h.key).collect::<Vec<_>>(), vec![9]);

    let st_id = lex
        .search(&Query {
            text: "身份証號".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(st_id.hits.iter().map(|h| h.key).collect::<Vec<_>>(), vec![8]);

    // 4. Long natural Chinese query matches without segmentation or embeddings.
    let long_q = lex
        .search(&Query {
            text: "上次去北京吃的烤鸭店？".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert!(
        long_q.hits.iter().any(|h| h.key == 10),
        "long query should match doc 10, got {:?}",
        long_q.hits
    );

    // 5. Pure punctuation yields 0 hits cleanly (no parse error) in Smart mode.
    let punct_only = lex
        .search(&Query {
            text: "？？？！！！".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(punct_only.total, 0);

    // 6. ASCII typo tolerance (len >= 4) including transposition, while digits & short ASCII stay exact.
    let hyat = lex
        .search(&Query {
            text: "hyat".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(hyat.hits.iter().map(|h| h.key).collect::<Vec<_>>(), vec![11]);

    let dokcer = lex
        .search(&Query {
            text: "dokcer".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(dokcer.hits.iter().map(|h| h.key).collect::<Vec<_>>(), vec![11]);

    let num_exact = lex
        .search(&Query {
            text: "2024".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(num_exact.total, 0, "digits must stay exact");

    let short_ascii = lex
        .search(&Query {
            text: "at".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(short_ascii.total, 0, "short ASCII <= 3 chars must stay exact");

    // 7. 3-char typo rescues cleanly in fallback tier (`身分证` -> `身份证`, `星吧克` -> `星巴克`).
    let fb_id = lex
        .search(&Query {
            text: "身分证".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            fallback: true,
            ..Default::default()
        })
        .unwrap();
    assert!(fb_id.hits.iter().any(|h| h.key == 8));

    let fb_sbux = lex
        .search(&Query {
            text: "星吧克".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            fallback: true,
            ..Default::default()
        })
        .unwrap();
    assert!(fb_sbux.hits.iter().any(|h| h.key == 13));

    // 8. Multi-clause quorum (3 clauses -> >= 2 match) ranks full 3/3 match above 2/3 match.
    let multi = lex
        .search(&Query {
            text: "北京 烤鸭 攻略".into(),
            limit: 10,
            relevance: true,
            mode: SearchMode::Smart,
            ..Default::default()
        })
        .unwrap();
    let multi_keys: Vec<u64> = multi.hits.iter().map(|h| h.key).collect();
    assert_eq!(multi_keys[0], 15, "3/3 clause match must rank first");
    assert!(multi_keys.contains(&14), "2/3 clause match doc 14 must also match");
    assert!(multi_keys.contains(&10), "2/3 clause match doc 10 must also match");

    // 9. Smart highlighting covers relaxed bigrams, S/T variants, and fuzzy ASCII.
    let sp_ins = spans_for_mode("请把报销的发票发我", "报销发票", SearchMode::Smart).unwrap();
    let matched_pieces: Vec<&str> = sp_ins.iter().map(|&(s, e)| &"请把报销的发票发我"[s..e]).collect();
    assert!(matched_pieces.contains(&"报销") && matched_pieces.contains(&"发票"));

    let sp_st = spans_for_mode("这个软件不错", "軟件", SearchMode::Smart).unwrap();
    assert_eq!(sp_st.iter().map(|&(s, e)| &"这个软件不错"[s..e]).collect::<Vec<_>>(), vec!["软件"]);

    let sp_fuzzy = spans_for_mode("新宿 Hyatt 订好了", "hyat", SearchMode::Smart).unwrap();
    assert_eq!(
        sp_fuzzy.iter().map(|&(s, e)| &"新宿 Hyatt 订好了"[s..e]).collect::<Vec<_>>(),
        vec!["Hyatt"]
    );
}

#[test]
fn smart_mode_min_should_match_paginates_and_respects_room_and_time_filters() {
    let dir = TempDir::new().unwrap();
    let mut lex = Lexical::open(dir.path(), "smart-seek-epoch").unwrap();
    let mut docs = Vec::new();
    for i in 1u64..=20 {
        let room = if i % 2 == 0 { 100 } else { 200 };
        let text = match i % 4 {
            0 => "报销发票完整匹配",
            1 => "报销的发票插字匹配",
            2 => "发票报销倒序匹配",
            _ => "那张发票无关消息",
        };
        docs.push(Document {
            key: i,
            version: 1,
            room,
            sender: 1,
            time: 1_700_000_000 + (i as i64) * 60,
            order: i as i64,
            has_image: false,
            passages: vec![Passage {
                kind: "body".into(),
                text: text.into(),
            }],
        });
    }
    lex.apply(&docs, &[], 1).unwrap();
    drop(lex);

    let ro = LexicalReadOnly::open(dir.path(), "smart-seek-epoch").unwrap();
    let q = Query {
        text: "报销发票".into(),
        room: Some(100),
        after: Some(1_700_000_000 + 2 * 60),
        before: Some(1_700_000_000 + 19 * 60),
        limit: 3,
        relevance: true,
        mode: SearchMode::Smart,
        ..Default::default()
    };

    // Full unpaged set for comparison.
    let mut full_q = q.clone();
    full_q.limit = 50;
    let full = ro.search(&full_q).unwrap();
    // Room 100 = even keys in 2..=18 -> 2,4,6,8,10,12,14,16,18 (9 docs, all match 报销发票 or 发票报销).
    assert_eq!(full.total, 9);
    // Exact `报销发票` (multiples of 4: 4,8,12,16) must all rank before `发票报销` (2,6,10,14,18).
    for h in &full.hits[..4] {
        assert_eq!(h.key % 4, 0, "exact hits should occupy top 4, got {:?}", full.hits);
    }

    // Cursor pagination across pages must reproduce `full.hits` with zero duplicates or gaps.
    let mut cursor: Option<String> = None;
    let mut collected = Vec::new();
    loop {
        let page = ro.search_cursor(&q, cursor.as_deref()).unwrap();
        assert_eq!(page.total, full.total);
        collected.extend(page.hits);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(collected, full.hits);
}

#[test]
fn day_and_month_facets_respect_timezone_and_facet_mask() {
    // 2026-03-31 20:00:00 UTC -> UTC+8 is 2026-04-01 04:00:00, UTC-5 is 2026-03-31 15:00:00.
    let ts_mar31_20utc: i64 = 1_774_987_200;
    // 2026-04-01 01:00:00 UTC -> UTC+8 is 2026-04-01 09:00:00, UTC-5 is 2026-03-31 20:00:00.
    let ts_apr01_01utc: i64 = 1_775_005_200;
    // 2026-04-01 12:00:00 UTC -> 2026-04-01 in UTC, UTC+8, and UTC-5.
    let ts_apr01_12utc: i64 = 1_775_044_800;
    // 2024-02-29 23:30:00 UTC -> leap day in UTC, 2024-03-01 at UTC+1.
    let ts_leap_2330utc: i64 = 1_709_249_400;

    // Direct helper checks across midnight, month, leap-day, clamping, and i64::MIN sentinel.
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_mar31_20utc, 0).as_deref(),
        Some("2026-03-31")
    );
    assert_eq!(
        unix_secs_to_month_string_with_tz(ts_mar31_20utc, 0).as_deref(),
        Some("2026-03")
    );
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_mar31_20utc, 480).as_deref(),
        Some("2026-04-01")
    );
    assert_eq!(
        unix_secs_to_month_string_with_tz(ts_mar31_20utc, 480).as_deref(),
        Some("2026-04")
    );
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_apr01_01utc, -300).as_deref(),
        Some("2026-03-31")
    );
    assert_eq!(
        unix_secs_to_month_string_with_tz(ts_apr01_01utc, -300).as_deref(),
        Some("2026-03")
    );
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_leap_2330utc, 0).as_deref(),
        Some("2024-02-29")
    );
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_leap_2330utc, 60).as_deref(),
        Some("2024-03-01")
    );
    assert_eq!(unix_secs_to_day_string_with_tz(i64::MIN, 480), None);
    assert_eq!(unix_secs_to_month_string_with_tz(i64::MIN, -480), None);
    // Clamping to [-840, 840] (UTC-14..UTC+14): 2026-04-01 12:00 UTC + 14h = 2026-04-02 02:00.
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_apr01_12utc, 99_999).as_deref(),
        Some("2026-04-02")
    );
    assert_eq!(
        unix_secs_to_day_string_with_tz(ts_apr01_12utc, -99_999).as_deref(),
        Some("2026-03-31")
    );

    let dir = TempDir::new().unwrap();
    {
        let mut writer = Lexical::open_incremental(dir.path(), "day-facet-epoch").unwrap();
        let seg1 = vec![
            Document {
                key: 1,
                version: 1,
                room: 10,
                sender: 1,
                time: ts_mar31_20utc,
                order: 1,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "时区日历测试".into(),
                }],
            },
            Document {
                key: 2,
                version: 1,
                room: 10,
                sender: 1,
                time: ts_apr01_01utc,
                order: 2,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "时区日历测试".into(),
                }],
            },
        ];
        writer.apply(&seg1, &[], 1).unwrap();

        // Second segment verifies cross-segment day/month merge parity and i64::MIN handling.
        let seg2 = vec![
            Document {
                key: 3,
                version: 1,
                room: 10,
                sender: 2,
                time: ts_apr01_12utc,
                order: 3,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "时区日历测试".into(),
                }],
            },
            Document {
                key: 4,
                version: 1,
                room: 10,
                sender: 2,
                time: i64::MIN,
                order: 4,
                has_image: false,
                passages: vec![Passage {
                    kind: "body".into(),
                    text: "时区日历测试".into(),
                }],
            },
        ];
        writer.apply(&seg2, &[], 2).unwrap();
    }

    let ro = LexicalReadOnly::open(dir.path(), "day-facet-epoch").unwrap();
    let base_q = Query {
        text: "时区日历测试".into(),
        limit: 2,
        ..Default::default()
    };

    // UTC (tz=0)
    let utc = ro.search(&base_q).unwrap();
    assert_eq!(utc.total, 4);
    assert_eq!(
        utc.day_facets,
        BTreeMap::from([
            ("2026-03-31".to_string(), 1),
            ("2026-04-01".to_string(), 2),
        ])
    );
    assert_eq!(
        utc.month_facets,
        BTreeMap::from([("2026-03".to_string(), 1), ("2026-04".to_string(), 2)])
    );

    // UTC+8 (tz=480): doc 1 shifts across midnight into 2026-04-01 / 2026-04.
    let plus8_q = Query {
        tz_offset_mins: 480,
        ..base_q.clone()
    };
    let plus8 = ro.search(&plus8_q).unwrap();
    assert_eq!(plus8.total, 4);
    assert_eq!(
        plus8.day_facets,
        BTreeMap::from([("2026-04-01".to_string(), 3)])
    );
    assert_eq!(
        plus8.month_facets,
        BTreeMap::from([("2026-04".to_string(), 3)])
    );
    // Ranking and chronological cursor stay raw UTC regardless of tz_offset_mins.
    assert_eq!(plus8.hits, utc.hits);
    assert_eq!(plus8.next_cursor, utc.next_cursor);

    // UTC-5 (tz=-300): doc 2 shifts back across midnight into 2026-03-31 / 2026-03.
    let minus5_q = Query {
        tz_offset_mins: -300,
        relevance: true,
        ..base_q.clone()
    };
    let minus5 = ro.search(&minus5_q).unwrap();
    assert_eq!(minus5.total, 4);
    assert_eq!(
        minus5.day_facets,
        BTreeMap::from([
            ("2026-03-31".to_string(), 2),
            ("2026-04-01".to_string(), 1),
        ])
    );
    assert_eq!(
        minus5.month_facets,
        BTreeMap::from([("2026-03".to_string(), 2), ("2026-04".to_string(), 1)])
    );

    // Selective masks: FACET_MONTH alone vs FACET_DAY alone.
    let month_only = ro.search_with_facets(&plus8_q, FACET_MONTH).unwrap();
    assert_eq!(month_only.month_facets, plus8.month_facets);
    assert!(month_only.day_facets.is_empty());

    let day_only = ro.search_with_facets(&plus8_q, FACET_DAY).unwrap();
    assert_eq!(day_only.day_facets, plus8.day_facets);
    assert!(day_only.month_facets.is_empty());
}


