//! Memory-first spool with automatic disk spillover (`outbox/*.jsonl` + `staged/<xx>/<sha256>`)
//! and atomic HTTPS/2 streaming ingest (`POST /api/sync/ingest-stream` + deduplicated blob API).
//!
//! Normal steady-state operation performs **zero local disk writes**:
//! - Captured records and decoded media blobs accumulate in RAM (deduplicated by SHA-256).
//! - Every `flush_interval_ms` (default 5s), or immediately on recall / batch threshold, the RAM
//!   batch checks missing blobs and streams directly over a pooled HTTPS/2 connection into the
//!   remote `wx-db` backend (`POST /api/sync/ingest-stream`).
//! - Large media blobs (> 16 MiB) automatically use resumable 8 MiB chunked uploads
//!   (`POST /api/sync/uploads` -> `PATCH` -> `POST .../complete`).
//! - Local disk spillover occurs ONLY when:
//!   1. In-memory spool exceeds `max_mem_bytes` (default 64 MiB),
//!   2. Remote delivery has been failing for `>= spill_after_ms` (default 60s),
//!   3. A recall event arrives while remote delivery is offline (crash-safe recall rescue), or
//!   4. The process is shutting down with undelivered RAM items.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    future::Future,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use wx_protocol::{sha256_bytes, validate_sha256, ThumbUpgradeMatch, ThumbUpgradeQuery};

pub use wx_protocol::sync_wire::{
    write_ingest_stream, write_ingest_stream_raw, write_ingest_stream_refs, IngestStreamReport,
    CHUNKED_UPLOAD_THRESHOLD_BYTES, INLINE_STREAM_MAX_BLOB_BYTES, UPLOAD_CHUNK_BYTES,
};

use crate::wechat::{
    normalize::is_safe_single_path_component,
    progress::SyncProgressReporter,
    realtime::{RealtimeEvent, RealtimeEventKind},
    try_lock_deliver,
};

const MISSING_QUERY_CHUNK: usize = 2_000;
const ZSTD_BATCH_COMPRESS_MIN_BYTES: usize = 4 * 1024;
const HTTP_RETRY_BACKOFFS_MS: [u64; 3] = [300, 1_000, 2_500];

/// Configuration for [`MemorySpool`].
#[derive(Debug, Clone)]
pub struct MemorySpoolConfig {
    pub spool_dir: PathBuf,
    /// Spill RAM to disk once buffered bytes reach this budget (default 64 MiB).
    pub max_mem_bytes: usize,
    /// Spill RAM to disk after continuous delivery failures exceed this duration (default 60s).
    pub spill_after_ms: i64,
    /// Normal RAM batching window before pushing to remote (default 5s).
    pub flush_interval_ms: i64,
    /// Flush immediately once buffered record count reaches this threshold (default 50).
    pub flush_max_records: usize,
    /// Flush immediately once buffered bytes reach this threshold (default 8 MiB).
    pub flush_max_bytes: usize,
    /// Flush immediately (and spill to disk if offline) when a recall event is captured.
    pub immediate_flush_on_recall: bool,
    /// When `true` (pure memory mode disabled), immediately persist each incoming event to the
    /// disk outbox instead of holding it only in RAM.
    pub disk_first: bool,
}

impl MemorySpoolConfig {
    pub fn new(spool_dir: impl Into<PathBuf>) -> Self {
        Self {
            spool_dir: spool_dir.into(),
            max_mem_bytes: 64 * 1024 * 1024,
            spill_after_ms: 60_000,
            flush_interval_ms: 5_000,
            flush_max_records: 50,
            flush_max_bytes: 8 * 1024 * 1024,
            immediate_flush_on_recall: true,
            disk_first: false,
        }
    }
}

/// Snapshot of live [`MemorySpool`] state for telemetry and UI display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MemorySpoolStats {
    pub mem_bytes: usize,
    pub max_mem_bytes: usize,
    pub pending_records: usize,
    pub pending_blobs: usize,
    pub has_disk_spillover: bool,
    pub delivered_records_total: usize,
    pub delivered_blobs_total: usize,
    pub spills_total: usize,
    pub recalls_captured_total: usize,
    pub last_error: Option<String>,
}

/// Result of a single [`MemorySpool::flush`] call.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FlushOutcome {
    pub disk_batches_delivered: usize,
    pub mem_records_delivered: usize,
    pub mem_blobs_delivered: usize,
    pub spilled_to_disk: bool,
    pub error: Option<String>,
}

/// Counts of batches, JSONL records, and uploaded media blobs drained from the disk spool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct DiskSpoolDeliveryStats {
    pub batches_delivered: usize,
    pub records_delivered: usize,
    pub blobs_uploaded: usize,
}

/// Delivery transport used by [`MemorySpool`].
pub trait SpoolTransport {
    /// Atomically deliver an in-memory batch of `(blobs, pre-serialized JSON records)` without
    /// touching local disk.
    fn deliver_memory_batch_raw(
        &mut self,
        blobs: &HashMap<String, Vec<u8>>,
        records_json: &[Vec<u8>],
    ) -> Result<()>;

    /// Drain any previously spilled `outbox/*.jsonl` + `staged/` files in chronological order.
    fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<DiskSpoolDeliveryStats>;
}

/// Detached delivery unit executed asynchronously so slow HTTPS/2 pushes never pause real-time
/// 250ms WAL polling or `SIGTERM` handling.
#[derive(Clone)]
pub struct PendingDelivery {
    pub drain_disk: bool,
    pub spool_dir: PathBuf,
    pub blobs: HashMap<String, Vec<u8>>,
    pub records_json: Vec<Vec<u8>>,
    pub mem_bytes: usize,
    pub had_urgent_recall: bool,
}

/// Outcome returned by [`execute_delivery_async`] and fed back into [`MemorySpool::complete_delivery`].
pub struct DeliveryResult {
    pub disk_batches_delivered: usize,
    pub disk_error: Option<String>,
    pub mem_delivered: bool,
    pub mem_error: Option<String>,
}

/// Execute a detached [`PendingDelivery`] natively on the caller's Tokio runtime without
/// `spawn_blocking` / nested `block_on` overhead.
pub async fn execute_delivery_async(
    transport: &HttpSyncTransport,
    delivery: &PendingDelivery,
    disk_progress: Option<SyncProgressReporter>,
) -> DeliveryResult {
    let mut res = DeliveryResult {
        disk_batches_delivered: 0,
        disk_error: None,
        mem_delivered: false,
        mem_error: None,
    };

    if delivery.drain_disk {
        let disk_tx = transport.clone().with_progress(disk_progress);
        match disk_tx.deliver_disk_spool_async(&delivery.spool_dir).await {
            Ok(stats) => res.disk_batches_delivered = stats.batches_delivered,
            Err(e) => {
                res.disk_error = Some(e.to_string());
                return res;
            }
        }
    }

    if !delivery.records_json.is_empty() || !delivery.blobs.is_empty() {
        match transport
            .deliver_memory_batch_raw_async(&delivery.blobs, &delivery.records_json)
            .await
        {
            Ok(()) => res.mem_delivered = true,
            Err(e) => res.mem_error = Some(e.to_string()),
        }
    }

    res
}

/// Tiered memory-first spool with automatic disk spillover.
pub struct MemorySpool {
    cfg: MemorySpoolConfig,
    /// Per-instance random tag so concurrent or restarted spools in the same process never
    /// collide on outbox batch filenames without needing a lock.
    spool_id: String,
    /// Pre-serialized `IngestRecord` JSON lines (serialized once in `push_event`, reused verbatim
    /// by both `ingest-stream` and `spill_to_disk`).
    records: Vec<Vec<u8>>,
    blobs: HashMap<String, Vec<u8>>,
    mem_bytes: usize,
    oldest_pending_ms: Option<i64>,
    has_urgent_recall: bool,
    has_disk_spillover: bool,
    first_error_ms: Option<i64>,
    next_retry_ms: i64,
    consecutive_errors: u32,
    delivered_records_total: usize,
    delivered_blobs_total: usize,
    spills_total: usize,
    recalls_captured_total: usize,
    last_error: Option<String>,
}

impl MemorySpool {
    pub fn new(cfg: MemorySpoolConfig) -> Self {
        let has_disk_spillover = disk_outbox_has_batches(&cfg.spool_dir);
        let spool_id = Uuid::new_v4().to_string()[..8].to_string();
        Self {
            cfg,
            spool_id,
            records: Vec::new(),
            blobs: HashMap::new(),
            mem_bytes: 0,
            oldest_pending_ms: None,
            has_urgent_recall: false,
            has_disk_spillover,
            first_error_ms: None,
            next_retry_ms: 0,
            consecutive_errors: 0,
            delivered_records_total: 0,
            delivered_blobs_total: 0,
            spills_total: 0,
            recalls_captured_total: 0,
            last_error: None,
        }
    }

    /// Re-check `outbox/` on disk so batches spilled externally (e.g. by a failed background
    /// catch-up sync) are always drained strictly before newer RAM batches once online.
    pub fn refresh_disk_spillover(&mut self) {
        self.has_disk_spillover = disk_outbox_has_batches(&self.cfg.spool_dir);
    }

    pub fn stats(&self) -> MemorySpoolStats {
        MemorySpoolStats {
            mem_bytes: self.mem_bytes,
            max_mem_bytes: self.cfg.max_mem_bytes,
            pending_records: self.records.len(),
            pending_blobs: self.blobs.len(),
            has_disk_spillover: self.has_disk_spillover,
            delivered_records_total: self.delivered_records_total,
            delivered_blobs_total: self.delivered_blobs_total,
            spills_total: self.spills_total,
            recalls_captured_total: self.recalls_captured_total,
            last_error: self.last_error.clone(),
        }
    }

