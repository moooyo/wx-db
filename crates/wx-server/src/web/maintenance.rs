//! Single-writer in-process maintenance scheduler & owner-authenticated admin endpoints.
//!
//! All heavy I/O (HTTP article/emoticon fetches, parallel SHA-256 verification, AI inference,
//! Tantivy rebuild staging) runs lock-free outside `WriteActor`, while every Phase-3 SQLite/Tantivy
//! commit routes exclusively through `WebState::write_actor` — eliminating `write.lock` contention
//! and persisting job execution history in SQLite `maintenance_jobs`.
//!
//! Scheduled background tasks are configured via environment variables (unset or `0` = disabled):
//! - `WX_DB_AUTO_FETCH_ARTICLES_SECS`
//! - `WX_DB_AUTO_REFILL_ARTICLE_IMAGES_SECS`
//! - `WX_DB_AUTO_FETCH_EMOTICONS_SECS`
//! - `WX_DB_AUTO_VERIFY_SECS`
//! - `WX_DB_AUTO_ENRICH_SECS` (+ `WX_DB_ENRICH_ENDPOINT`)
//!
//! Owner-only (`WX_DB_API_TOKEN`) endpoints under `/api/admin/maintenance/*` support `?async=1`
//! (`202 Accepted`) for reverse-proxy-safe background execution, or synchronous JSON reports when omitted.
use std::sync::atomic::AtomicU64;

use super::*;
use crate::articles::fetch::{ArticleRequestGate, FetchSelection, SCHEDULED_CAPTURE_LIMIT};

const MIN_ARTICLE_CAPTURE_INTERVAL: Duration = Duration::from_secs(60);
const FETCH_ARTICLES_JOB: &str = "fetch-articles";
const REFILL_ARTICLE_IMAGES_JOB: &str = "refill-article-images";
const ENRICH_OCR_JOB: &str = "enrich-ocr";
const ENRICH_TRANSCRIPT_JOB: &str = "enrich-transcript";
const MAX_MANUAL_ARTICLE_QUEUE: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) enum MaintenanceErrorCode {
    ServiceUnreachable,
    SourceBlocked,
    RateLimited,
    Busy,
    Cancelled,
    IoError,
    Internal,
}

impl MaintenanceErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::ServiceUnreachable => "service_unreachable",
            Self::SourceBlocked => "source_blocked",
            Self::RateLimited => "rate_limited",
            Self::Busy => "busy",
            Self::Cancelled => "cancelled",
            Self::IoError => "io_error",
            Self::Internal => "internal",
        }
    }

    fn from_db_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "service_unreachable" => Some(Self::ServiceUnreachable),
            "source_blocked" => Some(Self::SourceBlocked),
            "rate_limited" => Some(Self::RateLimited),
            "busy" => Some(Self::Busy),
            "cancelled" => Some(Self::Cancelled),
            "io_error" => Some(Self::IoError),
            "internal" => Some(Self::Internal),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct JobFailure {
    code: MaintenanceErrorCode,
    message: String,
}

impl JobFailure {
    fn new(code: MaintenanceErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn from_anyhow(err: &anyhow::Error) -> Self {
        Self {
            code: classify_anyhow_error(err),
            message: format!("{err:#}"),
        }
    }

    fn from_anyhow_with_prefix(prefix: &str, err: &anyhow::Error) -> Self {
        Self {
            code: classify_anyhow_error(err),
            message: format!("{prefix}: {err:#}"),
        }
    }
}

fn classify_anyhow_error(err: &anyhow::Error) -> MaintenanceErrorCode {
    for cause in err.chain() {
        if cause.is::<crate::enrich::EnrichUnreachableError>()
            || cause.is::<crate::embed::EmbedUnreachableError>()
        {
            return MaintenanceErrorCode::ServiceUnreachable;
        }
        if let Some(req_err) = cause.downcast_ref::<reqwest::Error>() {
            if req_err.is_connect() || req_err.is_timeout() {
                return MaintenanceErrorCode::ServiceUnreachable;
            }
        }
        if cause.is::<search::RebuildBusyError>() {
            return MaintenanceErrorCode::Busy;
        }
        if cause.is::<tokio::task::JoinError>() {
            return MaintenanceErrorCode::Cancelled;
        }
        if cause.is::<std::io::Error>() {
            return MaintenanceErrorCode::IoError;
        }
    }
    MaintenanceErrorCode::Internal
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct MaintenanceJobProgress {
    pub(super) done: u64,
    pub(super) total: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct MaintenanceJobState {
    pub(super) running: bool,
    pub(super) last_run_ms: Option<i64>,
    pub(super) last_error: Option<String>,
    pub(super) last_error_code: Option<MaintenanceErrorCode>,
    pub(super) run_count: i64,
    pub(super) progress: Option<MaintenanceJobProgress>,
}

/// Lock-free atomic progress meter owned by an active `MaintenanceJobGuard`.
#[derive(Debug, Default)]
pub(super) struct JobProgressHandle {
    done: AtomicU64,
    total: AtomicU64,
    initialized: AtomicBool,
}

impl JobProgressHandle {
    pub(super) fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Release);
        self.done.store(0, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
    }

    pub(super) fn update(&self, done: u64, total: u64) {
        self.total.store(total, Ordering::Release);
        self.done.fetch_max(done.min(total), Ordering::AcqRel);
        self.initialized.store(true, Ordering::Release);
    }

    pub(super) fn inc_done(&self, delta: u64) {
        self.done.fetch_add(delta, Ordering::AcqRel);
    }

    pub(super) fn snapshot(&self) -> Option<MaintenanceJobProgress> {
        if !self.initialized.load(Ordering::Acquire) {
            return None;
        }
        let total = self.total.load(Ordering::Acquire);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Acquire).min(total);
        Some(MaintenanceJobProgress { done, total })
    }
}

#[derive(Default)]
struct JobEntry {
    state: MaintenanceJobState,
    live_progress: Option<Arc<JobProgressHandle>>,
}

pub(super) struct MaintenanceJobGuard {
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
    name: &'static str,
    started_ms: i64,
    progress: Arc<JobProgressHandle>,
    finished: bool,
}

impl MaintenanceJobGuard {
    fn progress(&self) -> Arc<JobProgressHandle> {
        Arc::clone(&self.progress)
    }

    fn complete_in_memory_at(
        &mut self,
        finished_ms: i64,
        failure: Option<&JobFailure>,
    ) {
        let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(self.name.to_string()).or_default();
        entry.state.running = false;
        entry.state.last_run_ms = Some(finished_ms);
        entry.state.last_error = failure.map(|f| f.message.clone());
        entry.state.last_error_code = failure.map(|f| f.code);
        entry.state.run_count = entry.state.run_count.saturating_add(1);
        entry.state.progress = None;
        entry.live_progress = None;
        self.finished = true;
    }

