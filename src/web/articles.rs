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
type Shared = Arc<tokio::sync::Mutex<Library>>;

pub(super) fn routes(reader: ArchiveReader) -> Router {
    Router::new()
        .route(
            "/articles",
            get(|| async { Html(include_str!("../articles.html")) }),
        )
        .route("/article-search", get(search))
        .route("/article-read/{uid}", get(read))
        .route("/article-image/{uid}/{slot}/{hash}", get(image))
        .with_state(Arc::new(tokio::sync::Mutex::new(Library {
            reader,
            index: None,
        })))
}

async fn respond(
    state: Shared,
    error: StatusCode,
    op: impl FnOnce(&mut Library) -> Result<Response> + Send + 'static,
) -> Response {
    let mut lib = state.lock_owned().await;
    match tokio::task::spawn_blocking(move || op(&mut lib)).await {
        Ok(Ok(r)) => r,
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
