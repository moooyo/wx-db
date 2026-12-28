use std::collections::BTreeMap;

use anyhow::Result;
use wx_protocol::{ArticleInput, MessageInput, MomentInput};

use super::*;
use crate::db::{ArchiveDb, IngestRecord};

fn synthetic_vec(dims: usize, seed: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(dims);
    let mut x = (seed as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for _ in 0..dims {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let f = ((x >> 40) as f32 / ((1u32 << 24) as f32)) * 2.0 - 1.0;
        out.push(f);
    }
    out
}

#[test]
fn mrl_quantization_preserves_high_cosine_fidelity() {
    let dims = 512;
    let q_raw = synthetic_vec(1024, 42);
    let mut near_raw = q_raw.clone();
    for (i, v) in near_raw.iter_mut().enumerate() {
        *v += if i % 2 == 0 { 0.08 } else { -0.08 };
    }
    let far_raw = synthetic_vec(1024, 999);

    let q_unit = mrl_l2_normalize(&q_raw, dims).unwrap();
    let near_unit = mrl_l2_normalize(&near_raw, dims).unwrap();
    let far_unit = mrl_l2_normalize(&far_raw, dims).unwrap();

    let exact_near: f32 = q_unit.iter().zip(&near_unit).map(|(a, b)| a * b).sum();
    let exact_far: f32 = q_unit.iter().zip(&far_unit).map(|(a, b)| a * b).sum();

    let near_i8 = quantize_i8(&near_unit);
    let far_i8 = quantize_i8(&far_unit);
    let approx_near = cosine_f32_i8(&q_unit, &near_i8);
    let approx_far = cosine_f32_i8(&q_unit, &far_i8);

    assert!(
        (exact_near - approx_near).abs() < 0.01,
        "int8 cosine error too high: exact={exact_near}, approx={approx_near}"
    );
    assert!(
        (exact_far - approx_far).abs() < 0.01,
        "int8 cosine error too high: exact={exact_far}, approx={approx_far}"
    );
    assert!(approx_near > 0.95 && approx_far.abs() < 0.2);

    // 1-bit Hamming distance separates near from far cleanly.
    let q_b1 = quantize_b1(&q_unit);
    let near_b1 = quantize_b1(&near_unit);
    let far_b1 = quantize_b1(&far_unit);
    let d_near: u32 = q_b1.iter().zip(&near_b1).map(|(a, b)| (a ^ b).count_ones()).sum();
    let d_far: u32 = q_b1.iter().zip(&far_b1).map(|(a, b)| (a ^ b).count_ones()).sum();
    assert!(d_near < 60 && d_far > 180, "d_near={d_near} d_far={d_far}");
}

#[test]
fn append_only_writer_incremental_refresh_prefilter_and_true_purge() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = ArchivePaths::new(dir.path());
    let uid = "test-archive-uid";

    let target = synthetic_vec(512, 100);
    let mut target_close = target.clone();
    target_close[0] += 0.05;
    let other_room = synthetic_vec(512, 100); // identical vector, different room!
    let distractor = synthetic_vec(512, 777);

    // Batch 1 append
    {
        let mut w = VectorWriter::open_or_create(&paths, uid, DEFAULT_EMBED_MODEL, 512, false)?;
        w.append_batch_and_commit(&[
            (
                ChunkMeta {
                    entity_kind: EntityKind::MessageWindow,
                    kind_mask: KIND_BIT_BODY,
                    has_image: false,
                    aux: 3,
                    primary_id: 10,
                    end_id: 1_700_000_000,
                    room_ord: 1,
                    sender_ord: 11,
                    ts: 1_700_000_100,
                },
                target_close.clone(),
            ),
            (
                ChunkMeta {
                    entity_kind: EntityKind::MessageWindow,
                    kind_mask: KIND_BIT_OCR,
                    has_image: true,
                    aux: 1,
                    primary_id: 20,
                    end_id: 1_700_000_200,
                    room_ord: 2,
                    sender_ord: 22,
                    ts: 1_700_000_200,
                },
                other_room.clone(),
            ),
        ])?;
    }

    let mut reader = VectorReader::open_if_present(&paths, uid)?.expect("vector index present");
    assert_eq!(reader.chunk_count(), 2);

    // Pre-filter by room=1 must exclude room=2 even though room=2 has an exact-match vector.
    let hits = reader.search(
        &target,
        &VectorFilter {
            entity_kind: Some(EntityKind::MessageWindow),
            room_ord: Some(1),
            ..Default::default()
        },
        5,
        0.2,
    )?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].primary_id, 10);

    // Batch 2 incremental append (pure O_APPEND) + incremental refresh.
    {
        let mut w = VectorWriter::open_or_create(&paths, uid, DEFAULT_EMBED_MODEL, 512, false)?;
        w.append_batch_and_commit(&[(
            ChunkMeta {
                entity_kind: EntityKind::Article,
                kind_mask: KIND_BIT_BODY,
                has_image: false,
                aux: 0,
                primary_id: 300,
                end_id: 300,
                room_ord: 3,
                sender_ord: 3,
                ts: 1_700_000_300,
            },
            distractor,
        )])?;
    }
    assert!(reader.refresh()?);
    assert_eq!(reader.chunk_count(), 3);

    // Single-pass `search_multi` must match independent `search` calls identically across
    // overlapping filters and disabled (`limit == 0`) sub-queries.
    let f_msg = VectorFilter {
        entity_kind: Some(EntityKind::MessageWindow),
        ..Default::default()
    };
    let f_msg_img = VectorFilter {
        entity_kind: Some(EntityKind::MessageWindow),
        has_image: true,
        ..Default::default()
    };
    let f_art = VectorFilter {
        entity_kind: Some(EntityKind::Article),
        ..Default::default()
    };
    let f_mom = VectorFilter {
        entity_kind: Some(EntityKind::Moment),
        ..Default::default()
    };
    let multi = reader.search_multi(
        &target,
        &[
            VectorMultiQuery {
                filter: &f_msg,
                limit: 5,
                min_score: 0.2,
            },
            VectorMultiQuery {
                filter: &f_msg_img,
                limit: 5,
                min_score: 0.2,
            },
            VectorMultiQuery {
                filter: &f_art,
                limit: 0,
                min_score: 0.2,
            },
            VectorMultiQuery {
                filter: &f_mom,
                limit: 5,
                min_score: -1.0,
            },
        ],
    )?;
    assert_eq!(multi.len(), 4);
    assert_eq!(multi[0], reader.search(&target, &f_msg, 5, 0.2)?);
    assert_eq!(multi[1], reader.search(&target, &f_msg_img, 5, 0.2)?);
    assert!(multi[2].is_empty());
    assert_eq!(multi[3], reader.search(&target, &f_mom, 5, -1.0)?);

    // True purge erases bytes in place and hides slot after tombstone refresh.
    let purged = purge_entity_if_present(&paths, "message", 10, Some((1, 1_700_000_050)))?;
    assert_eq!(purged, 1);
    assert!(reader.refresh()?);
    let after_purge = reader.search(
        &target,
        &VectorFilter {
            entity_kind: Some(EntityKind::MessageWindow),
            room_ord: Some(1),
            ..Default::default()
        },
        5,
        0.2,
    )?;
    assert!(after_purge.is_empty(), "purged slot must not be returned");

    // Verify physical bytes of slot 0 in vectors.i8 were zeroed.
    let i8_bytes = fs::read(paths.vector_dir().join("vectors.i8"))?;
    assert!(i8_bytes[..512].iter().all(|&b| b == 0));

    Ok(())
}

