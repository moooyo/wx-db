//! In-memory structured progress reporting for incremental sync and disk spool backfill.
//!
//! Purely observational (zero extra SQLCipher queries, zero HTTP changes, zero disk writes):
//! - `SyncProgressReporter` centralizes stage transitions, monotonic fraction calculation, and
//!   same-stage burst throttling (~100 ms) so Rust remains the single source of truth.
//! - Stage changes and stage-completion milestones are never dropped by throttling.

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

const DEFAULT_MIN_EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// Operating mode of a sync progress sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncProgressMode {
    /// Normal incremental or initial sync (`cursor -> extract -> media -> ack`).
    Incremental,
    /// Spilled disk spool recovery drain (`cursor -> media -> batches -> ack`).
    Backfill,
}

/// Real execution stage reported by `wx-collector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStage {
    /// Loading cursor state and scanning shard stamps (or enumerating outbox batches in backfill).
    Cursor,
    /// Decrypting changed auxiliary databases and message shards (incremental mode).
    Extract,
    /// Deduplicating via `/api/sync/blobs/missing` and uploading missing media blobs or chunks.
    Media,
    /// Delivering spilled `outbox/*.jsonl` batches in chronological order (backfill mode).
    Batches,
    /// Submitting the ingest stream / awaiting server acknowledgement and persisting state.
    Ack,
}

/// Live progress snapshot emitted during incremental sync and disk backfill.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncProgress {
    pub mode: SyncProgressMode,
    pub stage: SyncStage,
    /// Overall monotonic progress fraction within `[0.0, 0.99]`.
    pub fraction: f64,
    pub tracked_tables: u32,
    pub completed_shards: u32,
    pub total_shards: u32,
    pub extracted_records: u64,
    pub completed_media: u32,
    pub total_media: u32,
    pub uploaded_media_bytes: u64,
    pub total_media_bytes: u64,
    pub completed_batches: u32,
    pub total_batches: u32,
}

impl SyncProgress {
    fn new(mode: SyncProgressMode, stage: SyncStage) -> Self {
        Self {
            mode,
            stage,
            fraction: 0.0,
            tracked_tables: 0,
            completed_shards: 0,
            total_shards: 0,
            extracted_records: 0,
            completed_media: 0,
            total_media: 0,
            uploaded_media_bytes: 0,
            total_media_bytes: 0,
            completed_batches: 0,
            total_batches: 0,
        }
    }
}

struct ReporterState {
    snapshot: SyncProgress,
    has_emitted: bool,
    last_emitted_mode: Option<SyncProgressMode>,
    last_emitted_stage: Option<SyncStage>,
    last_emit_at: Option<Instant>,
    backfill_has_media: bool,
}

impl ReporterState {
    fn new() -> Self {
        Self {
            snapshot: SyncProgress::new(SyncProgressMode::Incremental, SyncStage::Cursor),
            has_emitted: false,
            last_emitted_mode: None,
            last_emitted_stage: None,
            last_emit_at: None,
            backfill_has_media: false,
        }
    }
}

struct ReporterInner {
    sink: Arc<dyn Fn(SyncProgress) + Send + Sync>,
    min_interval: Duration,
    state: Mutex<ReporterState>,
}

/// Cloneable, thread-safe progress reporter attached to `HttpSyncTransport` and extraction.
#[derive(Clone)]
pub struct SyncProgressReporter {
    inner: Arc<ReporterInner>,
}

impl fmt::Debug for SyncProgressReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncProgressReporter")
            .field("min_interval", &self.inner.min_interval)
            .finish()
    }
}

impl SyncProgressReporter {
    /// Create a reporter with the default 100 ms same-stage throttle.
    pub fn new(sink: impl Fn(SyncProgress) + Send + Sync + 'static) -> Self {
        Self::with_min_interval(DEFAULT_MIN_EMIT_INTERVAL, sink)
    }

