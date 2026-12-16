//! Memory-first spool with automatic disk spillover (`outbox/*.jsonl` + `staged/<xx>/<sha256>`)
//! and atomic single-pipe SSH streaming ingest (`wx-db ingest-stream`).
//!
//! Normal steady-state operation performs **zero local disk writes**:
//! - Captured records and decoded media blobs accumulate in RAM (deduplicated by SHA-256).
//! - Every `flush_interval_ms` (default 5s), or immediately on recall / batch threshold, the RAM
//!   batch streams directly over a reused SSH ControlMaster session into remote `wx-db ingest-stream`.
//! - Local disk spillover occurs ONLY when:
//!   1. In-memory spool exceeds `max_mem_bytes` (default 64 MiB),
//!   2. Remote delivery has been failing for `>= spill_after_ms` (default 60s),
//!   3. A recall event arrives while remote delivery is offline (crash-safe recall rescue), or
//!   4. The process is shutting down with undelivered RAM items.

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;

use crate::{
    db::{ArchiveDb, IngestRecord, IngestStats},
    objects, search,
    wechat::{
        dir_has_files, lock_spool,
        realtime::{RealtimeEvent, RealtimeEventKind},
        shell_single_quote, validate_remote_path, validate_ssh_host,
    },
};

const MAX_STREAM_BLOB_BYTES: usize = 256 * 1024 * 1024;
const MAX_STREAM_RECORD_BYTES: usize = 32 * 1024 * 1024;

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
        }
    }
}

/// Snapshot of live [`MemorySpool`] state for telemetry and UI display.
#[derive(Debug, Clone, Default, Serialize)]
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

/// Summary returned by remote `wx-db ingest-stream`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct IngestStreamReport {
    pub blobs_received: usize,
    pub records_received: usize,
    pub stats: IngestStats,
    pub indexed: usize,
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
    /// Returns the number of outbox batches delivered.
    fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<usize>;
}

/// Detached delivery unit executed asynchronously (e.g. inside `tokio::task::spawn_blocking`)
/// so slow SSH/rsync pushes never pause real-time 250ms WAL polling or `SIGTERM` handling.
#[derive(Clone)]
pub struct PendingDelivery {
    pub drain_disk: bool,
    pub spool_dir: PathBuf,
    pub blobs: HashMap<String, Vec<u8>>,
    pub records_json: Vec<Vec<u8>>,
    pub mem_bytes: usize,
    pub had_urgent_recall: bool,
}

/// Outcome returned by [`execute_delivery`] and fed back into [`MemorySpool::complete_delivery`].
pub struct DeliveryResult {
    pub disk_batches_delivered: usize,
    pub disk_error: Option<String>,
    pub mem_delivered: bool,
    pub mem_error: Option<String>,
}

/// Execute a detached [`PendingDelivery`] on any blocking worker thread.
pub fn execute_delivery<T: SpoolTransport>(
    transport: &mut T,
    delivery: &PendingDelivery,
) -> DeliveryResult {
    let mut res = DeliveryResult {
        disk_batches_delivered: 0,
        disk_error: None,
        mem_delivered: false,
        mem_error: None,
    };

    if delivery.drain_disk {
        match transport.deliver_disk_spool(&delivery.spool_dir) {
            Ok(n) => res.disk_batches_delivered = n,
            Err(e) => {
                res.disk_error = Some(e.to_string());
                return res;
            }
        }
    }

    if !delivery.records_json.is_empty() || !delivery.blobs.is_empty() {
        match transport.deliver_memory_batch_raw(&delivery.blobs, &delivery.records_json) {
            Ok(()) => res.mem_delivered = true,
            Err(e) => res.mem_error = Some(e.to_string()),
        }
    }

    res
}