#[test]
fn sealed_chat_window_chunker_skips_active_windows_and_noise_and_covers_all_domains() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let mut db = ArchiveDb::init(dir.path(), "chunker-test")?;
    let now_s = 1_800_000_000i64;
    let mk_msg = |id: i64, room: &str, sender: &str, ts: i64, text: &str| {
        IngestRecord::Message(MessageInput {
            msg_key: format!("srv:{room}:{id}"),
            source_key: None,
            room_id: room.into(),
            sender: sender.into(),
            server_id: Some(id),
            msg_type: 1,
            sub_type: 0,
            sent_ts: ts,
            sort_seq: id,
            outgoing: false,
            recalled: false,
            text: text.into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        })
    };

    db.ingest_batch(&[
        // Sealed conversation window (2 hours ago) across 2 turns.
        mk_msg(1, "room_jp", "alice", now_s - 7200, "我订好东京新宿那家酒店了"),
        mk_msg(2, "room_jp", "bob", now_s - 7140, "太好了，离车站近吗"),
        // Pure noise window (1 hour ago) — should be skipped while advancing cursor.
        mk_msg(3, "room_jp", "alice", now_s - 3600, "哈哈哈哈"),
        mk_msg(4, "room_jp", "bob", now_s - 3590, "好"),
        // Active unsealed window (2 minutes ago) — must NOT be emitted yet!
        mk_msg(5, "room_jp", "alice", now_s - 120, "刚出发去机场路上有点堵"),
        IngestRecord::Article(ArticleInput {
            canonical_key: "mp:c:1:1".into(),
            publisher_id: "pub_tech".into(),
            publisher_name: Some("技术周刊".into()),
            title: Some("SQLite 写入优化实践".into()),
            author: None,
            published_ts: Some(now_s - 5000),
            canonical_url: "https://mp.weixin.qq.com/s/c1".into(),
            capture_state: "complete".into(),
            html_sha256: None,
            body_text: "通过合并写入与纯追加文件设计大幅降低固态硬盘写放大。".into(),
            assets: BTreeMap::new(),
            force: false,
            ref_msg_key: None,
            ref_item_index: 0,
        }),
        IngestRecord::Moment(MomentInput {
            tid: "mom_c1".into(),
            author: "alice".into(),
            posted_ts: now_s - 4000,
            text: "周末带猫去体检，各项指标都很健康。".into(),
            location: Some("上海".into()),
            link_title: None,
            link_url: None,
            media_json: None,
            likes_json: None,
            comments_json: None,
            raw_xml: String::new(),
        }),
    ])?;

    let mut manifest = VectorManifest::new(
        db.meta().archive_uid.clone(),
        DEFAULT_EMBED_MODEL.into(),
        512,
        1,
    )?;

    let batch1 = collect_pending_chunks(
        &db,
        &manifest,
        PendingPlan {
            scope: chunker::EmbedScope::All,
            max_chunks: 64,
            now_secs: now_s,
        },
    )?;

    // Expect: 1 article + 1 moment + 1 sealed chat window (noise skipped, active msg 5 deferred).
    assert_eq!(batch1.chunks.len(), 3, "got {:?}", batch1.chunks);
    assert!(batch1.chunks.iter().any(|c| c.meta.entity_kind == EntityKind::Article));
    assert!(batch1.chunks.iter().any(|c| c.meta.entity_kind == EntityKind::Moment));
    let chat_chunk = batch1
        .chunks
        .iter()
        .find(|c| c.meta.entity_kind == EntityKind::MessageWindow)
        .expect("sealed chat chunk");
    assert!(chat_chunk.text.contains("东京新宿"));
    assert_eq!(chat_chunk.meta.sender_ord, 0, "multi-sender window stores sender_ord=0");
    assert_eq!(chat_chunk.meta.aux, 2);

    // Apply cursors; immediately re-running must emit 0 chunks (active msg 5 still unsealed).
    batch1.apply_cursors(&mut manifest);
    let batch2 = collect_pending_chunks(
        &db,
        &manifest,
        PendingPlan {
            scope: chunker::EmbedScope::All,
            max_chunks: 64,
            now_secs: now_s,
        },
    )?;
    assert!(batch2.chunks.is_empty());

    // 20 minutes later, msg 5 seals and is emitted exactly once!
    let batch3 = collect_pending_chunks(
        &db,
        &manifest,
        PendingPlan {
            scope: chunker::EmbedScope::All,
            max_chunks: 64,
            now_secs: now_s + 1200,
        },
    )?;
    assert_eq!(batch3.chunks.len(), 1);
    assert!(batch3.chunks[0].text.contains("去机场"));
    assert_ne!(batch3.chunks[0].meta.sender_ord, 0, "single-sender window records sender_ord");

    Ok(())
}
