//! Local, read-only catalog browser. No external assets, no account discovery.
mod articles;
mod readers;
use crate::owner::monitor::{Job, Monitor};
use anyhow::{ensure, Result};
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use readers::{Readers, Snapshot};
use serde_json::{json, Value};
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tantivy::directory::error::{LockError, OpenDirectoryError, OpenReadError, OpenWriteError};
use tantivy::TantivyError;
use tokio::sync::watch;
use wx_db::{archive::ArchiveReader, publication::Candidate};
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog,
};

const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const REBUILD_POLL_WAIT: Duration = Duration::from_millis(250);

fn classify_io(err: &std::io::Error) -> (bool, &'static str) {
    use std::io::ErrorKind;
    match err.kind() {
        ErrorKind::NotFound
        | ErrorKind::PermissionDenied
        | ErrorKind::AlreadyExists
        | ErrorKind::NotADirectory
        | ErrorKind::IsADirectory
        | ErrorKind::ReadOnlyFilesystem => (false, "path_unavailable"),
        ErrorKind::WouldBlock | ErrorKind::ResourceBusy => (false, "locked"),
        ErrorKind::InvalidData => (true, "corrupt_index"),
        ErrorKind::StorageFull => (false, "capacity"),
        _ => (false, "io_error"),
    }
}

/// Returns `(alert, sanitized_reason)`. Structural corruption halts retries instead of
/// deleting files or triggering an automatic rebuild.
fn classify_error(err: &anyhow::Error) -> (bool, &'static str) {
    use rusqlite::ErrorCode;
    for cause in err.chain() {
        if let Some(te) = cause.downcast_ref::<TantivyError>() {
            return match te {
                TantivyError::DataCorruption(_)
                | TantivyError::SchemaError(_)
                | TantivyError::FieldNotFound(_)
                | TantivyError::DeserializeError(_)
                | TantivyError::OpenReadError(OpenReadError::FileDoesNotExist(_))
                | TantivyError::OpenWriteError(OpenWriteError::FileAlreadyExists(_)) => {
                    (true, "corrupt_index")
                }
                TantivyError::IncompatibleIndex(_)
                | TantivyError::OpenReadError(OpenReadError::IncompatibleIndex(_)) => {
                    (true, "incompatible_index")
                }
                TantivyError::OpenDirectoryError(
                    OpenDirectoryError::DoesNotExist(_) | OpenDirectoryError::NotADirectory(_),
                ) => (false, "path_unavailable"),
                TantivyError::OpenDirectoryError(
                    OpenDirectoryError::FailedToCreateTempDir(io)
                    | OpenDirectoryError::IoError { io_error: io, .. },
                )
                | TantivyError::OpenReadError(OpenReadError::IoError { io_error: io, .. })
                | TantivyError::OpenWriteError(OpenWriteError::IoError { io_error: io, .. })
                | TantivyError::LockFailure(LockError::IoError(io), _)
                | TantivyError::IoError(io) => classify_io(io),
                TantivyError::LockFailure(LockError::LockBusy, _) => (false, "locked"),
                TantivyError::SystemError(_) => (false, "unavailable"),
                TantivyError::ErrorInThread(m)
                    if !m.to_ascii_lowercase().contains("corrupt")
                        && !m.to_ascii_lowercase().contains("schema") =>
                {
                    (false, "io_error")
                }
                _ => (true, "corrupt_index"),
            };
        }
        if let Some(dir) = cause.downcast_ref::<OpenDirectoryError>() {
            return match dir {
                OpenDirectoryError::DoesNotExist(_) | OpenDirectoryError::NotADirectory(_) => {
                    (false, "path_unavailable")
                }
                OpenDirectoryError::FailedToCreateTempDir(io)
                | OpenDirectoryError::IoError { io_error: io, .. } => classify_io(io),
            };
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return classify_io(io);
        }
        if let Some(sql) = cause.downcast_ref::<rusqlite::Error>() {
            return match sql {
                rusqlite::Error::SqliteFailure(c, _) => match c.code {
                    ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => (false, "locked"),
                    ErrorCode::CannotOpen | ErrorCode::ReadOnly => (false, "path_unavailable"),
                    ErrorCode::SystemIoFailure | ErrorCode::DiskFull | ErrorCode::OutOfMemory => {
                        (false, "io_error")
                    }
                    _ => (true, "catalog_inconsistent"),
                },
                _ => (true, "catalog_inconsistent"),
            };
        }
        if cause.is::<serde_json::Error>() {
            return (true, "corrupt_index");
        }
    }
    for cause in err.chain() {
        let lower = cause.to_string().to_ascii_lowercase();
        if lower.contains("epoch mismatch")
            || lower.contains("version mismatch")
            || lower.contains("commit metadata")
            || lower.contains("format changed")
        {
            return (true, "incompatible_index");
        }
        if lower.contains("catalog mismatch")
            || lower.contains("incomplete catalog")
            || lower.contains("ordinal")
            || lower.contains("change window")
            || lower.contains("catalog missing")
            || lower.contains("reader not current")
        {
            return (true, "catalog_inconsistent");
        }
        if lower.contains("corrupt")
            || lower.contains("missing required field")
            || lower.contains("must be a fast field")
            || lower.contains("must be indexed")
        {
            return (true, "corrupt_index");
        }
    }
    (false, "unavailable")
}