    fn had_prev_error(&self) -> bool {
        let guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(self.name)
            .map(|e| e.state.last_error.is_some() || e.state.last_error_code.is_some())
            .unwrap_or(false)
    }

    fn complete_in_memory(
        &mut self,
        failure: Option<&JobFailure>,
    ) -> (&'static str, i64, i64, bool) {
        let name = self.name;
        let started_ms = self.started_ms;
        let finished_ms = crate::db::now_ms();
        let had_prev_error = self.had_prev_error();
        self.complete_in_memory_at(finished_ms, failure);
        (name, started_ms, finished_ms, had_prev_error)
    }
}

impl Drop for MaintenanceJobGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(self.name.to_string()).or_default();
            entry.state.running = false;
            entry.state.last_run_ms = Some(crate::db::now_ms());
            entry.state.last_error = Some("cancelled or panicked".into());
            entry.state.last_error_code = Some(MaintenanceErrorCode::Cancelled);
            entry.state.progress = None;
            entry.live_progress = None;
        }
    }
}

#[derive(Default)]
pub(super) struct MaintenanceRegistry {
    jobs: Arc<Mutex<HashMap<String, JobEntry>>>,
    article_requests: Arc<ArticleRequestGate>,
    manual_articles: Mutex<std::collections::VecDeque<i64>>,
    manual_article_notify: tokio::sync::Notify,
}

impl MaintenanceRegistry {
    pub(super) fn from_persisted(rows: Vec<crate::db::MaintenanceJobRow>) -> Self {
        let mut map = HashMap::new();
        for r in rows {
            let last_error_code = r
                .last_error_code
                .as_deref()
                .and_then(MaintenanceErrorCode::from_db_str);
            map.insert(
                r.name,
                JobEntry {
                    state: MaintenanceJobState {
                        running: false,
                        last_run_ms: r.last_finished_ms,
                        last_error: r.last_error,
                        last_error_code,
                        run_count: r.run_count,
                        progress: None,
                    },
                    live_progress: None,
                },
            );
        }
        Self {
            jobs: Arc::new(Mutex::new(map)),
            ..Self::default()
        }
    }

    pub(super) fn enqueue_manual_article(&self, article_id: i64) {
        let mut q = self
            .manual_articles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !q.contains(&article_id) && q.len() < MAX_MANUAL_ARTICLE_QUEUE {
            q.push_back(article_id);
        }
        drop(q);
        self.manual_article_notify.notify_one();
    }

    fn pop_manual_article(&self) -> Option<i64> {
        self.manual_articles
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn requeue_manual_article_front(&self, article_id: i64) {
        let mut q = self
            .manual_articles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !q.contains(&article_id) {
            q.push_front(article_id);
        }
    }

    fn try_start(&self, name: &'static str) -> Option<MaintenanceJobGuard> {
        let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(name.to_string()).or_default();
        if entry.state.running {
            return None;
        }
        let progress = Arc::new(JobProgressHandle::default());
        entry.state.running = true;
        entry.state.progress = None;
        entry.live_progress = Some(Arc::clone(&progress));
        Some(MaintenanceJobGuard {
            jobs: Arc::clone(&self.jobs),
            name,
            started_ms: crate::db::now_ms(),
            progress,
            finished: false,
        })
    }

    async fn finish(
        st: &Arc<WebState>,
        mut job_guard: MaintenanceJobGuard,
        persist_to_db: bool,
        failure: Option<JobFailure>,
    ) {
        let name = job_guard.name;
        let started_ms = job_guard.started_ms;
        let finished_ms = crate::db::now_ms();
        let had_prev_error = job_guard.had_prev_error();
        // Persist while `running` is still true so a back-to-back run cannot race SQLite writes
        // and let an older failure overwrite a newer completion.
        if persist_to_db || failure.is_some() || had_prev_error {
            let err_msg = failure.as_ref().map(|f| f.message.clone());
            let err_code = failure.as_ref().map(|f| f.code.as_str());
            let _ = st
                .write_actor
                .run(move |db| {
                    db.record_maintenance_job_finish(
                        name,
                        started_ms,
                        finished_ms,
                        err_msg.as_deref(),
                        err_code,
                    )
                })
                .await;
        }
        job_guard.complete_in_memory_at(finished_ms, failure.as_ref());
    }

    fn snapshot(&self) -> HashMap<String, MaintenanceJobState> {
        let guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|(k, entry)| {
                let mut state = entry.state.clone();
                state.progress = if state.running {
                    entry.live_progress.as_ref().and_then(|p| p.snapshot())
                } else {
                    None
                };
                (k.clone(), state)
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnrichKind {
    Ocr,
    Transcript,
}

impl EnrichKind {
    fn parse(raw: Option<&str>) -> std::result::Result<Self, &'static str> {
        match raw.map(str::trim) {
            Some("ocr") => Ok(Self::Ocr),
            Some("transcript") => Ok(Self::Transcript),
            Some(_) => Err("invalid kind; expected 'ocr' or 'transcript'"),
            None => Err("missing kind; expected 'ocr' or 'transcript'"),
        }
    }

    fn job_name(self) -> &'static str {
        match self {
            Self::Ocr => ENRICH_OCR_JOB,
            Self::Transcript => ENRICH_TRANSCRIPT_JOB,
        }
    }

    fn kind_str(self) -> &'static str {
        match self {
            Self::Ocr => "ocr",
            Self::Transcript => "transcript",
        }
    }

    fn model(self) -> &'static str {
        match self {
            Self::Ocr => "pp-ocr",
            Self::Transcript => "whisper",
        }
    }

    fn concurrency(self) -> usize {
        match self {
            Self::Ocr => 4,
            Self::Transcript => 1,
        }
    }

    fn min_bytes(self) -> u64 {
        match self {
            Self::Ocr => crate::db::DEFAULT_OCR_MIN_BYTES as u64,
            Self::Transcript => 0,
        }
    }
}

#[derive(Deserialize, Default)]
pub(super) struct AdminJobQuery {
    #[serde(default, rename = "async")]
    run_async: Option<String>,
}

impl AdminJobQuery {
    fn is_async(&self) -> bool {
        matches!(
            self.run_async.as_deref().map(str::trim),
            Some("1" | "true" | "yes")
        )
    }
}

#[derive(Deserialize, Default)]
pub(super) struct EnrichAdminQuery {
    #[serde(flatten)]
    job: AdminJobQuery,
    kind: Option<String>,
}

