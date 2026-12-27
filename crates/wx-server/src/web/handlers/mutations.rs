//! Blob serving and owner write mutations (annotations, blob purge, record purge).
use super::super::*;

#[derive(Deserialize)]
pub(in crate::web) struct BlobParams {
    raw: Option<u8>,
    thumb: Option<u32>,
}

pub(in crate::web) async fn api_blob(
    State(st): State<Arc<WebState>>,
    AxumPath(sha256): AxumPath<String>,
    AxumQuery(p): AxumQuery<BlobParams>,
    headers: HeaderMap,
) -> Response {
    st.derivatives
        .serve_blob(
            &st.paths,
            &sha256,
            p.raw.unwrap_or(0) != 0,
            p.thumb,
            &headers,
        )
        .await
}

fn deserialize_double_option<'de, T, D>(de: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(de).map(Some)
}

#[derive(Deserialize)]
pub(in crate::web) struct AnnotateBody {
    kind: String,
    id: i64,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    note: Option<Option<String>>,
    tags: Option<Vec<String>>,
}

pub(in crate::web) async fn api_annotate(
    State(st): State<Arc<WebState>>,
    Json(body): Json<AnnotateBody>,
) -> Response {
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let note_arg = body.note.as_ref().map(|opt| opt.as_deref());
            db.set_annotation(&body.kind, body.id, note_arg, body.tags.as_deref())?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(())
        })
        .await;
    st.after_write(true).await;
    match res {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(in crate::web) struct PurgeBlobBody {
    sha256: String,
    reason: Option<String>,
    block_rescan: Option<bool>,
}

pub(in crate::web) async fn api_purge_blob(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeBlobBody>,
) -> Response {
    let res = st
        .write_actor
        .run(move |db| {
            db.purge_blob(
                &body.sha256,
                body.reason.as_deref().unwrap_or("owner purge"),
                body.block_rescan.unwrap_or(true),
            )
        })
        .await;
    st.invalidate_enrich_coverage();
    st.after_write(false).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}

#[derive(Deserialize)]
pub(in crate::web) struct PurgeRecordBody {
    kind: String,
    id: i64,
    block_rescan: Option<bool>,
}

pub(in crate::web) async fn api_purge_record(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PurgeRecordBody>,
) -> Response {
    let st_w = Arc::clone(&st);
    let res = st
        .write_actor
        .run(move |db| {
            let rep = db.purge_record(
                &body.kind,
                body.id,
                body.block_rescan.unwrap_or(true),
                false,
            )?;
            search::sync_dirty(db)?;
            st_w.mark_search_flushed();
            Ok(rep)
        })
        .await;
    st.invalidate_enrich_coverage();
    st.after_write(true).await;
    match res {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(e),
    }
}