#[derive(Clone, Default)]
struct Retry {
    failures: u32,
    alert: bool,
    reason: Option<&'static str>,
    backoff: Option<Duration>,
    next: Option<Instant>,
}

impl Retry {
    fn clear(&mut self) -> bool {
        let had = self.failures > 0 || self.alert || self.next.is_some();
        *self = Self::default();
        had
    }

    fn record_failure(&mut self, err: &anyhow::Error, now: Instant) -> bool {
        let was_alert = self.alert;
        let (alert, reason) = classify_error(err);
        self.failures = self.failures.saturating_add(1);
        self.alert = alert;
        self.reason = Some(reason);
        if alert {
            self.backoff = None;
            self.next = None;
        } else {
            let delay = self
                .backoff
                .map_or(INITIAL_BACKOFF, |d| d.saturating_mul(2).min(MAX_BACKOFF));
            self.backoff = Some(delay);
            self.next = Some(now + delay);
        }
        self.alert != was_alert
    }

    fn log(&self, name: &str) {
        let reason = self.reason.unwrap_or("unavailable");
        if self.alert {
            eprintln!("ALERT: {name} index unavailable ({reason}); automatic retry halted; inspect archive or run rebuild");
        } else if let Some(delay) = self.backoff {
            eprintln!(
                "{name} index unavailable ({reason}); retrying in {} ms (attempt {})",
                delay.as_millis(),
                self.failures
            );
        }
    }

    fn retrying(&self) -> bool {
        !self.alert && self.next.is_some()
    }

    fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|t| now >= t)
    }

    fn state(&self, available: bool) -> &'static str {
        if self.alert {
            "alert"
        } else if self.retrying() {
            "retrying"
        } else if available {
            "ready"
        } else {
            "unavailable"
        }
    }

    fn json(&self, available: bool, now: Instant) -> Value {
        json!({
            "state": self.state(available),
            "available": available,
            "retrying": self.retrying(),
            "alert": self.alert,
            "failures": self.failures,
            "reason": self.reason,
            "next_retry_in_ms": self.next.map(|t| t.saturating_duration_since(now).as_millis() as u64),
            "backoff_ms": self.backoff.map(|d| d.as_millis() as u64),
        })
    }
}

struct View {
    room: Option<String>,
    reader: ArchiveReader,
    events: watch::Sender<Option<String>>,
    catalog_ready: bool,
    rebuilding: bool,
    rebuild_failed: bool,
    head: i64,
    media_revision: u64,
    rejected: Option<usize>,
    catalog: Catalog,
    index: Option<Search>,
    names: Option<Arc<wx_db::contacts::Names>>,
    search_retry: Retry,
    names_retry: Retry,
}
struct Service {
    status_limit: Arc<tokio::sync::Semaphore>,
    view: Mutex<View>,
    readers: Readers,
    events: watch::Sender<Option<String>>,
}
type Shared = Arc<Service>;
fn shared(view: View) -> Shared {
    Arc::new(Service {
        status_limit: Arc::new(tokio::sync::Semaphore::new(2)),
        events: view.events.clone(),
        view: Mutex::new(view),
        readers: Readers::default(),
    })
}

async fn read(
    state: Shared,
    op: impl FnOnce(&Snapshot) -> Result<Value> + Send + 'static,
) -> Response {
    response(readers::execute(state, false, op).await)
}

fn response(outcome: std::result::Result<Result<Value>, StatusCode>) -> Response {
    match outcome {
        Ok(Ok(value)) => Json(value).into_response(),
        Err(code) => (
            code,
            Json(json!({"error":match code {
                StatusCode::TOO_MANY_REQUESTS=>"Reader capacity reached; retry shortly",
                StatusCode::GATEWAY_TIMEOUT=>"Read deadline exceeded; narrow the request",
                _=>"Catalog temporarily unavailable",
            }})),
        )
            .into_response(),
        Ok(Err(e)) if e.is::<wx_db::search::ImageQueryTooBroad>() => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error":wx_db::search::ImageQueryTooBroad.to_string()})),
        )
            .into_response(),
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Query unavailable. Check the filter or refresh the archive."})),
        )
            .into_response(),
    }
}
fn status_payload(v: &View, now: Instant) -> Result<Value> {
    let indexes = json!({
        "search": v.search_retry.json(v.index.is_some(), now),
        "names": v.names_retry.json(v.names.is_some(), now),
    });
    if let Some(room) = &v.room {
        return Ok(json!({
            "room": room,
            "catalog_ready": v.catalog_ready,
            "search_available": v.catalog_ready && v.index.is_some(),
            "names_available": v.catalog_ready && v.names.is_some(),
            "indexes": indexes,
            "coverage": {"source_coverage": "unknown"},
        }));
    }
    Ok(json!({
        "archive_head": v.head,
        "media_revision": v.media_revision,
        "rejected_inputs": v.rejected,
        "indexed": v.index.as_ref().map(Search::seq),
        "catalog_ready": v.catalog_ready,
        "search_available": v.catalog_ready && v.index.is_some(),
        "names_available": v.catalog_ready && v.names.is_some(),
        "indexes": indexes,
        "epoch": v.catalog.epoch,
        "rebuilding": v.rebuilding,
        "rebuild_failed": v.rebuild_failed,
    }))
}