    /// Buffer a real-time event in RAM; automatically spills to disk if memory exceeds budget.
    /// Returns `true` if a memory-budget spill occurred.
    pub fn push_event(&mut self, ev: RealtimeEvent, now_ms: i64) -> Result<bool> {
        if ev.kind == RealtimeEventKind::Recall {
            self.recalls_captured_total += 1;
            if self.cfg.immediate_flush_on_recall {
                self.has_urgent_recall = true;
            }
        }

        if self.oldest_pending_ms.is_none() {
            self.oldest_pending_ms = Some(now_ms);
        }

        let rec_json = serde_json::to_vec(&ev.record)?;
        self.mem_bytes = self.mem_bytes.saturating_add(rec_json.len());
        self.records.push(rec_json);

        for blob in ev.blobs {
            if !self.blobs.contains_key(&blob.sha256) {
                self.mem_bytes = self.mem_bytes.saturating_add(blob.data.len());
                self.blobs.insert(blob.sha256, blob.data);
            }
        }

        if self.cfg.disk_first || self.mem_bytes >= self.cfg.max_mem_bytes {
            self.spill_to_disk(now_ms)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// True if it is time to attempt delivery (disk spillover recovery, urgent recall,
    /// batch threshold, or flush interval elapsed).
    pub fn should_flush(&self, now_ms: i64) -> bool {
        if self.has_disk_spillover {
            return now_ms >= self.next_retry_ms;
        }
        if self.records.is_empty() && self.blobs.is_empty() {
            return false;
        }
        if self.has_urgent_recall && now_ms >= self.next_retry_ms {
            return true;
        }
        if now_ms < self.next_retry_ms {
            return false;
        }
        if self.records.len() >= self.cfg.flush_max_records
            || self.mem_bytes >= self.cfg.flush_max_bytes
        {
            return true;
        }
        self.oldest_pending_ms
            .is_some_and(|t| now_ms.saturating_sub(t) >= self.cfg.flush_interval_ms)
    }

    /// Return the earliest timestamp (ms) at which `should_flush` will become true, or `None`
    /// if the spool is completely idle (no pending RAM items and no disk spillover).
    pub fn next_flush_deadline_ms(&self, now_ms: i64) -> Option<i64> {
        if self.should_flush(now_ms) {
            return Some(now_ms);
        }
        if self.has_disk_spillover {
            return Some(self.next_retry_ms);
        }
        if self.records.is_empty() && self.blobs.is_empty() {
            return None;
        }
        if self.has_urgent_recall
            || self.records.len() >= self.cfg.flush_max_records
            || self.mem_bytes >= self.cfg.flush_max_bytes
        {
            return Some(self.next_retry_ms);
        }
        self.oldest_pending_ms
            .map(|t| t.saturating_add(self.cfg.flush_interval_ms).max(self.next_retry_ms))
    }

    /// Detach the current delivery batch so it can be sent asynchronously while new WAL events
    /// keep accumulating in RAM without blocking.
    pub fn take_delivery(&mut self, now_ms: i64, force: bool) -> Option<PendingDelivery> {
        if !force && !self.should_flush(now_ms) {
            return None;
        }
        if !self.has_disk_spillover && self.records.is_empty() && self.blobs.is_empty() {
            return None;
        }
        let delivery = PendingDelivery {
            drain_disk: self.has_disk_spillover,
            spool_dir: self.cfg.spool_dir.clone(),
            blobs: std::mem::take(&mut self.blobs),
            records_json: std::mem::take(&mut self.records),
            mem_bytes: self.mem_bytes,
            had_urgent_recall: self.has_urgent_recall,
        };
        self.mem_bytes = 0;
        self.oldest_pending_ms = None;
        self.has_urgent_recall = false;
        Some(delivery)
    }

    /// Reconcile a finished [`PendingDelivery`]: advance totals on success, or prepend undelivered
    /// items back in front of newer RAM items and spill to disk when outage/budget/recall rules fire.
    pub fn complete_delivery(
        &mut self,
        delivery: PendingDelivery,
        res: DeliveryResult,
        now_ms: i64,
    ) -> Result<FlushOutcome> {
        let mut out = FlushOutcome {
            disk_batches_delivered: res.disk_batches_delivered,
            ..Default::default()
        };

        if delivery.drain_disk {
            if let Some(err) = res.disk_error {
                self.requeue_front(delivery, now_ms);
                self.record_error(now_ms, err.clone());
                out.error = Some(err);
                if !self.records.is_empty() && self.should_spill_on_error(now_ms) {
                    self.spill_to_disk(now_ms)?;
                    out.spilled_to_disk = true;
                }
                return Ok(out);
            }
            self.has_disk_spillover = disk_outbox_has_batches(&self.cfg.spool_dir);
            if !self.has_disk_spillover && res.mem_error.is_none() {
                self.clear_error_state();
            }
        }

        if res.mem_delivered {
            out.mem_records_delivered = delivery.records_json.len();
            out.mem_blobs_delivered = delivery.blobs.len();
            self.delivered_records_total += out.mem_records_delivered;
            self.delivered_blobs_total += out.mem_blobs_delivered;
            self.clear_error_state();
        } else if let Some(err) = res.mem_error {
            self.requeue_front(delivery, now_ms);
            self.record_error(now_ms, err.clone());
            out.error = Some(err);
            if self.should_spill_on_error(now_ms) {
                self.spill_to_disk(now_ms)?;
                out.spilled_to_disk = true;
            }
        }

        Ok(out)
    }

    fn requeue_front(&mut self, mut delivery: PendingDelivery, now_ms: i64) {
        if delivery.records_json.is_empty() && delivery.blobs.is_empty() {
            return;
        }
        // Keep chronological order: failed older batch stays strictly ahead of newer RAM arrivals.
        delivery.records_json.append(&mut self.records);
        self.records = delivery.records_json;
        for (sha, bytes) in delivery.blobs {
            self.blobs.entry(sha).or_insert(bytes);
        }
        let rec_sum: usize = self.records.iter().map(Vec::len).sum();
        let blob_sum: usize = self.blobs.values().map(Vec::len).sum();
        self.mem_bytes = rec_sum.saturating_add(blob_sum);
        self.oldest_pending_ms = Some(self.oldest_pending_ms.unwrap_or(now_ms));
        self.has_urgent_recall |= delivery.had_urgent_recall;
    }

    /// Synchronous convenience flush (`take_delivery` -> transport delivery -> `complete_delivery`).
    pub fn flush<T: SpoolTransport + ?Sized>(
        &mut self,
        transport: &mut T,
        now_ms: i64,
        force: bool,
    ) -> Result<FlushOutcome> {
        let Some(delivery) = self.take_delivery(now_ms, force) else {
            return Ok(FlushOutcome::default());
        };
        let mut res = DeliveryResult {
            disk_batches_delivered: 0,
            disk_error: None,
            mem_delivered: false,
            mem_error: None,
        };
        if delivery.drain_disk {
            match transport.deliver_disk_spool(&delivery.spool_dir) {
                Ok(stats) => res.disk_batches_delivered = stats.batches_delivered,
                Err(e) => {
                    res.disk_error = Some(e.to_string());
                    return self.complete_delivery(delivery, res, now_ms);
                }
            }
        }
        if !delivery.records_json.is_empty() || !delivery.blobs.is_empty() {
            match transport.deliver_memory_batch_raw(&delivery.blobs, &delivery.records_json) {
                Ok(()) => res.mem_delivered = true,
                Err(e) => res.mem_error = Some(e.to_string()),
            }
        }
        self.complete_delivery(delivery, res, now_ms)
    }

    /// Requeue an uncompleted (e.g., timed-out on SIGTERM) [`PendingDelivery`] ahead of newer
    /// RAM arrivals so subsequent `spill_to_disk` persists it durably without losing recalls/media.
    pub fn requeue_delivery_ref(&mut self, delivery: &PendingDelivery, now_ms: i64) {
        self.requeue_front(delivery.clone(), now_ms);
    }

    /// Fast signal-safe shutdown: spill any buffered RAM records/blobs directly to local disk
    /// without blocking on a fresh network round-trip so short SIGTERM grace periods always complete.
    pub fn shutdown_spill_only(&mut self, now_ms: i64) -> Result<FlushOutcome> {
        let mut out = FlushOutcome::default();
        if !self.records.is_empty() || !self.blobs.is_empty() {
            self.spill_to_disk(now_ms)?;
            out.spilled_to_disk = true;
        }
        Ok(out)
    }

    /// Graceful shutdown: attempt one final direct RAM flush, spilling any remaining items to
    /// disk if remote delivery fails so zero captured messages or recalls are lost.
    pub fn shutdown<T: SpoolTransport + ?Sized>(
        &mut self,
        transport: &mut T,
        now_ms: i64,
    ) -> Result<FlushOutcome> {
        let mut out = self.flush(transport, now_ms, true)?;
        if !self.records.is_empty() || !self.blobs.is_empty() {
            self.spill_to_disk(now_ms)?;
            out.spilled_to_disk = true;
        }
        Ok(out)
    }

    /// Persist current RAM buffers into the standard `outbox/*.jsonl` + `staged/<xx>/<sha256>`
    /// disk spool format without acquiring `collect.lock` or `deliver.lock` (atomic unique batch
    /// filenames + content-addressed immutable staged blobs ensure lock-free safety on SIGTERM).
    pub fn spill_to_disk(&mut self, now_ms: i64) -> Result<()> {
        if self.records.is_empty() && self.blobs.is_empty() {
            return Ok(());
        }
        ensure_private_dir(&self.cfg.spool_dir)?;
        let outbox_dir = self.cfg.spool_dir.join("outbox");
        let staged_dir = self.cfg.spool_dir.join("staged");
        ensure_private_dir(&outbox_dir)?;
        ensure_private_dir(&staged_dir)?;

        for (sha, bytes) in &self.blobs {
            stage_blob_atomic(&staged_dir, sha, bytes)?;
        }

        if !self.records.is_empty() {
            let filename = format!(
                "batch-{}-{}-{}-{:06}.jsonl",
                now_ms,
                std::process::id(),
                self.spool_id,
                self.spills_total
            );
            write_outbox_batch_atomic(&outbox_dir, &filename, |writer| {
                for rec_json in &self.records {
                    writer.write_all(rec_json)?;
                    writer.write_all(b"\n")?;
                }
                Ok(())
            })?;
            self.has_disk_spillover = true;
        }

        self.spills_total += 1;
        // Reset outage timer after spilling so prolonged outages accumulate a full `spill_after_ms`
        // window in RAM instead of writing a 1-message fragment file on every 30s retry.
        self.first_error_ms = None;
        self.clear_ram();
        Ok(())
    }

    fn should_spill_on_error(&self, now_ms: i64) -> bool {
        if self.cfg.disk_first || self.mem_bytes >= self.cfg.max_mem_bytes {
            return true;
        }
        if self.has_urgent_recall && self.cfg.immediate_flush_on_recall {
            return true;
        }
        self.first_error_ms
            .is_some_and(|first| now_ms.saturating_sub(first) >= self.cfg.spill_after_ms)
    }

    fn record_error(&mut self, now_ms: i64, err: String) {
        self.first_error_ms.get_or_insert(now_ms);
        self.consecutive_errors = self.consecutive_errors.saturating_add(1);
        let backoff_ms = match self.consecutive_errors {
            1 => 2_000,
            2 => 5_000,
            3 => 10_000,
            _ => 30_000,
        };
        self.next_retry_ms = now_ms + backoff_ms;
        self.last_error = Some(err);
    }

    fn clear_error_state(&mut self) {
        self.first_error_ms = None;
        self.consecutive_errors = 0;
        self.next_retry_ms = 0;
        self.last_error = None;
    }

    fn clear_ram(&mut self) {
        self.records.clear();
        self.blobs.clear();
        self.mem_bytes = 0;
        self.oldest_pending_ms = None;
        self.has_urgent_recall = false;
    }
}

#[cfg(unix)]
fn current_euid() -> Result<u32> {
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::OnceLock;

    static CACHED_UID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = CACHED_UID.get() {
        return Ok(uid);
    }

    // Fast path on Linux: parse effective UID from `/proc/self/status` with zero disk writes.
    #[cfg(target_os = "linux")]
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(euid_str) = rest.split_whitespace().nth(1) {
                    if let Ok(uid) = euid_str.parse::<u32>() {
                        let _ = CACHED_UID.set(uid);
                        return Ok(uid);
                    }
                }
            }
        }
    }

    // Portable POSIX fallback (macOS, BSD, or Linux without /proc): an anonymous unlinked
    // temporary file is always created owned by the process effective UID.
    let tmp = tempfile::tempfile()
        .context("failed to determine current effective UID via anonymous tempfile")?;
    let uid = tmp
        .metadata()
        .context("failed to inspect anonymous tempfile for current UID")?
        .uid();
    let _ = CACHED_UID.set(uid);
    Ok(uid)
}