fn env_interval_secs(var: &str) -> Option<Duration> {
    let raw = std::env::var(var).ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

async fn run_verify_job(
    st: &Arc<WebState>,
    progress: &Arc<JobProgressHandle>,
) -> Result<objects::VerifyReport> {
    let root = st.paths.root().to_path_buf();
    let prog = Arc::clone(progress);
    let rep = tokio::task::spawn_blocking(move || {
        objects::verify_blobs_readonly_with_progress(&root, |done, total| {
            prog.update(done, total);
        })
    })
    .await
    .context("verify task panicked")??;
    let rep_commit = rep.clone();
    st.write_actor
        .run(move |db| objects::commit_verify_report(db, &rep_commit))
        .await?;
    st.after_write(false).await;
    Ok(rep)
}

async fn run_rebuild_job(
    st: &Arc<WebState>,
    progress: &Arc<JobProgressHandle>,
) -> Result<search::RebuildReport> {
    let session = st.write_actor.run(|db| search::rebuild_begin(db)).await?;
    let prog = Arc::clone(progress);
    let staged = tokio::task::spawn_blocking(move || {
        session.stage_with_progress(|done, total| prog.update(done, total))
    })
    .await
    .context("rebuild staging task panicked")??;
    let st_w = Arc::clone(st);
    let rep = st
        .write_actor
        .run(move |db| {
            let rep = search::rebuild_finalize_commit(db, staged)?;
            st_w.mark_search_flushed();
            Ok(rep)
        })
        .await?;
    st.after_write(true).await;
    Ok(rep)
}

async fn run_fetch_articles_job(
    st: &Arc<WebState>,
    selection: FetchSelection,
    progress: &Arc<JobProgressHandle>,
) -> Result<crate::articles::fetch::FetchReport> {
    let root = st.paths.root().to_path_buf();
    let policy = crate::articles::fetch::FetchPolicy {
        request_gate: Arc::clone(&st.maintenance.article_requests),
        ..Default::default()
    };
    let wa = st.write_actor.clone();
    let limit = match selection {
        FetchSelection::Pending => 50,
        FetchSelection::ScheduledCapture => SCHEDULED_CAPTURE_LIMIT,
        _ => 1,
    };
    let prog = Arc::clone(progress);
    let rep = crate::articles::fetch::fetch_pending_with_commit_with_progress(
        &root,
        &policy,
        limit,
        selection,
        move |apply| async move { wa.run(apply).await },
        move |done, total| prog.update(done, total),
    )
    .await?;
    if rep.completed > 0 || rep.partial > 0 {
        st.after_write(true).await;
    }
    Ok(rep)
}

async fn run_fetch_emoticons_job(
    st: &Arc<WebState>,
    limit: usize,
    progress: &Arc<JobProgressHandle>,
) -> Result<crate::emoticons::EmoticonFetchReport> {
    let root = st.paths.root().to_path_buf();
    let policy = crate::emoticons::EmoticonFetchPolicy::default();
    let wa = st.write_actor.clone();
    let prog = Arc::clone(progress);
    let rep = crate::emoticons::fetch_pending_with_commit(
        &root,
        &policy,
        limit,
        move |apply| async move { wa.run(apply).await },
        move |done, total| prog.update(done, total),
    )
    .await?;
    if rep.downloaded > 0 {
        st.after_write(false).await;
    }
    Ok(rep)
}

async fn run_enrich_kind_job(
    st: &Arc<WebState>,
    endpoint: &str,
    kind: EnrichKind,
    progress: &Arc<JobProgressHandle>,
) -> Result<crate::enrich::EnrichReport> {
    let root = st.paths.root().to_path_buf();
    let opts = crate::enrich::EnrichOptions {
        kind: kind.kind_str().into(),
        cmd: None,
        endpoint: Some(endpoint.to_string()),
        model: kind.model().into(),
        since: None,
        room: None,
        limit: 200,
        force: false,
        retry_errors: false,
        retry_stale_empty: false,
        min_bytes: kind.min_bytes(),
        concurrency: kind.concurrency(),
        no_index: false,
    };
    let wa = st.write_actor.clone();
    let prog = Arc::clone(progress);
    let committed_any = Arc::new(AtomicBool::new(false));
    let committed_any_cb = Arc::clone(&committed_any);
    let res = crate::enrich::run_enrich_with_commit(
        &root,
        &opts,
        move |apply| {
            let wa = wa.clone();
            let committed = Arc::clone(&committed_any_cb);
            async move {
                let out = wa.run(apply).await?;
                committed.store(true, Ordering::Release);
                Ok(out)
            }
        },
        move |done, total| prog.update(done, total),
    )
    .await;

    match res {
        Ok(rep) => {
            if rep.enriched > 0 || rep.skipped_empty > 0 {
                st.invalidate_enrich_coverage();
                st.after_write(rep.enriched > 0).await;
            }
            Ok(rep)
        }
        Err(e) => {
            if committed_any.load(Ordering::Acquire) {
                st.invalidate_enrich_coverage();
                st.after_write(true).await;
            }
            Err(e)
        }
    }
}

fn report_article_round(
    name: &str,
    report: &crate::articles::fetch::FetchReport,
) -> (bool, Option<JobFailure>) {
    if report.attempted == 0 {
        return (false, None);
    }
    let failure = if report.blocked > 0 && report.source_paused {
        Some(JobFailure::new(
            MaintenanceErrorCode::SourceBlocked,
            "article source returned a verification challenge; review before resuming",
        ))
    } else if report.rate_limited > 0 {
        Some(JobFailure::new(
            MaintenanceErrorCode::RateLimited,
            "article source returned HTTP 429; honoring Retry-After",
        ))
    } else {
        None
    };
    let changed =
        report.completed + report.partial + report.blocked + report.deleted + report.failed > 0;
    if changed || report.rate_limited > 0 || report.budget_exhausted {
        eprintln!(
            "[{name}] attempted={} complete={} partial={} failed={} deleted={} blocked={} rate_limited={} budget_exhausted={} bytes={} elapsed_ms={}",
            report.attempted, report.completed, report.partial, report.failed, report.deleted,
            report.blocked, report.rate_limited, report.budget_exhausted, report.downloaded_bytes, report.elapsed_ms,
        );
    }
    (changed, failure)
}

/// Spawn optional in-process single-writer background maintenance loops when configured via env vars.
pub(super) fn spawn_background_maintenance(
    state: &Arc<WebState>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();

    if let Some(interval) = env_interval_secs("WX_DB_AUTO_FETCH_ARTICLES_SECS") {
        let st = Arc::clone(state);
        let mut shutdown = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            let period = interval.max(MIN_ARTICLE_CAPTURE_INTERVAL);
            let mut next = tokio::time::Instant::now() + period;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let mut scheduled_due = false;
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep_until(next) => { scheduled_due = true; }
                    _ = st.maintenance.manual_article_notify.notified() => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                // Drain owner-queued manual refetches first (works for any article age,
                // including historical articles outside the 30-day scheduled capture window).
                while let Some(article_id) = st.maintenance.pop_manual_article() {
                    if *shutdown.borrow() {
                        break;
                    }
                    if let Some(job_guard) = st.maintenance.try_start(FETCH_ARTICLES_JOB) {
                        let progress = job_guard.progress();
                        let (changed, failure) = match run_fetch_articles_job(
                            &st,
                            FetchSelection::SingleArticle(article_id),
                            &progress,
                        )
                        .await
                        {
                            Ok(rep) => report_article_round("article-manual", &rep),
                            Err(e) => (
                                false,
                                Some(JobFailure::from_anyhow_with_prefix(
                                    "article manual refetch",
                                    &e,
                                )),
                            ),
                        };
                        MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                    } else {
                        st.maintenance.requeue_manual_article_front(article_id);
                        break;
                    }
                }
                if scheduled_due && !*shutdown.borrow() {
                    // Base each round on the actual tick, not on a backlog of missed ticks.
                    next = tokio::time::Instant::now() + period;
                    if let Some(job_guard) = st.maintenance.try_start(FETCH_ARTICLES_JOB) {
                        let progress = job_guard.progress();
                        let (changed, failure) = match run_fetch_articles_job(
                            &st,
                            FetchSelection::ScheduledCapture,
                            &progress,
                        )
                        .await
                        {
                            Ok(rep) => report_article_round("article-capture", &rep),
                            Err(e) => (
                                false,
                                Some(JobFailure::from_anyhow_with_prefix("article capture", &e)),
                            ),
                        };
                        MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                        let now = tokio::time::Instant::now();
                        if next <= now {
                            next = now + period;
                        }
                    }
                }
            }
        }));
    }

    if let Some(interval) = env_interval_secs("WX_DB_AUTO_REFILL_ARTICLE_IMAGES_SECS") {
        let st = Arc::clone(state);
        let mut shutdown = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                if let Some(job_guard) = st.maintenance.try_start(REFILL_ARTICLE_IMAGES_JOB) {
                    let progress = job_guard.progress();
                    let (changed, failure) =
                        match run_fetch_articles_job(&st, FetchSelection::RefillNext, &progress)
                            .await
                        {
                            Ok(rep) => report_article_round("article-refill", &rep),
                            Err(e) => (
                                false,
                                Some(JobFailure::from_anyhow_with_prefix(
                                    "article image refill",
                                    &e,
                                )),
                            ),
                        };
                    MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                }
            }
        }));
    }

    if let Some(interval) = env_interval_secs("WX_DB_AUTO_FETCH_EMOTICONS_SECS") {
        let st = Arc::clone(state);
        let mut shutdown = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tick.tick() => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                if let Some(job_guard) = st.maintenance.try_start("fetch-emoticons") {
                    let progress = job_guard.progress();
                    let (changed, failure) = match run_fetch_emoticons_job(&st, 100, &progress).await
                    {
                        Ok(rep) => (rep.downloaded > 0 || rep.failed > 0, None),
                        Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                    };
                    MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                }
            }
        }));
    }

    if let Some(interval) = env_interval_secs("WX_DB_AUTO_VERIFY_SECS") {
        let st = Arc::clone(state);
        let mut shutdown = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tick.tick() => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                if let Some(job_guard) = st.maintenance.try_start("verify") {
                    let progress = job_guard.progress();
                    let failure = run_verify_job(&st, &progress)
                        .await
                        .err()
                        .map(|e| JobFailure::from_anyhow(&e));
                    MaintenanceRegistry::finish(&st, job_guard, true, failure).await;
                }
            }
        }));
    }

    if let (Some(interval), Ok(endpoint)) = (
        env_interval_secs("WX_DB_AUTO_ENRICH_SECS"),
        std::env::var("WX_DB_ENRICH_ENDPOINT"),
    ) {
        let endpoint = endpoint.trim().to_string();
        if !endpoint.is_empty() {
            let st = Arc::clone(state);
            let mut shutdown = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(interval);
                tick.tick().await;
                loop {
                    if *shutdown.borrow() {
                        break;
                    }
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tick.tick() => {}
                    }
                    if *shutdown.borrow() {
                        break;
                    }
                    for kind in [EnrichKind::Ocr, EnrichKind::Transcript] {
                        if *shutdown.borrow() {
                            break;
                        }
                        if let Some(job_guard) = st.maintenance.try_start(kind.job_name()) {
                            let progress = job_guard.progress();
                            let (changed, failure) =
                                match run_enrich_kind_job(&st, &endpoint, kind, &progress).await {
                                    Ok(rep) => (
                                        rep.enriched > 0
                                            || rep.skipped_empty > 0
                                            || rep.failed > 0,
                                        None,
                                    ),
                                    Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                                };
                            MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                        }
                    }
                }
            }));
        }
    }

    if let (Some(interval), Some(embed_cfg)) = (
        env_interval_secs("WX_DB_AUTO_EMBED_SECS"),
        state.embed_client.as_ref().map(|c| c.config().clone()),
    ) {
        let st = Arc::clone(state);
        let mut shutdown = shutdown_rx;
        let tick_limit = std::env::var("WX_DB_AUTO_EMBED_LIMIT")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(2048);
        handles.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tick.tick() => {}
                }
                if *shutdown.borrow() {
                    break;
                }
                if let Some(job_guard) = st.maintenance.try_start("embed") {
                    let mut opts = crate::embed::EmbedRunOptions::new(embed_cfg.clone());
                    opts.limit = tick_limit;
                    let progress = job_guard.progress();
                    let (changed, failure) = match crate::embed::run_embed_incremental_with_progress(
                        st.paths.root(),
                        &opts,
                        |done, total| progress.update(done, total),
                    )
                    .await
                    {
                        Ok(rep) => {
                            if rep.embedded_chunks > 0 {
                                let st_r = Arc::clone(&st);
                                let _ = tokio::task::spawn_blocking(move || {
                                    st_r.force_refresh_vectors();
                                })
                                .await;
                            }
                            (rep.embedded_chunks > 0, None)
                        }
                        Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                    };
                    MaintenanceRegistry::finish(&st, job_guard, changed, failure).await;
                }
            }
        }));
    }

    handles
}