async fn status(State(s): State<Shared>) -> Response {
    let Ok(permit) = s.status_limit.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let limit = wx_db::catalog::ReadLimit::until(deadline);
    let worker = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let v = readers::guard(&s, &limit).map_err(|_| anyhow::anyhow!("offline"))?;
        let mut status = status_payload(&v, Instant::now())?;
        if v.room.is_none() {
            let reader = v.reader.limited(&limit)?;
            let catalog = if v.catalog_ready {
                Some(v.catalog.read_snapshot(&reader, limit.clone())?)
            } else {
                None
            };
            drop(v);
            status["readers"] = serde_json::to_value(&s.readers)?;
            status["scrub"] = serde_json::to_value(reader.scrub_status()?)?;
            if let Some(c) = catalog {
                status["catalog"] = serde_json::to_value(c.health()?)?;
            }
        }
        Ok::<_, anyhow::Error>(status)
    });
    match tokio::time::timeout_at(deadline.into(), worker).await {
        Ok(Ok(Ok(value))) => Json(value).into_response(),
        Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
        _ => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
async fn coverage(State(s): State<Shared>) -> Response {
    response(
        readers::execute(s, true, |v| {
            ensure!(
                v.room.is_none() && v.index.is_some(),
                "aggregate report unavailable"
            );
            Ok(serde_json::to_value(v.catalog.media_coverage(&v.reader)?)?)
        })
        .await,
    )
}
async fn search(State(s): State<Shared>, Query(q): Query<Filter>) -> Response {
    read(s, move |v| {
        ensure!(q.text.chars().count() <= 200, "query too long");
        let idx = v
            .index
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("index unavailable"))?;
        let mut q = q;
        if let Some(room) = &v.room {
            ensure!(
                q.room.as_deref().is_none_or(|r| r == room) && !q.relevance,
                "invalid scope"
            );
            q.room = Some(room.clone());
        }
        let mut page = serde_json::to_value(idx.run(&v.catalog, &q)?)?;
        if v.room.is_some() {
            let map = page.as_object_mut().expect("search result object");
            for k in ["archive_cut", "reader_cut", "epoch"] {
                map.remove(k);
            }
            map.insert("coverage".into(), json!("room_scope_only"));
        }
        Ok(page)
    })
    .await
}
async fn context(State(s): State<Shared>, Path(handle): Path<String>) -> Response {
    read(s, move |v| {
        v.require_handle(&handle)?;
        Ok(serde_json::to_value(v.catalog.context(&handle, 25)?)?)
    })
    .await
}
async fn timeline(State(s): State<Shared>, Path(room): Path<String>) -> Response {
    read(s, move |v| {
        ensure!(v.allows(&room), "not available");
        Ok(serde_json::to_value(v.catalog.timeline(&room, 50)?)?)
    })
    .await
}
#[derive(serde::Deserialize)]
struct NameQuery {
    text: String,
}
async fn names(State(s): State<Shared>, Query(q): Query<NameQuery>) -> Response {
    read(s, move |v| {
        ensure!(q.text.chars().count() <= 200, "query too long");
        let names = v
            .names
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("names unavailable"))?;
        let mut options = wx_db::contacts::Options::default();
        if let Some(room) = &v.room {
            options.scope = room.clone();
            options.kind = "member".into();
        }
        let suggestions = names.search(&q.text, &options)?;
        Ok(serde_json::to_value(
            suggestions.into_iter().take(20).collect::<Vec<_>>(),
        )?)
    })
    .await
}
async fn media(State(s): State<Shared>, Path(handle): Path<String>) -> Response {
    read(s, move |v| {
        v.require_handle(&handle)?;
        Ok(serde_json::to_value(v.catalog.media(&v.reader, &handle)?)?)
    })
    .await
}
async fn object(
    State(s): State<Shared>,
    Path((handle, hash)): Path<(String, String)>,
    headers: header::HeaderMap,
) -> Response {
    let opened = readers::execute(s, false, move |v| {
        let root = v.catalog.get(&handle)?;
        ensure!(
            v.allows(&root.message.room) && root.attachments.iter().any(|a| a.hash == hash),
            "not available"
        );
        v.reader.object(&hash)
    })
    .await;
    // The transaction has ended before sending a single media byte.
    match opened {
        Ok(Ok(file)) => crate::media_http::stream(file, headers).await,
        Ok(Err(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(status) => status.into_response(),
    }
}
// Notifications invalidate a view; they never claim that a client applied a change.
async fn events(State(s): State<Shared>) -> Response {
    use axum::response::{
        sse::{Event, KeepAlive},
        Sse,
    };
    let mut rx = s.events.subscribe();
    rx.mark_changed();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.changed().await.ok()?;
        let info = rx.borrow_and_update().clone()?;
        Some((
            Ok::<_, std::convert::Infallible>(Event::default().event("view").data(info)),
            rx,
        ))
    });
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
fn notify_payload(v: &View) -> String {
    let search_state = v.search_retry.state(v.index.is_some());
    let names_state = v.names_retry.state(v.names.is_some());
    if let Some(room) = &v.room {
        // Keep room-scoped notifications free of global archive cuts or cross-room metadata.
        return json!({
            "room": room,
            "catalog_ready": v.catalog_ready,
            "search_available": v.catalog_ready && v.index.is_some(),
            "names_available": v.catalog_ready && v.names.is_some(),
            "search_state": search_state,
            "names_state": names_state,
            "search_alert": v.search_retry.alert,
            "names_alert": v.names_retry.alert,
            "rebuilding": v.rebuilding,
            "rebuild_failed": v.rebuild_failed,
        })
        .to_string();
    }
    json!({
        "epoch": v.catalog.epoch,
        "archive_head": v.head,
        "media_revision": v.media_revision,
        "indexed": v.index.as_ref().map(Search::seq),
        "catalog_ready": v.catalog_ready,
        "search_available": v.catalog_ready && v.index.is_some(),
        "names_available": v.catalog_ready && v.names.is_some(),
        "search_state": search_state,
        "names_state": names_state,
        "search_alert": v.search_retry.alert,
        "names_alert": v.names_retry.alert,
        "rejected_inputs": v.rejected,
        "rebuilding": v.rebuilding,
        "rebuild_failed": v.rebuild_failed,
    })
    .to_string()
}

fn notify(v: &View) {
    let info = notify_payload(v);
    // None is terminal. Never resurrect a draining SSE response on a late publication.
    v.events.send_if_modified(|last| {
        if let Some(value) = last {
            if value != &info {
                *value = info;
                return true;
            }
        }
        false
    });
}
fn serve_router(v: Shared, port: u16, articles: Router) -> Router {
    let host = format!("127.0.0.1:{port}");
    Router::new()
        .route("/", get(|| async { Html(include_str!("view.html")) }))
        .route("/status", get(status))
        .route("/events", get(events))
        .route("/coverage", get(coverage))
        .route("/media/{handle}", get(media))
        .route("/media/{handle}/{hash}", get(object))
        .route("/search", get(search))
        .route("/names", get(names))
        .route("/context/{handle}", get(context))
        .route("/timeline/{room}", get(timeline))
        .with_state(v)
        .merge(articles)
        .layer(middleware::from_fn(move |req: Request, next: Next| {
            let host = host.clone();
            async move { local_response(req, next, &host).await }
        }))
}
async fn local_response(req: Request, next: Next, host: &str) -> Response {
    let h = req.headers();
    if h.get(header::HOST).and_then(|s| s.to_str().ok()) != Some(host)
        || h.get(header::ORIGIN)
            .is_some_and(|s| s != format!("http://{host}").as_str())
        || h.get("sec-fetch-site")
            .is_some_and(|s| s != "same-origin" && s != "none")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut r = next.run(req).await;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r.headers_mut().insert(header::CONTENT_SECURITY_POLICY,"default-src 'none'; media-src 'self'; img-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".parse().unwrap());
    r
}
/// One coalesced invalidation, never an unbounded queue of archive payloads.
#[derive(Default, Clone, Copy)]
pub struct Notice {
    pub stop: bool,
    pub media: u64,
    pub rebuild: u64,
    pub max_generations: Option<u32>,
    #[cfg(test)]
    pub interrupt_projection: bool,
    pub rejected: Option<usize>,
}

#[derive(Clone, serde::Serialize)]
pub struct Status {
    readers: Readers,
    catalog_wal: Option<wx_db::wal::Sample>,
    catalog_wal_failed: bool,
    state: &'static str,
    port: Option<u16>,
    consumed: Option<i64>,
    search_ready: bool,
    names_ready: bool,
    failures: u64,
    restarts: u64,
    #[serde(skip)]
    accepted_rebuild: u64,
}
impl Status {
    pub fn unavailable(&mut self) {
        self.state = "unavailable";
        self.port = None;
        self.search_ready = false;
        self.names_ready = false;
    }
    pub fn new(port: Option<u16>) -> Self {
        Self {
            readers: Readers::default(),
            catalog_wal: None,
            catalog_wal_failed: false,
            state: if port.is_some() {
                "starting"
            } else {
                "disabled"
            },
            port: None,
            consumed: None,
            search_ready: false,
            names_ready: false,
            failures: 0,
            restarts: 0,
            accepted_rebuild: 0,
        }
    }
}

#[derive(Default)]
struct Checkpoint {
    epoch: String,
    head: i64,
    sample: Option<wx_db::wal::Sample>,
    failed: bool,
    due: Option<Instant>,
}
impl Checkpoint {
    // Only the projector samples its own database. Passive checkpoints may
    // copy pages, but are never performed by an HTTP or status request.
    fn observe(&mut self, v: &View, now: Instant) -> Option<Instant> {
        if self.epoch != v.catalog.epoch {
            *self = Self {
                epoch: v.catalog.epoch.clone(),
                ..Default::default()
            };
        }
        if !v.catalog_ready {
            return None;
        }
        if let Some(due) = self.due {
            if !self.failed
                && self.head == v.head
                && self
                    .sample
                    .is_some_and(|s| !s.busy && s.pending_frames == 0)
            {
                return None;
            }
            if now < due {
                return Some(due);
            }
        }
        self.head = v.head;
        self.sample = v.catalog.sample_wal().ok();
        self.failed = self.sample.is_none();
        self.due = Some(now + Duration::from_secs(30));
        if self
            .sample
            .is_some_and(|s| !s.busy && s.pending_frames == 0)
        {
            None
        } else {
            self.due
        }
    }
}

fn follow(
    reader: ArchiveReader,
    state: Shared,
    mut rx: watch::Receiver<Notice>,
    status: watch::Sender<Status>,
    monitor: Monitor,
) {
    let archive = reader.archive();
    let mut build: Option<std::thread::JoinHandle<Result<Candidate>>> = None;
    let mut catalog_retry = Retry::default();
    let mut rebuild = status.borrow().accepted_rebuild;
    let mut wal = Checkpoint::default();
    loop {
        let notice = *rx.borrow_and_update();
        if notice.stop {
            break;
        }
        #[cfg(test)]
        if notice.interrupt_projection {
            break;
        }
        if rebuild != notice.rebuild {
            rebuild = notice.rebuild;
            status.send_modify(|s| s.accepted_rebuild = rebuild);
            if build.is_none() {
                let Ok(mut v) = state.view.lock() else { break };
                let r = archive.reader();
                v.rebuilding = true;
                v.rebuild_failed = false;
                // Inventory and size-based admission run outside the view lock.
                build = Some(std::thread::spawn(move || {
                    Candidate::build_limited(r?, notice.max_generations)
                }));
                notify(&v);
            }
        }
        let mut refresh_names = false;
        {
            let Ok(head) = archive.head() else { break };
            let Ok(mut guard) = state.view.lock() else {
                break;
            };
            let v = &mut *guard;
            let mut changed = v.rejected != notice.rejected || v.media_revision != notice.media;
            v.rejected = notice.rejected;
            v.media_revision = notice.media;
            let now = Instant::now();
            let need_catalog = !catalog_retry.alert
                && if catalog_retry.retrying() {
                    catalog_retry.due(now)
                } else {
                    v.head != head
                };
            if need_catalog {
                monitor.start(Job::Projection);
                let before_names = v.catalog.name_seq().ok();
                // Retrying an interrupted replay must also finish durable dirty rooms.
                match archive
                    .maintenance(8 * 1024 * 1024)
                    .map_err(anyhow::Error::from)
                    .and_then(|_lease| v.catalog.advance(archive))
                {
                    Ok(()) => {
                        if !v.catalog_ready {
                            refresh_names = true;
                        }
                        v.catalog_ready = true;
                        catalog_retry.clear();
                        v.head = v.catalog.consumed().unwrap_or(head);
                        changed = true;
                        if before_names != v.catalog.name_seq().ok() && v.names.is_some() {
                            refresh_names = true;
                        }
                        // Never lend an alias map from an earlier Catalog cut.
                        if refresh_names {
                            v.names = None;
                        }
                        if let Some(index) = v.index.as_mut() {
                            if let Err(e) = archive
                                .maintenance(16 * 1024 * 1024)
                                .map_err(anyhow::Error::from)
                                .and_then(|_lease| index.sync(&v.catalog))
                            {
                                v.index = None;
                                v.search_retry.record_failure(&e, Instant::now());
                                v.search_retry.log("Search");
                            }
                        }
                    }
                    Err(e) => {
                        changed |= v.catalog_ready;
                        v.catalog_ready = false;
                        catalog_retry.record_failure(&e, Instant::now());
                        monitor.problem(
                            Job::Projection,
                            catalog_retry.reason.unwrap_or("catalog"),
                            catalog_retry.backoff,
                        );
                        if catalog_retry.failures == 1 || catalog_retry.alert {
                            catalog_retry.log("Catalog");
                        }
                    }
                }
            }
            if changed {
                notify(v);
            }
        }

        // Independent search recovery once catalog is clean; never wipes names, deletes files, or auto-rebuilds.
        if !catalog_retry.retrying() && !catalog_retry.alert {
            let Ok(mut guard) = state.view.lock() else {
                break;
            };
            let v = &mut *guard;
            let now = Instant::now();
            if v.index.is_none() && v.search_retry.due(now) {
                match archive
                    .maintenance(16 * 1024 * 1024)
                    .map_err(anyhow::Error::from)
                    .and_then(|_lease| Search::open(archive, &v.catalog))
                {
                    Ok(index) => {
                        v.index = Some(index);
                        v.search_retry.clear();
                        eprintln!("Search index recovered");
                        notify(v);
                    }
                    Err(e) => {
                        let alert_changed = v.search_retry.record_failure(&e, now);
                        v.search_retry.log("Search");
                        if alert_changed {
                            notify(v);
                        }
                    }
                }
            }
        }

        // Independent name index refresh or recovery.
        {
            let Ok(mut guard) = state.view.lock() else {
                break;
            };
            let v = &mut *guard;
            let now = Instant::now();
            if refresh_names || (v.names.is_none() && v.names_retry.due(now)) {
                match v.catalog.name_index() {
                    Ok(names) => {
                        let recovered = v.names.is_none() | v.names_retry.clear();
                        v.names = Some(Arc::new(names));
                        if recovered {
                            eprintln!("Names index recovered");
                        }
                        notify(v);
                    }
                    Err(e) => {
                        let was_up = v.names.take().is_some();
                        let alert_changed = v.names_retry.record_failure(&e, now);
                        v.names_retry.log("Names");
                        if was_up || alert_changed {
                            notify(v);
                        }
                    }
                }
            }
        }

        if build.as_ref().is_some_and(|job| job.is_finished()) {
            let result = build
                .take()
                .unwrap()
                .join()
                .unwrap_or_else(|_| Err(anyhow::anyhow!("rebuild worker failed")))
                .and_then(|candidate| {
                    let _lease = archive.maintenance(16 * 1024 * 1024)?;
                    candidate.publish(archive)
                });
            let Ok(mut v) = state.view.lock() else { break };
            v.rebuilding = false;
            v.rebuild_failed = result.is_err();
            match result {
                Ok((catalog, index, names)) => {
                    let previous = (
                        std::mem::replace(&mut v.catalog, catalog),
                        v.index.replace(index),
                        v.names.replace(Arc::new(names)),
                    );
                    v.catalog_ready = true;
                    v.head = v.catalog.consumed().unwrap_or(v.head);
                    v.search_retry.clear();
                    v.names_retry.clear();
                    catalog_retry.clear();
                    notify(&v);
                    drop(v);
                    drop(previous);
                }
                Err(e) => {
                    eprintln!("Rebuild not published: {e}");
                    notify(&v);
                }
            }
        }

        let deadline = {
            let Ok(v) = state.view.lock() else { break };
            if v.catalog_ready {
                monitor.published(v.head);
            }
            let next_wal = wal.observe(&v, Instant::now());
            status.send_modify(|s| {
                s.catalog_wal = wal.sample;
                s.catalog_wal_failed = wal.failed;
                s.consumed = Some(v.head);
                s.search_ready =
                    v.index.is_some() && !catalog_retry.alert && !catalog_retry.retrying();
                s.names_ready =
                    v.names.is_some() && !catalog_retry.alert && !catalog_retry.retrying();
                s.state = if catalog_retry.alert || catalog_retry.retrying() {
                    "degraded"
                } else {
                    "ready"
                };
            });
            let search_next = (!catalog_retry.retrying() && !catalog_retry.alert)
                .then_some(v.search_retry.next)
                .flatten();
            [
                next_wal,
                catalog_retry.next,
                search_next,
                v.names_retry.next,
                build.is_some().then(|| Instant::now() + REBUILD_POLL_WAIT),
            ]
            .into_iter()
            .flatten()
            .min()
        };
        let closed = tokio::runtime::Handle::current().block_on(async {
            if let Some(at) = deadline {
                matches!(
                    tokio::time::timeout_at(at.into(), rx.changed()).await,
                    Ok(Err(_))
                )
            } else {
                rx.changed().await.is_err()
            }
        });
        if closed {
            break;
        }
    }
    if let Some(job) = build {
        let _ = job.join();
    }
}
fn open(
    a: &Archive,
    room: Option<String>,
) -> Result<(Shared, Router, watch::Sender<Option<String>>)> {
    let _lease = a.maintenance(32 * 1024 * 1024)?;
    let catalog = Catalog::open(a)?;
    let now = Instant::now();
    let mut search_retry = Retry::default();
    let index = Search::open(a, &catalog)
        .map_err(|e| search_retry.record_failure(&e, now))
        .ok();
    let mut names_retry = Retry::default();
    let names = catalog
        .name_index()
        .map_err(|e| names_retry.record_failure(&e, now))
        .ok();
    let (events, _) = watch::channel(Some("{}".to_string()));
    let article_routes = if room.is_none() {
        articles::routes(a.reader()?)
    } else {
        Router::new()
    };
    let view = View {
        room,
        head: catalog.consumed()?,
        media_revision: 0,
        reader: a.reader()?,
        events: events.clone(),
        catalog_ready: true,
        rebuilding: false,
        rebuild_failed: false,
        rejected: None,
        catalog,
        index,
        names: names.map(Arc::new),
        search_retry,
        names_retry,
    };
    notify(&view);
    let state = shared(view);
    Ok((state, article_routes, events))
}

async fn stopped(mut rx: watch::Receiver<Notice>) {
    while !rx.borrow_and_update().stop {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// The writer is already running. In owner mode neither port contention nor
/// a broken disposable projection is allowed to take reception down.
pub async fn run(
    reader: ArchiveReader,
    port: u16,
    room: Option<String>,
    retry: bool,
    rx: watch::Receiver<Notice>,
    status: watch::Sender<Status>,
    monitor: Monitor,
) -> Result<()> {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        if rx.borrow().stop {
            return Ok(());
        }
        monitor.start(Job::Projection);
        let result = match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => {
                let room = room.clone();
                let child = reader.archive().reader();
                tokio::task::spawn_blocking(move || {
                    let child = child?;
                    let view = open(child.archive(), room)?;
                    Ok((listener, child, view))
                })
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("view startup interrupted")))
            }
            Err(e) => Err(e.into()),
        };
        let (listener, child, (state, articles, events)) = match result {
            Ok(ready) => ready,
            Err(e) if !retry => return Err(e),
            Err(_) => {
                monitor.problem(Job::Projection, "startup", Some(backoff));
                status.send_modify(|s| {
                    s.state = "retrying";
                    s.failures += 1;
                });
                if status.borrow().failures == 1 {
                    eprintln!("Browser unavailable, retrying independently");
                }
                tokio::select! {_=stopped(rx.clone())=>return Ok(()),_=tokio::time::sleep(backoff)=>{}}
                backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
                continue;
            }
        };
        let bound = listener.local_addr()?.port();
        let app = serve_router(state.clone(), bound, articles);
        eprintln!("Read-only local view: http://127.0.0.1:{bound}/");
        if let Ok(v) = state.view.lock() {
            v.search_retry.log("Search");
            v.names_retry.log("Names");
        }
        let changes = rx.clone();
        status.send_modify(|s| {
            s.readers = state.readers.clone();
            s.port = Some(bound);
            s.state = "ready";
        });
        let started = Instant::now();
        let worker_status = status.clone();
        let progress = monitor.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            follow(child, state, changes, worker_status, progress)
        });
        let shutdown = rx.clone();
        let (end, closed) = tokio::sync::oneshot::channel::<()>();
        let server = std::future::IntoFuture::into_future(
            axum::serve(listener, app).with_graceful_shutdown(async move {
                tokio::select! { _=stopped(shutdown)=>{}, _=closed=>{} }
                events.send_replace(None);
            }),
        );
        tokio::pin!(server);
        // A stopped projector is restartable only after its server drains.
        // Never reopen a second publisher over an existing writer or clients.
        let exit = tokio::select! {
            result=&mut server=>{result?;worker.await?;return Ok(());}
            result=&mut worker=>result,
        };
        let _ = end.send(());
        if rx.borrow().stop {
            exit?;
            return Ok(());
        }
        ensure!(retry, "projection worker stopped");
        status.send_modify(|s| {
            s.unavailable();
            s.restarts += 1;
            s.consumed = None;
            s.catalog_wal = None;
            s.catalog_wal_failed = false;
        });
        monitor.problem(Job::Projection, "draining", None);
        server.await?;
        if started.elapsed() >= MAX_BACKOFF {
            backoff = INITIAL_BACKOFF;
        }
        monitor.problem(Job::Projection, "worker_exit", Some(backoff));
        tokio::select! {_=stopped(rx.clone())=>return Ok(()),_=tokio::time::sleep(backoff)=>{}}
        backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn retry_backoff_is_bounded_and_corruption_halts_retries() {
        let mut r = Retry::default();
        let err = anyhow::Error::new(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "/secret/archive/indexes",
        ));
        let mut t = Instant::now();
        for ms in [500_u64, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000] {
            r.record_failure(&err, t);
            assert!(r.retrying() && !r.alert && !r.due(t));
            assert_eq!(r.backoff, Some(Duration::from_millis(ms)));
            assert!(!r.json(false, t).to_string().contains("/secret/archive"));
            t += Duration::from_millis(ms);
            assert!(r.due(t));
        }
        assert!(r.clear());
        assert_eq!(r.state(true), "ready");

        let corrupt = anyhow::Error::new(TantivyError::DataCorruption(
            tantivy::error::DataCorruption::comment_only("sensitive payload"),
        ));
        assert!(r.record_failure(&corrupt, t));
        assert!(r.alert && !r.retrying() && r.next.is_none());
        let body = r.json(false, t);
        assert_eq!(body["state"], "alert");
        assert_eq!(body["reason"], "corrupt_index");
        assert!(!body.to_string().contains("sensitive payload"));
    }

    #[tokio::test]
    async fn stopped_projection_is_reopened_without_replaying_an_old_rebuild() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let archive = Archive::init(dir.path(), "fixture")?;
        let (notices, rx) = watch::channel(Notice::default());
        let (state, mut latest) = watch::channel(Status::new(Some(0)));
        let monitor = Monitor::new(Duration::from_secs(10));
        monitor.enable(Job::Projection);
        let job = tokio::spawn(run(
            archive.reader()?,
            0,
            None,
            true,
            rx,
            state,
            monitor.clone(),
        ));
        let control = async {
            latest.wait_for(|s| s.search_ready).await?;
            notices.send_modify(|n| n.rebuild += 1);
            latest.wait_for(|s| s.accepted_rebuild == 1).await?;
            notices.send_modify(|n| n.interrupt_projection = true);
            latest.wait_for(|s| s.restarts == 1).await?;
            notices.send_modify(|n| n.interrupt_projection = false);
            latest
                .wait_for(|s| s.restarts == 1 && s.search_ready)
                .await?;
            assert_eq!(monitor.snapshot()["projection"]["state"], "idle");
            assert_eq!(archive.generations()?.count, 2);
            Ok::<_, anyhow::Error>(())
        };
        let result = tokio::time::timeout(Duration::from_secs(12), control).await;
        notices.send_modify(|n| n.stop = true);
        job.await??;
        result??;
        Ok(())
    }

    #[test]
    fn names_startup_failure_recovers_without_new_input() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut archive = Archive::init(tmp.path(), "demo")?;
        let fact = |uid: &str, stream: &str, payload: Value| -> Vec<u8> {
            serde_json::to_vec(&json!({"uid":uid,"account":"demo","producer":"test","generation":"one","stream":stream,"record":uid,"observed":1,"version":1,"payload":payload})).unwrap()
        };
        archive.append(&[
            fact(
                "m1",
                "message",
                json!({"room":"r","sender":"peer","time":1,"order":1,"text":"meeting"}),
            ),
            fact(
                "n1",
                "name",
                json!({"handle":"peer","kind":"nick","scope":"global","name":"李明"}),
            ),
        ])?;
        let catalog = Catalog::open(&archive)?;
        let index = Some(Search::open(&archive, &catalog)?);
        let mut names_retry = Retry::default();
        names_retry.record_failure(
            &anyhow::Error::new(io::Error::new(io::ErrorKind::WouldBlock, "busy")),
            Instant::now() - INITIAL_BACKOFF,
        );
        let (events, mut sub) = watch::channel(Some("{}".to_string()));
        let view = View {
            room: None,
            head: archive.head()?,
            media_revision: 0,
            reader: archive.reader()?,
            events,
            catalog_ready: true,
            rebuilding: false,
            rebuild_failed: false,
            rejected: None,
            catalog,
            index,
            names: None,
            search_retry: Retry::default(),
            names_retry,
        };
        notify(&view);
        let _ = sub.borrow_and_update();
        let state = shared(view);
        let (tx, rx) = watch::channel(Notice::default());
        let (status, _) = watch::channel(Status::new(Some(0)));
        let worker = {
            let s = state.clone();
            let r = archive.reader()?;
            std::thread::spawn(move || {
                let rt = tokio::runtime::Runtime::new().unwrap();
                rt.block_on(async {
                    tokio::task::spawn_blocking(move || {
                        follow(r, s, rx, status, Monitor::new(Duration::from_secs(60)))
                    })
                    .await
                    .unwrap()
                });
            })
        };
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && state.view.lock().unwrap().names.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            let v = state.view.lock().unwrap();
            assert_eq!(
                status_payload(&v, Instant::now())?["indexes"]["names"]["state"],
                "ready"
            );
            assert_eq!(
                v.names
                    .as_ref()
                    .unwrap()
                    .search("liming", &wx_db::contacts::Options::default())?
                    .len(),
                1
            );
        }
        assert!(sub.has_changed()?);
        let notice: Value = serde_json::from_str(sub.borrow_and_update().as_deref().unwrap())?;
        assert_eq!(notice["names_available"], true);
        assert_eq!(notice["names_state"], "ready");
        tx.send_modify(|n| n.stop = true);
        worker.join().unwrap();
        Ok(())
    }
}