fn is_existing_owned_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    let is_real_dir = !meta.file_type().is_symlink() && meta.file_type().is_dir();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        is_real_dir && current_euid().is_ok_and(|expected_uid| meta.uid() == expected_uid)
    }
    #[cfg(not(unix))]
    {
        is_real_dir
    }
}

/// Ensure `dir` exists as a private, non-symlink directory owned by the current user with
/// mode `0o700` on Unix. Refuses symlinks and foreign-owned directories.
pub(crate) fn ensure_private_dir(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() && fs::symlink_metadata(parent).is_err() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("failed to create parent directory {}", parent.display())
                    })?;
                }
            }
            #[cfg(unix)]
            let create_res = {
                use std::os::unix::fs::DirBuilderExt as _;
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                builder.create(dir)
            };
            #[cfg(not(unix))]
            let create_res = fs::DirBuilder::new().create(dir);
            match create_res {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to create private spool directory {}", dir.display())
                    });
                }
            }
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("failed to inspect spool directory {}", dir.display())
            });
        }
    }

    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("failed to inspect spool directory {}", dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing to use symlinked spool directory: {}",
        dir.display()
    );
    ensure!(
        meta.file_type().is_dir(),
        "spool path is not a directory: {}",
        dir.display()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let expected_uid = current_euid()?;
        ensure!(
            meta.uid() == expected_uid,
            "refusing to use spool directory {} owned by uid {} (expected {})",
            dir.display(),
            meta.uid(),
            expected_uid
        );
        if (meta.mode() & 0o777) != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!("failed to set mode 0700 on spool directory {}", dir.display())
            })?;
        }
        let after = fs::symlink_metadata(dir)
            .with_context(|| format!("failed to re-verify spool directory {}", dir.display()))?;
        ensure!(
            !after.file_type().is_symlink()
                && after.file_type().is_dir()
                && after.uid() == expected_uid
                && (after.mode() & 0o077) == 0,
            "spool directory {} failed private 0700 ownership verification",
            dir.display()
        );
    }

    Ok(())
}

/// Verify an existing regular (non-symlink) file inside the spool is owned by the current user
/// on Unix. Returns the verified `Metadata`.
pub(crate) fn verify_private_file(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect spool file {}", path.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing to access symlinked spool file: {}",
        path.display()
    );
    ensure!(
        meta.file_type().is_file(),
        "spool path is not a regular file: {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let expected_uid = current_euid()?;
        ensure!(
            meta.uid() == expected_uid,
            "refusing to access spool file {} owned by uid {} (expected {})",
            path.display(),
            meta.uid(),
            expected_uid
        );
    }
    Ok(meta)
}

/// Enforce `0o600` (owner read/write only) on an open spool file handle on Unix.
pub(crate) fn set_private_file_permissions(file: &File) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .context("failed to set mode 0600 on spool file")?;
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

fn non_empty_abs_env_path(key: &str) -> Option<PathBuf> {
    let val = std::env::var_os(key)?;
    if val.is_empty() {
        return None;
    }
    let p = PathBuf::from(val);
    p.is_absolute().then_some(p)
}

fn default_user_spool_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = non_empty_abs_env_path("HOME") {
            return Some(home.join("Library/Application Support/wx-db/spool"));
        }
        if let Some(state) = non_empty_abs_env_path("XDG_STATE_HOME") {
            return Some(state.join("wx-db/spool"));
        }
        if let Some(cache) = non_empty_abs_env_path("XDG_CACHE_HOME") {
            return Some(cache.join("wx-db/spool"));
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(state) = non_empty_abs_env_path("XDG_STATE_HOME") {
            return Some(state.join("wx-db/spool"));
        }
        if let Some(cache) = non_empty_abs_env_path("XDG_CACHE_HOME") {
            return Some(cache.join("wx-db/spool"));
        }
        if let Some(home) = non_empty_abs_env_path("HOME") {
            return Some(home.join(".local/state/wx-db/spool"));
        }
        None
    }
    #[cfg(not(unix))]
    {
        if let Some(local_app_data) = non_empty_abs_env_path("LOCALAPPDATA") {
            return Some(local_app_data.join("wx-db").join("spool"));
        }
        if let Some(profile) = non_empty_abs_env_path("USERPROFILE") {
            return Some(profile.join(".wx-db").join("spool"));
        }
        if let Some(home) = non_empty_abs_env_path("HOME") {
            return Some(home.join(".wx-db").join("spool"));
        }
        None
    }
}

/// Resolve a private per-user default spool directory (never a predictable shared `/tmp/wx-db-spool`).
///
/// Prefers a per-user state/cache directory under `HOME` / `XDG_STATE_HOME` / `XDG_CACHE_HOME`
/// (or `LOCALAPPDATA` / `USERPROFILE` on Windows), validating ownership and `0o700` permissions
/// if it already exists. Falls back to an atomic private `0o700` `tempfile::TempDir` when no
/// user home/state environment variable is available.
pub(crate) fn resolve_default_spool_dir() -> Result<(PathBuf, Option<tempfile::TempDir>)> {
    if let Some(dir) = default_user_spool_dir() {
        if fs::symlink_metadata(&dir).is_ok() {
            ensure_private_dir(&dir)?;
        }
        return Ok((dir, None));
    }
    let td = tempfile::Builder::new()
        .prefix("wx-db-spool-")
        .tempdir()
        .context("failed to create private ephemeral spool directory")?;
    ensure_private_dir(td.path())?;
    let path = td.path().to_path_buf();
    Ok((path, Some(td)))
}

/// Atomically stage one content-addressed blob into `staged_dir/<xx>/<sha>` via temp file + rename.
/// Returns `Ok(true)` if the blob was newly written, `Ok(false)` if already present.
pub(crate) fn stage_blob_atomic(staged_dir: &Path, sha: &str, bytes: &[u8]) -> Result<bool> {
    validate_sha256(sha)?;
    if staged_dir.file_name().and_then(|n| n.to_str()) == Some("staged") {
        if let Some(parent) = staged_dir.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
    }
    ensure_private_dir(staged_dir)?;
    let shard = staged_dir.join(&sha[..2]);
    ensure_private_dir(&shard)?;
    let dst = shard.join(sha);
    match fs::symlink_metadata(&dst) {
        Ok(meta) => {
            ensure!(
                !meta.file_type().is_symlink() && meta.file_type().is_file(),
                "refusing to use non-regular or symlinked staged blob {}",
                dst.display()
            );
            return Ok(false);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e)
                .with_context(|| format!("failed to inspect staged blob {}", dst.display()));
        }
    }
    let mut tmp = tempfile::NamedTempFile::new_in(&shard)?;
    set_private_file_permissions(tmp.as_file())?;
    tmp.write_all(bytes)?;
    match tmp.persist_noclobber(&dst) {
        Ok(_) => Ok(true),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.error).with_context(|| format!("failed to stage blob {}", dst.display())),
    }
}

/// Atomically write and fsync a JSONL batch file into `outbox_dir/<filename>` via temp file + rename.
pub(crate) fn write_outbox_batch_atomic<F>(
    outbox_dir: &Path,
    filename: &str,
    write_lines: F,
) -> Result<PathBuf>
where
    F: FnOnce(&mut std::io::BufWriter<&mut tempfile::NamedTempFile>) -> Result<()>,
{
    ensure!(
        is_safe_single_path_component(filename),
        "invalid outbox batch filename: {:?}",
        filename
    );
    if outbox_dir.file_name().and_then(|n| n.to_str()) == Some("outbox") {
        if let Some(parent) = outbox_dir.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_private_dir(parent)?;
            }
        }
    }
    ensure_private_dir(outbox_dir)?;
    let batch_path = outbox_dir.join(filename);
    let mut tmp = tempfile::NamedTempFile::new_in(outbox_dir)?;
    set_private_file_permissions(tmp.as_file())?;
    {
        let mut writer = std::io::BufWriter::new(&mut tmp);
        write_lines(&mut writer)?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&batch_path)
        .map_err(|e| e.error)
        .with_context(|| format!("failed to persist outbox batch {}", batch_path.display()))?;
    Ok(batch_path)
}

