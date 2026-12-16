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

    // 4. Truncated ingest-stream rejected with 400 and zero partial commit.
    let mut bad_wire = Vec::new();
    let rec = serde_json::to_vec(&make_event(99, "truncated-should-fail", None).record)?;
    wx_db::wechat::spool::write_ingest_stream_raw(&mut bad_wire, &HashMap::new(), &[rec])?;
    bad_wire.truncate(bad_wire.len() - 2); // strip terminating `E\n`
    let bad_resp = client
        .post(format!("{base_url}/api/sync/ingest-stream"))
        .bearer_auth("sync-tok")
        .body(bad_wire)
        .send()
        .await?;
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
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
