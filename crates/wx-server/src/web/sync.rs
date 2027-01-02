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
        let mut found = Vec::new();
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
            if !blocked.is_blocked(&lower) {
                match dst.try_exists() {
                    Ok(true) => found.push(lower),
                    Ok(false) => missing.push(lower),
                    Err(e) => return err_resp(e.into()),
                }
            }
        }
        let registered = match db.registered_present_blobs(&found) {
            Ok(registered) => registered,
            Err(e) => return err_resp(e),
        };
        let unconfirmed = found
            .iter()
            .filter(|sha| !registered.contains(*sha))
            .map(|sha| objects::object_path(&paths, sha))
            .collect::<Result<Vec<_>>>();
        if let Err(e) = unconfirmed.and_then(|files| objects::sync_object_files(&paths, &files)) {
            return err_resp(e);
        }
        Json(serde_json::json!({ "missing": missing })).into_response()
    })
    .await
}

fn confirm_existing_upload(paths: &ArchivePaths, dst: PathBuf) -> Result<Option<u64>> {
    match fs::metadata(&dst) {
        Ok(meta) => {
            objects::sync_object_files(paths, &[dst])?;
            Ok(Some(meta.len()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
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
        let paths = st.paths.clone();
        let dst = dst.clone();
        match tokio::task::spawn_blocking(move || confirm_existing_upload(&paths, dst)).await {
            Ok(Ok(Some(len))) => {
                return Json(serde_json::json!({
                    "sha256": sha,
                    "bytes": len,
                    "existed": true,
                }))
                .into_response()
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => return err_resp(e),
            Err(e) => return err_resp(e.into()),
        }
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
    let (tmp_file, tmp_path) = match tokio::task::spawn_blocking(move || {
        tempfile::NamedTempFile::new_in(parent).map(|file| file.into_parts())
    })
    .await
    {
        Ok(Ok(parts)) => parts,
        Ok(Err(e)) => return err_resp(e.into()),
        Err(e) => return err_resp(e.into()),
    };
    let mut tmp_file = tokio::fs::File::from_std(tmp_file);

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
    drop(tmp_file.into_std().await);
    let paths_install = st.paths.clone();
    let sha_install = sha.clone();
    let install_res = tokio::task::spawn_blocking(move || {
        objects::publish_verified_blob_temp(&paths_install, &sha_install, tmp_path)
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

    let guard = st.upload_lock(&sha).lock_owned().await;

    if tokio::fs::try_exists(&dst).await.unwrap_or(false) {
        let paths = st.paths.clone();
        match tokio::task::spawn_blocking(move || confirm_existing_upload(&paths, dst)).await {
            Ok(Ok(Some(_))) => {
                return Json(serde_json::json!({
                    "status": "complete",
                    "sha256": sha,
                    "offset": body.total_bytes,
                    "chunk_size": sync_wire::UPLOAD_CHUNK_BYTES,
                }))
                .into_response()
            }
            Ok(Ok(None)) => {}
            Ok(Err(e)) => return err_resp(e),
            Err(e) => return err_resp(e.into()),
        }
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
        let _guard = guard;
        let _ =
            objects::maybe_sweep_stale_incoming(&sweep_paths, Duration::from_secs(7 * 24 * 3600));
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

    let guard = st.upload_lock(&sha).lock_owned().await;
    let part_path = upload_part_path(&st.paths, &sha);

    enum UploadPatchOutcome {
        Appended(u64),
        OffsetMismatch(u64),
        NotFound(String),
        PayloadTooLarge(String),
    }

    let sha_bg = sha.clone();
    let patch_res = tokio::task::spawn_blocking(move || -> Result<UploadPatchOutcome> {
        let _guard = guard;
        if !part_path.exists() {
            return Ok(UploadPatchOutcome::NotFound(format!(
                "upload session not initialized for {sha_bg}"
            )));
        }
        let cur_len = fs::metadata(&part_path)?.len();
        if cur_len != offset {
            return Ok(UploadPatchOutcome::OffsetMismatch(cur_len));
        }
        if cur_len.saturating_add(bytes.len() as u64) > MAX_CHUNKED_UPLOAD_TOTAL_BYTES {
            return Ok(UploadPatchOutcome::PayloadTooLarge(
                "upload exceeds maximum allowed size".to_string(),
            ));
        }
        let mut f = OpenOptions::new().append(true).open(&part_path)?;
        f.write_all(&bytes)?;
        f.flush()?;
        Ok(UploadPatchOutcome::Appended(cur_len + bytes.len() as u64))
    })
    .await;

    match patch_res {
        Ok(Ok(UploadPatchOutcome::Appended(new_offset))) => Json(serde_json::json!({
            "sha256": sha,
            "offset": new_offset,
        }))
        .into_response(),
        Ok(Ok(UploadPatchOutcome::OffsetMismatch(expected_offset))) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "offset mismatch",
                "expected_offset": expected_offset,
            })),
        )
            .into_response(),
        Ok(Ok(UploadPatchOutcome::NotFound(msg))) => {
            (StatusCode::NOT_FOUND, msg).into_response()
        }
        Ok(Ok(UploadPatchOutcome::PayloadTooLarge(msg))) => {
            (StatusCode::PAYLOAD_TOO_LARGE, msg).into_response()
        }
        Ok(Err(e)) => err_resp(e),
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

    let guard = st.upload_lock(&sha).lock_owned().await;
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
    let paths_bg = st.paths.clone();
    let complete_res =
        tokio::task::spawn_blocking(move || -> std::result::Result<u64, (StatusCode, String)> {
            let _guard = guard;
            let existing = confirm_existing_upload(&paths_bg, dst)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
            if let Some(len) = existing {
                let _ = fs::remove_file(&part_path);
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
            objects::install_verified_blob_file(&paths_bg, &sha_bg, &part_path)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))?;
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

/// Decode error distinguishing oversized decompressed payloads (HTTP 413) from malformed
/// frames or records (HTTP 400).
#[derive(Debug)]
enum SyncDecodeError {
    PayloadTooLarge(String),
    BadRequest(anyhow::Error),
}

impl SyncDecodeError {
    fn into_response(self) -> Response {
        match self {
            Self::PayloadTooLarge(msg) => (StatusCode::PAYLOAD_TOO_LARGE, msg).into_response(),
            Self::BadRequest(e) => (StatusCode::BAD_REQUEST, format!("{e:#}")).into_response(),
        }
    }
}

/// Streaming reader wrapper that enforces a strict `max_bytes` decompressed ceiling without
/// buffering the entire payload in memory. Sets `exceeded` and returns an error as soon as a
/// `(max_bytes + 1)`-th byte is produced by `inner`.
struct BoundedReader<R> {
    inner: R,
    remaining: usize,
    max_bytes: usize,
    label: &'static str,
    exceeded: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<R> BoundedReader<R> {
    fn new(
        inner: R,
        max_bytes: usize,
        label: &'static str,
        exceeded: std::rc::Rc<std::cell::Cell<bool>>,
    ) -> Self {
        Self {
            inner,
            remaining: max_bytes,
            max_bytes,
            label,
            exceeded,
        }
    }
}

impl<R: std::io::Read> std::io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            loop {
                match self.inner.read(&mut probe) {
                    Ok(0) => return Ok(0),
                    Ok(_) => {
                        self.exceeded.set(true);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "decompressed {} exceeds maximum allowed size ({} bytes)",
                                self.label, self.max_bytes
                            ),
                        ));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }
        let limit = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..limit])?;
        self.remaining -= n;
        Ok(n)
    }
}

const MAX_ZSTD_WINDOW_LOG: u32 = 23; // 8 MiB max decoder window (prevents 128 MiB zstd window DoS)
const MAX_BATCH_RECORDS: usize = sync_wire::MAX_STREAM_RECORDS;
pub(super) const MAX_CONCURRENT_SYNC_DECODES: usize = 4;

/// Streaming serde seed that enforces an upper bound on `records` array elements during
/// deserialization so zstd-compressed record bombs abort immediately before exhausting RAM.
struct BoundedRecordsSeed {
    max_records: usize,
    exceeded: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<'de> serde::de::DeserializeSeed<'de> for BoundedRecordsSeed {
    type Value = Vec<IngestRecord>;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RecordsSeqVisitor {
            max_records: usize,
            exceeded: std::rc::Rc<std::cell::Cell<bool>>,
        }

        impl<'de> serde::de::Visitor<'de> for RecordsSeqVisitor {
            type Value = Vec<IngestRecord>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a sequence of IngestRecord objects")
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut records = Vec::new();
                while let Some(rec) = seq.next_element::<IngestRecord>()? {
                    if records.len() >= self.max_records {
                        self.exceeded.set(true);
                        return Err(serde::de::Error::custom(format!(
                            "batch exceeds maximum record count ({})",
                            self.max_records
                        )));
                    }
                    records.push(rec);
                }
                Ok(records)
            }
        }

        deserializer.deserialize_seq(RecordsSeqVisitor {
            max_records: self.max_records,
            exceeded: self.exceeded,
        })
    }
}

struct JsonBatchSeed {
    max_records: usize,
    exceeded: std::rc::Rc<std::cell::Cell<bool>>,
}

impl<'de> serde::de::DeserializeSeed<'de> for JsonBatchSeed {
    type Value = Vec<IngestRecord>;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct JsonBatchVisitor {
            max_records: usize,
            exceeded: std::rc::Rc<std::cell::Cell<bool>>,
        }

        impl<'de> serde::de::Visitor<'de> for JsonBatchVisitor {
            type Value = Vec<IngestRecord>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a JSON batch object with a 'records' array")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut records: Option<Vec<IngestRecord>> = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "records" {
                        if records.is_some() {
                            return Err(serde::de::Error::duplicate_field("records"));
                        }
                        let seed = BoundedRecordsSeed {
                            max_records: self.max_records,
                            exceeded: std::rc::Rc::clone(&self.exceeded),
                        };
                        records = Some(map.next_value_seed(seed)?);
                    } else {
                        let _: serde::de::IgnoredAny = map.next_value()?;
                    }
                }
                records.ok_or_else(|| serde::de::Error::missing_field("records"))
            }
        }

        deserializer.deserialize_map(JsonBatchVisitor {
            max_records: self.max_records,
            exceeded: self.exceeded,
        })
    }
}