/// Tiered memory-first spool with automatic disk spillover.
pub struct MemorySpool {
    cfg: MemorySpoolConfig,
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
        Self {
            cfg,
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

        if self.mem_bytes >= self.cfg.max_mem_bytes {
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
            if !self.blobs.contains_key(&sha) {
                self.mem_bytes = self.mem_bytes.saturating_add(bytes.len());
                self.blobs.insert(sha, bytes);
            }
        }
        let rec_sum: usize = self.records.iter().map(Vec::len).sum();
        let blob_sum: usize = self.blobs.values().map(Vec::len).sum();
        self.mem_bytes = rec_sum.saturating_add(blob_sum);
        self.oldest_pending_ms = Some(self.oldest_pending_ms.unwrap_or(now_ms));
        self.has_urgent_recall |= delivery.had_urgent_recall;
    }

    /// Synchronous convenience flush (calls [`take_delivery`] + [`execute_delivery`] +
    /// [`complete_delivery`]).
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
                Ok(n) => res.disk_batches_delivered = n,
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
        if delivery.records_json.is_empty() && delivery.blobs.is_empty() {
            return;
        }
        let mut combined = delivery.records_json.clone();
        combined.append(&mut self.records);
        self.records = combined;
        for (sha, bytes) in &delivery.blobs {
            if !self.blobs.contains_key(sha) {
                self.blobs.insert(sha.clone(), bytes.clone());
            }
        }
        let rec_sum: usize = self.records.iter().map(Vec::len).sum();
        let blob_sum: usize = self.blobs.values().map(Vec::len).sum();
        self.mem_bytes = rec_sum.saturating_add(blob_sum);
        self.oldest_pending_ms = Some(self.oldest_pending_ms.unwrap_or(now_ms));
        self.has_urgent_recall |= delivery.had_urgent_recall;
    }

    /// Fast signal-safe shutdown: spill any buffered RAM records/blobs directly to local disk
    /// without blocking on a fresh SSH round-trip so short SIGTERM grace periods always complete.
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
    /// disk spool format under a brief `collect.lock`.
    pub fn spill_to_disk(&mut self, now_ms: i64) -> Result<()> {
        if self.records.is_empty() && self.blobs.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&self.cfg.spool_dir)?;
        let _lock = lock_spool(&self.cfg.spool_dir)?;
        let outbox_dir = self.cfg.spool_dir.join("outbox");
        let staged_dir = self.cfg.spool_dir.join("staged");
        fs::create_dir_all(&outbox_dir)?;
        fs::create_dir_all(&staged_dir)?;

        for (sha, bytes) in &self.blobs {
            if sha.len() < 2 {
                continue;
            }
            let shard = staged_dir.join(&sha[..2]);
            fs::create_dir_all(&shard)?;
            let dst = shard.join(sha);
            if !dst.exists() {
                let mut tmp = tempfile::NamedTempFile::new_in(&shard)?;
                tmp.write_all(bytes)?;
                match tmp.persist_noclobber(&dst) {
                    Ok(_) => {}
                    Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => {
                        return Err(e.error)
                            .with_context(|| format!("failed to spill blob {}", dst.display()));
                    }
                }
            }
        }

        if !self.records.is_empty() {
            let batch_path = outbox_dir.join(format!(
                "batch-{}-{}-{}.jsonl",
                now_ms,
                std::process::id(),
                self.spills_total
            ));
            let mut tmp = tempfile::NamedTempFile::new_in(&outbox_dir)?;
            {
                let mut writer = std::io::BufWriter::new(&mut tmp);
                for rec_json in &self.records {
                    writer.write_all(rec_json)?;
                    writer.write_all(b"\n")?;
                }
                writer.flush()?;
            }
            tmp.as_file().sync_all()?;
            tmp.persist(&batch_path)?;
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
        if self.mem_bytes >= self.cfg.max_mem_bytes {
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

/// Encode `(blobs, pre-serialized JSON records)` into the framed `wx-db ingest-stream` wire format:
/// - `B <sha256> <len>\n<raw bytes>\n`
/// - `R <len>\n<json bytes>\n`
/// - `E\n` (mandatory atomic commit marker)
pub fn write_ingest_stream_raw<W: Write>(
    mut w: W,
    blobs: &HashMap<String, Vec<u8>>,
    records_json: &[Vec<u8>],
) -> Result<()> {
    for (sha, bytes) in blobs {
        writeln!(w, "B {sha} {}", bytes.len())?;
        w.write_all(bytes)?;
        w.write_all(b"\n")?;
    }
    for json in records_json {
        writeln!(w, "R {}", json.len())?;
        w.write_all(json)?;
        w.write_all(b"\n")?;
    }
    w.write_all(b"E\n")?;
    w.flush()?;
    Ok(())
}

/// Convenience encoder for typed [`IngestRecord`] slices.
pub fn write_ingest_stream<W: Write>(
    w: W,
    blobs: &HashMap<String, Vec<u8>>,
    records: &[IngestRecord],
) -> Result<()> {
    let encoded: Vec<Vec<u8>> = records
        .iter()
        .map(serde_json::to_vec)
        .collect::<std::result::Result<_, _>>()?;
    write_ingest_stream_raw(w, blobs, &encoded)
}

/// Read an `ingest-stream` framed payload, verify SHA-256 of every blob, stage into `objects/`,
/// and atomically commit all records into `archive.db` (+ optional Tantivy sync) ONLY if the
/// terminating `E\n` marker was cleanly received.
pub fn read_and_ingest_stream<R: BufRead>(
    mut r: R,
    db: &mut ArchiveDb,
    no_index: bool,
) -> Result<IngestStreamReport> {
    let mut blobs_received = 0usize;
    let mut touched_shards: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut records: Vec<IngestRecord> = Vec::new();
    let mut line = String::new();
    let mut saw_end = false;

    loop {
        line.clear();
        let n = r.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "E" {
            saw_end = true;
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("B ") {
            let mut parts = rest.split_whitespace();
            let sha = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing sha256"))?;
            let len: usize = parts
                .next()
                .ok_or_else(|| anyhow::anyhow!("malformed B header: missing length"))?
                .parse()
                .context("invalid B length")?;
            ensure!(
                sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()),
                "invalid blob sha256 header"
            );
            ensure!(
                len <= MAX_STREAM_BLOB_BYTES,
                "blob length {len} exceeds maximum stream limit"
            );
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).context("truncated blob payload")?;
            consume_trailing_newline(&mut r)?;
            let actual = objects::sha256_bytes(&buf);
            ensure!(
                actual.eq_ignore_ascii_case(sha),
                "blob sha256 mismatch (header={sha}, actual={actual})"
            );
            let (_, _, shard) = objects::put_bytes_deferred_dir_sync(db.paths(), &buf)?;
            if let Some(s) = shard {
                touched_shards.insert(s);
            }
            blobs_received += 1;
        } else if let Some(rest) = trimmed.strip_prefix("R ") {
            let len: usize = rest.trim().parse().context("invalid R length")?;
            ensure!(
                len <= MAX_STREAM_RECORD_BYTES,
                "record length {len} exceeds maximum stream limit"
            );
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).context("truncated record payload")?;
            consume_trailing_newline(&mut r)?;
            let rec: IngestRecord =
                serde_json::from_slice(&buf).context("invalid IngestRecord JSON in stream")?;
            records.push(rec);
        } else {
            bail!("unexpected ingest-stream frame header: {trimmed:?}");
        }
    }

    ensure!(
        saw_end,
        "ingest-stream ended prematurely without terminating E marker (refusing partial commit)"
    );

    if !touched_shards.is_empty() {
        objects::sync_shard_dirs(db.paths(), &touched_shards)?;
    }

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

fn consume_trailing_newline<R: BufRead>(r: &mut R) -> Result<()> {
    let mut nl = [0u8; 1];
    r.read_exact(&mut nl)
        .context("missing frame trailing newline")?;
    ensure!(nl[0] == b'\n', "expected '\\n' after frame payload");
    Ok(())
}

/// SSH transport using ControlMaster session reuse + `wx-db ingest-stream` for zero-write RAM
/// batches, falling back to `rsync` + `ssh wx-db ingest` when draining spilled disk batches.
#[derive(Debug, Clone)]
pub struct SshStreamTransport {
    ssh_host: String,
    remote_root: String,
    remote_bin: String,
    control_path: PathBuf,
}

impl SshStreamTransport {
    pub fn new(ssh_host: &str, remote_root: &str, remote_bin: &str) -> Result<Self> {
        let ssh_host = validate_ssh_host(ssh_host)?.to_string();
        let remote_root = validate_remote_path(remote_root, "remote_root")?.to_string();
        let remote_bin = validate_remote_path(remote_bin, "remote_bin")?.to_string();
        let hash = &crate::wechat::extract::md5_hex(&format!("{ssh_host}:{remote_root}"))[..12];
        let control_path = std::env::temp_dir().join(format!("wx-db-ctl-{hash}.sock"));
        Ok(Self {
            ssh_host,
            remote_root,
            remote_bin,
            control_path,
        })
    }

    fn ssh_control_args(&self) -> Vec<String> {
        vec![
            "-T".into(),
            "-o".into(),
            "BatchMode=yes".into(),
            "-o".into(),
            "ConnectTimeout=10".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ServerAliveCountMax=2".into(),
            "-o".into(),
            "ControlMaster=auto".into(),
            "-o".into(),
            "ControlPersist=300".into(),
            "-o".into(),
            format!("ControlPath={}", self.control_path.display()),
        ]
    }
}

impl SpoolTransport for SshStreamTransport {
    fn deliver_memory_batch_raw(
        &mut self,
        blobs: &HashMap<String, Vec<u8>>,
        records_json: &[Vec<u8>],
    ) -> Result<()> {
        let remote_cmd = format!(
            "{} --root {} ingest-stream",
            shell_single_quote(&self.remote_bin),
            shell_single_quote(&self.remote_root)
        );
        let mut cmd = Command::new("ssh");
        for arg in self.ssh_control_args() {
            cmd.arg(arg);
        }
        cmd.args(["--", &self.ssh_host, &remote_cmd])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().context("failed to spawn ssh ingest-stream")?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing ssh stdin pipe"))?;

        let write_res = {
            let mut writer = BufWriter::new(&mut stdin);
            write_ingest_stream_raw(&mut writer, blobs, records_json)
        };
        drop(stdin);

        let output = child
            .wait_with_output()
            .context("failed waiting for ssh ingest-stream")?;
        if let Err(e) = write_res {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "failed writing ingest-stream: {e} (stderr: {})",
                stderr.trim()
            );
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "remote ingest-stream failed ({}): {}",
                output.status,
                stderr.trim()
            );
        }
        Ok(())
    }

    fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<usize> {
        let outbox_dir = spool_dir.join("outbox");
        let staged_dir = spool_dir.join("staged");
        if !outbox_dir.is_dir() {
            return Ok(0);
        }
        let _lock = lock_spool(spool_dir)?;
        let mut batches: Vec<PathBuf> = fs::read_dir(&outbox_dir)?
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        batches.sort();
        if batches.is_empty() {
            return Ok(0);
        }

        if staged_dir.is_dir() && dir_has_files(&staged_dir) {
            let src_arg = format!("{}/", staged_dir.display());
            let dst_arg = format!(
                "{}:{}/incoming/",
                self.ssh_host,
                self.remote_root.trim_end_matches('/')
            );
            let out = Command::new("rsync")
                .args([
                    "-a",
                    "--size-only",
                    "--partial-dir=.rsync-partial",
                    "--compare-dest=../objects/",
                    "--",
                ])
                .arg(&src_arg)
                .arg(&dst_arg)
                .output()
                .context("failed to execute rsync for disk spillover")?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr.trim();
                bail!(
                    "rsync exited with {} ({}) while draining disk spillover",
                    out.status,
                    detail.chars().take(400).collect::<String>()
                );
            }
        }

        let remote_cmd = format!(
            "{} --root {} ingest",
            shell_single_quote(&self.remote_bin),
            shell_single_quote(&self.remote_root)
        );
        let mut delivered = 0usize;
        for batch in &batches {
            let input = File::open(batch)?;
            let mut cmd = Command::new("ssh");
            for arg in self.ssh_control_args() {
                cmd.arg(arg);
            }
            let out = cmd
                .args(["--", &self.ssh_host, &remote_cmd])
                .stdin(Stdio::from(input))
                .output()
                .context("failed to execute ssh ingest for disk spillover")?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr.trim();
                bail!(
                    "remote ingest failed for {} ({}: {})",
                    batch.display(),
                    out.status,
                    detail.chars().take(400).collect::<String>()
                );
            }
            fs::remove_file(batch)?;
            delivered += 1;
        }

        if staged_dir.is_dir() {
            let _ = fs::remove_dir_all(&staged_dir);
            let _ = fs::create_dir_all(&staged_dir);
        }

        Ok(delivered)
    }
}