pub(super) async fn api_admin_maintenance_status(State(st): State<Arc<WebState>>) -> Response {
    Json(serde_json::json!({
        "jobs": st.maintenance.snapshot(),
    }))
    .into_response()
}

struct SnapshotStreamGuard {
    handle: Option<crate::db::SnapshotStreamHandle>,
    job_guard: Option<MaintenanceJobGuard>,
    st: Arc<WebState>,
    stream_err: Option<JobFailure>,
}

impl Drop for SnapshotStreamGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // Closing the SQLite WAL pin connection or unlinking a multi-GB fallback snapshot
            // file must never block a Tokio async worker thread.
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || drop(handle));
            } else {
                std::thread::spawn(move || drop(handle));
            }
        }
        if let Some(mut job_guard) = self.job_guard.take() {
            let failure = self.stream_err.take().unwrap_or_else(|| {
                JobFailure::new(
                    MaintenanceErrorCode::Cancelled,
                    "snapshot stream aborted by client",
                )
            });
            let (name, started_ms, finished_ms, _) = job_guard.complete_in_memory(Some(&failure));
            let st = Arc::clone(&self.st);
            let err_msg = failure.message;
            let err_code = failure.code.as_str();
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = st
                        .write_actor
                        .run(move |db| {
                            db.record_maintenance_job_finish(
                                name,
                                started_ms,
                                finished_ms,
                                Some(err_msg.as_str()),
                                Some(err_code),
                            )
                        })
                        .await;
                });
            }
        }
    }
}