/// Validate and normalize a remote `wx-db` server base URL (`http://` or `https://`).
pub fn validate_server_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    ensure!(!trimmed.is_empty(), "server URL must not be empty");
    let parsed = url::Url::parse(trimmed)
        .with_context(|| format!("invalid server URL: {raw:?}"))?;
    ensure!(
        matches!(parsed.scheme(), "http" | "https"),
        "server URL must use http:// or https:// (got {:?})",
        parsed.scheme()
    );
    ensure!(parsed.has_host(), "server URL must include a host");
    Ok(trimmed.to_string())
}

#[derive(Deserialize)]
struct MissingBlobsResp {
    missing: Vec<String>,
}

#[derive(Deserialize)]
struct UpgradeTargetsResp {
    matches: Vec<ThumbUpgradeMatch>,
}

#[derive(Deserialize)]
struct UploadInitResp {
    status: String,
    offset: u64,
    #[serde(default)]
    chunk_size: Option<usize>,
}

#[derive(Deserialize)]
struct UploadPatchResp {
    offset: u64,
}

#[derive(Deserialize)]
struct UploadConflictResp {
    expected_offset: u64,
}

/// Pooled HTTPS/2 transport delivering RAM batches via `POST /api/sync/ingest-stream` (after
/// deduplicating blobs via `POST /api/sync/blobs/missing`) and automatically switching blobs
/// larger than 16 MiB to resumable 8 MiB chunked uploads (`POST /api/sync/uploads` -> `PATCH`
/// -> `complete`).
#[derive(Debug, Clone)]
pub struct HttpSyncTransport {
    base_url: String,
    sync_token: String,
    client: reqwest::Client,
    no_index: bool,
    chunked_threshold: u64,
    chunk_size: usize,
    progress: Option<SyncProgressReporter>,
}

impl HttpSyncTransport {
    pub fn new(server_url: &str, sync_token: &str) -> Result<Self> {
        let base_url = validate_server_url(server_url)?;
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .context("failed to initialize HTTP sync client")?;
        Ok(Self {
            base_url,
            sync_token: sync_token.trim().to_string(),
            client,
            no_index: false,
            chunked_threshold: CHUNKED_UPLOAD_THRESHOLD_BYTES,
            chunk_size: UPLOAD_CHUNK_BYTES,
            progress: None,
        })
    }

    pub fn with_no_index(mut self, no_index: bool) -> Self {
        self.no_index = no_index;
        self
    }

    pub fn with_chunk_config(mut self, threshold: u64, chunk_size: usize) -> Self {
        self.chunked_threshold = threshold.max(1);
        self.chunk_size = chunk_size.max(1024);
        self
    }

    pub fn with_progress(mut self, progress: Option<SyncProgressReporter>) -> Self {
        self.progress = progress;
        self
    }

    pub fn progress(&self) -> Option<&SyncProgressReporter> {
        self.progress.as_ref()
    }

