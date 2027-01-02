//! Response compression, security headers, slow request logging, and blocking DB helpers.
use super::*;

const DEFAULT_SLOW_HTTP_MS: u64 = 200;
const COMPRESS_MIN_BYTES: usize = 512;
const COMPRESS_MAX_BYTES: usize = 16 * 1024 * 1024;
const COMPRESS_OFFLOAD_MIN_BYTES: usize = 32 * 1024;

pub(super) fn parse_accepted_encodings(raw: &str) -> (bool, bool) {
    let mut has_zstd = false;
    let mut has_gzip = false;
    for item in raw.split(',') {
        let mut parts = item.trim().split(';');
        let enc = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let rejected = parts.any(|p| {
            let p = p.trim();
            p.strip_prefix("q=")
                .and_then(|q| q.parse::<f32>().ok())
                .is_some_and(|v| v <= 0.0)
        });
        if rejected {
            continue;
        }
        if enc == "zstd" {
            has_zstd = true;
        } else if enc == "gzip" {
            has_gzip = true;
        }
    }
    (has_zstd, has_gzip)
}

fn compress_bytes(bytes: &[u8], encoding: &'static str) -> Option<Vec<u8>> {
    match encoding {
        "zstd" => zstd::bulk::compress(bytes, 3).ok(),
        "gzip" => {
            let mut enc =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            if enc.write_all(bytes).is_ok() {
                enc.finish().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(super) async fn compression_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let skip = path.starts_with("/blob/");
    let accept_enc = if skip {
        None
    } else {
        req.headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .and_then(pick_encoding)
    };

    let resp = next.run(req).await;
    let Some(encoding) = accept_enc else {
        return resp;
    };
    if resp.status() != StatusCode::OK || resp.headers().contains_key(header::CONTENT_ENCODING) {
        return resp;
    }
    let is_compressible = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| {
            ct.starts_with("application/json")
                || ct.starts_with("application/javascript")
                || ct.starts_with("text/")
                || ct.starts_with("image/svg+xml")
        });
    if !is_compressible {
        return resp;
    }

    if resp
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .is_some_and(|len| len > COMPRESS_MAX_BYTES)
    {
        return resp;
    }

    let (mut parts, body) = resp.into_parts();
    let mut stream = body.into_data_stream();
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut total: usize = 0;
    while let Some(chunk_res) = stream.next().await {
        match chunk_res {
            Ok(chunk) => {
                total = total.saturating_add(chunk.len());
                chunks.push(chunk);
                if total > COMPRESS_MAX_BYTES {
                    let prefix = futures_util::stream::iter(
                        chunks.into_iter().map(Ok::<Bytes, axum::Error>),
                    );
                    return Response::from_parts(parts, Body::from_stream(prefix.chain(stream)));
                }
            }
            Err(e) => {
                eprintln!("compression_middleware body stream error: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "response body read failed",
                )
                    .into_response();
            }
        }
    }
    let bytes: Bytes = if chunks.len() == 1 {
        chunks.pop().unwrap()
    } else {
        let mut buf = Vec::with_capacity(total);
        for c in chunks {
            buf.extend_from_slice(&c);
        }
        Bytes::from(buf)
    };
    if bytes.len() < COMPRESS_MIN_BYTES {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
        return Response::from_parts(parts, Body::from(bytes));
    }

    let compressed = if bytes.len() > COMPRESS_OFFLOAD_MIN_BYTES {
        let to_compress = bytes.clone();
        tokio::task::spawn_blocking(move || compress_bytes(&to_compress, encoding))
            .await
            .ok()
            .flatten()
    } else {
        compress_bytes(&bytes, encoding)
    };

    match compressed {
        Some(out) if out.len() < bytes.len() => {
            let out = Bytes::from(out);
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static(encoding));
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
            append_vary_accept_encoding(&mut parts.headers);
            Response::from_parts(parts, Body::from(out))
        }
        _ => {
            parts
                .headers
                .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
            Response::from_parts(parts, Body::from(bytes))
        }
    }
}

fn pick_encoding(accept_encoding: &str) -> Option<&'static str> {
    let (has_zstd, has_gzip) = parse_accepted_encodings(accept_encoding);
    if has_zstd {
        Some("zstd")
    } else if has_gzip {
        Some("gzip")
    } else {
        None
    }
}

pub(super) fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    match headers.get(header::VARY).and_then(|v| v.to_str().ok()) {
        Some(existing) if existing.to_ascii_lowercase().contains("accept-encoding") => {}
        Some(existing) => {
            if let Ok(val) = HeaderValue::from_str(&format!("{existing}, Accept-Encoding")) {
                headers.insert(header::VARY, val);
            }
        }
        None => {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
}

fn slow_http_threshold_ms() -> u64 {
    static THRESHOLD: OnceLock<u64> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("WX_DB_SLOW_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_SLOW_HTTP_MS)
    })
}

