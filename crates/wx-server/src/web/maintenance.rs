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
use super::*;
use crate::articles::fetch::{ArticleRequestGate, FetchSelection, SCHEDULED_CAPTURE_LIMIT};

const MIN_ARTICLE_CAPTURE_INTERVAL: Duration = Duration::from_secs(60);
const FETCH_ARTICLES_JOB: &str = "fetch-articles";
const REFILL_ARTICLE_IMAGES_JOB: &str = "refill-article-images";
const MAX_MANUAL_ARTICLE_QUEUE: usize = 128;

#[derive(Debug, Clone, Default, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub(super) struct MaintenanceJobState {
    pub(super) running: bool,
    pub(super) last_run_ms: Option<i64>,
    pub(super) last_error: Option<String>,
    pub(super) run_count: i64,
}

pub(super) struct MaintenanceJobGuard {
    jobs: Arc<Mutex<HashMap<String, MaintenanceJobState>>>,
    name: &'static str,
    started_ms: i64,
    finished: bool,
}

impl MaintenanceJobGuard {
    fn complete_in_memory(&mut self, err: Option<&str>) -> (&'static str, i64, i64) {
        let name = self.name;
        let started_ms = self.started_ms;
        let finished_ms = crate::db::now_ms();
        {
            let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(name.to_string()).or_default();
            entry.running = false;
            entry.last_run_ms = Some(finished_ms);
            entry.last_error = err.map(str::to_string);
            entry.run_count = entry.run_count.saturating_add(1);
        }
        self.finished = true;
        (name, started_ms, finished_ms)
    }
}

impl Drop for MaintenanceJobGuard {
    fn drop(&mut self) {
        if !self.finished {
            let mut guard = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(self.name.to_string()).or_default();
            entry.running = false;
            entry.last_run_ms = Some(crate::db::now_ms());
            entry.last_error = Some("cancelled or panicked".into());
        }
    }
}

#[derive(Default)]
pub(super) struct MaintenanceRegistry {
    jobs: Arc<Mutex<HashMap<String, MaintenanceJobState>>>,
    article_requests: Arc<ArticleRequestGate>,
    manual_articles: Mutex<std::collections::VecDeque<i64>>,
    manual_article_notify: tokio::sync::Notify,
}

