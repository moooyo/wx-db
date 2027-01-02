use std::{collections::HashMap, net::SocketAddr, path::PathBuf};

use anyhow::Result;
use wx_db::{
    db::{ArchiveDb, AttachmentInput, IngestRecord, MessageInput},
    objects, search, web,
    wechat::{
        realtime::{RealtimeBlob, RealtimeEvent, RealtimeEventKind},
        spool::{HttpSyncTransport, MemorySpool, MemorySpoolConfig, SpoolTransport},
    },
};

async fn spawn_server(
    root: PathBuf,
    api_token: Option<String>,
    sync_token: Option<String>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let app = web::build_router_with_config(
        root,
        web::WebConfig {
            api_token,
            sync_token,
            search_flush_interval: Some(std::time::Duration::ZERO),
            ..Default::default()
        },
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((addr, handle))
}

fn make_event(id: i64, text: &str, blob: Option<&[u8]>) -> RealtimeEvent {
    let mut blobs = Vec::new();
    let mut attachments = Vec::new();
    if let Some(data) = blob {
        let sha = objects::sha256_bytes(data);
        blobs.push(RealtimeBlob {
            sha256: sha.clone(),
            bytes: data.len(),
            mime: Some("application/octet-stream".into()),
            data: data.to_vec(),
        });
        attachments.push(AttachmentInput {
            slot: "main".into(),
            role: "file".into(),
            quality: "original".into(),
            blob_sha256: Some(sha),
            thumb_sha256: None,
            bytes: Some(data.len() as u64),
            mime: Some("application/octet-stream".into()),
            filename: Some(format!("att-{id}.bin")),
            duration_ms: None,
            width: None,
            height: None,
        });
    }
    RealtimeEvent {
        kind: RealtimeEventKind::Message,
        observed_ms: 1_750_000_000_000 + id,
        shard: "message_0.db".into(),
        record: IngestRecord::Message(MessageInput {
            msg_key: format!("srv:room_sync:{id}"),
            source_key: Some(format!("bsync:room_sync:{id}")),
            room_id: "room_sync".into(),
            sender: "wxid_tester".into(),
            server_id: Some(id),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_750_000_000 + id,
            sort_seq: id,
            outgoing: false,
            recalled: false,
            text: text.to_string(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments,
        }),
        blobs,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_publishes_pending_appends_without_dirty_rows() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    {
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
        db.ingest_batch(&[make_event(1, "restartprobe", None).record])?;
        let dirty: i64 = db
            .conn()
            .query_row("SELECT count(*) FROM index_dirty", [], |r| r.get(0))?;
        assert_eq!(dirty, 0);
    }
    let (addr, handle) = spawn_server(tmp.path().to_path_buf(), None, None).await?;
    let hit: serde_json::Value = reqwest::get(format!("http://{addr}/api/search?q=restartprobe"))
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(hit["total"], 1);
    handle.abort();
    let _ = handle.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn search_metrics_report_published_segments_and_successful_query_latency() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    {
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        for id in 1..=2 {
            db.ingest_batch(&[make_event(id, "metricsprobe", None).record])?;
            assert_eq!(search::sync_dirty(&db)?, 1);
        }
    }
    let (addr, handle) = spawn_server(
        tmp.path().to_path_buf(),
        Some("web-only".into()),
        Some("sync-only".into()),
    )
    .await?;
    let client = reqwest::Client::new();
    let metrics_url = format!("http://{addr}/api/admin/search-metrics");
    for token in [None, Some("sync-only")] {
        let req = client.get(&metrics_url);
        let req = match token {
            Some(token) => req.bearer_auth(token),
            None => req,
        };
        assert_eq!(req.send().await?.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let before: serde_json::Value = client
        .get(&metrics_url)
        .bearer_auth("web-only")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(
        before["segments"],
        serde_json::json!({
            "total_segments": 2, "base_segments": 0, "mergeable_segments": 2,
            "tiny_segments": 2, "documents": 2,
        })
    );
    assert_eq!(before["latency"]["with_facets"]["samples"], 0);
    assert!(before["latency"]["with_facets"]["p95_ms"].is_null());

    for query in ["q=metricsprobe", "q=metricsprobe&facets=false", "room=room_sync"] {
        let res: serde_json::Value = client
            .get(format!("http://{addr}/api/search?{query}"))
            .bearer_auth("web-only")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(res["total"], 2);
    }
    let res = client
        .get(&metrics_url)
        .bearer_auth("web-only")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(res.headers()[reqwest::header::CACHE_CONTROL], "no-store");
    let after: serde_json::Value = res.json().await?;
    for group in ["with_facets", "without_facets"] {
        assert_eq!(after["latency"][group]["samples"], 1);
        assert!(after["latency"][group]["p95_ms"].as_f64().unwrap() >= 0.0);
    }
    handle.abort();
    let _ = handle.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_token_isolation_and_fail_closed_when_unset() -> Result<()> {
    // 1. Server with only WX_DB_API_TOKEN (no WX_DB_SYNC_TOKEN) must fail closed on /api/sync/* (503).
    let tmp1 = tempfile::tempdir()?;
    {
        let db = ArchiveDb::init(tmp1.path(), "personal")?;
        search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    }
    let (addr1, h1) = spawn_server(
        tmp1.path().to_path_buf(),
        Some("web-api-secret".into()),
        None,
    )
    .await?;
    let client = reqwest::Client::new();
    let r = client
        .get(format!("http://{addr1}/api/sync/status"))
        .bearer_auth("web-api-secret")
        .send()
        .await?;
    assert_eq!(r.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    h1.abort();

    // 2. Server with both WX_DB_API_TOKEN and WX_DB_SYNC_TOKEN strictly isolates privileges.
    let tmp2 = tempfile::tempdir()?;
    {
        let db = ArchiveDb::init(tmp2.path(), "personal")?;
        search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    }
    let (addr2, h2) = spawn_server(
        tmp2.path().to_path_buf(),
        Some("web-api-secret".into()),
        Some("sync-only-secret".into()),
    )
    .await?;

    // Sync token works on /api/sync/status.
    let r_sync_ok = client
        .get(format!("http://{addr2}/api/sync/status"))
        .bearer_auth("sync-only-secret")
        .send()
        .await?;
    assert_eq!(r_sync_ok.status(), reqwest::StatusCode::OK);

    // Sync token is REJECTED on /api/status and /api/rooms (cannot read chats or UI).
    let r_sync_denied = client
        .get(format!("http://{addr2}/api/status"))
        .bearer_auth("sync-only-secret")
        .send()
        .await?;
    assert_eq!(r_sync_denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Web API token is REJECTED on /api/sync/status (cannot ingest).
    let r_api_denied = client
        .get(format!("http://{addr2}/api/sync/status"))
        .bearer_auth("web-api-secret")
        .send()
        .await?;
    assert_eq!(r_api_denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Web API token works on /api/status.
    let r_api_ok = client
        .get(format!("http://{addr2}/api/status"))
        .bearer_auth("web-api-secret")
        .send()
        .await?;
    assert_eq!(r_api_ok.status(), reqwest::StatusCode::OK);

    h2.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_sync_transport_ram_stream_dedup_chunked_resume_and_disk_spillover() -> Result<()> {
    let archive_dir = tempfile::tempdir()?;
    let spool_tmp = tempfile::tempdir()?;
    let spool_dir = spool_tmp.path().join("spool");
    {
        let db = ArchiveDb::init(archive_dir.path(), "personal")?;
        search::ensure_index_dir(db.paths(), &db.meta().archive_uid)?;
    }

    let (addr, server_handle) = spawn_server(
        archive_dir.path().to_path_buf(),
        Some("web-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");

    // Use a small chunk threshold (4 KiB threshold, 2 KiB chunks) so chunked resumable upload
    // executes end-to-end without allocating 20 MiB in unit tests.
    let mut transport =
        HttpSyncTransport::new(&base_url, "sync-tok")?.with_chunk_config(4 * 1024, 2 * 1024);

    // 1. Steady-state RAM delivery: zero local disk writes, small inline blob + large chunked blob!
    let small_blob = b"hello-small-media".to_vec();
    let large_blob: Vec<u8> = (0..(9 * 1024)).map(|i| (i % 251) as u8).collect();
    let large_sha = objects::sha256_bytes(&large_blob);

    let mut cfg = MemorySpoolConfig::new(&spool_dir);
    cfg.flush_interval_ms = 0;
    let mut spool = MemorySpool::new(cfg);

    spool.push_event(make_event(1, "alpha-message", Some(&small_blob)), 1_000)?;
    spool.push_event(make_event(2, "large-video-msg", Some(&large_blob)), 1_001)?;

    let out1 = spool.flush(&mut transport, 1_002, true)?;
    assert_eq!(out1.mem_records_delivered, 2);
    assert_eq!(out1.mem_blobs_delivered, 2);
    assert!(out1.error.is_none());
    assert!(
        !spool_dir.exists(),
        "steady-state HTTPS RAM flush must perform zero local disk writes"
    );

    // Verify large blob was installed cleanly into objects/ and messages are immediately searchable!
    let ro = ArchiveDb::open_readonly(archive_dir.path())?;
    assert!(objects::object_path(ro.paths(), &large_sha)?.exists());

    let client = reqwest::Client::new();
    let search_resp = client
        .get(format!("{base_url}/api/search?q=alpha-message"))
        .bearer_auth("web-tok")
        .send()
        .await?;
    assert_eq!(search_resp.status(), reqwest::StatusCode::OK);
    let search_json: serde_json::Value = search_resp.json().await?;
    assert_eq!(search_json["total"].as_u64(), Some(1));

    // 2. Manual chunked upload resume & 409 Conflict offset recovery test.
    let resume_blob: Vec<u8> = (0..(5 * 1024)).map(|i| ((i * 7) % 253) as u8).collect();
    let resume_sha = objects::sha256_bytes(&resume_blob);
    let init1: serde_json::Value = client
        .post(format!("{base_url}/api/sync/uploads"))
        .bearer_auth("sync-tok")
        .json(&serde_json::json!({ "sha256": resume_sha, "total_bytes": resume_blob.len() }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(init1["offset"].as_u64(), Some(0));

    // Upload first 2 KiB chunk.
    let p1 = client
        .patch(format!("{base_url}/api/sync/uploads/{resume_sha}"))
        .bearer_auth("sync-tok")
        .header("X-Upload-Offset", "0")
        .header("X-Chunk-Sha256", objects::sha256_bytes(&resume_blob[..2048]))
        .body(resume_blob[..2048].to_vec())
        .send()
        .await?;
    assert_eq!(p1.status(), reqwest::StatusCode::OK);

    // Simulate wrong offset -> server returns 409 Conflict with expected_offset=2048.
    let p_conflict = client
        .patch(format!("{base_url}/api/sync/uploads/{resume_sha}"))
        .bearer_auth("sync-tok")
        .header("X-Upload-Offset", "0")
        .body(resume_blob[..2048].to_vec())
        .send()
        .await?;
    assert_eq!(p_conflict.status(), reqwest::StatusCode::CONFLICT);
    let cbody: serde_json::Value = p_conflict.json().await?;
    assert_eq!(cbody["expected_offset"].as_u64(), Some(2048));

    // Re-init returns resumed offset=2048; now let HttpSyncTransport finish seamlessly via disk spool!
    let init2: serde_json::Value = client
        .post(format!("{base_url}/api/sync/uploads"))
        .bearer_auth("sync-tok")
        .json(&serde_json::json!({ "sha256": resume_sha, "total_bytes": resume_blob.len() }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(init2["offset"].as_u64(), Some(2048));

    // 3. Offline spillover to disk spool -> online recovery drains disk strictly before RAM!
    spool.push_event(make_event(3, "spilled-disk-msg", Some(&resume_blob)), 2_000)?;
    spool.spill_to_disk(2_000)?;
    assert!(spool_dir.join("outbox").is_dir());

    // Queue a newer RAM message while disk spillover exists.
    spool.push_event(make_event(4, "newer-ram-msg", None), 3_000)?;
    let out2 = spool.flush(&mut transport, 3_001, true)?;
    assert_eq!(out2.disk_batches_delivered, 1);
    assert_eq!(out2.mem_records_delivered, 1);
    assert!(out2.error.is_none());

    // Verify all 4 messages and the resumed 5 KiB blob exist on server.
    assert!(objects::object_path(ro.paths(), &resume_sha)?.exists());
    let msg_count: i64 = ro
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(msg_count, 4);

    // 4. An incomplete ingest-stream cannot publish object paths or commit records.
    let bytes = b"attachment from a truncated stream".to_vec();
    let sha = objects::sha256_bytes(&bytes);
    let rec = serde_json::to_vec(&make_event(99, "truncated-should-fail", Some(&bytes)).record)?;
    let mut wire = Vec::new();
    wx_db::wechat::spool::write_ingest_stream_raw(
        &mut wire,
        &HashMap::from([(sha.clone(), bytes)]),
        &[rec],
    )?;
    for suffix in [1, 2] {
        // incomplete `E` or no end marker at all
        let bad_resp = client
            .post(format!("{base_url}/api/sync/ingest-stream"))
            .bearer_auth("sync-tok")
            .body(wire[..wire.len() - suffix].to_vec())
            .send()
            .await?;
        assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
        assert!(!objects::object_path(ro.paths(), &sha)?.exists());
    }
    let msg_count_after: i64 = ro
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(msg_count_after, 4);

    // 5. Concurrent writes serialized cleanly by Single-Writer Actor (zero SQLITE_BUSY).
    let mut tasks = Vec::new();
    for i in 10..22i64 {
        let mut tx = transport.clone();
        tasks.push(tokio::task::spawn_blocking(move || -> Result<()> {
            let rec = serde_json::to_vec(&make_event(i, &format!("concurrent-{i}"), None).record)?;
            tx.deliver_memory_batch_raw(&HashMap::new(), &[rec])
        }));
    }
    for t in tasks {
        t.await??;
    }
    let final_count: i64 = ro
        .conn()
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
    assert_eq!(final_count, 16);

    server_handle.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn historical_media_auto_upgrade_is_event_driven_and_idempotent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let spool_dir = dir.path().join("spool");
    let wechat_dir = dir.path().join("wechat");
    std::fs::create_dir_all(wechat_dir.join("db_storage/message"))?;
    std::fs::create_dir_all(wechat_dir.join("msg/video/2024-03"))?;
    std::fs::create_dir_all(wechat_dir.join("msg/attach/roommd5/2024-03/Img"))?;

    let mut db = ArchiveDb::init(&archive_root, "personal")?;
    let vid_thumb = b"\xFF\xD8\xFF\xE0historical-video-cover-jpeg".to_vec();
    let img_thumb = b"\xFF\xD8\xFF\xE0historical-image-thumb-jpeg".to_vec();
    let done_thumb = b"\xFF\xD8\xFF\xE0already-original-video-cover".to_vec();
    // Minimal structurally complete MP4 (`ftyp` + `moov` + `mdat`).
    let mut mp4_bytes = Vec::new();
    mp4_bytes.extend_from_slice(&16u32.to_be_bytes());
    mp4_bytes.extend_from_slice(b"ftypisom");
    mp4_bytes.extend_from_slice(&[0, 0, 0, 0]);
    mp4_bytes.extend_from_slice(&12u32.to_be_bytes());
    mp4_bytes.extend_from_slice(b"moov");
    mp4_bytes.extend_from_slice(&[0, 0, 0, 0]);
    mp4_bytes.extend_from_slice(&16u32.to_be_bytes());
    mp4_bytes.extend_from_slice(b"mdat");
    mp4_bytes.extend_from_slice(b"videopay");

    let img_orig = b"\xFF\xD8\xFF\xE0historical-full-resolution-image-bytes".to_vec();

    let vid_thumb_sha = objects::put_bytes(db.paths(), &vid_thumb)?.0;
    let img_thumb_sha = objects::put_bytes(db.paths(), &img_thumb)?.0;
    let done_thumb_sha = objects::put_bytes(db.paths(), &done_thumb)?.0;
    let done_mp4_sha = objects::put_bytes(db.paths(), &mp4_bytes)?.0;

    // Seed 3 historical messages (2 thumb-only, 1 already original).
    db.ingest_batch(&[
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_old:101".into(),
            source_key: Some("ios-old:room_old:101".into()),
            room_id: "room_old".into(),
            sender: "wxid_alice".into(),
            server_id: Some(101),
            msg_type: 43,
            sub_type: 0,
            sent_ts: 1_710_000_000,
            sort_seq: 101,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "video".into(),
                quality: "thumb".into(),
                blob_sha256: Some(vid_thumb_sha.clone()),
                thumb_sha256: Some(vid_thumb_sha.clone()),
                bytes: Some(vid_thumb.len() as u64),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: Some(15_000),
                width: None,
                height: None,
            }],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_old:102".into(),
            source_key: Some("ios-old:room_old:102".into()),
            room_id: "room_old".into(),
            sender: "wxid_alice".into(),
            server_id: Some(102),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_710_000_100,
            sort_seq: 102,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(img_thumb_sha.clone()),
                thumb_sha256: Some(img_thumb_sha.clone()),
                bytes: Some(img_thumb.len() as u64),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_old:103".into(),
            source_key: Some("ios-old:room_old:103".into()),
            room_id: "room_old".into(),
            sender: "wxid_alice".into(),
            server_id: Some(103),
            msg_type: 43,
            sub_type: 0,
            sent_ts: 1_710_000_200,
            sort_seq: 103,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "video".into(),
                quality: "original".into(),
                blob_sha256: Some(done_mp4_sha.clone()),
                thumb_sha256: Some(done_thumb_sha.clone()),
                bytes: Some(mp4_bytes.len() as u64),
                mime: Some("video/mp4".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
    ])?;
    drop(db);

    let (addr, server_handle) = spawn_server(
        archive_root.clone(),
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");

    // Write sibling thumbnails + newly downloaded originals in simulated historical WeChat dirs.
    let vid_thumb_path = wechat_dir.join("msg/video/2024-03/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_thumb.jpg");
    let vid_mp4_path = wechat_dir.join("msg/video/2024-03/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.mp4");
    let done_thumb_path = wechat_dir.join("msg/video/2024-03/cccccccccccccccccccccccccccccccc_thumb.jpg");
    let done_mp4_path = wechat_dir.join("msg/video/2024-03/cccccccccccccccccccccccccccccccc.mp4");
    let img_thumb_path = wechat_dir.join("msg/attach/roommd5/2024-03/Img/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb_t.dat");
    let img_orig_path = wechat_dir.join("msg/attach/roommd5/2024-03/Img/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb_h.dat");

    std::fs::write(&vid_thumb_path, &vid_thumb)?;
    std::fs::write(&vid_mp4_path, &mp4_bytes)?;
    std::fs::write(&done_thumb_path, &done_thumb)?;
    std::fs::write(&done_mp4_path, &mp4_bytes)?;
    std::fs::write(&img_thumb_path, &img_thumb)?;
    std::fs::write(&img_orig_path, &img_orig)?;

    let mut collector = wx_db::wechat::realtime::RealtimeCollector::open(
        wx_db::wechat::realtime::RealtimeOptions {
            wechat_dir: wechat_dir.clone(),
            wxid: "wxid_me".into(),
            source_batch: Some("histtest".into()),
            replay_since_ts: None,
        },
        [0u8; 32],
    )?;

    let t0 = 1_800_000_000_000i64;
    collector.observe_historical_media_path(vid_mp4_path.clone(), t0, false);
    collector.observe_historical_media_path(done_mp4_path.clone(), t0, false);
    collector.observe_historical_media_path(img_orig_path.clone(), t0, false);
    // Thumbnails themselves must be ignored by classify_historical_media_path.
    collector.observe_historical_media_path(vid_thumb_path.clone(), t0, false);
    collector.observe_historical_media_path(img_thumb_path.clone(), t0, false);
    assert_eq!(collector.historical_candidate_count(), 3);

    // Before the 1s stability window elapses, nothing drains yet.
    assert!(collector.drain_ready_historical_candidates(t0 + 200).is_empty());

    // After 1s stability window, all 3 candidates drain with only their thumbnail hashes computed.
    let ready = collector.drain_ready_historical_candidates(t0 + 1_500);
    assert_eq!(ready.len(), 3);

    let mut transport = HttpSyncTransport::new(&base_url, "sync-tok")?;
    let queries: Vec<wx_db::db::ThumbUpgradeQuery> = ready
        .iter()
        .flat_map(|r| {
            let candidate_bytes = r.upgrade_candidate_bytes();
            r.thumb_sha256s
                .iter()
                .map(move |sha| wx_db::db::ThumbUpgradeQuery {
                    thumb_sha256: sha.clone(),
                    role: r.role.clone(),
                    candidate_bytes,
                })
        })
        .collect();
    let matches = transport.query_thumb_upgrade_targets_async(&queries).await?;
    // Already-original message 103 must NOT be returned.
    assert_eq!(matches.len(), 2);
    assert!(matches.iter().any(|m| m.msg_key == "srv:room_old:101" && m.role == "video"));
    assert!(matches.iter().any(|m| m.msg_key == "srv:room_old:102" && m.role == "image"));

    // Materialize and deliver upgrades through MemorySpool.
    let mut spool = MemorySpool::new(MemorySpoolConfig::new(&spool_dir));
    for item in &ready {
        let item_matches: Vec<_> = matches
            .iter()
            .filter(|m| m.role == item.role && item.thumb_sha256s.contains(&m.thumb_sha256))
            .cloned()
            .collect();
        for ev in collector.materialize_historical_upgrades(item, &item_matches, t0 + 1_600) {
            spool.push_event(ev, t0 + 1_600)?;
        }
        collector.mark_historical_settled(&item.path, item.stamp);
    }
    let out = spool.flush(&mut transport, t0 + 2_000, true)?;
    assert_eq!(out.mem_records_delivered, 2);
    assert!(out.error.is_none());

    // Verify both messages were monotonically upgraded to `original` while keeping thumb_sha256.
    let ro = ArchiveDb::open_readonly(&archive_root)?;
    let (v_q, v_blob, v_thumb): (String, String, Option<String>) = ro.conn().query_row(
        "SELECT ma.quality, ma.blob_sha256, ma.thumb_sha256
         FROM message_attachments ma JOIN messages m ON m.id = ma.message_id
         WHERE m.msg_key = 'srv:room_old:101'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(v_q, "original");
    assert_eq!(v_blob, objects::sha256_bytes(&mp4_bytes));
    assert_eq!(v_thumb.as_deref(), Some(vid_thumb_sha.as_str()));

    let (i_q, i_blob, i_thumb): (String, String, Option<String>) = ro.conn().query_row(
        "SELECT ma.quality, ma.blob_sha256, ma.thumb_sha256
         FROM message_attachments ma JOIN messages m ON m.id = ma.message_id
         WHERE m.msg_key = 'srv:room_old:102'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    assert_eq!(i_q, "original");
    assert_eq!(i_blob, objects::sha256_bytes(&img_orig));
    assert_eq!(i_thumb.as_deref(), Some(img_thumb_sha.as_str()));

    // Zero write-amplification verification:
    // 1. Re-observing the same settled files queues nothing locally.
    collector.observe_historical_media_path(vid_mp4_path, t0 + 3_000, false);
    collector.observe_historical_media_path(img_orig_path, t0 + 3_000, false);
    assert_eq!(collector.historical_candidate_count(), 0);
    // 2. Even if queried again (e.g. after watch restart), server returns zero matches.
    let after_matches = transport.query_thumb_upgrade_targets_async(&queries).await?;
    assert!(after_matches.is_empty());

    server_handle.abort();
    Ok(())
}

#[tokio::test]
async fn purged_blobs_cannot_resurrect_via_sync_and_ord_maps_stay_fresh() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let archive_root = tmp.path().join("archive");
    {
        let mut db = ArchiveDb::init(&archive_root, "wxid_owner")?;
        let (purged_sha, _) = objects::put_bytes(db.paths(), b"secret-to-purge")?;
        db.ingest_batch(&[IngestRecord::Message(MessageInput {
            msg_key: "srv:room_init:1".into(),
            source_key: None,
            room_id: "room_init".into(),
            sender: "wxid_init".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_001,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "initial message".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(purged_sha.clone()),
                thumb_sha256: None,
                bytes: Some(15),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        })])?;
        db.purge_blob(&purged_sha, "privacy", true)?;
        assert!(!objects::object_path(db.paths(), &purged_sha)?.exists());
        search::rebuild(&db)?;
    }

    let (addr, server_handle) = spawn_server(
        archive_root.clone(),
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Wait briefly so the background ord_maps startup warmup populates `is_complete = true`.
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let purged_bytes = b"secret-to-purge";
    let purged_sha = objects::sha256_bytes(purged_bytes);
    let fresh_sha = objects::sha256_bytes(b"brand-new-blob");

    // 1. /api/sync/blobs/missing must NOT request the purged/blocklisted SHA.
    let miss_resp: serde_json::Value = client
        .post(format!("{base_url}/api/sync/blobs/missing"))
        .bearer_auth("sync-tok")
        .json(&serde_json::json!({ "sha256": [&purged_sha, &fresh_sha] }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(miss_resp["missing"], serde_json::json!([fresh_sha]));

    // 2. Direct PUT of purged SHA must succeed idempotently without recreating the file.
    let put_resp: serde_json::Value = client
        .put(format!("{base_url}/api/sync/blobs/{purged_sha}"))
        .bearer_auth("sync-tok")
        .body(purged_bytes.to_vec())
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(put_resp["skipped_blocklisted"], serde_json::json!(true));

    // 3. Chunked upload init for purged SHA must short-circuit as complete/skipped.
    let init_resp: serde_json::Value = client
        .post(format!("{base_url}/api/sync/uploads"))
        .bearer_auth("sync-tok")
        .json(&serde_json::json!({ "sha256": &purged_sha, "total_bytes": purged_bytes.len() }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(init_resp["status"], serde_json::json!("complete"));
    assert_eq!(init_resp["skipped_blocklisted"], serde_json::json!(true));

    // 4. Ingest-stream B frame with purged SHA must NOT write to objects/, while new room/sender
    //    records commit and resolve cleanly in search facets (no frozen ord:<u64>).
    let new_msg = IngestRecord::Message(MessageInput {
        msg_key: "srv:room_brand_new:42".into(),
        source_key: None,
        room_id: "room_brand_new".into(),
        sender: "wxid_newcomer".into(),
        server_id: Some(42),
        msg_type: 1,
        sub_type: 0,
        sent_ts: 1_700_000_999,
        sort_seq: 1,
        outgoing: false,
        recalled: false,
        text: "phoenix_fresh_facet_token".into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: "{}".into(),
        attachments: vec![],
    });
    let mut blobs_map = HashMap::new();
    blobs_map.insert(purged_sha.clone(), purged_bytes.to_vec());
    let mut wire = Vec::new();
    wx_db::wechat::spool::write_ingest_stream_raw(
        &mut wire,
        &blobs_map,
        &[serde_json::to_vec(&new_msg)?],
    )?;
    let ingest_resp = client
        .post(format!("{base_url}/api/sync/ingest-stream?flush_index=1"))
        .bearer_auth("sync-tok")
        .body(wire)
        .send()
        .await?;
    assert_eq!(ingest_resp.status(), reqwest::StatusCode::OK);

    let ro = ArchiveDb::open_readonly(&archive_root)?;
    assert!(
        !objects::object_path(ro.paths(), &purged_sha)?.exists(),
        "purged blob must never resurrect in objects/"
    );

    // Search for the newly synced message and confirm room & sender facets are resolved names,
    // NOT frozen `ord:<u64>` placeholders.
    let search_resp: serde_json::Value = client
        .get(format!("{base_url}/api/search?q=phoenix_fresh_facet_token"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let room_facets = search_resp["facets"]["room"].as_object().unwrap();
    let sender_facets = search_resp["facets"]["sender"].as_object().unwrap();
    assert!(
        room_facets.contains_key("room_brand_new"),
        "expected resolved room facet, got {room_facets:?}"
    );
    assert!(
        sender_facets.contains_key("wxid_newcomer"),
        "expected resolved sender facet, got {sender_facets:?}"
    );

    server_handle.abort();
    Ok(())
}

#[tokio::test]
async fn zstd_ingest_stream_and_admin_maintenance_endpoints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let db = ArchiveDb::init(&archive_root, "wxid_owner")?;
    drop(db);

    let (addr, server_handle) = spawn_server(
        archive_root.clone(),
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. Admin endpoints reject unauthenticated callers and sync-only tokens.
    assert_eq!(
        client
            .get(format!("{base_url}/api/admin/maintenance/status"))
            .send()
            .await?
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{base_url}/api/admin/maintenance/verify"))
            .bearer_auth("sync-tok")
            .send()
            .await?
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );

    // 2. Zstd-compressed ingest-stream stages blobs + commits messages cleanly.
    let blob_bytes = b"zstd-stream-payload-0123456789".repeat(64);
    let blob_sha = wx_db::objects::sha256_bytes(&blob_bytes);
    let msg = IngestRecord::Message(MessageInput {
        msg_key: "srv:room_zstd:1".into(),
        source_key: Some("zstd:room_zstd:1".into()),
        room_id: "room_zstd".into(),
        sender: "wxid_zstd".into(),
        server_id: Some(1),
        msg_type: 1,
        sub_type: 0,
        sent_ts: 1_720_000_000,
        sort_seq: 1,
        outgoing: false,
        recalled: false,
        text: "zstd_stream_searchable_needle".into(),
        reply_to_key: None,
        forwarded_json: None,
        recall_target_server_id: None,
        raw_json: "{}".into(),
        attachments: vec![AttachmentInput {
            slot: "main".into(),
            role: "file".into(),
            quality: "original".into(),
            blob_sha256: Some(blob_sha.clone()),
            thumb_sha256: None,
            bytes: Some(blob_bytes.len() as u64),
            mime: Some("application/octet-stream".into()),
            filename: Some("sample.bin".into()),
            duration_ms: None,
            width: None,
            height: None,
        }],
    });
    let mut blobs_map = HashMap::new();
    blobs_map.insert(blob_sha.clone(), blob_bytes.clone());
    let mut wire = Vec::new();
    wx_db::wechat::spool::write_ingest_stream_raw(
        &mut wire,
        &blobs_map,
        &[serde_json::to_vec(&msg)?],
    )?;
    let compressed = zstd::bulk::compress(&wire, 1)?;
    assert!(compressed.len() < wire.len());

    // Invalid zstd body -> 400 Bad Request
    let bad_resp = client
        .post(format!("{base_url}/api/sync/ingest-stream"))
        .bearer_auth("sync-tok")
        .header(reqwest::header::CONTENT_ENCODING, "zstd")
        .body(b"not-a-zstd-frame".to_vec())
        .send()
        .await?;
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Valid zstd body with no_index=1 so we can exercise flush-index and rebuild explicitly.
    let ok_resp: serde_json::Value = client
        .post(format!("{base_url}/api/sync/ingest-stream?no_index=1"))
        .bearer_auth("sync-tok")
        .header(reqwest::header::CONTENT_ENCODING, "zstd")
        .body(compressed)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(ok_resp["blobs_received"], 1);
    assert_eq!(ok_resp["records_received"], 1);
    assert_eq!(ok_resp["indexed"], 0);

    // 3. Flush dirty index via admin endpoint, then search.
    let flush_resp: serde_json::Value = client
        .post(format!("{base_url}/api/admin/maintenance/flush-index"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(flush_resp["indexed_dirty"].as_u64().unwrap_or(0) >= 1);
    assert_eq!(flush_resp["merged_segments"], 0);

    let search_hits: serde_json::Value = client
        .get(format!("{base_url}/api/search?q=zstd_stream_searchable_needle"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(search_hits["total"], 1);

    // 4. Lock-free verify and rebuild via admin endpoints.
    let verify_resp: serde_json::Value = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(verify_resp["ok"], 1);
    assert_eq!(verify_resp["corrupt"].as_array().unwrap().len(), 0);

    let rebuild_resp: serde_json::Value = client
        .post(format!("{base_url}/api/admin/maintenance/rebuild"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(rebuild_resp["messages_indexed"], 1);

    let status_resp: serde_json::Value = client
        .get(format!("{base_url}/api/admin/maintenance/status"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    for job in ["flush-index", "verify", "rebuild"] {
        assert_eq!(status_resp["jobs"][job]["running"], false);
        assert!(status_resp["jobs"][job]["last_run_ms"].is_i64());
        assert!(status_resp["jobs"][job]["last_error"].is_null());
        assert!(status_resp["jobs"][job]["last_error_code"].is_null());
        assert!(status_resp["jobs"][job]["progress"].is_null());
    }

    // Search continues working cleanly after lock-free symlink swap.
    let post_rebuild: serde_json::Value = client
        .get(format!("{base_url}/api/search?q=zstd_stream_searchable_needle"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(post_rebuild["total"], 1);

    server_handle.abort();
    Ok(())
}

#[tokio::test]
async fn hd_secondary_upgrade_disk_scan_and_admin_repair_image_originals() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let wechat_dir = dir.path().join("wechat");
    let img_dir = wechat_dir.join("msg/attach/roommd5/2026-12/Img");
    std::fs::create_dir_all(&img_dir)?;

    let make_jpeg = |tag: u8, len: usize| -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, tag];
        out.resize(len.saturating_sub(2), tag);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    };

    // Realistic >= 1 KiB thumbnails so cross-message reuse and HD secondary upgrade apply.
    let thumb1 = make_jpeg(0x11, 1600);
    let mid1 = make_jpeg(0x12, 3200);
    let hd1 = make_jpeg(0x13, 9600);
    let thumb2 = make_jpeg(0x21, 1600);
    let orig2 = make_jpeg(0x22, 4800);
    let thumb3 = make_jpeg(0x31, 1600);
    let orig3 = make_jpeg(0x32, 6400);

    let thumb1_sha = objects::sha256_bytes(&thumb1);
    let mid1_sha = objects::sha256_bytes(&mid1);
    let hd1_sha = objects::sha256_bytes(&hd1);
    let thumb2_sha = objects::sha256_bytes(&thumb2);
    let orig2_sha = objects::sha256_bytes(&orig2);
    let thumb3_sha = objects::sha256_bytes(&thumb3);
    let orig3_sha = objects::sha256_bytes(&orig3);

    let mut db = ArchiveDb::init(&archive_root, "wxid_me")?;
    for data in [&thumb1, &mid1, &thumb2, &thumb3, &orig3] {
        objects::put_bytes(db.paths(), data)?;
    }
    let blob_rec = |sha: &str, bytes: usize| {
        IngestRecord::Blob(wx_db::db::BlobInput {
            sha256: sha.into(),
            bytes: Some(bytes as u64),
            mime: Some("image/jpeg".into()),
            media_kind: Some("image".into()),
            ocr_text: None,
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: None,
        })
    };
    db.ingest_batch(&[
        blob_rec(&thumb1_sha, thumb1.len()),
        blob_rec(&mid1_sha, mid1.len()),
        blob_rec(&thumb2_sha, thumb2.len()),
        blob_rec(&thumb3_sha, thumb3.len()),
        blob_rec(&orig3_sha, orig3.len()),
        // Msg 201 already has mid1 `.dat` archived as `original`.
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_a:201".into(),
            source_key: None,
            room_id: "room_a".into(),
            sender: "wxid_alice".into(),
            server_id: Some(201),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_798_000_001,
            sort_seq: 201,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(mid1_sha.clone()),
                thumb_sha256: Some(thumb1_sha.clone()),
                bytes: Some(mid1.len() as u64),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
        // Msg 202 has only thumb2 archived.
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_a:202".into(),
            source_key: None,
            room_id: "room_a".into(),
            sender: "wxid_alice".into(),
            server_id: Some(202),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_798_000_002,
            sort_seq: 202,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "thumb".into(),
                blob_sha256: Some(thumb2_sha.clone()),
                thumb_sha256: Some(thumb2_sha.clone()),
                bytes: Some(thumb2.len() as u64),
                mime: Some("image/jpeg".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            }],
        }),
    ])?;

    // Seed pre-existing un-reused thumb3 + orig3 rows directly in SQLite to exercise the live
    // `/api/admin/maintenance/repair-image-originals` endpoint.
    db.conn().execute(
        "INSERT INTO messages (msg_key, room_id, sender, msg_type, sub_type, sent_ts, sort_seq, text, raw_json, updated_ms)
         VALUES ('srv:room_b:301', 'room_b', 'wxid_alice', 3, 0, 1798000010, 301, '', '', 1),
                ('srv:room_c:302', 'room_c', 'wxid_alice', 3, 0, 1798000011, 302, '', '', 1)",
        [],
    )?;
    let id301: i64 = db
        .conn()
        .query_row("SELECT id FROM messages WHERE msg_key = 'srv:room_b:301'", [], |r| r.get(0))?;
    let id302: i64 = db
        .conn()
        .query_row("SELECT id FROM messages WHERE msg_key = 'srv:room_c:302'", [], |r| r.get(0))?;
    db.conn().execute(
        "INSERT INTO message_attachments (message_id, slot, role, quality, blob_sha256, thumb_sha256)
         VALUES (?1, 'main', 'image', 'original', ?2, ?3),
                (?4, 'main', 'image', 'thumb', ?3, ?3)",
        rusqlite::params![id301, orig3_sha, thumb3_sha, id302],
    )?;
    drop(db);

    // Local disk has both `.dat` and `_h.dat` for msg 201 (scanner must prefer `_h.dat`), plus `.dat` for msg 202.
    std::fs::write(img_dir.join("11111111111111111111111111111111_t.dat"), &thumb1)?;
    std::fs::write(img_dir.join("11111111111111111111111111111111.dat"), &mid1)?;
    std::fs::write(img_dir.join("11111111111111111111111111111111_h.dat"), &hd1)?;
    std::fs::write(img_dir.join("22222222222222222222222222222222_t.dat"), &thumb2)?;
    std::fs::write(img_dir.join("22222222222222222222222222222222.dat"), &orig2)?;

    let (addr, server_handle) = spawn_server(
        archive_root.clone(),
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let transport = HttpSyncTransport::new(&base_url, "sync-tok")?;

    // 1. Dry-run disk scan finds both upgrades without mutating archive.db.
    let dry = wx_db::wechat::media_scan::scan_media_upgrades_async(
        &wx_db::wechat::media_scan::MediaUpgradeScanOptions {
            wechat_dir: wechat_dir.clone(),
            wxid: "wxid_me".into(),
            since_month: Some("2026-12".into()),
            dry_run: true,
        },
        &transport,
    )
    .await?;
    assert_eq!(dry.files_scanned, 2);
    assert_eq!(dry.upgraded_records, 2);
    assert_eq!(dry.blobs_staged, 2);

    // 2. Live disk scan upgrades msg 201 (mid1 -> hd1) and msg 202 (thumb2 -> orig2).
    let live = wx_db::wechat::media_scan::scan_media_upgrades_async(
        &wx_db::wechat::media_scan::MediaUpgradeScanOptions {
            wechat_dir: wechat_dir.clone(),
            wxid: "wxid_me".into(),
            since_month: Some("2026-12".into()),
            dry_run: false,
        },
        &transport,
    )
    .await?;
    assert_eq!(live.upgraded_records, 2);
    assert_eq!(live.blobs_staged, 2);

    // 3. Re-running disk scan is a zero-upload no-op.
    let rerun = wx_db::wechat::media_scan::scan_media_upgrades_async(
        &wx_db::wechat::media_scan::MediaUpgradeScanOptions {
            wechat_dir: wechat_dir.clone(),
            wxid: "wxid_me".into(),
            since_month: Some("2026-12".into()),
            dry_run: false,
        },
        &transport,
    )
    .await?;
    assert_eq!(rerun.server_targets_matched, 0);
    assert_eq!(rerun.upgraded_records, 0);

    // 4. Admin repair-image-originals endpoint requires API token (rejects sync token) and backfills msg 302.
    let client = reqwest::Client::new();
    let denied = client
        .post(format!("{base_url}/api/admin/maintenance/repair-image-originals"))
        .bearer_auth("sync-tok")
        .send()
        .await?;
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    let repair_resp: serde_json::Value = client
        .post(format!("{base_url}/api/admin/maintenance/repair-image-originals"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(repair_resp["thumbs_upgraded"], 1);
    assert_eq!(repair_resp["hd_upgraded"], 0);

    // Verify all three upgraded rows in archive.db.
    let ro = ArchiveDb::open_readonly(&archive_root)?;
    for (mk, expected_sha) in [
        ("srv:room_a:201", hd1_sha.as_str()),
        ("srv:room_a:202", orig2_sha.as_str()),
        ("srv:room_c:302", orig3_sha.as_str()),
    ] {
        let (q, sha): (String, String) = ro.conn().query_row(
            "SELECT ma.quality, ma.blob_sha256
             FROM message_attachments ma JOIN messages m ON m.id = ma.message_id
             WHERE m.msg_key = ?1",
            [mk],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(q, "original", "msg {mk}");
        assert_eq!(sha, expected_sha, "msg {mk}");
    }

    // 5. After msg 201 upgraded from mid1 -> hd1, mid1 is now an unreferenced orphan blob.
    //    Verify `/api/admin/maintenance/prune-orphan-blobs` requires API token, supports dry_run,
    //    and reclaims mid1 without touching any referenced blob.
    let prune_denied = client
        .post(format!("{base_url}/api/admin/maintenance/prune-orphan-blobs?min_age_secs=0"))
        .bearer_auth("sync-tok")
        .send()
        .await?;
    assert_eq!(prune_denied.status(), reqwest::StatusCode::UNAUTHORIZED);

    let prune_dry: serde_json::Value = client
        .post(format!(
            "{base_url}/api/admin/maintenance/prune-orphan-blobs?min_age_secs=0&dry_run=1"
        ))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(prune_dry["candidates"], 1);
    assert_eq!(prune_dry["removed_blobs"], 0);
    assert_eq!(prune_dry["dry_run"], true);

    let prune_live: serde_json::Value = client
        .post(format!(
            "{base_url}/api/admin/maintenance/prune-orphan-blobs?min_age_secs=0"
        ))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(prune_live["removed_blobs"], 1);
    assert_eq!(prune_live["removed_files"], 1);
    assert_eq!(prune_live["bytes_reclaimed"], mid1.len() as u64);
    assert!(!objects::object_path(ro.paths(), &mid1_sha)?.exists());
    assert!(objects::object_path(ro.paths(), &hd1_sha)?.exists());

    server_handle.abort();
    Ok(())
}

#[tokio::test]
async fn admin_enrich_split_kinds_progress_and_structured_error_codes() -> Result<()> {
    use std::sync::Arc;
    use tokio::sync::Notify;

    struct EnrichEnvGuard(Option<String>);
    impl EnrichEnvGuard {
        fn capture() -> Self {
            Self(std::env::var("WX_DB_ENRICH_ENDPOINT").ok())
        }
    }
    impl Drop for EnrichEnvGuard {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("WX_DB_ENRICH_ENDPOINT", v),
                None => std::env::remove_var("WX_DB_ENRICH_ENDPOINT"),
            }
        }
    }
    let _env_guard = EnrichEnvGuard::capture();
    std::env::remove_var("WX_DB_ENRICH_ENDPOINT");

    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let mut db = ArchiveDb::init(&archive_root, "wxid_me")?;

    // Seed one image >= DEFAULT_OCR_MIN_BYTES (10 KiB) and two plain WAV voice notes.
    let mut img_bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    img_bytes.resize(12 * 1024 - 2, 0x42);
    img_bytes.extend_from_slice(&[0xFF, 0xD9]);
    let img_sha = objects::sha256_bytes(&img_bytes);
    objects::put_bytes(db.paths(), &img_bytes)?;

    let wav1 = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x80\x3e\x00\x00\x00\x7d\x00\x00\x02\x00\x10\x00data\x00\x00\x00\x00";
    let mut wav2 = wav1.to_vec();
    wav2.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
    let wav1_sha = objects::sha256_bytes(wav1);
    let wav2_sha = objects::sha256_bytes(&wav2);
    objects::put_bytes(db.paths(), wav1)?;
    objects::put_bytes(db.paths(), &wav2)?;

    db.ingest_batch(&[
        IngestRecord::Blob(wx_db::db::BlobInput {
            sha256: img_sha.clone(),
            bytes: Some(img_bytes.len() as u64),
            mime: Some("image/jpeg".into()),
            media_kind: Some("image".into()),
            ocr_text: None,
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: None,
        }),
        IngestRecord::Blob(wx_db::db::BlobInput {
            sha256: wav1_sha.clone(),
            bytes: Some(wav1.len() as u64),
            mime: Some("audio/wav".into()),
            media_kind: Some("voice".into()),
            ocr_text: None,
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: None,
        }),
        IngestRecord::Blob(wx_db::db::BlobInput {
            sha256: wav2_sha.clone(),
            bytes: Some(wav2.len() as u64),
            mime: Some("audio/wav".into()),
            media_kind: Some("voice".into()),
            ocr_text: None,
            transcript_text: None,
            transcript_segments_json: None,
            enrich_model: None,
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_e:1".into(),
            source_key: None,
            room_id: "room_e".into(),
            sender: "alice".into(),
            server_id: Some(1),
            msg_type: 3,
            sub_type: 0,
            sent_ts: 1_700_000_100,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(img_sha.clone()),
                thumb_sha256: None,
                filename: None,
                bytes: Some(img_bytes.len() as u64),
                mime: Some("image/jpeg".into()),
                width: None,
                height: None,
                duration_ms: None,
            }],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_e:2".into(),
            source_key: None,
            room_id: "room_e".into(),
            sender: "alice".into(),
            server_id: Some(2),
            msg_type: 34,
            sub_type: 0,
            sent_ts: 1_700_000_200,
            sort_seq: 2,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "voice".into(),
                quality: "original".into(),
                blob_sha256: Some(wav1_sha.clone()),
                thumb_sha256: None,
                filename: None,
                bytes: Some(wav1.len() as u64),
                mime: Some("audio/wav".into()),
                width: None,
                height: None,
                duration_ms: Some(1_000),
            }],
        }),
        IngestRecord::Message(MessageInput {
            msg_key: "srv:room_e:3".into(),
            source_key: None,
            room_id: "room_e".into(),
            sender: "alice".into(),
            server_id: Some(3),
            msg_type: 34,
            sub_type: 0,
            sent_ts: 1_700_000_300,
            sort_seq: 3,
            outgoing: false,
            recalled: false,
            text: String::new(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![AttachmentInput {
                slot: "main".into(),
                role: "voice".into(),
                quality: "original".into(),
                blob_sha256: Some(wav2_sha.clone()),
                thumb_sha256: None,
                filename: None,
                bytes: Some(wav2.len() as u64),
                mime: Some("audio/wav".into()),
                width: None,
                height: None,
                duration_ms: Some(1_500),
            }],
        }),
    ])?;
    search::rebuild(&db)?;
    drop(db);

    let (addr, server_handle) = spawn_server(
        archive_root.clone(),
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. Validate `kind` (400) BEFORE checking WX_DB_ENRICH_ENDPOINT (503).
    let missing_kind = client
        .post(format!("{base_url}/api/admin/maintenance/enrich"))
        .bearer_auth("api-tok")
        .send()
        .await?;
    assert_eq!(missing_kind.status(), reqwest::StatusCode::BAD_REQUEST);

    let bad_kind = client
        .post(format!("{base_url}/api/admin/maintenance/enrich?kind=bogus"))
        .bearer_auth("api-tok")
        .send()
        .await?;
    assert_eq!(bad_kind.status(), reqwest::StatusCode::BAD_REQUEST);

    for kind in ["ocr", "transcript"] {
        let unconfigured = client
            .post(format!(
                "{base_url}/api/admin/maintenance/enrich?kind={kind}"
            ))
            .bearer_auth("api-tok")
            .send()
            .await?;
        assert_eq!(
            unconfigured.status(),
            reqwest::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    // 2. Unreachable sidecar records `last_error_code = "service_unreachable"` without poisoning
    //    `enrich_attempts`.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let dead_addr = dead_listener.local_addr()?;
    drop(dead_listener);
    std::env::set_var("WX_DB_ENRICH_ENDPOINT", format!("http://{dead_addr}"));

    let failed_ocr = client
        .post(format!("{base_url}/api/admin/maintenance/enrich?kind=ocr"))
        .bearer_auth("api-tok")
        .send()
        .await?;
    assert_eq!(failed_ocr.status(), reqwest::StatusCode::BAD_REQUEST);

    let status_after_fail: serde_json::Value = client
        .get(format!("{base_url}/api/admin/maintenance/status"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(status_after_fail["jobs"].get("enrich").is_none());
    let ocr_fail_job = &status_after_fail["jobs"]["enrich-ocr"];
    assert_eq!(ocr_fail_job["running"], false);
    assert!(ocr_fail_job["last_error"].is_string());
    assert_eq!(ocr_fail_job["last_error_code"], "service_unreachable");
    assert!(ocr_fail_job["progress"].is_null());

    {
        let ro = ArchiveDb::open_readonly(&archive_root)?;
        let persisted_code: Option<String> = ro.conn().query_row(
            "SELECT last_error_code FROM maintenance_jobs WHERE name = 'enrich-ocr'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(persisted_code.as_deref(), Some("service_unreachable"));
        let attempt_rows: i64 = ro.conn().query_row(
            "SELECT COUNT(*) FROM enrich_attempts WHERE blob_sha256 = ?1",
            [&img_sha],
            |r| r.get(0),
        )?;
        assert_eq!(
            attempt_rows, 0,
            "unreachable sidecar must not poison enrich_attempts"
        );
    }

    // 3. Controllable mock sidecar: observe live `progress`, verify 409 on same kind and
    //    concurrent execution on the other kind, and confirm recovery clears `last_error_code`.
    let ocr_started = Arc::new(Notify::new());
    let ocr_release = Arc::new(Notify::new());
    let ocr_started_srv = Arc::clone(&ocr_started);
    let ocr_release_srv = Arc::clone(&ocr_release);

    let sidecar_app = axum::Router::new()
        .route(
            "/ocr",
            axum::routing::post(move || {
                let started = Arc::clone(&ocr_started_srv);
                let release = Arc::clone(&ocr_release_srv);
                async move {
                    started.notify_one();
                    release.notified().await;
                    axum::Json(serde_json::json!({ "text": "recovered ocr invoice" }))
                }
            }),
        )
        .route(
            "/transcribe",
            axum::routing::post(|| async {
                axum::Json(serde_json::json!({ "text": "transcribed voice note" }))
            }),
        );
    let sidecar_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let sidecar_addr = sidecar_listener.local_addr()?;
    let sidecar_handle = tokio::spawn(async move {
        let _ = axum::serve(sidecar_listener, sidecar_app).await;
    });
    std::env::set_var("WX_DB_ENRICH_ENDPOINT", format!("http://{sidecar_addr}"));

    let ocr_async_resp = client
        .post(format!(
            "{base_url}/api/admin/maintenance/enrich?kind=ocr&async=1"
        ))
        .bearer_auth("api-tok")
        .send()
        .await?;
    assert_eq!(ocr_async_resp.status(), reqwest::StatusCode::ACCEPTED);
    let ocr_async: serde_json::Value = ocr_async_resp.json().await?;
    assert_eq!(ocr_async["accepted"], true);
    assert_eq!(ocr_async["job"], "enrich-ocr");

    tokio::time::timeout(std::time::Duration::from_secs(5), ocr_started.notified())
        .await
        .expect("mock OCR sidecar should receive request");

    let live_status: serde_json::Value = client
        .get(format!("{base_url}/api/admin/maintenance/status"))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(live_status["jobs"]["enrich-ocr"]["running"], true);
    assert_eq!(
        live_status["jobs"]["enrich-ocr"]["progress"],
        serde_json::json!({ "done": 0, "total": 1 })
    );

    // Same kind rejects with 409 Conflict while running; transcript runs concurrently.
    let dup_ocr = client
        .post(format!(
            "{base_url}/api/admin/maintenance/enrich?kind=ocr&async=1"
        ))
        .bearer_auth("api-tok")
        .send()
        .await?;
    assert_eq!(dup_ocr.status(), reqwest::StatusCode::CONFLICT);

    let tx_rep: serde_json::Value = client
        .post(format!(
            "{base_url}/api/admin/maintenance/enrich?kind=transcript"
        ))
        .bearer_auth("api-tok")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(tx_rep["scanned"], 2);
    assert_eq!(tx_rep["enriched"], 2);

    ocr_release.notify_one();

    // Poll until async `enrich-ocr` finishes and clears progress + error state.
    let mut final_status = serde_json::Value::Null;
    for _ in 0..100 {
        let s: serde_json::Value = client
            .get(format!("{base_url}/api/admin/maintenance/status"))
            .bearer_auth("api-tok")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if s["jobs"]["enrich-ocr"]["running"] == false {
            final_status = s;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(final_status["jobs"]["enrich-ocr"]["running"], false);
    assert!(final_status["jobs"]["enrich-ocr"]["last_error"].is_null());
    assert!(final_status["jobs"]["enrich-ocr"]["last_error_code"].is_null());
    assert!(final_status["jobs"]["enrich-ocr"]["progress"].is_null());
    assert_eq!(final_status["jobs"]["enrich-transcript"]["running"], false);
    assert!(final_status["jobs"]["enrich-transcript"]["last_error"].is_null());
    assert!(final_status["jobs"]["enrich-transcript"]["last_error_code"].is_null());
    assert!(final_status["jobs"]["enrich-transcript"]["progress"].is_null());
    assert!(final_status["jobs"].get("enrich").is_none());

    {
        let ro = ArchiveDb::open_readonly(&archive_root)?;
        let (err, code): (Option<String>, Option<String>) = ro.conn().query_row(
            "SELECT last_error, last_error_code FROM maintenance_jobs WHERE name = 'enrich-ocr'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(err.is_none());
        assert!(code.is_none());
    }

    sidecar_handle.abort();
    server_handle.abort();
    Ok(())
}

async fn spawn_server_with_connect_info(
    root: PathBuf,
    api_token: Option<String>,
    sync_token: Option<String>,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let app = web::build_router_with_config(
        root,
        web::WebConfig {
            api_token,
            sync_token,
            search_flush_interval: Some(std::time::Duration::ZERO),
            ..Default::default()
        },
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    Ok((addr, handle))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auth_rate_limit_blocks_brute_force_on_status_and_protected_endpoints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let db = ArchiveDb::init(&archive_root, "wxid_owner")?;
    drop(db);

    let (addr, server_handle) = spawn_server_with_connect_info(
        archive_root,
        Some("master-secret-token".into()),
        Some("sync-secret-token".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. Missing-token probes must NEVER consume rate-limit quota.
    for _ in 0..15 {
        let st = client
            .get(format!("{base_url}/api/auth/status"))
            .header("X-Forwarded-For", "203.0.113.5")
            .send()
            .await?;
        assert_eq!(st.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = st.json().await?;
        assert_eq!(body["authenticated"], false);

        let prot = client
            .get(format!("{base_url}/api/status"))
            .header("X-Forwarded-For", "203.0.113.5")
            .send()
            .await?;
        assert_eq!(prot.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    // 2. Repeated invalid tokens on /api/auth/status trigger 429 for that client IP only.
    for i in 0..10 {
        let resp = client
            .get(format!("{base_url}/api/auth/status"))
            .header("X-Forwarded-For", "203.0.113.10")
            .bearer_auth(format!("bad-guess-{i}"))
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body: serde_json::Value = resp.json().await?;
        assert_eq!(body["authenticated"], false);
    }
    let blocked_status = client
        .get(format!("{base_url}/api/auth/status"))
        .header("X-Forwarded-For", "203.0.113.10")
        .bearer_auth("master-secret-token")
        .send()
        .await?;
    assert_eq!(blocked_status.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked_status
        .headers()
        .contains_key(reqwest::header::RETRY_AFTER));

    // A different client IP is NOT locked out (per-client rate limiting).
    let other_client = client
        .get(format!("{base_url}/api/status"))
        .header("X-Forwarded-For", "198.51.100.20")
        .bearer_auth("master-secret-token")
        .send()
        .await?;
    assert_eq!(other_client.status(), reqwest::StatusCode::OK);

    // 3. Repeated invalid X-API-Token on /api/status triggers 429.
    for i in 0..10 {
        let resp = client
            .get(format!("{base_url}/api/status"))
            .header("X-Forwarded-For", "203.0.113.30")
            .header("X-API-Token", format!("wrong-api-{i}"))
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let blocked_api = client
        .get(format!("{base_url}/api/status"))
        .header("X-Forwarded-For", "203.0.113.30")
        .header("X-API-Token", "master-secret-token")
        .send()
        .await?;
    assert_eq!(blocked_api.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // 4. Repeated invalid X-Sync-Token on /api/sync/status triggers 429.
    for i in 0..10 {
        let resp = client
            .get(format!("{base_url}/api/sync/status"))
            .header("X-Forwarded-For", "203.0.113.40")
            .header("X-Sync-Token", format!("wrong-sync-{i}"))
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let blocked_sync = client
        .get(format!("{base_url}/api/sync/status"))
        .header("X-Forwarded-For", "203.0.113.40")
        .header("X-Sync-Token", "sync-secret-token")
        .send()
        .await?;
    assert_eq!(blocked_sync.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // 5. Repeated invalid Cookie on /api/status triggers 429.
    for i in 0..10 {
        let resp = client
            .get(format!("{base_url}/api/status"))
            .header("X-Forwarded-For", "203.0.113.50")
            .header("Cookie", format!("wx_db_token=forged-{i}"))
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let blocked_cookie = client
        .get(format!("{base_url}/api/status"))
        .header("X-Forwarded-For", "203.0.113.50")
        .header("Cookie", "wx_db_token=forged-11")
        .send()
        .await?;
    assert_eq!(blocked_cookie.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    server_handle.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_session_cookie_revocation_and_api_cache_control() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let db = ArchiveDb::init(&archive_root, "wxid_owner")?;
    drop(db);

    let master_token = "master-secret-token-xyz";
    let (addr, server_handle) = spawn_server(
        archive_root,
        Some(master_token.into()),
        Some("sync-secret-token".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Multi-hop RFC 7239 Forwarded header must set Secure on the minted cookie.
    let https_login = client
        .post(format!("{base_url}/api/auth/login"))
        .header(
            "Forwarded",
            "for=198.51.100.1;proto=https, for=127.0.0.1;proto=http",
        )
        .json(&serde_json::json!({ "token": master_token }))
        .send()
        .await?;
    assert_eq!(https_login.status(), reqwest::StatusCode::OK);
    let https_set_cookie = https_login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .expect("Set-Cookie header present")
        .to_str()?;
    assert!(https_set_cookie.contains("Secure"));
    assert!(https_set_cookie.contains("HttpOnly"));
    assert!(https_set_cookie.contains("SameSite=Strict"));

    // Plain HTTP login mints a signed v1 session cookie that does NOT contain the raw master token.
    let login = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&serde_json::json!({ "token": master_token }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let set_cookie = login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .expect("Set-Cookie header present")
        .to_str()?
        .to_string();
    let cookie_pair = set_cookie.split(';').next().unwrap().to_string();
    let cookie_val = cookie_pair
        .strip_prefix("wx_db_token=")
        .expect("wx_db_token cookie");
    assert!(
        cookie_val.starts_with("v1."),
        "expected signed v1 session token, got {cookie_val}"
    );
    assert_ne!(cookie_val, master_token);
    assert!(!cookie_val.contains(master_token));

    // Raw master token placed directly into Cookie must be rejected.
    let raw_cookie_resp = client
        .get(format!("{base_url}/api/status"))
        .header("Cookie", format!("wx_db_token={master_token}"))
        .send()
        .await?;
    assert_eq!(raw_cookie_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Signed session cookie works on /api/status and /api/auth/status, and responses carry
    // `Cache-Control: no-store`.
    let status_resp = client
        .get(format!("{base_url}/api/status"))
        .header("Cookie", &cookie_pair)
        .send()
        .await?;
    assert_eq!(status_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        status_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let auth_status = client
        .get(format!("{base_url}/api/auth/status"))
        .header("Cookie", &cookie_pair)
        .send()
        .await?;
    assert_eq!(auth_status.status(), reqwest::StatusCode::OK);
    assert_eq!(
        auth_status
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let auth_status_json: serde_json::Value = auth_status.json().await?;
    assert_eq!(auth_status_json["authenticated"], true);

    // Logout clears the cookie and revokes the session server-side so replaying it fails with 401.
    let logout_resp = client
        .post(format!("{base_url}/api/auth/logout"))
        .header("Cookie", &cookie_pair)
        .send()
        .await?;
    assert_eq!(logout_resp.status(), reqwest::StatusCode::OK);
    let cleared = logout_resp
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(cleared.contains("Max-Age=0"));

    let replayed = client
        .get(format!("{base_url}/api/status"))
        .header("Cookie", &cookie_pair)
        .send()
        .await?;
    assert_eq!(replayed.status(), reqwest::StatusCode::UNAUTHORIZED);

    server_handle.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn csrf_blocks_cross_origin_and_same_site_posts_while_allowing_same_origin_and_bearer(
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let db = ArchiveDb::init(&archive_root, "wxid_owner")?;
    drop(db);

    // 1. Cookie-authenticated server: reject cross-origin / same-site browser POSTs, allow
    //    same-origin cookie POSTs and explicit Bearer-authenticated POSTs.
    let (addr, auth_handle) = spawn_server(
        archive_root.clone(),
        Some("csrf-master-token".into()),
        Some("csrf-sync-token".into()),
    )
    .await?;
    let base_url = format!("http://{addr}");
    let client = reqwest::Client::new();

    let login = client
        .post(format!("{base_url}/api/auth/login"))
        .json(&serde_json::json!({ "token": "csrf-master-token" }))
        .send()
        .await?;
    assert_eq!(login.status(), reqwest::StatusCode::OK);
    let cookie_pair = login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .unwrap()
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // Cross-origin Origin header -> 403 Forbidden.
    let bad_origin = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Origin", "http://evil.example")
        .send()
        .await?;
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // Sec-Fetch-Site: cross-site -> 403 Forbidden.
    let bad_sfs_cross = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(bad_sfs_cross.status(), reqwest::StatusCode::FORBIDDEN);

    // Sec-Fetch-Site: same-site (e.g. sibling port on 127.0.0.1 or sibling subdomain) -> 403 Forbidden.
    let bad_sfs_same_site = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Sec-Fetch-Site", "same-site")
        .send()
        .await?;
    assert_eq!(bad_sfs_same_site.status(), reqwest::StatusCode::FORBIDDEN);

    // Different port on same loopback host -> 403 Forbidden.
    let other_port = if addr.port() == 65535 {
        addr.port() - 1
    } else {
        addr.port() + 1
    };
    let bad_port = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Origin", format!("http://127.0.0.1:{other_port}"))
        .send()
        .await?;
    assert_eq!(bad_port.status(), reqwest::StatusCode::FORBIDDEN);

    // Cross-origin Referer -> 403 Forbidden.
    let bad_referer = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Referer", "http://evil.example/page")
        .send()
        .await?;
    assert_eq!(bad_referer.status(), reqwest::StatusCode::FORBIDDEN);

    // Same-origin Origin + Sec-Fetch-Site: same-origin -> 200 OK.
    let same_origin_ok = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .header("Cookie", &cookie_pair)
        .header("Origin", &base_url)
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await?;
    assert_eq!(same_origin_ok.status(), reqwest::StatusCode::OK);

    // Explicit Authorization: Bearer header bypasses browser cookie CSRF checks -> 200 OK.
    let bearer_ok = client
        .post(format!("{base_url}/api/admin/maintenance/verify"))
        .bearer_auth("csrf-master-token")
        .header("Origin", "http://evil.example")
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(bearer_ok.status(), reqwest::StatusCode::OK);

    auth_handle.abort();
    let _ = auth_handle.await;

    // 2. `--no-auth` mode still enforces CSRF validation on browser state-changing requests.
    let dir2 = tempfile::tempdir()?;
    let noauth_root = dir2.path().join("archive");
    let db2 = ArchiveDb::init(&noauth_root, "wxid_owner")?;
    drop(db2);
    let (noauth_addr, noauth_handle) = spawn_server(noauth_root, None, None).await?;
    let noauth_url = format!("http://{noauth_addr}");

    let noauth_blocked = client
        .post(format!("{noauth_url}/api/admin/maintenance/verify"))
        .header("Origin", "http://evil.example")
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?;
    assert_eq!(noauth_blocked.status(), reqwest::StatusCode::FORBIDDEN);

    let noauth_same_origin = client
        .post(format!("{noauth_url}/api/admin/maintenance/verify"))
        .header("Origin", &noauth_url)
        .header("Sec-Fetch-Site", "same-origin")
        .send()
        .await?;
    assert_eq!(noauth_same_origin.status(), reqwest::StatusCode::OK);

    let noauth_cli = client
        .post(format!("{noauth_url}/api/admin/maintenance/verify"))
        .send()
        .await?;
    assert_eq!(noauth_cli.status(), reqwest::StatusCode::OK);

    noauth_handle.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ingest_stream_rejects_truncated_huge_blob_frame_without_oom() -> Result<()> {
    let forged_sha = "f".repeat(64);
    let forged_wire = format!(
        "B {forged_sha} {}\n0123456789",
        wx_db::protocol::sync_wire::MAX_STREAM_BLOB_BYTES
    );

    // 1. Direct wire parser fails fast with truncated payload error without pre-allocating 256 MiB.
    let err = wx_db::protocol::sync_wire::parse_ingest_stream(
        std::io::Cursor::new(forged_wire.as_bytes()),
        |_, _| Ok(()),
    )
    .expect_err("truncated huge blob frame must fail fast");
    assert!(
        err.to_string().contains("truncated blob payload"),
        "unexpected parse_ingest_stream error: {err:#}"
    );

    // 2. End-to-end HTTP POST /api/sync/ingest-stream rejects the forged stream cleanly with 400.
    let dir = tempfile::tempdir()?;
    let archive_root = dir.path().join("archive");
    let db = ArchiveDb::init(&archive_root, "wxid_owner")?;
    drop(db);

    let (addr, server_handle) = spawn_server(
        archive_root,
        Some("api-tok".into()),
        Some("sync-tok".into()),
    )
    .await?;
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/sync/ingest-stream"))
        .bearer_auth("sync-tok")
        .body(forged_wire)
        .send()
        .await?;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    server_handle.abort();
    Ok(())
}