    fn run_async<F, T>(&self, fut: F) -> Result<T>
    where
        F: Future<Output = Result<T>> + Send,
        T: Send,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => match handle.runtime_flavor() {
                tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| handle.block_on(fut))
                }
                _ => std::thread::scope(|s| {
                    s.spawn(move || {
                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .context("failed to build temporary Tokio runtime")?;
                        rt.block_on(fut)
                    })
                    .join()
                    .map_err(|_| anyhow::anyhow!("HTTP sync worker thread panicked"))?
                }),
            },
            Err(_) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("failed to build Tokio runtime for HTTP sync")?;
                rt.block_on(fut)
            }
        }
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.sync_token.is_empty() {
            req
        } else {
            req.bearer_auth(&self.sync_token)
        }
    }

    fn is_retryable_status(status: reqwest::StatusCode) -> bool {
        matches!(
            status,
            reqwest::StatusCode::TOO_MANY_REQUESTS
                | reqwest::StatusCode::BAD_GATEWAY
                | reqwest::StatusCode::SERVICE_UNAVAILABLE
                | reqwest::StatusCode::GATEWAY_TIMEOUT
        )
    }

    fn is_retryable_error(err: &reqwest::Error) -> bool {
        err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
    }

    /// Execute an idempotent HTTP request with bounded exponential backoff (`300ms`, `1000ms`,
    /// `2500ms`) for transient network errors and HTTP `429`/`502`/`503`/`504`.
    async fn send_with_retry<F, Fut>(label: &str, mut make_req: F) -> Result<reqwest::Response>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<reqwest::RequestBuilder>>,
    {
        for backoff_ms in HTTP_RETRY_BACKOFFS_MS
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
        {
            let req = make_req().await?;
            match req.send().await {
                Ok(resp) => {
                    if let Some(delay) = backoff_ms.filter(|_| Self::is_retryable_status(resp.status()))
                    {
                        let _ = resp.bytes().await;
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    return Ok(resp);
                }
                Err(err) => {
                    if let Some(delay) = backoff_ms.filter(|_| Self::is_retryable_error(&err)) {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    return Err(err).with_context(|| format!("{label} failed"));
                }
            }
        }
        unreachable!("iterator always terminates with None and returns")
    }

    async fn check_status(resp: reqwest::Response, label: &str) -> Result<reqwest::Response> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.unwrap_or_default();
        let snippet: String = body.trim().chars().take(400).collect();
        bail!("{label} failed with HTTP {status}: {snippet}");
    }

    /// Read-only lookup asking the remote archive which `(thumb_sha256, role)` pairs still need
    /// an upgrade (`quality != 'original'`). Returns an empty list when already upgraded, avoiding
    /// unnecessary local decryption, uploads, or server writes.
    pub fn query_thumb_upgrade_targets(
        &self,
        targets: &[ThumbUpgradeQuery],
    ) -> Result<Vec<ThumbUpgradeMatch>> {
        self.run_async(self.query_thumb_upgrade_targets_async(targets))
    }

    pub async fn query_thumb_upgrade_targets_async(
        &self,
        targets: &[ThumbUpgradeQuery],
    ) -> Result<Vec<ThumbUpgradeMatch>> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let url = format!("{}/api/sync/attachments/upgrade-targets", self.base_url);
        for chunk in targets.chunks(128) {
            let body = serde_json::json!({ "targets": chunk });
            let resp = Self::send_with_retry(&format!("POST {url}"), || {
                let req = self.auth(self.client.post(&url)).json(&body);
                async move { Ok(req) }
            })
            .await?;
            let resp =
                Self::check_status(resp, "POST /api/sync/attachments/upgrade-targets").await?;
            let parsed: UpgradeTargetsResp = resp
                .json()
                .await
                .context("invalid JSON from /api/sync/attachments/upgrade-targets")?;
            out.extend(parsed.matches);
        }
        Ok(out)
    }

    async fn check_missing_blobs_async(&self, shas: &[String]) -> Result<HashSet<String>> {
        if shas.is_empty() {
            return Ok(HashSet::new());
        }
        let mut missing = HashSet::new();
        let url = format!("{}/api/sync/blobs/missing", self.base_url);
        for chunk in shas.chunks(MISSING_QUERY_CHUNK) {
            let body = serde_json::json!({ "sha256": chunk });
            let resp = Self::send_with_retry(&format!("POST {url}"), || {
                let req = self.auth(self.client.post(&url)).json(&body);
                async move { Ok(req) }
            })
            .await?;
            let resp = Self::check_status(resp, "POST /api/sync/blobs/missing").await?;
            let parsed: MissingBlobsResp = resp
                .json()
                .await
                .context("invalid JSON from /api/sync/blobs/missing")?;
            missing.extend(parsed.missing);
        }
        Ok(missing)
    }

    async fn upload_blob_put_bytes_async(&self, sha256: &str, data: Vec<u8>) -> Result<()> {
        let url = format!("{}/api/sync/blobs/{sha256}", self.base_url);
        let resp = Self::send_with_retry(&format!("PUT {url}"), || {
            let req = self
                .auth(self.client.put(&url))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .body(data.clone());
            async move { Ok(req) }
        })
        .await?;
        Self::check_status(resp, "PUT /api/sync/blobs/{sha256}").await?;
        Ok(())
    }

    async fn upload_blob_put_file_async(
        &self,
        sha256: &str,
        path: &Path,
        size: u64,
    ) -> Result<()> {
        verify_private_file(path)?;
        let url = format!("{}/api/sync/blobs/{sha256}", self.base_url);
        let resp = Self::send_with_retry(&format!("PUT {url}"), || async {
            verify_private_file(path)?;
            let file = tokio::fs::File::open(path)
                .await
                .with_context(|| format!("failed to open staged blob {}", path.display()))?;
            let stream = tokio_util::io::ReaderStream::with_capacity(file, 64 * 1024);
            let body = reqwest::Body::wrap_stream(stream);
            Ok(self
                .auth(self.client.put(&url))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .header(reqwest::header::CONTENT_LENGTH, size)
                .body(body))
        })
        .await?;
        Self::check_status(resp, "PUT /api/sync/blobs/{sha256}").await?;
        Ok(())
    }

    async fn init_chunked_upload_async(
        &self,
        sha256: &str,
        total_bytes: u64,
    ) -> Result<UploadInitResp> {
        let url = format!("{}/api/sync/uploads", self.base_url);
        let body = serde_json::json!({
            "sha256": sha256,
            "total_bytes": total_bytes,
        });
        let resp = Self::send_with_retry(&format!("POST {url}"), || {
            let req = self.auth(self.client.post(&url)).json(&body);
            async move { Ok(req) }
        })
        .await?;
        let resp = Self::check_status(resp, "POST /api/sync/uploads").await?;
        resp.json()
            .await
            .context("invalid JSON from POST /api/sync/uploads")
    }

    async fn patch_chunk_async(
        &self,
        sha256: &str,
        offset: u64,
        chunk: Vec<u8>,
    ) -> Result<std::result::Result<u64, u64>> {
        let url = format!("{}/api/sync/uploads/{sha256}", self.base_url);
        let chunk_sha = sha256_bytes(&chunk);
        let offset_str = offset.to_string();
        let resp = Self::send_with_retry(&format!("PATCH {url}"), || {
            let req = self
                .auth(self.client.patch(&url))
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .header("X-Upload-Offset", &offset_str)
                .header("X-Chunk-Sha256", &chunk_sha)
                .body(chunk.clone());
            async move { Ok(req) }
        })
        .await?;
        if resp.status() == reqwest::StatusCode::CONFLICT {
            let parsed: UploadConflictResp = resp
                .json()
                .await
                .context("invalid 409 Conflict body from PATCH /api/sync/uploads/{sha256}")?;
            return Ok(Err(parsed.expected_offset));
        }
        let resp = Self::check_status(resp, "PATCH /api/sync/uploads/{sha256}").await?;
        let parsed: UploadPatchResp = resp
            .json()
            .await
            .context("invalid JSON from PATCH /api/sync/uploads/{sha256}")?;
        Ok(Ok(parsed.offset))
    }

    async fn complete_chunked_upload_async(&self, sha256: &str) -> Result<()> {
        let url = format!("{}/api/sync/uploads/{sha256}/complete", self.base_url);
        let resp = Self::send_with_retry(&format!("POST {url}"), || {
            let req = self.auth(self.client.post(&url));
            async move { Ok(req) }
        })
        .await?;
        Self::check_status(resp, "POST /api/sync/uploads/{sha256}/complete").await?;
        Ok(())
    }

    async fn upload_blob_chunked_reader_async<R: Read + Seek>(
        &self,
        sha256: &str,
        mut reader: R,
        total_bytes: u64,
    ) -> Result<()> {
        let init = self.init_chunked_upload_async(sha256, total_bytes).await?;
        if init.status == "complete" {
            if let Some(ref rep) = self.progress {
                rep.finish_media_item(total_bytes);
            }
            return Ok(());
        }
        let chunk_sz = init
            .chunk_size
            .map(|s| s.min(self.chunk_size).max(1024))
            .unwrap_or(self.chunk_size);
        let mut offset = init.offset;
        let mut reported_bytes = offset.min(total_bytes);
        if reported_bytes > 0 {
            if let Some(ref rep) = self.progress {
                rep.add_media_bytes(reported_bytes);
            }
        }
        let mut conflicts = 0u8;
        let mut buf = vec![0u8; chunk_sz];
        while offset < total_bytes {
            reader.seek(SeekFrom::Start(offset))?;
            let to_read = (total_bytes - offset).min(chunk_sz as u64) as usize;
            reader.read_exact(&mut buf[..to_read])?;
            match self
                .patch_chunk_async(sha256, offset, buf[..to_read].to_vec())
                .await?
            {
                Ok(new_offset) => {
                    offset = new_offset;
                    conflicts = 0;
                    let clamped = new_offset.min(total_bytes);
                    if clamped > reported_bytes {
                        if let Some(ref rep) = self.progress {
                            rep.add_media_bytes(clamped - reported_bytes);
                        }
                        reported_bytes = clamped;
                    }
                }
                Err(expected) => {
                    conflicts += 1;
                    ensure!(
                        conflicts <= 3 && expected <= total_bytes,
                        "chunked upload offset conflict did not converge for {sha256}"
                    );
                    offset = expected;
                }
            }
        }
        self.complete_chunked_upload_async(sha256).await?;
        if let Some(ref rep) = self.progress {
            rep.finish_media_item(total_bytes.saturating_sub(reported_bytes));
        }
        Ok(())
    }

    async fn upload_blob_chunked_bytes_async(&self, sha256: &str, data: &[u8]) -> Result<()> {
        self.upload_blob_chunked_reader_async(
            sha256,
            std::io::Cursor::new(data),
            data.len() as u64,
        )
        .await
    }

    async fn upload_blob_chunked_file_async(
        &self,
        sha256: &str,
        path: &Path,
        total_bytes: u64,
    ) -> Result<()> {
        verify_private_file(path)?;
        let file = File::open(path)
            .with_context(|| format!("failed to open staged blob {}", path.display()))?;
        self.upload_blob_chunked_reader_async(sha256, file, total_bytes)
            .await
    }

    async fn post_ingest_stream_refs_async(
        &self,
        blobs: &[(&str, &[u8])],
        records_json: &[Vec<u8>],
    ) -> Result<IngestStreamReport> {
        let mut wire_cap = 2usize; // "E\n"
        for &(sha, bytes) in blobs {
            wire_cap = wire_cap
                .saturating_add(2 + sha.len() + 1 + 20 + 1)
                .saturating_add(bytes.len())
                .saturating_add(1);
        }
        for json in records_json {
            wire_cap = wire_cap
                .saturating_add(2 + 20 + 1)
                .saturating_add(json.len())
                .saturating_add(1);
        }
        let mut wire = Vec::with_capacity(wire_cap);
        write_ingest_stream_refs(&mut wire, blobs, records_json)?;
        let (payload, is_zstd) = maybe_compress_zstd(wire, 1);
        let mut url = format!("{}/api/sync/ingest-stream", self.base_url);
        if self.no_index {
            url.push_str("?no_index=1");
        }
        let resp = Self::send_with_retry(&format!("POST {url}"), || {
            let mut req = self.auth(self.client.post(&url)).header(
                reqwest::header::CONTENT_TYPE,
                "application/vnd.wx-db.ingest-stream",
            );
            if is_zstd {
                req = req.header(reqwest::header::CONTENT_ENCODING, "zstd");
            }
            let req = req.body(payload.clone());
            async move { Ok(req) }
        })
        .await?;
        let resp = Self::check_status(resp, "POST /api/sync/ingest-stream").await?;
        resp.json()
            .await
            .context("invalid JSON from POST /api/sync/ingest-stream")
    }

    async fn post_jsonl_batch_file_async(&self, batch_path: &Path) -> Result<usize> {
        verify_private_file(batch_path)?;
        let raw = fs::read(batch_path)
            .with_context(|| format!("failed to read outbox batch {}", batch_path.display()))?;
        let record_count = count_non_empty_jsonl_lines(&raw);
        let (payload, is_zstd) = maybe_compress_zstd(raw, 3);
        let mut url = format!("{}/api/sync/batch", self.base_url);
        if self.no_index {
            url.push_str("?no_index=1");
        }
        let resp = Self::send_with_retry(&format!("POST {url}"), || {
            let mut req = self
                .auth(self.client.post(&url))
                .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson");
            if is_zstd {
                req = req.header(reqwest::header::CONTENT_ENCODING, "zstd");
            }
            let req = req.body(payload.clone());
            async move { Ok(req) }
        })
        .await?;
        Self::check_status(resp, "POST /api/sync/batch").await?;
        Ok(record_count)
    }

    async fn upload_staged_dir_tracked_async(
        &self,
        staged_dir: &Path,
    ) -> Result<(usize, Vec<PathBuf>)> {
        match fs::symlink_metadata(staged_dir) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new())),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("failed to inspect staged dir {}", staged_dir.display())
                });
            }
        }
        ensure_private_dir(staged_dir)?;
        let mut staged_files: Vec<(String, PathBuf, u64)> = Vec::new();
        for shard_ent in fs::read_dir(staged_dir)?.flatten() {
            let Ok(shard_ft) = shard_ent.file_type() else {
                continue;
            };
            if !shard_ft.is_dir() {
                continue;
            }
            let shard_path = shard_ent.path();
            let Some(shard_name) = shard_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if shard_name.len() != 2 || !shard_name.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            ensure_private_dir(&shard_path)?;
            for ent in fs::read_dir(&shard_path)?.flatten() {
                let Ok(ft) = ent.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let p = ent.path();
                let Some(sha) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if validate_sha256(sha).is_err() || !sha[..2].eq_ignore_ascii_case(shard_name) {
                    continue;
                }
                let Ok(meta) = verify_private_file(&p) else {
                    continue;
                };
                staged_files.push((sha.to_string(), p, meta.len()));
            }
        }
        if staged_files.is_empty() {
            return Ok((0, Vec::new()));
        }
        if let Some(ref rep) = self.progress {
            rep.begin_media_dedup(staged_files.len());
        }
        let all_shas: Vec<String> = staged_files.iter().map(|(s, _, _)| s.clone()).collect();
        let missing = self.check_missing_blobs_async(&all_shas).await?;
        let mut missing_count = 0usize;
        let mut missing_bytes = 0u64;
        for (sha, _, size) in &staged_files {
            if missing.contains(sha) {
                missing_count += 1;
                missing_bytes = missing_bytes.saturating_add(*size);
            }
        }
        if let Some(ref rep) = self.progress {
            rep.set_media_plan(missing_count, missing_bytes);
        }
        let mut uploaded = 0usize;
        for (sha, path, size) in &staged_files {
            if !missing.contains(sha) {
                continue;
            }
            if *size > self.chunked_threshold {
                self.upload_blob_chunked_file_async(sha, path, *size).await?;
            } else {
                self.upload_blob_put_file_async(sha, path, *size).await?;
                if let Some(ref rep) = self.progress {
                    rep.finish_media_item(*size);
                }
            }
            uploaded += 1;
        }
        let synced_paths = staged_files.into_iter().map(|(_, p, _)| p).collect();
        Ok((uploaded, synced_paths))
    }

    /// Native async version of [`upload_staged_dir`].
    pub async fn upload_staged_dir_async(&self, staged_dir: &Path) -> Result<usize> {
        let (uploaded, _) = self.upload_staged_dir_tracked_async(staged_dir).await?;
        Ok(uploaded)
    }

    /// Scan `staged/<xx>/<sha256>`, query `POST /api/sync/blobs/missing`, and upload only blobs
    /// not yet present on the server (using streaming `PUT` for <= 16 MiB and resumable 8 MiB
    /// chunked uploads for > 16 MiB). Returns number of blobs uploaded.
    pub fn upload_staged_dir(&self, staged_dir: &Path) -> Result<usize> {
        self.run_async(self.upload_staged_dir_async(staged_dir))
    }

    /// Deliver one JSONL batch file to `POST /api/sync/batch`.
    pub fn deliver_jsonl_batch_file(&self, batch_path: &Path) -> Result<()> {
        self.run_async(self.post_jsonl_batch_file_async(batch_path))?;
        Ok(())
    }

    /// Native async delivery of an in-memory `(blobs, records_json)` batch.
    pub async fn deliver_memory_batch_raw_async(
        &self,
        blobs: &HashMap<String, Vec<u8>>,
        records_json: &[Vec<u8>],
    ) -> Result<()> {
        let mut inline_blobs: Vec<(&str, &[u8])> = Vec::new();
        let mut inline_bytes = 0u64;
        if !blobs.is_empty() {
            if let Some(ref rep) = self.progress {
                rep.begin_media_dedup(blobs.len());
            }
            let all_shas: Vec<String> = blobs.keys().cloned().collect();
            let missing = self.check_missing_blobs_async(&all_shas).await?;

            let mut large_missing: Vec<(&str, &[u8])> = Vec::new();
            let mut small_missing: Vec<(&str, &[u8])> = Vec::new();
            let mut small_total = 0usize;
            let mut missing_bytes = 0u64;
            for sha in &missing {
                let Some((key, bytes)) = blobs.get_key_value(sha) else {
                    continue;
                };
                missing_bytes = missing_bytes.saturating_add(bytes.len() as u64);
                if (bytes.len() as u64) > self.chunked_threshold {
                    large_missing.push((key.as_str(), bytes.as_slice()));
                } else {
                    small_total = small_total.saturating_add(bytes.len());
                    small_missing.push((key.as_str(), bytes.as_slice()));
                }
            }
            let missing_count = large_missing.len() + small_missing.len();
            if let Some(ref rep) = self.progress {
                rep.set_media_plan(missing_count, missing_bytes);
            }

            for (sha, bytes) in large_missing {
                self.upload_blob_chunked_bytes_async(sha, bytes).await?;
            }

            if small_total <= INLINE_STREAM_MAX_BLOB_BYTES {
                inline_blobs = small_missing;
                inline_bytes = small_total as u64;
            } else {
                for (sha, bytes) in small_missing {
                    self.upload_blob_put_bytes_async(sha, bytes.to_vec()).await?;
                    if let Some(ref rep) = self.progress {
                        rep.finish_media_item(bytes.len() as u64);
                    }
                }
            }
        }

        if !inline_blobs.is_empty() || !records_json.is_empty() {
            if let Some(ref rep) = self.progress {
                rep.begin_ack(inline_blobs.len(), inline_bytes);
            }
            self.post_ingest_stream_refs_async(&inline_blobs, records_json)
                .await?;
        }
        Ok(())
    }

    /// Native async drain of spilled `outbox/*.jsonl` + `staged/` files in chronological order.
    /// Serializes concurrent drainers via a dedicated non-blocking `deliver.lock` (never holding
    /// `collect.lock`) and only removes staged files already confirmed on the server so concurrent
    /// lock-free `spill_to_disk` calls can never lose newly spilled batches or blobs.
    pub async fn deliver_disk_spool_async(&self, spool_dir: &Path) -> Result<DiskSpoolDeliveryStats> {
        let outbox_dir = spool_dir.join("outbox");
        let staged_dir = spool_dir.join("staged");
        if !disk_outbox_has_batches(spool_dir) {
            return Ok(DiskSpoolDeliveryStats::default());
        }
        ensure_private_dir(spool_dir)?;
        ensure_private_dir(&outbox_dir)?;
        let lock_path = spool_dir.join("deliver.lock");
        if fs::symlink_metadata(&lock_path).is_ok() {
            verify_private_file(&lock_path)?;
        }
        let _deliver_lock = try_lock_deliver(spool_dir)?;
        set_private_file_permissions(&_deliver_lock)?;
        let mut batches: Vec<PathBuf> = fs::read_dir(&outbox_dir)?
            .filter_map(|e| {
                let entry = e.ok()?;
                if !entry.file_type().ok()?.is_file() {
                    return None;
                }
                let p = entry.path();
                if p.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
                    return None;
                }
                verify_private_file(&p).ok()?;
                Some(p)
            })
            .collect();
        batches.sort();
        if batches.is_empty() {
            return Ok(DiskSpoolDeliveryStats::default());
        }

        if let Some(ref rep) = self.progress {
            rep.begin_backfill(batches.len());
        }

        let (blobs_uploaded, synced_blobs) = self.upload_staged_dir_tracked_async(&staged_dir).await?;

        if let Some(ref rep) = self.progress {
            rep.begin_batches(batches.len());
        }

        let mut delivered = 0usize;
        let mut records_delivered = 0usize;
        for batch in &batches {
            let batch_records = self.post_jsonl_batch_file_async(batch).await?;
            match fs::remove_file(batch) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            delivered += 1;
            records_delivered = records_delivered.saturating_add(batch_records);
            if let Some(ref rep) = self.progress {
                rep.advance_batch();
            }
        }

        if let Some(ref rep) = self.progress {
            rep.begin_ack(0, 0);
        }

        // Remove only the exact staged blob files verified present on the server so any blob
        // spilled concurrently while this HTTP drain was in flight stays intact for the next drain.
        for path in synced_blobs {
            let _ = fs::remove_file(path);
        }

        Ok(DiskSpoolDeliveryStats {
            batches_delivered: delivered,
            records_delivered,
            blobs_uploaded,
        })
    }
}