impl MaintenanceRegistry {
    pub(super) fn from_persisted(rows: Vec<crate::db::MaintenanceJobRow>) -> Self {
        let mut map = HashMap::new();
        for r in rows {
            map.insert(
                r.name,
                MaintenanceJobState {
                    running: false,
                    last_run_ms: r.last_finished_ms,
                    last_error: r.last_error,
                    run_count: r.run_count,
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
        if entry.running {
            return None;
        }
        entry.running = true;
        Some(MaintenanceJobGuard {
            jobs: Arc::clone(&self.jobs),
            name,
            started_ms: crate::db::now_ms(),
            finished: false,
        })
    }

    async fn finish(
        st: &Arc<WebState>,
        mut job_guard: MaintenanceJobGuard,
        persist_to_db: bool,
        err: Option<String>,
    ) {
        let (name, started_ms, finished_ms) = job_guard.complete_in_memory(err.as_deref());
        // Avoid idle SQLite write amplification on periodic ticks that had 0 work and 0 errors.
        if persist_to_db || err.is_some() {
            let _ = st
                .write_actor
                .run(move |db| {
                    db.record_maintenance_job_finish(name, started_ms, finished_ms, err.as_deref())
                })
                .await;
        }
    }

    fn snapshot(&self) -> HashMap<String, MaintenanceJobState> {
        self.jobs.lock().unwrap_or_else(|e| e.into_inner()).clone()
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

fn env_interval_secs(var: &str) -> Option<Duration> {
    let raw = std::env::var(var).ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

async fn run_verify_job(st: &Arc<WebState>) -> Result<objects::VerifyReport> {
    let root = st.paths.root().to_path_buf();
    let rep = tokio::task::spawn_blocking(move || objects::verify_blobs_readonly(&root))
        .await
        .map_err(|e| anyhow::anyhow!("verify task panicked: {e}"))??;
    let rep_commit = rep.clone();
    st.write_actor
        .run(move |db| objects::commit_verify_report(db, &rep_commit))
        .await?;
    st.after_write(false).await;
    Ok(rep)
}

async fn run_rebuild_job(st: &Arc<WebState>) -> Result<search::RebuildReport> {
    let session = st.write_actor.run(|db| search::rebuild_begin(db)).await?;
    let staged = tokio::task::spawn_blocking(move || session.stage())
        .await
        .map_err(|e| anyhow::anyhow!("rebuild staging task panicked: {e}"))??;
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
    let rep = crate::articles::fetch::fetch_pending_with_commit(
        &root,
        &policy,
        limit,
        selection,
        move |apply| async move { wa.run(apply).await },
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
) -> Result<crate::emoticons::EmoticonFetchReport> {
    let root = st.paths.root().to_path_buf();
    let policy = crate::emoticons::EmoticonFetchPolicy::default();
    let wa = st.write_actor.clone();
    let rep = crate::emoticons::fetch_pending_with_commit(&root, &policy, limit, move |apply| {
        async move { wa.run(apply).await }
    })
    .await?;
    if rep.downloaded > 0 {
        st.after_write(false).await;
    }
    Ok(rep)
}

async fn run_enrich_job(st: &Arc<WebState>, endpoint: &str) -> Result<(serde_json::Value, bool)> {
    let root = st.paths.root().to_path_buf();
    let mut any_enriched = false;
    let mut reports = serde_json::Map::new();
    let mut first_err: Option<String> = None;

    for (kind, model, concurrency) in [("ocr", "pp-ocr", 4usize), ("transcript", "whisper", 1usize)]
    {
        let opts = crate::enrich::EnrichOptions {
            kind: kind.into(),
            cmd: None,
            endpoint: Some(endpoint.to_string()),
            model: model.into(),
            since: None,
            room: None,
            limit: 200,
            force: false,
            retry_errors: false,
            retry_stale_empty: false,
            min_bytes: if kind == "ocr" {
                crate::db::DEFAULT_OCR_MIN_BYTES as u64
            } else {
                0
            },
            concurrency,
            no_index: false,
        };
        let wa = st.write_actor.clone();
        match crate::enrich::run_enrich_with_commit(&root, &opts, move |apply| {
            let wa = wa.clone();
            async move { wa.run(apply).await }
        })
        .await
        {
            Ok(rep) => {
                if rep.enriched > 0 {
                    any_enriched = true;
                }
                reports.insert(kind.into(), serde_json::to_value(&rep).unwrap_or_default());
            }
            Err(e) => {
                let msg = format!("{kind}: {e:#}");
                if first_err.is_none() {
                    first_err = Some(msg.clone());
                }
                reports.insert(kind.into(), serde_json::json!({ "error": msg }));
            }
        }
    }
    if any_enriched {
        st.invalidate_enrich_coverage();
        st.after_write(true).await;
    }
    if let Some(err) = first_err {
        anyhow::bail!("{err}");
    }
    Ok((serde_json::Value::Object(reports), any_enriched))
}

fn report_article_round(
    name: &str,
    report: crate::articles::fetch::FetchReport,
) -> (bool, Option<String>) {
    if report.attempted == 0 {
        return (false, None);
    }
    let notice = if report.blocked > 0 && report.source_paused {
        Some("article source returned a verification challenge; review before resuming".into())
    } else if report.rate_limited > 0 {
        Some("article source returned HTTP 429; honoring Retry-After".into())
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
    (changed, notice)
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
                        let (changed, err) = match run_fetch_articles_job(
                            &st,
                            FetchSelection::SingleArticle(article_id),
                        )
                        .await
                        {
                            Ok(rep) => report_article_round("article-manual", rep),
                            Err(e) => (false, Some(format!("article manual refetch: {e:#}"))),
                        };
                        MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
                    } else {
                        st.maintenance.requeue_manual_article_front(article_id);
                        break;
                    }
                }
                if scheduled_due && !*shutdown.borrow() {
                    // Base each round on the actual tick, not on a backlog of missed ticks.
                    next = tokio::time::Instant::now() + period;
                    if let Some(job_guard) = st.maintenance.try_start(FETCH_ARTICLES_JOB) {
                        let (changed, err) =
                            match run_fetch_articles_job(&st, FetchSelection::ScheduledCapture)
                                .await
                            {
                                Ok(rep) => report_article_round("article-capture", rep),
                                Err(e) => (false, Some(format!("article capture: {e:#}"))),
                            };
                        MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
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
                    let (changed, err) =
                        match run_fetch_articles_job(&st, FetchSelection::RefillNext).await {
                            Ok(rep) => report_article_round("article-refill", rep),
                            Err(e) => (false, Some(format!("article image refill: {e:#}"))),
                        };
                    MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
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
                    let (changed, err) = match run_fetch_emoticons_job(&st, 100).await {
                        Ok(rep) => (rep.downloaded > 0 || rep.failed > 0, None),
                        Err(e) => (false, Some(format!("{e:#}"))),
                    };
                    MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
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
                    let err = run_verify_job(&st).await.err().map(|e| format!("{e:#}"));
                    MaintenanceRegistry::finish(&st, job_guard, true, err).await;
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
                    if let Some(job_guard) = st.maintenance.try_start("enrich") {
                        let (changed, err) = match run_enrich_job(&st, &endpoint).await {
                            Ok((_, any_enriched)) => (any_enriched, None),
                            Err(e) => (false, Some(format!("{e:#}"))),
                        };
                        MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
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
                    let (changed, err) =
                        match crate::embed::run_embed_incremental(st.paths.root(), &opts).await {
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
                            Err(e) => (false, Some(format!("{e:#}"))),
                        };
                    MaintenanceRegistry::finish(&st, job_guard, changed, err).await;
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
    stream_err: Option<String>,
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
            let err = self
                .stream_err
                .take()
                .or_else(|| Some("snapshot stream aborted by client".into()));
            let (name, started_ms, finished_ms) = job_guard.complete_in_memory(err.as_deref());
            let st = Arc::clone(&self.st);
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn(async move {
                    let _ = st
                        .write_actor
                        .run(move |db| {
                            db.record_maintenance_job_finish(
                                name,
                                started_ms,
                                finished_ms,
                                err.as_deref(),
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
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{err:#}"))).await;
            return err_resp(err);
        }
    };

    // Keep `handle` (WAL read pin or temp-file cleanup guard) and `job_guard` alive until the
    // stream finishes or drops, always releasing `handle` on a blocking thread.
    let guard = SnapshotStreamGuard {
        handle: Some(handle),
        job_guard: Some(job_guard),
        st: Arc::clone(&st),
        stream_err: None,
    };
    let stream = futures_util::stream::unfold(
        (file, guard, vec![0u8; 256 * 1024]),
        |(mut f, mut g, mut buf)| async move {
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
                Ok(n) => Some((
                    Ok::<bytes::Bytes, std::io::Error>(bytes::Bytes::copy_from_slice(&buf[..n])),
                    (f, g, buf),
                )),
                Err(e) => {
                    g.stream_err = Some(format!("snapshot read error: {e}"));
                    Some((Err(e), (f, g, buf)))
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
    let res = st
        .write_actor
        .run(move |db| {
            let indexed = search::sync_dirty(db)?;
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
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
            let err = run_verify_job(&st_bg).await.err().map(|e| format!("{e:#}"));
            MaintenanceRegistry::finish(&st_bg, job_guard, true, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "verify" })),
        )
            .into_response();
    }
    match run_verify_job(&st).await {
        Ok(rep) => {
            MaintenanceRegistry::finish(&st, job_guard, true, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, true, Some(format!("{e:#}"))).await;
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
            let err = run_rebuild_job(&st_bg).await.err().map(|e| format!("{e:#}"));
            MaintenanceRegistry::finish(&st_bg, job_guard, true, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "rebuild" })),
        )
            .into_response();
    }
    match run_rebuild_job(&st).await {
        Ok(rep) => {
            MaintenanceRegistry::finish(&st, job_guard, true, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, true, Some(format!("{e:#}"))).await;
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
            let (changed, err) = match run_fetch_articles_job(&st_bg, selection).await {
                Ok(rep) => (rep.attempted > 0, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": job_name })),
        )
            .into_response();
    }
    match run_fetch_articles_job(&st, selection).await {
        Ok(rep) => {
            MaintenanceRegistry::finish(&st, job_guard, rep.attempted > 0, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
            let (changed, err) = match run_fetch_emoticons_job(&st_bg, 100).await {
                Ok(rep) => (rep.downloaded > 0 || rep.failed > 0, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "fetch-emoticons" })),
        )
            .into_response();
    }
    match run_fetch_emoticons_job(&st, 100).await {
        Ok(rep) => {
            let changed = rep.downloaded > 0 || rep.failed > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_enrich(
    State(st): State<Arc<WebState>>,
    AxumQuery(q): AxumQuery<AdminJobQuery>,
) -> Response {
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
    let Some(job_guard) = st.maintenance.try_start("enrich") else {
        return (StatusCode::CONFLICT, "enrich already running").into_response();
    };
    if q.is_async() {
        let st_bg = Arc::clone(&st);
        tokio::spawn(async move {
            let (changed, err) = match run_enrich_job(&st_bg, &endpoint).await {
                Ok((_, any_enriched)) => (any_enriched, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "enrich" })),
        )
            .into_response();
    }
    match run_enrich_job(&st, &endpoint).await {
        Ok((rep, any_enriched)) => {
            MaintenanceRegistry::finish(&st, job_guard, any_enriched, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
            let (changed, err) =
                match crate::embed::run_embed_incremental(st_bg.paths.root(), &opts).await {
                    Ok(rep) => {
                        let st_r = Arc::clone(&st_bg);
                        let _ = tokio::task::spawn_blocking(move || st_r.force_refresh_vectors())
                            .await;
                        (rep.embedded_chunks > 0 || opts.rebuild, None)
                    }
                    Err(e) => (false, Some(format!("{e:#}"))),
                };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "embed" })),
        )
            .into_response();
    }

    match crate::embed::run_embed_incremental(st.paths.root(), &opts).await {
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
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
) -> Result<crate::articles::compact::CompactReport> {
    let root = st.paths.root().to_path_buf();
    let wa = st.write_actor.clone();
    let rep = crate::articles::compact::compact_article_blobs_with_commit(
        &root,
        opts,
        move |apply| {
            let wa = wa.clone();
            async move { wa.run(apply).await }
        },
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
            let (changed, err) = match run_compact_article_blobs_job(&st_bg, opts).await {
                Ok(rep) => (
                    !rep.dry_run && (rep.compacted_html > 0 || rep.compacted_images > 0),
                    None,
                ),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "compact-article-blobs" })),
        )
            .into_response();
    }
    match run_compact_article_blobs_job(&st, opts).await {
        Ok(rep) => {
            let changed = !rep.dry_run && (rep.compacted_html > 0 || rep.compacted_images > 0);
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
            let (changed, err) = match run_repair_image_originals_job(&st_bg).await {
                Ok((rep, _)) => (rep.thumbs_upgraded > 0 || rep.hd_upgraded > 0, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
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
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
) -> Result<crate::db::PruneOrphanBlobsReport> {
    // Phase 1: lock-free candidate discovery on a read-only pool connection.
    let read_db = st.read_db().await?;
    let (candidates, skipped_recent) = tokio::task::spawn_blocking(move || {
        read_db.find_orphan_blob_candidates(opts.min_age_secs, opts.limit)
    })
    .await
    .context("orphan blob discovery task panicked")??;

    let candidate_bytes: u64 = candidates.iter().map(|(_, b)| *b).sum();
    if opts.dry_run || candidates.is_empty() {
        return Ok(crate::db::PruneOrphanBlobsReport {
            candidates: candidates.len(),
            candidate_bytes,
            removed_blobs: 0,
            removed_files: 0,
            bytes_reclaimed: 0,
            skipped_recent,
            dry_run: opts.dry_run,
        });
    }

    // Phase 2: re-verify zero references under WriteActor, commit DB deletes, and unlink files.
    let candidate_count = candidates.len();
    let min_age_secs = opts.min_age_secs;
    let (removed_blobs, removed_files, bytes_reclaimed) = st
        .write_actor
        .run(move |db| db.delete_orphan_blob_candidates(&candidates, min_age_secs))
        .await?;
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
            let (changed, err) = match run_prune_orphan_blobs_job(&st_bg, opts).await {
                Ok(rep) => (!rep.dry_run && rep.removed_blobs > 0, None),
                Err(e) => (false, Some(format!("{e:#}"))),
            };
            MaintenanceRegistry::finish(&st_bg, job_guard, changed, err).await;
        });
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "accepted": true, "job": "prune-orphan-blobs" })),
        )
            .into_response();
    }
    match run_prune_orphan_blobs_job(&st, opts).await {
        Ok(rep) => {
            let changed = !rep.dry_run && rep.removed_blobs > 0;
            MaintenanceRegistry::finish(&st, job_guard, changed, None).await;
            Json(rep).into_response()
        }
        Err(e) => {
            MaintenanceRegistry::finish(&st, job_guard, false, Some(format!("{e:#}"))).await;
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
    fn dropping_guard_without_finish_releases_lock_and_records_error() {
        let registry = MaintenanceRegistry::default();
        {
            let guard = registry.try_start("verify").expect("first start");
            assert!(registry.try_start("verify").is_none());
            drop(guard);
        }
        let snap = registry.snapshot();
        let state = snap.get("verify").expect("job state present");
        assert!(!state.running);
        assert!(state.last_run_ms.is_some());
        assert_eq!(state.last_error.as_deref(), Some("cancelled or panicked"));
        let _restarted = registry.try_start("verify").expect("restart after drop");
    }
}
