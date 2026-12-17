use super::*;

// ============================================================================
// HTTPS Sync Ingestion API (`/api/sync/*`, protected by `WX_DB_SYNC_TOKEN`)
// ============================================================================

pub(super) async fn api_sync_status(State(st): State<Arc<WebState>>) -> Response {
    api_status(State(st)).await
}

#[derive(Deserialize)]
pub(super) struct SyncBlobsMissingBody {
    pub(super) sha256: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct SyncUpgradeTargetsBody {
    pub(super) targets: Vec<crate::db::ThumbUpgradeQuery>,
}

pub(super) async fn api_sync_attachment_upgrade_targets(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncUpgradeTargetsBody>,
) -> Response {
    if body.targets.len() > MAX_UPGRADE_TARGET_QUERIES {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many targets in single request (max {MAX_UPGRADE_TARGET_QUERIES})"),
        )
            .into_response();
    }
    for t in &body.targets {
        let role = t.role.trim();
        if role != "video" && role != "image" {
            return (
                StatusCode::BAD_REQUEST,
                format!("unsupported upgrade role: {role:?}"),
            )
                .into_response();
        }
        let sha = t.thumb_sha256.trim().to_ascii_lowercase();
        if objects::validate_sha256(&sha).is_err() {
            return (
                StatusCode::BAD_REQUEST,
                format!("invalid SHA-256 digest: {:?}", t.thumb_sha256),
            )
                .into_response();
        }
    }
    let targets = body.targets;
    run_read(st, move |_st, db| {
        match db.find_thumb_upgrade_targets(&targets) {
            Ok(matches) => Json(serde_json::json!({ "matches": matches })).into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")).into_response(),
        }
    })
    .await
}

pub(super) async fn api_sync_blobs_missing(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncBlobsMissingBody>,
) -> Response {
    if body.sha256.len() > MAX_MISSING_CHECK_SHAS {
        return (
            StatusCode::BAD_REQUEST,
            format!("too many hashes in single request (max {MAX_MISSING_CHECK_SHAS})"),
        )
            .into_response();
    }
    let paths = st.paths.clone();
    let db = match st.read_db().await {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    run_blocking(move || {
        let blocked = db.blocked_blob_filter().unwrap_or_default();
        let mut missing = Vec::new();
        for sha in &body.sha256 {
            let lower = sha.trim().to_ascii_lowercase();
            let Ok(dst) = objects::object_path(&paths, &lower) else {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("invalid SHA-256 digest: {sha:?}"),
                )
                    .into_response();
            };
            // Never ask clients to re-upload purged or blocklisted blobs.
            if !blocked.is_blocked(&lower) && !dst.exists() {
                missing.push(lower);
            }
        }
        Json(serde_json::json!({ "missing": missing })).into_response()
    })
    .await
}

pub(super) struct TempPathGuard {
    pub(super) path: Option<PathBuf>,
}

impl TempPathGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &std::path::Path {
        self.path.as_deref().expect("temp path active")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = fs::remove_file(p);
        }
    }
}

