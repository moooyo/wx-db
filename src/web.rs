//! Local, read-only catalog browser. No external assets, no account discovery.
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
};
use tokio::sync::watch;
use wx_db::{archive::ArchiveReader, publication::Candidate};
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog,
};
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
async fn status(State(s): State<Shared>) -> Response {
    read(s, |v| {
        if let Some(room)=&v.room {
            return Ok(json!({"room":room,"search_available":v.index.is_some(),"coverage":{"source_coverage":"unknown"}}));
        }
        Ok(json!({"archive_head":v.head,"media_revision":v.media_revision,"rejected_inputs":v.rejected,"catalog":v.catalog.health()?,"indexed":v.index.as_ref().map(Search::seq),"epoch":v.catalog.epoch,"rebuilding":v.rebuilding,"rebuild_failed":v.rebuild_failed}))
    })
    .await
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
fn notify(v: &View) {
    if v.room.is_some() {
        return;
    }
    let info=json!({"epoch":v.catalog.epoch,"archive_head":v.head,"media_revision":v.media_revision,"indexed":v.index.as_ref().map(Search::seq),"rejected_inputs":v.rejected,"rebuilding":v.rebuilding,"rebuild_failed":v.rebuild_failed}).to_string();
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
fn serve_router(v: Shared, port: u16) -> Router {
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
fn refresh(v: &mut View, archive: &Archive) -> Result<()> {
    let before = v.catalog.name_seq()?;
    // Retrying an interrupted replay must also finish durable dirty rooms.
    v.catalog.advance(archive)?;
    if before != v.catalog.name_seq()? {
        v.names = None;
    }
    if v.names.is_none() {
        v.names = v.catalog.name_index().ok();
    }
    match v.index.as_mut() {
        Some(index) => index.sync(&v.catalog)?,
        None => v.index = Some(Search::open(archive, &v.catalog)?),
    }
    Ok(())
}
enum Command {
    Deliver(
        Box<wx_db::transfer::Request>,
        tokio::sync::oneshot::Sender<Result<wx_db::transfer::Reply>>,
    ),
    Rebuild,
    Stop,
}
fn follow(
    mut archive: Archive,
    mut inbox: Option<wx_db::inbox::Inbox>,
    state: Shared,
    rx: mpsc::Receiver<Command>,
) {
    use std::thread::JoinHandle;
    let mut build: Option<JoinHandle<Result<Candidate>>> = None;
    let mut retry = false;
    let mut delivered = false;
    let mut media_changed = false;
    loop {
        if inbox.is_some() || retry || delivered {
            delivered = false;
            let rejected = inbox
                .as_mut()
                .and_then(|inbox| inbox.scan(&mut archive).ok())
                .map(|scan| scan.rejected);
            let Ok(head) = archive.head() else {
                eprintln!("Archive progress unavailable");
                break;
            };
            let Ok(mut v) = state.lock() else { break };
            let changed = v.rejected != rejected || media_changed;
            if media_changed {
                v.media_revision += 1;
                media_changed = false;
            }
            v.rejected = rejected;
            if retry || v.head != head {
                v.head = head;
                retry = match refresh(&mut v, &archive) {
                    Ok(()) => false,
                    Err(e) => {
                        v.index = None;
                        v.names = None;
                        eprintln!("Refresh pending: {e}");
                        true
                    }
                };
                notify(&v);
            } else if changed {
                notify(&v);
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
                    retry = false;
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
        match rx.recv_timeout(std::time::Duration::from_secs(1)) {
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(Command::Deliver(request, reply)) => {
                let result = wx_db::transfer::apply(&mut archive, *request);
                media_changed = result.as_ref().is_ok_and(|r| r.published_object());
                delivered =
                    media_changed || matches!(result, Ok(wx_db::transfer::Reply::Facts { .. }));
                // A durable receipt does not wait for a projection or reader reload.
                let _ = reply.send(result);
            }
            Ok(Command::Rebuild) if build.is_none() => {
                let reader = archive.reader();
                if let Ok(mut v) = state.lock() {
                    v.rebuilding = true;
                    v.rebuild_failed = false;
                    notify(&v);
                }
                build = Some(std::thread::spawn(move || Candidate::build(reader?)));
            }
            _ => {}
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
pub fn serve(
    a: Archive,
    port: u16,
    path: Option<std::path::PathBuf>,
    room: Option<String>,
    delivery: Option<std::path::PathBuf>,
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
    let index = Search::open(&a, &catalog)
        .map_err(|e| eprintln!("Search unavailable: {e}"))
        .ok();
    let names = catalog
        .name_index()
        .map_err(|e| eprintln!("Names unavailable: {e}"))
        .ok();
    let (events, _) = watch::channel(Some("{}".to_string()));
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
    };
    notify(&view);
    let state = Arc::new(Mutex::new(view));
    tokio::runtime::Runtime::new()?.block_on(async move {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let port = listener.local_addr()?.port();
        let app = serve_router(state.clone(), port);
        let (tx, rx) = mpsc::channel();
        let relay = delivery
            .map(|path| delivery_listener(path, a.identity().clone(), tx.clone()))
            .transpose()?;
        let worker = std::thread::spawn(move || follow(a, inbox, state, rx));
        eprintln!("Read-only local view: http://127.0.0.1:{port}/");
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(control(tx.clone(), events))
            .await;
        if let Some(job) = relay {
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
