//! In-process lock-free maintenance scheduler & owner-authenticated admin endpoints.
//!
//! Scheduled background tasks are opt-in via environment variables (unset or `0` = disabled):
//! - `WX_DB_AUTO_FETCH_ARTICLES_SECS`: run `articles::fetch::fetch_pending_lock_free`
//! - `WX_DB_AUTO_VERIFY_SECS`: run `objects::verify_all_lock_free`
//! - `WX_DB_AUTO_ENRICH_SECS` (+ `WX_DB_ENRICH_ENDPOINT`): run OCR & voice `enrich::run_enrich_lock_free`
//!
//! Owner-only (`WX_DB_API_TOKEN`) endpoints under `/api/admin/maintenance/*` allow on-demand
//! triggering of `flush-index`, `verify`, `rebuild`, and `fetch-articles` with singleflight guards.
use super::*;

#[derive(Debug, Clone, Default, Serialize)]
pub(super) struct MaintenanceJobState {
    pub(super) running: bool,
    pub(super) last_run_ms: Option<i64>,
    pub(super) last_error: Option<String>,
}

#[derive(Default)]
pub(super) struct MaintenanceRegistry {
    jobs: Mutex<HashMap<&'static str, MaintenanceJobState>>,
}

impl MaintenanceRegistry {
    fn try_start(&self, name: &'static str) -> bool {
        let mut guard = self.jobs.lock().expect("maintenance jobs lock");
        let entry = guard.entry(name).or_default();
        if entry.running {
            return false;
        }
        entry.running = true;
        true
    }

    fn finish(&self, name: &'static str, err: Option<String>) {
        let mut guard = self.jobs.lock().expect("maintenance jobs lock");
        let entry = guard.entry(name).or_default();
        entry.running = false;
        entry.last_run_ms = Some(crate::db::now_ms());
        entry.last_error = err;
    }

    fn snapshot(&self) -> HashMap<&'static str, MaintenanceJobState> {
        self.jobs.lock().expect("maintenance jobs lock").clone()
    }
}

fn env_interval_secs(var: &str) -> Option<Duration> {
    let raw = std::env::var(var).ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

/// Spawn optional in-process lock-free background maintenance loops when configured via env vars.
pub(super) fn spawn_background_maintenance(state: &Arc<WebState>) {
    if let Some(interval) = env_interval_secs("WX_DB_AUTO_FETCH_ARTICLES_SECS") {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await;
            loop {
                tick.tick().await;
                if st.maintenance.try_start("fetch-articles") {
                    let root = st.paths.root().to_path_buf();
                    let policy = crate::articles::fetch::FetchPolicy::default();
                    let res =
                        crate::articles::fetch::fetch_pending_lock_free(&root, &policy, 50).await;
                    match res {
                        Ok(rep) => {
                            st.maintenance.finish("fetch-articles", None);
                            if rep.completed > 0 || rep.partial > 0 {
                                st.after_write(true).await;
                            }
                        }
                        Err(e) => st
                            .maintenance
                            .finish("fetch-articles", Some(format!("{e:#}"))),
                    }
                }
            }
        });
    }

    if let Some(interval) = env_interval_secs("WX_DB_AUTO_VERIFY_SECS") {
        let st = Arc::clone(state);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            tick.tick().await;
            loop {
                tick.tick().await;
                if st.maintenance.try_start("verify") {
                    let root = st.paths.root().to_path_buf();
                    let res =
                        tokio::task::spawn_blocking(move || objects::verify_all_lock_free(&root))
                            .await
                            .map_err(|e| anyhow::anyhow!("verify task panicked: {e}"))
                            .and_then(|r| r);
                    match res {
                        Ok(_) => {
                            st.maintenance.finish("verify", None);
                            st.after_write(false).await;
                        }
                        Err(e) => st.maintenance.finish("verify", Some(format!("{e:#}"))),
                    }
                }
            }
        });
    }

    if let (Some(interval), Ok(endpoint)) = (
        env_interval_secs("WX_DB_AUTO_ENRICH_SECS"),
        std::env::var("WX_DB_ENRICH_ENDPOINT"),
    ) {
        let endpoint = endpoint.trim().to_string();
        if !endpoint.is_empty() {
            let st = Arc::clone(state);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(interval);
                tick.tick().await;
                loop {
                    tick.tick().await;
                    if st.maintenance.try_start("enrich") {
                        let root = st.paths.root().to_path_buf();
                        let mut any_enriched = false;
                        let mut last_err = None;
                        for (kind, model, concurrency) in
                            [("ocr", "pp-ocr", 4usize), ("transcript", "whisper", 1usize)]
                        {
                            let opts = crate::enrich::EnrichOptions {
                                kind: kind.into(),
                                cmd: None,
                                endpoint: Some(endpoint.clone()),
                                model: model.into(),
                                since: None,
                                room: None,
                                limit: 200,
                                force: false,
                                retry_errors: false,
                                retry_stale_empty: false,
                                min_bytes: crate::db::DEFAULT_OCR_MIN_BYTES as u64,
                                concurrency,
                                no_index: false,
                            };
                            match crate::enrich::run_enrich_lock_free(&root, &opts).await {
                                Ok(rep) => {
                                    if rep.enriched > 0 {
                                        any_enriched = true;
                                    }
                                }
                                Err(e) => {
                                    last_err = Some(format!("{kind}: {e:#}"));
                                }
                            }
                        }
                        st.maintenance.finish("enrich", last_err);
                        if any_enriched {
                            st.after_write(true).await;
                        }
                    }
                }
            });
        }
    }
}

