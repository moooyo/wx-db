//! Local, read-only catalog browser. No external assets, no account discovery.
mod articles;
use anyhow::{ensure, Result};
use axum::{
    extract::{Path, Query, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::mpsc;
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
const IDLE_WAIT: Duration = Duration::from_secs(1);
const REBUILD_POLL_WAIT: Duration = Duration::from_millis(250);
const MAX_COMMAND_BURST: usize = 16;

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
    rebuilding: bool,
    rebuild_failed: bool,
    head: i64,
    media_revision: u64,
    rejected: Option<usize>,
    catalog: Catalog,
    index: Option<Search>,
    names: Option<wx_db::contacts::Names>,
    search_retry: Retry,
    names_retry: Retry,
}
impl View {
    fn allows(&self, room: &str) -> bool {
        self.room.as_ref().is_none_or(|r| r == room)
    }
    fn require_handle(&self, handle: &str) -> Result<()> {
        let root = self.catalog.get(handle)?;
        ensure!(self.allows(&root.message.room), "not available");
        Ok(())
    }
}
type Shared = Arc<Mutex<View>>;
async fn read(state: Shared, op: impl FnOnce(&View) -> Result<Value> + Send + 'static) -> Response {
    match tokio::task::spawn_blocking(move || {
        let view = state.lock().map_err(|_| anyhow::anyhow!("offline"))?;
        op(&view)
    })
    .await
    {
        Ok(Ok(v)) => Json(v).into_response(),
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
            "search_available": v.index.is_some(),
            "names_available": v.names.is_some(),
            "indexes": indexes,
            "coverage": {"source_coverage": "unknown"},
        }));
    }
    Ok(json!({
        "scrub": v.reader.scrub_status()?,
        "archive_head": v.head,
        "media_revision": v.media_revision,
        "rejected_inputs": v.rejected,
        "catalog": v.catalog.health()?,
        "indexed": v.index.as_ref().map(Search::seq),
        "search_available": v.index.is_some(),
        "names_available": v.names.is_some(),
        "indexes": indexes,
        "epoch": v.catalog.epoch,
        "rebuilding": v.rebuilding,
        "rebuild_failed": v.rebuild_failed,
    }))
}