fn sanitize_uri_for_log(uri: &axum::http::Uri) -> String {
    let path = uri.path();
    let Some(query) = uri.query() else {
        return path.to_string();
    };
    let sanitized: Vec<String> = query
        .split('&')
        .map(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            if key.eq_ignore_ascii_case("token")
                || key.eq_ignore_ascii_case("api_token")
                || key.eq_ignore_ascii_case("sync_token")
            {
                format!("{key}=REDACTED")
            } else {
                pair.to_string()
            }
        })
        .collect();
    format!("{path}?{}", sanitized.join("&"))
}

pub(super) async fn slow_request_log_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let started = Instant::now();
    let resp = next.run(req).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let threshold = slow_http_threshold_ms();
    if elapsed_ms >= threshold || status >= 500 {
        let safe_uri = sanitize_uri_for_log(&uri);
        eprintln!("[slow-http] {elapsed_ms}ms {status} {method} {safe_uri}");
    }
    resp
}

pub(super) async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers
        .entry(header::X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(header::X_FRAME_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("DENY"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert_with(|| HeaderValue::from_static("no-referrer"));
    if is_api {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert_with(|| HeaderValue::from_static("no-store"));
    }
    let is_html = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("text/html"));
    if is_html {
        headers
            .entry(header::CONTENT_SECURITY_POLICY)
            .or_insert_with(|| HeaderValue::from_static(UI_CSP));
    }
    resp
}

pub(super) fn err_resp(err: anyhow::Error) -> Response {
    eprintln!("wx-db web request error: {err:#}");
    (StatusCode::BAD_REQUEST, "request failed").into_response()
}

pub(super) async fn run_blocking<F>(f: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(resp) => resp,
        Err(e) => err_resp(anyhow::anyhow!("blocking web task failed: {e}")),
    }
}

pub(super) async fn run_read<F>(st: Arc<WebState>, f: F) -> Response
where
    F: FnOnce(&Arc<WebState>, &ArchiveDb) -> Response + Send + 'static,
{
    let mut db = match st.read_db().await {
        Ok(d) => d,
        Err(e) => return err_resp(e),
    };
    run_blocking(move || {
        st.sync_data_version(&mut db);
        f(&st, &db)
    })
    .await
}

pub(super) fn not_found_resp(err: anyhow::Error) -> Response {
    eprintln!("wx-db web not-found error: {err:#}");
    (StatusCode::NOT_FOUND, "not found").into_response()
}

#[cfg(test)]
mod slow_log_tests {
    use super::sanitize_uri_for_log;
    use axum::http::Uri;

    #[test]
    fn sanitize_uri_redacts_token_query_params_and_preserves_others() {
        let u1: Uri = "/api/rooms/r1/media?kind=link&token=supersecret&limit=36"
            .parse()
            .unwrap();
        assert_eq!(
            sanitize_uri_for_log(&u1),
            "/api/rooms/r1/media?kind=link&token=REDACTED&limit=36"
        );
        let u2: Uri = "/blob/abc?api_token=s1&SYNC_TOKEN=s2&thumb=240"
            .parse()
            .unwrap();
        assert_eq!(
            sanitize_uri_for_log(&u2),
            "/blob/abc?api_token=REDACTED&SYNC_TOKEN=REDACTED&thumb=240"
        );
        let u3: Uri = "/api/status".parse().unwrap();
        assert_eq!(sanitize_uri_for_log(&u3), "/api/status");
    }

    #[tokio::test]
    async fn compression_middleware_passes_through_oversized_streaming_body_intact() {
        use super::{compression_middleware, COMPRESS_MAX_BYTES};
        use axum::{
            body::{Body, Bytes},
            http::{header, StatusCode},
            middleware,
            response::Response,
            routing::get,
            Router,
        };

        let total_size = COMPRESS_MAX_BYTES + 128 * 1024;
        let chunk_size = 1024 * 1024;
        let app = Router::new()
            .route(
                "/big",
                get(move || async move {
                    let mut remaining = total_size;
                    let mut chunks = Vec::new();
                    while remaining > 0 {
                        let n = remaining.min(chunk_size);
                        chunks.push(Ok::<Bytes, std::io::Error>(Bytes::from(vec![b'a'; n])));
                        remaining -= n;
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                        .body(Body::from_stream(futures_util::stream::iter(chunks)))
                        .unwrap()
                }),
            )
            .layer(middleware::from_fn(compression_middleware));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/big"))
            .header(header::ACCEPT_ENCODING, "zstd, gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());
        let body = resp.bytes().await.unwrap();
        assert_eq!(
            body.len(),
            total_size,
            "oversized body must pass through intact instead of returning empty 200 OK"
        );
        srv.abort();
    }
}
