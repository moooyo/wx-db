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
use std::{
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};
use wx_db::{
    search::{Filter, Search},
    Archive, Catalog,
};
struct View {
    head: i64,
    rejected: Option<usize>,
    catalog: Catalog,
    index: Option<Search>,
    names: Option<wx_db::contacts::Names>,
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
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"Query unavailable. Check the filter or refresh the archive."})),
        )
            .into_response(),
    }
}
async fn status(State(s): State<Shared>) -> Response {
    read(s, |v| {
        Ok(json!({"archive_head":v.head,"rejected_inputs":v.rejected,"catalog":v.catalog.health()?,"indexed":v.index.as_ref().map(Search::seq)}))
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
        Ok(serde_json::to_value(idx.run(&v.catalog, &q)?)?)
    })
    .await
}
async fn context(State(s): State<Shared>, Path(handle): Path<String>) -> Response {
    read(s, move |v| {
        Ok(serde_json::to_value(v.catalog.context(&handle, 25)?)?)
    })
    .await
}
async fn timeline(State(s): State<Shared>, Path(room): Path<String>) -> Response {
    read(s, move |v| {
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
        let suggestions = names.search(&q.text, &Default::default())?;
        Ok(serde_json::to_value(
            suggestions.into_iter().take(20).collect::<Vec<_>>(),
        )?)
    })
    .await
}
fn serve_router(v: Shared, port: u16) -> Router {
    let host = format!("127.0.0.1:{port}");
    Router::new()
        .route("/", get(|| async { Html(include_str!("view.html")) }))
        .route("/status", get(status))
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
    r.headers_mut().insert(header::CONTENT_SECURITY_POLICY,"default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'".parse().unwrap());
    r
}
fn refresh(v: &mut View, archive: &Archive) -> Result<()> {
    let before = v.catalog.health()?;
    if before.consumed != v.head || before.dirty_rooms != 0 {
        // Do not serve a stale reader if reconciliation is interrupted.
        v.names = None;
        v.catalog.advance(archive)?;
    }
    if v.names.is_none() {
        v.names = v.catalog.name_index().ok();
    }
    match v.index.as_mut() {
        Some(index) if index.seq() != v.catalog.health()?.changes as u64 => {
            index.sync(&v.catalog)?
        }
        None => v.index = Some(Search::open(archive, &v.catalog)?),
        _ => {}
    }
    Ok(())
}
fn follow(
    mut archive: Archive,
    mut inbox: wx_db::inbox::Inbox,
    state: Shared,
    stop: std::sync::mpsc::Receiver<()>,
) {
    use std::sync::mpsc::RecvTimeoutError;
    let mut retry = true;
    loop {
        let scanned = inbox.scan(&mut archive);
        let Ok(head) = archive.head() else {
            eprintln!("Cannot read archive progress");
            break;
        };
        let Ok(mut view) = state.lock() else { break };
        view.rejected = scanned.ok().map(|s| s.rejected);
        if retry || view.head != head {
            view.head = head;
            retry = match refresh(&mut view, &archive) {
                Ok(()) => false,
                Err(e) => {
                    view.index = None;
                    eprintln!("Refresh pending: {e}");
                    true
                }
            };
        }
        drop(view);
        if !matches!(
            stop.recv_timeout(std::time::Duration::from_secs(1)),
            Err(RecvTimeoutError::Timeout)
        ) {
            break;
        }
    }
}
pub fn serve(a: Archive, port: u16, path: Option<std::path::PathBuf>) -> Result<()> {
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
    let state = Arc::new(Mutex::new(View {
        head: a.head()?,
        rejected: None,
        catalog,
        index,
        names,
    }));
    tokio::runtime::Runtime::new()?.block_on(async move {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let port = listener.local_addr()?.port();
        let app = serve_router(state.clone(), port);
        let (stop, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || match inbox {
            Some(input) => follow(a, input, state, rx),
            None => {
                let _ = rx.recv();
                drop(a);
            }
        });
        eprintln!("Read-only local view: http://127.0.0.1:{port}/");
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = tokio::signal::ctrl_c().await;
            })
            .await;
        let _ = stop.send(());
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("inbox worker stopped unexpectedly"))?;
        result?;
        Ok(())
    })
}