async fn status(State(s): State<Shared>) -> Response {
    read(s, |v| status_payload(v, Instant::now())).await
}
async fn coverage(State(s): State<Shared>) -> Response {
    read(s, |v| {
        ensure!(
            v.room.is_none() && v.index.is_some(),
            "aggregate report unavailable"
        );
        Ok(serde_json::to_value(v.catalog.media_coverage(&v.reader)?)?)
    })
    .await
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
    let opened = tokio::task::spawn_blocking(move || {
        let v = s.lock().ok()?;
        let root = v.catalog.get(&handle).ok()?;
        if !v.allows(&root.message.room) || !root.attachments.iter().any(|a| a.hash == hash) {
            return None;
        }
        v.reader.object(&hash).ok()
    })
    .await;
    match opened {
        Ok(Some(file)) => crate::media_http::stream(file, headers).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}
// Notifications invalidate a view; they never claim that a client applied a change.
async fn events(State(s): State<Shared>) -> Response {
    use axum::response::{
        sse::{Event, KeepAlive},
        Sse,
    };
    let Ok(Some(mut rx)) =
        tokio::task::spawn_blocking(move || s.lock().ok().map(|v| v.events.subscribe())).await
    else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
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
            "search_available": v.index.is_some(),
            "names_available": v.names.is_some(),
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
        "search_available": v.index.is_some(),
        "names_available": v.names.is_some(),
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
enum Command {
    Scrub(
        Box<wx_db::scrub::Batch>,
        tokio::sync::oneshot::Sender<Result<()>>,
    ),
    Deliver(
        Box<wx_db::transfer::Request>,
        tokio::sync::oneshot::Sender<Result<wx_db::transfer::Reply>>,
    ),
    Rebuild,
    Stop,
}

fn handle_command(
    cmd: Command,
    archive: &mut Archive,
    state: &Shared,
    build: &mut Option<std::thread::JoinHandle<Result<Candidate>>>,
    delivered: &mut bool,
    media_changed: &mut bool,
) -> bool {
    match cmd {
        Command::Stop => true,
        Command::Scrub(batch, reply) => {
            let result = archive.health_revision().and_then(|before| {
                let report = archive.apply_scrub(*batch)?;
                *media_changed |= report.status.health_revision != before;
                if !report.inconclusive.is_empty() {
                    eprintln!("Scrub: {} inconclusive checks", report.inconclusive.len());
                }
                Ok(())
            });
            let _ = reply.send(result);
            false
        }
        Command::Deliver(request, reply) => {
            let result = wx_db::transfer::apply(archive, *request);
            let published = result.as_ref().is_ok_and(|r| r.published_object());
            *media_changed |= published;
            *delivered |= published || matches!(result, Ok(wx_db::transfer::Reply::Facts { .. }));
            // A durable receipt does not wait for a projection or reader reload.
            let _ = reply.send(result);
            false
        }
        Command::Rebuild => {
            if build.is_none() {
                let reader = archive.reader();
                if let Ok(mut v) = state.lock() {
                    v.rebuilding = true;
                    v.rebuild_failed = false;
                    notify(&v);
                }
                *build = Some(std::thread::spawn(move || Candidate::build(reader?)));
            }
            false
        }
    }
}

fn drain_commands(
    rx: &mpsc::Receiver<Command>,
    archive: &mut Archive,
    state: &Shared,
    build: &mut Option<std::thread::JoinHandle<Result<Candidate>>>,
    delivered: &mut bool,
    media_changed: &mut bool,
) -> bool {
    for _ in 0..MAX_COMMAND_BURST {
        match rx.try_recv() {
            Ok(cmd) => {
                if handle_command(cmd, archive, state, build, delivered, media_changed) {
                    return true;
                }
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => return true,
        }
    }
    false
}

fn follow(
    mut archive: Archive,
    mut inbox: Option<wx_db::inbox::Inbox>,
    state: Shared,
    rx: mpsc::Receiver<Command>,
) {
    use std::thread::JoinHandle;
    let mut build: Option<JoinHandle<Result<Candidate>>> = None;
    let mut catalog_retry = Retry::default();
    let mut delivered = false;
    let mut media_changed = false;
    let mut next_inbox = Instant::now();
    loop {
        if drain_commands(
            &rx,
            &mut archive,
            &state,
            &mut build,
            &mut delivered,
            &mut media_changed,
        ) {
            break;
        }
        let mut scanned_rejected = None;
        if inbox.is_some() && Instant::now() >= next_inbox {
            scanned_rejected = Some(
                inbox
                    .as_mut()
                    .and_then(|i| i.scan(&mut archive).ok())
                    .map(|s| s.rejected),
            );
            next_inbox = Instant::now() + IDLE_WAIT;
        }

        let mut refresh_names = false;
        if scanned_rejected.is_some()
            || delivered
            || media_changed
            || catalog_retry.due(Instant::now())
        {
            delivered = false;
            let Ok(head) = archive.head() else {
                eprintln!("Archive progress unavailable");
                break;
            };
            let Ok(mut guard) = state.lock() else { break };
            let v = &mut *guard;
            let mut changed = false;
            if let Some(rejected) = scanned_rejected {
                changed |= v.rejected != rejected;
                v.rejected = rejected;
            }
            if media_changed {
                v.media_revision += 1;
                media_changed = false;
                changed = true;
            }
            let now = Instant::now();
            let need_catalog = !catalog_retry.alert
                && if catalog_retry.retrying() {
                    catalog_retry.due(now)
                } else {
                    v.head != head
                };
            if need_catalog {
                let before_names = v.catalog.name_seq().ok();
                // Retrying an interrupted replay must also finish durable dirty rooms.
                match v.catalog.advance(&archive) {
                    Ok(()) => {
                        catalog_retry.clear();
                        v.head = head;
                        changed = true;
                        if before_names != v.catalog.name_seq().ok() && v.names.is_some() {
                            refresh_names = true;
                        }
                        if let Some(index) = v.index.as_mut() {
                            if let Err(e) = index.sync(&v.catalog) {
                                v.index = None;
                                v.search_retry.record_failure(&e, Instant::now());
                                v.search_retry.log("Search");
                            }
                        }
                    }
                    Err(e) => {
                        catalog_retry.record_failure(&e, now);
                        catalog_retry.log("Catalog");
                    }
                }
            }
            if changed {
                notify(v);
            }
        }

        if drain_commands(
            &rx,
            &mut archive,
            &state,
            &mut build,
            &mut delivered,
            &mut media_changed,
        ) {
            break;
        }

        // Independent search recovery once catalog is clean; never wipes names, deletes files, or auto-rebuilds.
        if !catalog_retry.retrying() && !catalog_retry.alert {
            let Ok(mut guard) = state.lock() else { break };
            let v = &mut *guard;
            let now = Instant::now();
            if v.index.is_none() && v.search_retry.due(now) {
                match Search::open(&archive, &v.catalog) {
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

        if drain_commands(
            &rx,
            &mut archive,
            &state,
            &mut build,
            &mut delivered,
            &mut media_changed,
        ) {
            break;
        }

        // Independent name index refresh or recovery.
        {
            let Ok(mut guard) = state.lock() else { break };
            let v = &mut *guard;
            let now = Instant::now();
            if refresh_names || (v.names.is_none() && v.names_retry.due(now)) {
                match v.catalog.name_index() {
                    Ok(names) => {
                        let recovered = v.names.is_none() | v.names_retry.clear();
                        v.names = Some(names);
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
                .and_then(|candidate| candidate.publish(&archive));
            let Ok(mut v) = state.lock() else { break };
            v.rebuilding = false;
            v.rebuild_failed = result.is_err();
            match result {
                Ok((catalog, index, names)) => {
                    let previous = (
                        std::mem::replace(&mut v.catalog, catalog),
                        v.index.replace(index),
                        v.names.replace(names),
                    );
                    v.head = archive.head().unwrap_or(v.head);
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

        // A delivery handled between refresh stages needs another projection
        // pass before waiting, even with no inbox or scheduled retries.
        if delivered || media_changed {
            continue;
        }
        let next_retry = {
            let Ok(v) = state.lock() else { break };
            let search_next = (!catalog_retry.retrying() && !catalog_retry.alert)
                .then_some(v.search_retry.next)
                .flatten();
            [catalog_retry.next, search_next, v.names_retry.next]
                .into_iter()
                .flatten()
                .min()
        };
        let deadline = [
            next_retry,
            inbox.is_some().then_some(next_inbox),
            build.is_some().then(|| Instant::now() + REBUILD_POLL_WAIT),
        ]
        .into_iter()
        .flatten()
        .min();

        let cmd = match deadline {
            Some(at) => match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            },
        };
        if let Some(cmd) = cmd {
            if handle_command(
                cmd,
                &mut archive,
                &state,
                &mut build,
                &mut delivered,
                &mut media_changed,
            ) {
                break;
            }
        }
    }
    if let Some(job) = build {
        let _ = job.join();
    }
}
// The archive owner exclusively holds the directory lock. At most one request
// is outstanding, and the local browser never exposes a write route.
fn delivery_listener(
    path: std::path::PathBuf,
    identity: wx_db::archive::Identity,
    tx: mpsc::Sender<Command>,
) -> Result<tokio::task::JoinHandle<()>> {
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    };
    use tokio::{io::BufReader, net::UnixListener, sync::oneshot};
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(
            meta.file_type().is_socket(),
            "delivery socket path occupied"
        );
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let inode = fs::symlink_metadata(&path)?.ino();
    struct Cleanup(std::path::PathBuf, u64);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if fs::symlink_metadata(&self.0)
                .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.1)
            {
                let _ = fs::remove_file(&self.0);
            }
        }
    }
    let cleanup = Cleanup(path, inode);
    Ok(tokio::spawn(async move {
        let _cleanup = cleanup;
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                eprintln!("Delivery listener unavailable");
                return;
            };
            let (input, output) = socket.into_split();
            let session =
                wx_db::transfer::receive(identity.clone(), BufReader::new(input), output, |req| {
                    let (reply, rx) = oneshot::channel();
                    let _ = tx.send(Command::Deliver(Box::new(req), reply));
                    async move { rx.await? }
                });
            match tokio::time::timeout(std::time::Duration::from_secs(300), session).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => eprintln!("Delivery interrupted: {e}"),
                Err(_) => eprintln!("Delivery session timed out"),
            }
        }
    }))
}

async fn control(tx: mpsc::Sender<Command>, events: watch::Sender<Option<String>>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let (Ok(mut hup), Ok(mut term)) = (
            signal(SignalKind::hangup()),
            signal(SignalKind::terminate()),
        ) {
            loop {
                tokio::select! {
                    _=tokio::signal::ctrl_c()=>break,
                    _=term.recv()=>break,
                    _=hup.recv()=>{let _=tx.send(Command::Rebuild);}
                }
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    events.send_replace(None);
    let _ = tx.send(Command::Stop);
}
// Exactly one batch in flight; neither hashing nor waiting occupies the owner.
async fn scrub_loop(reader: ArchiveReader, tx: mpsc::Sender<Command>, seconds: u32) {
    let mut reader = reader;
    loop {
        tokio::time::sleep(Duration::from_secs(seconds.into())).await;
        let job = tokio::task::spawn_blocking(move || {
            let result = reader
                .plan_scrub(32, 64 * 1024 * 1024)
                .and_then(|p| p.check());
            (reader, result)
        })
        .await;
        let Ok((next, result)) = job else {
            eprintln!("Scrub worker stopped");
            return;
        };
        reader = next;
        let batch = match result {
            Ok(b) => b,
            Err(e) => {
                eprintln!("Scrub paused: {e}");
                continue;
            }
        };
        let (reply, rx) = tokio::sync::oneshot::channel();
        if tx.send(Command::Scrub(Box::new(batch), reply)).is_err() {
            return;
        }
        match rx.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("Scrub deferred: {e}"),
            Err(_) => return,
        }
    }
}

pub fn serve(
    a: Archive,
    port: u16,
    path: Option<std::path::PathBuf>,
    room: Option<String>,
    delivery: Option<std::path::PathBuf>,
    protection: Option<super::protected::Settings>,
    scrub_interval: Option<u32>,
) -> Result<()> {
    if let Some(r) = &room {
        ensure!(
            !r.trim().is_empty() && r != "global" && path.is_none(),
            "restricted views require a specific room and no inbox"
        );
    }
    let inbox = path
        .map(|p| wx_db::inbox::Inbox::open(&p, &a))
        .transpose()?;
    let catalog = Catalog::open(&a)?;
    let now = Instant::now();
    let mut search_retry = Retry::default();
    let index = Search::open(&a, &catalog)
        .map_err(|e| search_retry.record_failure(&e, now))
        .ok();
    let mut names_retry = Retry::default();
    let names = catalog
        .name_index()
        .map_err(|e| names_retry.record_failure(&e, now))
        .ok();
    let startup_logs = (search_retry.clone(), names_retry.clone());
    let (events, _) = watch::channel(Some("{}".to_string()));
    let article_routes = if room.is_none() {
        articles::routes(a.reader()?)
    } else {
        Router::new()
    };
    let view = View {
        room,
        head: a.head()?,
        media_revision: 0,
        reader: a.reader()?,
        events: events.clone(),
        rebuilding: false,
        rebuild_failed: false,
        rejected: None,
        catalog,
        index,
        names,
        search_retry,
        names_retry,
    };
    notify(&view);
    let state = Arc::new(Mutex::new(view));
    tokio::runtime::Runtime::new()?.block_on(async move {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let port = listener.local_addr()?.port();
        let app = serve_router(state.clone(), port, article_routes);
        let (tx, rx) = mpsc::channel();
        let relay = delivery
            .map(|path| delivery_listener(path, a.identity().clone(), tx.clone()))
            .transpose()?;
        let protection = protection
            .map(|config| super::protected::listen(&a, config))
            .transpose()?;
        let scrub = if let Some(seconds) = scrub_interval {
            Some(tokio::spawn(scrub_loop(a.reader()?, tx.clone(), seconds)))
        } else {
            None
        };
        let worker = std::thread::spawn(move || follow(a, inbox, state, rx));
        eprintln!("Read-only local view: http://127.0.0.1:{port}/");
        startup_logs.0.log("Search");
        startup_logs.1.log("Names");
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(control(tx.clone(), events))
            .await;
        if let Some(job) = relay {
            job.abort();
            let _ = job.await;
        }
        if let Some(job) = scrub {
            job.abort();
            let _ = job.await;
        }
        if let Some(job) = protection {
            job.abort();
            let _ = job.await;
        }
        let _ = tx.send(Command::Stop);
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("archive worker stopped unexpectedly"))?;
        result?;
        Ok(())
    })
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
        let state = Arc::new(Mutex::new(view));
        let (tx, rx) = mpsc::channel();
        let worker = {
            let s = state.clone();
            std::thread::spawn(move || follow(archive, None, s, rx))
        };
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until && state.lock().unwrap().names.is_none() {
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            let v = state.lock().unwrap();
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
        let _ = tx.send(Command::Stop);
        worker.join().unwrap();
        Ok(())
    }
}