pub(super) async fn api_admin_maintenance_status(State(st): State<Arc<WebState>>) -> Response {
    Json(serde_json::json!({
        "jobs": st.maintenance.snapshot(),
    }))
    .into_response()
}

pub(super) async fn api_admin_flush_index(State(st): State<Arc<WebState>>) -> Response {
    if !st.maintenance.try_start("flush-index") {
        return (StatusCode::CONFLICT, "flush-index already running").into_response();
    }
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let n = search::sync_dirty_opts(db, true)?;
            st_w.mark_search_flushed();
            Ok(n)
        })
        .await;
    match res {
        Ok(indexed) => {
            st.maintenance.finish("flush-index", None);
            if indexed > 0 {
                st.after_write(true).await;
            }
            Json(serde_json::json!({ "indexed_dirty": indexed })).into_response()
        }
        Err(e) => {
            st.maintenance
                .finish("flush-index", Some(format!("{e:#}")));
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_verify(State(st): State<Arc<WebState>>) -> Response {
    if !st.maintenance.try_start("verify") {
        return (StatusCode::CONFLICT, "verify already running").into_response();
    }
    let root = st.paths.root().to_path_buf();
    let res = tokio::task::spawn_blocking(move || objects::verify_all_lock_free(&root))
        .await
        .map_err(|e| anyhow::anyhow!("verify task panicked: {e}"))
        .and_then(|r| r);
    match res {
        Ok(rep) => {
            st.maintenance.finish("verify", None);
            st.after_write(false).await;
            Json(rep).into_response()
        }
        Err(e) => {
            st.maintenance.finish("verify", Some(format!("{e:#}")));
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_rebuild(State(st): State<Arc<WebState>>) -> Response {
    if !st.maintenance.try_start("rebuild") {
        return (StatusCode::CONFLICT, "rebuild already running").into_response();
    }
    let root = st.paths.root().to_path_buf();
    let res = tokio::task::spawn_blocking(move || search::rebuild_lock_free(&root))
        .await
        .map_err(|e| anyhow::anyhow!("rebuild task panicked: {e}"))
        .and_then(|r| r);
    match res {
        Ok(rep) => {
            st.maintenance.finish("rebuild", None);
            st.mark_search_flushed();
            st.after_write(true).await;
            Json(rep).into_response()
        }
        Err(e) => {
            st.maintenance.finish("rebuild", Some(format!("{e:#}")));
            err_resp(e)
        }
    }
}

pub(super) async fn api_admin_fetch_articles(State(st): State<Arc<WebState>>) -> Response {
    if !st.maintenance.try_start("fetch-articles") {
        return (StatusCode::CONFLICT, "fetch-articles already running").into_response();
    }
    let root = st.paths.root().to_path_buf();
    let policy = crate::articles::fetch::FetchPolicy::default();
    let res = crate::articles::fetch::fetch_pending_lock_free(&root, &policy, 50).await;
    match res {
        Ok(rep) => {
            st.maintenance.finish("fetch-articles", None);
            if rep.completed > 0 || rep.partial > 0 {
                st.after_write(true).await;
            }
            Json(rep).into_response()
        }
        Err(e) => {
            st.maintenance
                .finish("fetch-articles", Some(format!("{e:#}")));
            err_resp(e)
        }
    }
}