pub(super) async fn api_sync_blob_put(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
    body: Body,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };
    if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
        let len = tokio::fs::metadata(&dst)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        return Json(serde_json::json!({
            "sha256": sha,
            "bytes": len,
            "existed": true,
        }))
        .into_response();
    }
    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            return Json(serde_json::json!({
                "sha256": sha,
                "bytes": 0,
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let parent = dst.parent().expect("object shard dir").to_path_buf();
    if let Err(e) = tokio::fs::create_dir_all(&parent).await {
        return err_resp(e.into());
    }
    let tmp_path = parent.join(format!(".put-{}.tmp", uuid::Uuid::new_v4()));
    let mut tmp_file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return err_resp(e.into()),
    };
    let mut tmp_guard = TempPathGuard::new(tmp_path);

    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(tmp_file);
                return (
                    StatusCode::BAD_REQUEST,
                    format!("stream read error: {e}"),
                )
                    .into_response();
            }
        };
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_SYNC_BLOB_BYTES {
            drop(tmp_file);
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("blob exceeds max single-PUT size ({MAX_SYNC_BLOB_BYTES} bytes); use chunked upload"),
            )
                .into_response();
        }
        hasher.update(&chunk);
        if let Err(e) = tokio::io::AsyncWriteExt::write_all(&mut tmp_file, chunk.as_ref()).await {
            drop(tmp_file);
            return err_resp(e.into());
        }
    }

    let actual = hex::encode(hasher.finalize());
    if actual != sha {
        drop(tmp_file);
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("blob SHA-256 mismatch (expected {sha}, got {actual})"),
        )
            .into_response();
    }

    if let Err(e) = tokio::io::AsyncWriteExt::flush(&mut tmp_file).await {
        drop(tmp_file);
        return err_resp(e.into());
    }
    let std_file = tmp_file.into_std().await;
    let install_res = tokio::task::spawn_blocking(move || -> Result<bool> {
        std_file.sync_all()?;
        drop(std_file);
        if dst.exists() {
            return Ok(true);
        }
        match fs::rename(tmp_guard.path(), &dst) {
            Ok(()) => {
                tmp_guard.disarm();
                if let Ok(dir_f) = File::open(&parent) {
                    let _ = dir_f.sync_all();
                }
                Ok(false)
            }
            Err(_) if dst.exists() => Ok(true),
            Err(e) => Err(e.into()),
        }
    })
    .await;

    match install_res {
        Ok(Ok(existed)) => Json(serde_json::json!({
            "sha256": sha,
            "bytes": total,
            "existed": existed,
        }))
        .into_response(),
        Ok(Err(e)) => err_resp(e),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

pub(super) fn upload_part_path(paths: &ArchivePaths, sha256: &str) -> PathBuf {
    paths
        .incoming_dir()
        .join("uploads")
        .join(format!("{sha256}.part"))
}

#[derive(Deserialize)]
pub(super) struct SyncUploadInitBody {
    pub(super) sha256: String,
    pub(super) total_bytes: u64,
}

pub(super) async fn api_sync_upload_init(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SyncUploadInitBody>,
) -> Response {
    let sha = body.sha256.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };
    if body.total_bytes == 0 || body.total_bytes > MAX_CHUNKED_UPLOAD_TOTAL_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            format!("invalid total_bytes (must be 1..={MAX_CHUNKED_UPLOAD_TOTAL_BYTES})"),
        )
            .into_response();
    }

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;

    if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
        return Json(serde_json::json!({
            "status": "complete",
            "sha256": sha,
            "offset": body.total_bytes,
            "chunk_size": sync_wire::UPLOAD_CHUNK_BYTES,
        }))
        .into_response();
    }
    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            return Json(serde_json::json!({
                "status": "complete",
                "sha256": sha,
                "offset": body.total_bytes,
                "chunk_size": sync_wire::UPLOAD_CHUNK_BYTES,
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let part_path = upload_part_path(&st.paths, &sha);
    let sweep_paths = st.paths.clone();
    let total_bytes = body.total_bytes;
    let init_res = tokio::task::spawn_blocking(move || -> Result<u64> {
        let _ = objects::maybe_sweep_stale_incoming(
            &sweep_paths,
            Duration::from_secs(7 * 24 * 3600),
        );
        if let Some(parent) = part_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if part_path.exists() {
            let cur_len = fs::metadata(&part_path)?.len();
            if cur_len <= total_bytes {
                return Ok(cur_len);
            }
            let _ = fs::remove_file(&part_path);
        }
        File::create(&part_path)?;
        Ok(0)
    })
    .await;

    match init_res {
        Ok(Ok(offset)) => Json(serde_json::json!({
            "status": "uploading",
            "sha256": sha,
            "offset": offset,
            "chunk_size": sync_wire::UPLOAD_CHUNK_BYTES,
        }))
        .into_response(),
        Ok(Err(e)) => err_resp(e),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

pub(super) async fn api_sync_upload_patch(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    if let Err(e) = objects::validate_sha256(&sha) {
        return (StatusCode::BAD_REQUEST, format!("{e}")).into_response();
    }
    let Some(offset) = headers
        .get("x-upload-offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "missing or invalid X-Upload-Offset header",
        )
            .into_response();
    };
    let expected_chunk_sha = headers
        .get("x-chunk-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let bytes = match body::to_bytes(body, MAX_UPLOAD_CHUNK_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("chunk read failed or exceeds {MAX_UPLOAD_CHUNK_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };
    if let Some(ref want) = expected_chunk_sha {
        let actual = objects::sha256_bytes(&bytes);
        if actual != *want {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("chunk SHA-256 mismatch (expected {want}, got {actual})"),
            )
                .into_response();
        }
    }

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;
    let part_path = upload_part_path(&st.paths, &sha);

    let sha_bg = sha.clone();
    let patch_res =
        tokio::task::spawn_blocking(move || -> Result<std::result::Result<u64, u64>> {
            if !part_path.exists() {
                bail!("upload session not initialized for {sha_bg}");
            }
            let cur_len = fs::metadata(&part_path)?.len();
            if cur_len != offset {
                return Ok(Err(cur_len));
            }
            ensure!(
                cur_len.saturating_add(bytes.len() as u64) <= MAX_CHUNKED_UPLOAD_TOTAL_BYTES,
                "upload exceeds maximum allowed size"
            );
            let mut f = OpenOptions::new().append(true).open(&part_path)?;
            f.write_all(&bytes)?;
            f.flush()?;
            Ok(Ok(cur_len + bytes.len() as u64))
        })
        .await;

    match patch_res {
        Ok(Ok(Ok(new_offset))) => Json(serde_json::json!({
            "sha256": sha,
            "offset": new_offset,
        }))
        .into_response(),
        Ok(Ok(Err(expected_offset))) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "offset mismatch",
                "expected_offset": expected_offset,
            })),
        )
            .into_response(),
        Ok(Err(e)) => (StatusCode::NOT_FOUND, format!("{e}")).into_response(),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

pub(super) async fn api_sync_upload_complete(
    State(st): State<Arc<WebState>>,
    AxumPath(raw_sha): AxumPath<String>,
) -> Response {
    let sha = raw_sha.trim().to_ascii_lowercase();
    let dst = match objects::object_path(&st.paths, &sha) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };

    let lock = st.upload_lock(&sha);
    let _guard = lock.lock().await;
    let part_path = upload_part_path(&st.paths, &sha);

    if let Ok(db) = st.read_db().await {
        let sha_check = sha.clone();
        let is_blocked = tokio::task::spawn_blocking(move || db.is_blob_blocked(&sha_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if is_blocked {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Json(serde_json::json!({
                "sha256": sha,
                "bytes": 0,
                "status": "complete",
                "skipped_blocklisted": true,
            }))
            .into_response();
        }
    }

    let sha_bg = sha.clone();
    let complete_res = tokio::task::spawn_blocking(
        move || -> std::result::Result<u64, (StatusCode, String)> {
            if dst.exists() {
                let _ = fs::remove_file(&part_path);
                let len = fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                return Ok(len);
            }
            if !part_path.exists() {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("upload part not found for {sha_bg}"),
                ));
            }
            let (actual, len) = objects::sha256_file(&part_path)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            if actual != sha_bg {
                let _ = fs::remove_file(&part_path);
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("completed upload SHA-256 mismatch (expected {sha_bg}, got {actual})"),
                ));
            }
            let parent = dst.parent().expect("object shard dir");
            fs::create_dir_all(parent)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            File::open(&part_path)
                .and_then(|f| f.sync_all())
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            if let Err(e) = fs::rename(&part_path, &dst) {
                if dst.exists() {
                    let _ = fs::remove_file(&part_path);
                } else {
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")));
                }
            }
            if let Ok(dir_f) = File::open(parent) {
                let _ = dir_f.sync_all();
            }
            Ok(len)
        },
    )
    .await;

    match complete_res {
        Ok(Ok(bytes)) => Json(serde_json::json!({
            "sha256": sha,
            "bytes": bytes,
            "status": "complete",
        }))
        .into_response(),
        Ok(Err((status, msg))) => (status, msg).into_response(),
        Err(e) => err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct SyncIngestParams {
    #[serde(default)]
    pub(super) no_index: Option<String>,
    #[serde(default)]
    pub(super) flush_index: Option<String>,
}

impl SyncIngestParams {
    fn skip_index(&self) -> bool {
        self.no_index
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }

    fn force_flush(&self) -> bool {
        self.flush_index
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    }
}

fn decompress_zstd_bounded(raw: &[u8], max_bytes: usize, label: &str) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let decoder = zstd::stream::read::Decoder::new(raw).context("invalid zstd header")?;
    let mut limited = decoder.take((max_bytes + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .with_context(|| format!("invalid zstd {label} payload"))?;
    ensure!(
        out.len() <= max_bytes,
        "decompressed {label} exceeds maximum allowed size ({max_bytes} bytes)"
    );
    Ok(out)
}

async fn commit_sync_records(
    st: &Arc<WebState>,
    records: Vec<IngestRecord>,
    no_index: bool,
    force_flush: bool,
) -> Result<(IngestStats, usize)> {
    let records_len = records.len();
    let st_w = Arc::clone(st);
    let (stats, indexed) = st
        .write_actor
        .run(move |db| {
            let stats = if records.is_empty() {
                IngestStats::default()
            } else {
                db.ingest_batch(&records)?
            };
            let indexed = if !no_index && !records.is_empty() {
                if st_w.should_flush_search_now(records_len, force_flush) {
                    let n = search::sync_dirty_opts(db, false)?;
                    st_w.mark_search_flushed();
                    n
                } else {
                    0
                }
            } else {
                0
            };
            Ok((stats, indexed))
        })
        .await?;
    if records_len > 0 {
        st.after_write(indexed > 0).await;
    }
    Ok((stats, indexed))
}

fn stage_ingest_stream<R: std::io::BufRead, F: Fn(&str) -> bool>(
    r: R,
    paths: &ArchivePaths,
    is_blocked: F,
) -> Result<(usize, Vec<IngestRecord>)> {
    let mut blobs_received = 0usize;
    let mut tracker = objects::BatchSyncTracker::new();
    let records = sync_wire::parse_ingest_stream(r, |sha, bytes| {
        if !is_blocked(sha) {
            tracker.put_bytes_with_verified_sha_staged(paths, sha, bytes)?;
            blobs_received += 1;
        }
        Ok(())
    })?;
    tracker.flush(paths)?;
    Ok((blobs_received, records))
}

pub(super) async fn api_sync_ingest_stream(
    State(st): State<Arc<WebState>>,
    AxumQuery(params): AxumQuery<SyncIngestParams>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let raw = match body::to_bytes(body, MAX_SYNC_STREAM_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("ingest-stream body failed or exceeds {MAX_SYNC_STREAM_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };
    let is_zstd = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));

    // Phase 1 (outside Single-Writer Actor): optional zstd decode, parse stream frames, verify
    // SHA-256 of every B blob, install unblocked immutable blobs into `objects/`, and enforce `E\n`.
    let paths = st.paths.clone();
    let blocked = match st.read_db().await {
        Ok(db) => tokio::task::spawn_blocking(move || db.blocked_blob_filter())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let staged = tokio::task::spawn_blocking(move || -> Result<(usize, Vec<IngestRecord>)> {
        if is_zstd {
            let decoded = decompress_zstd_bounded(raw.as_ref(), MAX_SYNC_STREAM_BYTES, "ingest-stream")?;
            stage_ingest_stream(
                BufReader::new(decoded.as_slice()),
                &paths,
                |sha| blocked.is_blocked(sha),
            )
        } else {
            stage_ingest_stream(
                BufReader::new(raw.as_ref()),
                &paths,
                |sha| blocked.is_blocked(sha),
            )
        }
    })
    .await;

    let (blobs_received, records) = match staged {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    let records_received = records.len();
    match commit_sync_records(&st, records, params.skip_index(), params.force_flush()).await {
        Ok((stats, indexed)) => Json(sync_wire::IngestStreamReport {
            blobs_received,
            records_received,
            stats,
            indexed,
        })
        .into_response(),
        Err(e) => err_resp(e),
    }
}

pub(super) async fn api_sync_batch(
    State(st): State<Arc<WebState>>,
    AxumQuery(params): AxumQuery<SyncIngestParams>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let raw = match body::to_bytes(body, MAX_SYNC_BATCH_BYTES).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("batch body failed or exceeds {MAX_SYNC_BATCH_BYTES} bytes: {e}"),
            )
                .into_response();
        }
    };

    let is_zstd = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("zstd"));
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().starts_with("application/json"));

    let parsed = tokio::task::spawn_blocking(move || -> Result<Vec<IngestRecord>> {
        let payload: Vec<u8> = if is_zstd {
            decompress_zstd_bounded(raw.as_ref(), MAX_SYNC_BATCH_BYTES, "batch")?
        } else {
            raw.to_vec()
        };
        if is_json {
            #[derive(Deserialize)]
            struct JsonBatch {
                records: Vec<IngestRecord>,
            }
            let b: JsonBatch =
                serde_json::from_slice(&payload).context("invalid JSON batch payload")?;
            return Ok(b.records);
        }
        let mut records = Vec::new();
        for (idx, line) in payload.split(|&b| b == b'\n').enumerate() {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let rec: IngestRecord = serde_json::from_slice(line)
                .with_context(|| format!("invalid JSONL ingest record on line {}", idx + 1))?;
            records.push(rec);
        }
        Ok(records)
    })
    .await;

    let records = match parsed {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    match commit_sync_records(&st, records, params.skip_index(), params.force_flush()).await {
        Ok((stats, indexed)) => Json(serde_json::json!({
            "stats": stats,
            "indexed_dirty": indexed,
        }))
        .into_response(),
        Err(e) => err_resp(e),
    }
}