/// Stream a consistent snapshot of `archive.db` directly over HTTP without conflicting with the
/// daemon's `WriteActor` lock. Sets `X-Wx-Db-Corrupt-Blobs` (comma-separated SHA-256 hex list) so
/// backup scripts such as `ops/backup-restic.sh` can atomically populate their exclude list.
pub(super) async fn api_admin_snapshot(State(st): State<Arc<WebState>>) -> Response {
    let Some(job_guard) = st.maintenance.try_start("snapshot") else {
        return (StatusCode::CONFLICT, "snapshot already running").into_response();
    };
    let handle = match st
        .write_actor
        .run(|db| db.prepare_snapshot_stream())
        .await
    {
        Ok(h) => h,
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            return err_resp(e);
        }
    };

    let total_bytes = handle.bytes;
    let corrupt_header = handle
        .corrupt_blobs
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join(",");
    let file = match tokio::fs::File::open(&handle.path).await {
        Ok(f) => f,
        Err(e) => {
            let _ = tokio::task::spawn_blocking(move || drop(handle)).await;
            let err = anyhow::Error::from(e);
            MaintenanceRegistry::finish(
                &st,
                job_guard,
                false,
                Some(JobFailure::from_anyhow(&err)),
            )
            .await;
            return err_resp(err);
        }
    };

    let progress = job_guard.progress();
    progress.set_total(total_bytes);

    // Keep `handle` (WAL read pin or temp-file cleanup guard) and `job_guard` alive until the
    // stream finishes or drops, always releasing `handle` on a blocking thread.
    let guard = SnapshotStreamGuard {
        handle: Some(handle),
        job_guard: Some(job_guard),
        st: Arc::clone(&st),
        stream_err: None,
    };
    let stream = futures_util::stream::unfold(
        (file, guard, progress, vec![0u8; 256 * 1024]),
        |(mut f, mut g, progress, mut buf)| async move {
            use tokio::io::AsyncReadExt;
            match f.read(&mut buf).await {
                Ok(0) => {
                    drop(f);
                    if let Some(handle) = g.handle.take() {
                        let _ = tokio::task::spawn_blocking(move || drop(handle)).await;
                    }
                    if let Some(job_guard) = g.job_guard.take() {
                        MaintenanceRegistry::finish(&g.st, job_guard, true, None).await;
                    }
                    None
                }
                Ok(n) => {
                    progress.inc_done(n as u64);
                    Some((
                        Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::copy_from_slice(
                            &buf[..n],
                        )),
                        (f, g, progress, buf),
                    ))
                }
                Err(e) => {
                    g.stream_err = Some(JobFailure::new(
                        MaintenanceErrorCode::IoError,
                        format!("snapshot read error: {e}"),
                    ));
                    Some((Err(e), (f, g, progress, buf)))
                }
            }
        },
    );

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/vnd.sqlite3")
        .header(header::CONTENT_LENGTH, total_bytes.to_string())
        .header(header::CACHE_CONTROL, "no-store");
    if !corrupt_header.is_empty() {
        resp = resp.header("x-wx-db-corrupt-blobs", corrupt_header);
    }
    resp.body(Body::from_stream(stream))
        .unwrap_or_else(|e| err_resp(anyhow::Error::from(e)))
}