    /// Create a reporter with a custom same-stage throttle interval (pass `Duration::ZERO` in tests).
    pub fn with_min_interval(
        min_interval: Duration,
        sink: impl Fn(SyncProgress) + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(ReporterInner {
                sink: Arc::new(sink),
                min_interval,
                state: Mutex::new(ReporterState::new()),
            }),
        }
    }

    /// Start a disk spool backfill sequence (`cursor -> media -> batches -> ack`).
    pub fn begin_backfill(&self, total_batches: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot = SyncProgress::new(SyncProgressMode::Backfill, SyncStage::Cursor);
            st.snapshot.total_batches = clamp_u32(total_batches);
            st.snapshot.fraction = 0.05;
            st.backfill_has_media = false;
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Start an incremental sync sequence (`cursor -> extract -> media -> ack`).
    pub fn begin_incremental(&self, tracked_tables: usize, total_shards: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot = SyncProgress::new(SyncProgressMode::Incremental, SyncStage::Cursor);
            st.snapshot.tracked_tables = clamp_u32(tracked_tables);
            st.snapshot.total_shards = clamp_u32(total_shards);
            st.snapshot.fraction = 0.05;
            st.backfill_has_media = false;
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Transition incremental sync into shard/DB extraction.
    pub fn begin_extract(&self, total_shards: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.mode = SyncProgressMode::Incremental;
            st.snapshot.stage = SyncStage::Extract;
            st.snapshot.completed_shards = 0;
            st.snapshot.total_shards = clamp_u32(total_shards);
            st.snapshot.fraction = st.snapshot.fraction.max(0.08).min(0.99);
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Record completion of one changed auxiliary DB or message shard during extraction.
    pub fn advance_extract_unit(&self, extracted_records: usize, staged_blobs: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Extract;
            let total = st.snapshot.total_shards.max(1);
            st.snapshot.completed_shards = st.snapshot.completed_shards.saturating_add(1).min(total);
            st.snapshot.extracted_records = extracted_records as u64;
            st.snapshot.total_media = clamp_u32(staged_blobs);
            let ratio = st.snapshot.completed_shards as f64 / total as f64;
            let next = 0.08 + 0.42 * ratio;
            st.snapshot.fraction = next.max(st.snapshot.fraction).min(0.99);
            let is_milestone = st.snapshot.completed_shards >= total;
            self.take_emit_locked(&mut st, is_milestone)
        };
        self.dispatch(payload);
    }

    /// Enter the media stage while querying `/api/sync/blobs/missing`.
    pub fn begin_media_dedup(&self, candidate_blobs: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Media;
            st.snapshot.completed_media = 0;
            st.snapshot.total_media = clamp_u32(candidate_blobs);
            st.snapshot.uploaded_media_bytes = 0;
            st.snapshot.total_media_bytes = 0;
            let base = match st.snapshot.mode {
                SyncProgressMode::Incremental => 0.50,
                SyncProgressMode::Backfill => 0.10,
            };
            st.snapshot.fraction = st.snapshot.fraction.max(base).min(0.99);
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Record exact missing blob count and byte volume returned by `/api/sync/blobs/missing`.
    pub fn set_media_plan(&self, total_media: usize, total_bytes: u64) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Media;
            st.snapshot.completed_media = 0;
            st.snapshot.total_media = clamp_u32(total_media);
            st.snapshot.uploaded_media_bytes = 0;
            st.snapshot.total_media_bytes = total_bytes;
            if st.snapshot.mode == SyncProgressMode::Backfill {
                st.backfill_has_media = total_media > 0;
            }
            let target = if total_media == 0 {
                match st.snapshot.mode {
                    SyncProgressMode::Incremental => 0.90,
                    SyncProgressMode::Backfill => 0.10,
                }
            } else {
                match st.snapshot.mode {
                    SyncProgressMode::Incremental => 0.50,
                    SyncProgressMode::Backfill => 0.10,
                }
            };
            st.snapshot.fraction = st.snapshot.fraction.max(target).min(0.99);
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Add incremental uploaded bytes (e.g., per accepted 8 MiB chunk) during media upload.
    pub fn add_media_bytes(&self, delta_bytes: u64) {
        if delta_bytes == 0 {
            return;
        }
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Media;
            let total_bytes = st.snapshot.total_media_bytes;
            let updated = st.snapshot.uploaded_media_bytes.saturating_add(delta_bytes);
            st.snapshot.uploaded_media_bytes = if total_bytes > 0 {
                updated.min(total_bytes)
            } else {
                updated
            };
            Self::recompute_media_fraction(&mut st);
            self.take_emit_locked(&mut st, false)
        };
        self.dispatch(payload);
    }

    /// Record completion of one uploaded media blob, adding any bytes not yet accounted for.
    pub fn finish_media_item(&self, remaining_bytes: u64) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Media;
            let total = st.snapshot.total_media.max(1);
            st.snapshot.completed_media = st.snapshot.completed_media.saturating_add(1).min(total);
            if remaining_bytes > 0 {
                let total_bytes = st.snapshot.total_media_bytes;
                let updated = st
                    .snapshot
                    .uploaded_media_bytes
                    .saturating_add(remaining_bytes);
                st.snapshot.uploaded_media_bytes = if total_bytes > 0 {
                    updated.min(total_bytes)
                } else {
                    updated
                };
            }
            Self::recompute_media_fraction(&mut st);
            let is_milestone = st.snapshot.completed_media >= total;
            self.take_emit_locked(&mut st, is_milestone)
        };
        self.dispatch(payload);
    }

    /// Enter chronological `outbox/*.jsonl` batch delivery in backfill mode.
    pub fn begin_batches(&self, total_batches: usize) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.mode = SyncProgressMode::Backfill;
            st.snapshot.stage = SyncStage::Batches;
            st.snapshot.completed_batches = 0;
            st.snapshot.total_batches = clamp_u32(total_batches);
            let base = if st.backfill_has_media { 0.55 } else { 0.10 };
            st.snapshot.fraction = st.snapshot.fraction.max(base).min(0.99);
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    /// Record delivery and removal of one disk outbox batch in backfill mode.
    pub fn advance_batch(&self) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.mode = SyncProgressMode::Backfill;
            st.snapshot.stage = SyncStage::Batches;
            let total = st.snapshot.total_batches.max(1);
            st.snapshot.completed_batches =
                st.snapshot.completed_batches.saturating_add(1).min(total);
            let (base, span) = if st.backfill_has_media {
                (0.55, 0.37)
            } else {
                (0.10, 0.82)
            };
            let ratio = st.snapshot.completed_batches as f64 / total as f64;
            let next = base + span * ratio;
            st.snapshot.fraction = next.max(st.snapshot.fraction).min(0.99);
            let is_milestone = st.snapshot.completed_batches >= total;
            self.take_emit_locked(&mut st, is_milestone)
        };
        self.dispatch(payload);
    }

    /// Enter final acknowledgement (`POST /api/sync/ingest-stream` or final backfill cleanup).
    ///
    /// Small missing blobs sent inline inside `ingest-stream` can be credited via
    /// `(inlined_media, inlined_bytes)` so the completed media step matches its checkmark.
    pub fn begin_ack(&self, inlined_media: usize, inlined_bytes: u64) {
        let payload = {
            let mut st = self.lock_state();
            st.snapshot.stage = SyncStage::Ack;
            if inlined_media > 0 {
                let total = st.snapshot.total_media.max(clamp_u32(inlined_media));
                st.snapshot.total_media = total;
                st.snapshot.completed_media = st
                    .snapshot
                    .completed_media
                    .saturating_add(clamp_u32(inlined_media))
                    .min(total);
            }
            if inlined_bytes > 0 {
                let updated = st
                    .snapshot
                    .uploaded_media_bytes
                    .saturating_add(inlined_bytes);
                st.snapshot.uploaded_media_bytes = if st.snapshot.total_media_bytes > 0 {
                    updated.min(st.snapshot.total_media_bytes)
                } else {
                    updated
                };
            }
            let target = match st.snapshot.mode {
                SyncProgressMode::Incremental => 0.92,
                SyncProgressMode::Backfill => 0.96,
            };
            st.snapshot.fraction = st.snapshot.fraction.max(target).min(0.99);
            self.take_emit_locked(&mut st, true)
        };
        self.dispatch(payload);
    }

    fn recompute_media_fraction(st: &mut ReporterState) {
        let ratio = if st.snapshot.total_media_bytes > 0 {
            (st.snapshot.uploaded_media_bytes as f64 / st.snapshot.total_media_bytes as f64)
                .clamp(0.0, 1.0)
        } else if st.snapshot.total_media > 0 {
            (st.snapshot.completed_media as f64 / st.snapshot.total_media as f64).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let (base, span) = match st.snapshot.mode {
            SyncProgressMode::Incremental => (0.50, 0.40),
            SyncProgressMode::Backfill => (0.10, 0.45),
        };
        let next = base + span * ratio;
        st.snapshot.fraction = next.max(st.snapshot.fraction).min(0.99);
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ReporterState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take_emit_locked(&self, st: &mut ReporterState, force: bool) -> Option<SyncProgress> {
        let now = Instant::now();
        let stage_changed = !st.has_emitted
            || st.last_emitted_mode != Some(st.snapshot.mode)
            || st.last_emitted_stage != Some(st.snapshot.stage);
        let interval_elapsed = st
            .last_emit_at
            .is_none_or(|prev| now.duration_since(prev) >= self.inner.min_interval);
        if !(force || stage_changed || interval_elapsed) {
            return None;
        }
        st.has_emitted = true;
        st.last_emitted_mode = Some(st.snapshot.mode);
        st.last_emitted_stage = Some(st.snapshot.stage);
        st.last_emit_at = Some(now);
        Some(st.snapshot.clone())
    }

    fn dispatch(&self, payload: Option<SyncProgress>) {
        if let Some(p) = payload {
            (self.inner.sink)(p);
        }
    }
}

fn clamp_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_reporter(
        min_interval: Duration,
    ) -> (SyncProgressReporter, Arc<Mutex<Vec<SyncProgress>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let reporter = SyncProgressReporter::with_min_interval(min_interval, move |p| {
            events_cb.lock().unwrap().push(p);
        });
        (reporter, events)
    }

    #[test]
    fn incremental_progress_is_monotonic_with_chunked_and_inline_media() {
        let (rep, events) = collect_reporter(Duration::ZERO);
        rep.begin_incremental(46, 3);
        rep.begin_extract(3);
        rep.advance_extract_unit(120, 2);
        rep.advance_extract_unit(340, 4);
        rep.advance_extract_unit(500, 4);
        rep.begin_media_dedup(4);
        // 1 large 24 MiB chunked blob + 2 small 512 KiB inline blobs
        rep.set_media_plan(3, 25 * 1024 * 1024);
        rep.add_media_bytes(8 * 1024 * 1024);
        rep.add_media_bytes(8 * 1024 * 1024);
        rep.add_media_bytes(8 * 1024 * 1024);
        rep.finish_media_item(0);
        rep.begin_ack(2, 1024 * 1024);

        let list = events.lock().unwrap();
        assert_eq!(list.first().unwrap().stage, SyncStage::Cursor);
        assert_eq!(list.first().unwrap().tracked_tables, 46);
        assert_eq!(list.last().unwrap().stage, SyncStage::Ack);
        assert_eq!(list.last().unwrap().completed_media, 3);
        assert_eq!(list.last().unwrap().total_media, 3);
        assert_eq!(list.last().unwrap().uploaded_media_bytes, 25 * 1024 * 1024);

        for pair in list.windows(2) {
            assert!(
                pair[1].fraction >= pair[0].fraction,
                "fraction regressed: {:?} -> {:?}",
                pair[0],
                pair[1]
            );
            assert!(pair[1].fraction <= 0.99);
        }
    }

    #[test]
    fn backfill_progress_handles_media_and_no_media_cleanly() {
        // With media
        let (rep, events) = collect_reporter(Duration::ZERO);
        rep.begin_backfill(2);
        rep.begin_media_dedup(2);
        rep.set_media_plan(2, 2000);
        rep.finish_media_item(1000);
        rep.finish_media_item(1000);
        rep.begin_batches(2);
        rep.advance_batch();
        rep.advance_batch();
        rep.begin_ack(0, 0);

        let list = events.lock().unwrap();
        assert_eq!(
            list.iter().map(|e| e.stage).collect::<Vec<_>>(),
            vec![
                SyncStage::Cursor,
                SyncStage::Media,
                SyncStage::Media,
                SyncStage::Media,
                SyncStage::Media,
                SyncStage::Batches,
                SyncStage::Batches,
                SyncStage::Batches,
                SyncStage::Ack,
            ]
        );
        for pair in list.windows(2) {
            assert!(pair[1].fraction >= pair[0].fraction);
        }
        assert_eq!(list.last().unwrap().completed_batches, 2);
        assert_eq!(list.last().unwrap().total_batches, 2);

        // Without media: batches span smoothly from 0.10 to 0.92
        let (rep2, events2) = collect_reporter(Duration::ZERO);
        rep2.begin_backfill(4);
        rep2.begin_batches(4);
        rep2.advance_batch();
        rep2.advance_batch();
        let list2 = events2.lock().unwrap();
        assert!((list2[2].fraction - 0.305).abs() < 0.01);
        assert!((list2[3].fraction - 0.51).abs() < 0.01);
    }

    #[test]
    fn throttle_coalesces_burst_updates_but_never_drops_transitions_or_milestones() {
        let (rep, events) = collect_reporter(Duration::from_secs(60));
        rep.begin_incremental(10, 5);
        rep.begin_extract(5);
        rep.advance_extract_unit(10, 0);
        rep.advance_extract_unit(20, 0);
        rep.advance_extract_unit(30, 0);
        rep.advance_extract_unit(40, 0);
        rep.advance_extract_unit(50, 0); // completion milestone -> must emit!
        rep.begin_ack(0, 0); // stage transition -> must emit!

        let list = events.lock().unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].stage, SyncStage::Cursor);
        assert_eq!(list[1].stage, SyncStage::Extract);
        assert_eq!(list[1].completed_shards, 0);
        assert_eq!(list[2].stage, SyncStage::Extract);
        assert_eq!(list[2].completed_shards, 5);
        assert_eq!(list[2].extracted_records, 50);
        assert_eq!(list[3].stage, SyncStage::Ack);
    }

    #[test]
    fn backfill_then_incremental_resets_mode_and_fraction() {
        let (rep, events) = collect_reporter(Duration::ZERO);
        rep.begin_backfill(1);
        rep.begin_batches(1);
        rep.advance_batch();
        rep.begin_ack(0, 0);
        rep.begin_incremental(12, 1);
        rep.begin_extract(1);
        rep.advance_extract_unit(5, 0);

        let list = events.lock().unwrap();
        assert_eq!(list[3].mode, SyncProgressMode::Backfill);
        assert_eq!(list[3].fraction, 0.96);
        assert_eq!(list[4].mode, SyncProgressMode::Incremental);
        assert_eq!(list[4].stage, SyncStage::Cursor);
        assert_eq!(list[4].fraction, 0.05);
        assert_eq!(list[6].extracted_records, 5);
    }
}