fn parse_json_batch_slice_limited(
    payload: &[u8],
    max_records: usize,
) -> std::result::Result<Vec<IngestRecord>, SyncDecodeError> {
    let records_exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
    let mut de = serde_json::Deserializer::from_slice(payload);
    let seed = JsonBatchSeed {
        max_records,
        exceeded: std::rc::Rc::clone(&records_exceeded),
    };
    let res = serde::de::DeserializeSeed::deserialize(seed, &mut de)
        .and_then(|records| {
            de.end()?;
            Ok(records)
        })
        .context("invalid JSON batch payload");
    res.map_err(|e| {
        if records_exceeded.get() {
            SyncDecodeError::PayloadTooLarge(format!(
                "batch exceeds maximum record count ({max_records})"
            ))
        } else {
            SyncDecodeError::BadRequest(e)
        }
    })
}

fn parse_json_batch_reader_limited<R: std::io::Read>(
    r: R,
    max_records: usize,
    records_exceeded: std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<Vec<IngestRecord>> {
    let mut de = serde_json::Deserializer::from_reader(r);
    let seed = JsonBatchSeed {
        max_records,
        exceeded: records_exceeded,
    };
    let records = serde::de::DeserializeSeed::deserialize(seed, &mut de)
        .context("invalid JSON batch payload")?;
    de.end().context("invalid JSON batch payload")?;
    Ok(records)
}

fn parse_jsonl_batch_slice_limited(
    payload: &[u8],
    max_records: usize,
) -> std::result::Result<Vec<IngestRecord>, SyncDecodeError> {
    let mut records = Vec::new();
    for (idx, line) in payload.split(|&b| b == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if records.len() >= max_records {
            return Err(SyncDecodeError::PayloadTooLarge(format!(
                "batch exceeds maximum record count ({max_records})"
            )));
        }
        let rec: IngestRecord = serde_json::from_slice(line)
            .with_context(|| format!("invalid JSONL ingest record on line {}", idx + 1))
            .map_err(SyncDecodeError::BadRequest)?;
        records.push(rec);
    }
    Ok(records)
}

fn parse_jsonl_batch_reader_limited<R: std::io::BufRead>(
    mut r: R,
    max_records: usize,
    records_exceeded: std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<Vec<IngestRecord>> {
    let mut records = Vec::new();
    let mut line_buf = Vec::new();
    let mut line_no = 0usize;
    loop {
        line_buf.clear();
        let n = r.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let line = line_buf.strip_suffix(b"\n").unwrap_or(&line_buf);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if records.len() >= max_records {
            records_exceeded.set(true);
            anyhow::bail!("batch exceeds maximum record count ({max_records})");
        }
        let rec: IngestRecord = serde_json::from_slice(line)
            .with_context(|| format!("invalid JSONL ingest record on line {line_no}"))?;
        records.push(rec);
    }
    Ok(records)
}

fn new_bounded_zstd_decoder(
    raw: &[u8],
) -> std::result::Result<zstd::stream::read::Decoder<'static, BufReader<&[u8]>>, SyncDecodeError> {
    let mut decoder = zstd::stream::read::Decoder::new(raw)
        .context("invalid zstd header")
        .map_err(SyncDecodeError::BadRequest)?;
    decoder
        .window_log_max(MAX_ZSTD_WINDOW_LOG)
        .context("failed to configure zstd decoder window limit")
        .map_err(SyncDecodeError::BadRequest)?;
    Ok(decoder)
}

fn decode_batch_payload(
    raw: &[u8],
    is_zstd: bool,
    is_json: bool,
    max_bytes: usize,
) -> std::result::Result<Vec<IngestRecord>, SyncDecodeError> {
    decode_batch_payload_with_limit(raw, is_zstd, is_json, max_bytes, MAX_BATCH_RECORDS)
}

fn decode_batch_payload_with_limit(
    raw: &[u8],
    is_zstd: bool,
    is_json: bool,
    max_bytes: usize,
    max_records: usize,
) -> std::result::Result<Vec<IngestRecord>, SyncDecodeError> {
    if is_zstd {
        let bytes_exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
        let records_exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
        let decoder = new_bounded_zstd_decoder(raw)?;
        let bounded = BoundedReader::new(
            decoder,
            max_bytes,
            "batch",
            std::rc::Rc::clone(&bytes_exceeded),
        );
        let mut reader = BufReader::new(bounded);
        let res = if is_json {
            parse_json_batch_reader_limited(
                &mut reader,
                max_records,
                std::rc::Rc::clone(&records_exceeded),
            )
        } else {
            parse_jsonl_batch_reader_limited(
                &mut reader,
                max_records,
                std::rc::Rc::clone(&records_exceeded),
            )
        };
        res.map_err(|e| {
            if bytes_exceeded.get() {
                SyncDecodeError::PayloadTooLarge(format!(
                    "decompressed batch exceeds maximum allowed size ({max_bytes} bytes)"
                ))
            } else if records_exceeded.get() {
                SyncDecodeError::PayloadTooLarge(format!(
                    "batch exceeds maximum record count ({max_records})"
                ))
            } else {
                SyncDecodeError::BadRequest(e)
            }
        })
    } else {
        if raw.len() > max_bytes {
            return Err(SyncDecodeError::PayloadTooLarge(format!(
                "batch exceeds maximum allowed size ({max_bytes} bytes)"
            )));
        }
        if is_json {
            parse_json_batch_slice_limited(raw, max_records)
        } else {
            parse_jsonl_batch_slice_limited(raw, max_records)
        }
    }
}

async fn commit_sync_records(
    st: &Arc<WebState>,
    records: Vec<IngestRecord>,
    synced_objects: objects::ConfirmedObjects,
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
                db.ingest_batch_with_synced_objects(&records, synced_objects)?
            };
            let indexed = if !no_index && !records.is_empty() {
                if st_w.should_flush_search_now(records_len, force_flush) {
                    let n = search::sync_dirty(db)?;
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

struct StagedIngest {
    blobs_received: usize,
    records: Vec<IngestRecord>,
    synced_objects: objects::ConfirmedObjects,
}

fn stage_ingest_stream<R: std::io::BufRead, F: Fn(&str) -> bool>(
    r: R,
    paths: &ArchivePaths,
    is_blocked: F,
) -> Result<StagedIngest> {
    let mut blobs_received = 0usize;
    let mut tracker = objects::BatchSyncTracker::new();
    let records = sync_wire::parse_ingest_stream(r, |sha, bytes| {
        if !is_blocked(sha) {
            tracker.put_bytes_with_verified_sha_staged(paths, sha, bytes)?;
            blobs_received += 1;
        }
        Ok(())
    })?;
    let synced_objects = tracker.flush_confirmed(paths)?;
    Ok(StagedIngest {
        blobs_received,
        records,
        synced_objects,
    })
}

fn map_ingest_stream_err(
    err: anyhow::Error,
    bytes_exceeded: bool,
    max_bytes: usize,
) -> SyncDecodeError {
    if bytes_exceeded {
        SyncDecodeError::PayloadTooLarge(format!(
            "decompressed ingest-stream exceeds maximum allowed size ({max_bytes} bytes)"
        ))
    } else if err.downcast_ref::<sync_wire::StreamLimitExceeded>().is_some() {
        SyncDecodeError::PayloadTooLarge(format!("{err}"))
    } else {
        SyncDecodeError::BadRequest(err)
    }
}

fn decode_and_stage_ingest_stream<F: Fn(&str) -> bool>(
    raw: &[u8],
    is_zstd: bool,
    max_bytes: usize,
    paths: &ArchivePaths,
    is_blocked: F,
) -> std::result::Result<StagedIngest, SyncDecodeError> {
    if is_zstd {
        let exceeded = std::rc::Rc::new(std::cell::Cell::new(false));
        let decoder = new_bounded_zstd_decoder(raw)?;
        let bounded = BoundedReader::new(
            decoder,
            max_bytes,
            "ingest-stream",
            std::rc::Rc::clone(&exceeded),
        );
        stage_ingest_stream(BufReader::new(bounded), paths, is_blocked)
            .map_err(|e| map_ingest_stream_err(e, exceeded.get(), max_bytes))
    } else {
        if raw.len() > max_bytes {
            return Err(SyncDecodeError::PayloadTooLarge(format!(
                "ingest-stream exceeds maximum allowed size ({max_bytes} bytes)"
            )));
        }
        stage_ingest_stream(raw, paths, is_blocked)
            .map_err(|e| map_ingest_stream_err(e, false, max_bytes))
    }
}

pub(super) async fn api_sync_ingest_stream(
    State(st): State<Arc<WebState>>,
    AxumQuery(params): AxumQuery<SyncIngestParams>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let decode_permit = match st.sync_decode_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sync ingest decoder unavailable",
            )
                .into_response();
        }
    };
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

    // Outside the archive writer, verify the entire stream and only then publish its objects.
    let paths = st.paths.clone();
    let blocked = match st.read_db().await {
        Ok(db) => tokio::task::spawn_blocking(move || db.blocked_blob_filter())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let staged = tokio::task::spawn_blocking(move || {
        decode_and_stage_ingest_stream(
            raw.as_ref(),
            is_zstd,
            MAX_SYNC_STREAM_BYTES,
            &paths,
            |sha| blocked.is_blocked(sha),
        )
    })
    .await;
    drop(decode_permit);

    let StagedIngest {
        blobs_received,
        records,
        synced_objects,
    } = match staged {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    let records_received = records.len();
    match commit_sync_records(
        &st,
        records,
        synced_objects,
        params.skip_index(),
        params.force_flush(),
    )
    .await
    {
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
    let decode_permit = match st.sync_decode_sem.clone().acquire_owned().await {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "sync batch decoder unavailable",
            )
                .into_response();
        }
    };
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

    let parsed = tokio::task::spawn_blocking(move || {
        decode_batch_payload(raw.as_ref(), is_zstd, is_json, MAX_SYNC_BATCH_BYTES)
    })
    .await;
    drop(decode_permit);

    let records = match parsed {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return e.into_response(),
        Err(e) => return err_resp(anyhow::anyhow!("blocking task panicked: {e}")),
    };

    match commit_sync_records(
        &st,
        records,
        Default::default(),
        params.skip_index(),
        params.force_flush(),
    )
    .await
    {
        Ok((stats, indexed)) => Json(serde_json::json!({
            "stats": stats,
            "indexed_dirty": indexed,
        }))
        .into_response(),
        Err(e) => err_resp(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record_json() -> Vec<u8> {
        serde_json::to_vec(&IngestRecord::Message(crate::db::MessageInput {
            msg_key: "srv:room_test:1".into(),
            source_key: None,
            room_id: "room_test".into(),
            sender: "wxid_test".into(),
            server_id: Some(1),
            msg_type: 1,
            sub_type: 0,
            sent_ts: 1_750_000_001,
            sort_seq: 1,
            outgoing: false,
            recalled: false,
            text: "streaming-sync-test".into(),
            reply_to_key: None,
            forwarded_json: None,
            recall_target_server_id: None,
            raw_json: "{}".into(),
            attachments: vec![],
        }))
        .expect("serialize sample record")
    }

    #[test]
    fn bounded_zstd_ingest_stream_accepts_exact_limit_and_rejects_oversize_with_413() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let paths = ArchivePaths::new(tmp.path());
        fs::create_dir_all(paths.objects_dir()).expect("objects dir");

        let rec = sample_record_json();
        let mut wire = Vec::new();
        sync_wire::write_ingest_stream_refs(&mut wire, &[], &[rec]).expect("encode wire");
        let compressed = zstd::bulk::compress(&wire, 1).expect("compress wire");

        // Exact limit succeeds cleanly.
        let staged = decode_and_stage_ingest_stream(
            &compressed,
            true,
            wire.len(),
            &paths,
            |_| false,
        )
        .expect("exact-limit zstd stream should succeed");
        assert_eq!(staged.records.len(), 1);
        assert_eq!(staged.blobs_received, 0);

        // One byte below decompressed length triggers 413 Payload Too Large.
        let err = match decode_and_stage_ingest_stream(
            &compressed,
            true,
            wire.len() - 1,
            &paths,
            |_| false,
        ) {
            Ok(_) => panic!("oversize zstd stream must fail"),
            Err(e) => e,
        };
        assert_eq!(err.into_response().status(), StatusCode::PAYLOAD_TOO_LARGE);

        // Invalid zstd frame still returns 400 Bad Request.
        let bad = match decode_and_stage_ingest_stream(
            b"not-a-zstd-frame",
            true,
            1024,
            &paths,
            |_| false,
        ) {
            Ok(_) => panic!("invalid zstd stream must fail"),
            Err(e) => e,
        };
        assert_eq!(bad.into_response().status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn bounded_zstd_and_zero_copy_batch_decode_jsonl_and_json() {
        let rec = sample_record_json();
        let mut jsonl = Vec::new();
        jsonl.extend_from_slice(&rec);
        jsonl.extend_from_slice(b"\r\n\n");
        jsonl.extend_from_slice(&rec);
        jsonl.push(b'\n');

        // Uncompressed JSONL (zero-copy slice).
        let recs_raw = decode_batch_payload(&jsonl, false, false, jsonl.len())
            .expect("raw jsonl batch");
        assert_eq!(recs_raw.len(), 2);

        // Zstd JSONL at exact limit succeeds; one byte over returns 413.
        let zstd_jsonl = zstd::bulk::compress(&jsonl, 1).expect("compress jsonl");
        let recs_zstd = decode_batch_payload(&zstd_jsonl, true, false, jsonl.len())
            .expect("exact-limit zstd jsonl batch");
        assert_eq!(recs_zstd.len(), 2);

        let err_jsonl = match decode_batch_payload(&zstd_jsonl, true, false, jsonl.len() - 1) {
            Ok(_) => panic!("oversize zstd jsonl must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err_jsonl.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // JSON object batch (uncompressed + zstd + oversize 413).
        let mut json_obj = b"{\"records\":[".to_vec();
        json_obj.extend_from_slice(&rec);
        json_obj.extend_from_slice(b"]}");
        let recs_json_raw = decode_batch_payload(&json_obj, false, true, json_obj.len())
            .expect("raw json batch");
        assert_eq!(recs_json_raw.len(), 1);

        let zstd_json = zstd::bulk::compress(&json_obj, 1).expect("compress json");
        let recs_json_zstd = decode_batch_payload(&zstd_json, true, true, json_obj.len())
            .expect("exact-limit zstd json batch");
        assert_eq!(recs_json_zstd.len(), 1);

        let err_json = match decode_batch_payload(&zstd_json, true, true, json_obj.len() - 1) {
            Ok(_) => panic!("oversize zstd json must fail"),
            Err(e) => e,
        };
        assert_eq!(
            err_json.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[test]
    fn batch_record_count_cap_returns_413_for_json_and_jsonl() {
        let rec = sample_record_json();
        let mut jsonl = Vec::new();
        for _ in 0..3 {
            jsonl.extend_from_slice(&rec);
            jsonl.push(b'\n');
        }
        let zstd_jsonl = zstd::bulk::compress(&jsonl, 1).expect("compress jsonl");

        // Exactly at cap succeeds.
        assert_eq!(
            decode_batch_payload_with_limit(&jsonl, false, false, 1024 * 1024, 3)
                .expect("raw jsonl at limit")
                .len(),
            3
        );
        assert_eq!(
            decode_batch_payload_with_limit(&zstd_jsonl, true, false, 1024 * 1024, 3)
                .expect("zstd jsonl at limit")
                .len(),
            3
        );

        // Exceeding record cap fails with 413 Payload Too Large.
        for (payload, is_zstd) in [(&jsonl[..], false), (&zstd_jsonl[..], true)] {
            let err = decode_batch_payload_with_limit(payload, is_zstd, false, 1024 * 1024, 2)
                .expect_err("jsonl over record cap must fail");
            assert_eq!(err.into_response().status(), StatusCode::PAYLOAD_TOO_LARGE);
        }

        // JSON object batch over record cap fails with 413 Payload Too Large (raw & zstd).
        let mut json_obj = b"{\"records\":[".to_vec();
        for i in 0..3 {
            if i > 0 {
                json_obj.push(b',');
            }
            json_obj.extend_from_slice(&rec);
        }
        json_obj.extend_from_slice(b"]}");
        let zstd_json = zstd::bulk::compress(&json_obj, 1).expect("compress json");

        assert_eq!(
            decode_batch_payload_with_limit(&json_obj, false, true, 1024 * 1024, 3)
                .expect("raw json at limit")
                .len(),
            3
        );
        for (payload, is_zstd) in [(&json_obj[..], false), (&zstd_json[..], true)] {
            let err = decode_batch_payload_with_limit(payload, is_zstd, true, 1024 * 1024, 2)
                .expect_err("json over record cap must fail");
            assert_eq!(err.into_response().status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
    }
}