pub(super) async fn api_admin_flush_index(State(st): State<Arc<WebState>>) -> Response {
    let Some(job_guard) = st.maintenance.try_start("flush-index") else {
        return (StatusCode::CONFLICT, "flush-index already running").into_response();
    };
    let st_w = Arc::clone(&st);
    let progress = job_guard.progress();
    let res = st
        .write_actor
        .run(move |db| {
            let indexed =
                search::sync_dirty_with_progress(db, |done, total| progress.update(done, total))?;
            st_w.mark_search_flushed();
            let merged_segments = search::compact_message_index(db)?;
            Ok((indexed, merged_segments))
        })
        .await;
    match res {
        Ok((indexed, merged_segments)) => {
            let changed = indexed > 0 || merged_segments > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            if changed {
                st.after_write(true).await;
            }
            Json(serde_json::json!({
                "indexed_dirty": indexed,
                "merged_segments": merged_segments,
            }))
            .into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_verify(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<AdminJobQuery>,
) -> Response {
    let Some(job_guard) = st.maintenance.try_start("verify") else {
        return (StatusCode::CONFLICT, "verify already running").into_response();
    };
    if q.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let failure = run_verify_job(&st_bg, &progress)
                .await
                .err()
                .map(|e| JobFailure::from_anyhow(&e));
            MaintenanceRegistry::finish(&st_bg, job_guard, true, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "verify" })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_verify_job(&st, &progress).await {
        Ok(rep) => {
            MaintenanceRegistry::finish(&st, job_guard, true, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, true, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_rebuild(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<AdminJobQuery>,
) -> Response {
    let Some(job_guard) = st.maintenance.try_start("rebuild") else {
        return (StatusCode::CONFLICT, "rebuild already running").into_response();
    };
    if q.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let failure = run_rebuild_job(&st_bg, &progress)
                .await
                .err()
                .map(|e| JobFailure::from_anyhow(&e));
            MaintenanceRegistry::finish(&st_bg, job_guard, true, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "rebuild" })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_rebuild_job(&st, &progress).await {
        Ok(rep) => {
            MaintenanceRegistry::finish(&st, job_guard, true, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, true, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct FetchArticlesQuery {
    #[serde(flatten)]
    job: AdminJobQuery,
    partial_id: Option<String>,
    article_id: Option<String>,
}

pub(super) async fn api_admin_fetch_articles(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<FetchArticlesQuery>,
) -> Response {
    if q.partial_id.is_some() && q.article_id.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            "cannot specify both partial_id and article_id",
        )
            .into_response();
    }
    let (selection, job_name) = if let Some(raw) = q.partial_id.as_deref() {
        match raw.parse::<i64>() {
            Ok(id) => (FetchSelection::RefillArticle(id), REFILL_ARTICLE_IMAGES_JOB),
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid partial_id").into_response(),
        }
    } else if let Some(raw) = q.article_id.as_deref() {
        match raw.parse::<i64>() {
            Ok(id) => (FetchSelection::SingleArticle(id), FETCH_ARTICLES_JOB),
            Err(_) => return (StatusCode::BAD_REQUEST, "invalid article_id").into_response(),
        }
    } else {
        (FetchSelection::Pending, FETCH_ARTICLES_JOB)
    };
    let Some(job_guard) = st.maintenance.try_start(job_name) else {
        return (StatusCode::CONFLICT, format!("{job_name} already running")).into_response();
    };
    if q.job.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) =
                match run_fetch_articles_job(&st_bg, selection, &progress).await {
                    Ok(rep) => {
                        let (changed, failure) = report_article_round(job_name, &rep);
                        (changed || rep.attempted > 0, failure)
                    }
                    Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": job_name })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_fetch_articles_job(&st, selection, &progress).await {
        Ok(rep) => {
            let (changed, failure) = report_article_round(job_name, &rep);
            MaintenanceRegistry::finish(&st, job_guard, changed || rep.attempted > 0, failure)
                .await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_fetch_emoticons(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<AdminJobQuery>,
) -> Response {
    let Some(job_guard) = st.maintenance.try_start("fetch-emoticons") else {
        return (StatusCode::CONFLICT, "fetch-emoticons already running").into_response();
    };
    if q.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) = match run_fetch_emoticons_job(&st_bg, 100, &progress).await {
                Ok(rep) => (rep.downloaded > 0 || rep.failed > 0, None),
                Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "fetch-emoticons" })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_fetch_emoticons_job(&st, 100, &progress).await {
        Ok(rep) => {
            let changed = rep.downloaded > 0 || rep.failed > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_enrich(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<EnrichAdminQuery>,
) -> Response {
    let kind = match EnrichKind::parse(q.kind.as_deref()) {
        Ok(k) => k,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    let endpoint = std::env::var("WX_DB_ENRICH_ENDPOINT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(endpoint) = endpoint else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "WX_DB_ENRICH_ENDPOINT is not configured",
        )
            .into_response();
    };
    let job_name = kind.job_name();
    let Some(job_guard) = st.maintenance.try_start(job_name) else {
        return (StatusCode::CONFLICT, format!("{job_name} already running")).into_response();
    };
    if q.job.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) =
                match run_enrich_kind_job(&st_bg, &endpoint, kind, &progress).await {
                    Ok(rep) => (
                        rep.enriched > 0 || rep.skipped_empty > 0 || rep.failed > 0,
                        None,
                    ),
                    Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": job_name })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_enrich_kind_job(&st, &endpoint, kind, &progress).await {
        Ok(rep) => {
            let changed = rep.enriched > 0 || rep.skipped_empty > 0 || rep.failed > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct EmbedAdminQuery {
    #[serde(flatten)]
    job: AdminJobQuery,
    limit: Option<usize>,
    scope: Option<String>,
    rebuild: Option<String>,
}

pub(super) async fn api_admin_embed(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<EmbedAdminQuery>,
) -> Response {
    let Some(embed_cfg) = st.embed_client.as_ref().map(|c| c.config().clone()) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "WX_DB_EMBED_ENDPOINT is not configured",
        )
            .into_response();
    };
    let Some(job_guard) = st.maintenance.try_start("embed") else {
        return (StatusCode::CONFLICT, "embed already running").into_response();
    };
    let mut opts = crate::embed::EmbedRunOptions::new(embed_cfg);
    opts.limit = q.limit.unwrap_or(0);
    opts.scope = crate::vector::chunker::EmbedScope::parse(q.scope.as_deref());
    opts.rebuild = parse_bool_param(q.rebuild.as_deref(), false);

    if q.job.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) = match crate::embed::run_embed_incremental_with_progress(
                st_bg.paths.root(),
                &opts,
                |done, total| progress.update(done, total),
            )
            .await
            {
                Ok(rep) => {
                    let st_r = Arc::clone(&st_bg);
                    let _ =
                        tokio::task::spawn_blocking(move || st_r.force_refresh_vectors()).await;
                    (rep.embedded_chunks > 0 || opts.rebuild, None)
                }
                Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "embed" })),
        )
            .into_response();
    }

    let progress = job_guard.progress();
    match crate::embed::run_embed_incremental_with_progress(
        st.paths.root(),
        &opts,
        |done, total| progress.update(done, total),
    )
    .await
    {
        Ok(rep) => {
            let st_r = Arc::clone(&st);
            let _ = tokio::task::spawn_blocking(move || st_r.force_refresh_vectors()).await;
            MaintenanceRegistry::finish(
                &st,
                job_guard,
                rep.embedded_chunks > 0 || opts.rebuild,
                None,
            )
            .await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CompactArticleBlobsQuery {
    #[serde(flatten)]
    job: AdminJobQuery,
    html: Option<String>,
    images: Option<String>,
    limit: Option<usize>,
    dry_run: Option<String>,
}

fn parse_bool_param(v: Option<&str>, default: bool) -> bool {
    match v.map(str::trim) {
        Some("0" | "false" | "FALSE" | "no") => false,
        Some("1" | "true" | "TRUE" | "yes") => true,
        _ => default,
    }
}

async fn run_compact_article_blobs_job(
    st: &Arc<WebState>,
    opts: crate::articles::compact::CompactOptions,
    progress: &Arc<JobProgressHandle>,
) -> Result<crate::articles::compact::CompactReport> {
    let root = st.paths.root().to_path_buf();
    let wa = st.write_actor.clone();
    let prog = Arc::clone(progress);
    let rep = crate::articles::compact::compact_article_blobs_with_commit(
        &root,
        opts,
        move |apply| {
            let wa = wa.clone();
            async move { wa.run(apply).await }
        },
        move |done, total| prog.update(done, total),
    )
    .await?;
    eprintln!(
        "[article-compact] html={}/{} images={}/{} skipped={} removed={} saved_bytes={} dry_run={}",
        rep.compacted_html,
        rep.scanned_html,
        rep.compacted_images,
        rep.scanned_images,
        rep.skipped,
        rep.blobs_removed,
        rep.bytes_saved,
        rep.dry_run
    );
    if !rep.dry_run && (rep.compacted_html > 0 || rep.compacted_images > 0) {
        st.after_write(false).await;
    }
    Ok(rep)
}

pub(super) async fn api_admin_compact_article_blobs(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<CompactArticleBlobsQuery>,
) -> Response {
    let opts = crate::articles::compact::CompactOptions {
        compact_html: parse_bool_param(q.html.as_deref(), true),
        compact_images: parse_bool_param(q.images.as_deref(), true),
        limit: q.limit.unwrap_or(0),
        dry_run: parse_bool_param(q.dry_run.as_deref(), false),
    };
    let Some(job_guard) = st.maintenance.try_start("compact-article-blobs") else {
        return (
            StatusCode::CONFLICT,
            "compact-article-blobs already running",
        )
            .into_response();
    };
    if q.job.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) =
                match run_compact_article_blobs_job(&st_bg, opts, &progress).await {
                    Ok(rep) => (
                        !rep.dry_run && (rep.compacted_html > 0 || rep.compacted_images > 0),
                        None,
                    ),
                    Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "compact-article-blobs" })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_compact_article_blobs_job(&st, opts, &progress).await {
        Ok(rep) => {
            let changed = !rep.dry_run && (rep.compacted_html > 0 || rep.compacted_images > 0);
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

async fn run_repair_image_originals_job(
    st: &Arc<WebState>,
) -> Result<(crate::db::ImageReuseReport, usize)> {
    let st_w = Arc::clone(st);
    let (rep, indexed) = st
        .write_actor
        .run(move |db| {
            let rep = db.repair_reusable_image_originals()?;
            let indexed = if rep.messages_dirtied > 0 {
                let n = search::sync_dirty(db)?;
                st_w.mark_search_flushed();
                n
            } else {
                0
            };
            Ok((rep, indexed))
        })
        .await?;
    let changed = rep.thumbs_upgraded > 0 || rep.hd_upgraded > 0;
    if changed {
        st.after_write(indexed > 0).await;
    }
    Ok((rep, indexed))
}

pub(super) async fn api_admin_repair_image_originals(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<AdminJobQuery>,
) -> Response {
    let Some(job_guard) = st.maintenance.try_start("repair-image-originals") else {
        return (
            StatusCode::CONFLICT,
            "repair-image-originals already running",
        )
            .into_response();
    };
    if q.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let (changed, failure) = match run_repair_image_originals_job(&st_bg).await {
                Ok((rep, _)) => (rep.thumbs_upgraded > 0 || rep.hd_upgraded > 0, None),
                Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "repair-image-originals" })),
        )
            .into_response();
    }
    match run_repair_image_originals_job(&st).await {
        Ok((rep, indexed)) => {
            let changed = rep.thumbs_upgraded > 0 || rep.hd_upgraded > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(serde_json::json!({
                "thumbs_upgraded": rep.thumbs_upgraded,
                "hd_upgraded": rep.hd_upgraded,
                "messages_dirtied": rep.messages_dirtied,
                "indexed_dirty": indexed,
            }))
            .into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

#[derive(Deserialize)]
pub(super) struct PruneOrphanBlobsQuery {
    #[serde(flatten)]
    job: AdminJobQuery,
    min_age_secs: Option<u64>,
    limit: Option<usize>,
    dry_run: Option<String>,
}

async fn run_prune_orphan_blobs_job(
    st: &Arc<WebState>,
    opts: crate::db::PruneOrphanBlobsOptions,
    progress: &Arc<JobProgressHandle>,
) -> Result<crate::db::PruneOrphanBlobsReport> {
    // Phase 1: lock-free candidate discovery on a read-only pool connection.
    let read_db = st.read_db().await?;
    let (candidates, skipped_recent) = tokio::task::spawn_blocking(move || {
        read_db.find_orphan_blob_candidates(opts.min_age_secs, opts.limit)
    })
    .await
    .context("orphan blob discovery task panicked")??;

    let candidate_count = candidates.len();
    progress.set_total(candidate_count as u64);
    let candidate_bytes: u64 = candidates.iter().map(|(_, b)| *b).sum();
    if opts.dry_run || candidates.is_empty() {
        if candidate_count > 0 {
            progress.update(candidate_count as u64, candidate_count as u64);
        }
        return Ok(crate::db::PruneOrphanBlobsReport {
            candidates: candidate_count,
            candidate_bytes,
            removed_blobs: 0,
            removed_files: 0,
            bytes_reclaimed: 0,
            skipped_recent,
            dry_run: opts.dry_run,
        });
    }

    // Phase 2: re-verify zero references under WriteActor, commit DB deletes, and unlink files.
    let min_age_secs = opts.min_age_secs;
    let (removed_blobs, removed_files, bytes_reclaimed) = st
        .write_actor
        .run(move |db| db.delete_orphan_blob_candidates(&candidates, min_age_secs))
        .await?;
    progress.update(candidate_count as u64, candidate_count as u64);
    if removed_blobs > 0 {
        st.after_write(false).await;
    }
    Ok(crate::db::PruneOrphanBlobsReport {
        candidates: candidate_count,
        candidate_bytes,
        removed_blobs,
        removed_files,
        bytes_reclaimed,
        skipped_recent,
        dry_run: false,
    })
}

pub(super) async fn api_admin_prune_orphan_blobs(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<PruneOrphanBlobsQuery>,
) -> Response {
    let opts = crate::db::PruneOrphanBlobsOptions {
        min_age_secs: q.min_age_secs.unwrap_or(86_400),
        limit: q.limit.unwrap_or(0),
        dry_run: parse_bool_param(q.dry_run.as_deref(), false),
    };
    let Some(job_guard) = st.maintenance.try_start("prune-orphan-blobs") else {
        return (StatusCode::CONFLICT, "prune-orphan-blobs already running").into_response();
    };
    if q.job.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let progress = job_guard.progress();
            let (changed, failure) =
                match run_prune_orphan_blobs_job(&st_bg, opts, &progress).await {
                    Ok(rep) => (!rep.dry_run && rep.removed_blobs > 0, None),
                    Err(e) => (false, Some(JobFailure::from_anyhow(&e))),
                };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, failure).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "prune-orphan-blobs" })),
        )
            .into_response();
    }
    let progress = job_guard.progress();
    match run_prune_orphan_blobs_job(&st, opts, &progress).await {
        Ok(rep) => {
            let changed = !rep.dry_run && rep.removed_blobs > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(JobFailure::from_anyhow(&e)))
                .await;
            err_resp(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_and_image_refill_use_independent_job_locks() {
        let registry = MaintenanceRegistry::default();
        let _capture = registry
            .try_start(FETCH_ARTICLES_JOB)
            .expect("capture lock");
        assert!(registry.try_start(FETCH_ARTICLES_JOB).is_none());
        let _refill = registry
            .try_start(REFILL_ARTICLE_IMAGES_JOB)
            .expect("refill lock");
        assert!(registry.try_start(REFILL_ARTICLE_IMAGES_JOB).is_none());
    }

    #[test]
    fn enrich_ocr_and_transcript_use_independent_job_locks_and_strict_parsing() {
        assert_eq!(EnrichKind::parse(Some("ocr")), Ok(EnrichKind::Ocr));
        assert_eq!(
            EnrichKind::parse(Some(" transcript ")),
            Ok(EnrichKind::Transcript)
        );
        assert!(EnrichKind::parse(None).is_err());
        assert!(EnrichKind::parse(Some("all")).is_err());
        assert!(EnrichKind::parse(Some("")).is_err());

        let registry = MaintenanceRegistry::default();
        let _ocr = registry.try_start(ENRICH_OCR_JOB).expect("ocr lock");
        assert!(registry.try_start(ENRICH_OCR_JOB).is_none());
        let _tx = registry
            .try_start(ENRICH_TRANSCRIPT_JOB)
            .expect("transcript lock");
        assert!(registry.try_start(ENRICH_TRANSCRIPT_JOB).is_none());
    }

    #[test]
    fn live_progress_is_monotonic_clamped_and_cleared_on_finish_or_drop() {
        let registry = MaintenanceRegistry::default();
        let mut guard = registry.try_start("verify").expect("start verify");
        let progress = guard.progress();

        // Uninitialized and zero-total jobs report indeterminate (`None`) progress.
        assert!(registry.snapshot()["verify"].progress.is_none());
        progress.update(0, 0);
        assert!(registry.snapshot()["verify"].progress.is_none());

        progress.update(3, 10);
        assert_eq!(
            registry.snapshot()["verify"].progress,
            Some(MaintenanceJobProgress { done: 3, total: 10 })
        );
        // Out-of-order lower value must not regress; values above total clamp to total.
        progress.update(1, 10);
        assert_eq!(
            registry.snapshot()["verify"].progress,
            Some(MaintenanceJobProgress { done: 3, total: 10 })
        );
        progress.update(25, 10);
        assert_eq!(
            registry.snapshot()["verify"].progress,
            Some(MaintenanceJobProgress {
                done: 10,
                total: 10
            })
        );

        let (_, _, _, had_prev_err) = guard.complete_in_memory(None);
        assert!(!had_prev_err);
        let after = &registry.snapshot()["verify"];
        assert!(!after.running);
        assert!(after.progress.is_none());
    }

    #[test]
    fn dropping_guard_without_finish_releases_lock_and_records_error() {
        let registry = MaintenanceRegistry::default();
        {
            let guard = registry.try_start("verify").expect("first start");
            guard.progress().set_total(10);
            guard.progress().inc_done(4);
            assert_eq!(
                registry.snapshot()["verify"].progress,
                Some(MaintenanceJobProgress { done: 4, total: 10 })
            );
            assert!(registry.try_start("verify").is_none());
            drop(guard);
        }
        let snap = registry.snapshot();
        let state = snap.get("verify").expect("job state present");
        assert!(!state.running);
        assert!(state.last_run_ms.is_some());
        assert_eq!(state.last_error.as_deref(), Some("cancelled or panicked"));
        assert_eq!(state.last_error_code, Some(MaintenanceErrorCode::Cancelled));
        assert!(state.progress.is_none());
        let _restarted = registry.try_start("verify").expect("restart after drop");
    }

    #[test]
    fn error_codes_classify_typed_errors_and_roundtrip_db_strings() {
        for code in [
            MaintenanceErrorCode::ServiceUnreachable,
            MaintenanceErrorCode::SourceBlocked,
            MaintenanceErrorCode::RateLimited,
            MaintenanceErrorCode::Busy,
            MaintenanceErrorCode::Cancelled,
            MaintenanceErrorCode::IoError,
            MaintenanceErrorCode::Internal,
        ] {
            assert_eq!(MaintenanceErrorCode::from_db_str(code.as_str()), Some(code));
        }
        assert_eq!(MaintenanceErrorCode::from_db_str("unknown_code"), None);

        let enrich_err = anyhow::Error::new(crate::enrich::EnrichUnreachableError("down".into()));
        assert_eq!(
            classify_anyhow_error(&enrich_err),
            MaintenanceErrorCode::ServiceUnreachable
        );

        let embed_err = anyhow::Error::new(crate::embed::EmbedUnreachableError("503".into()));
        assert_eq!(
            classify_anyhow_error(&embed_err),
            MaintenanceErrorCode::ServiceUnreachable
        );

        let busy_err = anyhow::Error::new(search::RebuildBusyError);
        assert_eq!(classify_anyhow_error(&busy_err), MaintenanceErrorCode::Busy);

        let io_err = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        assert_eq!(
            classify_anyhow_error(&io_err),
            MaintenanceErrorCode::IoError
        );

        let generic_err = anyhow::anyhow!("unexpected state");
        assert_eq!(
            classify_anyhow_error(&generic_err),
            MaintenanceErrorCode::Internal
        );

        let registry = MaintenanceRegistry::from_persisted(vec![crate::db::MaintenanceJobRow {
            name: ENRICH_OCR_JOB.into(),
            last_started_ms: Some(100),
            last_finished_ms: Some(200),
            last_error: Some("connection refused".into()),
            last_error_code: Some("service_unreachable".into()),
            run_count: 2,
        }]);
        let restored = &registry.snapshot()[ENRICH_OCR_JOB];
        assert_eq!(
            restored.last_error_code,
            Some(MaintenanceErrorCode::ServiceUnreachable)
        );
        assert!(restored.progress.is_none());

        // Completing cleanly after a persisted error reports `had_prev_error == true`.
        let mut guard = registry.try_start(ENRICH_OCR_JOB).expect("restart");
        let (_, _, _, had_prev_err) = guard.complete_in_memory(None);
        assert!(had_prev_err);
        let cleared = &registry.snapshot()[ENRICH_OCR_JOB];
        assert!(cleared.last_error.is_none());
        assert!(cleared.last_error_code.is_none());
    }
}
