//! Mounted only on the unrestricted local router. Article work has its own
//! reader and queue so a rebuild or slow decoder cannot lock the chat view.
use super::{
    get, header, Arc, ArchiveReader, Html, IntoResponse, Json, Path, Query, Response, Result,
    Router, State, StatusCode,
};
use wx_db::article_search::{ArticleQuery, ArticleSearch};

struct Library {
    reader: ArchiveReader,
    index: Option<ArticleSearch>,
}
struct Access {
    // Keep image-heavy pages bounded even when a search rebuild is slow.
    outstanding: Arc<tokio::sync::Semaphore>,
    library: Arc<tokio::sync::Mutex<Library>>,
}
type Shared = Arc<Access>;

pub(super) fn routes(reader: ArchiveReader) -> Router {
    Router::new()
        .route(
            "/articles",
            get(|| async { Html(include_str!("../articles.html")) }),
        )
        .route("/article-search", get(search))
        .route("/article-read/{uid}", get(read))
        .route("/article-image/{uid}/{slot}/{hash}", get(image))
        .with_state(Arc::new(Access {
            outstanding: Arc::new(tokio::sync::Semaphore::new(16)),
            library: Arc::new(tokio::sync::Mutex::new(Library {
                reader,
                index: None,
            })),
        }))
}

async fn respond(
    state: Shared,
    error: StatusCode,
    op: impl FnOnce(&mut Library) -> Result<Response> + Send + 'static,
) -> Response {
    let Ok(permit) = state.outstanding.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let operation = async move {
        let mut lib = state.library.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            op(&mut lib)
        })
        .await
    };
    match tokio::time::timeout(std::time::Duration::from_secs(45), operation).await {
        Ok(Ok(Ok(r))) => r,
        Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
        _ => error.into_response(),
    }
}

async fn search(State(state): State<Shared>, Query(q): Query<ArticleQuery>) -> Response {
    respond(state, StatusCode::BAD_REQUEST, move |lib| {
        let index = match &lib.index {
            Some(index) if index.is_current_reader(&lib.reader)? => index,
            _ => {
                let _lease = lib.reader.archive().maintenance(16 * 1024 * 1024)?;
                lib.index.insert(lib.reader.article_index()?)
            }
        };
        Ok(Json(index.run(&lib.reader, &q)?).into_response())
    })
    .await
}
async fn read(State(state): State<Shared>, Path(uid): Path<String>) -> Response {
    respond(state, StatusCode::NOT_FOUND, move |lib| {
        Ok(Json(lib.reader.article_read(&uid)?).into_response())
    })
    .await
}
async fn image(
    State(state): State<Shared>,
    Path((uid, slot, hash)): Path<(String, String, String)>,
) -> Response {
    respond(state, StatusCode::NOT_FOUND, move |lib| {
        let (mime, data) = lib.reader.article_image(&uid, &slot, &hash)?;
        Ok((
            [
                (header::CONTENT_TYPE, mime),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            data,
        )
            .into_response())
    })
    .await
}