/// Convenience wrapper for draining stdin in `wx-db ingest-stream`.
pub fn ingest_stream_from_reader<R: Read>(
    r: R,
    db: &mut ArchiveDb,
    no_index: bool,
) -> Result<IngestStreamReport> {
    read_and_ingest_stream(BufReader::new(r), db, no_index)
}

fn disk_outbox_has_batches(spool_dir: &Path) -> bool {
    let outbox = spool_dir.join("outbox");
    let Ok(entries) = fs::read_dir(&outbox) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{AttachmentInput, MessageInput},
        wechat::realtime::RealtimeBlob,
    };

    fn sample_event(id: i64, kind: RealtimeEventKind, blob: Option<&[u8]>) -> RealtimeEvent {
        let mut blobs = Vec::new();
        let mut attachments = Vec::new();
        if let Some(data) = blob {
            let sha = objects::sha256_bytes(data);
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

        fn deliver_disk_spool(&mut self, spool_dir: &Path) -> Result<usize> {
            if self.offline {
                bail!("simulated network outage");
            }
            let outbox = spool_dir.join("outbox");
            let staged = spool_dir.join("staged");
            if staged.is_dir() {
                for ent in fs::read_dir(&staged)?.flatten() {
                    if ent.path().is_dir() {
                        for f in fs::read_dir(ent.path())?.flatten() {
                            if f.path().is_file() {
                                let bytes = fs::read(f.path())?;
                                let _ = objects::put_bytes(self.db.paths(), &bytes)?;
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
                self.log.push(format!("disk:{}", recs.len()));
            }
            if staged.is_dir() {
                let _ = fs::remove_dir_all(&staged);
            }
            Ok(delivered)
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
    fn ingest_stream_rejects_truncated_stream_without_partial_commit() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut db = ArchiveDb::init(tmp.path(), "personal")?;
        let ev = sample_event(99, RealtimeEventKind::Message, Some(b"hello-blob"));
        let mut blobs = HashMap::new();
        blobs.insert(ev.blobs[0].sha256.clone(), ev.blobs[0].data.clone());
        let mut wire = Vec::new();
        write_ingest_stream(&mut wire, &blobs, &[ev.record])?;
        // Chop off the terminating `E\n` to simulate mid-pipe SSH disconnect!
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
        // Newer event arrives in RAM while inflight is stuck in SSH.
        spool.push_event(sample_event(11, RealtimeEventKind::Message, None), 1_100)?;

        // Simulate SIGTERM timeout: requeue inflight ref and spill directly without SSH.
        spool.requeue_delivery_ref(&inflight, 2_000);
        let outcome = spool.shutdown_spill_only(2_000)?;
        assert!(outcome.spilled_to_disk);
        assert!(spool.stats().pending_records == 0);

        // Next startup drains disk spool cleanly and delivers all records + blob.
        transport.offline = false;
        let drained = transport.deliver_disk_spool(&spool_dir)?;
        assert_eq!(drained, 1);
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
}