impl SpoolTransport for HttpSyncTransport {
    fn deliver_memory_batch_raw(
        &mut self,
        blobs: &HashMap<String, Vec<u8>>,
        records_json: &[Vec<u8>],
    ) -> Result<()> {
        self.run_async(self.deliver_memory_batch_raw_async(blobs, records_json))
    }

    fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<DiskSpoolDeliveryStats> {
        self.run_async(self.deliver_disk_spool_async(spool_dir))
    }
}

fn count_non_empty_jsonl_lines(raw: &[u8]) -> usize {
    raw.split(|&b| b == b'\n')
        .filter(|line| line.iter().any(|&b| !b.is_ascii_whitespace()))
        .count()
}

/// Compress `raw` with zstd at `level` when it meets the minimum size threshold and actually
/// shrinks the payload. Returns `(payload, is_zstd)`.
fn maybe_compress_zstd(raw: Vec<u8>, level: i32) -> (Vec<u8>, bool) {
    if raw.len() >= ZSTD_BATCH_COMPRESS_MIN_BYTES {
        if let Ok(compressed) = zstd::bulk::compress(&raw, level) {
            if compressed.len() < raw.len() {
                return (compressed, true);
            }
        }
    }
    (raw, false)
}

fn disk_outbox_has_batches(spool_dir: &Path) -> bool {
    if !is_existing_owned_dir(spool_dir) {
        return false;
    }
    let outbox = spool_dir.join("outbox");
    if !is_existing_owned_dir(&outbox) {
        return false;
    }
    let Ok(entries) = fs::read_dir(&outbox) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_type().ok().is_some_and(|ft| ft.is_file())
            && e.path().extension().and_then(|x| x.to_str()) == Some("jsonl")
            && verify_private_file(&e.path()).is_ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use wx_protocol::{sync_wire, AttachmentInput, IngestRecord, IngestStats, MessageInput};
    use wx_store::{db::ArchiveDb, objects, search};

    use crate::wechat::realtime::RealtimeBlob;

    fn ingest_stream_from_reader<R: Read>(
        r: R,
        db: &mut ArchiveDb,
        no_index: bool,
    ) -> Result<IngestStreamReport> {
        let mut blobs_received = 0usize;
        let mut tracker = objects::BatchSyncTracker::new();
        let paths = db.paths().clone();
        let records = sync_wire::parse_ingest_stream(BufReader::new(r), |sha, bytes| {
            tracker.put_bytes_with_verified_sha_staged(&paths, sha, bytes)?;
            blobs_received += 1;
            Ok(())
        })?;
        tracker.flush(&paths)?;
        let records_received = records.len();
        let stats = if records.is_empty() {
            IngestStats::default()
        } else {
            db.ingest_batch(&records)?
        };
        let indexed = if !no_index && !records.is_empty() {
            search::sync_dirty(db)?
        } else {
            0
        };
        Ok(IngestStreamReport {
            blobs_received,
            records_received,
            stats,
            indexed,
        })
    }

    fn sample_event(id: i64, kind: RealtimeEventKind, blob: Option<&[u8]>) -> RealtimeEvent {
        let mut blobs = Vec::new();
        let mut attachments = Vec::new();
        if let Some(data) = blob {
            let sha = sha256_bytes(data);
            blobs.push(RealtimeBlob {
                sha256: sha.clone(),
                bytes: data.len(),
                mime: Some("image/png".into()),
                data: data.to_vec(),
            });
            attachments.push(AttachmentInput {
                slot: "main".into(),
                role: "image".into(),
                quality: "original".into(),
                blob_sha256: Some(sha),
                thumb_sha256: None,
                bytes: Some(data.len() as u64),
                mime: Some("image/png".into()),
                filename: None,
                duration_ms: None,
                width: None,
                height: None,
            });
        }
        RealtimeEvent {
            kind,
            observed_ms: 1_700_000_000_000 + id,
            shard: "message_0.db".into(),
            record: IngestRecord::Message(MessageInput {
                msg_key: format!("srv:room_a:{id}"),
                source_key: Some(format!("b1:room_a:{id}")),
                room_id: "room_a".into(),
                sender: "wxid_alice".into(),
                server_id: Some(id),
                msg_type: 1,
                sub_type: 0,
                sent_ts: 1_700_000_000 + id,
                sort_seq: id,
                outgoing: false,
                recalled: kind == RealtimeEventKind::Recall,
                text: format!("msg-{id}"),
                reply_to_key: None,
                forwarded_json: None,
                recall_target_server_id: None,
                raw_json: "{}".into(),
                attachments,
            }),
            blobs,
        }
    }

    struct LocalDbTransport {
        db: ArchiveDb,
        offline: bool,
        log: Vec<String>,
    }

    impl SpoolTransport for LocalDbTransport {
        fn deliver_memory_batch_raw(
            &mut self,
            blobs: &HashMap<String, Vec<u8>>,
            records_json: &[Vec<u8>],
        ) -> Result<()> {
            if self.offline {
                bail!("simulated network outage");
            }
            let mut wire = Vec::new();
            write_ingest_stream_raw(&mut wire, blobs, records_json)?;
            let rep = ingest_stream_from_reader(&wire[..], &mut self.db, true)?;
            assert_eq!(rep.records_received, records_json.len());
            self.log.push(format!("mem:{}", records_json.len()));
            Ok(())
        }

        fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<DiskSpoolDeliveryStats> {
            if self.offline {
                bail!("simulated network outage");
            }
            let outbox = spool_dir.join("outbox");
            let staged = spool_dir.join("staged");
            let mut blobs_uploaded = 0usize;
            if staged.is_dir() {
                for ent in fs::read_dir(&staged)?.flatten() {
                    if ent.path().is_dir() {
                        for f in fs::read_dir(ent.path())?.flatten() {
                            if f.path().is_file() {
                                let bytes = fs::read(f.path())?;
                                let _ = objects::put_bytes(self.db.paths(), &bytes)?;
                                blobs_uploaded += 1;
                            }
                        }
                    }
                }
            }
            let mut batches: Vec<PathBuf> = fs::read_dir(&outbox)?
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .collect();
            batches.sort();
            let mut delivered = 0usize;
            let mut records_delivered = 0usize;
            for b in batches {
                let raw = fs::read_to_string(&b)?;
                let recs: Vec<IngestRecord> = raw
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .map(serde_json::from_str)
                    .collect::<std::result::Result<_, _>>()?;
                self.db.ingest_batch(&recs)?;
                fs::remove_file(&b)?;
                delivered += 1;
                records_delivered += recs.len();
                self.log.push(format!("disk:{}", recs.len()));
            }
            if staged.is_dir() {
                let _ = fs::remove_dir_all(&staged);
            }
            Ok(DiskSpoolDeliveryStats {
                batches_delivered: delivered,
                records_delivered,
                blobs_uploaded,
            })
        }
    }

    #[test]
    fn memory_spool_delivers_with_zero_disk_writes_and_spills_on_budget_or_outage() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let archive_dir = tmp.path().join("archive");
        let mut transport = LocalDbTransport {
            db: ArchiveDb::init(&archive_dir, "personal")?,
            offline: false,
            log: Vec::new(),
        };

        let mut cfg = MemorySpoolConfig::new(&spool_dir);
        cfg.max_mem_bytes = 2048;
        cfg.spill_after_ms = 60_000;
        cfg.flush_interval_ms = 5_000;
        let mut spool = MemorySpool::new(cfg);

        // 1. Normal online flush: zero local disk directories created!
        assert!(!spool.push_event(
            sample_event(1, RealtimeEventKind::Message, Some(b"tiny-img")),
            1000
        )?);
        assert!(!spool.should_flush(4_000));
        assert!(spool.should_flush(6_000));
        let f1 = spool.flush(&mut transport, 6_000, false)?;
        assert_eq!(f1.mem_records_delivered, 1);
        assert_eq!(f1.mem_blobs_delivered, 1);
        assert!(
            !spool_dir.exists(),
            "steady-state RAM flush must touch zero disk"
        );

        // 2. Offline outage + urgent recall -> immediate disk spillover!
        transport.offline = true;
        spool.push_event(sample_event(2, RealtimeEventKind::Message, None), 10_000)?;
        spool.push_event(sample_event(2, RealtimeEventKind::Recall, None), 10_100)?;
        assert!(
            spool.should_flush(10_100),
            "recall must trigger immediate flush"
        );
        let f2 = spool.flush(&mut transport, 10_100, false)?;
        assert!(f2.error.is_some());
        assert!(
            f2.spilled_to_disk,
            "offline recall must spill immediately to disk"
        );
        assert!(spool_dir.join("outbox").is_dir());

        // 3. Memory budget exceeded -> automatic disk spillover!
        let big_blob = vec![0xABu8; 3000];
        let spilled = spool.push_event(
            sample_event(3, RealtimeEventKind::Message, Some(&big_blob)),
            15_000,
        )?;
        assert!(spilled, "exceeding max_mem_bytes must auto-spill to disk");

        // 4. Buffer newer RAM event while still having disk spillover, then come back online:
        //    disk spillover MUST drain strictly before RAM!
        spool.push_event(sample_event(4, RealtimeEventKind::Message, None), 20_000)?;
        transport.offline = false;
        let f3 = spool.flush(&mut transport, 60_000, false)?;
        assert_eq!(f3.disk_batches_delivered, 2);
        assert_eq!(f3.mem_records_delivered, 1);
        assert_eq!(transport.log, vec!["mem:1", "disk:2", "disk:1", "mem:1"]);

        let count: i64 =
            transport
                .db
                .conn()
                .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(count, 4);
        Ok(())
    }

    #[test]
    fn disk_first_mode_immediately_spills_events_and_delivers_from_outbox() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let mut cfg = MemorySpoolConfig::new(&spool_dir);
        cfg.disk_first = true;
        let mut spool = MemorySpool::new(cfg);

        let spilled = spool.push_event(sample_event(1, RealtimeEventKind::Message, None), 1_000)?;
        assert!(spilled, "disk_first mode must persist incoming event immediately to disk");
        assert!(spool.stats().has_disk_spillover);
        assert_eq!(spool.stats().mem_bytes, 0);
        assert!(spool_dir.join("outbox").is_dir());

        let archive_dir = tmp.path().join("archive");
        let mut transport = LocalDbTransport {
            db: ArchiveDb::init(&archive_dir, "personal")?,
            offline: false,
            log: Vec::new(),
        };
        let f = spool.flush(&mut transport, 1_100, false)?;
        assert_eq!(f.disk_batches_delivered, 1);
        assert_eq!(f.mem_records_delivered, 0);
        assert!(!spool.stats().has_disk_spillover);
        Ok(())
    }

    #[test]
    fn ingest_stream_rejects_truncated_stream_without_partial_commit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let ev = sample_event(99, RealtimeEventKind::Message, Some(b"hello-blob"));
        let mut blobs = HashMap::new();
        blobs.insert(ev.blobs[0].sha256.clone(), ev.blobs[0].data.clone());
        let mut wire = Vec::new();
        write_ingest_stream(&mut wire, &blobs, &[ev.record])?;
        // Chop off the terminating `E\n` to simulate a mid-stream network disconnect!
        wire.truncate(wire.len() - 2);

        let err = ingest_stream_from_reader(&wire[..], &mut db, true);
        assert!(err.is_err());
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(count, 0, "truncated stream must not commit any messages");
        Ok(())
    }

    #[test]
    fn requeue_delivery_ref_and_shutdown_spill_only_preserve_inflight_recalls() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let archive_dir = tmp.path().join("archive");
        let mut transport = LocalDbTransport {
            db: ArchiveDb::init(&archive_dir, "personal")?,
            offline: true,
            log: Vec::new(),
        };

        let mut cfg = MemorySpoolConfig::new(&spool_dir);
        cfg.flush_interval_ms = 0;
        let mut spool = MemorySpool::new(cfg);

        spool.push_event(
            sample_event(10, RealtimeEventKind::Message, Some(b"img-bytes")),
            1_000,
        )?;
        spool.push_event(sample_event(10, RealtimeEventKind::Recall, None), 1_050)?;
        let inflight = spool.take_delivery(1_050, true).expect("inflight batch");
        // Newer event arrives in RAM while inflight is stuck in network delivery.
        spool.push_event(sample_event(11, RealtimeEventKind::Message, None), 1_100)?;

        // Simulate SIGTERM timeout: requeue inflight ref and spill directly without network I/O.
        spool.requeue_delivery_ref(&inflight, 2_000);
        let outcome = spool.shutdown_spill_only(2_000)?;
        assert!(outcome.spilled_to_disk);
        assert!(spool.stats().pending_records == 0);

        // Next startup drains disk spool cleanly and delivers all records + blob.
        transport.offline = false;
        let drained = transport.deliver_disk_spool(&spool_dir)?;
        assert_eq!(drained.batches_delivered, 1);
        assert_eq!(drained.records_delivered, 3);
        assert_eq!(drained.blobs_uploaded, 1);
        let count: i64 = transport
            .db
            .conn()
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        assert_eq!(count, 2);
        let recalled: i64 = transport.db.conn().query_row(
            "SELECT recalled FROM messages WHERE msg_key = 'srv:room_a:10'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(recalled, 1);
        Ok(())
    }

    #[test]
    fn spill_batch_filenames_are_zero_padded_for_chronological_sort() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let mut spool = MemorySpool::new(MemorySpoolConfig::new(&spool_dir));
        for i in 0..12i64 {
            spool.push_event(sample_event(i, RealtimeEventKind::Message, None), 5_000)?;
            spool.spill_to_disk(5_000)?;
        }
        let mut names: Vec<String> = fs::read_dir(spool_dir.join("outbox"))?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), 12);
        assert!(names[0].ends_with("-000000.jsonl"));
        assert!(names[9].ends_with("-000009.jsonl"));
        assert!(names[10].ends_with("-000010.jsonl"));
        assert!(names[11].ends_with("-000011.jsonl"));
        Ok(())
    }

    #[tokio::test]
    async fn http_sync_transport_retries_transient_503_and_fails_fast_on_401() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. Server returns 503 twice, then 200 OK on 3rd attempt.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let srv = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let n = hits_srv.fetch_add(1, Ordering::SeqCst);
                let resp = if n < 2 {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"missing\":[]}"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let tx = HttpSyncTransport::new(&format!("http://{addr}"), "tok")?;
        let missing = tx.check_missing_blobs_async(&["a".repeat(64)]).await?;
        assert!(missing.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let _ = srv.await;

        // 2. Non-retryable 401 fails immediately on attempt 1 without retrying.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr2 = listener2.local_addr()?;
        let hits2 = Arc::new(AtomicUsize::new(0));
        let hits2_srv = Arc::clone(&hits2);
        let srv2 = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener2.accept().await {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                hits2_srv.fetch_add(1, Ordering::SeqCst);
                let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope";
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        let tx2 = HttpSyncTransport::new(&format!("http://{addr2}"), "bad")?;
        let err = tx2.check_missing_blobs_async(&["a".repeat(64)]).await;
        assert!(err.is_err());
        assert_eq!(hits2.load(Ordering::SeqCst), 1);
        let _ = srv2.await;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_spill_only_never_blocks_while_collect_or_deliver_locks_are_held() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        fs::create_dir_all(&spool_dir)?;

        // Hold both `collect.lock` (simulating catch-up sync) and `deliver.lock` (simulating
        // an in-flight disk spool upload).
        let _collect_lock = crate::wechat::lock_spool(&spool_dir)?;
        let deliver_lock = try_lock_deliver(&spool_dir)?;

        let mut spool = MemorySpool::new(MemorySpoolConfig::new(&spool_dir));
        let ev = sample_event(42, RealtimeEventKind::Recall, Some(b"recall-media"));
        let expected_sha = ev.blobs[0].sha256.clone();
        spool.push_event(ev, 10_000)?;

        let started = std::time::Instant::now();
        let outcome = spool.shutdown_spill_only(10_000)?;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "shutdown_spill_only must not block on collect.lock or deliver.lock"
        );
        assert!(outcome.spilled_to_disk);
        assert_eq!(spool.stats().pending_records, 0);
        assert!(disk_outbox_has_batches(&spool_dir));
        assert!(spool_dir
            .join("staged")
            .join(&expected_sha[..2])
            .join(&expected_sha)
            .is_file());

        // Concurrent delivery fails fast (non-blocking) while `deliver.lock` is held.
        let tx = HttpSyncTransport::new("http://127.0.0.1:1", "tok")?;
        let err = tx.deliver_disk_spool_async(&spool_dir).await;
        assert!(err.is_err());
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("disk spool delivery is already in progress"),
            "expected non-blocking deliver.lock contention error"
        );

        drop(deliver_lock);
        Ok(())
    }

    #[test]
    fn refresh_disk_spillover_detects_external_catchup_batch_and_drains_before_ram() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let archive_dir = tmp.path().join("archive");
        let mut transport = LocalDbTransport {
            db: ArchiveDb::init(&archive_dir, "personal")?,
            offline: false,
            log: Vec::new(),
        };

        let mut cfg = MemorySpoolConfig::new(&spool_dir);
        cfg.flush_interval_ms = 60_000;
        let mut spool = MemorySpool::new(cfg);
        assert!(!spool.stats().has_disk_spillover);

        // Simulate a failed background catch-up sync writing an outbox batch externally.
        let outbox = spool_dir.join("outbox");
        fs::create_dir_all(&outbox)?;
        let catchup_ev = sample_event(1, RealtimeEventKind::Message, None);
        let mut line = serde_json::to_vec(&catchup_ev.record)?;
        line.push(b'\n');
        fs::write(outbox.join("batch-1000-catchup.jsonl"), &line)?;

        // Buffer a newer RAM message while spool does not yet know about the disk spillover.
        spool.push_event(sample_event(2, RealtimeEventKind::Message, None), 2_000)?;
        assert!(!spool.stats().has_disk_spillover);

        // Refreshing spillover notifies MemorySpool so the older disk batch drains first.
        spool.refresh_disk_spillover();
        assert!(spool.stats().has_disk_spillover);
        assert!(spool.should_flush(2_000));

        let outcome = spool.flush(&mut transport, 2_000, false)?;
        assert_eq!(outcome.disk_batches_delivered, 1);
        assert_eq!(outcome.mem_records_delivered, 1);
        assert_eq!(transport.log, vec!["disk:1", "mem:1"]);
        assert!(!spool.stats().has_disk_spillover);
        Ok(())
    }

    #[tokio::test]
    async fn http_transport_emits_real_backfill_and_chunked_media_progress() -> Result<()> {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::wechat::progress::{SyncProgress, SyncProgressMode, SyncStage};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let srv = tokio::spawn(async move {
            let mut offsets: HashMap<String, u64> = HashMap::new();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let n = match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    req_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let header_str = String::from_utf8_lossy(&req_buf[..header_end]).to_string();
                let first_line = header_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let content_len: usize = header_str
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while req_buf.len() < header_end + content_len {
                    let n = match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    req_buf.extend_from_slice(&tmp[..n]);
                }
                let body = &req_buf[header_end..req_buf.len().min(header_end + content_len)];

                let resp_body = if method == "POST" && path == "/api/sync/blobs/missing" {
                    let req_json: serde_json::Value =
                        serde_json::from_slice(body).unwrap_or_default();
                    let shas = req_json["sha256"].clone();
                    serde_json::json!({ "missing": shas }).to_string()
                } else if method == "POST" && path == "/api/sync/uploads" {
                    let req_json: serde_json::Value =
                        serde_json::from_slice(body).unwrap_or_default();
                    let sha = req_json["sha256"].as_str().unwrap_or("").to_string();
                    offsets.insert(sha, 0);
                    serde_json::json!({ "status": "open", "offset": 0, "chunk_size": 1024 })
                        .to_string()
                } else if method == "PATCH" && path.starts_with("/api/sync/uploads/") {
                    let sha = path.trim_start_matches("/api/sync/uploads/").to_string();
                    let entry = offsets.entry(sha).or_insert(0);
                    *entry += body.len() as u64;
                    serde_json::json!({ "offset": *entry }).to_string()
                } else if method == "POST" && path.ends_with("/complete") {
                    r#"{"ok":true}"#.to_string()
                } else if method == "POST" && path == "/api/sync/batch" {
                    r#"{"ok":true}"#.to_string()
                } else {
                    serde_json::to_string(&IngestStreamReport {
                        blobs_received: 0,
                        records_received: 0,
                        stats: Default::default(),
                        indexed: 0,
                    })
                    .unwrap()
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let staged_dir = spool_dir.join("staged");
        let outbox_dir = spool_dir.join("outbox");
        fs::create_dir_all(&staged_dir)?;
        fs::create_dir_all(&outbox_dir)?;

        // Stage one chunked blob (2500 bytes, threshold 2000, chunk 1024 -> 3 PATCH chunks) and
        // two disk outbox JSONL batches.
        let big_blob = vec![0xABu8; 2500];
        let big_sha = sha256_bytes(&big_blob);
        stage_blob_atomic(&staged_dir, &big_sha, &big_blob)?;
        fs::write(outbox_dir.join("batch-0001.jsonl"), b"{}\n{}\n\n")?;
        fs::write(outbox_dir.join("batch-0002.jsonl"), b"{}\n")?;

        let events: Arc<Mutex<Vec<SyncProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let reporter = SyncProgressReporter::with_min_interval(Duration::ZERO, move |p| {
            events_cb.lock().unwrap().push(p);
        });
        let tx = HttpSyncTransport::new(&format!("http://{addr}"), "tok")?
            .with_chunk_config(2000, 1024)
            .with_progress(Some(reporter));

        let delivered = tx.deliver_disk_spool_async(&spool_dir).await?;
        assert_eq!(delivered.batches_delivered, 2);
        assert_eq!(delivered.records_delivered, 3);
        assert_eq!(delivered.blobs_uploaded, 1);

        let recorded = events.lock().unwrap().clone();
        assert!(recorded.iter().all(|e| e.mode == SyncProgressMode::Backfill));
        let stages: Vec<SyncStage> = recorded.iter().map(|e| e.stage).collect();
        assert_eq!(stages.first(), Some(&SyncStage::Cursor));
        assert_eq!(stages.last(), Some(&SyncStage::Ack));
        let first_media = stages.iter().position(|s| *s == SyncStage::Media).unwrap();
        let first_batches = stages.iter().position(|s| *s == SyncStage::Batches).unwrap();
        assert!(
            first_media < first_batches,
            "backfill must upload staged media before JSONL batches"
        );
        // Verify chunked byte progress increased before item completion.
        let media_bytes: Vec<u64> = recorded
            .iter()
            .filter(|e| e.stage == SyncStage::Media)
            .map(|e| e.uploaded_media_bytes)
            .collect();
        assert!(media_bytes.contains(&1024));
        assert!(media_bytes.contains(&2048));
        assert_eq!(media_bytes.last(), Some(&2500));
        assert_eq!(recorded.last().unwrap().completed_media, 1);
        assert_eq!(recorded.last().unwrap().total_media, 1);
        assert_eq!(recorded.last().unwrap().completed_batches, 2);
        assert_eq!(recorded.last().unwrap().total_batches, 2);
        for pair in recorded.windows(2) {
            assert!(pair[1].fraction >= pair[0].fraction);
        }

        srv.abort();
        Ok(())
    }

    #[test]
    fn default_spool_dir_is_private_and_never_shared_tmp_wx_db_spool() -> Result<()> {
        let (path, _guard) = resolve_default_spool_dir()?;
        assert_ne!(
            path,
            std::env::temp_dir().join("wx-db-spool"),
            "default spool dir must never fall back to predictable shared /tmp/wx-db-spool"
        );
        assert!(path.is_absolute());
        Ok(())
    }

    #[test]
    fn spool_enforces_private_permissions_and_rejects_symlinks_and_traversal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let spool_dir = tmp.path().join("spool");
        let mut spool = MemorySpool::new(MemorySpoolConfig::new(&spool_dir));
        let ev = sample_event(7, RealtimeEventKind::Message, Some(b"private-media"));
        let sha = ev.blobs[0].sha256.clone();
        spool.push_event(ev, 1_000)?;
        spool.spill_to_disk(1_000)?;

        let outbox = spool_dir.join("outbox");
        let staged = spool_dir.join("staged");
        let shard = staged.join(&sha[..2]);
        let blob_path = shard.join(&sha);
        assert!(blob_path.is_file());

        // Reject invalid SHA and path traversal batch names.
        assert!(stage_blob_atomic(&staged, "../bad", b"x").is_err());
        assert!(write_outbox_batch_atomic(&outbox, "../evil.jsonl", |_| Ok(())).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt as _};

            for dir in [&spool_dir, &outbox, &staged, &shard] {
                let mode = fs::symlink_metadata(dir)?.permissions().mode() & 0o777;
                assert_eq!(mode, 0o700, "dir {} must be 0700", dir.display());
            }

            let blob_mode = fs::symlink_metadata(&blob_path)?.permissions().mode() & 0o777;
            assert_eq!(blob_mode, 0o600, "staged blob must be 0600");

            let batch_file = fs::read_dir(&outbox)?
                .filter_map(|e| e.ok().map(|x| x.path()))
                .find(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
                .expect("outbox batch file");
            let batch_mode = fs::symlink_metadata(&batch_file)?.permissions().mode() & 0o777;
            assert_eq!(batch_mode, 0o600, "outbox batch must be 0600");

            // Symlinked spool directory must be rejected.
            let target = tmp.path().join("real-target");
            fs::create_dir_all(&target)?;
            let sym_spool = tmp.path().join("sym-spool");
            symlink(&target, &sym_spool)?;
            assert!(ensure_private_dir(&sym_spool).is_err());

            // Symlinked outbox file must be ignored/rejected.
            let outside_jsonl = tmp.path().join("outside.jsonl");
            fs::write(&outside_jsonl, b"{}\n")?;
            let sym_batch = outbox.join("injected.jsonl");
            symlink(&outside_jsonl, &sym_batch)?;
            assert!(verify_private_file(&sym_batch).is_err());
        }

        Ok(())
    }
}
